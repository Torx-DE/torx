//! Input dispatch: config-driven keybinds and pointer interaction
//! (click-to-focus, chrome clicks, drags). Mirrors anvil's winit paths.

use smithay::{
    backend::input::{
        AbsolutePositionEvent as _, Axis, AxisSource, Event, InputBackend, InputEvent,
        KeyboardKeyEvent as _KeyboardKeyEventTrait, KeyState, PointerAxisEvent, PointerButtonEvent,
    },
    utils::IsAlive as _,
    input::{
        keyboard::{FilterResult, Keysym, ModifiersState},
        pointer::{AxisFrame, ButtonEvent as WlButtonEvent, MotionEvent},
    },
    desktop::WindowSurfaceType,
    output::Output,
    reexports::wayland_server::protocol::wl_pointer,
    utils::{Logical, Point, SERIAL_COUNTER as SCOUNTER},
};

use crate::{
    element::{PointerFocusTarget, WindowElement},
    state::{CompositorEvent, TorxState},
};
use smithay::desktop::space::SpaceElement as _;
use smithay::backend::input::PointerMotionEvent as _;

/// Convert a config trigger's key name to a keysym.
pub fn keysym_for_name(name: &str) -> Option<Keysym> {
    let name = match name {
        "Enter" => "Return",
        other => other,
    };
    let sym = xkbcommon::xkb::keysym_from_name(name, xkbcommon::xkb::KEYSYM_CASE_INSENSITIVE);
    Some(sym).filter(|s| s.raw() != 0)
}

/// A parsed keybind ready for matching.
#[derive(Debug, Clone)]
pub struct BoundKey {
    pub logo: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub keysym: Keysym,
    pub action: torx_config::keybinds::Action,
}

/// Compile the config keymap (re-run on config reload).
pub fn compile_keymap(config: &torx_config::Config) -> Vec<BoundKey> {
    let mut out = Vec::new();
    for kb in &config.keybinds {
        let Some((mods, key)) = kb.parts() else { continue };
        let Some(keysym) = keysym_for_name(&key) else {
            tracing::warn!("keybind {:?}: unknown key {:?}", kb.trigger, key);
            continue;
        };
        out.push(BoundKey {
            logo: mods.contains(&torx_config::keybinds::Mod::Super),
            ctrl: mods.contains(&torx_config::keybinds::Mod::Ctrl),
            alt: mods.contains(&torx_config::keybinds::Mod::Alt),
            shift: mods.contains(&torx_config::keybinds::Mod::Shift),
            keysym,
            action: kb.action.clone(),
        });
    }
    out
}

fn mods_match(bound: &BoundKey, mods: &ModifiersState) -> bool {
    bound.logo == mods.logo
        && bound.ctrl == mods.ctrl
        && bound.alt == mods.alt
        && bound.shift == mods.shift
}

