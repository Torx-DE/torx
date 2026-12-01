//! TorxState: the compositor's state plus all Wayland protocol handlers.
//! Structurally a slimmed anvil (Smithay's sample compositor) specialized
//! for Dock mode, with the shared window model in torx-model, layout in
//! torx-layout and the shell UI in torx-shell.

use std::sync::{atomic::AtomicBool, Arc};

use tracing::warn;

use smithay::{
    delegate_compositor, delegate_data_control, delegate_data_device, delegate_fractional_scale,
    delegate_layer_shell, delegate_output, delegate_presentation, delegate_primary_selection,
    delegate_seat, delegate_shm, delegate_viewporter, delegate_xdg_decoration,
    desktop::{PopupManager, Space},
    input::{
        keyboard::{Keysym, LedState, XkbConfig},
        pointer::{CursorImageStatus, PointerHandle},
        Seat, SeatHandler, SeatState,
    },
    output::Output,
    reexports::{
        calloop::{channel::Channel, LoopHandle},
        wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode,
        wayland_server::{
            backend::{ClientData, ClientId, DisconnectReason},
            protocol::wl_surface::WlSurface, Display, DisplayHandle, Resource,
        },
    },
    utils::{Logical, Point, Clock, Monotonic},
    wayland::{
        compositor::{with_states, CompositorClientState, CompositorState},
        fractional_scale::{with_fractional_scale, FractionalScaleHandler, FractionalScaleManagerState},
        output::OutputManagerState,
        seat::WaylandFocus,
        selection::{
            data_device::{set_data_device_focus, ClientDndGrabHandler, DataDeviceHandler, DataDeviceState},
            primary_selection::{set_primary_focus, PrimarySelectionHandler, PrimarySelectionState},
            wlr_data_control::{DataControlHandler, DataControlState},
        },
        shell::{
            wlr_layer::WlrLayerShellState,
            xdg::{ToplevelSurface, XdgShellState},
        },
        shm::ShmHandler,
        single_pixel_buffer::SinglePixelBufferState,
        viewporter::ViewporterState,
    },
};

use crate::{
    backend::WinitData,
    chrome::ChromeFrame,
    element::{KeyboardFocusTarget, PointerFocusTarget, WindowElement},
};
use torx_config::Config;
use torx_layout::floating::FloatingEngine;
use torx_layout::WindowId as TorxWindowId;
use torx_shell::state::ShellState;
use torx_shell::{actions::ShellAction, animation::TweenRegistry};
use torx_style::parser::Stylesheet;
use torx_services::Services;

/// Per-client data (security context etc. arrive with later milestones).
#[derive(Debug, Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

/// One managed window: the Smithay element plus the model record id.
#[derive(Debug, Clone)]
pub struct ManagedWindow {
    pub element: WindowElement,
    /// The torx-layout id (== the model's WindowState id).
    pub torx_id: TorxWindowId,
    pub workspace: u32,
    pub minimized: bool,
    /// Window open animation start (used by the fade-in tween, C9).
    #[allow(dead_code)]
    pub open_at_ms: u32,
}

/// A pending event arriving over the IPC channel.
#[derive(Debug)]
pub enum CompositorEvent {
    ShellAction(ShellAction),
    ReloadConfig,
    /// Query the window list; the compositor replies on the channel.
    ListWindows(std::sync::mpsc::Sender<Vec<torx_ipc::protocol::WindowInfoMsg>>),
    /// Query the effective config; the compositor replies on the channel.
    ConfigDump(std::sync::mpsc::Sender<String>),
}

impl TorxState {
    /// The wayland socket name, for clients to connect to the nested
    /// compositor.
    pub fn socket_name(&self) -> String {
        self.wayland_socket.clone()
    }

}

/// Field-level backend access: lets the render paths borrow the backend
/// while other state fields stay borrowed.
#[macro_export]
macro_rules! winit_data {
    ($s:expr) => {
        match &mut $s.backend_data {
            $crate::state::BackendData::Winit(w) => w,
            _ => unreachable!("not running on the winit backend"),
        }
    };
}

