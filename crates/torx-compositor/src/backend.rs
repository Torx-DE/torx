//! The winit (nested) backend: event loop, frame loop, dmabuf, IPC wiring.
//! Ported from anvil's winit path.

use std::{
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

use smithay::{
    backend::{
        egl::EGLDevice,
        renderer::{
            damage::OutputDamageTracker,
            gles::GlesRenderer,
            ImportDma, ImportMemWl,
        },
        winit::{self, WinitEvent, WinitGraphicsBackend},
        SwapBuffersError,
    },
    delegate_dmabuf,
    input::keyboard::LedState,
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::{
        calloop::EventLoop,
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
        wayland_server::{protocol::wl_surface, Display},
        winit::platform::pump_events::PumpStatus,
    },
    utils::Transform,
    wayland::{
        dmabuf::{DmabufFeedback, DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier},
        presentation::Refresh,
    },
};
use tracing::{error, info, warn};

use crate::{
    chrome,
    input::process_input_event_windowed,
    render::CLEAR_COLOR,
    state::{take_presentation_feedback, update_primary_scanout_output, Backend as StateBackend, TorxState},
};

pub const OUTPUT_NAME: &str = "winit";

pub struct WinitData {
    pub backend: WinitGraphicsBackend<GlesRenderer>,
    pub damage_tracker: OutputDamageTracker,
    pub dmabuf_state: (DmabufState, DmabufGlobal, Option<DmabufFeedback>),
    pub full_redraw: u8,
}

impl DmabufHandler for TorxState {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        match &mut self.backend_data {
            crate::state::BackendData::Winit(w) => &mut w.dmabuf_state.0,
            _ => unreachable!("dmabuf only exists on the winit backend"),
        }
    }

    fn dmabuf_imported(&mut self, _global: &DmabufGlobal, dmabuf: smithay::backend::allocator::dmabuf::Dmabuf, notifier: ImportNotifier) {
        if crate::winit_data!(self)
            .backend
            .renderer()
            .import_dmabuf(&dmabuf, None)
            .is_ok()
        {
            let _ = notifier.successful::<TorxState>();
        } else {
            notifier.failed();
        }
    }
}
delegate_dmabuf!(TorxState);

impl crate::state::Backend for WinitData {
    fn seat_name(&self) -> String {
        String::from("winit")
    }
    fn reset_buffers(&mut self, _output: &Output) {
        self.full_redraw = 4;
    }
    fn early_import(&mut self, _surface: &wl_surface::WlSurface) {}
    fn update_led_state(&mut self, _led_state: LedState) {}
}

