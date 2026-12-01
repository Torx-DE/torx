//! The UI rasterizer: fonts (cosmic-text) + the shell paint lists
//! (torx-shell) -> RGBA pixmaps for GPU upload. The pipeline is CPU
//! rasterized on purpose: chrome areas are small, and damage tracking
//! means the expensive paths only run when the content changed.

use std::sync::Mutex;

use cosmic_text::{Buffer, FontSystem, Metrics, SwashCache};
use tiny_skia::{Paint, Pixmap, Transform};

use torx_shell::paint::PaintCmd;
use torx_style::Color;

/// The engine shared by the compositor; one font system for the session.
pub struct UiEngine {
    font_system: Mutex<FontSystem>,
    swash: Mutex<SwashCache>,
}

impl UiEngine {
    pub fn new() -> UiEngine {
        UiEngine {
            font_system: Mutex::new(FontSystem::new()),
            swash: Mutex::new(SwashCache::new()),
        }
    }

    /// Measure a text run at a given font size (logical px).
    pub fn measure(&self, text: &str, size: f32) -> (u32, u32) {
        if text.is_empty() {
            return (0, 0);
        }
        let mut font = self.font_system.lock().expect("font lock");
        let line_height = size * 1.25;
        let mut buffer = Buffer::new(&mut font, Metrics { font_size: size, line_height });
        buffer.set_text(text, &cosmic_text::Attrs::new(), cosmic_text::Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut font, false);
        let width = buffer
            .layout_runs()
            .map(|run| run.line_w)
            .fold(0.0f32, f32::max);
        (width.ceil().max(1.0) as u32, line_height.ceil() as u32)
    }
}

