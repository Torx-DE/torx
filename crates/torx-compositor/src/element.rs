//! WindowElement: the Smithay space element for Torx windows, with
//! server-side traffic-light decorations and the pointer focus targets.

use std::cell::RefCell;

use smithay::{
    backend::renderer::{
        element::{
            solid::{SolidColorBuffer, SolidColorRenderElement},
            surface::WaylandSurfaceRenderElement,
            AsRenderElements,
        },
        ImportAll, ImportMem, Renderer,
    },
    backend::allocator::Fourcc,
    backend::renderer::{
        element::texture::TextureBuffer,
        gles::{GlesRenderer, GlesTexture},
    },
    utils::Transform,
    desktop::{space::SpaceElement, Window},
    input::{
        pointer::{
            AxisFrame, ButtonEvent, Focus, GrabStartData, GestureHoldBeginEvent, GestureHoldEndEvent,
            GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent,
            GestureSwipeEndEvent, GestureSwipeUpdateEvent, MotionEvent, PointerTarget, RelativeMotionEvent,
    },
        touch::TouchTarget,
        Seat,
    },
    output::Output,
    reexports::wayland_server::{protocol::wl_surface::WlSurface, Resource},
    render_elements,
    utils::{user_data::UserDataMap, IsAlive, Logical, Point, Rectangle, Scale, Serial},
    wayland::seat::WaylandFocus,
};

use crate::{grabs::PointerMoveSurfaceGrab, state::TorxState};

/// Titlebar metrics (logical px).
pub const TITLEBAR_H: i32 = 32;
pub const LIGHT_SIZE: i32 = 12;
pub const LIGHT_Y: i32 = (TITLEBAR_H - LIGHT_SIZE) / 2;
pub const LIGHT_SPACING: i32 = 20;
pub const LIGHT_X0: i32 = 12;

/// Traffic-light hit zones (relative x ranges within the titlebar).
pub const CLOSE_ZONE: (i32, i32) = (LIGHT_X0 - 2, LIGHT_X0 + LIGHT_SIZE + 2);
pub const MIN_ZONE: (i32, i32) = (
    LIGHT_X0 + LIGHT_SPACING - 2,
    LIGHT_X0 + LIGHT_SPACING + LIGHT_SIZE + 2,
);
pub const MAX_ZONE: (i32, i32) = (
    LIGHT_X0 + 2 * LIGHT_SPACING - 2,
    LIGHT_X0 + 2 * LIGHT_SPACING + LIGHT_SIZE + 2,
);

/// Traffic-light colors (from torx-style; macOS-like, not Apple-exact).
pub const LIGHT_CLOSE: [f32; 4] = [1.0, 0.373, 0.341, 1.0]; // #ff5f57
pub const LIGHT_MIN: [f32; 4] = [0.996, 0.737, 0.180, 1.0]; // #febc2e
pub const LIGHT_MAX: [f32; 4] = [0.157, 0.784, 0.251, 1.0]; // #28c840
pub const TITLEBAR_COLOR: [f32; 4] = [0.11, 0.11, 0.13, 0.92];

/// Per-window server decoration state.
#[derive(Clone)]
pub struct DecorationState {
    pub is_ssd: bool,
    /// True once the xdg-decoration protocol decided SSD vs CSD for this
    /// window (the client bound the extension and asked, or we answered).
    pub decided: bool,
    /// True once the first-commit CSD probe ran (clients that never bind
    /// xdg-decoration, e.g. GTK4/libadwaita, are classified by it).
    pub probed: bool,
    /// Traffic-light currently hovered (for the × glyph, v0.1 skips the
    /// glyph, only the window chrome colors matter).
    #[allow(dead_code)]
    pub hovered_light: Option<u8>,
    /// Text raster shared by the SSD titlebar (title re-rastered when the
    /// title or the window width changes).
    pub engine: std::sync::Arc<crate::ui::UiEngine>,
    /// SSD titlebar cache: bar + lights + the window title CENTERED on it.
    pub title_cache: Option<(String, i32, TextureBuffer<GlesTexture>)>,
}

