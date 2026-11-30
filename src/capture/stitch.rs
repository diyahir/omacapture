//! GTK-free stitching for a downward (or upward) scrolling capture.
//!
//! `dy` is the signed content shift from one sample to the next. Positive means
//! the content moved up — the page was scrolled down — by that many pixels.
//! Uncertain seams return [`StitchError`] and produce no image.

use super::Rect;
use image::{Rgba, RgbaImage};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Down,
    Up,
}

#[derive(Debug, Clone)]
pub struct Viewport {
    pub logical: Rect,
    pub output: String,
    pub scale: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollMode {
    Manual,
    Automatic,
}

#[derive(Clone)]
pub struct Sample {
    pub image: RgbaImage,
    pub seq: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shift {
    pub dy: i32,
    pub ambiguous: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_samples: u32,
    pub max_height_px: u32,
    pub min_overlap_px: u32,
    pub min_overlap_ratio: f64,
    pub agree_frames: u32,
    /// Identical automatic samples before stopping. Manual capture ignores this.
    pub end_still_frames: u32,
    pub gutter_logical_px: i32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_samples: 32,
            max_height_px: 16_384,
            min_overlap_px: 32,
            min_overlap_ratio: 0.15,
            agree_frames: 2,
            end_still_frames: 4,
            gutter_logical_px: 14,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StitchError {
    Empty,
    SizeMismatch,
    NoOverlap,
    Reversed,
    TooTall,
}

impl fmt::Display for StitchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "no frames to stitch",
            Self::SizeMismatch => "frames differ in size",
            Self::NoOverlap => "no reliable overlap",
            Self::Reversed => "scroll changed direction",
            Self::TooTall => "stitched image is too tall",
        })
    }
}

impl std::error::Error for StitchError {}

const SAMPLES: usize = 12;
const SHOULDER: i32 = 8;
const MEAN_CAP: u64 = 32;
const STILL_MAX: u64 = 4;

struct Rows {
    data: Vec<u8>,
    width_samples: usize,
    rows: usize,
}

impl Rows {
    fn row(&self, y: usize) -> &[u8] {
        let n = self.width_samples;
        &self.data[y * n..(y + 1) * n]
    }
}

/// Stitch `samples` in order. A zero shift is skipped. An ambiguous, reversed,
/// or non-overlapping seam fails the whole image.
pub fn stitch(samples: &[Sample], direction: Direction, limits: &Limits, scale: f64) -> Result<RgbaImage, StitchError> {
    if samples.is_empty() {
        return Err(StitchError::Empty);
    }
    let (w, h) = samples[0].image.dimensions();
    if w == 0 || h == 0 {
        return Err(StitchError::Empty);
    }

    struct Strip<'a> {
        image: &'a RgbaImage,
        src_y: u32,
        rows: u32,
    }

    let mut strips = vec![Strip { image: &samples[0].image, src_y: 0, rows: h }];
    let mut prev = &samples[0].image;
    for sample in samples.iter().skip(1) {
        let shift = measure(prev, &sample.image, limits, scale)?;
        if shift.ambiguous {
            return Err(StitchError::NoOverlap);
        }
        match direction {
            Direction::Down if shift.dy < 0 => return Err(StitchError::Reversed),
            Direction::Up if shift.dy > 0 => return Err(StitchError::Reversed),
            _ => {}
        }
        prev = &sample.image;
        let rows = shift.dy.unsigned_abs();
        if rows == 0 {
            continue;
        }
        let strip = match direction {
            Direction::Down => Strip { image: &sample.image, src_y: h - rows, rows },
            Direction::Up => Strip { image: &sample.image, src_y: 0, rows },
        };
        if direction == Direction::Up {
            strips.insert(0, strip);
        } else {
            strips.push(strip);
        }
    }

    let mut total: u32 = 0;
    for strip in &strips {
        total = total.checked_add(strip.rows).ok_or(StitchError::TooTall)?;
        if total > limits.max_height_px {
            return Err(StitchError::TooTall);
        }
    }
    let mut out = RgbaImage::new(w, total);
    let mut y = 0u32;
    for strip in strips {
        blit_rows(&mut out, strip.image, strip.src_y, y, strip.rows)?;
        y += strip.rows;
    }
    Ok(out)
}