/// Rasterize a paint list into an RGBA (straight-alpha) pixel buffer of
/// `size` logical pixels. Scale 1 in v0.1 (nested winit output); the
/// fractional-scale path arrives with the hardware backend.
pub fn render_paint_list(
    engine: &UiEngine,
    paint: &[PaintCmd],
    size: (u32, u32),
    origin: (i32, i32),
) -> Option<Vec<u8>> {
    let mut pixmap = Pixmap::new(size.0, size.1)?;
    pixmap.fill(tiny_skia::Color::TRANSPARENT);

    // Opacity and clip stacks for Push/Pop commands.
    let mut opacity: Vec<f32> = vec![1.0];
    let mut clip: Vec<tiny_skia::Rect> = Vec::new();

    for cmd in paint {
        match cmd {
            PaintCmd::Rect { rect, color, radius, border_width, border_color } => {
                let a = *opacity.last().unwrap_or(&1.0);
                if a <= 0.0 {
                    continue;
                }
                let Some(sk_rect) = tiny_skia::Rect::from_xywh(
                    (rect.x - origin.0) as f32,
                    (rect.y - origin.1) as f32,
                    rect.w as f32,
                    rect.h as f32,
                ) else {
                    continue;
                };
                let sw = sk_rect.width();
                let sh = sk_rect.height();
                if sw <= 0.0 || sh <= 0.0 {
                    continue;
                }
                let paint = rounded_paint(color, a);
                // Per-corner radii (top-left, top-right, bottom-right,
                // bottom-left), each clamped to half the shorter side.
                let max_r = (sw / 2.0).min(sh / 2.0);
                let r = [
                    radius[0].clamp(0.0, max_r),
                    radius[1].clamp(0.0, max_r),
                    radius[2].clamp(0.0, max_r),
                    radius[3].clamp(0.0, max_r),
                ];
                if let Some(path) = rounded_rect_path(sk_rect, r) {
                    pixmap.fill_path(
                        &path,
                        &paint,
                        tiny_skia::FillRule::Winding,
                        Transform::identity(),
                        None,
                    );
                }
                // Border drawn as four thin rects (tiny-skia strokes lack
                // rounded joins; v0.1 borders are 1px subtle outlines).
                if *border_width > 0.0 && border_color.a > 0 {
                    let bw = (*border_width).min(sw / 2.0).min(sh / 2.0);
                    let bpaint = rounded_paint(border_color, a);
                    let edges = [
                        tiny_skia::Rect::from_xywh(sk_rect.left(), sk_rect.top(), sw, bw),
                        tiny_skia::Rect::from_xywh(sk_rect.left(), sk_rect.bottom() - bw, sw, bw),
                        tiny_skia::Rect::from_xywh(sk_rect.left(), sk_rect.top(), bw, sh),
                        tiny_skia::Rect::from_xywh(sk_rect.right() - bw, sk_rect.top(), bw, sh),
                    ];
                    for edge in edges.into_iter().flatten() {
                        pixmap.fill_rect(edge, &bpaint, Transform::identity(), None);
                    }
                }
            }
            PaintCmd::Text { pos, spec } => {
                let a = *opacity.last().unwrap_or(&1.0);
                draw_text(
                    engine,
                    &mut pixmap,
                    (pos.0 - origin.0 as f32, pos.1 - origin.1 as f32),
                    spec,
                    a,
                    &clip,
                );
            }
            PaintCmd::GradientV { rect, top, bottom } => {
                let a = *opacity.last().unwrap_or(&1.0);
                if a <= 0.0 {
                    continue;
                }
                let h = rect.h.max(1);
                for row in 0..h {
                    let t = row as f32 / (h - 1).max(1) as f32;
                    let lerp = |a0: u8, b0: u8| -> u8 {
                        (a0 as f32 + (b0 as f32 - a0 as f32) * t).round() as u8
                    };
                    let mut paint = Paint::default();
                    paint.set_color_rgba8(
                        lerp(top.r, bottom.r),
                        lerp(top.g, bottom.g),
                        lerp(top.b, bottom.b),
                        ((top.a.min(bottom.a) as f32 / 255.0) * a * 255.0).round() as u8,
                    );
                    paint.anti_alias = false;
                    if let Some(r) = tiny_skia::Rect::from_xywh(
                        (rect.x - origin.0) as f32,
                        (rect.y - origin.1) as f32 + row as f32,
                        rect.w as f32,
                        1.0,
                    ) {
                        pixmap.fill_rect(r, &paint, Transform::identity(), None);
                    }
                }
            }
            PaintCmd::Icon { pos, spec } => {
                // Letter-tile fallback only: when a real bitmap (embedded
                // brand asset or themed PNG) is composited by chrome.rs,
                // the tile would show behind it.
                let a = (*opacity.last().unwrap_or(&1.0)).clamp(0.0, 1.0);
                if a <= 0.0 || spec.no_tint || spec.bitmap {
                    continue;
                }
                let tile = if spec.size > 0 {
                    spec.size as f32
                } else {
                    26.0
                };
                // layout.rs emits `pos` as the box's top-left (center
                // minus half the icon size); with size == 0 that
                // degenerates to the center. Recover the real center
                // either way and draw the tile centered on it.
                let (cx, cy) = if spec.size > 0 {
                    let box_h = spec.size_h.unwrap_or(spec.size);
                    (pos.0 + (spec.size / 2) as f32, pos.1 + (box_h / 2) as f32)
                } else {
                    (pos.0, pos.1)
                };
                let tile_x = cx - origin.0 as f32 - tile / 2.0;
                let tile_y = cy - origin.1 as f32 - tile / 2.0;
                let Some(sk_rect) = tiny_skia::Rect::from_xywh(tile_x, tile_y, tile, tile) else {
                    continue;
                };
                let color = spec.tint.unwrap_or(Color::rgb(122, 162, 247));
                let paint = rounded_paint(&color, a * 0.5);
                if let Some(path) = rounded_rect_path(sk_rect, [4.0; 4]) {
                    pixmap.fill_path(
                        &path,
                        &paint,
                        tiny_skia::FillRule::Winding,
                        Transform::identity(),
                        None,
                    );
                }
                let label = spec
                    .name
                    .chars()
                    .next()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "?".into());
                draw_text(
                    engine,
                    &mut pixmap,
                    (tile_x + tile * 0.26, tile_y + tile * 0.2),
                    &torx_shell::text::TextSpec::new(label.to_uppercase(), tile * 0.55)
                        .color(Color::rgb(255, 255, 255)),
                    a,
                    &clip,
                );
            }
            PaintCmd::PushClip(rect) => {
                if let Some(r) = tiny_skia::Rect::from_xywh(
                    (rect.x - origin.0) as f32,
                    (rect.y - origin.1) as f32,
                    rect.w as f32,
                    rect.h as f32,
                ) {
                    clip.push(r);
                }
            }
            PaintCmd::PopClip => {
                clip.pop();
            }
            PaintCmd::PushOpacity(o) => {
                let next = (*opacity.last().unwrap_or(&1.0)) * o;
                opacity.push(next);
            }
            PaintCmd::PopOpacity => {
                opacity.pop();
            }
            PaintCmd::Arc { center, radius, width, start_deg, sweep_deg, color } => {
                let a = (*opacity.last().unwrap_or(&1.0)).clamp(0.0, 1.0);
                if a <= 0.0 || *radius <= 0.0 || *sweep_deg == 0.0 {
                    continue;
                }
                let mut pb = tiny_skia::PathBuilder::new();
                let steps = 48;
                for i in 0..=steps {
                    let deg = (start_deg + sweep_deg * i as f32 / steps as f32).to_radians();
                    let x = center.0 + radius * deg.cos() - origin.0 as f32;
                    let y = center.1 + radius * deg.sin() - origin.1 as f32;
                    if i == 0 {
                        pb.move_to(x, y);
                    } else {
                        pb.line_to(x, y);
                    }
                }
                if let Some(path) = pb.finish() {
                    let stroke = tiny_skia::Stroke {
                        width: *width,
                        line_cap: tiny_skia::LineCap::Round,
                        ..tiny_skia::Stroke::default()
                    };
                    pixmap.stroke_path(
                        &path,
                        &rounded_paint(color, a),
                        &stroke,
                        Transform::identity(),
                        None,
                    );
                }
            }
        }
    }

    // tiny-skia stores premultiplied pixels; the GL upload wants straight
    // alpha (smithay's GLES renderer blends with SRC_ALPHA).
    let mut data = pixmap.data().to_vec();
    unpremultiply(&mut data);
    Some(data)
}

