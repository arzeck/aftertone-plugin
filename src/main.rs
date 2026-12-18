#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use clap::Parser;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Notify;

use aftertone_plugin::logging;
use aftertone_plugin::network::detect_tailscale_ip;
use aftertone_plugin::server::{build_router, AppState};
use aftertone_plugin::tray::{acquire_single_instance, run_tray_loop, TrayController};
use aftertone_plugin::updater::{
    check_and_apply_update, cleanup_old_binaries, current_commit, short_sha, spawn_relaunch,
    UpdateConfig, UpdateOutcome,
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
        let outcome = check_and_apply_update(&config, &in_flight, move |title, body| {
            if let Some(ref tc) = tray_for_notify {
                tc.show_balloon(title, body);
            } else {
                println!("[updater] {}: {}", title, body);
            }
        })
        .await;

        match outcome {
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

    let tailscale_opt_in = args.tailscale
        || std::env::var("AFTERTONE_PLUGIN_TAILSCALE")
            .ok()
            .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false);

    let detected_tailscale = if tailscale_opt_in || explicit_host.as_deref() == Some("0.0.0.0") {
        detect_tailscale_ip()
    } else {
        None
    };

    let bind_host = match explicit_host {
        Some(ref h) => h.clone(),
        None if tailscale_opt_in => match detected_tailscale {
            Some(ref ts_ip) => ts_ip.clone(),
            None => "127.0.0.1".to_string(),
        },
        None => "127.0.0.1".to_string(),
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    let (advertised_host, is_tailscale) = rt.block_on(async {
        let bind_addr = format!("{}:{}", bind_host, args.port);
        let listener = TcpListener::bind(&bind_addr).await.map_err(|e| {
            let msg = format!("Failed to bind {}: {}", bind_addr, e);
            logging::log_line("ERROR", &msg);
            msg
        })?;
        let actual_port = listener.local_addr()?.port();

        let (advertised_host, tailscale_host) = match (explicit_host, detected_tailscale) {
            (Some(h), Some(ts_ip)) if h == "0.0.0.0" || h == ts_ip => {
                let ts = format!("{}:{}", ts_ip, actual_port);
                (ts.clone(), Some(ts))
            }
            (Some(h), _) => (format!("{}:{}", h, actual_port), None),
            (None, Some(ts_ip)) if tailscale_opt_in => {
                let ts = format!("{}:{}", ts_ip, actual_port);
                (ts.clone(), Some(ts))
            }
            (None, _) => (format!("127.0.0.1:{}", actual_port), None),
        };

        let is_ts = tailscale_host.is_some();
        logging::log_line(
            "INFO",
            &format!(
                "Listening on http://{} (bind={}, tailscale={})",
                advertised_host, bind_addr, is_ts
            ),
        );
        let state = AppState::new(advertised_host.clone()).with_tailscale_host(tailscale_host);
        let warmup_state = state.clone();
        tokio::spawn(async move {
            warmup_state.warm_up().await;
        });

        let app = build_router(state);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Ok::<_, Box<dyn std::error::Error + Send + Sync>>((advertised_host, is_ts))
    })?;

    let update_config = UpdateConfig::from_env(args.no_auto_update);
    let update_in_flight = Arc::new(AtomicBool::new(false));
    let commit = current_commit();
    let commit_display = short_sha(&commit).to_string();

    let should_relaunch = if args.no_tray || !cfg!(windows) {
        println!(
            "AfterTone BitChord Addon ({}) listening on http://{}",
            commit_display, advertised_host
        );
        println!(
            "Add this URL in BitChord -> Settings -> Addons: http://{}/manifest.json",
            advertised_host
        );

        let restart_notify = Arc::new(Notify::new());
        if update_config.enabled && !cfg!(debug_assertions) {
            spawn_update_task(
                rt.handle(),
                update_config,
                Arc::clone(&update_in_flight),
                None,
                Some(Arc::clone(&restart_notify)),
                false,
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
        if update_config.enabled && !cfg!(debug_assertions) {
            spawn_update_task(
                rt.handle(),
                update_config.clone(),
                Arc::clone(&update_in_flight),
                Some(tray_controller.clone()),
                None,
                false,
            );
        }

        let rt_handle = rt.handle().clone();
        let manual_cfg = UpdateConfig {
            enabled: true,
            ..update_config
        };
        let manual_in_flight = Arc::clone(&update_in_flight);
        let manual_tray = tray_controller.clone();
        let on_check_update = Arc::new(move || {
            spawn_update_task(
                &rt_handle,
                manual_cfg.clone(),
                Arc::clone(&manual_in_flight),
                Some(manual_tray.clone()),
                None,
                true,
            );
        });

        run_tray_loop(
            &advertised_host,
            is_tailscale,
            &commit_display,
            tray_controller.clone(),
            on_check_update,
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
