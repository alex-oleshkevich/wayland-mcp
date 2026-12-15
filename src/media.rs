use image::RgbaImage;
use serde::Serialize;

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct ChangedRegion { pub x: u32, pub y: u32, pub width: u32, pub height: u32 }
#[derive(Debug, Serialize)]
pub struct DiffResult { pub changed_ratio: f64, pub changed_pixels: u64, pub total_pixels: u64, pub regions: Vec<ChangedRegion>, pub size_mismatch: Option<String> }

fn ignored_spans(ignored: &[ChangedRegion], y: u32, width: u32, spans: &mut Vec<(u32, u32)>) {
    spans.clear();
    for r in ignored {
        let end = r.x.saturating_add(r.width).min(width);
        if y >= r.y && y < r.y.saturating_add(r.height) && r.x < end { spans.push((r.x, end)); }
    }
    spans.sort_unstable();
}

fn pixel_changed(pa: &[u8], pb: &[u8], threshold: u8) -> bool {
    pa.iter().zip(pb).map(|(u, v)| u.abs_diff(*v)).max().unwrap_or(0) > threshold
}

fn for_each_changed(a: &RgbaImage, b: &RgbaImage, threshold: u8, ignored: &[ChangedRegion], mut on_change: impl FnMut(u32, u32)) {
    let width = a.width();
    let stride = width as usize * 4;
    let (raw_a, raw_b) = (a.as_raw(), b.as_raw());
    let mut spans = Vec::new();
    for y in 0..a.height() {
        ignored_spans(ignored, y, width, &mut spans);
        let row = y as usize * stride..(y as usize + 1) * stride;
        let (row_a, row_b) = (&raw_a[row.clone()], &raw_b[row]);
        let mut from = 0u32;
        for (s, e) in spans.iter().copied().chain(std::iter::once((width, width))) {
            if s > from {
                let (lo, hi) = (from as usize * 4, s as usize * 4);
                for (i, (pa, pb)) in row_a[lo..hi].chunks_exact(4).zip(row_b[lo..hi].chunks_exact(4)).enumerate() {
                    if pixel_changed(pa, pb, threshold) { on_change(from + i as u32, y); }
                }
            }
            from = from.max(e);
        }
    }
}

/// Compare two same-sized images. Size mismatch is explicit, never silently rescaled.
pub fn diff_images(a: &RgbaImage, b: &RgbaImage, threshold: u8, ignored: &[ChangedRegion]) -> DiffResult {
    if a.dimensions() != b.dimensions() {
        return DiffResult { changed_ratio: 1.0, changed_pixels: 0, total_pixels: 0, regions: vec![],
            size_mismatch: Some(format!("size mismatch: {}x{} vs {}x{} (regression comparisons are never rescaled)", a.width(), a.height(), b.width(), b.height())) };
    }
    let cell = 32u32;
    let cols = a.width().div_ceil(cell);
    let mut changed_cells = vec![false; (cols * a.height().div_ceil(cell)) as usize];
    let mut changed = 0u64;
    for_each_changed(a, b, threshold, ignored, |x, y| {
        changed += 1;
        changed_cells[(y / cell * cols + x / cell) as usize] = true;
    });
    // Merge horizontally/vertically adjacent changed cells into regions (simple row runs merged by identical x-span).
    let mut regions: Vec<ChangedRegion> = Vec::new();
    let rows = a.height().div_ceil(cell);
    for cy in 0..rows {
        let mut cx = 0u32;
        while cx < cols {
            if changed_cells[(cy * cols + cx) as usize] {
                let start = cx;
                while cx < cols && changed_cells[(cy * cols + cx) as usize] { cx += 1; }
                let region = ChangedRegion { x: start * cell, y: cy * cell, width: ((cx - start) * cell).min(a.width() - start * cell), height: cell.min(a.height() - cy * cell) };
                if let Some(prev) = regions.iter_mut().find(|r: &&mut ChangedRegion| r.x == region.x && r.width == region.width && r.y + r.height == region.y) {
                    prev.height += region.height;
                } else { regions.push(region); }
            } else { cx += 1; }
        }
    }
    let total = (a.width() * a.height()) as u64;
    DiffResult { changed_ratio: changed as f64 / total.max(1) as f64, changed_pixels: changed, total_pixels: total, regions, size_mismatch: None }
}