impl DecorationState {
    pub fn get(user_data: &UserDataMap) -> RefCell<DecorationState> {
        // The fallback engine is only used when get() runs before the
        // window got its engine reference (open_window injects it).
        user_data.insert_if_missing(|| {
            RefCell::new(DecorationState {
                is_ssd: true,
                decided: false,
                probed: false,
                hovered_light: None,
                engine: std::sync::Arc::new(crate::ui::UiEngine::new()),
                title_cache: None,
            })
        });
        user_data.get::<RefCell<DecorationState>>().unwrap().clone()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowElement(pub Window);

impl WindowElement {
    pub fn new(window: Window, engine: std::sync::Arc<crate::ui::UiEngine>) -> Self {
        let el = WindowElement(window);
        el.0.user_data().insert_if_missing(|| {
            RefCell::new(DecorationState {
                is_ssd: true,
                decided: false,
                probed: false,
                hovered_light: None,
                engine: engine.clone(),
                title_cache: None,
            })
        });
        el
    }

    pub fn decoration_state(&self) -> RefCell<DecorationState> {
        DecorationState::get(self.0.user_data())
    }

    #[allow(dead_code)]
    /// The protocol (xdg-decoration) decided: remember it so the CSD probe
    /// never overrides an explicit client request.
    pub fn set_ssd(&self, on: bool) {
        let state = self.decoration_state();
        let mut st = state.borrow_mut();
        st.is_ssd = on;
        st.decided = true;
    }

    /// Decide decorations once, on the first commit that has a buffer. A
    /// client that draws its own titlebar (GTK3/GTK4/libadwaita) declares
    /// a geometry SMALLER than its surface tree (the shadow margin sits
    /// outside the geometry); a client with no decorations has geometry
    /// == bounding box.
    pub fn probe_csd(&self) {
        let state = self.decoration_state();
        let mut st = state.borrow_mut();
        if st.decided || st.probed {
            return;
        }
        let bbox = SpaceElement::bbox(&self.0);
        if bbox.is_empty() {
            return; // nothing committed yet: probe again on a later commit
        }
        st.probed = true;
        let geo = SpaceElement::geometry(&self.0);
        let has_csd_margin = geo.size.w < bbox.size.w || geo.size.h < bbox.size.h;
        if has_csd_margin {
            tracing::info!(
                "window draws its own titlebar (geometry {geo:?} inside bbox {bbox:?}): no Torx titlebar"
            );
            st.is_ssd = false;
        }
    }

    pub fn is_ssd(&self) -> bool {
        self.decoration_state().borrow().is_ssd
    }

    /// The SSD frame occupies the top of the window; surface coordinates
    /// are offset down by TITLEBAR_H.
    pub fn surface_under(
        &self,
        location: Point<f64, Logical>,
        window_type: smithay::desktop::WindowSurfaceType,
    ) -> Option<(PointerFocusTarget, Point<i32, Logical>)> {
        let state = self.decoration_state();
        if state.borrow().is_ssd && location.y < TITLEBAR_H as f64 {
            return Some((PointerFocusTarget::SSD(SSD(self.clone())), Point::default()));
        }
        let offset = if state.borrow().is_ssd {
            Point::from((0, TITLEBAR_H))
        } else {
            Point::default()
        };

        let surface_under = self.0.surface_under(location - offset.to_f64(), window_type);
        let (under, loc) = match self.0.underlying_surface() {
            smithay::desktop::WindowSurface::Wayland(_) => {
                surface_under.map(|(surface, loc)| (PointerFocusTarget::WlSurface(surface), loc))
            }
        }?;
        Some((under, loc + offset))
    }

    pub fn with_surfaces<F>(&self, processor: F)
    where
        F: FnMut(&WlSurface, &smithay::wayland::compositor::SurfaceData),
    {
        self.0.with_surfaces(processor);
    }

    pub fn send_frame<T, F>(
        &self,
        output: &Output,
        time: T,
        throttle: Option<std::time::Duration>,
        primary_scan_out_output: F,
    ) where
        T: Into<std::time::Duration>,
        F: FnMut(&WlSurface, &smithay::wayland::compositor::SurfaceData) -> Option<Output> + Copy,
    {
        self.0.send_frame(output, time, throttle, primary_scan_out_output)
    }

    #[allow(dead_code)]
    pub fn send_dmabuf_feedback<'a, P, F>(
        &self,
        output: &Output,
        primary_scan_out_output: P,
        select_dmabuf_feedback: F,
    ) where
        P: FnMut(&WlSurface, &smithay::wayland::compositor::SurfaceData) -> Option<Output> + Copy,
        F: Fn(&WlSurface, &smithay::wayland::compositor::SurfaceData) -> &'a smithay::wayland::dmabuf::DmabufFeedback + Copy,
    {
        self.0.send_dmabuf_feedback(output, primary_scan_out_output, select_dmabuf_feedback)
    }

    pub fn take_presentation_feedback<F1, F2>(
        &self,
        output_feedback: &mut smithay::desktop::utils::OutputPresentationFeedback,
        primary_scan_out_output: F1,
        presentation_feedback_flags: F2,
    ) where
        F1: FnMut(&WlSurface, &smithay::wayland::compositor::SurfaceData) -> Option<Output> + Copy,
        F2: FnMut(&WlSurface, &smithay::wayland::compositor::SurfaceData)
            -> smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind
            + Copy,
    {
        self.0.take_presentation_feedback(output_feedback, primary_scan_out_output, presentation_feedback_flags)
    }

    #[inline]
    pub fn wl_surface(&self) -> Option<std::borrow::Cow<'_, WlSurface>> {
        self.0.wl_surface()
    }

