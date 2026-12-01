//! Wayland shell handling: surface commits, xdg toplevels and the Dock
//! mode window operations (open, close, minimize, maximize, spaces).

use std::cell::RefCell;

use smithay::{
    backend::renderer::utils::on_commit_buffer_handler,
    desktop::{
        find_popup_root_surface, get_popup_toplevel_coords, layer_map_for_output, space::SpaceElement,
        PopupKeyboardGrab, PopupKind, PopupPointerGrab, PopupUngrabStrategy, Window, WindowSurfaceType,
    },
    input::{pointer::Focus, Seat},
    reexports::{
        wayland_protocols::xdg::{shell::server::xdg_toplevel},
        wayland_server::{
            protocol::{wl_output, wl_seat, wl_surface::WlSurface},
            Client, Resource,
        },
    },
    utils::{IsAlive, Logical, Point, Rectangle, Size},
    wayland::{
        buffer::BufferHandler,
        compositor::{
            get_parent, is_sync_subsurface, with_states, with_surface_tree_upward,
            BufferAssignment, CompositorClientState, CompositorHandler, SurfaceAttributes,
            TraversalAction,
        },
        dmabuf::get_dmabuf,
        shell::xdg::{
            Configure, PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler,
            XdgShellState, XdgToplevelSurfaceData,
        },
    },
};

use torx_layout::LayoutEngine as _;

use crate::{
    element::WindowElement,
    grabs::{PointerMoveSurfaceGrab, PointerResizeSurfaceGrab, ResizeData, ResizeEdge, ResizeState, SurfaceData},
    state::{ClientState, TorxState},
};


impl BufferHandler for TorxState {
    fn buffer_destroyed(&mut self, _buffer: &smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer) {}
}

impl CompositorHandler for TorxState {
    fn compositor_state(&mut self) -> &mut smithay::wayland::compositor::CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        if let Some(state) = client.get_data::<ClientState>() {
            return &state.compositor_state;
        }
        panic!("unknown client data type");
    }

    fn new_surface(&mut self, surface: &WlSurface) {
        // dmabuf readiness blocker (hardware clients wait for their buffer).
        smithay::wayland::compositor::add_pre_commit_hook::<Self, _>(surface, |state, _dh, surface| {
            let maybe_dmabuf = with_states(surface, |surface_data| {
                surface_data
                    .cached_state
                    .get::<SurfaceAttributes>()
                    .pending()
                    .buffer
                    .as_ref()
                    .and_then(|assignment| match assignment {
                        BufferAssignment::NewBuffer(buffer) => get_dmabuf(buffer).cloned().ok(),
                        _ => None,
                    })
            });
            if let Some(dmabuf) = maybe_dmabuf {
                if let Ok((blocker, source)) = dmabuf.generate_blocker(smithay::reexports::calloop::Interest::READ) {
                    if let Some(client) = surface.client() {
                        let res = state.handle.insert_source(source, move |_, _, data: &mut TorxState| {
                            let dh = data.display_handle.clone();
                            data.client_compositor_state(&client).blocker_cleared(data, &dh);
                            Ok(())
                        });
                        if res.is_ok() {
                            smithay::wayland::compositor::add_blocker(surface, blocker);
                        }
                    }
                }
            }
        });
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);

        if !is_sync_subsurface(surface) {
            let mut root = surface.clone();
            while let Some(parent) = get_parent(&root) {
                root = parent;
            }
            if let Some(window) = self.window_for_surface(&root) {
                window.0.on_commit();

                if &root == surface {
                    let buffer_offset = with_states(surface, |states| {
                        states
                            .cached_state
                            .get::<SurfaceAttributes>()
                            .current()
                            .buffer_delta
                            .take()
                    });
                    if let Some(buffer_offset) = buffer_offset {
                        if let Some(current_loc) = self.space.element_location(&window) {
                            self.space.map_element(window, current_loc + buffer_offset, false);
                        }
                    }
                }
            }
        }
        self.popups.commit(surface);

        if matches!(&self.cursor_status, smithay::input::pointer::CursorImageStatus::Surface(cursor_surface) if cursor_surface == surface)
        {
            with_states(surface, |states| {
                let attrs = states.data_map.get::<smithay::input::pointer::CursorImageSurfaceData>();
                if let Some(mut attrs) = attrs.map(|a| a.lock().unwrap()) {
                    let buffer_delta = states
                        .cached_state
                        .get::<SurfaceAttributes>()
                        .current()
                        .buffer_delta
                        .take();
                    if let Some(buffer_delta) = buffer_delta {
                        attrs.hotspot -= buffer_delta;
                    }
                }
            });
        }

        ensure_initial_configure(surface, &self.space, &mut self.popups);
    }
}

