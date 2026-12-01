//! Frosted-chrome blur: a CPU separable box blur over the wallpaper
//! pixels, uploaded through the same `import_memory` path as every other
//! chrome texture (no GL state churn). `effects.frost` (0..=3) sets the
//! strength: each level doubles the box radius; two box passes
//! approximate a Gaussian well enough for frosted glass.

/// Frosted tile bytes: blur the wallpaper region under `zone` (crop first)
/// and return RGBA bytes sized to the zone. `strength` 0..=3.
pub fn frost_tile(
    wallpaper: &[u8],
    wall_w: u32,
    _wall_h: u32,
    zone: torx_layout::Rect,
    strength: u32,
) -> Option<Vec<u8>> {
    if strength == 0 || zone.w == 0 || zone.h == 0 {
        return None;
    }
    // Crop the band. Zones are clamped to the wallpaper bounds.
    let zw = zone.w as usize;
    let zh = zone.h as usize;
    let x0 = zone.x.max(0) as usize;
    let y0 = zone.y.max(0) as usize;
    let wall_w = wall_w as usize;
    if wallpaper.len() < wall_w * 4 * (y0 + zh) || x0 + zw > wall_w {
        return None;
    }
    let mut band: Vec<u8> = Vec::with_capacity(zw * zh * 4);
    for row in 0..zh {
        let src = ((y0 + row) * wall_w + x0) * 4;
        band.extend_from_slice(&wallpaper[src..src + zw * 4]);
    }

    // Two box passes; radius doubles per strength level.
    let radius = 2usize << (strength - 1).min(2);
    box_blur(&mut band, zw, zh, radius, true);
    box_blur(&mut band, zw, zh, radius, false);
    Some(band)
}

/// One horizontal or vertical box pass, via prefix sums (clamped edges).
fn box_blur(px: &mut [u8], w: usize, h: usize, radius: usize, horizontal: bool) {
    let (outer, inner) = if horizontal { (h, w) } else { (w, h) };
    if inner == 0 {
        return;
    }
    // prefix sums per line (inner+1 entries), one RGBA channel set each
    let mut sums = vec![0u64; (inner + 1) * 4];
    let mut line_out: Vec<u8> = vec![0; inner * 4];
    for o in 0..outer {
        // build prefix sums for this line
        for c in 0..4 {
            sums[c] = 0;
        }
        for i in 0..inner {
            let (x, y) = if horizontal { (i, o) } else { (o, i) };
            let src = (y * w + x) * 4;
            for c in 0..4 {
                sums[i * 4 + c + 4] = sums[i * 4 + c] + px[src + c] as u64;
            }
        }
        // box average with clamped window
        for i in 0..inner {
            let lo = i.saturating_sub(radius);
            let hi = (i + radius).min(inner - 1);
            let n = (hi - lo + 1) as u64;
            for c in 0..4 {
                let sum = sums[(hi + 1) * 4 + c] - sums[lo * 4 + c];
                line_out[i * 4 + c] = (sum / n) as u8;
            }
        }
        // write back
        for i in 0..inner {
            let (x, y) = if horizontal { (i, o) } else { (o, i) };
            let dst = (y * w + x) * 4;
            px[dst..dst + 4].copy_from_slice(&line_out[i * 4..i * 4 + 4]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, c: [u8; 4]) -> Vec<u8> {
        let mut v = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..w * h {
            v.extend_from_slice(&c);
        }
        v
    }

    #[test]
    fn solid_stays_solid() {
        let zone = torx_layout::Rect::new(0, 0, 64, 40);
        let out = frost_tile(&solid(64, 40, [10, 20, 30, 255]), 64, 40, zone, 2).unwrap();
        // chunks_exact(4): pixel-aligned (windows(4) strides by 1 and
        // would straddle channels).
        assert!(out.chunks_exact(4).all(|p| p[0] == 10 && p[1] == 20 && p[2] == 30 && p[3] == 255));
    }

    #[test]
    fn sharp_edge_gets_soft() {
        // left half white, right half black
        let (w, h) = (64u32, 8u32);
        let mut px = solid(w, h, [255, 255, 255, 255]);
        for y in 0..h {
            for x in w / 2..w {
                let i = ((y * w + x) * 4) as usize;
                px[i..i + 3].fill(0);
            }
        }
        let zone = torx_layout::Rect::new(0, 0, w, h);
        let blurred = frost_tile(&px, w, h, zone, 2).unwrap();
        // the boundary column must be strictly between the two halves
        let mid = ((w / 2) * 4) as usize;
        let v = blurred[mid];
        assert!(0 < v && v < 255, "edge not softened: {v}");
        // and far from the edge the colors survive
        assert_eq!(blurred[0], 255);
        assert_eq!(blurred[(w as usize - 1) * 4], 0);
    }

    #[test]
    fn zero_strength_is_none() {
        let zone = torx_layout::Rect::new(0, 0, 8, 8);
        assert!(frost_tile(&solid(8, 8, [0, 0, 0, 255]), 8, 8, zone, 0).is_none());
    }

    #[test]
    fn out_of_bounds_zone_is_none() {
        let zone = torx_layout::Rect::new(100, 0, 8, 8);
        assert!(frost_tile(&solid(8, 8, [0, 0, 0, 255]), 8, 8, zone, 2).is_none());
    }
}
