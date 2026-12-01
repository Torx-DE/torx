//! Chrome: the shell surfaces (top bar, dock, overlays) rendered as GPU
//! textures from the torx-shell paint lists, with app icons composited
//! from the system icon theme.

use std::collections::HashMap;

use smithay::{
    backend::allocator::Fourcc,
    backend::renderer::{
        element::{texture::TextureBuffer, Kind},
        gles::{GlesRenderer, GlesTexture},
        ImportMem, Texture as _,
    },
    output::Output,
    utils::{Rectangle, Size, Transform},
};

use torx_shell::build::{build_frame, ShellEnv};
use torx_shell::layout::MeasureCtx;
use torx_shell::state::ShellState;
use torx_shell::surface::ShellSurface;

use crate::state::TorxState;

/// The compiled-in theme. The single source of truth lives in torx-shell
/// (build.rs); this alias keeps the compositor-side reference honest, and
/// state.rs builds the runtime stylesheet from it.
pub const DEFAULT_THEME_CSS: &str = torx_shell::build::DEFAULT_THEME_CSS;

/// One chrome surface with its render-ready texture buffer.
pub struct ChromeSurface {
    pub surface: ShellSurface,
    /// Texture buffer (created while the renderer is mutable during the
    /// frame bind); None on upload failure, the surface then doesn't draw.
    pub buffer: Option<TextureBuffer<GlesTexture>>,
    /// App icons found in this surface's widget tree (dock items, launcher
    /// rows), positioned at the laid-out icon boxes.
    pub icons: Vec<IconEl>,
}

/// A decoded icon texture and where to draw it.
pub struct IconEl {
    /// Icon box in surface-local logical pixels.
    pub rect: torx_layout::Rect,
    pub texture: TextureBuffer<GlesTexture>,
    /// Decoded pixel size (used to center the icon in its box).
    pub w: u32,
    pub h: u32,
}

/// Resolve an icon name to a PNG file on disk (freedesktop lookup,
/// hicolor first, then pixmaps; SVG icons are skipped in v0.1).
fn find_icon_path(name: &str) -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    if name.is_empty() {
        return None;
    }
    let file = format!("{name}.png");
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(dirs) = std::env::var("XDG_DATA_HOME") {
        roots.push(PathBuf::from(dirs).join("icons"));
    } else if let Ok(home) = std::env::var("HOME") {
        roots.push(PathBuf::from(home).join(".local/share/icons"));
    }
    roots.push(PathBuf::from("/usr/share/icons"));
    roots.push(PathBuf::from("/usr/local/share/icons"));
    let pixmaps = PathBuf::from("/usr/share/pixmaps");
    for root in &roots {
        for theme in ["hicolor", "Adwaita", "breeze", "oxygen", "Papirus"] {
            for size in ["64x64", "48x48", "72x72", "96x96", "128x128", "256x256"] {
                for sub in ["apps", "categories", "mimetypes"] {
                    let p = root.join(theme).join(size).join(sub).join(&file);
                    if p.is_file() {
                        return Some(p);
                    }
                }
            }
        }
    }
    let p = pixmaps.join(&file);
    if p.is_file() {
        return Some(p);
    }
    None
}