/// Keyboard handling (anvil pattern with the config keymap).
/// Returns the action when a compositor keybind matched.
pub fn keyboard_key_to_action<B: InputBackend>(
    state: &mut TorxState,
    evt: B::KeyboardKeyEvent,
) -> Option<torx_config::keybinds::Action> {
    let keycode = evt.key_code();
    let key_state = evt.state();
    let serial = SCOUNTER.next_serial();
    let time = evt.time_msec();
    let mut suppressed_keys = state.suppressed_keys.clone();
    let keymap = compile_keymap(&state.config);
    let keyboard = state.seat.get_keyboard()?;

    // When the launcher is open it consumes the keyboard (it is our own
    // chrome, not a wayland client). The filter closure sees layout-aware
    // keysyms, so text input is correct for any active layout.
    let overlay_open = state.shell_state.overlay != torx_shell::state::Overlay::None;
    let mut launcher_keysym: Option<Keysym> = None;

    let mut matched: Option<torx_config::keybinds::Action> = None;
    if std::env::var("TORX_DEBUG_KEYS").is_ok() {
        let focus = state.seat.get_keyboard().and_then(|k| k.current_focus());
        let kind = focus.as_ref().map(|f| match f {
            crate::element::KeyboardFocusTarget::Window(w) => format!(
                "window kind={:?}",
                std::mem::discriminant(w.underlying_surface())
            ),
            crate::element::KeyboardFocusTarget::Popup(_) => "popup".into(),
        });
        tracing::info!("key event: code={:?} state={:?} focus={:?} kind={:?}",
            keycode, key_state, focus.is_some(), kind);
    }
    keyboard.input::<(), _>(state, keycode, key_state, serial, time, |_, modifiers, handle| {
        let keysym = handle.modified_sym();
        if overlay_open {
            if let KeyState::Pressed = key_state {
                launcher_keysym = Some(keysym);
            }
            return FilterResult::Intercept(());
        }
        if let KeyState::Pressed = key_state {
            for bound in &keymap {
                if bound.keysym == keysym && mods_match(bound, modifiers) {
                    matched = Some(bound.action.clone());
                    suppressed_keys.push(keysym);
                    return FilterResult::Intercept(());
                }
            }
            FilterResult::Forward
        } else {
            let suppressed = suppressed_keys.contains(&keysym);
            if suppressed {
                suppressed_keys.retain(|k| *k != keysym);
                FilterResult::Intercept(())
            } else {
                FilterResult::Forward
            }
        }
    });

    state.suppressed_keys = suppressed_keys;
    if overlay_open {
        tracing::debug!("overlay key: sym={:?} raw={:#x} overlay={:?}", launcher_keysym.map(|s| s.name().unwrap_or("?")), launcher_keysym.map(|s| s.raw()).unwrap_or(0), state.shell_state.overlay);
        // Launcher state changes run after the input() borrow ended. The
        // app menu and About window only care about Escape.
        if let Some(sym) = launcher_keysym {
            match state.shell_state.overlay {
                torx_shell::state::Overlay::Launcher => {
                    launcher_from_keysym(state, sym);
                }
                torx_shell::state::Overlay::Menu
                | torx_shell::state::Overlay::About
                | torx_shell::state::Overlay::Settings
                | torx_shell::state::Overlay::AppMenu(_) => {
                    if sym.raw() == 0xff1b {
                        // Escape: close the menu (and drop the About
                        // window with it).
                        state.shell_state.overlay = torx_shell::state::Overlay::None;
                    }
                }
                _ => {}
            }
        }
        return None;
    }
    matched
}

/// Map a keysym to launcher behaviour. Returns the typed char (if any).
fn launcher_from_keysym(state: &mut TorxState, keysym: Keysym) -> Option<char> {
    // Named control keys FIRST: the xkb keysyms for Return/BackSpace/
    // Escape live above 0xff00, so an ASCII fast-path never sees them.
    // Compare by keysym VALUE: xkbcommon's name() carries an "XK_" prefix
    // ("XK_Return"), so string matches never fire.
    match keysym.raw() {
        0xff0d | 0xff8d => {
            // Return / KP_Enter: accept the selected entry.
            if let Some(action) = torx_shell::input::launcher_accept(&state.shell_state) {
                dispatch_shell_action(state, action);
            }
            state.shell_state.overlay = torx_shell::state::Overlay::None;
            return Some('\r');
        }
        0xff1b => {
            state.shell_state.overlay = torx_shell::state::Overlay::None;
            return Some('\u{1b}');
        }
        0xff08 | 0xffff => {
            // BackSpace / Delete.
            torx_shell::input::launcher_backspace(&mut state.shell_state);
            fill_launcher(state);
            return Some('\u{8}');
        }
        0xff54 => {
            torx_shell::input::launcher_move(&mut state.shell_state, 1);
            return Some('\0');
        }
        0xff52 => {
            torx_shell::input::launcher_move(&mut state.shell_state, -1);
            return Some('\0');
        }
        0xff50 => {
            torx_shell::input::launcher_move(&mut state.shell_state, -1000);
            return Some('\0');
        }
        0xff57 => {
            torx_shell::input::launcher_move(&mut state.shell_state, 1000);
            return Some('\0');
        }
        _ => {}
    }
    // Latin-1 keysyms share their code points with ASCII (KEY_a = 0x61 …),
    // so printable text input decodes directly; full Unicode comes via
    // IME later.
    if let Some(ch) = char::from_u32(keysym.raw()).filter(|c| {
        (*c as u32) < 0x80 && !c.is_control()
    }) {
        torx_shell::input::launcher_input(&mut state.shell_state, ch);
        fill_launcher(state);
        return Some(ch);
    }
    None
}

fn fill_launcher(state: &mut TorxState) {
    let entries = state.services.desktop_index().search(&state.shell_state.launcher_query, 9);
    state.shell_state.launcher_results = entries
        .into_iter()
        .map(|e| torx_shell::state::LauncherEntry {
            app_id: e.app_id,
            name: e.name,
            icon: e.icon,
            comment: e.comment,
        })
        .collect();
    state.shell_state.launcher_selected = 0;
}

