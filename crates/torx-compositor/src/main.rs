//! Entry point: parse args, init logging, run the winit (nested) backend.
//!
//! Torx v0.1 runs nested inside an existing Wayland/X11 session, which is
//! the safe way to test a compositor. A native TTY/DRM backend comes later.

mod backend;
mod backend_drm;
mod blur;
mod chrome;
mod element;
mod grabs;
mod input;
mod ipc;
mod render;
mod rounded;
mod shell;
mod state;
mod ui;

use tracing_subscriber::EnvFilter;

fn main() {
    // Logging: TORX_LOG=debug style filters, default info.
    if let Ok(filter) = EnvFilter::try_from_default_env() {
        tracing_subscriber::fmt().compact().with_env_filter(filter).init();
    } else {
        tracing_subscriber::fmt()
            .compact()
            .with_env_filter(EnvFilter::new("info,winit=warn"))
            .init();
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("--winit") => {
            tracing::info!("Torx starting with the winit (nested) backend");
            backend::run_winit();
        }
        Some("--drm") => {
            tracing::info!("Torx starting with the native DRM backend");
            backend_drm::run_udev();
        }
        Some("--version") => {
            println!("torx {} (Torx Desktop Environment)", env!("CARGO_PKG_VERSION"));
        }
        Some("--dry-run") => {
            // Load config + fonts and exit, a CI/build sanity check that
            // needs no display.
            let config = torx_config::load();
            match &config.warning {
                Some(err) => {
                    tracing::warn!("config problem: {err}: using built-in defaults");
                }
                None => tracing::info!("config ok from {}", match &config.source {
                    torx_config::loader::Source::Builtin => "<builtin>".to_string(),
                    torx_config::loader::Source::File(p) => p.display().to_string(),
                }),
            }
            let _ = ui::UiEngine::new();
            println!("torx --dry-run ok");
        }
        Some(other) => {
            eprintln!("unknown argument: {other}");
            eprintln!("usage: torx [--winit] [--drm] | --version | --dry-run");
            std::process::exit(2);
        }
    }
}