    #[inline]
    #[allow(dead_code)]
    pub fn user_data(&self) -> &UserDataMap {
        self.0.user_data()
    }
}

impl IsAlive for WindowElement {
    #[inline]
    fn alive(&self) -> bool {
        self.0.alive()
    }
}

/// The server-side decoration focus target: clicking the titlebar drags,
/// clicking a traffic light acts.
#[derive(Debug, Clone, PartialEq)]
pub struct SSD(pub WindowElement);

impl IsAlive for SSD {
    #[inline]
    fn alive(&self) -> bool {
        self.0.alive()
    }
}

impl WaylandFocus for SSD {
    #[inline]
    fn wl_surface(&self) -> Option<std::borrow::Cow<'_, WlSurface>> {
        self.0.wl_surface()
    }
}

impl PointerTarget<TorxState> for SSD {
    fn enter(&self, _seat: &Seat<TorxState>, _data: &mut TorxState, _event: &MotionEvent) {}
    fn motion(&self, _seat: &Seat<TorxState>, _data: &mut TorxState, _event: &MotionEvent) {}
    fn relative_motion(
        &self,
        _seat: &Seat<TorxState>,
        _data: &mut TorxState,
        _event: &RelativeMotionEvent,
    ) {
    }

    fn button(&self, seat: &Seat<TorxState>, data: &mut TorxState, event: &ButtonEvent) {
        use smithay::backend::input::ButtonState;
        use smithay::utils::SERIAL_COUNTER as SCOUNTER;

        if event.state != ButtonState::Pressed || event.button != 0x110 {
            return; // left press only
        }
        // Titlebar-relative position: pointer location minus window origin.
        let window = self.0.clone();
        let Some(loc) = data.space.element_location(&window) else { return };
        // The event carries the pointer location; do NOT call
        // `pointer.current_location()` here: smithay holds the pointer
        // mutex while dispatching buttons, so querying it again
        // deadlocks the compositor. Same for the grab-start data below.
        let rel = data.last_pointer_pos - loc.to_f64();
        let x = rel.x as i32;
        let y = rel.y as i32;

        let in_zone = |z: (i32, i32)| x >= z.0 && x < z.1 && y >= 0 && y < TITLEBAR_H;

        if in_zone(CLOSE_ZONE) {
            crate::shell::close_window(data, &window);
            return;
        }
        if in_zone(MIN_ZONE) {
            crate::shell::minimize_window(data, &window);
            return;
        }
        if in_zone(MAX_ZONE) {
            crate::shell::toggle_maximize(data, &window);
            return;
        }

        // Titlebar drag: start a move grab under the pointer, building the
        // grab start data directly (anvil's pattern). Queue it: set_grab
        // from inside the button dispatch deadlocks the pointer mutex,
        // so the input loop applies it right after.
        if let Some(loc) = data.space.element_location(&window) {
            data.pending_move_grab =
                Some((window, loc, data.last_pointer_pos, event.button));
        }
    }

    fn axis(&self, _seat: &Seat<TorxState>, _data: &mut TorxState, _frame: AxisFrame) {}
    fn frame(&self, _seat: &Seat<TorxState>, _data: &mut TorxState) {}
    fn leave(&self, _seat: &Seat<TorxState>, _data: &mut TorxState, _serial: Serial, _time: u32) {}
    fn gesture_swipe_begin(&self, _s: &Seat<TorxState>, _d: &mut TorxState, _e: &GestureSwipeBeginEvent) {}
    fn gesture_swipe_update(&self, _s: &Seat<TorxState>, _d: &mut TorxState, _e: &GestureSwipeUpdateEvent) {}
    fn gesture_swipe_end(&self, _s: &Seat<TorxState>, _d: &mut TorxState, _e: &GestureSwipeEndEvent) {}
    fn gesture_pinch_begin(&self, _s: &Seat<TorxState>, _d: &mut TorxState, _e: &GesturePinchBeginEvent) {}
    fn gesture_pinch_update(&self, _s: &Seat<TorxState>, _d: &mut TorxState, _e: &GesturePinchUpdateEvent) {}
    fn gesture_pinch_end(&self, _s: &Seat<TorxState>, _d: &mut TorxState, _e: &GesturePinchEndEvent) {}
    fn gesture_hold_begin(&self, _s: &Seat<TorxState>, _d: &mut TorxState, _e: &GestureHoldBeginEvent) {}
    fn gesture_hold_end(&self, _s: &Seat<TorxState>, _d: &mut TorxState, _e: &GestureHoldEndEvent) {}
}

