#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use clap::Parser;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio::sync::{watch, Notify};

use aftertone_plugin::logging;
use aftertone_plugin::network::detect_tailscale_ip;
use aftertone_plugin::server::{build_router, AppState};
use aftertone_plugin::settings::{load_settings, UpdateMode};
use aftertone_plugin::tray::{
    acquire_single_instance, run_tray_loop, TrayCallbacks, TrayController,
};
use aftertone_plugin::updater::{
    check_and_apply_update, check_or_update_ytdlp, cleanup_old_binaries, current_commit, short_sha,
    spawn_relaunch, UpdateConfig, UpdateOutcome,
};

#[derive(Parser, Debug)]
#[command(
    name = "aftertone-plugin",
    version,
    about = "BitChord Addon powered by AfterTone"
)]
struct Args {
    /// Host address to bind to (defaults to 127.0.0.1)
    #[arg(long)]
    host: Option<String>,

    /// Opt in to exposing the server on the connected Tailscale IPv4 address
    #[arg(long)]
    tailscale: bool,

    /// Port to listen on
    #[arg(short, long, default_value_t = default_port_arg())]
    port: u16,

    /// Run headless without the Windows system tray icon
    #[arg(long)]
    no_tray: bool,

    /// Disable automatic background GitHub update checks on startup
    #[arg(long)]
    no_auto_update: bool,
}