fn ensure_initial_configure(surface: &WlSurface, space: &smithay::desktop::Space<WindowElement>, popups: &mut smithay::desktop::PopupManager) {
    with_surface_tree_upward(
        surface,
        (),
        |_, _, _| TraversalAction::DoChildren(()),
        |_, states, _| {
            states
                .data_map
                .insert_if_missing(|| RefCell::new(SurfaceData::default()));
        },
        |_, _, _| true,
    );

    if let Some(window) = space
        .elements()
        .find(|window| window.wl_surface().map(|s| &*s == surface).unwrap_or(false))
        .cloned()
    {
        if let Some(toplevel) = window.0.toplevel() {
            let initial_configure_sent = with_states(surface, |states| {
                states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .initial_configure_sent
            });
            if !initial_configure_sent {
                toplevel.send_configure();
            }
        }

        with_states(surface, |states| {
            let mut data = states
                .data_map
                .get::<RefCell<SurfaceData>>()
                .unwrap()
                .borrow_mut();
            if let ResizeState::WaitingForCommit(_) = data.resize_state {
                data.resize_state = ResizeState::NotResizing;
            }
        });
        return;
    }

    if let Some(popup) = popups.find_popup(surface) {
        let popup = match popup {
            PopupKind::Xdg(ref popup) => popup,
            PopupKind::InputMethod(_) => return,
        };
        if !popup.is_initial_configure_sent() {
            popup.send_configure().expect("initial configure failed");
        }
        return;
    }

    if let Some(output) = space.outputs().find(|o| {
        let map = layer_map_for_output(o);
        map.layer_for_surface(surface, WindowSurfaceType::TOPLEVEL).is_some()
    }) {
        let initial_configure_sent = with_states(surface, |states| {
            states
                .data_map
                .get::<smithay::wayland::shell::wlr_layer::LayerSurfaceData>()
                .unwrap()
                .lock()
                .unwrap()
                .initial_configure_sent
        });
        let mut map = layer_map_for_output(output);
        map.arrange();
        if !initial_configure_sent {
            let layer = map
                .layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
                .unwrap();
            layer.layer_surface().send_configure();
        }
    }
}