impl TouchTarget<TorxState> for SSD {
    fn down(&self, _seat: &Seat<TorxState>, _data: &mut TorxState, _e: &smithay::input::touch::DownEvent, _seq: Serial) {}
    fn up(&self, _seat: &Seat<TorxState>, _data: &mut TorxState, _e: &smithay::input::touch::UpEvent, _seq: Serial) {}
    fn motion(&self, _seat: &Seat<TorxState>, _data: &mut TorxState, _e: &smithay::input::touch::MotionEvent, _seq: Serial) {}
    fn frame(&self, _seat: &Seat<TorxState>, _data: &mut TorxState, _seq: Serial) {}
    fn cancel(&self, _seat: &Seat<TorxState>, _data: &mut TorxState, _seq: Serial) {}
    fn shape(&self, _seat: &Seat<TorxState>, _data: &mut TorxState, _e: &smithay::input::touch::ShapeEvent, _seq: Serial) {}
    fn orientation(&self, _seat: &Seat<TorxState>, _data: &mut TorxState, _e: &smithay::input::touch::OrientationEvent, _seq: Serial) {}
}

/// What the pointer is currently over.
#[derive(Debug, Clone, PartialEq)]
pub enum PointerFocusTarget {
    WlSurface(WlSurface),
    SSD(SSD),
}

impl IsAlive for PointerFocusTarget {
    fn alive(&self) -> bool {
        match self {
            PointerFocusTarget::WlSurface(s) => s.alive(),
            PointerFocusTarget::SSD(ssd) => ssd.alive(),
        }
    }
}

impl WaylandFocus for PointerFocusTarget {
    fn wl_surface(&self) -> Option<std::borrow::Cow<'_, WlSurface>> {
        match self {
            PointerFocusTarget::WlSurface(s) => Some(std::borrow::Cow::Borrowed(s)),
            PointerFocusTarget::SSD(ssd) => ssd.wl_surface(),
        }
    }
}