fn default_port_arg() -> u16 {
    std::env::var("AFTERTONE_PLUGIN_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(59876)
}

fn spawn_update_task(
    handle: &tokio::runtime::Handle,
    config: UpdateConfig,
    in_flight: Arc<AtomicBool>,
    tray_controller: Option<TrayController>,
    headless_restart: Option<Arc<Notify>>,
    manual: bool,
) {
    handle.spawn(async move {
        if !manual {
            // Let the HTTP server finish starting and serve traffic first.
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }

        let tray_for_notify = tray_controller.clone();
        let apply_if_available =
            manual || config.mode == aftertone_plugin::settings::UpdateMode::AutoUpdate;
        let outcome = check_and_apply_update(
            &config,
            &in_flight,
            apply_if_available,
            move |title, body| {
                if let Some(ref tc) = tray_for_notify {
                    tc.show_balloon(title, body);
                } else {
                    println!("[updater] {}: {}", title, body);
                }
            },
        )
        .await;

        match outcome {
            UpdateOutcome::UpdateAvailableNotified { version } => {
                if tray_controller.is_none() {
                    println!("[updater] Update {} available.", version);
                }
            }
            UpdateOutcome::Updated {
                to_sha, message, ..
            } => {
                let short = short_sha(&to_sha);
                let body = if message.is_empty() {
                    format!("Updated to {}. Restarting...", short)
                } else {
                    format!("Updated to {} ({}). Restarting...", short, message)
                };
                if let Some(ref tc) = tray_controller {
                    tc.show_balloon("Update Installed", &body);
                    tokio::time::sleep(Duration::from_millis(1200)).await;
                    tc.request_restart();
                } else if let Some(ref notify) = headless_restart {
                    println!("[updater] {}", body);
                    notify.notify_one();
                }
            }
            UpdateOutcome::UpToDate { sha } => {
                if manual {
                    let msg = format!("Already on the latest commit ({}).", short_sha(&sha));
                    if let Some(ref tc) = tray_controller {
                        tc.show_balloon("Up to Date", &msg);
                    } else {
                        println!("[updater] {}", msg);
                    }
                }
            }
            UpdateOutcome::LocalAhead { local_sha, .. } => {
                if manual {
                    let msg = format!(
                        "Local build ({}) is ahead of GitHub.",
                        short_sha(&local_sha)
                    );
                    if let Some(ref tc) = tray_controller {
                        tc.show_balloon("Up to Date", &msg);
                    } else {
                        println!("[updater] {}", msg);
                    }
                }
            }
            UpdateOutcome::Skipped { reason } => {
                if manual {
                    if let Some(ref tc) = tray_controller {
                        tc.show_balloon("Update Check", &reason);
                    } else {
                        println!("[updater] {}", reason);
                    }
                }
            }
            UpdateOutcome::Failed { error } => {
                if manual {
                    if let Some(ref tc) = tray_controller {
                        tc.show_balloon("Update Failed", &error);
                    } else {
                        eprintln!("[updater] {}", error);
                    }
                }
            }
        }
    });
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    logging::init();
    if let Err(err) = run() {
        logging::log_line("ERROR", &format!("Fatal startup/runtime error: {}", err));
        return Err(err);
    }
    Ok(())
}

fn spawn_ytdlp_update_task(
    handle: &tokio::runtime::Handle,
    mode: UpdateMode,
    tray_controller: Option<TrayController>,
    manual: bool,
) {
    handle.spawn(async move {
        if !manual {
            tokio::time::sleep(Duration::from_millis(2500)).await;
        }
        let tray_for_notify = tray_controller.clone();
        let _ = check_or_update_ytdlp(mode, manual, move |title, body| {
            if let Some(ref tc) = tray_for_notify {
                tc.show_balloon(title, body);
            } else {
                println!("[yt-dlp] {}: {}", title, body);
            }
        })
        .await;
    });
}

#[allow(clippy::too_many_arguments)]
fn spawn_tailscale_watcher(
    handle: &tokio::runtime::Handle,
    state: AppState,
    app: axum::Router,
    port: u16,
    opt_in: Arc<AtomicBool>,
    wake: Arc<Notify>,
    shared_ts_host: Arc<Mutex<Option<String>>>,
    tray_controller: TrayController,
    initial_host: Option<String>,
    initial_shutdown: Option<watch::Sender<bool>>,
) {
    handle.spawn(async move {
        let mut active_host = initial_host;
        let mut active_shutdown = initial_shutdown;

        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(15)) => {}
                _ = wake.notified() => {}
            }

            let wanted = opt_in.load(Ordering::SeqCst);
            if !wanted {
                if let Some(tx) = active_shutdown.take() {
                    let _ = tx.send(true);
                }
                if active_host.take().is_some() {
                    state.set_tailscale_host(None).await;
                    if let Ok(mut g) = shared_ts_host.lock() {
                        *g = None;
                    }
                    logging::log_line("INFO", "Tailscale listener stopped (disabled).");
                    tray_controller.refresh_status();
                }
                continue;
            }

            let detected = tokio::task::spawn_blocking(detect_tailscale_ip)
                .await
                .ok()
                .flatten();
            let desired_host = detected.map(|ip| format!("{}:{}", ip, port));

            if desired_host == active_host {
                continue;
            }

            if let Some(tx) = active_shutdown.take() {
                let _ = tx.send(true);
            }

            match desired_host {
                Some(ts_addr) => match TcpListener::bind(&ts_addr).await {
                    Ok(listener) => {
                        let (tx, mut rx) = watch::channel(false);
                        let ts_app = app.clone();
                        tokio::spawn(async move {
                            let _ = axum::serve(listener, ts_app)
                                .with_graceful_shutdown(async move {
                                    let _ = rx.wait_for(|&stop| stop).await;
                                })
                                .await;
                        });
                        active_shutdown = Some(tx);
                        active_host = Some(ts_addr.clone());
                        state.set_tailscale_host(Some(ts_addr.clone())).await;
                        if let Ok(mut g) = shared_ts_host.lock() {
                            *g = Some(ts_addr.clone());
                        }
                        logging::log_line(
                            "INFO",
                            &format!("Tailscale listener attached on http://{}", ts_addr),
                        );
                        tray_controller.refresh_status();
                        tray_controller.show_balloon(
                            "Tailscale Connected",
                            &format!("Also listening at:\nhttp://{}/manifest.json", ts_addr),
                        );
                    }
                    Err(e) => {
                        active_host = None;
                        state.set_tailscale_host(None).await;
                        if let Ok(mut g) = shared_ts_host.lock() {
                            *g = None;
                        }
                        logging::log_line(
                            "WARN",
                            &format!(
                                "Tailscale listener bind failed on {}: {} (retrying)",
                                ts_addr, e
                            ),
                        );
                        tray_controller.refresh_status();
                    }
                },
                None => {
                    active_host = None;
                    state.set_tailscale_host(None).await;
                    if let Ok(mut g) = shared_ts_host.lock() {
                        *g = None;
                    }
                    logging::log_line("INFO", "Tailscale disconnected; listening locally only.");
                    tray_controller.refresh_status();
                }
            }
        }
    });
}

fn spawn_keep_alive_loop(handle: &tokio::runtime::Handle, state: AppState) {
    handle.spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.tick().await;
        loop {
            interval.tick().await;
            let last = state.last_activity_secs();
            if last == 0 {
                continue;
            }
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            if now.saturating_sub(last) <= 15 * 60 {
                state.resolver.keep_alive().await;
            }
        }
    });
}

fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let args = Args::parse();
    cleanup_old_binaries();
    let original_exe = std::env::current_exe().ok();
    logging::log_line(
        "INFO",
        &format!(
            "Starting aftertone-plugin v{} (commit {})",
            env!("CARGO_PKG_VERSION"),
            short_sha(&current_commit())
        ),
    );

    let mut single_instance = if !args.no_tray {
        match acquire_single_instance() {
            Some(guard) => Some(guard),
            None => return Ok(()),
        }
    } else {
        None
    };

    let explicit_host = args.host.or_else(|| {
        std::env::var("AFTERTONE_PLUGIN_HOST")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    });

    let plugin_settings = load_settings();
    let tailscale_opt_in_bool = args.tailscale
        || std::env::var("AFTERTONE_PLUGIN_TAILSCALE")
            .ok()
            .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false)
        || plugin_settings.tailscale_enabled;
    let tailscale_opt_in = Arc::new(AtomicBool::new(tailscale_opt_in_bool));
    let tailscale_wake = Arc::new(Notify::new());

    let detected_tailscale = if tailscale_opt_in_bool || explicit_host.as_deref() == Some("0.0.0.0")
    {
        detect_tailscale_ip()
    } else {
        None
    };

    let primary_bind_host = explicit_host
        .clone()
        .unwrap_or_else(|| "127.0.0.1".to_string());

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    let (local_host, actual_port, tailscale_host, initial_ts_shutdown, state, app) = rt.block_on(
        async {
            let primary_addr = format!("{}:{}", primary_bind_host, args.port);
            let primary_listener = TcpListener::bind(&primary_addr).await.map_err(|e| {
                let msg = format!("Failed to bind {}: {}", primary_addr, e);
                logging::log_line("ERROR", &msg);
                msg
            })?;
            let actual_port = primary_listener.local_addr()?.port();

            let local_host = match explicit_host {
                Some(ref h) if h != "0.0.0.0" => format!("{}:{}", h, actual_port),
                _ => format!("127.0.0.1:{}", actual_port),
            };

            let mut active_ts_host: Option<String> = None;
            let mut ts_listener: Option<TcpListener> = None;

            match (&explicit_host, &detected_tailscale) {
                (Some(h), Some(ts_ip)) if h == "0.0.0.0" || h == ts_ip => {
                    active_ts_host = Some(format!("{}:{}", ts_ip, actual_port));
                }
                (None, Some(ts_ip)) if tailscale_opt_in_bool => {
                    let ts_addr = format!("{}:{}", ts_ip, actual_port);
                    match TcpListener::bind(&ts_addr).await {
                        Ok(listener) => {
                            active_ts_host = Some(ts_addr);
                            ts_listener = Some(listener);
                        }
                        Err(e) => {
                            logging::log_line(
                                "WARN",
                                &format!(
                                    "Failed to bind Tailscale address {}: {} (continuing on {})",
                                    ts_addr, e, primary_addr
                                ),
                            );
                        }
                    }
                }
                (None, None) if tailscale_opt_in_bool => {
                    logging::log_line(
                        "INFO",
                        "Tailscale access is enabled, but Tailscale is not connected; listening locally only.",
                    );
                }
                _ => {}
            }

            match &active_ts_host {
                Some(ts_host) => logging::log_line(
                    "INFO",
                    &format!(
                        "Listening on http://{} and http://{} (tailscale=true)",
                        local_host, ts_host
                    ),
                ),
                None => logging::log_line(
                    "INFO",
                    &format!(
                        "Listening on http://{} (bind={}, tailscale=false)",
                        local_host, primary_addr
                    ),
                ),
            }

            let state = AppState::new(local_host.clone())
                .with_explicit_host(explicit_host.clone())
                .with_tailscale_host(active_ts_host.clone());
            let warmup_state = state.clone();
            tokio::spawn(async move {
                warmup_state.warm_up().await;
            });

            let app = build_router(state.clone());
            let initial_ts_shutdown = if let Some(extra_listener) = ts_listener {
                let (tx, mut rx) = watch::channel(false);
                let ts_app = app.clone();
                tokio::spawn(async move {
                    let _ = axum::serve(extra_listener, ts_app)
                        .with_graceful_shutdown(async move {
                            let _ = rx.wait_for(|&stop| stop).await;
                        })
                        .await;
                });
                Some(tx)
            } else {
                None
            };
            let primary_app = app.clone();
            tokio::spawn(async move {
                let _ = axum::serve(primary_listener, primary_app).await;
            });

            Ok::<_, Box<dyn std::error::Error + Send + Sync>>((
                local_host,
                actual_port,
                active_ts_host,
                initial_ts_shutdown,
                state,
                app,
            ))
        },
    )?;

    spawn_keep_alive_loop(rt.handle(), state.clone());

    let shared_ts_host = Arc::new(Mutex::new(tailscale_host.clone()));
    let update_config =
        UpdateConfig::from_env_with_mode(args.no_auto_update, plugin_settings.app_update_mode);
    let update_in_flight = Arc::new(AtomicBool::new(false));
    let commit = current_commit();
    let commit_display = short_sha(&commit).to_string();

    let should_relaunch = if args.no_tray || !cfg!(windows) {
        println!(
            "AfterTone BitChord Addon ({}) listening on http://{}",
            commit_display, local_host
        );
        println!("Local URL:     http://{}/manifest.json", local_host);
        if let Some(ref ts_host) = tailscale_host {
            println!("Tailscale URL: http://{}/manifest.json", ts_host);
        }

        let restart_notify = Arc::new(Notify::new());
        if update_config.enabled && !cfg!(debug_assertions) {
            spawn_update_task(
                rt.handle(),
                update_config.clone(),
                Arc::clone(&update_in_flight),
                None,
                Some(Arc::clone(&restart_notify)),
                false,
            );
            spawn_ytdlp_update_task(rt.handle(), plugin_settings.ytdlp_update_mode, None, false);
        }

        if explicit_host.is_none() {
            spawn_tailscale_watcher(
                rt.handle(),
                state,
                app,
                actual_port,
                Arc::clone(&tailscale_opt_in),
                Arc::clone(&tailscale_wake),
                Arc::clone(&shared_ts_host),
                TrayController::new(),
                tailscale_host,
                initial_ts_shutdown,
            );
        }

        let restart_wait = Arc::clone(&restart_notify);
        rt.block_on(async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => false,
                _ = restart_wait.notified() => true,
            }
        })
    } else {
        let tray_controller = TrayController::new();
        if explicit_host.is_none() {
            spawn_tailscale_watcher(
                rt.handle(),
                state,
                app,
                actual_port,
                Arc::clone(&tailscale_opt_in),
                Arc::clone(&tailscale_wake),
                Arc::clone(&shared_ts_host),
                tray_controller.clone(),
                tailscale_host,
                initial_ts_shutdown,
            );
        }

        if update_config.enabled && !cfg!(debug_assertions) {
            spawn_update_task(
                rt.handle(),
                update_config.clone(),
                Arc::clone(&update_in_flight),
                Some(tray_controller.clone()),
                None,
                false,
            );
            spawn_ytdlp_update_task(
                rt.handle(),
                plugin_settings.ytdlp_update_mode,
                Some(tray_controller.clone()),
                false,
            );
        }

        let rt_handle_app = rt.handle().clone();
        let manual_cfg = UpdateConfig {
            enabled: true,
            ..update_config
        };
        let manual_in_flight = Arc::clone(&update_in_flight);
        let manual_tray_app = tray_controller.clone();
        let on_check_update = Arc::new(move || {
            let latest_mode = load_settings().app_update_mode;
            let cfg = UpdateConfig {
                mode: latest_mode,
                ..manual_cfg.clone()
            };
            spawn_update_task(
                &rt_handle_app,
                cfg,
                Arc::clone(&manual_in_flight),
                Some(manual_tray_app.clone()),
                None,
                true,
            );
        });

        let rt_handle_yt = rt.handle().clone();
        let manual_tray_yt = tray_controller.clone();
        let on_update_ytdlp = Arc::new(move || {
            let latest_mode = load_settings().ytdlp_update_mode;
            spawn_ytdlp_update_task(
                &rt_handle_yt,
                latest_mode,
                Some(manual_tray_yt.clone()),
                true,
            );
        });

        let wake_for_tray = Arc::clone(&tailscale_wake);
        let on_toggle_tailscale = Arc::new(move |_enabled: bool| {
            wake_for_tray.notify_one();
        });

        let callbacks = TrayCallbacks {
            on_check_update,
            on_update_ytdlp,
            on_toggle_tailscale,
        };

        run_tray_loop(
            &local_host,
            shared_ts_host,
            tailscale_opt_in,
            &commit_display,
            tray_controller.clone(),
            callbacks,
        );
        tray_controller.should_restart()
    };

    // Release listening port and single-instance mutex before relaunching the updated binary.
    drop(rt);
    drop(single_instance.take());

    if should_relaunch {
        std::thread::sleep(Duration::from_millis(200));
        if let Some(exe) = original_exe {
            let _ = spawn_relaunch(&exe);
        }
    }

    Ok(())
}