impl XdgShellHandler for TorxState {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        let window =
            WindowElement::new(Window::new_wayland_window(surface.clone()), self.ui.clone());
        crate::shell::open_window(self, window);
        smithay::wayland::compositor::add_post_commit_hook(surface.wl_surface(), |state: &mut TorxState, _, surface| {
            handle_toplevel_commit(state, surface);
        });
    }

    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        unconstrain_popup(self, &surface);
        if let Err(err) = self.popups.track_popup(PopupKind::from(surface)) {
            tracing::warn!("failed to track popup: {err}");
        }
    }

    fn reposition_request(&mut self, surface: PopupSurface, positioner: PositionerState, token: u32) {
        surface.with_pending_state(|state| {
            let geometry = positioner.get_geometry();
            state.geometry = geometry;
            state.positioner = positioner;
        });
        unconstrain_popup(self, &surface);
        surface.send_repositioned(token);
    }

    fn move_request(&mut self, surface: ToplevelSurface, seat: wl_seat::WlSeat, serial: smithay::utils::Serial) {
        let seat: Seat<TorxState> = Seat::from_resource(&seat).unwrap();
        move_request_xdg(self, &surface, &seat, serial);
    }

    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        seat: wl_seat::WlSeat,
        serial: smithay::utils::Serial,
        edges: xdg_toplevel::ResizeEdge,
    ) {
        let seat: Seat<TorxState> = Seat::from_resource(&seat).unwrap();
        let pointer = seat.get_pointer().unwrap();
        if !pointer.has_grab(serial) {
            return;
        }
        let start_data = pointer.grab_start_data().unwrap();
        let Some(window) = self.window_for_surface(surface.wl_surface()) else {
            return;
        };
        if start_data.focus.is_none()
            || !crate::element::same_client(
                &start_data.focus.as_ref().unwrap().0,
                &surface.wl_surface().id(),
            )
        {
            return;
        }

        let geometry = window.geometry();
        let loc = self.space.element_location(&window).unwrap();
        let (initial_window_location, initial_window_size) = (loc, geometry.size);

        with_states(surface.wl_surface(), move |states| {
            states
                .data_map
                .get::<RefCell<SurfaceData>>()
                .unwrap()
                .borrow_mut()
                .resize_state = ResizeState::Resizing(ResizeData {
                edges: edges.into(),
                initial_window_location,
                initial_window_size,
            });
        });

        let grab = PointerResizeSurfaceGrab {
            start_data,
            window,
            edges: edges.into(),
            initial_window_location,
            initial_window_size,
            last_window_size: initial_window_size,
        };
        pointer.set_grab(self, grab, serial, Focus::Clear);
    }

    fn ack_configure(&mut self, surface: WlSurface, configure: Configure) {
        if let Configure::Toplevel(configure) = configure {
            if let Some(serial) = with_states(&surface, |states| {
                if let Some(data) = states.data_map.get::<RefCell<SurfaceData>>() {
                    if let ResizeState::WaitingForFinalAck(_, serial) = data.borrow().resize_state {
                        return Some(serial);
                    }
                }
                None
            }) {
                let is_resizing = with_states(&surface, |states| {
                    states
                        .data_map
                        .get::<XdgToplevelSurfaceData>()
                        .unwrap()
                        .lock()
                        .unwrap()
                        .current
                        .states
                        .contains(xdg_toplevel::State::Resizing)
                });
                if configure.serial >= serial && is_resizing {
                    with_states(&surface, |states| {
                        let mut data = states
                            .data_map
                            .get::<RefCell<SurfaceData>>()
                            .unwrap()
                            .borrow_mut();
                        if let ResizeState::WaitingForFinalAck(resize_data, _) = data.resize_state {
                            data.resize_state = ResizeState::WaitingForCommit(resize_data);
                        }
                    });
                }
            }
        }
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, wl_output: Option<wl_output::WlOutput>) {
        if surface
            .current_state()
            .capabilities
            .contains(xdg_toplevel::WmCapabilities::Fullscreen)
        {
            crate::shell::set_fullscreen(self, &surface, true, wl_output);
        }
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        crate::shell::set_fullscreen(self, &surface, false, None);
        surface.send_pending_configure();
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        if surface
            .current_state()
            .capabilities
            .contains(xdg_toplevel::WmCapabilities::Maximize)
        {
            if let Some(window) = self.window_for_surface(surface.wl_surface()) {
                crate::shell::toggle_maximize(self, &window);
            }
        }
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        if let Some(window) = self.window_for_surface(surface.wl_surface()) {
            crate::shell::toggle_maximize(self, &window);
        }
        surface.send_pending_configure();
    }

    fn grab(&mut self, surface: PopupSurface, seat: wl_seat::WlSeat, serial: smithay::utils::Serial) {
        let seat: Seat<TorxState> = Seat::from_resource(&seat).unwrap();
        let kind = PopupKind::Xdg(surface);
        if let Some(root) = find_popup_root_surface(&kind).ok().and_then(|root| {
            self.space
                .elements()
                .find(|w| w.wl_surface().map(|s| *s == root).unwrap_or(false))
                .cloned()
                .map(crate::element::KeyboardFocusTarget::from)
        }) {
            let ret = self.popups.grab_popup(root, kind, &seat, serial);
            if let Ok(mut grab) = ret {
                if let Some(keyboard) = seat.get_keyboard() {
                    if keyboard.is_grabbed()
                        && !(keyboard.has_grab(serial)
                            || keyboard.has_grab(grab.previous_serial().unwrap_or(serial)))
                    {
                        grab.ungrab(PopupUngrabStrategy::All);
                        return;
                    }
                    keyboard.set_focus(self, grab.current_grab(), serial);
                    keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
                }
                if let Some(pointer) = seat.get_pointer() {
                    if pointer.is_grabbed()
                        && !(pointer.has_grab(serial)
                            || pointer.has_grab(grab.previous_serial().unwrap_or_else(|| grab.serial())))
                    {
                        grab.ungrab(PopupUngrabStrategy::All);
                        return;
                    }
                    pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
                }
            }
        }
    }
}