pub fn measure(prev: &RgbaImage, next: &RgbaImage, limits: &Limits, scale: f64) -> Result<Shift, StitchError> {
    if prev.dimensions() != next.dimensions() {
        return Err(StitchError::SizeMismatch);
    }
    let (w, h) = prev.dimensions();
    if w == 0 || h == 0 {
        return Err(StitchError::NoOverlap);
    }
    let (x0, x1) = content_span(w, limits, scale);
    let full = profile(prev, x0, x1);
    let full_next = profile(next, x0, x1);
    if mean_at(&full, &full_next, 0, 0, h).unwrap_or(u64::MAX) <= STILL_MAX {
        return Ok(Shift { dy: 0, ambiguous: false });
    }

    let min_overlap = min_overlap_rows(h, limits);
    if h <= min_overlap {
        return Err(StitchError::NoOverlap);
    }
    let max_shift = (h - min_overlap) as i32;
    let (y0, y1) = match_rows(h);
    let bands = band_ranges(x0, x1, limits.agree_frames.max(1) as usize);

    let mut peaks = Vec::with_capacity(bands.len());
    for (a, b) in bands {
        let p = profile(prev, a, b);
        let n = profile(next, a, b);
        // A blank band matches every shift, so it must not vote.
        let Some(peak) = best_shift(&p, &n, max_shift, y0, y1) else { continue };
        if peak.1 <= 2 && peak.2 <= 2 {
            continue;
        }
        peaks.push(peak);
    }
    if peaks.is_empty() {
        return Err(StitchError::NoOverlap);
    }
    let dy = peaks[0].0;
    let best = peaks.iter().map(|p| p.1).min().unwrap_or(u64::MAX);
    let second = peaks.iter().map(|p| p.2).min().unwrap_or(u64::MAX);
    if best > MEAN_CAP {
        return Err(StitchError::NoOverlap);
    }
    let disagree = peaks.iter().any(|p| (p.0 - dy).abs() > 2);
    // An exact agreed alignment is a seam even when a nearby shift is merely close.
    let agreed_exact = !disagree && best <= 4 && second >= best.saturating_add(6);
    let ambiguous = !agreed_exact && (disagree || !distinct(best, second));
    if ambiguous {
        tracing::debug!("seam dy {dy} best {best} second {second} disagree {disagree} peaks {peaks:?}");
    }
    if !ambiguous && dense_mean(prev, next, dy, x0, x1, y0, y1) > MEAN_CAP {
        return Err(StitchError::NoOverlap);
    }
    Ok(Shift { dy, ambiguous })
}

fn distinct(best: u64, second: u64) -> bool {
    second > best.saturating_add(12) && second * 2 > best.saturating_mul(3).max(1)
}

fn min_overlap_rows(h: u32, limits: &Limits) -> u32 {
    let ratio = (h as f64 * limits.min_overlap_ratio).ceil() as u32;
    limits.min_overlap_px.max(ratio).min(h)
}

fn content_span(w: u32, limits: &Limits, scale: f64) -> (u32, u32) {
    let g = (limits.gutter_logical_px.max(0) as f64 * scale.max(0.0)).round() as u32;
    let g = g.min(w / 5);
    if w.saturating_sub(g.saturating_mul(2)) < 8 {
        (0, w)
    } else {
        (g, w - g)
    }
}

fn match_rows(h: u32) -> (u32, u32) {
    if h < 24 {
        return (0, h);
    }
    let y0 = h / 8;
    let y1 = h - h / 10;
    if y1 - y0 < 16 {
        (0, h)
    } else {
        (y0, y1)
    }
}

fn band_ranges(x0: u32, x1: u32, n: usize) -> Vec<(u32, u32)> {
    let n = n.max(1);
    let span = x1.saturating_sub(x0).max(1);
    (0..n)
        .map(|i| {
            let a = x0 + (span * i as u32) / n as u32;
            let b = x0 + (span * (i as u32 + 1)) / n as u32;
            (a, b.max(a + 1).min(x1.max(a + 1)))
        })
        .collect()
}

fn sample_xs(x0: u32, x1: u32) -> Vec<u32> {
    let span = x1.saturating_sub(x0).max(1);
    (0..SAMPLES).map(|i| x0 + ((i as u32 * span) / SAMPLES as u32).min(span - 1)).collect()
}