pub fn run_winit() {
    let mut event_loop = EventLoop::try_new().unwrap();
    let display = Display::new().unwrap();
    let mut display_handle = display.handle();

    let (mut backend, mut winit) = match winit::init::<GlesRenderer>() {
        Ok(ret) => ret,
        Err(err) => {
            error!("failed to initialize the winit backend: {err}");
            error!("torx must run inside an existing Wayland or X11 session (nested), or on a TTY once the DRM backend lands");
            std::process::exit(1);
        }
    };
    let size = backend.window_size();

    let mode = Mode {
        size,
        refresh: 60_000,
    };
    let output = Output::new(
        OUTPUT_NAME.to_string(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "Torx".into(),
            model: "winit".into(),
        },
    );
    let _global = output.create_global::<TorxState>(&display.handle());
    output.change_current_state(Some(mode), Some(Transform::Flipped180), None, Some((0, 0).into()));
    output.set_preferred(mode);

    let render_node = EGLDevice::device_for_display(backend.renderer().egl_context().display())
        .and_then(|device| device.try_get_render_node());

    let dmabuf_default_feedback = match render_node {
        Ok(Some(node)) => {
            let dmabuf_formats = backend.renderer().dmabuf_formats();
            let feedback = DmabufFeedbackBuilder::new(node.dev_id(), dmabuf_formats)
                .build()
                .unwrap();
            Some(feedback)
        }
        Ok(None) => {
            warn!("failed to query render node, dmabuf will use v3");
            None
        }
        Err(err) => {
            warn!(?err, "failed to get EGL device, dmabuf will use v3");
            None
        }
    };

    let dmabuf_state = if let Some(default_feedback) = dmabuf_default_feedback {
        let mut dmabuf_state = DmabufState::new();
        let dmabuf_global = dmabuf_state.create_global_with_default_feedback::<TorxState>(
            &display.handle(),
            &default_feedback,
        );
        (dmabuf_state, dmabuf_global, Some(default_feedback))
    } else {
        let dmabuf_formats = backend.renderer().dmabuf_formats();
        let mut dmabuf_state = DmabufState::new();
        let dmabuf_global = dmabuf_state.create_global::<TorxState>(&display.handle(), dmabuf_formats);
        (dmabuf_state, dmabuf_global, None)
    };


    // IPC channel before state init so the state can hold the receiver.
    let (ipc_tx, ipc_rx) = calloop::channel::channel::<crate::state::CompositorEvent>();
    let quit_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let data = WinitData {
        backend,
        damage_tracker: OutputDamageTracker::from_output(&output),
        dmabuf_state,
        full_redraw: 0,
    };
    let mut state = TorxState::init(display, event_loop.handle(), crate::state::BackendData::Winit(data), quit_flag.clone());
    state.started = std::time::Instant::now();
    state.output = Some(output.clone());
    state.ipc_rx = Some(ipc_rx);

    state
        .shm_state
        .update_formats(crate::winit_data!(state).backend.renderer().shm_formats());
    state.space.map_output(&output, (0, 0));

    // IPC server on its own thread; events flow through the calloop channel.
    crate::ipc::spawn(ipc_tx, quit_flag.clone());

    info!("initialization complete: starting the main loop");
    info!("wayland socket: WAYLAND_DISPLAY={}", state.socket_name());

    while state.running.load(Ordering::SeqCst) {
        let status = winit.dispatch_new_events(|event| match event {
            WinitEvent::Resized { size, .. } => {
                let output = state.space.outputs().next().unwrap().clone();
                state.space.map_output(&output, (0, 0));
                let mode = Mode {
                    size,
                    refresh: 60_000,
                };
                output.change_current_state(Some(mode), None, None, None);
                output.set_preferred(mode);
                StateBackend::reset_buffers(crate::winit_data!(state), &output);
                // The EGL surface is re-sized inside bind(); queue the
                // next frame so it happens immediately, not on the next
                // random input event.
                crate::winit_data!(state).backend.window().request_redraw();
            }
            WinitEvent::Input(event) => {
                process_input_event_windowed(&mut state, event, OUTPUT_NAME);
            }
            _ => (),
        });

        // Drive the loop with redraw requests: without them the loop only
        // wakes on input/IPC events and clients get no frame callbacks
        // while it sleeps, so apps visibly freeze until the next mouse
        // move. A redraw request paces us at the parent's vsync.
        if state.running.load(Ordering::SeqCst) {
            crate::winit_data!(state).backend.window().request_redraw();
        }

        if let PumpStatus::Exit(_) = status {
            state.running.store(false, Ordering::SeqCst);
            break;
        }

        // IPC events (drain under the shared borrow, handle after).
        let mut ipc_events = Vec::new();
        if let Some(rx) = &state.ipc_rx {
            while let Ok(ev) = rx.try_recv() {
                ipc_events.push(ev);
            }
        }
        for ev in ipc_events {
            crate::input::handle_compositor_event(&mut state, ev);
        }

        // Window hygiene + shell state (texture upload happens inside the
        // render bind, where the mutable renderer lives).
        crate::shell::cleanup_windows(&mut state);
        chrome::update_shell_state(&mut state);

        // Drawing
        {
            let now = state.clock.now();
            let frame_target = now
                + output
                    .current_mode()
                    .map(|mode| Duration::from_secs_f64(1_000f64 / mode.refresh as f64))
                    .unwrap_or_default();
            let scale = smithay::utils::Scale::from(output.current_scale().fractional_scale());

            // Chrome textures refresh before bind: a short mutable borrow
            // of the renderer next to immutable state fields (disjoint).
            let new_chrome = {
                let renderer = crate::winit_data!(state).backend.renderer();
                let previous = state.last_chrome.as_ref();
                let out = state.output.clone();
                out.as_ref().and_then(|o| {
                    chrome::rebuild_chrome(
                        &state.ui,
                        &state.shell_state,
                        &state.config,
                        &state.sheet,
                        o,
                        previous,
                        renderer,
                    )
                })
            };
            if let Some(frame) = new_chrome {
                // Measured menu-title positions feed the next rebuild's
                // dropdown alignment (kept on the shell state).
                if let Some(offsets) = frame.menu_offsets {
                    state.shell_state.menu_offsets = offsets;
                }
                state.last_chrome = Some(frame);
            }

            crate::winit_data!(state).full_redraw = crate::winit_data!(state).full_redraw.saturating_sub(1);
            let full_redraw_now = crate::winit_data!(state).full_redraw;

            // A minimized/occluded nested window makes the EGL surface
            // queries fail (EGL_BAD_SURFACE spam); skip the frame BEFORE
            // touching the surface, including the buffer_age query.
            let minimized = crate::winit_data!(state).backend.window().is_minimized().unwrap_or(false);
            if !minimized {
            let age = if full_redraw_now > 0 {
                0
            } else {
                crate::winit_data!(state).backend.buffer_age().unwrap_or(0)
            };
            let w = crate::winit_data!(state);
            let render_res = w.backend.bind().and_then(|(renderer, mut fb)| {
                // Inside bind(): granular field borrows only, never
                // &mut state as a whole (the renderer borrows the backend).
                let pointer_loc = state.pointer.current_location();
                let cursor = crate::render::cursor_elements(
                    &mut state.cursor_status,
                    pointer_loc,
                    renderer,
                    scale,
                );
                let mut elements: Vec<
                    crate::render::OutputRenderElements<GlesRenderer, crate::element::WindowRenderElement>,
                > = cursor.into_iter().map(crate::render::OutputRenderElements::from).collect();

                let chrome = state.last_chrome.as_ref();
                elements.extend(crate::render::gather_elements(
                    &output,
                    &state.space,
                    &state.fullscreen,
                    chrome,
                    renderer,
                ));

                let damage_tracker = &mut w.damage_tracker;
                damage_tracker
                    .render_output(renderer, &mut fb, age, &elements, CLEAR_COLOR)
                    .map_err(|err| match err {
                        smithay::backend::renderer::damage::Error::Rendering(err) => err.into(),
                        _ => unreachable!(),
                    })
            });

            match render_res {
                Ok(render_output_result) => {
                    let has_rendered = render_output_result.damage.is_some();
                    if let Some(damage) = render_output_result.damage {
                        if let Err(err) = w.backend.submit(Some(damage)) {
                            warn!("failed to submit buffer: {err}");
                        }
                    }

                    let states = render_output_result.states;
                    if has_rendered {
                        update_primary_scanout_output(&state, &output, &states);
                        let mut output_presentation_feedback =
                            take_presentation_feedback(&output, &state.space, &states);
                        output_presentation_feedback.presented(
                            frame_target,
                            output
                                .current_mode()
                                .map(|mode| Refresh::fixed(Duration::from_secs_f64(1_000f64 / mode.refresh as f64)))
                                .unwrap_or(Refresh::Unknown),
                            0,
                            wp_presentation_feedback::Kind::Vsync,
                        );
                    }

                    // Frame callbacks so clients keep drawing.
                    crate::state::post_repaint_windowed(&mut state, &output, frame_target, &states);
                }
                Err(SwapBuffersError::ContextLost(err)) => {
                    error!("critical rendering error: {err}");
                    state.running.store(false, Ordering::SeqCst);
                }
                Err(err) => warn!("rendering error: {err}"),
            }
            }
        }

        let result = event_loop.dispatch(Some(Duration::from_millis(1)), &mut state);
        if result.is_err() {
            state.running.store(false, Ordering::SeqCst);
        } else {
            state.space.refresh();
            state.popups.cleanup();
            display_handle.flush_clients().unwrap();
        }
    }

    info!("torx session ended");
    quit_flag.store(true, Ordering::SeqCst);
    std::fs::remove_file(torx_ipc::socket::socket_path()).ok();
}