fn unconstrain_popup(state: &TorxState, popup: &PopupSurface) {
    let Ok(root) = find_popup_root_surface(&PopupKind::Xdg(popup.clone())) else {
        return;
    };
    let Some(window) = state.window_for_surface(&root) else {
        return;
    };
    let mut outputs_for_window = state.space.outputs_for_element(&window);
    if outputs_for_window.is_empty() {
        return;
    }
    let mut outputs_geo = state.space.output_geometry(&outputs_for_window.pop().unwrap()).unwrap();
    for output in outputs_for_window {
        outputs_geo = outputs_geo.merge(state.space.output_geometry(&output).unwrap());
    }
    let window_geo = state.space.element_geometry(&window).unwrap();
    let mut target = outputs_geo;
    target.loc -= get_popup_toplevel_coords(&PopupKind::Xdg(popup.clone()));
    target.loc -= window_geo.loc;
    popup.with_pending_state(|s| {
        s.geometry = s.positioner.get_unconstrained_geometry(target);
    });
}

fn handle_toplevel_commit(state: &mut TorxState, surface: &WlSurface) -> Option<()> {
    let window = state
        .space
        .elements()
        .find(|w| w.wl_surface().as_deref() == Some(surface))
        .cloned()?;

    // Clients that never bound xdg-decoration: classify once (CSD or not).
    window.probe_csd();

    let mut window_loc = state.space.element_location(&window)?;
    let geometry = window.geometry();

    let new_loc: Point<Option<i32>, Logical> = with_states(window.wl_surface().as_deref()?, |states| {
        let data = states.data_map.get::<RefCell<SurfaceData>>()?.borrow_mut();
        if let ResizeState::Resizing(resize_data) = data.resize_state {
            let edges = resize_data.edges;
            let loc = resize_data.initial_window_location;
            let size = resize_data.initial_window_size;
            edges.intersects(ResizeEdge::TOP_LEFT).then(|| {
                let new_x = edges
                    .intersects(ResizeEdge::LEFT)
                    .then_some(loc.x + (size.w - geometry.size.w));
                let new_y = edges
                    .intersects(ResizeEdge::TOP)
                    .then_some(loc.y + (size.h - geometry.size.h));
                (new_x, new_y).into()
            })
        } else {
            None
        }
    })?;

    if let Some(new_x) = new_loc.x {
        window_loc.x = new_x;
    }
    if let Some(new_y) = new_loc.y {
        window_loc.y = new_y;
    }
    if new_loc.x.is_some() || new_loc.y.is_some() {
        state.space.map_element(window, window_loc, false);
    }
    Some(())
}

smithay::delegate_xdg_shell!(TorxState);

// Dock-mode window operations

/// Map a new window: cascade inside the usable area, raise + focus.
pub fn open_window(state: &mut TorxState, window: WindowElement) {
    let now_ms = state.clock.now().as_millis() as u32;
    let id = state.next_window_id;
    state.next_window_id += 1;

    let area = state.usable_area();
    // v0.1: cascaded default size; client-requested initial sizes come
    // with a later chrome update.
    let rect = state.engine.add_cascaded(id, to_torx_rect(area), None);

    let managed = crate::state::ManagedWindow {
        element: window.clone(),
        torx_id: id,
        workspace: state.workspace,
        minimized: false,
        open_at_ms: now_ms,
        // (open_at_ms drives the open fade once the tween pass lands in C9)
    };
    state.windows.push(managed);

    // Give the client its preferred bounds hint (usable area) and send
    // the initial configure: without it the client waits for the first
    // configure forever and NEVER maps (apps launched but drew nothing).
    if let Some(toplevel) = window.0.toplevel() {
        toplevel.with_pending_state(|s| {
            s.bounds = Some(usable_size(state));
        });
        match toplevel.send_pending_configure() {
            Some(serial) => tracing::info!("initial configure sent serial={:?}", serial),
            None => tracing::warn!("no pending configure for new window (bounds did not change?)"),
        }
    } else {
        tracing::warn!("new window has no toplevel, cannot configure");
    }

    state
        .space
        .map_element(window.clone(), (rect.x, rect.y), true);
    crate::shell::focus_window_element(state, &WindowElementRef(&window));
}

/// Focus (raise + keyboard) a mapped window.
pub struct WindowElementRef<'a>(pub &'a WindowElement);