#[macro_export]
macro_rules! udev_data {
    ($s:expr) => {
        match &mut $s.backend_data {
            $crate::state::BackendData::Udev(u) => u,
            _ => unreachable!("not running on the DRM backend"),
        }
    };
}

/// Space-level primary-scanout update, usable while another state field
/// is borrowed mutably (the DRM render path).
pub fn update_primary_scanout_space(
    space: &Space<WindowElement>,
    output: &smithay::output::Output,
    render_element_states: &RenderElementStates,
) {
    space.elements().for_each(|window| {
        window.with_surfaces(|surface, states| {
            smithay::desktop::utils::update_surface_primary_scanout_output(
                surface,
                output,
                states,
                render_element_states,
                smithay::backend::renderer::element::default_primary_scanout_output_compare,
            );
        });
    });
    let map = smithay::desktop::layer_map_for_output(output);
    for layer_surface in map.layers() {
        layer_surface.with_surfaces(|surface, states| {
            smithay::desktop::utils::update_surface_primary_scanout_output(
                surface,
                output,
                states,
                render_element_states,
                smithay::backend::renderer::element::default_primary_scanout_output_compare,
            );
        });
    }
}

/// Space-level frame callbacks, same shape as post_repaint_windowed but
/// without needing the whole state.
pub fn post_repaint_space(
    space: &Space<WindowElement>,
    output: &smithay::output::Output,
    time: impl Into<Time<Monotonic>>,
    _render_element_states: &RenderElementStates,
) {
    let time = time.into();
    let throttle = Some(Duration::from_secs(1));
    space.elements().for_each(|window| {
        if space.outputs_for_element(window).contains(output) {
            window.send_frame(output, time, throttle, smithay::desktop::utils::surface_primary_scanout_output);
        }
    });
    let map = smithay::desktop::layer_map_for_output(output);
    for layer_surface in map.layers() {
        layer_surface.send_frame(output, time, throttle, smithay::desktop::utils::surface_primary_scanout_output);
    }
}

pub enum BackendData {
    Winit(WinitData),
    Udev(crate::backend_drm::UdevData),
}

pub struct TorxState {
    pub backend_data: BackendData,
    pub display_handle: DisplayHandle,
    pub running: Arc<AtomicBool>,
    pub handle: LoopHandle<'static, TorxState>,
    pub quit_flag: Arc<AtomicBool>,

    // Desktop state
    /// The current space's mapped windows.
    pub space: Space<WindowElement>,
    pub popups: PopupManager,
    /// Every window (mapped or not), in creation order.
    pub windows: Vec<ManagedWindow>,
    pub engine: FloatingEngine,
    pub next_window_id: TorxWindowId,
    /// The active space ("Space") index, 1-based.
    pub workspace: u32,
    pub space_count: u32,
    pub fullscreen: Option<WindowElement>,

    // Smithay protocol state
    pub compositor_state: CompositorState,
    pub data_device_state: DataDeviceState,
    pub layer_shell_state: WlrLayerShellState,
    pub output_manager_state: OutputManagerState,
    pub primary_selection_state: PrimarySelectionState,
    pub data_control_state: DataControlState,
    pub seat_state: SeatState<TorxState>,
    pub shm_state: smithay::wayland::shm::ShmState,
    pub viewporter_state: ViewporterState,
    pub xdg_shell_state: XdgShellState,
    pub xdg_decoration_state: smithay::wayland::shell::xdg::decoration::XdgDecorationState,
    pub presentation_state: smithay::wayland::presentation::PresentationState,
    pub fractional_scale_manager_state: FractionalScaleManagerState,
    pub single_pixel_buffer_state: SinglePixelBufferState,

