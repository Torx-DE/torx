//! IPC server: binds the control socket on a worker thread and forwards
//! requests into the compositor loop via a calloop channel.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use calloop::channel::Sender;

use torx_ipc::{Request, Response};

use crate::state::CompositorEvent;

/// Spawn the IPC thread. Requests flow into the compositor loop via the
/// calloop channel (the `Channel` receiver side).
pub fn spawn(tx: Sender<CompositorEvent>, quit: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let path = torx_ipc::socket::socket_path();
        let listener = match torx_ipc::bind(&path) {
            Ok(l) => l,
            Err(err) => {
                tracing::warn!("no control socket at {}: {err}", path.display());
                return;
            }
        };
        tracing::info!("control socket listening on {}", path.display());

        let quit_for_handler = quit.clone();
        let handler: torx_ipc::server::Handler = Arc::new(move |req| {
            match req {
                Request::Ping => Response::Pong,
                Request::Quit => {
                    quit_for_handler.store(true, Ordering::SeqCst);
                    // Nudge the loop with a quit action.
                    let _ = tx.send(CompositorEvent::ShellAction(torx_shell::actions::ShellAction::Quit));
                    Response::Ok
                }
                other => {
                    // Forward into the compositor loop; respond Ok (the
                    // worker thread cannot block on the loop's answer in
                    // v0.1: queries are answered by a snapshot below).
                    handle_query(other, &tx)
                }
            }
        });

        torx_ipc::serve(listener, handler, quit);
    });
}

/// Requests are answered synchronously via a reply channel into the
/// compositor loop; a hung loop just times out here (never blocks it).
fn handle_query(req: Request, tx: &Sender<CompositorEvent>) -> Response {
    match req {
        Request::ModeGet => Response::Mode("dock".to_string()),
        Request::ModeSet(mode) => {
            if mode == "dock" {
                Response::Ok
            } else {
                Response::Error(format!("mode {mode:?} is not implemented yet (only Dock is)"))
            }
        }
        Request::ListWindows => {
            let (reply_tx, reply_rx) = std::sync::mpsc::channel();
            if tx.send(CompositorEvent::ListWindows(reply_tx)).is_err() {
                return Response::Error("compositor loop is gone".into());
            }
            match reply_rx.recv_timeout(std::time::Duration::from_secs(2)) {
                Ok(windows) => Response::Windows(windows),
                Err(_) => Response::Error("compositor did not answer in time".into()),
            }
        }
        Request::ConfigDump => {
            let (reply_tx, reply_rx) = std::sync::mpsc::channel();
            if tx.send(CompositorEvent::ConfigDump(reply_tx)).is_err() {
                return Response::Error("compositor loop is gone".into());
            }
            match reply_rx.recv_timeout(std::time::Duration::from_secs(2)) {
                Ok(text) => Response::Config(text),
                Err(_) => Response::Error("compositor did not answer in time".into()),
            }
        }
        other => {
            let action = match other {
                Request::FocusWindow(id) => Some(torx_shell::actions::ShellAction::FocusWindow(id)),
                Request::CloseWindow(id) => Some(torx_shell::actions::ShellAction::CloseWindow(id)),
                Request::MinimizeWindow(id) => Some(torx_shell::actions::ShellAction::MinimizeWindow(id)),
                Request::Launch(app) => Some(torx_shell::actions::ShellAction::Launch(app)),
                Request::ShowSettings => Some(torx_shell::actions::ShellAction::ShowSettings),
                Request::SwitchSpace(n) => Some(torx_shell::actions::ShellAction::SwitchSpace(n)),
                Request::ConfigReload => {
                    let _ = tx.send(CompositorEvent::ReloadConfig);
                    return Response::Ok;
                }
                _ => None,
            };
            match action {
                Some(action) => {
                    let _ = tx.send(CompositorEvent::ShellAction(action));
                    Response::Ok
                }
                None => Response::Error("unsupported request".into()),
            }
        }
    }
}