pub fn focus_window_element(state: &mut TorxState, element: &WindowElementRef<'_>) {
    let serial = smithay::utils::SERIAL_COUNTER.next_serial();
    state.space.raise_element(element.0, true);
    if let Some(keyboard) = state.seat.get_keyboard() {
        keyboard.set_focus(
            state,
            Some(crate::element::KeyboardFocusTarget::from(element.0.clone())),
            serial,
        );
    }
}

pub fn to_torx_rect(r: Rectangle<i32, Logical>) -> torx_layout::Rect {
    torx_layout::Rect::new(r.loc.x, r.loc.y, r.size.w.max(0) as u32, r.size.h.max(0) as u32)
}

#[allow(dead_code)]
pub fn to_smithy_rect(r: torx_layout::Rect) -> Rectangle<i32, Logical> {
    Rectangle::new((r.x, r.y).into(), (r.w as i32, r.h as i32).into())
}

fn usable_size(state: &TorxState) -> Size<i32, Logical> {
    state.usable_area().size
}

/// Sync the engine's floating rect after protocol-side moves (drags).
pub fn sync_window_rect(state: &mut TorxState, element: &WindowElement) {
    let Some(loc) = state.space.element_location(element) else { return };
    let Some(managed) = state
        .windows
        .iter_mut()
        .find(|m| m.element.wl_surface() == element.wl_surface())
    else {
        return;
    };
    let geo = element.geometry();
    let w = geo.size.w.max(1) as u32;
    let h = geo.size.h.max(1) as u32;
    // SSD windows: content is below the titlebar; the engine rect covers
    // the whole frame.
    let rect = torx_layout::Rect::new(loc.x, loc.y, w, h);
    if let Some(win) = state.engine.window(managed.torx_id) {
        let maximized = win.maximized;
        if maximized {
            return; // drags unmaximize via the engine in move_by
        }
    }
    if let Some(w) = state.engine.window_mut(managed.torx_id) {
        w.rect = rect;
    }
}

pub fn close_window(_state: &mut TorxState, element: &WindowElement) {
    if let Some(toplevel) = element.0.toplevel() {
        toplevel.send_close();
    }
}

pub fn minimize_window(state: &mut TorxState, element: &WindowElement) {
    let Some(managed) = state.windows.iter_mut().find(|m| m.element == *element) else {
        return;
    };
    if managed.minimized {
        return;
    }
    managed.minimized = true;
    state.engine.minimize(managed.torx_id);
    // Remember the current rect for restore.
    if let Some(loc) = state.space.element_location(element) {
        let geo = element.geometry();
        if let Some(w) = state.engine.window_mut(managed.torx_id) {
            w.rect = torx_layout::Rect::new(loc.x, loc.y, geo.size.w.max(1) as u32, geo.size.h.max(1) as u32);
        }
    }
    state.space.unmap_elem(element);
    // Refocus the next window on this space.
    let next = state
        .windows
        .iter()
        .filter(|w| w.workspace == state.workspace && !w.minimized)
        .map(|w| w.element.clone())
        .next();
    if let Some(next) = next {
        focus_window_element(state, &WindowElementRef(&next));
    }
}

pub fn unminimize_window(state: &mut TorxState, torx_id: u64) {
    let Some(managed) = state.windows.iter().find(|m| m.torx_id == torx_id).cloned() else {
        return;
    };
    if !managed.minimized {
        return;
    }
    state.engine.unminimize(torx_id);
    let rect = state
        .engine
        .window(torx_id)
        .map(|w| w.rect)
        .unwrap_or_default();
    if let Some(m) = state.windows.iter_mut().find(|m| m.torx_id == torx_id) {
        m.minimized = false;
    }
    state
        .space
        .map_element(managed.element.clone(), (rect.x, rect.y), true);
    focus_window_element(state, &WindowElementRef(&managed.element));
}

pub fn toggle_maximize(state: &mut TorxState, element: &WindowElement) {
    let Some(toplevel) = element.0.toplevel() else { return };
    let area = state.usable_area();
    let is_max = toplevel.current_state().states.contains(xdg_toplevel::State::Maximized);
    if is_max {
        toplevel.with_pending_state(|s| {
            s.states.unset(xdg_toplevel::State::Maximized);
            s.size = None;
        });
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
        // Restore the engine rect (position from the engine).
        let Some(managed) = state.windows.iter().find(|m| m.element == *element) else { return };
        if let Some(w) = state.engine.window(managed.torx_id) {
            let r = w.restore_rect();
            state.space.map_element(element.clone(), (r.x, r.y), true);
        }
    } else {
        let target = state
            .space
            .outputs_for_element(element)
            .first()
            .and_then(|o| state.space.output_geometry(o))
            .unwrap_or(area);
        toplevel.with_pending_state(|s| {
            s.states.set(xdg_toplevel::State::Maximized);
            s.size = Some(target.size);
        });
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
        state.space.map_element(element.clone(), target.loc, true);
    }
    crate::shell::sync_window_rect(state, element);
}

