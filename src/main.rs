#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use clap::Parser;
use tokio::net::TcpListener;

use aftertone_plugin::network::detect_tailscale_ip;
use aftertone_plugin::server::{build_router, AppState};
use aftertone_plugin::tray::{acquire_single_instance, run_tray_loop};

#[derive(Parser, Debug)]
#[command(name = "aftertone-plugin", version, about = "BitChord Addon powered by AfterTone")]
struct Args {
    /// Host address to bind to (auto-detects Tailscale when omitted)
    #[arg(long)]
    host: Option<String>,

    /// Port to listen on
    #[arg(short, long, default_value_t = default_port_arg())]
    port: u16,

    /// Run headless without the Windows system tray icon
    #[arg(long)]
    no_tray: bool,
}

fn default_port_arg() -> u16 {
    std::env::var("AFTERTONE_PLUGIN_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(59876)
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let args = Args::parse();

    let _single_instance = if !args.no_tray {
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

    let detected_tailscale = detect_tailscale_ip();
    let bind_host = match explicit_host {
        Some(ref h) => h.clone(),
        None if detected_tailscale.is_some() => "0.0.0.0".to_string(),
        None => "127.0.0.1".to_string(),
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    let (advertised_host, is_tailscale, listener) = rt.block_on(async {
        let bind_addr = format!("{}:{}", bind_host, args.port);
        let listener = TcpListener::bind(&bind_addr).await?;
        let actual_port = listener.local_addr()?.port();

        let (advertised_host, tailscale_host) = match (explicit_host, detected_tailscale) {
            (Some(h), Some(ts_ip)) if h == "0.0.0.0" || h == ts_ip => {
                let ts = format!("{}:{}", ts_ip, actual_port);
                (ts.clone(), Some(ts))
            }
            (Some(h), _) => (format!("{}:{}", h, actual_port), None),
            (None, Some(ts_ip)) => {
                let ts = format!("{}:{}", ts_ip, actual_port);
                (ts.clone(), Some(ts))
            }
            (None, None) => (format!("127.0.0.1:{}", actual_port), None),
        };

        let is_ts = tailscale_host.is_some();
        let state =
            AppState::new(advertised_host.clone()).with_tailscale_host(tailscale_host);
        let warmup_state = state.clone();
        tokio::spawn(async move {
            warmup_state.warm_up().await;
        });

        let app = build_router(state);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Ok::<_, Box<dyn std::error::Error + Send + Sync>>((advertised_host, is_ts, ()))
    })?;
    let _ = listener;

    if args.no_tray || !cfg!(windows) {
        println!("AfterTone BitChord Addon listening on http://{}", advertised_host);
        println!(
            "Add this URL in BitChord -> Settings -> Addons: http://{}/manifest.json",
            advertised_host
        );
        rt.block_on(tokio::signal::ctrl_c())?;
    } else {
        run_tray_loop(&advertised_host, is_tailscale);
    }

    Ok(())
}