impl PointerTarget<TorxState> for PointerFocusTarget {
    fn enter(&self, seat: &Seat<TorxState>, data: &mut TorxState, event: &MotionEvent) {
        match self {
            PointerFocusTarget::WlSurface(s) => PointerTarget::enter(s, seat, data, event),
            PointerFocusTarget::SSD(ssd) => PointerTarget::enter(ssd, seat, data, event),
        }
    }
    fn motion(&self, seat: &Seat<TorxState>, data: &mut TorxState, event: &MotionEvent) {
        match self {
            PointerFocusTarget::WlSurface(s) => PointerTarget::motion(s, seat, data, event),
            PointerFocusTarget::SSD(ssd) => PointerTarget::motion(ssd, seat, data, event),
        }
    }
    fn relative_motion(&self, seat: &Seat<TorxState>, data: &mut TorxState, event: &RelativeMotionEvent) {
        match self {
            PointerFocusTarget::WlSurface(s) => PointerTarget::relative_motion(s, seat, data, event),
            PointerFocusTarget::SSD(ssd) => PointerTarget::relative_motion(ssd, seat, data, event),
        }
    }
    fn button(&self, seat: &Seat<TorxState>, data: &mut TorxState, event: &ButtonEvent) {
        match self {
            PointerFocusTarget::WlSurface(s) => PointerTarget::button(s, seat, data, event),
            PointerFocusTarget::SSD(ssd) => PointerTarget::button(ssd, seat, data, event),
        }
    }
    fn axis(&self, seat: &Seat<TorxState>, data: &mut TorxState, frame: AxisFrame) {
        match self {
            PointerFocusTarget::WlSurface(s) => PointerTarget::axis(s, seat, data, frame),
            PointerFocusTarget::SSD(ssd) => PointerTarget::axis(ssd, seat, data, frame),
        }
    }
    fn frame(&self, seat: &Seat<TorxState>, data: &mut TorxState) {
        match self {
            PointerFocusTarget::WlSurface(s) => PointerTarget::frame(s, seat, data),
            PointerFocusTarget::SSD(ssd) => PointerTarget::frame(ssd, seat, data),
        }
    }
    fn leave(&self, seat: &Seat<TorxState>, data: &mut TorxState, serial: Serial, time: u32) {
        match self {
            PointerFocusTarget::WlSurface(s) => PointerTarget::leave(s, seat, data, serial, time),
            PointerFocusTarget::SSD(ssd) => PointerTarget::leave(ssd, seat, data, serial, time),
        }
    }
    fn gesture_swipe_begin(&self, s: &Seat<TorxState>, d: &mut TorxState, e: &GestureSwipeBeginEvent) {
        match self {
            PointerFocusTarget::WlSurface(s_) => PointerTarget::gesture_swipe_begin(s_, s, d, e),
            PointerFocusTarget::SSD(ssd) => PointerTarget::gesture_swipe_begin(ssd, s, d, e),
        }
    }
    fn gesture_swipe_update(&self, s: &Seat<TorxState>, d: &mut TorxState, e: &GestureSwipeUpdateEvent) {
        match self {
            PointerFocusTarget::WlSurface(s_) => PointerTarget::gesture_swipe_update(s_, s, d, e),
            PointerFocusTarget::SSD(ssd) => PointerTarget::gesture_swipe_update(ssd, s, d, e),
        }
    }
    fn gesture_swipe_end(&self, s: &Seat<TorxState>, d: &mut TorxState, e: &GestureSwipeEndEvent) {
        match self {
            PointerFocusTarget::WlSurface(s_) => PointerTarget::gesture_swipe_end(s_, s, d, e),
            PointerFocusTarget::SSD(ssd) => PointerTarget::gesture_swipe_end(ssd, s, d, e),
        }
    }
    fn gesture_pinch_begin(&self, s: &Seat<TorxState>, d: &mut TorxState, e: &GesturePinchBeginEvent) {
        match self {
            PointerFocusTarget::WlSurface(s_) => PointerTarget::gesture_pinch_begin(s_, s, d, e),
            PointerFocusTarget::SSD(ssd) => PointerTarget::gesture_pinch_begin(ssd, s, d, e),
        }
    }
    fn gesture_pinch_update(&self, s: &Seat<TorxState>, d: &mut TorxState, e: &GesturePinchUpdateEvent) {
        match self {
            PointerFocusTarget::WlSurface(s_) => PointerTarget::gesture_pinch_update(s_, s, d, e),
            PointerFocusTarget::SSD(ssd) => PointerTarget::gesture_pinch_update(ssd, s, d, e),
        }
    }
    fn gesture_pinch_end(&self, s: &Seat<TorxState>, d: &mut TorxState, e: &GesturePinchEndEvent) {
        match self {
            PointerFocusTarget::WlSurface(s_) => PointerTarget::gesture_pinch_end(s_, s, d, e),
            PointerFocusTarget::SSD(ssd) => PointerTarget::gesture_pinch_end(ssd, s, d, e),
        }
    }
    fn gesture_hold_begin(&self, s: &Seat<TorxState>, d: &mut TorxState, e: &GestureHoldBeginEvent) {
        match self {
            PointerFocusTarget::WlSurface(s_) => PointerTarget::gesture_hold_begin(s_, s, d, e),
            PointerFocusTarget::SSD(ssd) => PointerTarget::gesture_hold_begin(ssd, s, d, e),
        }
    }
    fn gesture_hold_end(&self, s: &Seat<TorxState>, d: &mut TorxState, e: &GestureHoldEndEvent) {
        match self {
            PointerFocusTarget::WlSurface(s_) => PointerTarget::gesture_hold_end(s_, s, d, e),
            PointerFocusTarget::SSD(ssd) => PointerTarget::gesture_hold_end(ssd, s, d, e),
        }
    }
}

impl TouchTarget<TorxState> for PointerFocusTarget {
    fn down(&self, s: &Seat<TorxState>, d: &mut TorxState, e: &smithay::input::touch::DownEvent, seq: Serial) {
        if let PointerFocusTarget::WlSurface(s_) = self {
            TouchTarget::down(s_, s, d, e, seq);
        }
    }
    fn up(&self, s: &Seat<TorxState>, d: &mut TorxState, e: &smithay::input::touch::UpEvent, seq: Serial) {
        if let PointerFocusTarget::WlSurface(s_) = self {
            TouchTarget::up(s_, s, d, e, seq);
        }
    }
    fn motion(&self, s: &Seat<TorxState>, d: &mut TorxState, e: &smithay::input::touch::MotionEvent, seq: Serial) {
        if let PointerFocusTarget::WlSurface(s_) = self {
            TouchTarget::motion(s_, s, d, e, seq);
        }
    }
    fn frame(&self, s: &Seat<TorxState>, d: &mut TorxState, seq: Serial) {
        if let PointerFocusTarget::WlSurface(s_) = self {
            TouchTarget::frame(s_, s, d, seq);
        }
    }
    fn cancel(&self, s: &Seat<TorxState>, d: &mut TorxState, seq: Serial) {
        if let PointerFocusTarget::WlSurface(s_) = self {
            TouchTarget::cancel(s_, s, d, seq);
        }
    }
    fn shape(&self, s: &Seat<TorxState>, d: &mut TorxState, e: &smithay::input::touch::ShapeEvent, seq: Serial) {
        if let PointerFocusTarget::WlSurface(s_) = self {
            TouchTarget::shape(s_, s, d, e, seq);
        }
    }
    fn orientation(&self, s: &Seat<TorxState>, d: &mut TorxState, e: &smithay::input::touch::OrientationEvent, seq: Serial) {
        if let PointerFocusTarget::WlSurface(s_) = self {
            TouchTarget::orientation(s_, s, d, e, seq);
        }
    }
}