pub fn set_fullscreen(
    state: &mut TorxState,
    surface: &ToplevelSurface,
    on: bool,
    wl_output: Option<wl_output::WlOutput>,
) {
    let Some(window) = state.window_for_surface(surface.wl_surface()) else {
        return;
    };
    if on {
        let output = wl_output
            .as_ref()
            .and_then(smithay::output::Output::from_resource)
            .or_else(|| state.space.outputs_for_element(&window).first().cloned())
            .or_else(|| state.output.clone());
        let geometry = output
            .as_ref()
            .and_then(|o| state.space.output_geometry(o))
            .unwrap_or_default();
        surface.with_pending_state(|s| {
            s.states.set(xdg_toplevel::State::Fullscreen);
            s.size = Some(geometry.size);
            s.fullscreen_output = wl_output.clone();
        });
        state.fullscreen = Some(window.clone());
        state.space.map_element(window, geometry.loc, true);
        surface.send_pending_configure();
    } else {
        surface.with_pending_state(|s| {
            s.states.unset(xdg_toplevel::State::Fullscreen);
            s.size = None;
            s.fullscreen_output = None;
        });
        state.fullscreen = None;
        surface.send_pending_configure();
    }
}

pub fn switch_space(state: &mut TorxState, to: u32) {
    let to = to.clamp(1, state.space_count);
    if to == state.workspace {
        return;
    }
    // Unmap everything on the current space, remembering rects.
    let mapped: Vec<WindowElement> = state.space.elements().cloned().collect();
    for el in &mapped {
        if let Some(loc) = state.space.element_location(el) {
            let geo = el.geometry();
            if let Some(m) = state.windows.iter().find(|m| m.element == *el) {
                if let Some(w) = state.engine.window_mut(m.torx_id) {
                    w.rect = torx_layout::Rect::new(loc.x, loc.y, geo.size.w.max(1) as u32, geo.size.h.max(1) as u32);
                }
            }
        }
        state.space.unmap_elem(el);
    }
    state.workspace = to;
    // Map the windows of the target space.
    let to_map: Vec<crate::state::ManagedWindow> = state
        .windows
        .iter()
        .filter(|m| m.workspace == to && !m.minimized)
        .cloned()
        .collect();
    for m in to_map {
        if !m.element.alive() {
            continue;
        }
        let rect = state
            .engine
            .window(m.torx_id)
            .map(|w| w.rect)
            .unwrap_or_default();
        state.space.map_element(m.element.clone(), (rect.x, rect.y), false);
    }
    // Focus the most recent window on the new space.
    let focus_target = state.windows.iter().find(|m| m.workspace == to && !m.minimized).map(|m| m.element.clone());
    if let Some(target) = focus_target {
        focus_window_element(state, &WindowElementRef(&target));
    }
}

pub fn move_to_space(state: &mut TorxState, element: &WindowElement, to: u32) {
    let to = to.clamp(1, state.space_count);
    if let Some(m) = state.windows.iter_mut().find(|m| m.element == *element) {
        m.workspace = to;
    }
    if to != state.workspace {
        // Unmap from the current space view.
        state.space.unmap_elem(element);
    }
}

/// Cycle keyboard focus across windows on the current space (Super+Tab).
pub fn cycle_focus(state: &mut TorxState) {
    let candidates: Vec<WindowElement> = state
        .space
        .elements()
        .cloned()
        .collect();
    if candidates.len() < 2 {
        return;
    }
    // The top of the stack is first in space.elements(); cycle sends it to
    // the back.
    let top = candidates[0].clone();
    let serial = smithay::utils::SERIAL_COUNTER.next_serial();
    state.space.raise_element(&candidates[1], true);
    if let Some(keyboard) = state.seat.get_keyboard() {
        keyboard.set_focus(
            state,
            Some(crate::element::KeyboardFocusTarget::from(candidates[1].clone())),
            serial,
        );
    }
    let _ = top;
}