fn profile(img: &RgbaImage, x0: u32, x1: u32) -> Rows {
    let xs = sample_xs(x0, x1);
    let mut data = Vec::with_capacity(img.height() as usize * xs.len());
    for y in 0..img.height() {
        for &x in &xs {
            data.push(luma(img.get_pixel(x.min(img.width().saturating_sub(1)), y)));
        }
    }
    Rows { data, width_samples: xs.len(), rows: img.height() as usize }
}

fn luma(p: &Rgba<u8>) -> u8 {
    ((p[0] as u16 * 54 + p[1] as u16 * 183 + p[2] as u16 * 19) >> 8) as u8
}

/// Mean absolute luminance error of `next[i]` against `prev[i + dy]`.
fn mean_at(prev: &Rows, next: &Rows, dy: i32, y0: u32, y1: u32) -> Option<u64> {
    let h = prev.rows as i32;
    let mut i0 = y0 as i32;
    let mut i1 = y1 as i32;
    if dy >= 0 {
        i1 = i1.min(h - dy);
    } else {
        i0 = i0.max(-dy);
    }
    if i1 - i0 < 8 {
        return None;
    }
    let n = prev.width_samples;
    let mut acc = 0u64;
    let mut count = 0u64;
    for i in i0..i1 {
        let a = prev.row((i + dy) as usize);
        let b = next.row(i as usize);
        for k in 0..n {
            acc += (a[k] as i32 - b[k] as i32).unsigned_abs() as u64;
            count += 1;
        }
    }
    Some(acc / count.max(1))
}

/// `(dy, best mean, second mean)`. Second ignores shifts within [`SHOULDER`] of the winner.
fn best_shift(prev: &Rows, next: &Rows, max_shift: i32, y0: u32, y1: u32) -> Option<(i32, u64, u64)> {
    let mut best_dy = 0i32;
    let mut best = u64::MAX;
    for dy in -max_shift..=max_shift {
        let Some(mean) = mean_at(prev, next, dy, y0, y1) else { continue };
        if mean < best {
            best = mean;
            best_dy = dy;
        }
    }
    if best == u64::MAX {
        return None;
    }
    let mut second = u64::MAX;
    for dy in -max_shift..=max_shift {
        if (dy - best_dy).abs() <= SHOULDER {
            continue;
        }
        if let Some(mean) = mean_at(prev, next, dy, y0, y1) {
            second = second.min(mean);
        }
    }
    Some((best_dy, best, second))
}

fn dense_mean(prev: &RgbaImage, next: &RgbaImage, dy: i32, x0: u32, x1: u32, y0: u32, y1: u32) -> u64 {
    let h = prev.height() as i32;
    let mut i0 = y0 as i32;
    let mut i1 = y1 as i32;
    if dy >= 0 {
        i1 = i1.min(h - dy);
    } else {
        i0 = i0.max(-dy);
    }
    if i1 <= i0 || x1 <= x0 {
        return u64::MAX;
    }
    let mut acc = 0u64;
    let mut count = 0u64;
    let mut x = x0;
    while x < x1 {
        for i in i0..i1 {
            let a = luma(prev.get_pixel(x, (i + dy) as u32));
            let b = luma(next.get_pixel(x, i as u32));
            acc += (a as i32 - b as i32).unsigned_abs() as u64;
            count += 1;
        }
        x += 4;
    }
    acc / count.max(1)
}

fn blit_rows(dst: &mut RgbaImage, src: &RgbaImage, src_y: u32, dst_y: u32, rows: u32) -> Result<(), StitchError> {
    if rows == 0 {
        return Ok(());
    }
    if src.width() != dst.width() || src_y.saturating_add(rows) > src.height() || dst_y.saturating_add(rows) > dst.height() {
        return Err(StitchError::SizeMismatch);
    }
    let stride = src.width() as usize * 4;
    let src_raw = src.as_raw();
    let dst_raw = dst.as_mut();
    for row in 0..rows as usize {
        let s = (src_y as usize + row) * stride;
        let d = (dst_y as usize + row) * stride;
        dst_raw[d..d + stride].copy_from_slice(&src_raw[s..s + stride]);
    }
    Ok(())
}