/// Keyboard focus: a window (v0.1), layer surfaces get keyboard focus
/// once third-party shells land.
#[derive(Debug, Clone, PartialEq)]
pub enum KeyboardFocusTarget {
    Window(Window),
    Popup(smithay::desktop::PopupKind),
}

impl From<WindowElement> for KeyboardFocusTarget {
    fn from(w: WindowElement) -> Self {
        KeyboardFocusTarget::Window(w.0)
    }
}

impl From<&WindowElement> for KeyboardFocusTarget {
    fn from(w: &WindowElement) -> Self {
        KeyboardFocusTarget::Window(w.0.clone())
    }
}

impl IsAlive for KeyboardFocusTarget {
    fn alive(&self) -> bool {
        match self {
            KeyboardFocusTarget::Window(w) => w.alive(),
            KeyboardFocusTarget::Popup(p) => p.alive(),
        }
    }
}

impl WaylandFocus for KeyboardFocusTarget {
    fn wl_surface(&self) -> Option<std::borrow::Cow<'_, WlSurface>> {
        match self {
            KeyboardFocusTarget::Window(w) => w.wl_surface(),
            KeyboardFocusTarget::Popup(p) => Some(std::borrow::Cow::Borrowed(p.wl_surface())),
        }
    }
}

impl From<smithay::desktop::PopupKind> for KeyboardFocusTarget {
    fn from(p: smithay::desktop::PopupKind) -> Self {
        KeyboardFocusTarget::Popup(p)
    }
}

impl From<KeyboardFocusTarget> for PointerFocusTarget {
    fn from(k: KeyboardFocusTarget) -> Self {
        match k {
            KeyboardFocusTarget::Window(w) => PointerFocusTarget::SSD(SSD(WindowElement(w))),
            KeyboardFocusTarget::Popup(p) => PointerFocusTarget::WlSurface(p.wl_surface().clone()),
        }
    }
}

/// Client check for grab validation (anvil `.0.same_client_as`).
pub fn same_client(target: &PointerFocusTarget, id: &smithay::reexports::wayland_server::backend::ObjectId) -> bool {
    target
        .wl_surface()
        .map(|s| s.id().same_client_as(id))
        .unwrap_or(false)
}

use smithay::desktop::WindowSurface;
use smithay::backend::input::KeyState;
use smithay::input::keyboard::{KeyboardTarget, KeysymHandle, ModifiersState};

#[allow(irrefutable_let_patterns)]
impl KeyboardTarget<TorxState> for KeyboardFocusTarget {
    fn enter(&self, seat: &Seat<TorxState>, data: &mut TorxState, keys: Vec<KeysymHandle<'_>>, serial: Serial) {
        match self {
            KeyboardFocusTarget::Window(w) => {
                if let WindowSurface::Wayland(xdg) = w.underlying_surface() {
                    KeyboardTarget::enter(xdg.wl_surface(), seat, data, keys, serial);
                }
            }
            KeyboardFocusTarget::Popup(p) => {
                KeyboardTarget::enter(p.wl_surface(), seat, data, keys, serial)
            }
        }
    }

    fn leave(&self, seat: &Seat<TorxState>, data: &mut TorxState, serial: Serial) {
        match self {
            KeyboardFocusTarget::Window(w) => {
                if let WindowSurface::Wayland(xdg) = w.underlying_surface() {
                    KeyboardTarget::leave(xdg.wl_surface(), seat, data, serial);
                }
            }
            KeyboardFocusTarget::Popup(p) => KeyboardTarget::leave(p.wl_surface(), seat, data, serial),
        }
    }

    fn key(
        &self,
        seat: &Seat<TorxState>,
        data: &mut TorxState,
        key: KeysymHandle<'_>,
        state: KeyState,
        serial: Serial,
        time: u32,
    ) {
        if std::env::var("TORX_DEBUG_KEYS").is_ok() {
            tracing::info!("focus.key reached");
        }
        match self {
            KeyboardFocusTarget::Window(w) => {
                if let WindowSurface::Wayland(xdg) = w.underlying_surface() {
                    if std::env::var("TORX_DEBUG_KEYS").is_ok() {
                        tracing::info!("focus.key wayland surface, forwarding");
                    }
                    KeyboardTarget::key(xdg.wl_surface(), seat, data, key, state, serial, time);
                } else if std::env::var("TORX_DEBUG_KEYS").is_ok() {
                    tracing::info!("focus.key NOT wayland surface, dropped");
                }
            }
            KeyboardFocusTarget::Popup(p) => {
                KeyboardTarget::key(p.wl_surface(), seat, data, key, state, serial, time)
            }
        }
    }