/// A rastered SSD titlebar: bar background, traffic lights and the
/// window title centered on it. Straight-alpha RGBA in tiny-skia's
/// layout (uploaded as Abgr8888 like every chrome surface).
pub struct TitlebarPixels {
    pub w: i32,
    pub h: i32,
    pub data: Vec<u8>,
}

pub fn raster_titlebar(engine: &UiEngine, width: i32, title: &str) -> Option<TitlebarPixels> {
    let w = width.max(1) as u32;
    let h = 32u32; // TITLEBAR_H
    let mut paint = torx_shell::PaintList::new();
    let bar = crate::element::TITLEBAR_COLOR;
    paint.rect(
        torx_layout::Rect::new(0, 0, w, h),
        torx_style::Color::rgba(
            (bar[0] * 255.0) as u8,
            (bar[1] * 255.0) as u8,
            (bar[2] * 255.0) as u8,
            (bar[3] * 255.0) as u8,
        ),
        // Rounded top corners; the window content below rounds its bottom.
        [crate::rounded::window_radius(), crate::rounded::window_radius(), 0.0, 0.0],
    );
    // Traffic lights (circles = rounded rects with half-size radius).
    for (x, color) in [
        (crate::element::LIGHT_X0, crate::element::LIGHT_CLOSE),
        (crate::element::LIGHT_X0 + crate::element::LIGHT_SPACING, crate::element::LIGHT_MIN),
        (crate::element::LIGHT_X0 + 2 * crate::element::LIGHT_SPACING, crate::element::LIGHT_MAX),
    ] {
        paint.rect(
            torx_layout::Rect::new(x, crate::element::LIGHT_Y, crate::element::LIGHT_SIZE as u32, crate::element::LIGHT_SIZE as u32),
            torx_style::Color::rgba(
                (color[0] * 255.0) as u8,
                (color[1] * 255.0) as u8,
                (color[2] * 255.0) as u8,
                (color[3] * 255.0) as u8,
            ),
            [crate::element::LIGHT_SIZE as f32 / 2.0; 4],
        );
    }
    if !title.is_empty() {
        let (tw, th) = engine.measure(title, 12.5);
        paint.text(
            ((w as f32 - tw as f32) / 2.0, (h as f32 - th as f32) / 2.0),
            torx_shell::text::TextSpec::new(title.to_string(), 12.5)
                .color(torx_style::Color::rgba(226, 232, 255, 235)),
        );
    }
    let data = render_paint_list(engine, &paint.cmds, (w, h), (0, 0))?;
    Some(TitlebarPixels { w: w as i32, h: h as i32, data })
}