/// Cleanup dead windows (clients closed): returns true when something
/// changed so the shell repaints.
pub fn cleanup_windows(state: &mut TorxState) -> bool {
    let mut changed = false;
    let dead: Vec<crate::state::ManagedWindow> = state
        .windows
        .iter()
        .filter(|m| !m.element.alive())
        .cloned()
        .collect();
    for d in dead {
        state.windows.retain(|m| m.torx_id != d.torx_id);
        state.engine.remove(d.torx_id);
        changed = true;
    }
    if state.fullscreen.as_ref().map(|w| !w.alive()).unwrap_or(false) {
        state.fullscreen = None;
        changed = true;
    }
    changed
}

/// Re-map windows according to the engine state (used after config
/// reloads and mode switches). Dock mode = floating engine.
pub fn arrange(state: &mut TorxState) {
    let area = state.usable_area();
    let mapped: Vec<WindowElement> = state.space.elements().cloned().collect();
    let infos: Vec<torx_layout::WindowInfo> = mapped
        .iter()
        .map(|el| {
            let loc = state.space.element_location(el).unwrap_or_default();
            let geo = el.geometry();
            torx_layout::WindowInfo {
                id: state
                    .windows
                    .iter()
                    .find(|m| m.element == *el)
                    .map(|m| m.torx_id)
                    .unwrap_or(0),
                rect: torx_layout::Rect::new(loc.x, loc.y, geo.size.w.max(1) as u32, geo.size.h.max(1) as u32),
                min_size: (1, 1),
                maximized: false,
                minimized: false,
                resizable: true,
            }
        })
        .collect();
    let placements = state.engine.arrange(&infos, to_torx_rect(area));
    for p in placements {
        if let Some(el) = mapped
            .iter()
            .find(|el| state.windows.iter().find(|m| m.element == **el).map(|m| m.torx_id) == Some(p.id))
        {
            if !p.visible {
                state.space.unmap_elem(el);
                continue;
            }
            if let Some(toplevel) = el.0.toplevel() {
                toplevel.with_pending_state(|s| {
                    s.size = Some((p.rect.w as i32, p.rect.h as i32).into());
                });
                toplevel.send_pending_configure();
            }
            state.space.map_element(el.clone(), (p.rect.x, p.rect.y), false);
        }
    }
}

pub fn move_request_xdg(state: &mut TorxState, surface: &ToplevelSurface, seat: &Seat<TorxState>, serial: smithay::utils::Serial) {
    let pointer = seat.get_pointer().unwrap();
    if !pointer.has_grab(serial) {
        return;
    }
    let start_data = pointer.grab_start_data().unwrap();
    let Some(window) = state.window_for_surface(surface.wl_surface()) else {
        return;
    };
    if start_data.focus.is_none()
        || !crate::element::same_client(
            &start_data.focus.as_ref().unwrap().0,
            &surface.wl_surface().id(),
        )
    {
        return;
    }
    let mut initial_window_location = state.space.element_location(&window).unwrap();
    let current_state = surface.current_state();
    if current_state.states.contains(xdg_toplevel::State::Maximized) {
        surface.with_pending_state(|s| {
            s.states.unset(xdg_toplevel::State::Maximized);
            s.size = None;
        });
        surface.send_configure();
        let pos = pointer.current_location();
        initial_window_location = (pos.x as i32, pos.y as i32).into();
    }
    let grab = PointerMoveSurfaceGrab {
        start_data,
        window,
        initial_window_location,
    };
    pointer.set_grab(state, grab, serial, Focus::Clear);
}

/// Snap windows dragged to screen edges (Dock mode niceness).
pub fn snap_on_drag_end(state: &mut TorxState, element: &WindowElement) {
    let Some(loc) = state.space.element_location(element) else { return };
    let geo = element.geometry();
    let area = state.usable_area();
    let threshold = 12;
    let res = torx_layout::floating::snap::snap_rect(
        torx_layout::Rect::new(loc.x, loc.y, geo.size.w.max(1) as u32, geo.size.h.max(1) as u32),
        to_torx_rect(area),
        threshold,
    );
    if res.snapped {
        state.space.map_element(element.clone(), (res.rect.x, res.rect.y), true);
        sync_window_rect(state, element);
    }
}