    fn modifiers(&self, seat: &Seat<TorxState>, data: &mut TorxState, modifiers: ModifiersState, serial: Serial) {
        match self {
            KeyboardFocusTarget::Window(w) => {
                if let WindowSurface::Wayland(xdg) = w.underlying_surface() {
                    KeyboardTarget::modifiers(xdg.wl_surface(), seat, data, modifiers, serial);
                }
            }
            KeyboardFocusTarget::Popup(p) => {
                KeyboardTarget::modifiers(p.wl_surface(), seat, data, modifiers, serial)
            }
        }
    }
}

impl SpaceElement for WindowElement {
    fn geometry(&self) -> Rectangle<i32, Logical> {
        let mut geo = SpaceElement::geometry(&self.0);
        if self.decoration_state().borrow().is_ssd {
            geo.size.h += TITLEBAR_H;
        }
        geo
    }

    fn bbox(&self) -> Rectangle<i32, Logical> {
        let mut bbox = SpaceElement::bbox(&self.0);
        if self.decoration_state().borrow().is_ssd {
            bbox.size.h += TITLEBAR_H;
        }
        bbox
    }

    fn is_in_input_region(&self, point: &Point<f64, Logical>) -> bool {
        if self.decoration_state().borrow().is_ssd {
            point.y < TITLEBAR_H as f64
                || SpaceElement::is_in_input_region(
                    &self.0,
                    &(*point - Point::from((0.0, TITLEBAR_H as f64))),
                )
        } else {
            SpaceElement::is_in_input_region(&self.0, point)
        }
    }

    fn z_index(&self) -> u8 {
        SpaceElement::z_index(&self.0)
    }

    fn set_activate(&self, activated: bool) {
        SpaceElement::set_activate(&self.0, activated);
    }
    fn output_enter(&self, output: &Output, overlap: Rectangle<i32, Logical>) {
        SpaceElement::output_enter(&self.0, output, overlap);
    }
    fn output_leave(&self, output: &Output) {
        SpaceElement::output_leave(&self.0, output);
    }
    fn refresh(&self) {
        SpaceElement::refresh(&self.0);
    }
}

render_elements!(
    pub WindowRenderElement<=GlesRenderer>;
    Window=WaylandSurfaceRenderElement<GlesRenderer>,
    Rounded=crate::rounded::RoundedSurfaceElement,
    Decoration=SolidColorRenderElement,
    Titlebar=smithay::backend::renderer::element::texture::TextureRenderElement<GlesTexture>,
);

impl AsRenderElements<GlesRenderer> for WindowElement
{
    type RenderElement = WindowRenderElement;