fn rounded_rect_path(rect: tiny_skia::Rect, radii: [f32; 4]) -> Option<tiny_skia::Path> {
    // Circular arcs via cubic Beziers (kappa = 4/3 * (sqrt(2) - 1)).
    const K: f32 = 0.552_284_75;
    let [tl, tr, br, bl] = radii;
    let (l, t, r, b) = (rect.left(), rect.top(), rect.right(), rect.bottom());
    let mut pb = tiny_skia::PathBuilder::new();
    pb.move_to(l + tl, t);
    pb.line_to(r - tr, t);
    if tr > 0.0 {
        pb.cubic_to(r - tr + tr * K, t, r, t + tr - tr * K, r, t + tr);
    }
    pb.line_to(r, b - br);
    if br > 0.0 {
        pb.cubic_to(r, b - br + br * K, r - br + br * K, b, r - br, b);
    }
    pb.line_to(l + bl, b);
    if bl > 0.0 {
        pb.cubic_to(l + bl - bl * K, b, l, b - bl + bl * K, l, b - bl);
    }
    pb.line_to(l, t + tl);
    if tl > 0.0 {
        pb.cubic_to(l, t + tl - tl * K, l + tl - tl * K, t, l + tl, t);
    }
    pb.close();
    pb.finish()
}

fn rounded_paint(color: &Color, alpha_mul: f32) -> Paint<'static> {
    let mut paint = Paint::default();
    let a = (color.a as f32 / 255.0) * alpha_mul;
    paint.set_color_rgba8(color.r, color.g, color.b, (a * 255.0).round().clamp(0.0, 255.0) as u8);
    paint.anti_alias = true;
    paint
}