    pub dnd_icon: Option<WlSurface>,
    pub cursor_status: CursorImageStatus,
    pub seat_name: String,
    pub seat: Seat<TorxState>,
    pub pointer: PointerHandle<TorxState>,
    pub clock: Clock<Monotonic>,
    /// Wall-clock session start (boot splash timer).
    pub started: std::time::Instant,
    /// The name of the socket THIS compositor created (not the parent
    /// session's `WAYLAND_DISPLAY`, which is wrong when nested).
    pub wayland_socket: String,
    pub suppressed_keys: Vec<Keysym>,

    // Torx state
    pub config: Config,
    pub sheet: Stylesheet,
    pub services: Arc<Services>,
    pub ui: Arc<crate::ui::UiEngine>,
    /// Shell state for the widget builders (rebuilt per frame).
    pub shell_state: ShellState,
    /// Last chrome frame (textures refreshed only when content changed).
    pub last_chrome: Option<ChromeFrame>,
    pub tweens: TweenRegistry,
    pub output: Option<Output>,
    /// IPC events to process in the main loop.
    pub ipc_rx: Option<Channel<CompositorEvent>>,
    /// Last known pointer position (logical output coords). The SSD
    /// button handler needs it: querying the pointer's own location from
    /// inside its button dispatch deadlocks the pointer mutex.
    pub last_pointer_pos: Point<f64, smithay::utils::Logical>,
    /// A titlebar-drag grab queued by the SSD button handler. Starting a
    /// grab inside the pointer's own button dispatch deadlocks its mutex,
    /// so the input loop applies it after the dispatch returns.
    pub pending_move_grab: Option<(
        crate::element::WindowElement,
        Point<i32, smithay::utils::Logical>,
        Point<f64, smithay::utils::Logical>,
        u32,
    )>,
    pub launcher_focus_requested: bool,
}

impl TorxState {
    pub fn init(
        display: Display<TorxState>,
        handle: LoopHandle<'static, TorxState>,
        backend_data: BackendData,
        quit_flag: Arc<AtomicBool>,
    ) -> TorxState {
        let dh = display.handle();
        let clock = Clock::new();
        let started = std::time::Instant::now();

        // Wayland client socket: expose torx as a WAYLAND_DISPLAY so apps
        // can connect to the nested compositor.
        let source = smithay::wayland::socket::ListeningSocketSource::new_auto()
            .expect("wayland socket");
        let wayland_socket = source.socket_name().to_string_lossy().into_owned();
        tracing::info!("torx wayland socket: {wayland_socket} (children get WAYLAND_DISPLAY={wayland_socket})");
        handle
            .insert_source(source, |client_stream, _, data: &mut TorxState| {
                if let Err(err) = data
                    .display_handle
                    .insert_client(client_stream, Arc::new(ClientState::default()))
                {
                    warn!("error adding wayland client: {err}");
                }
            })
            .expect("wayland socket source");

        handle
            .insert_source(
                smithay::reexports::calloop::generic::Generic::new(
                    display,
                    smithay::reexports::calloop::Interest::READ,
                    smithay::reexports::calloop::Mode::Level,
                ),
                |_, display, data: &mut TorxState| {
                    // Safety: the display is never dropped while the loop runs.
                    unsafe {
                        display.get_mut().dispatch_clients(data).unwrap();
                    }
                    Ok(smithay::reexports::calloop::PostAction::Continue)
                },
            )
            .expect("display dispatch source");

        let compositor_state = CompositorState::new::<Self>(&dh);
        let data_device_state = DataDeviceState::new::<Self>(&dh);
        let layer_shell_state = WlrLayerShellState::new::<Self>(&dh);
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&dh);
        let primary_selection_state = PrimarySelectionState::new::<Self>(&dh);
        let data_control_state =
            DataControlState::new::<Self, _>(&dh, Some(&primary_selection_state), |_| true);
        let mut seat_state = SeatState::new();
        let shm_state = smithay::wayland::shm::ShmState::new::<Self>(&dh, vec![]);
        let _ = &shm_state;
        let viewporter_state = ViewporterState::new::<Self>(&dh);
        let xdg_shell_state = XdgShellState::new::<Self>(&dh);
        let xdg_decoration_state = smithay::wayland::shell::xdg::decoration::XdgDecorationState::new::<Self>(&dh);
        let presentation_state = smithay::wayland::presentation::PresentationState::new::<Self>(&dh, clock.id() as u32);
        let fractional_scale_manager_state = FractionalScaleManagerState::new::<Self>(&dh);
        let single_pixel_buffer_state = SinglePixelBufferState::new::<Self>(&dh);