    fn render_elements<C: From<Self::RenderElement>>(
        &self,
        renderer: &mut GlesRenderer,
        mut location: Point<i32, smithay::utils::Physical>,
        scale: Scale<f64>,
        alpha: f32,
    ) -> Vec<C> {
        let bbox = SpaceElement::bbox(&self.0);
        let ssd = self.decoration_state();
        if !ssd.borrow().is_ssd || bbox.is_empty() {
            return AsRenderElements::render_elements(&self.0, renderer, location, scale, alpha)
                .into_iter()
                .map(C::from)
                .collect();
        }

        let window_geo = SpaceElement::geometry(&self.0);
        let width = window_geo.size.w;

        // Titlebar as ONE texture: bar + traffic lights + centered title.
        // Re-rastered only when the title or the width changes; the
        // position always derives from the element, so the bar follows
        // the window everywhere.
        let mut vec = Vec::new();
        let title = self
            .0
            .wl_surface()
            .and_then(|s| {
                smithay::wayland::compositor::with_states(&s, |states| {
                    states
                        .data_map
                        .get::<smithay::wayland::shell::xdg::XdgToplevelSurfaceData>()
                        .map(|d| d.lock().unwrap().title.clone().unwrap_or_default())
                })
            })
            .unwrap_or_default();
        let ssd_state = self.decoration_state();
        {
            let mut ssd = ssd_state.borrow_mut();
            let needs_re = match &ssd.title_cache {
                Some((t, w, _)) => t != &title || *w != width,
                None => true,
            };
            if needs_re {
                if let Some(pix) = crate::ui::raster_titlebar(&ssd.engine, width, &title) {
                    if let Ok(tex) = renderer.import_memory(
                        &pix.data,
                        Fourcc::Abgr8888,
                        smithay::utils::Size::from((pix.w, pix.h)),
                        false,
                    ) {
                        ssd.title_cache = Some((
                            title.clone(),
                            width,
                            TextureBuffer::from_texture(renderer, tex, 1, Transform::Normal, None),
                        ));
                    }
                }
            }
            if let Some((_, _, buf)) = &ssd.title_cache {
                vec.push(C::from(WindowRenderElement::Titlebar(
                    smithay::backend::renderer::element::texture::TextureRenderElement::from_texture_buffer(
                        location.to_f64(),
                        buf,
                        None,
                        None,
                        None,
                        smithay::backend::renderer::element::Kind::Unspecified,
                    ),
                )));
            }
        }
        drop(ssd_state);

        // Window content below the titlebar. The root surface (the LAST
        // element; subsurfaces and popups stack above it) is wrapped in a
        // RoundedSurfaceElement for rounded BOTTOM corners; the titlebar
        // texture carries the rounded top corners. Fullscreen stays square.
        location.y += (scale.y * TITLEBAR_H as f64) as i32;
        let mut window_elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
            AsRenderElements::render_elements(&self.0, renderer, location, scale, alpha);
        let fullscreen = self
            .0
            .toplevel()
            .map(|t| {
                t.current_state()
                    .states
                    .contains(smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State::Fullscreen)
            })
            .unwrap_or(false);
        let rounded = if fullscreen || window_elements.is_empty() {
            None
        } else {
            crate::rounded::program(renderer)
        };
        let root = match &rounded {
            Some(_) => window_elements.pop(),
            None => None,
        };
        vec.extend(window_elements.into_iter().map(|e| C::from(WindowRenderElement::Window(e))));
        if let (Some(root), Some(program)) = (root, rounded) {
            let r = crate::rounded::window_radius();
            vec.push(C::from(WindowRenderElement::Rounded(
                crate::rounded::RoundedSurfaceElement::new(root, [0.0, 0.0, r, r], scale.x, program),
            )));
        }
        vec
    }
}

/// Solid color geometry for the titlebar (logical rect + color).
pub struct SolidTitlebar {
    /// Buffers kept per-window once the GPU chrome milestone replaces the
    /// per-frame recreation below.
    #[allow(dead_code)]
    pub bar: SolidColorBuffer,
    #[allow(dead_code)]
    pub close: SolidColorBuffer,
    #[allow(dead_code)]
    pub min: SolidColorBuffer,
    #[allow(dead_code)]
    pub max: SolidColorBuffer,
}

impl SolidTitlebar {
    pub fn new(width: i32) -> SolidTitlebar {
        SolidTitlebar {
            bar: SolidColorBuffer::new((width, TITLEBAR_H), TITLEBAR_COLOR),
            close: SolidColorBuffer::new((LIGHT_SIZE, LIGHT_SIZE), LIGHT_CLOSE),
            min: SolidColorBuffer::new((LIGHT_SIZE, LIGHT_SIZE), LIGHT_MIN),
            max: SolidColorBuffer::new((LIGHT_SIZE, LIGHT_SIZE), LIGHT_MAX),
        }
    }

    /// (logical rect, color) pairs; the compositor converts to physical.
    pub fn elements(&mut self, _width: i32) -> Vec<(Rectangle<i32, Logical>, [f32; 4])> {
        vec![
            (Rectangle::new((0, 0).into(), (_width, TITLEBAR_H).into()), TITLEBAR_COLOR),
            (
                Rectangle::new((LIGHT_X0, LIGHT_Y).into(), (LIGHT_SIZE, LIGHT_SIZE).into()),
                LIGHT_CLOSE,
            ),
            (
                Rectangle::new((LIGHT_X0 + LIGHT_SPACING, LIGHT_Y).into(), (LIGHT_SIZE, LIGHT_SIZE).into()),
                LIGHT_MIN,
            ),
            (
                Rectangle::new((LIGHT_X0 + 2 * LIGHT_SPACING, LIGHT_Y).into(), (LIGHT_SIZE, LIGHT_SIZE).into()),
                LIGHT_MAX,
            ),
        ]
    }
}

impl std::fmt::Debug for WindowRenderElement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Window(arg0) => f.debug_tuple("Window").field(arg0).finish(),
            Self::Decoration(arg0) => f.debug_tuple("Decoration").field(arg0).finish(),
            Self::Rounded(arg0) => f.debug_tuple("Rounded").field(arg0).finish(),
            Self::Titlebar(arg0) => f.debug_tuple("Titlebar").field(arg0).finish(),
            Self::_GenericCatcher(arg0) => f.debug_tuple("_GenericCatcher").field(arg0).finish(),
        }
    }
}