/// Dispatch a config keybind action.
pub fn run_action(state: &mut TorxState, action: &torx_config::keybinds::Action) {
    use torx_config::keybinds::Action;
    match action {
        Action::Close => {
            if let Some(el) = focused_element(state) {
                crate::shell::close_window(state, &el);
            }
        }
        Action::Minimize => {
            if let Some(el) = focused_element(state) {
                crate::shell::minimize_window(state, &el);
            }
        }
        Action::MaximizeToggle => {
            if let Some(el) = focused_element(state) {
                crate::shell::toggle_maximize(state, &el);
            }
        }
        Action::FullscreenToggle => {
            if let Some(el) = focused_element(state) {
                if let Some(toplevel) = el.0.toplevel() {
                    let is_full = toplevel
                        .current_state()
                        .states
                        .contains(smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State::Fullscreen);
                    crate::shell::set_fullscreen(state, &toplevel, !is_full, None);
                }
            }
        }
        Action::FocusNext => crate::shell::cycle_focus(state),
        Action::FocusPrev => crate::shell::cycle_focus(state),
        Action::Workspace(n) => crate::shell::switch_space(state, *n),
        Action::WorkspaceNext => crate::shell::switch_space(state, state.workspace + 1),
        Action::WorkspacePrev => crate::shell::switch_space(state, state.workspace.saturating_sub(1)),
        Action::MoveToWorkspace(n) => {
            if let Some(el) = focused_element(state) {
                crate::shell::move_to_space(state, &el, *n);
            }
        }
        Action::Launcher => {
            state.shell_state.overlay = match state.shell_state.overlay {
                torx_shell::state::Overlay::Launcher => torx_shell::state::Overlay::None,
                _ => {
                    // Fresh open: empty query, selection on the first hit.
                    state.shell_state.launcher_query.clear();
                    state.shell_state.launcher_selected = 0;
                    fill_launcher(state);
                    torx_shell::state::Overlay::Launcher
                }
            };
        }
        Action::ModeNext => {
            tracing::info!("mode switching is not implemented yet (Dock is the v0.1 engine)");
        }
        Action::Terminal => run_terminal(state),
        Action::Quit => {
            tracing::info!("quitting");
            state.running.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

fn focused_element(state: &TorxState) -> Option<WindowElement> {
    state
        .seat
        .get_keyboard()
        .and_then(|k| k.current_focus())
        .and_then(|t| match t {
            crate::element::KeyboardFocusTarget::Window(w) => Some(WindowElement(w)),
            crate::element::KeyboardFocusTarget::Popup(_) => None,
        })
}

/// Spawn a child into THIS compositor's session: the child must connect
/// to torx's own socket, not to the parent session's `WAYLAND_DISPLAY`,
/// which is what a bare inherit would give when run nested.
fn spawn_session(state: &TorxState, cmd: &str) -> std::io::Result<()> {
    std::process::Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .env("WAYLAND_DISPLAY", state.socket_name())
        .env("XDG_SESSION_TYPE", "wayland")
        .env("XDG_CURRENT_DESKTOP", "Torx")
        .spawn()
        .map(|_| ())
}

pub fn run_terminal(state: &TorxState) {
    let cmd = state.config.terminal.clone();
    if let Err(err) = spawn_session(state, &cmd) {
        tracing::error!("failed to start terminal {cmd:?}: {err}");
    }
}

/// True when `cmd` resolves to an executable on PATH.
fn in_path(cmd: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(cmd).is_file()))
        .unwrap_or(false)
}

/// Bring a running app's window to the front (restoring it if minimized),
/// or start it. Returns false when it is neither running nor installed.
fn open_or_focus_app(state: &mut TorxState, app_id: &str, cmd: &str) -> bool {
    let running = state
        .windows
        .iter()
        .find(|m| m.workspace == state.workspace && crate::chrome::app_id_of(m) == app_id)
        .map(|m| (m.torx_id, m.minimized, m.element.clone()));
    if let Some((id, minimized, element)) = running {
        if minimized {
            crate::shell::unminimize_window(state, id);
        }
        crate::shell::focus_window_element(state, &crate::shell::WindowElementRef(&element));
        return true;
    }
    if !in_path(cmd) {
        return false;
    }
    match spawn_session(state, cmd) {
        Ok(()) => true,
        Err(err) => {
            tracing::error!("failed to start {cmd}: {err}");
            false
        }
    }
}

/// Execute a shell action coming from the chrome (dock, launcher, bar).
pub fn dispatch_shell_action(state: &mut TorxState, action: torx_shell::actions::ShellAction) {
    use torx_shell::state::Overlay;
    let before = state.shell_state.overlay.clone();
    dispatch_shell_action_inner(state, action);
    // A dropdown from the top-left app menu must vanish once one of its
    // items ran. Actions that open another overlay change the overlay
    // themselves, so only a still-unchanged AppMenu is dismissed here.
    if matches!(before, Overlay::AppMenu(_)) && state.shell_state.overlay == before {
        state.shell_state.overlay = Overlay::None;
    }
}

fn dispatch_shell_action_inner(state: &mut TorxState, action: torx_shell::actions::ShellAction) {
    use torx_shell::actions::ShellAction;
    match action {
        ShellAction::ToggleMenu => {
            state.shell_state.overlay = match state.shell_state.overlay {
                torx_shell::state::Overlay::Menu => torx_shell::state::Overlay::None,
                _ => torx_shell::state::Overlay::Menu,
            };
        }
        ShellAction::ShowAbout => {
            state.shell_state.overlay = torx_shell::state::Overlay::About;
        }
        ShellAction::ShowSettings => {
            // Settings is the real torx-settings app: a normal window with
            // a titlebar. The shell-drawn panel (no titlebar, placeholder
            // content) is only a fallback when the app is not installed.
            state.shell_state.overlay = torx_shell::state::Overlay::None;
            if !open_or_focus_app(state, "torx-settings", "torx-settings") {
                state.shell_state.overlay = torx_shell::state::Overlay::Settings;
            }
        }
        ShellAction::SelectSettingsCategory(i) => {
            state.shell_state.settings_category = i;
        }
        ShellAction::OpenAppMenu(slot) => {
            state.shell_state.overlay = torx_shell::state::Overlay::AppMenu(slot);
        }
        ShellAction::CloseFocused => {
            if let Some(el) = focused_element(state) {
                crate::shell::close_window(state, &el);
            }
        }
        ShellAction::MinimizeFocused => {
            if let Some(el) = focused_element(state) {
                crate::shell::minimize_window(state, &el);
            }
        }
        ShellAction::ToggleMaximizeFocused => {
            if let Some(el) = focused_element(state) {
                crate::shell::toggle_maximize(state, &el);
            }
        }
        ShellAction::ToggleFullscreenFocused => {
            toggle_fullscreen(state);
        }
        ShellAction::NextSpace => {
            let n = state.shell_state.space;
            crate::shell::switch_space(state, if n >= state.shell_state.space_count { 1 } else { n + 1 });
        }
        ShellAction::PrevSpace => {
            let n = state.shell_state.space;
            crate::shell::switch_space(state, if n <= 1 { state.shell_state.space_count } else { n - 1 });
        }
        ShellAction::SendChord(keys, mods) => send_chord(state, &keys, &mods),
        ShellAction::ReloadConfig => {
            state.config = torx_config::load().config;
        }
        ShellAction::CloseOverlay => {
            state.shell_state.overlay = torx_shell::state::Overlay::None;
        }
        ShellAction::ToggleLauncher => {
            state.shell_state.overlay = match state.shell_state.overlay {
                torx_shell::state::Overlay::Launcher => torx_shell::state::Overlay::None,
                _ => {
                    // Opening the launcher always starts fresh: empty
                    // query, selection on the first result.
                    state.shell_state.launcher_query.clear();
                    state.shell_state.launcher_selected = 0;
                    fill_launcher(state);
                    torx_shell::state::Overlay::Launcher
                }
            };
            fill_launcher(state);
        }
        ShellAction::CloseLauncher => {
            state.shell_state.overlay = torx_shell::state::Overlay::None;
        }
        ShellAction::CloseSplash => {
            state.shell_state.splash = false;
        }
        ShellAction::Launch(app) => {
            launch_app(state, &app);
            state.shell_state.overlay = torx_shell::state::Overlay::None;
        }
        ShellAction::FocusWindow(id) => {
            if let Some(m) = state.windows.iter().find(|m| m.torx_id == id).cloned() {
                if m.minimized {
                    crate::shell::unminimize_window(state, id);
                } else if m.workspace == state.workspace {
                    crate::shell::focus_window_element(state, &crate::shell::WindowElementRef(&m.element));
                } else {
                    crate::shell::switch_space(state, m.workspace);
                }
            }
        }
        ShellAction::MinimizeWindow(id) => {
            if let Some(m) = state.windows.iter().find(|m| m.torx_id == id).cloned() {
                crate::shell::minimize_window(state, &m.element);
            }
        }
        ShellAction::CloseWindow(id) => {
            if let Some(m) = state.windows.iter().find(|m| m.torx_id == id).cloned() {
                crate::shell::close_window(state, &m.element);
            }
        }
        ShellAction::SwitchSpace(n) => crate::shell::switch_space(state, n),
        ShellAction::ToggleModePicker => {
            state.shell_state.overlay = match state.shell_state.overlay {
                torx_shell::state::Overlay::ModePicker => torx_shell::state::Overlay::None,
                _ => torx_shell::state::Overlay::ModePicker,
            };
        }
        ShellAction::CycleMode => {
            tracing::info!("mode switching is not implemented yet");
        }
        ShellAction::OpenTerminal => run_terminal(state),
        ShellAction::Quit => {
            state.running.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

pub fn launch_app(state: &TorxState, app: &str) {
    let index = state.services.desktop_index();
    if let Some(entry) = index.get(app) {
        tracing::info!("launching desktop entry {app}");
        let socket = state.socket_name();
        if let Err(err) = entry.launch_with_env(&[
            ("WAYLAND_DISPLAY", socket.as_str()),
            ("XDG_SESSION_TYPE", "wayland"),
            ("XDG_CURRENT_DESKTOP", "Torx"),
        ]) {
            tracing::error!("launch failed: {err}");
        }
        return;
    }
    tracing::info!("launching command {app:?}");
    if let Err(err) = spawn_session(state, app) {
        tracing::error!("launch failed: {err}");
    }
}

/// Windowed input dispatch (winit backend).
pub fn process_input_event_windowed<B: InputBackend>(state: &mut TorxState, event: InputEvent<B>, output_name: &str) {
    match event {
        InputEvent::Keyboard { event } => {
            if let Some(action) = keyboard_key_to_action::<B>(state, event) {
                run_action(state, &action);
            }
        }
        // libinput reports pointer motion as deltas; winit uses absolute.
        InputEvent::PointerMotion { event } => {
            on_pointer_move_relative::<B>(state, event);
        }
        InputEvent::PointerMotionAbsolute { event } => {
            let output = state.space.outputs().find(|o| o.name() == output_name).cloned();
            if let Some(output) = output {
                on_pointer_move_absolute::<B>(state, event, &output);
            }
        }
        InputEvent::PointerButton { event } => on_pointer_button::<B>(state, event),
        InputEvent::PointerAxis { event } => on_pointer_axis::<B>(state, event),
        _ => {}
    }
}

fn on_pointer_move_absolute<B: InputBackend>(state: &mut TorxState, evt: B::PointerMotionAbsoluteEvent, output: &Output) {
    let Some(output_geo) = state.space.output_geometry(output) else { return };
    let pos = evt.position_transformed(output_geo.size) + output_geo.loc.to_f64();
    on_pointer_move_at(state, pos, evt.time_msec());
}

/// libinput-style relative motion: accumulate deltas, clamp to the
/// combined output area, then run the shared motion path.
fn on_pointer_move_relative<B: InputBackend>(state: &mut TorxState, evt: B::PointerMotionEvent) {
    let mut pos = state.last_pointer_pos + evt.delta();
    let mut min = (i64::MAX, i64::MAX);
    let mut max = (i64::MIN, i64::MIN);
    for o in state.space.outputs() {
        if let Some(g) = state.space.output_geometry(o) {
            min.0 = min.0.min(g.loc.x as i64);
            min.1 = min.1.min(g.loc.y as i64);
            max.0 = max.0.max((g.loc.x + g.size.w as i32) as i64);
            max.1 = max.1.max((g.loc.y + g.size.h as i32) as i64);
        }
    }
    if min.0 != i64::MAX {
        pos.x = pos.x.clamp(min.0 as f64, (max.0 - 1) as f64);
        pos.y = pos.y.clamp(min.1 as f64, (max.1 - 1) as f64);
    }
    on_pointer_move_at(state, smithay::utils::Point::from(pos), evt.time_msec());
}

/// Shared motion handling: update the pointer location, notify clients,
/// optionally focus the window under the pointer.
fn on_pointer_move_at(state: &mut TorxState, pos: smithay::utils::Point<f64, smithay::utils::Logical>, time_msec: u32) {
    // Remember the position for handlers that run inside the pointer's
    // own button dispatch (they cannot query current_location there, 
    // the pointer mutex is held and querying deadlocks the compositor).
    state.last_pointer_pos = pos;
    let serial = SCOUNTER.next_serial();
    let pointer = state.pointer.clone();
    let under = surface_under(state, pos);
    pointer.motion(
        state,
        under,
        &MotionEvent {
            location: pos,
            serial,
            time: time_msec,
        },
    );
    pointer.frame(state);
    // Focus-follows-mouse (doc 6.1, optional; v0.1: config flag, off by
    // default: motion focuses the window under the pointer without
    // raising it, so hover over lower windows reorders nothing).
    if state.config.focus_follows_mouse {
        if let Some((window, _)) = state.space.element_under(pos) {
            let already_focused = focused_element(state)
                .map(|f| f.0 == window.0)
                .unwrap_or(false);
            let changed = !already_focused;
            if changed {
                let keyboard = state.seat.get_keyboard().unwrap();
                keyboard.set_focus(
                    state,
                    Some(crate::element::KeyboardFocusTarget::from(window.clone())),
                    serial,
                );
            }
        }
    }
}

/// Pointer focus: launcher overlay captures, chrome zones pass None,
/// windows use their surface tree (SSD titlebar included).
pub fn surface_under(state: &TorxState, pos: Point<f64, Logical>) -> Option<(PointerFocusTarget, Point<f64, Logical>)> {
    // Launcher overlay captures the whole screen.
    if state.shell_state.overlay != torx_shell::state::Overlay::None {
        return None;
    }

    // Chrome zones (bar, dock pill): no client pointer focus.
    if chrome_zone_at(state, pos).is_some() {
        return None;
    }

    // Fullscreen window takes everything.
    if let Some(window) = state.fullscreen.clone() {
        if window.alive() {
            return window
                .surface_under(pos, WindowSurfaceType::ALL)
                .map(|(t, l)| (t, l.to_f64()));
        }
    }

    if let Some((window, loc)) = state.space.element_under(pos) {
        let window = window.clone();
        window
            .surface_under(pos - loc.to_f64(), WindowSurfaceType::ALL)
            .map(|(t, l)| (t, (l + loc).to_f64()))
    } else {
        None
    }
}

/// Which chrome zone the point is in (bar, dock pill or overlay panel).
/// The wallpaper covers the whole output and is not interactive: treating
/// it as chrome would swallow every click and break pointer focus.
fn chrome_zone_at(state: &TorxState, pos: Point<f64, Logical>) -> Option<&crate::chrome::ChromeSurface> {
    let chrome = state.last_chrome.as_ref()?;
    let p = torx_layout::Point::new(pos.x as i32, pos.y as i32);
    chrome.surfaces.iter().find(|s| {
        !matches!(s.surface.kind, torx_shell::surface::SurfaceKind::Background)
            && s.surface.zone.contains(p)
    })
}

fn on_pointer_button<B: InputBackend>(state: &mut TorxState, evt: B::PointerButtonEvent) {
    let serial = SCOUNTER.next_serial();
    let button = evt.button_code();
    let wl_state = wl_pointer::ButtonState::from(evt.state());
    let pressed = wl_pointer::ButtonState::Pressed == wl_state;
    let pointer = state.pointer.clone();
    let location = pointer.current_location();

    if pressed {
        // The boot splash dismisses on any click.
        if state.shell_state.splash {
            state.shell_state.splash = false;
        }
        // Chrome clicks (dock items, launcher rows, bar) run before window
        // focus logic.
        if let Some(action) = chrome_click(state, location) {
            dispatch_shell_action(state, action);
            // Swallow: do not forward to any client.
            pointer.frame(state);
            return;
        }
        update_keyboard_focus(state, location, serial);
    }

    let backend_state: smithay::backend::input::ButtonState = wl_state.try_into().unwrap();
    pointer.button(
        state,
        &WlButtonEvent {
            button,
            state: backend_state,
            serial,
            time: evt.time_msec(),
        },
    );
    pointer.frame(state);

    // A titlebar press queued a move grab (starting it inside the pointer
    // dispatch would deadlock its mutex). Apply it now, outside the
    // dispatch, with a fresh serial.
    if let Some((window, loc, start_loc, grab_button)) = state.pending_move_grab.take() {
        let grab_serial = SCOUNTER.next_serial();
        let start_data = smithay::input::pointer::GrabStartData {
            focus: Some((
                crate::element::PointerFocusTarget::SSD(crate::element::SSD(window.clone())),
                Point::default(),
            )),
            location: start_loc,
            button: grab_button,
        };
        pointer.set_grab(
            state,
            crate::grabs::PointerMoveSurfaceGrab {
                start_data,
                window,
                initial_window_location: loc,
            },
            grab_serial,
            smithay::input::pointer::Focus::Keep,
        );
    }

    if !pressed {
        // Drag end: snap SSD windows dragged to the screen edges.
        let el = state.space.elements().next().cloned();
        if let Some(el) = el {
            if el.is_ssd() {
                crate::shell::snap_on_drag_end(state, &el);
            }
        }
    }
}

/// Click-to-focus (anvil update_keyboard_focus, minus layers/fullscreen).
fn update_keyboard_focus(state: &mut TorxState, location: Point<f64, Logical>, serial: smithay::utils::Serial) {
    let keyboard = state.seat.get_keyboard().unwrap();
    if state.pointer.is_grabbed() || keyboard.is_grabbed() {
        return;
    }
    if let Some((window, _)) = state
        .space
        .element_under(location)
        .map(|(w, p)| (w.clone(), p))
    {
        state.space.raise_element(&window, true);
        keyboard.set_focus(state, Some(crate::element::KeyboardFocusTarget::from(window)), serial);
        return;
    }
    // Click on empty space clears focus.
    keyboard.set_focus(state, None::<crate::element::KeyboardFocusTarget>, serial);
}

fn on_pointer_axis<B: InputBackend>(state: &mut TorxState, evt: B::PointerAxisEvent) {
    let horizontal_amount = evt
        .amount(Axis::Horizontal)
        .unwrap_or_else(|| evt.amount_v120(Axis::Horizontal).unwrap_or(0.0) * 15.0 / 120.);
    let vertical_amount = evt
        .amount(Axis::Vertical)
        .unwrap_or_else(|| evt.amount_v120(Axis::Vertical).unwrap_or(0.0) * 15.0 / 120.);

    let mut frame = AxisFrame::new(evt.time_msec()).source(evt.source());
    if horizontal_amount != 0.0 {
        frame = frame
            .relative_direction(Axis::Horizontal, evt.relative_direction(Axis::Horizontal))
            .value(Axis::Horizontal, horizontal_amount);
        if let Some(discrete) = evt.amount_v120(Axis::Horizontal) {
            frame = frame.v120(Axis::Horizontal, discrete as i32);
        }
    }
    if vertical_amount != 0.0 {
        frame = frame
            .relative_direction(Axis::Vertical, evt.relative_direction(Axis::Vertical))
            .value(Axis::Vertical, vertical_amount);
        if let Some(discrete) = evt.amount_v120(Axis::Vertical) {
            frame = frame.v120(Axis::Vertical, discrete as i32);
        }
    }
    if evt.source() == AxisSource::Finger {
        if evt.amount(Axis::Horizontal) == Some(0.0) {
            frame = frame.stop(Axis::Horizontal);
        }
        if evt.amount(Axis::Vertical) == Some(0.0) {
            frame = frame.stop(Axis::Vertical);
        }
    }
    let pointer = state.pointer.clone();
    pointer.axis(state, frame);
    pointer.frame(state);
}

/// Hit-test the chrome surfaces; returns a shell action on click.
fn chrome_click(state: &TorxState, location: Point<f64, Logical>) -> Option<torx_shell::actions::ShellAction> {
    let chrome = state.last_chrome.as_ref()?;
    let p = torx_layout::Point::new(location.x as i32, location.y as i32);
    for surface in &chrome.surfaces {
        // The wallpaper spans the whole screen but is not clickable.
        if matches!(surface.surface.kind, torx_shell::surface::SurfaceKind::Background) {
            continue;
        }
        if !surface.surface.zone.contains(p) {
            continue;
        }
        let hit = torx_shell::hit_test::hit_test(&surface.surface.root, p);
        if let Some(hit) = hit {
            if let Some(action) = hit.action {
                return Some(action);
            }
        }
        return None; // inside chrome but no target: swallow
    }
    None
}

/// Handle IPC events queued for the compositor loop.
pub fn handle_compositor_event(state: &mut TorxState, ev: CompositorEvent) {
    match ev {
        CompositorEvent::ShellAction(action) => dispatch_shell_action(state, action),
        CompositorEvent::ReloadConfig => {
            let loaded = torx_config::load();
            if let Some(w) = &loaded.warning {
                tracing::warn!("reload kept previous config: {w}");
            } else {
                state.config = loaded.config;
                state.sheet = crate::state::build_stylesheet(&state.config);
                crate::rounded::set_window_radius(state.config.effects.window_radius);
                crate::shell::arrange(state);
                tracing::info!("config reloaded");
            }
        }
        CompositorEvent::ListWindows(reply) => {
            let snapshot: Vec<torx_ipc::protocol::WindowInfoMsg> = state
                .windows
                .iter()
                .filter(|m| m.element.alive())
                .map(|m| {
                    let loc = state
                        .space
                        .element_location(&m.element)
                        .unwrap_or_default();
                    let geo = m.element.bbox();
                    torx_ipc::protocol::WindowInfoMsg {
                        id: m.torx_id,
                        app_id: app_id_for_ipc(state, m),
                        title: m
                            .element
                            .wl_surface()
                            .and_then(|s| {
                                smithay::wayland::compositor::with_states(&s, |states| {
                                    states
                                        .data_map
                                        .get::<smithay::wayland::shell::xdg::XdgToplevelSurfaceData>()
                                        .map(|d| {
                                            d.lock().unwrap().title.clone().unwrap_or_default()
                                        })
                                })
                            })
                            .unwrap_or_default(),
                        workspace: m.workspace,
                        rect: torx_layout::Rect::new(
                            loc.x,
                            loc.y,
                            geo.size.w.max(0) as u32,
                            geo.size.h.max(0) as u32,
                        ),
                        focused: state
                            .shell_state
                            .focused_window
                            .map(|f| f == m.torx_id)
                            .unwrap_or(false),
                        minimized: m.minimized,
                        fullscreen: state
                            .fullscreen
                            .as_ref()
                            .map(|f| *f == m.element)
                            .unwrap_or(false),
                    }
                })
                .collect();
            let _ = reply.send(snapshot);
        }
        CompositorEvent::ConfigDump(reply) => {
            let _ = reply.send(torx_config::defaults::DEFAULT_JSONC.to_string());
        }
    }
}

fn app_id_for_ipc(_state: &TorxState, m: &crate::state::ManagedWindow) -> String {
    m.element
        .wl_surface()
        .and_then(|s| {
            smithay::wayland::compositor::with_states(&s, |states| {
                states
                    .data_map
                    .get::<smithay::wayland::shell::xdg::XdgToplevelSurfaceData>()
                    .map(|d| d.lock().unwrap().app_id.clone().unwrap_or_default())
            })
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "wayland".to_string())
}

/// Toggle fullscreen on the focused window (Dock mode).
pub fn toggle_fullscreen(state: &mut TorxState) {
    let Some(el) = focused_element(state) else { return };
    let Some(toplevel) = el.0.toplevel() else { return };
    let is_fs = state
        .fullscreen
        .as_ref()
        .map(|w| w.wl_surface() == el.wl_surface())
        .unwrap_or(false);
    crate::shell::set_fullscreen(state, &toplevel, !is_fs, None);
}

/// Send a key chord to the focused client (Edit menu: cut/copy/paste).
/// Presses the modifiers, taps the action key, releases. Uses
/// KeyboardHandle::input so the client's own keymap applies.
fn send_chord(state: &mut TorxState, keys: &[u32], mods: &[bool]) {
    use smithay::backend::input::{KeyState};
    use smithay::input::keyboard::{FilterResult, Keycode};

    let Some(keyboard) = state.seat.get_keyboard() else {
        return;
    };
    let now = state.clock.now().as_millis() as u32;
    // keycodes: mods first (true entries), then action keys.
    let mut seq: Vec<(u32, bool)> = Vec::new();
    for (i, is_mod) in mods.iter().enumerate() {
        if *is_mod {
            seq.push((MOD_KEYCODES[i], true));
        }
    }
    for k in keys {
        seq.push((*k, false));
    }
    let mut pressed: Vec<(u32, bool)> = Vec::new();
    // Press modifiers + action keys.
    for (code, is_mod) in &seq {
        let serial = smithay::utils::SERIAL_COUNTER.next_serial();
        keyboard.input(state, Keycode::from(*code), KeyState::Pressed, serial, now, |_, _, _| {
            FilterResult::Forward::<()>
        });
        pressed.push((*code, *is_mod));
    }
    // Release action keys first, then modifiers.
    for (code, is_mod) in pressed.iter().rev() {
        if !*is_mod {
            let serial = smithay::utils::SERIAL_COUNTER.next_serial();
            keyboard.input(state, Keycode::from(*code), KeyState::Released, serial, now, |_, _, _| {
                FilterResult::Forward::<()>
            });
        }
    }
    for (code, is_mod) in pressed.iter().rev() {
        if *is_mod {
            let serial = smithay::utils::SERIAL_COUNTER.next_serial();
            keyboard.input(state, Keycode::from(*code), KeyState::Released, serial, now, |_, _, _| {
                FilterResult::Forward::<()>
            });
        }
    }
}

/// evdev keycodes for the modifier slots used by SendChord
/// (true entries in `mods`): index 0 = ctrl, 1 = shift.
const MOD_KEYCODES: [u32; 2] = [29, 42];