        let seat_name = "winit".to_string();
        let mut seat = seat_state.new_wl_seat(&dh, seat_name.clone());
        let pointer = seat.add_pointer();
        seat.add_keyboard(XkbConfig::default(), 200, 25)
            .expect("keyboard init");

        let loaded = torx_config::load();
        if let Some(w) = &loaded.warning {
            warn!("config problem: {w}: built-in defaults in use");
        }
        let config = loaded.config;
        let sheet = build_stylesheet(&config);
        // Live effects: window corner radius follows the config from the
        // very first frame (reload updates it through input.rs).
        crate::rounded::set_window_radius(config.effects.window_radius);

        TorxState {
            backend_data,
            display_handle: dh,
            running: Arc::new(AtomicBool::new(true)),
            handle,
            quit_flag,
            space: Space::default(),
            popups: PopupManager::default(),
            windows: Vec::new(),
            engine: FloatingEngine::new(),
            next_window_id: 1,
            workspace: 1,
            space_count: 4,
            fullscreen: None,
            compositor_state,
            data_device_state,
            layer_shell_state,
            output_manager_state,
            primary_selection_state,
            data_control_state,
            seat_state,
            shm_state,
            viewporter_state,
            xdg_shell_state,
            xdg_decoration_state,
            presentation_state,
            fractional_scale_manager_state,
            single_pixel_buffer_state,
            dnd_icon: None,
            cursor_status: CursorImageStatus::default_named(),
            seat_name,
            seat,
            pointer,
            clock,
            started,
            wayland_socket,
            suppressed_keys: Vec::new(),
            config,
            sheet,
            services: Arc::new(Services::new()),
            ui: Arc::new(crate::ui::UiEngine::new()),
            shell_state: ShellState::default(),
            last_chrome: None,
            tweens: TweenRegistry::new(),
            output: None,
            ipc_rx: None,
            last_pointer_pos: Point::default(),
            pending_move_grab: None,
            launcher_focus_requested: false,
        }
    }

    pub fn window_for_surface(&self, surface: &WlSurface) -> Option<WindowElement> {
        self.space
            .elements()
            .find(|w| w.wl_surface().map(|s| &*s == surface).unwrap_or(false))
            .cloned()
    }

    pub fn managed_for_surface(&self, surface: &WlSurface) -> Option<&ManagedWindow> {
        self.windows
            .iter()
            .find(|w| w.element.wl_surface().map(|s| &*s == surface).unwrap_or(false))
    }

    #[allow(dead_code)]
    pub fn managed_by_id(&self, id: TorxWindowId) -> Option<&ManagedWindow> {
        self.windows.iter().find(|w| w.torx_id == id)
    }

    /// The usable area below the bar and above the dock.
    pub fn usable_area(&self) -> smithay::utils::Rectangle<i32, smithay::utils::Logical> {
        let Some(output) = self.output.clone() else {
            return Default::default();
        };
        let Some(geo) = self.space.output_geometry(&output) else {
            return Default::default();
        };
        // Must match the shell's top bar (see TOPBAR_HEIGHT), or windows
        // start underneath it.
        const BAR_H: i32 = torx_shell::build::TOPBAR_HEIGHT;
        const DOCK_ZONE: i32 = 4;
        smithay::utils::Rectangle::new(
            (geo.loc.x, geo.loc.y + BAR_H).into(),
            (geo.size.w, geo.size.h - BAR_H - DOCK_ZONE).into(),
        )
    }
}

