//! The native DRM/KMS backend: runs Torx as a real login session (SDDM,
//! greetd, or any display manager starts it on a TTY). Session handling
//! via libseat, GPU setup via GBM/EGL, input via libinput; ported from
//! anvil's udev path and slimmed to a single GPU.

use std::{
    collections::HashMap,
    io,
    path::Path,
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

use smithay::{
    backend::{
        allocator::{
            format::FormatSet,
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
            Fourcc, Modifier,
        },
        drm::{
            compositor::{DrmCompositor, FrameFlags},
            exporter::gbm::GbmFramebufferExporter,
            output::{DrmOutput, DrmOutputManager, DrmOutputRenderElements},
            CreateDrmNodeError, DrmDevice, DrmDeviceFd, DrmError, DrmEvent,
            DrmEventMetadata, DrmEventTime, DrmNode, DrmAccessError, NodeType,
        },
        egl::{context::ContextPriority, EGLContext, EGLDevice, EGLDisplay},
        input::InputEvent,
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        renderer::{gles::GlesRenderer, ImportMemWl},
        session::{
            libseat::{self, LibSeatSession},
            Event as SessionEvent, Session,
        },
        udev::{all_gpus, primary_gpu, UdevBackend, UdevEvent},
        SwapBuffersError,
    },
    desktop::utils::OutputPresentationFeedback,
    output::{Mode as WlMode, Output, PhysicalProperties},
    reexports::{
        calloop::{
            timer::{TimeoutAction, Timer},
            EventLoop, RegistrationToken,
        },
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
        drm::{
            control::{connector, crtc, Device, ModeTypeFlags},
            Device as _,
        },
        input::{DeviceCapability, Libinput},
        rustix::fs::OFlags,
        wayland_server::{backend::GlobalId, Display},
    },
    utils::{DeviceFd, Monotonic, Time},
    wayland::presentation::Refresh,
};
use tracing::{error, info, warn};
use smithay::backend::egl::Error as EglError;

use crate::{
    chrome,
    input::process_input_event_windowed,
    render::CLEAR_COLOR,
    state::{take_presentation_feedback, update_primary_scanout_output, Backend as StateBackend, TorxState},
};

// 8-bit formats only: widely supported and enough for v0.1.
const SUPPORTED_FORMATS: &[Fourcc] = &[Fourcc::Abgr8888, Fourcc::Argb8888];

pub type GbmDrmCompositor = DrmCompositor<
    GbmAllocator<DrmDeviceFd>,
    GbmDevice<DrmDeviceFd>,
    Option<OutputPresentationFeedback>,
    DrmDeviceFd,
>;
pub type DrmOutputT = DrmOutput<
    GbmAllocator<DrmDeviceFd>,
    GbmFramebufferExporter<DrmDeviceFd>,
    Option<OutputPresentationFeedback>,
    DrmDeviceFd,
>;
pub type OutputManagerT = DrmOutputManager<
    GbmAllocator<DrmDeviceFd>,
    GbmFramebufferExporter<DrmDeviceFd>,
    Option<OutputPresentationFeedback>,
    DrmDeviceFd,
>;

/// Identifies which DRM device + crtc an output belongs to.
#[derive(Debug, PartialEq)]
pub struct UdevOutputId {
    pub device_id: DrmNode,
    pub crtc: crtc::Handle,
}

pub struct SurfaceData {
    dh: smithay::reexports::wayland_server::DisplayHandle,
    global: Option<GlobalId>,
    output: Output,
    drm_output: DrmOutputT,
    last_presentation_time: Option<Time<Monotonic>>,
}

impl Drop for SurfaceData {
    fn drop(&mut self) {
        if let Some(global) = self.global.take() {
            self.dh.remove_global::<TorxState>(global);
        }
    }
}

pub struct DeviceData {
    surfaces: HashMap<crtc::Handle, SurfaceData>,
    drm_output_manager: OutputManagerT,
    /// Connector state from the last scan (connector -> assigned crtc).
    known: HashMap<connector::Handle, Option<crtc::Handle>>,
    render_node: Option<DrmNode>,
    registration_token: RegistrationToken,
}

pub struct UdevData {
    pub session: LibSeatSession,
    pub seat_name: String,
    primary_gpu: DrmNode,
    /// One GLES renderer over the seat's GBM device; created during
    /// device_added (needs the open DRM fd first).
    renderer: Option<GlesRenderer>,
    devices: HashMap<DrmNode, DeviceData>,
    keyboards: Vec<smithay::reexports::input::Device>,
}

impl crate::state::Backend for UdevData {
    fn seat_name(&self) -> String {
        self.session.seat()
    }

    fn reset_buffers(&mut self, output: &Output) {
        if let Some(id) = output.user_data().get::<UdevOutputId>() {
            if let Some(device) = self.devices.get_mut(&id.device_id) {
                if let Some(surface) = device.surfaces.get_mut(&id.crtc) {
                    surface.drm_output.reset_buffers();
                }
            }
        }
    }

    fn early_import(&mut self, _surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface) {}

    fn update_led_state(&mut self, led_state: smithay::input::keyboard::LedState) {
        for keyboard in self.keyboards.iter_mut() {
            keyboard.led_update(led_state.into());
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum DeviceAddError {
    #[error("Failed to open device using libseat: {0}")]
    DeviceOpen(libseat::Error),
    #[error("Failed to initialize drm device: {0}")]
    DrmDevice(DrmError),
    #[error("Failed to initialize gbm device: {0}")]
    GbmDevice(std::io::Error),
    #[error("Failed to access drm node: {0}")]
    DrmNode(CreateDrmNodeError),
    #[error("Failed to initialize EGL: {0}")]
    Egl(EglError),
    #[error("Renderer error: {0}")]
    Renderer(String),
}

pub fn run_udev() {
    let mut event_loop = EventLoop::try_new().unwrap();
    let display = Display::new().unwrap();
    let mut display_handle = display.handle();

    // Session: libseat hands us the DRM devices and the seat; pause/
    // activate events drive suspend/resume (VT switches, SDDM handover).
    let (session, notifier) = match LibSeatSession::new() {
        Ok(ret) => ret,
        Err(err) => {
            error!("Could not initialize a session: {}", err);
            std::process::exit(1);
        }
    };

    let primary_gpu = if let Ok(var) = std::env::var("TORX_DRM_DEVICE") {
        DrmNode::from_path(var).expect("Invalid drm device path")
    } else {
        primary_gpu(session.seat())
            .unwrap()
            .and_then(|x| DrmNode::from_path(x).ok()?.node_with_type(NodeType::Render)?.ok())
            .unwrap_or_else(|| {
                all_gpus(session.seat())
                    .unwrap()
                    .into_iter()
                    .find_map(|x| DrmNode::from_path(x).ok())
                    .expect("No GPU!")
            })
    };
    info!("Using {} as primary gpu.", primary_gpu);

    let seat_name = session.seat();
    let udev_backend = match UdevBackend::new(&seat_name) {
        Ok(ret) => ret,
        Err(err) => {
            error!(error = ?err, "Failed to initialize udev backend");
            std::process::exit(1);
        }
    };

    // IPC channel before state init so the state can hold the receiver.
    let (ipc_tx, ipc_rx) = calloop::channel::channel::<crate::state::CompositorEvent>();
    let quit_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let udev = UdevData {
        session,
        seat_name: seat_name.clone(),
        primary_gpu,
        renderer: None,
        devices: HashMap::new(),
        keyboards: Vec::new(),
    };
    let mut state = TorxState::init(
        display,
        event_loop.handle(),
        crate::state::BackendData::Udev(udev),
        quit_flag.clone(),
    );
    state.started = std::time::Instant::now();
    state.ipc_rx = Some(ipc_rx);

    let mut libinput_context = Libinput::new_with_udev::<LibinputSessionInterface<LibSeatSession>>(
        crate::udev_data!(state).session.clone().into(),
    );
    libinput_context.udev_assign_seat(&state.seat_name).unwrap();
    let libinput_backend = LibinputInputBackend::new(libinput_context.clone());

    event_loop
        .handle()
        .insert_source(libinput_backend, move |mut event, _, state: &mut TorxState| {
            if let InputEvent::DeviceAdded { device } = &mut event {
                if device.has_capability(DeviceCapability::Keyboard) {
                    if let Some(led_state) = state.seat.get_keyboard().map(|k| k.led_state()) {
                        device.led_update(led_state.into());
                    }
                    {
                let udev = crate::udev_data!(state);
                        udev.keyboards.push(device.clone());
                    }
                }
            } else if let InputEvent::DeviceRemoved { ref device } = event {
                if device.has_capability(DeviceCapability::Keyboard) {
                    {
                let udev = crate::udev_data!(state);
                        udev.keyboards.retain(|item| item != device);
                    }
                }
            }
            let output_name = state
                .space
                .outputs()
                .next()
                .map(|o| o.name())
                .unwrap_or_else(|| "drm".to_string());
            process_input_event_windowed(state, event, &output_name);
        })
        .unwrap();

    event_loop
        .handle()
        .insert_source(notifier, move |event, _, state: &mut TorxState| match event {
            SessionEvent::PauseSession => {
                libinput_context.suspend();
                info!("pausing session");
                {
                let udev = crate::udev_data!(state);
                    for device in udev.devices.values_mut() {
                        device.drm_output_manager.pause();
                    }
                }
            }
            SessionEvent::ActivateSession => {
                info!("resuming session");
                if let Err(err) = libinput_context.resume() {
                    error!("Failed to resume libinput context: {:?}", err);
                }
                {
                let udev = crate::udev_data!(state);
                    let nodes: Vec<DrmNode> = udev.devices.keys().copied().collect();
                    for node in nodes {
                        if let Some(device) = udev.devices.get_mut(&node) {
                            if let Err(err) = device.drm_output_manager.activate(false) {
                                error!("failed to activate drm backend: {err}");
                            }
                        }
                        let handle = state.handle.clone();
                        handle.insert_idle(move |state: &mut TorxState| {
                            render(state, node, None, state.clock.now());
                        });
                    }
                }
            }
        })
        .unwrap();

    // Wire the IPC channel into the loop (torxctl commands).
    if let Some(rx) = state.ipc_rx.take() {
        event_loop
            .handle()
            .insert_source(rx, move |event, _, state: &mut TorxState| {
                if let calloop::channel::Event::Msg(ev) = event {
                    crate::input::handle_compositor_event(state, ev);
                }
            })
            .unwrap();
    }

    // Initialize the primary GPU device; additional devices are skipped
    // in v0.1 (single-GPU compositing).
    let mut initialized = false;
    let mut primary_path = None;
    for (device_id, path) in udev_backend.device_list() {
        let Ok(node) = DrmNode::from_dev_id(device_id) else { continue };
        let is_primary = node == primary_gpu
            || node
                .dev_id()
                .eq(&primary_gpu.dev_id());
        if is_primary {
            primary_path = Some(path.clone());
            initialized = true;
            break;
        }
    }
    if !initialized {
        error!("No DRM device available for the seat");
        std::process::exit(1);
    }
    let path = primary_path.unwrap();
    if let Err(err) = state.device_added(primary_gpu, &path) {
        error!("Failed to initialize the DRM device: {err}");
        std::process::exit(1);
    }

    event_loop
        .handle()
        .insert_source(udev_backend, move |event, _, state: &mut TorxState| match event {
            UdevEvent::Added { device_id, path } => {
                if let Ok(node) = DrmNode::from_dev_id(device_id) {
                    if node != primary_gpu && node.dev_id() != primary_gpu.dev_id() {
                        info!("Skipping non-primary DRM device {device_id}");
                        return;
                    }
                    if let Err(err) = state.device_added(node, &path) {
                        error!("Skipping device {device_id}: {err}");
                    }
                }
            }
            UdevEvent::Changed { device_id } => {
                if let Ok(node) = DrmNode::from_dev_id(device_id) {
                    state.device_changed(node)
                }
            }
            UdevEvent::Removed { device_id } => {
                if let Ok(node) = DrmNode::from_dev_id(device_id) {
                    state.device_removed(node)
                }
            }
        })
        .unwrap();

    // Expose the session socket for the login session.
    info!("initialization complete: starting the main loop");
    info!("wayland socket: WAYLAND_DISPLAY={}", state.socket_name());

    while state.running.load(Ordering::SeqCst) {
        let result = event_loop.dispatch(Some(Duration::from_millis(16)), &mut state);
        if result.is_err() {
            state.running.store(false, Ordering::SeqCst);
        } else {
            state.space.refresh();
            state.popups.cleanup();
            display_handle.flush_clients().unwrap();
            crate::shell::cleanup_windows(&mut state);
            chrome::update_shell_state(&mut state);
        }
    }

    info!("torx session ended");
    state.quit_flag.store(true, Ordering::SeqCst);
    std::fs::remove_file(torx_ipc::socket::socket_path()).ok();
}

impl TorxState {
    fn device_added(&mut self, node: DrmNode, path: &Path) -> Result<(), DeviceAddError> {
        let udev = crate::udev_data!(self);
        let fd = udev
            .session
            .open(
                path,
                OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
            )
            .map_err(DeviceAddError::DeviceOpen)?;
        let fd = DrmDeviceFd::new(smithay::utils::DeviceFd::from(fd));

        let (drm, drm_notifier) = DrmDevice::new(fd.clone(), true).map_err(DeviceAddError::DrmDevice)?;
        let gbm = GbmDevice::new(fd).map_err(DeviceAddError::GbmDevice)?;

        let registration_token = self
            .handle
            .insert_source(
                drm_notifier,
                move |event, metadata, state: &mut TorxState| match event {
                    DrmEvent::VBlank(crtc) => state.frame_finish(node, crtc, metadata),
                    DrmEvent::Error(error) => error!("{:?}", error),
                },
            )
            .unwrap();

        let display = unsafe { EGLDisplay::new(gbm.clone()).map_err(DeviceAddError::Egl)? };
        let egl_device = EGLDevice::device_for_display(&display).map_err(DeviceAddError::Egl)?;

        let render_node = egl_device.try_get_render_node().ok().flatten().unwrap_or(node);
        if egl_device.is_software() {
            warn!("DRM device renders in software; continuing anyway");
        }

        // One GLES renderer over the GBM device serves all outputs.
        let renderer = unsafe {
            GlesRenderer::new(EGLContext::new(&display).map_err(DeviceAddError::Egl)?)
                .map_err(|e| DeviceAddError::Renderer(e.to_string()))?
        };

        let allocator = GbmAllocator::new(gbm.clone(), GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT);
        let framebuffer_exporter = GbmFramebufferExporter::new(gbm.clone(), Some(render_node));
        let render_formats: FormatSet = renderer
            .egl_context()
            .dmabuf_render_formats()
            .iter()
            .copied()
            .collect();

        let drm_output_manager = DrmOutputManager::new(
            drm,
            allocator,
            framebuffer_exporter,
            Some(gbm),
            SUPPORTED_FORMATS.iter().copied(),
            render_formats,
        );

        self.shm_state
            .update_formats(renderer.shm_formats());

        udev.renderer = Some(renderer);
        udev.devices.insert(
            node,
            DeviceData {
                registration_token,
                drm_output_manager,
                known: HashMap::new(),
                render_node: Some(render_node),
                surfaces: HashMap::new(),
            },
        );

        self.device_changed(node);
        Ok(())
    }

    fn connector_connected(&mut self, node: DrmNode, connector: connector::Info, crtc: crtc::Handle) {
        let udev = crate::udev_data!(self);
        let Some(device) = udev.devices.get_mut(&node) else { return };

        let output_name = format!("{}-{}", connector.interface().as_str(), connector.interface_id());
        info!(?crtc, "Trying to setup connector {}", output_name);

        let drm_device = device.drm_output_manager.device();

        let non_desktop = drm_device
            .get_properties(connector.handle())
            .ok()
            .and_then(|props| {
                let (info, value) = props
                    .into_iter()
                    .filter_map(|(handle, value)| {
                        let info = drm_device.get_property(handle).ok()?;
                        Some((info, value))
                    })
                    .find(|(info, _)| info.name().to_str() == Ok("non-desktop"))?;
                info.value_type().convert_value(value).as_boolean()
            })
            .unwrap_or(false);
        if non_desktop {
            info!("Connector {} is non-desktop, skipping", output_name);
            return;
        }

        let mode_id = connector
            .modes()
            .iter()
            .position(|mode| mode.mode_type().contains(ModeTypeFlags::PREFERRED))
            .unwrap_or(0);
        let drm_mode = connector.modes()[mode_id];
        let wl_mode = WlMode::from(drm_mode);

        let (phys_w, phys_h) = connector.size().unwrap_or((0, 0));
        let output = Output::new(
            output_name,
            PhysicalProperties {
                size: (phys_w as i32, phys_h as i32).into(),
                subpixel: connector.subpixel().into(),
                make: "Torx".into(),
                model: "drm".into(),
            },
        );
        let global = output.create_global::<TorxState>(&self.display_handle);

        let x = self
            .space
            .outputs()
            .fold(0, |acc, o| acc + self.space.output_geometry(o).unwrap().size.w);
        let position = (x, 0).into();

        output.set_preferred(wl_mode);
        output.change_current_state(Some(wl_mode), None, None, Some(position));
        self.space.map_output(&output, position);

        output.user_data().insert_if_missing(|| UdevOutputId {
            crtc,
            device_id: node,
        });

        // The desktop chrome (bar, dock) lives on the first output only.
        if self.output.is_none() {
            self.output = Some(output.clone());
        }

        let planes = match drm_device.planes(&crtc) {
            Ok(planes) => planes,
            Err(err) => {
                warn!("Failed to query crtc planes: {}", err);
                return;
            }
        };

        let render_node = device.render_node.unwrap_or(node);
        let Some(renderer) = udev.renderer.as_mut() else { return };

        let drm_output = match device
            .drm_output_manager
            .initialize_output::<_, crate::render::OutputRenderElements<GlesRenderer, crate::element::WindowRenderElement>>(
                crtc,
                drm_mode,
                &[connector.handle()],
                &output,
                Some(planes),
                renderer,
                &DrmOutputRenderElements::default(),
            ) {
            Ok(drm_output) => drm_output,
            Err(err) => {
                warn!("Failed to initialize drm output: {}", err);
                return;
            }
        };

        device.surfaces.insert(
            crtc,
            SurfaceData {
                dh: self.display_handle.clone(),
                global: Some(global),
                output: output.clone(),
                drm_output,
                last_presentation_time: None,
            },
        );

        // Kick off rendering.
        let handle = self.handle.clone();
        handle.insert_idle(move |state| {
            render(state, node, Some(crtc), state.clock.now());
        });
    }

    fn connector_disconnected(&mut self, node: DrmNode, connector: connector::Info, crtc: crtc::Handle) {
        let udev = crate::udev_data!(self);
        let Some(device) = udev.devices.get_mut(&node) else { return };
        device.surfaces.remove(&crtc);

        let output = self
            .space
            .outputs()
            .find(|o| {
                o.user_data()
                    .get::<UdevOutputId>()
                    .map(|id| id.device_id == node && id.crtc == crtc)
                    .unwrap_or(false)
            })
            .cloned();

        if let Some(output) = output {
            if self.output.as_ref() == Some(&output) {
                self.output = None;
                self.last_chrome = None;
            }
            self.space.unmap_output(&output);
        }

        let Some(renderer) = udev.renderer.as_mut() else { return };
        let _ = device.drm_output_manager.try_to_restore_modifiers::<_, crate::render::OutputRenderElements<GlesRenderer, crate::element::WindowRenderElement>>(
            renderer,
            &DrmOutputRenderElements::default(),
        );
    }

    fn device_changed(&mut self, node: DrmNode) {
        // Connector scan, hand-rolled over the drm control API: pair each
        // connected connector with a free crtc via its encoders'
        // possible_crtcs masks, and diff against the last scan.
        enum ScanEvent {
            Connected(connector::Info, crtc::Handle),
            Disconnected(connector::Info, crtc::Handle),
        }
        let mut events: Vec<ScanEvent> = Vec::new();
        let mut next_known: HashMap<connector::Handle, Option<crtc::Handle>> = HashMap::new();
        {
            let udev = crate::udev_data!(self);
            let Some(device) = udev.devices.get_mut(&node) else { return };
            let dev = device.drm_output_manager.device();
            let Ok(res) = dev.resource_handles() else { return };
            let crtc_list: Vec<crtc::Handle> = res.crtcs().to_vec();
            let mut taken: HashMap<crtc::Handle, bool> = device
                .surfaces
                .keys()
                .copied()
                .map(|c| (c, true))
                .collect();
            // A crtc assigned to a connector we already know keeps its owner.
            for crtc in device.known.values().flatten() {
                taken.entry(*crtc).or_insert(false);
            }
            for &ch in res.connectors() {
                let Ok(info) = dev.get_connector(ch, false) else { continue };
                let crtc = match info.state() {
                    connector::State::Connected => {
                        // Keep the current assignment if it still works.
                        let current = info
                            .current_encoder()
                            .and_then(|enc| dev.get_encoder(enc).ok())
                            .and_then(|enc| enc.crtc())
                            .filter(|c| crtc_list.contains(c));
                        current.or_else(|| {
                            for &enc in info.encoders() {
                                if let Ok(enc_info) = dev.get_encoder(enc) {
                                    let candidates = res.filter_crtcs(enc_info.possible_crtcs());
                                    for &c in &candidates {
                                        if !taken.get(&c).copied().unwrap_or(false) {
                                            return Some(c);
                                        }
                                    }
                                }
                            }
                            None
                        })
                    }
                    _ => None,
                };
                if let Some(c) = crtc {
                    taken.entry(c).or_insert(false);
                }
                next_known.insert(ch, crtc);
                match (device.known.get(&ch), crtc) {
                    (_, Some(c)) if device.known.get(&ch).copied().flatten() != Some(c) => {
                        events.push(ScanEvent::Connected(info, c));
                    }
                    (Some(Some(old)), None) => {
                        if let Ok(old_info) = dev.get_connector(ch, false) {
                            events.push(ScanEvent::Disconnected(old_info, *old));
                        }
                    }
                    _ => {}
                }
            }
        }
        let known = next_known;
        let udev = crate::udev_data!(self);
        if let Some(device) = udev.devices.get_mut(&node) {
            device.known = known;
        }

        for event in events {
            match event {
                ScanEvent::Connected(connector, crtc) => {
                    self.connector_connected(node, connector, crtc)
                }
                ScanEvent::Disconnected(connector, crtc) => {
                    self.connector_disconnected(node, connector, crtc)
                }
            }
        }
    }

    fn device_removed(&mut self, node: DrmNode) {
        let crtcs: Vec<(connector::Info, crtc::Handle)> = {
            let udev = crate::udev_data!(self);
            let Some(device) = udev.devices.get_mut(&node) else { return };
            let dev = device.drm_output_manager.device();
            device
                .known
                .iter()
                .filter_map(|(conn, crtc)| crtc.map(|c| (*conn, c)))
                .filter_map(|(conn, crtc)| {
                    dev.get_connector(conn, false).ok().map(|info| (info, crtc))
                })
                .collect()
        };

        for (connector, crtc) in crtcs {
            self.connector_disconnected(node, connector, crtc);
        }

        { let udev = crate::udev_data!(self);
            if let Some(mut device) = udev.devices.remove(&node) {
                self.handle.remove(device.registration_token);
                info!("Dropping device");
            }
        }
    }

    fn frame_finish(&mut self, dev_id: DrmNode, crtc: crtc::Handle, metadata: &mut Option<DrmEventMetadata>) {
        let udev = crate::udev_data!(self);
        let Some(device) = udev.devices.get_mut(&dev_id) else {
            error!("Trying to finish frame on non-existent backend {}", dev_id);
            return;
        };
        let Some(surface) = device.surfaces.get_mut(&crtc) else {
            error!("Trying to finish frame on non-existent crtc {:?}", crtc);
            return;
        };

        let output = surface.output.clone();
        let Some(frame_duration) = output
            .current_mode()
            .map(|mode| Duration::from_secs_f64(1_000f64 / mode.refresh as f64))
        else {
            return;
        };

        let tp = metadata.as_ref().and_then(|metadata| match metadata.time {
            DrmEventTime::Monotonic(tp) => (!tp.is_zero()).then_some(tp),
            DrmEventTime::Realtime(_) => None,
        });
        let seq = metadata.as_ref().map(|metadata| metadata.sequence).unwrap_or(0);

        let (clock, flags) = if let Some(tp) = tp {
            (
                tp.into(),
                wp_presentation_feedback::Kind::Vsync
                    | wp_presentation_feedback::Kind::HwClock
                    | wp_presentation_feedback::Kind::HwCompletion,
            )
        } else {
            (self.clock.now(), wp_presentation_feedback::Kind::Vsync)
        };
        surface.last_presentation_time = Some(clock);

        let submit_result = surface
            .drm_output
            .frame_submitted()
            .map_err(Into::<SwapBuffersError>::into);

        let schedule_render = match submit_result {
            Ok(user_data) => {
                if let Some(mut feedback) = user_data.flatten() {
                    feedback.presented(clock, Refresh::fixed(frame_duration), seq as u64, flags);
                }
                true
            }
            Err(err) => {
                warn!("Error during rendering: {:?}", err);
                match err {
                    SwapBuffersError::AlreadySwapped => true,
                    SwapBuffersError::TemporaryFailure(err)
                        if matches!(err.downcast_ref::<DrmError>(), Some(&DrmError::DeviceInactive)) =>
                    {
                        false
                    }
                    SwapBuffersError::TemporaryFailure(err) => matches!(
                        err.downcast_ref::<DrmError>(),
                        Some(DrmError::Access(DrmAccessError { source, .. }))
                            if source.kind() == io::ErrorKind::PermissionDenied
                    ),
                    SwapBuffersError::ContextLost(err) => {
                        error!("critical rendering error: {err}");
                        self.running.store(false, Ordering::SeqCst);
                        false
                    }
                }
            }
        };

        if schedule_render {
            let next_frame_target = clock + frame_duration;
            let repaint_delay = Duration::from_secs_f64(frame_duration.as_secs_f64() * 0.6f64);
            let timer = Timer::from_duration(repaint_delay);
            self.handle
                .insert_source(timer, move |_, _, state| {
                    render(state, dev_id, Some(crtc), next_frame_target);
                    TimeoutAction::Drop
                })
                .expect("failed to schedule frame timer");
        }
    }
}

// If crtc is `Some()`, render it, else render all crtcs
fn render(state: &mut TorxState, node: DrmNode, crtc: Option<crtc::Handle>, frame_target: Time<Monotonic>) {
    let crtcs: Vec<crtc::Handle> = {
        let udev = crate::udev_data!(state);
        let Some(device) = udev.devices.get_mut(&node) else { return };
        if let Some(crtc) = crtc {
            vec![crtc]
        } else {
            device.surfaces.keys().copied().collect()
        }
    };
    for crtc in crtcs {
        render_surface(state, node, crtc, frame_target);
    }
}

fn render_surface(state: &mut TorxState, node: DrmNode, crtc: crtc::Handle, frame_target: Time<Monotonic>) {
    let udev = crate::udev_data!(state);
    let Some(device) = udev.devices.get_mut(&node) else { return };
    let Some(surface) = device.surfaces.get_mut(&crtc) else { return };

    let output = surface.output.clone();

    // Chrome textures refresh before the frame, like the winit path.
    let renderer = udev.renderer.as_mut().unwrap();
    let new_chrome = chrome::rebuild_chrome(
        &state.ui,
        &state.shell_state,
        &state.config,
        &state.sheet,
        &output,
        state.last_chrome.as_ref(),
        renderer,
    );
    if let Some(frame) = new_chrome {
        if let Some(offsets) = frame.menu_offsets {
            state.shell_state.menu_offsets = offsets;
        }
        state.last_chrome = Some(frame);
    }

    let scale = smithay::utils::Scale::from(output.current_scale().fractional_scale());
    let pointer_loc = state.pointer.current_location();
    let cursor = crate::render::cursor_elements(&mut state.cursor_status, pointer_loc, renderer, scale);
    let mut elements: Vec<crate::render::OutputRenderElements<GlesRenderer, crate::element::WindowRenderElement>> =
        cursor.into_iter().map(crate::render::OutputRenderElements::from).collect();
    let chrome = state.last_chrome.as_ref();
    elements.extend(crate::render::gather_elements(
        &output,
        &state.space,
        &state.fullscreen,
        chrome,
        renderer,
    ));

    let result = surface.drm_output.render_frame(
        renderer,
        &elements,
        CLEAR_COLOR,
        FrameFlags::DEFAULT,
    );
    let result = result.map_err(|err| match err {
        smithay::backend::drm::compositor::RenderFrameError::PrepareFrame(err) => {
            SwapBuffersError::from(err)
        }
        smithay::backend::drm::compositor::RenderFrameError::RenderFrame(
            smithay::backend::renderer::damage::Error::Rendering(err),
        ) => SwapBuffersError::from(err),
        _ => unreachable!(),
    });
    let reschedule = match result {
        Ok(render_frame_result) => {
            let rendered = !render_frame_result.is_empty;
            let states = render_frame_result.states;
            if rendered {
                crate::state::update_primary_scanout_space(&state.space, &output, &states);
                let mut output_presentation_feedback =
                    take_presentation_feedback(&output, &state.space, &states);
                if let Err(err) = surface
                    .drm_output
                    .queue_frame(Some(output_presentation_feedback))
                {
                    warn!("failed to queue frame: {err}");
                }
                crate::state::post_repaint_space(&state.space, &output, frame_target, &states);
            } else {
                crate::state::post_repaint_space(&state.space, &output, frame_target, &states);
            }
            !rendered
        }
        Err(err) => {
            warn!("Error during rendering: {:#?}", err);
            match err {
                SwapBuffersError::AlreadySwapped => false,
                SwapBuffersError::TemporaryFailure(err) => match err.downcast_ref::<DrmError>() {
                    Some(DrmError::DeviceInactive) => true,
                    Some(DrmError::Access(DrmAccessError { source, .. })) => {
                        source.kind() == io::ErrorKind::PermissionDenied
                    }
                    _ => false,
                },
                SwapBuffersError::ContextLost(err) => match err.downcast_ref::<DrmError>() {
                    Some(DrmError::TestFailed(_)) => {
                        // Reset the complete state, disabling all connectors
                        // and planes (e.g. after a tty switch changed things
                        // behind our back).
                        let udev = crate::udev_data!(state);
                        if let Some(device) = udev.devices.get_mut(&node) {
                            let _ = device
                                .drm_output_manager
                                .device_mut()
                                .reset_state();
                        }
                        true
                    }
                    _ => {
                        error!("Rendering loop lost: {}", err);
                        state.running.store(false, Ordering::SeqCst);
                        false
                    }
                },
            }
        }
    };

    if reschedule {
        let output_refresh = match output.current_mode() {
            Some(mode) => mode.refresh,
            None => return,
        };
        let next_frame_target = frame_target + Duration::from_millis(1_000_000 / output_refresh as u64);
        let reschedule_timeout =
            Duration::from(next_frame_target).saturating_sub(state.clock.now().into());
        let timer = Timer::from_duration(reschedule_timeout);
        state
            .handle
            .insert_source(timer, move |_, _, state| {
                render(state, node, Some(crtc), next_frame_target);
                TimeoutAction::Drop
            })
            .expect("failed to schedule frame timer");
    }
}