fn draw_text(
    engine: &UiEngine,
    pixmap: &mut Pixmap,
    pos: (f32, f32),
    spec: &torx_shell::text::TextSpec,
    opacity: f32,
    clip: &[tiny_skia::Rect],
) {
    if spec.content.is_empty() || opacity <= 0.0 {
        return;
    }
    let mut font = engine.font_system.lock().expect("font lock");
    let metrics = Metrics { font_size: spec.size, line_height: spec.size * 1.25 };
    let mut buffer = Buffer::new(&mut font, metrics);
    let attrs = cosmic_text::Attrs::new().weight(cosmic_text::Weight(spec.weight as u16));
    buffer.set_text(&spec.content, &attrs, cosmic_text::Shaping::Advanced, None);
    buffer.shape_until_scroll(&mut font, false);

    let alpha = ((spec.color.a as f32 / 255.0) * opacity).clamp(0.0, 1.0);
    if alpha <= 0.0 {
        return;
    }

    // Alignment inside the text's own box (max_width from the node) or,
    // when unset, the remaining surface width.
    let measured_w = buffer
        .layout_runs()
        .map(|run| run.line_w)
        .fold(0.0f32, f32::max);
    let max_w = if spec.max_width > 0.0 {
        spec.max_width.max(1.0)
    } else {
        (pixmap.width() as f32 - pos.0).max(1.0)
    };
    let offset_x = match spec.align {
        torx_shell::text::Align::Left => 0.0,
        torx_shell::text::Align::Center => ((max_w.min(measured_w) - measured_w) * 0.5).max(0.0),
        // Clamp at zero: right-aligned text wider than its box must clip
        // at the right edge, not shift to a large negative offset (which
        // used to paint it over unrelated parts of the surface).
        torx_shell::text::Align::Right => (max_w.min(measured_w) - measured_w).max(0.0),
    };

    let mut swash = engine.swash.lock().expect("swash lock");
    // The default color is what swash tints monochrome glyphs with;
    // passing black here paints every text run black regardless of the
    // spec color.
    let default_color =
        cosmic_text::Color::rgba(spec.color.r, spec.color.g, spec.color.b, 255);
    buffer.draw(&mut font, &mut swash, default_color, |x, y, w, h, color| {
        let [r, g, b, ca] = color.as_rgba();
        let a = (ca as f32 / 255.0) * alpha;
        if a <= 0.0 {
            return;
        }
        for py in y..(y + h as i32) {
            for px in x..(x + w as i32) {
                let dx = pos.0 as i32 + px + offset_x as i32;
                let dy = pos.1 as i32 + py;
                if dx < 0 || dy < 0 || dx >= pixmap.width() as i32 || dy >= pixmap.height() as i32 {
                    continue;
                }
                if let Some(c) = clip.last() {
                    if (dx as f32) < c.left()
                        || (dx as f32) >= c.right()
                        || (dy as f32) < c.top()
                        || (dy as f32) >= c.bottom()
                    {
                        continue;
                    }
                }
                let idx = ((dy as u32 * pixmap.width() + dx as u32) * 4) as usize;
                let data = pixmap.data_mut();
                // Pixmap pixels are premultiplied; glyph color is straight.
                let da = data[idx + 3] as f32 / 255.0;
                let pr = r as f32 * a;
                let pg = g as f32 * a;
                let pb = b as f32 * a;
                let pa = a;
                let out_a = pa + da * (1.0 - pa);
                let out_r = pr + data[idx] as f32 * (1.0 - pa);
                let out_g = pg + data[idx + 1] as f32 * (1.0 - pa);
                let out_b = pb + data[idx + 2] as f32 * (1.0 - pa);
                data[idx] = out_r.round().clamp(0.0, 255.0) as u8;
                data[idx + 1] = out_g.round().clamp(0.0, 255.0) as u8;
                data[idx + 2] = out_b.round().clamp(0.0, 255.0) as u8;
                data[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    });
}

fn unpremultiply(data: &mut [u8]) {
    for px in data.chunks_exact_mut(4) {
        let a = px[3] as u32;
        if a == 0 || a == 255 {
            continue;
        }
        px[0] = ((px[0] as u32 * 255 + a / 2) / a).min(255) as u8;
        px[1] = ((px[1] as u32 * 255 + a / 2) / a).min(255) as u8;
        px[2] = ((px[2] as u32 * 255 + a / 2) / a).min(255) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measure_nonzero_for_text() {
        let engine = UiEngine::new();
        let (w, h) = engine.measure("Hello", 13.0);
        assert!(w > 10 && h > 10, "measured {w}x{h}");
    }

    #[test]
    fn measure_empty_is_zero() {
        let engine = UiEngine::new();
        let (w, _) = engine.measure("", 13.0);
        assert_eq!(w, 0);
    }

    #[test]
    fn renders_full_frame_preview() {
        // Headless visual check: build the real shell frame and rasterize
        // every surface, then write a composited PPM to inspect manually.
        use torx_shell::build::{build_frame, ShellEnv};
        use torx_shell::layout::MeasureCtx;
        use torx_shell::state::{DockItem, LauncherEntry, Overlay, ShellState};

        let engine = UiEngine::new();
        let measure = |text: &str, size: f32| {
            let (w, h) = engine.measure(text, size);
            torx_layout::Size::new(w, h)
        };
        let env = ShellEnv { measure: MeasureCtx { measure_text: &measure } };
        let mut state = ShellState::default();
        state.clock_text = "Sun 29 Nov  14:31".into();
        state.focused_app = Some("Firefox".into());
        state.space_count = 4;
        state.space = 1;
        state.dock_items = vec![
            DockItem {
                app_id: "firefox".into(),
                name: "Firefox".into(),
                icon: "firefox".into(),
                running: true,
                windows: 2,
                focused_window: None,
                has_minimized: false,
            },
            DockItem {
                app_id: "foot".into(),
                name: "Foot".into(),
                icon: "foot".into(),
                running: false,
                windows: 0,
                focused_window: None,
                has_minimized: false,
            },
        ];
        state.overlay = Overlay::Launcher;
        state.launcher_query = "firefox".into();
        state.launcher_results = vec![LauncherEntry {
            app_id: "firefox".into(),
            name: "Firefox".into(),
            icon: "firefox".into(),
            comment: "and private browser".into(),
        }];

        let sheet = torx_shell::build::default_stylesheet();
        let config = torx_config::Config::default();
        let frame = build_frame(&state, &config, torx_layout::Size::new(1280, 800), &sheet, &env);
        assert!(frame.surfaces.len() >= 3);

        // Composite all surfaces over a dark gray, full-screen first.
        let mut canvas = vec![64u8; (1280 * 800 * 4) as usize];
        for surf in &frame.surfaces {
            let zone = surf.surface.zone;
            if let Some(data) =
                render_paint_list(&engine, &surf.paint.cmds, (zone.w, zone.h), (zone.x, zone.y))
            {
                for row in 0..zone.h as usize {
                    for col in 0..zone.w as usize {
                        let src = (row * zone.w as usize + col) * 4;
                        let dst = ((row + zone.y as usize) * 1280
                            + (col + zone.x as usize))
                            * 4;
                        let a = data[src + 3] as u32;
                        for ch in 0..3 {
                            canvas[dst + ch] = ((data[src + ch] as u32 * a
                                + canvas[dst + ch] as u32 * (255 - a))
                                / 255)
                                as u8;
                        }
                        canvas[dst + 3] = 255;
                    }
                }
            }
        }
        // PPM (no alpha) for PIL conversion.
        let mut ppm = format!("P6\n1280 800\n255\n").into_bytes();
        for px in canvas.chunks_exact(4) {
            ppm.extend_from_slice(&px[..3]);
        }
        let path = std::path::Path::new("/tmp/torx-preview.ppm");
        if std::env::var("TORX_PREVIEW").is_ok() {
            std::fs::write(path, &ppm).expect("write preview");
        }
    }

    #[test]
    fn renders_paint_list_to_pixels() {
        let engine = UiEngine::new();
        let mut paint = torx_shell::PaintList::new();
        paint.rect(
            torx_layout::Rect::new(0, 0, 100, 28),
            Color::rgba(24, 24, 28, 200),
            [8.0; 4],
        );
        paint.push(torx_shell::paint::PaintCmd::Text {
            pos: (8.0, 6.0),
            spec: torx_shell::text::TextSpec::new("Torx", 13.0),
        });
        let data = render_paint_list(&engine, &paint.cmds, (100, 28), (0, 0)).expect("render");
        assert_eq!(data.len(), (100 * 28 * 4) as usize);
        let any_opaque = data.chunks_exact(4).any(|p| p[3] > 100);
        assert!(any_opaque, "background painted");
    }
}