/// Merge the built-in theme with a user style.css if present.
pub fn build_stylesheet(config: &Config) -> Stylesheet {
    let mut css = crate::chrome::DEFAULT_THEME_CSS.to_string();
    // A user stylesheet under ~/.config/torx/style.css is appended (later
    // rules win the cascade).
    let user_path = std::env::var("XDG_CONFIG_HOME")
        .map(|c| std::path::PathBuf::from(c).join("torx/style.css"))
        .or_else(|_| std::env::var("HOME").map(|h| std::path::PathBuf::from(h).join(".config/torx/style.css")))
        .ok();
    if let Some(path) = user_path {
        if let Ok(text) = std::fs::read_to_string(&path) {
            css.push('\n');
            css.push_str(&text);
            tracing::info!("loaded user stylesheet {}", path.display());
        }
    }
    // Config-driven theme overrides: the accent color and the launcher
    // selection tint follow effects.accent so the Settings app can change
    // them live (reload rebuilds the sheet).
    css.push_str(&format!(
        "\n:root {{ --accent: {}; }}\n",
        config.effects.accent
    ));
    css.push_str(&format!(
        "#launcher .selected {{ background: rgba({}, {}, {}, 0.45); }}\n",
        hex_pair(&config.effects.accent, 0),
        hex_pair(&config.effects.accent, 2),
        hex_pair(&config.effects.accent, 4),
    ));
    torx_style::parser::parse_stylesheet(&css)
}

/// Decode one #rrggbb byte pair ("#7aa2f7", 0) -> 122.
fn hex_pair(hex: &str, at: usize) -> u8 {
    let h = hex.trim_start_matches('#');
    u8::from_str_radix(h.get(at..at + 2).unwrap_or("7a"), 16).unwrap_or(122)
}

// Protocol handlers (anvil patterns, specialized for Dock mode)

delegate_compositor!(TorxState);

impl DataDeviceHandler for TorxState {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}

impl ClientDndGrabHandler for TorxState {
    fn started(&mut self, _source: Option<smithay::reexports::wayland_server::protocol::wl_data_source::WlDataSource>, icon: Option<WlSurface>, _seat: Seat<Self>) {
        self.dnd_icon = icon;
    }
    fn dropped(&mut self, _target: Option<WlSurface>, _validated: bool, _seat: Seat<Self>) {
        self.dnd_icon = None;
    }
}

impl ServerDndGrabHandler for TorxState {
    fn send(
        &mut self,
        _mime_type: String,
        _fd: std::os::unix::io::OwnedFd,
        _seat: Seat<Self>,
    ) {
        // v0.1 does not start server-side drags.
    }
}
delegate_data_device!(TorxState);

impl OutputHandler for TorxState {}
delegate_output!(TorxState);


impl SelectionHandler for TorxState {
    type SelectionUserData = ();
}
impl PrimarySelectionHandler for TorxState {
    fn primary_selection_state(&self) -> &PrimarySelectionState {
        &self.primary_selection_state
    }
}
delegate_primary_selection!(TorxState);

impl DataControlHandler for TorxState {
    fn data_control_state(&self) -> &DataControlState {
        &self.data_control_state
    }
}
delegate_data_control!(TorxState);

use smithay::wayland::selection::data_device::ServerDndGrabHandler;
use smithay::wayland::selection::SelectionHandler;
use smithay::wayland::output::OutputHandler;

impl ShmHandler for TorxState {
    fn shm_state(&self) -> &smithay::wayland::shm::ShmState {
        &self.shm_state
    }
}
delegate_shm!(TorxState);

impl SeatHandler for TorxState {
    type KeyboardFocus = KeyboardFocusTarget;
    type PointerFocus = PointerFocusTarget;
    type TouchFocus = PointerFocusTarget;