pub fn highlight_diff(a: &RgbaImage, b: &RgbaImage, threshold: u8, ignored: &[ChangedRegion]) -> RgbaImage {
    let mut out = a.clone();
    if a.dimensions() != b.dimensions() { return out; }
    for_each_changed(a, b, threshold, ignored, |x, y| out.put_pixel(x, y, image::Rgba([255, 0, 0, 255])));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn identical_no_change() { let a = RgbaImage::new(64, 64); let d = diff_images(&a, &a.clone(), 8, &[]); assert_eq!(d.changed_ratio, 0.0); assert!(d.regions.is_empty()); }
    #[test] fn size_mismatch_explicit() { let d = diff_images(&RgbaImage::new(10, 10), &RgbaImage::new(20, 10), 8, &[]); assert!(d.size_mismatch.is_some()); }
    #[test] fn local_change_region() {
        let a = RgbaImage::new(64, 64); let mut b = a.clone();
        for y in 0..10 { for x in 0..10 { b.put_pixel(x, y, image::Rgba([255, 255, 255, 255])); } }
        let d = diff_images(&a, &b, 8, &[]);
        assert!(d.changed_pixels == 100); assert_eq!(d.regions.len(), 1); assert_eq!((d.regions[0].x, d.regions[0].y), (0, 0));
    }
    #[test] fn ignored_region_excluded() {
        let a = RgbaImage::new(64, 64); let mut b = a.clone(); b.put_pixel(5, 5, image::Rgba([255, 0, 0, 255]));
        let d = diff_images(&a, &b, 8, &[ChangedRegion { x: 0, y: 0, width: 32, height: 32 }]);
        assert_eq!(d.changed_pixels, 0);
    }
    fn lcg_image(width: u32, height: u32, seed: u64) -> RgbaImage {
        let mut state = seed;
        let mut img = RgbaImage::new(width, height);
        for p in img.pixels_mut() { for c in p.0.iter_mut() {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            *c = (state >> 33) as u8;
        } }
        img
    }
    fn perturbed(a: &RgbaImage, seed: u64) -> RgbaImage {
        let mut state = seed;
        let mut b = a.clone();
        for p in b.pixels_mut() { for c in p.0.iter_mut() {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let r = state >> 33;
            if r % 3 == 0 { *c = c.wrapping_add((r % 40) as u8); }
        } }
        b
    }
    fn diff_reference(a: &RgbaImage, b: &RgbaImage, threshold: u8, ignored: &[ChangedRegion]) -> DiffResult {
        if a.dimensions() != b.dimensions() {
            return DiffResult { changed_ratio: 1.0, changed_pixels: 0, total_pixels: 0, regions: vec![],
                size_mismatch: Some(format!("size mismatch: {}x{} vs {}x{} (regression comparisons are never rescaled)", a.width(), a.height(), b.width(), b.height())) };
        }
        let cell = 32u32;
        let cols = a.width().div_ceil(cell);
        let mut changed_cells = vec![false; (cols * a.height().div_ceil(cell)) as usize];
        let mut changed = 0u64;
        for y in 0..a.height() {
            for x in 0..a.width() {
                if ignored.iter().any(|r| x >= r.x && x < r.x.saturating_add(r.width) && y >= r.y && y < r.y.saturating_add(r.height)) { continue; }
                let pa = a.get_pixel(x, y).0; let pb = b.get_pixel(x, y).0;
                let delta = pa.iter().zip(pb.iter()).map(|(u, v)| u.abs_diff(*v)).max().unwrap_or(0);
                if delta > threshold {
                    changed += 1;
                    changed_cells[(y / cell * cols + x / cell) as usize] = true;
                }
            }
        }
        let mut regions: Vec<ChangedRegion> = Vec::new();
        let rows = a.height().div_ceil(cell);
        for cy in 0..rows {
            let mut cx = 0u32;
            while cx < cols {
                if changed_cells[(cy * cols + cx) as usize] {
                    let start = cx;
                    while cx < cols && changed_cells[(cy * cols + cx) as usize] { cx += 1; }
                    let region = ChangedRegion { x: start * cell, y: cy * cell, width: ((cx - start) * cell).min(a.width() - start * cell), height: cell.min(a.height() - cy * cell) };
                    if let Some(prev) = regions.iter_mut().find(|r: &&mut ChangedRegion| r.x == region.x && r.width == region.width && r.y + r.height == region.y) {
                        prev.height += region.height;
                    } else { regions.push(region); }
                } else { cx += 1; }
            }
        }
        let total = (a.width() * a.height()) as u64;
        DiffResult { changed_ratio: changed as f64 / total.max(1) as f64, changed_pixels: changed, total_pixels: total, regions, size_mismatch: None }
    }
    fn highlight_reference(a: &RgbaImage, b: &RgbaImage, threshold: u8, ignored: &[ChangedRegion]) -> RgbaImage {
        let mut out = a.clone();
        if a.dimensions() != b.dimensions() { return out; }
        for y in 0..a.height() { for x in 0..a.width() {
            if ignored.iter().any(|r| x >= r.x && x < r.x.saturating_add(r.width) && y >= r.y && y < r.y.saturating_add(r.height)) { continue; }
            let pa = a.get_pixel(x, y).0; let pb = b.get_pixel(x, y).0;
            if pa.iter().zip(pb.iter()).map(|(u, v)| u.abs_diff(*v)).max().unwrap_or(0) > threshold { out.put_pixel(x, y, image::Rgba([255, 0, 0, 255])); }
        } }
        out
    }
    fn assert_same(new: &DiffResult, old: &DiffResult) {
        assert_eq!(new.changed_ratio, old.changed_ratio);
        assert_eq!(new.changed_pixels, old.changed_pixels);
        assert_eq!(new.total_pixels, old.total_pixels);
        assert_eq!(new.regions, old.regions);
        assert_eq!(new.size_mismatch, old.size_mismatch);
    }
    fn ignored_fixture() -> Vec<ChangedRegion> {
        vec![
            ChangedRegion { x: 5, y: 3, width: 40, height: 20 },
            ChangedRegion { x: 30, y: 10, width: 30, height: 30 },
            ChangedRegion { x: 240, y: 100, width: 50, height: 40 },
            ChangedRegion { x: 10, y: 10, width: 0, height: 50 },
            ChangedRegion { x: 0, y: 120, width: 257, height: 50 },
            ChangedRegion { x: 100, y: 0, width: u32::MAX, height: 5 },
        ]
    }
    #[test] fn diff_and_highlight_match_reference() {
        let a = lcg_image(257, 131, 1);
        let b = perturbed(&a, 2);
        let ignored = ignored_fixture();
        let none: &[ChangedRegion] = &[];
        assert!(diff_reference(&a, &b, 8, none).changed_pixels > 0);
        for threshold in [0u8, 8, 200] {
            for regions in [none, &ignored[..]] {
                assert_same(&diff_images(&a, &b, threshold, regions), &diff_reference(&a, &b, threshold, regions));
                assert_eq!(highlight_diff(&a, &b, threshold, regions).as_raw(), highlight_reference(&a, &b, threshold, regions).as_raw());
            }
        }
    }
    #[test] #[ignore] fn diff_timing_4k() {
        use std::time::Instant;
        let a = lcg_image(3840, 2160, 3);
        let b = perturbed(&a, 4);
        let ignored = ignored_fixture();
        let t = Instant::now();
        let old = diff_reference(&a, &b, 8, &ignored);
        let diff_old = t.elapsed().as_secs_f64() * 1000.0;
        let t = Instant::now();
        let new = diff_images(&a, &b, 8, &ignored);
        let diff_new = t.elapsed().as_secs_f64() * 1000.0;
        assert_same(&new, &old);
        let t = Instant::now();
        let hl_old = highlight_reference(&a, &b, 8, &ignored);
        let hl_old_ms = t.elapsed().as_secs_f64() * 1000.0;
        let t = Instant::now();
        let hl_new = highlight_diff(&a, &b, 8, &ignored);
        let hl_new_ms = t.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(hl_old.as_raw(), hl_new.as_raw());
        println!("3840x2160 diff_images: old {diff_old:.1} ms, new {diff_new:.1} ms");
        println!("3840x2160 highlight_diff: old {hl_old_ms:.1} ms, new {hl_new_ms:.1} ms");
    }
}