/// Decode a PNG into RGBA8 (straight alpha) for the GL import.
fn decode_png_rgba(path: &std::path::Path) -> Option<(Vec<u8>, u32, u32)> {
    let file = std::fs::File::open(path).ok()?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let (w, h) = (info.width, info.height);
    let bytes = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => bytes.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity(w as usize * h as usize * 4);
            for px in bytes.chunks_exact(3) {
                out.extend_from_slice(px);
                out.push(255);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity(w as usize * h as usize * 4);
            for v in bytes {
                out.extend_from_slice(&[*v, *v, *v, 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity(w as usize * h as usize * 4);
            for px in bytes.chunks_exact(2) {
                out.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
            out
        }
        _ => return None,
    };
    Some((rgba, w, h))
}

/// Decode an in-memory PNG (embedded brand assets) into RGBA8.
fn decode_png_bytes(data: &'static [u8]) -> Option<(Vec<u8>, u32, u32)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(data));
    decoder.set_transformations(png::Transformations::EXPAND);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let (w, h) = (info.width, info.height);
    let bytes = &buf[..info.buffer_size()];
    let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
    match info.color_type {
        png::ColorType::Rgba => rgba.extend_from_slice(bytes),
        png::ColorType::Rgb => {
            for px in bytes.chunks_exact(3) {
                rgba.extend_from_slice(px);
                rgba.push(255);
            }
        }
        _ => return None,
    }
    Some((rgba, w, h))
}

/// Box-filter an RGBA8 image down by factors of two until its longest
/// side is at most `max_side`. Colors are averaged weighted by alpha so
/// the edges of transparent icons do not get dark fringes.
fn shrink_rgba(mut data: Vec<u8>, mut w: u32, mut h: u32, max_side: u32) -> (Vec<u8>, u32, u32) {
    while w.max(h) > max_side && w >= 2 && h >= 2 {
        let (nw, nh) = (w / 2, h / 2);
        let mut out = vec![0u8; (nw * nh * 4) as usize];
        for y in 0..nh {
            for x in 0..nw {
                let mut rgb = [0u32; 3];
                let mut a_sum = 0u32;
                for dy in 0..2 {
                    for dx in 0..2 {
                        let i = (((y * 2 + dy) * w + x * 2 + dx) * 4) as usize;
                        let a = data[i + 3] as u32;
                        for c in 0..3 {
                            rgb[c] += data[i + c] as u32 * a;
                        }
                        a_sum += a;
                    }
                }
                let o = ((y * nw + x) * 4) as usize;
                if a_sum > 0 {
                    for c in 0..3 {
                        out[o + c] = (rgb[c] / a_sum) as u8;
                    }
                    out[o + 3] = (a_sum / 4) as u8;
                }
            }
        }
        data = out;
        w = nw;
        h = nh;
    }
    (data, w, h)
}

/// Per-session icon texture cache keyed by icon name and draw size.
pub struct IconCache {
    map: HashMap<String, Option<(TextureBuffer<GlesTexture>, u32, u32)>>,
}

impl IconCache {
    pub fn new() -> IconCache {
        IconCache { map: HashMap::new() }
    }

    fn get_or_load(
        &mut self,
        renderer: &mut GlesRenderer,
        name: &str,
        target: u32,
    ) -> Option<(TextureBuffer<GlesTexture>, u32, u32)> {
        // Cache per (name, size bucket); the source is shrunk to at most
        // twice the bucket so a big bitmap drawn small does not alias.
        let bucket = target.next_power_of_two();
        let key = format!("{name}@{bucket}");
        if !self.map.contains_key(&key) {
            // Embedded brand assets (torx mark) win over the icon theme.
            let embedded = torx_shell::assets::lookup(name).map(|bytes| {
                decode_png_bytes(bytes).expect("embedded brand asset decodes")
            });
            let loaded = embedded
                .or_else(|| find_icon_path(name).and_then(|p| decode_png_rgba(&p)))
                .map(|(data, w, h)| shrink_rgba(data, w, h, bucket * 2))
                .and_then(
                |(data, w, h)| {
                    renderer
                        .import_memory(&data, Fourcc::Abgr8888, Size::from((w as i32, h as i32)), false)
                        .ok()
                        .map(|tex| {
                            (
                                TextureBuffer::from_texture(renderer, tex, 1, Transform::Normal, None),
                                w,
                                h,
                            )
                        })
                },
            );
            self.map.insert(key.clone(), loaded);
        }
        self.map.get(&key).cloned().flatten()
    }
}

/// Walk a laid-out widget tree collecting icon nodes (name + box).
fn collect_icons(node: &torx_shell::tree::WidgetNode, out: &mut Vec<(String, torx_layout::Rect)>) {
    if let torx_shell::tree::Content::Icon(ref i) = node.content {
        if node.rect.w > 0 {
            out.push((i.name.clone(), node.rect));
        }
    }
    for child in &node.children {
        collect_icons(child, out);
    }
}

/// All chrome for one frame, plus the state it was built from so textures
/// refresh only on change (idle means no redraw).
pub struct ChromeFrame {
    pub surfaces: Vec<ChromeSurface>,
    pub state: ShellState,
    /// Output mode size this frame was rasterized for, a resize must
    /// re-rasterize even when the shell state is unchanged.
    pub size: (u32, u32),
    /// Frosted backdrop per non-wallpaper surface: the wallpaper region
    /// under the surface's zone, pre-blurred (effects.frost passes).
    /// Drawn between the wallpaper and the chrome texture.
    pub frost: Vec<FrostEl>,
    /// Measured topbar menu-title x positions (File..Help), for the
    /// app-menu dropdown alignment (fed back into the shell state).
    pub menu_offsets: Option<[f32; 5]>,
}

/// A blurred backdrop tile for one chrome zone.
pub struct FrostEl {
    pub zone: torx_layout::Rect,
    pub buffer: TextureBuffer<GlesTexture>,
}

/// The app id of a managed window ("wayland" when unset).
pub(crate) fn app_id_of(m: &crate::state::ManagedWindow) -> String {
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

/// Rebuild the ShellState snapshot from compositor state.
pub fn update_shell_state(state: &mut TorxState) {
    let focused = state
        .space
        .elements()
        .next()
        .cloned()
        .and_then(|top| state.windows.iter().find(|m| m.element == top).cloned());

    let focused_app = focused.as_ref().map(|m| {
        let app = app_id_of(m);
        // Nicer names for the bar: desktop entry name when known.
        state
            .services
            .desktop_index()
            .get(&app)
            .map(|e| e.name.clone())
            .unwrap_or(app)
    });
    let focused_window = focused.as_ref().map(|m| m.torx_id);

    // Dock items: pinned first, then running apps not pinned.
    let mut items: Vec<torx_shell::state::DockItem> = Vec::new();
    let mut seen: Vec<String> = Vec::new();

    let index = state.services.desktop_index();

    // Spotlight search button (opens the launcher).
    items.push(torx_shell::state::DockItem {
        app_id: "@search@".into(),
        name: "Search".into(),
        icon: "torx-search".into(),
        running: false,
        windows: 0,
        focused_window: None,
        has_minimized: false,
    });
    for raw_app in &state.config.dock.pinned {
        // "@terminal@" is the runtime terminal slot (resolved terminal,
        // never a hardcoded one).
        let app = if raw_app == "@terminal@" {
            &state.config.terminal
        } else {
            raw_app
        };
        if seen.contains(app) {
            continue;
        }
        let windows: Vec<&crate::state::ManagedWindow> = state
            .windows
            .iter()
            .filter(|m| m.workspace == state.workspace && app_id_of(m) == *app)
            .collect();
        let name = index
            .get(app)
            .map(|e| e.name.clone())
            .unwrap_or_else(|| app.clone());
        let icon = index
            .get(app)
            .map(|e| e.icon.clone())
            .unwrap_or_else(|| app.clone());
        let top = focused.as_ref().filter(|f| app_id_of(f) == *app);
        items.push(torx_shell::state::DockItem {
            app_id: app.clone(),
            name,
            icon,
            running: !windows.is_empty(),
            windows: windows.len() as u32,
            focused_window: top.map(|f| f.torx_id),
            has_minimized: state
                .windows
                .iter()
                .any(|m| app_id_of(m) == *app && m.minimized),
        });
        seen.push(app.clone());
    }

    // Running apps not pinned, ordered topmost first.
    let mut running_order: Vec<String> = Vec::new();
    for el in state.space.elements() {
        if let Some(m) = state.windows.iter().find(|m| m.element == *el) {
            let app = app_id_of(m);
            if !seen.contains(&app) && !running_order.contains(&app) {
                running_order.push(app);
            }
        }
    }
    for m in &state.windows {
        let app = app_id_of(m);
        if m.minimized && !seen.contains(&app) && !running_order.contains(&app) {
            running_order.push(app);
        }
    }
    for app in running_order {
        if seen.contains(&app) {
            continue;
        }
        let windows: Vec<&crate::state::ManagedWindow> = state
            .windows
            .iter()
            .filter(|m| m.workspace == state.workspace && app_id_of(m) == app)
            .collect();
        let name = index
            .get(&app)
            .map(|e| e.name.clone())
            .unwrap_or_else(|| app.clone());
        let icon = index
            .get(&app)
            .map(|e| e.icon.clone())
            .unwrap_or_else(|| app.clone());
        let top = focused.as_ref().filter(|f| app_id_of(f) == app);
        items.push(torx_shell::state::DockItem {
            app_id: app.clone(),
            name,
            icon,
            running: !windows.is_empty(),
            windows: windows.len() as u32,
            focused_window: top.map(|f| f.torx_id),
            has_minimized: state
                .windows
                .iter()
                .any(|m| app_id_of(m) == app && m.minimized),
        });
        seen.push(app);
    }

    let clock_text = torx_services::clock::format_now("%a %d %b  %H:%M");
    let battery = state.services.battery();
    let windows_on_space: Vec<u64> = state
        .windows
        .iter()
        .filter(|m| m.workspace == state.workspace && !m.minimized)
        .map(|m| m.torx_id)
        .collect();

    let old = state.shell_state.clone();
    let elapsed = state.started.elapsed().as_secs_f32();
    let splash = elapsed < 2.6;
    state.shell_state = ShellState {
        mode: torx_model::Mode::Dock,
        space: state.workspace,
        space_count: state.space_count,
        focused_app,
        focused_window,
        clock_text,
        dock_items: items,
        windows_on_space,
        // preserve overlay input state
        overlay: old.overlay,
        launcher_query: old.launcher_query,
        launcher_results: old.launcher_results,
        launcher_selected: old.launcher_selected,
        settings_category: old.settings_category,
        menu_offsets: old.menu_offsets,
        battery_percent: battery.map(|b| b.percent),
        battery_charging: battery.map(|b| b.charging).unwrap_or(false),
        network: None,
        unread_notifications: 0,
        splash,
        spinner_deg: if splash { (elapsed * 340.0) % 360.0 } else { 0.0 },
    };
}

/// Build + render chrome when the state changed. Granular borrows so the
/// caller can hold the mutable renderer next to immutable state fields
/// (disjoint paths). Returns None when the state is unchanged.
pub fn rebuild_chrome(
    ui: &crate::ui::UiEngine,
    shell_state: &ShellState,
    config: &torx_config::Config,
    sheet: &torx_style::parser::Stylesheet,
    output: &Output,
    previous: Option<&ChromeFrame>,
    renderer: &mut GlesRenderer,
) -> Option<ChromeFrame> {
    let mode = output.current_mode()?;
    let size = (mode.size.w as u32, mode.size.h as u32);
    // Rebuild only when the shell state changed OR the output was resized.
    if previous
        .map(|p| p.state == *shell_state && p.size == size)
        .unwrap_or(false)
    {
        return None;
    }

    let engine = ui;
    let env = ShellEnv {
        measure: MeasureCtx {
            measure_text: &|text, size| {
                let (w, h) = engine.measure(text, size);
                torx_layout::Size::new(w, h)
            },
        },
    };

    let frame = build_frame(
        shell_state,
        config,
        torx_layout::Size::new(size.0, size.1),
        sheet,
        &env,
    );

    let mut icons_cache = IconCache::new();

    let scale = output.current_scale().fractional_scale() as i32;
    let mut surfaces = Vec::new();
    // Wallpaper raster (RGBA, straight) + its zone, the frost source.
    let mut wallpaper_pixels: Option<Vec<u8>> = None;
    let mut wallpaper_zone: Option<torx_layout::Rect> = None;
    for rendered in frame.surfaces {
        let zone = rendered.surface.zone;
        // Paint lists are in absolute screen coords; rasterize into the
        // surface-local texture by translating by the zone origin.
        let is_background = matches!(rendered.surface.kind, torx_shell::surface::SurfaceKind::Background);
        let raster = crate::ui::render_paint_list(&engine, &rendered.paint.cmds, (zone.w, zone.h), (zone.x, zone.y));
        // The wallpaper's CPU pixels feed the frost blur, which runs on
        // the CPU (see blur.rs).
        if is_background {
            wallpaper_pixels = raster.clone();
            wallpaper_zone = Some(zone);
        }
        let buffer = raster.and_then(|data| {
            let texture = renderer
                .import_memory(
                    &data,
                    Fourcc::Abgr8888,
                    Size::from((zone.w as i32, zone.h as i32)),
                    false,
                )
                .ok()?;
            Some(TextureBuffer::from_texture(
                renderer,
                texture,
                scale.max(1),
                Transform::Normal,
                None,
            ))
        });

        // Real app icons: walk the laid-out tree, resolve each icon box
        // against the system icon theme, upload once per session.
        let mut icon_boxes = Vec::new();
        collect_icons(&rendered.surface.root, &mut icon_boxes);
        let mut icons = Vec::new();
        for (name, rect) in icon_boxes {
            if let Some((texture, w, h)) = icons_cache.get_or_load(renderer, &name, rect.w.max(rect.h).max(1) as u32) {
                icons.push(IconEl { rect, texture, w, h });
            }
        }

        if std::env::var("TORX_DEBUG_CHROME").is_ok() {
            eprintln!(
                "[chrome] surf={} zone={:?} cmds={} buffer={} icons={} dock_items={}",
                rendered.surface.id,
                zone,
                rendered.paint.cmds.len(),
                buffer.is_some(),
                icons.len(),
                shell_state.dock_items.len()
            );
            // Pixel sanity: how much of the rasterized texture is opaque?
            let stats = crate::ui::render_paint_list(&engine, &rendered.paint.cmds, (zone.w, zone.h), (zone.x, zone.y))
                .map(|data| {
                    let opaque = data.chunks_exact(4).filter(|p| p[3] > 128).count();
                    let total = data.len() / 4;
                    let first_opaque = data
                        .chunks_exact(4)
                        .position(|p| p[3] > 128)
                        .map(|i| (i % zone.w as usize, i / zone.w as usize));
                    (opaque, total, first_opaque)
                });
            eprintln!("[chrome] pixels: {:?} (opaque, total, first_opaque_xy)", stats);
        }
        surfaces.push(ChromeSurface { surface: rendered.surface, buffer, icons });
    }

    // Measure the topbar menu-title x positions so the app-menu dropdowns
    // align under their titles at any resolution. They lag one rebuild
    // behind: when they differ from what this frame was built with, the
    // snapshot below gets the NEW values and the loop rebuilds.
    let mut menu_offsets = None;
    if let Some(bar) = surfaces.iter().find(|s| s.surface.id == "topbar") {
        let mut offsets = [0f32; 5];
        let mut any = false;
        for (i, off) in offsets.iter_mut().enumerate() {
            if let Some(node) = bar.surface.root.find_id(&format!("menu-title-{i}")) {
                *off = node.rect.x as f32;
                any = true;
            }
        }
        if any {
            menu_offsets = Some(offsets);
        }
    }

    // Frosted chrome: CPU-blur the wallpaper band under each non-overlay
    // chrome surface (topbar, dock) and upload it via the same
    // import_memory path as every other chrome texture. Overlays are
    // excluded: frosting their fullscreen zones would wash the screen.
    let mut frost = Vec::new();
    let strength = config.effects.frost;
    let blur_on = matches!(config.effects.blur, torx_config::types::Blur::On)
        || matches!(config.effects.blur, torx_config::types::Blur::Auto);
    if strength > 0 && blur_on {
        if let (Some(px), Some(wzone)) = (wallpaper_pixels.as_ref(), wallpaper_zone) {
            for surface in &surfaces {
                if surface.surface.overlay
                    || matches!(surface.surface.kind, torx_shell::surface::SurfaceKind::Background)
                {
                    continue;
                }
                let mut zone = surface.surface.zone;
                // The dock's zone is a full-width strip, but only the
                // floating pill is glass: frost exactly the pill (with
                // its rounded corners) so the rest of the strip stays
                // transparent.
                let mut corner_radius = 0u32;
                if matches!(surface.surface.kind, torx_shell::surface::SurfaceKind::Dock) {
                    match find_node_rect(&surface.surface.root, "dock") {
                        Some(pill) => {
                            zone = pill;
                            corner_radius = DOCK_PILL_RADIUS;
                        }
                        None => continue,
                    }
                }
                if zone.w < 8 || zone.h < 8 {
                    continue;
                }
                // Zone coords are screen coords; the wallpaper covers the
                // whole output from its own origin, translate into its
                // local space.
                let local = torx_layout::Rect::new(
                    zone.x - wzone.x,
                    zone.y - wzone.y,
                    zone.w,
                    zone.h,
                );
                if let Some(mut blurred) = crate::blur::frost_tile(px, wzone.w, wzone.h, local, strength) {
                    if corner_radius > 0 {
                        round_tile_corners(&mut blurred, zone.w as usize, zone.h as usize, corner_radius);
                    }
                    if let Ok(texture) = renderer.import_memory(
                        &blurred,
                        Fourcc::Abgr8888,
                        Size::from((zone.w as i32, zone.h as i32)),
                        false,
                    ) {
                        frost.push(FrostEl {
                            zone,
                            buffer: TextureBuffer::from_texture(
                                renderer,
                                texture,
                                scale.max(1),
                                Transform::Normal,
                                None,
                            ),
                        });
                    }
                }
            }
        }
    }

    // The comparison snapshot carries the measured offsets (see above):
    // a later rebuild that produces different title positions must not
    // compare equal to this frame.
    let mut snapshot = shell_state.clone();
    if let Some(offsets) = menu_offsets {
        snapshot.menu_offsets = offsets;
    }
    Some(ChromeFrame {
        surfaces,
        state: snapshot,
        size,
        frost,
        menu_offsets,
    })
}

/// All chrome elements (bar, dock, overlays) in paint order.
#[allow(dead_code)]
pub fn chrome_elements(chrome: &ChromeFrame) -> Vec<smithay::backend::renderer::element::texture::TextureRenderElement<GlesTexture>> {
    let mut out = Vec::new();
    for surface in &chrome.surfaces {
        let Some(buffer) = &surface.buffer else { continue };
        let zone = surface.surface.zone;
        let location: smithay::utils::Point<f64, smithay::utils::Physical> =
            smithay::utils::Point::from((zone.x as f64, zone.y as f64));
        out.push(smithay::backend::renderer::element::texture::TextureRenderElement::from_texture_buffer(
            location,
            buffer,
            None,
            None,
            None,
            Kind::Unspecified,
        ));
    }
    out
}

/// Chrome below the windows (bar, dock), with their icons. The wallpaper
/// is appended LAST: the element vec is front-to-back, so the wallpaper
/// must come after the bar/dock to sit at the bottom.
pub fn chrome_elements_below(chrome: &ChromeFrame) -> Vec<smithay::backend::renderer::element::texture::TextureRenderElement<GlesTexture>> {
    let mut out = Vec::new();
    // Frost tiles sit directly above the wallpaper, below the bar/dock:
    // pushed onto the WALLPAPER list so ordering stays: chrome -> frost ->
    // wallpaper (front-to-back).
    let mut wallpaper: Vec<_> = Vec::new();
    for f in &chrome.frost {
        wallpaper.push(smithay::backend::renderer::element::texture::TextureRenderElement::from_texture_buffer(
            smithay::utils::Point::from((f.zone.x as f64, f.zone.y as f64)),
            &f.buffer,
            None,
            None,
            None,
            Kind::Unspecified,
        ));
    }
    for surface in &chrome.surfaces {
        if surface.surface.overlay {
            continue;
        }
        let is_background = matches!(surface.surface.kind, torx_shell::surface::SurfaceKind::Background);
        let target = if is_background { &mut wallpaper } else { &mut out };
        let zone = surface.surface.zone;
        let location: smithay::utils::Point<f64, smithay::utils::Physical> =
            smithay::utils::Point::from((zone.x as f64, zone.y as f64));
        // Icons FIRST: the element vec is front-to-back (topmost first),
        // so a surface's icon textures must precede its own texture or
        // they would be covered by it.
        push_icon_elements(target, surface, zone);
        if let Some(buffer) = &surface.buffer {
            target.push(smithay::backend::renderer::element::texture::TextureRenderElement::from_texture_buffer(
                location,
                buffer,
                None,
                None,
                None,
                Kind::Unspecified,
            ));
        }
    }
    out.extend(wallpaper);
    out
}

/// Icon textures for one surface, positioned at their layout boxes.
fn push_icon_elements(
    out: &mut Vec<smithay::backend::renderer::element::texture::TextureRenderElement<GlesTexture>>,
    surface: &ChromeSurface,
    zone: torx_layout::Rect,
) {
    for icon in &surface.icons {
        // Scale the bitmap into its laid-out box: src covers the WHOLE
        // texture unless the box aspect differs, then center-crop (cover
        // fit), so non-square boxes (wallpaper) never distort.
        let tex_w = icon.w.max(1) as f64;
        let tex_h = icon.h.max(1) as f64;
        let box_w = icon.rect.w.max(1) as f64;
        let box_h = icon.rect.h.max(1) as f64;
        let tex_ar = tex_w / tex_h;
        let box_ar = box_w / box_h;
        let mut src_rect = smithay::utils::Rectangle::from_size(smithay::utils::Size::from((
            tex_w, tex_h,
        )));
        if (tex_ar - box_ar).abs() > 0.01 {
            if tex_ar > box_ar {
                let crop_w = (tex_h * box_ar).round();
                src_rect.loc.x = ((tex_w - crop_w) / 2.0).round();
                src_rect.size.w = crop_w;
            } else {
                let crop_h = (tex_w / box_ar).round();
                src_rect.loc.y = ((tex_h - crop_h) / 2.0).round();
                src_rect.size.h = crop_h;
            }
        }
        let src = src_rect;
        let dst_size =
            smithay::utils::Size::from((icon.rect.w.max(1) as i32, icon.rect.h.max(1) as i32));
        // Icon rects are ALREADY in output coordinates: the layout runs
        // with the zone origin as its area, so node rects start at
        // zone.x/zone.y. Adding the zone again would push the dock's
        // icons below the screen.
        let top_left: smithay::utils::Point<f64, smithay::utils::Physical> =
            smithay::utils::Point::from((icon.rect.x as f64, icon.rect.y as f64));
        out.push(smithay::backend::renderer::element::texture::TextureRenderElement::from_texture_buffer(
            top_left,
            &icon.texture,
            None,
            Some(src),
            Some(dst_size),
            Kind::Unspecified,
        ));
    }
}

/// Chrome overlays (launcher, mode picker) that sit above windows.
pub fn chrome_overlays(chrome: &ChromeFrame) -> Vec<smithay::backend::renderer::element::texture::TextureRenderElement<GlesTexture>> {
    let mut out = Vec::new();
    for surface in &chrome.surfaces {
        if !surface.surface.overlay {
            continue;
        }
        let zone = surface.surface.zone;
        let location: smithay::utils::Point<f64, smithay::utils::Physical> =
            smithay::utils::Point::from((zone.x as f64, zone.y as f64));
        // Icons before the panel texture: front-to-back means icons first.
        push_icon_elements(&mut out, surface, zone);
        if let Some(buffer) = &surface.buffer {
            out.push(smithay::backend::renderer::element::texture::TextureRenderElement::from_texture_buffer(
                location,
                buffer,
                None,
                None,
                None,
                Kind::Unspecified,
            ));
        }
    }
    out
}


/// Corner radius of the dock pill; keep in sync with `#dock { border-radius }`
/// in the theme.
const DOCK_PILL_RADIUS: u32 = 18;

/// Rect of the first widget node with this id (layout output coordinates).
fn find_node_rect(node: &torx_shell::tree::WidgetNode, id: &str) -> Option<torx_layout::Rect> {
    if node.id == id {
        return Some(node.rect);
    }
    node.children.iter().find_map(|c| find_node_rect(c, id))
}

/// Make the four corners of a premultiplied RGBA tile transparent outside a
/// circle of `radius` px (anti-aliased), so a frosted pill is not a rectangle.
fn round_tile_corners(px: &mut [u8], w: usize, h: usize, radius: u32) {
    let r = (radius as f32).min(w as f32 / 2.0).min(h as f32 / 2.0);
    if r <= 0.0 || px.len() < w * h * 4 {
        return;
    }
    let ri = r.ceil() as usize;
    for y in 0..h {
        for x in 0..w {
            let in_x = x < ri || x >= w - ri.min(w);
            let in_y = y < ri || y >= h - ri.min(h);
            if !(in_x && in_y) {
                continue;
            }
            // Distance from the pixel centre to the centre of its corner arc.
            let cx = if x < ri { r } else { w as f32 - r };
            let cy = if y < ri { r } else { h as f32 - r };
            let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
            let cover = (r - d + 0.5).clamp(0.0, 1.0);
            if cover < 1.0 {
                let i = (y * w + x) * 4;
                for c in 0..4 {
                    px[i + c] = (px[i + c] as f32 * cover).round() as u8;
                }
            }
        }
    }
}

#[cfg(test)]
mod frost_corner_tests {
    use super::round_tile_corners;

    #[test]
    fn corners_cut_but_center_and_edges_kept() {
        let (w, h) = (40usize, 30usize);
        let mut px = vec![255u8; w * h * 4];
        round_tile_corners(&mut px, w, h, 10);
        let a = |x: usize, y: usize| px[(y * w + x) * 4 + 3];
        assert_eq!(a(0, 0), 0, "outer corner pixel is transparent");
        assert_eq!(a(w - 1, h - 1), 0);
        assert_eq!(a(w / 2, h / 2), 255, "centre untouched");
        assert_eq!(a(w / 2, 0), 255, "straight top edge untouched");
        assert_eq!(a(0, h / 2), 255, "straight left edge untouched");
    }
}

#[cfg(test)]
mod shrink_tests {
    use super::shrink_rgba;

    #[test]
    fn shrinks_by_halving_and_keeps_color_of_opaque_pixels() {
        // 8x8 opaque red with one fully transparent 2x2 block.
        let mut px = vec![0u8; 8 * 8 * 4];
        for p in px.chunks_exact_mut(4) {
            p.copy_from_slice(&[200, 10, 10, 255]);
        }
        for y in 0..2 {
            for x in 0..2 {
                let i = (y * 8 + x) * 4;
                px[i..i + 4].copy_from_slice(&[0, 0, 0, 0]);
            }
        }
        let (out, w, h) = shrink_rgba(px, 8, 8, 4);
        assert_eq!((w, h), (4, 4));
        assert_eq!(&out[0..4], &[0, 0, 0, 0], "transparent block stays transparent");
        assert_eq!(&out[4..8], &[200, 10, 10, 255], "no dark fringe on opaque pixels");
    }

    #[test]
    fn leaves_small_images_alone() {
        let (out, w, h) = shrink_rgba(vec![1; 4 * 4 * 4], 4, 4, 8);
        assert_eq!((w, h, out.len()), (4, 4, 64));
    }
}