    fn seat_state(&mut self) -> &mut SeatState<TorxState> {
        &mut self.seat_state
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, target: Option<&KeyboardFocusTarget>) {
        let dh = &self.display_handle;
        let wl_surface = target.and_then(WaylandFocus::wl_surface);
        let focus = wl_surface.and_then(|s| dh.get_client(s.id()).ok());
        set_data_device_focus(dh, seat, focus.clone());
        set_primary_focus(dh, seat, focus);
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        self.cursor_status = image;
    }

    fn led_state_changed(&mut self, _seat: &Seat<Self>, _led_state: LedState) {
        // v0.1: winit backend has no LED plumbing.
    }
}
delegate_seat!(TorxState);

delegate_viewporter!(TorxState);
smithay::delegate_single_pixel_buffer!(TorxState);
delegate_presentation!(TorxState);
delegate_layer_shell!(TorxState);

impl smithay::wayland::shell::wlr_layer::WlrLayerShellHandler for TorxState {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layer_shell_state
    }

    fn new_layer_surface(
        &mut self,
        surface: smithay::wayland::shell::wlr_layer::LayerSurface,
        _wl_output: Option<smithay::reexports::wayland_server::protocol::wl_output::WlOutput>,
        _layer: smithay::wayland::shell::wlr_layer::Layer,
        namespace: String,
    ) {
        let Some(output) = self.output.clone() else { return };
        let mut map = smithay::desktop::layer_map_for_output(&output);
        map.map_layer(&smithay::desktop::LayerSurface::new(surface, namespace)).ok();
    }

    fn layer_destroyed(&mut self, surface: smithay::wayland::shell::wlr_layer::LayerSurface) {
        if let Some(output) = self.output.clone() {
            let layer = {
                let map = smithay::desktop::layer_map_for_output(&output);
                map.layers()
                    .find(|l| l.layer_surface() == &surface)
                    .cloned()
            };
            if let Some(layer) = layer {
                let mut map = smithay::desktop::layer_map_for_output(&output);
                map.unmap_layer(&layer);
            }
        }
    }
}

impl TorxState {
    /// Flip the Torx SSD bar for the window owning `surface` (CSD wish).
    fn set_ssd_for_surface(&mut self, surface: &WlSurface, ssd: bool) {
        if let Some(window) = self
            .space
            .elements()
            .find(|w| w.wl_surface().as_deref() == Some(surface))
            .cloned()
        {
            window.set_ssd(ssd);
        }
    }
}

impl smithay::wayland::shell::xdg::decoration::XdgDecorationHandler for TorxState {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        // Dock mode draws server-side decorations by default (doc 6.4);
        // the client may still request client-side via request_mode.
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(DecorationMode::ServerSide);
        });
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, mode: DecorationMode) {
        // Honor the client's wish: CSD apps draw their own titlebar and
        // Torx draws none; everything else gets the Torx SSD bar with the
        // centered title.
        let client_side = mode == DecorationMode::ClientSide;
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(mode);
        });
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
        let surface = toplevel.wl_surface();
        self.set_ssd_for_surface(surface, !client_side);
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(DecorationMode::ServerSide);
        });
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
        let surface = toplevel.wl_surface();
        self.set_ssd_for_surface(surface, true);
    }
}
delegate_xdg_decoration!(TorxState);

impl FractionalScaleHandler for TorxState {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        let mut root = surface.clone();
        while let Some(parent) = smithay::wayland::compositor::get_parent(&root) {
            root = parent;
        }
        with_states(&surface, |states| {
            let primary = smithay::desktop::utils::surface_primary_scanout_output(&surface, states)
                .or_else(|| {
                    self.window_for_surface(&root)
                        .and_then(|w| self.space.outputs_for_element(&w).first().cloned())
                })
                .or_else(|| self.space.outputs().next().cloned());
            if let Some(output) = primary {
                with_fractional_scale(states, |fs| {
                    fs.set_preferred_scale(output.current_scale().fractional_scale());
                });
            }
        });
    }
}
delegate_fractional_scale!(TorxState);

// Frame bookkeeping (anvil post_repaint, windowed variant)

use smithay::backend::renderer::element::RenderElementStates;
use smithay::utils::Time;

pub fn update_primary_scanout_output(
    state: &TorxState,
    output: &smithay::output::Output,
    render_element_states: &RenderElementStates,
) {
    state.space.elements().for_each(|window| {
        window.with_surfaces(|surface, states| {
            smithay::desktop::utils::update_surface_primary_scanout_output(
                surface,
                output,
                states,
                render_element_states,
                smithay::backend::renderer::element::default_primary_scanout_output_compare,
            );
        });
    });
    let map = smithay::desktop::layer_map_for_output(output);
    for layer_surface in map.layers() {
        layer_surface.with_surfaces(|surface, states| {
            smithay::desktop::utils::update_surface_primary_scanout_output(
                surface,
                output,
                states,
                render_element_states,
                smithay::backend::renderer::element::default_primary_scanout_output_compare,
            );
        });
    }
}

pub fn post_repaint_windowed(
    state: &mut TorxState,
    output: &smithay::output::Output,
    time: impl Into<Time<Monotonic>>,
    _render_element_states: &RenderElementStates,
) {
    let time = time.into();
    let throttle = Some(Duration::from_secs(1));

    state.space.elements().for_each(|window| {
        window.with_surfaces(|surface, states| {
            let primary_scanout_output =
                smithay::desktop::utils::surface_primary_scanout_output(surface, states);
            if let Some(output) = primary_scanout_output.as_ref() {
                smithay::wayland::fractional_scale::with_fractional_scale(states, |fs| {
                    fs.set_preferred_scale(output.current_scale().fractional_scale());
                });
            }
        });

        if state.space.outputs_for_element(window).contains(output) {
            window.send_frame(output, time, throttle, smithay::desktop::utils::surface_primary_scanout_output);
        }
    });
    let map = smithay::desktop::layer_map_for_output(output);
    for layer_surface in map.layers() {
        layer_surface.send_frame(output, time, throttle, smithay::desktop::utils::surface_primary_scanout_output);
    }
}

pub fn take_presentation_feedback(
    output: &smithay::output::Output,
    space: &smithay::desktop::Space<crate::element::WindowElement>,
    render_element_states: &RenderElementStates,
) -> smithay::desktop::utils::OutputPresentationFeedback {
    let mut output_presentation_feedback = smithay::desktop::utils::OutputPresentationFeedback::new(output);

    space.elements().for_each(|window| {
        if space.outputs_for_element(window).contains(output) {
            window.take_presentation_feedback(
                &mut output_presentation_feedback,
                smithay::desktop::utils::surface_primary_scanout_output,
                |surface, _| {
                    smithay::desktop::utils::surface_presentation_feedback_flags_from_states(
                        surface,
                        render_element_states,
                    )
                },
            );
        }
    });
    let map = smithay::desktop::layer_map_for_output(output);
    for layer_surface in map.layers() {
        layer_surface.take_presentation_feedback(
            &mut output_presentation_feedback,
            smithay::desktop::utils::surface_primary_scanout_output,
            |surface, _| {
                smithay::desktop::utils::surface_presentation_feedback_flags_from_states(
                    surface,
                    render_element_states,
                )
            },
        );
    }

    output_presentation_feedback
}

/// The Backend trait (winit-only in v0.1; DRM/X11 backends implement the
/// same contract in later milestones).
#[allow(dead_code)]
pub trait Backend {
    fn seat_name(&self) -> String;
    fn reset_buffers(&mut self, output: &smithay::output::Output);
    fn early_import(&mut self, surface: &WlSurface);
    fn update_led_state(&mut self, led_state: LedState);
}

use std::time::Duration;
