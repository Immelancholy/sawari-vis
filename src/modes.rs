//! Visual rendering primitives and the five visualization modes.

use std::collections::VecDeque;

use crate::config::{Config, GradientConfig};
use crate::dsp::SpectrumAnalyzer;
use crate::theme::{Rgb, Theme};

pub const ATTR_BOLD: u8 = 1;
pub const ATTR_DIM: u8 = 2;
/// Reverse video: lets top-anchored partial blocks reuse the lower-eighth block glyphs
/// while drawing the "empty" part in the terminal's own background color.
pub const ATTR_REVERSE: u8 = 4;

/// Sub-cell vertical block glyphs, 0/8 through 8/8.
const BLOCKS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// Braille dot bit values indexed by [row within cell (0=top)][column within cell].
const BRAILLE_BITS: [[u8; 2]; 4] = [[0x01, 0x08], [0x02, 0x10], [0x04, 0x20], [0x40, 0x80]];

// ---------------------------------------------------------------------------
// Double-buffered screen
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cell {
    pub ch: char,
    pub fg: Rgb,
    pub bg: Option<Rgb>,
    pub attrs: u8,
}

impl Cell {
    pub const BLANK: Cell = Cell {
        ch: ' ',
        fg: Rgb::new(210, 214, 224),
        bg: None,
        attrs: 0,
    };
}

pub struct ScreenBuffer {
    pub width: usize,
    pub height: usize,
    pub cells: Vec<Cell>,
}

impl ScreenBuffer {
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            cells: vec![Cell::BLANK; width * height],
        }
    }

    pub fn resize(&mut self, width: usize, height: usize) {
        self.width = width.max(1);
        self.height = height.max(1);
        self.cells = vec![Cell::BLANK; self.width * self.height];
    }

    pub fn clear(&mut self) {
        self.cells.fill(Cell::BLANK);
    }

    #[inline]
    fn index(&self, x: i32, y: i32) -> Option<usize> {
        if x < 0 || y < 0 {
            return None;
        }
        let (x, y) = (x as usize, y as usize);
        if x >= self.width || y >= self.height {
            return None;
        }
        Some(y * self.width + x)
    }

    /// Place a character with default background.
    #[inline]
    pub fn put(&mut self, x: i32, y: i32, ch: char, fg: Rgb, attrs: u8) {
        if let Some(idx) = self.index(x, y) {
            self.cells[idx] = Cell {
                ch,
                fg,
                bg: None,
                attrs,
            };
        }
    }

    /// Place a character with an explicit background color.
    #[inline]
    pub fn put_bg(&mut self, x: i32, y: i32, ch: char, fg: Rgb, bg: Option<Rgb>, attrs: u8) {
        if let Some(idx) = self.index(x, y) {
            self.cells[idx] = Cell { ch, fg, bg, attrs };
        }
    }

    /// Fill a rectangle with spaces using the given background color.
    pub fn fill_rect(&mut self, x: i32, y: i32, w: usize, h: usize, bg: Rgb) {
        for dy in 0..h {
            for dx in 0..w {
                if let Some(idx) = self.index(x + dx as i32, y + dy as i32) {
                    self.cells[idx] = Cell {
                        ch: ' ',
                        fg: Cell::BLANK.fg,
                        bg: Some(bg),
                        attrs: 0,
                    };
                }
            }
        }
    }

    /// Draw `text` clipped to `max_chars` characters (all rendered glyphs are width 1).
    #[allow(clippy::too_many_arguments)]
    pub fn put_str_bg(
        &mut self,
        x: i32,
        y: i32,
        text: &str,
        fg: Rgb,
        bg: Option<Rgb>,
        attrs: u8,
        max_chars: usize,
    ) -> usize {
        let mut written = 0usize;
        for ch in text.chars() {
            if written >= max_chars {
                break;
            }
            self.put_bg(x + written as i32, y, ch, fg, bg, attrs);
            written += 1;
        }
        written
    }
}

// ---------------------------------------------------------------------------
// Braille canvas
// ---------------------------------------------------------------------------

/// A 2x4-dot-per-cell Braille drawing surface with per-cell representative color.
struct BrailleCanvas {
    cols: usize,
    rows: usize,
    masks: Vec<u8>,
    colors: Vec<Rgb>,
    priority: Vec<f32>,
}

impl BrailleCanvas {
    fn new(cols: usize, rows: usize) -> Self {
        let n = cols * rows;
        Self {
            cols,
            rows,
            masks: vec![0; n],
            colors: vec![Rgb::new(255, 255, 255); n],
            priority: vec![-1.0; n],
        }
    }

    /// Plot a single dot in absolute dot coordinates (x right, y down).
    #[inline]
    fn plot(&mut self, dx: i32, dy: i32, color: Rgb, priority: f32) {
        if dx < 0 || dy < 0 {
            return;
        }
        let (dx, dy) = (dx as usize, dy as usize);
        let cx = dx / 2;
        let cy = dy / 4;
        if cx >= self.cols || cy >= self.rows {
            return;
        }
        let lx = dx % 2;
        let ly = dy % 4;
        let idx = cy * self.cols + cx;
        self.masks[idx] |= BRAILLE_BITS[ly][lx];
        if priority >= self.priority[idx] {
            self.priority[idx] = priority;
            self.colors[idx] = color;
        }
    }

    fn render(&self, screen: &mut ScreenBuffer) {
        for cy in 0..self.rows.min(screen.height) {
            for cx in 0..self.cols.min(screen.width) {
                let idx = cy * self.cols + cx;
                let mask = self.masks[idx];
                if mask != 0 {
                    let ch = char::from_u32(0x2800 + mask as u32).unwrap_or(' ');
                    screen.put(cx as i32, cy as i32, ch, self.colors[idx], 0);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Bar layouts (bars + mirror)
// ---------------------------------------------------------------------------

/// Compute (number_of_bars, horizontal_offset) for the configured width/gap.
fn bars_layout(width: usize, bar_w: usize, gap: usize) -> (usize, usize) {
    let bar_w = bar_w.max(1);
    if width <= bar_w {
        return (1, 0);
    }
    let unit = bar_w + gap;
    let n = ((width + gap) / unit).max(1);
    let used = n * bar_w + (n - 1) * gap;
    let offset = width.saturating_sub(used) / 2;
    (n, offset)
}

/// How many low bands are folded into the center lane (sub-bass + bass anchor).
const CENTER_AGG: usize = 5;

/// Number of distinct symmetric frequency lanes for the bars/mirror layout.
fn symmetric_lanes(n_bars: usize) -> usize {
    n_bars.div_ceil(2).max(1)
}

/// Number of spectrum bands needed for the bars/mirror layout at this width.
/// The center lane combines the lowest `CENTER_AGG` bands into one strong bass anchor,
/// and the remaining lanes map one-to-one outward up to the treble.
pub fn bars_band_count(width: usize, cfg: &Config) -> usize {
    let (n_bars, _) = bars_layout(width, cfg.visual.bar_width, cfg.visual.bar_gap);
    symmetric_lanes(n_bars) + CENTER_AGG - 1
}

/// Distance of bar `i` from the horizontal center, in lanes: 0 = center (bass).
#[inline]
fn symmetric_lane(i: usize, n_bars: usize) -> usize {
    if n_bars <= 1 {
        return 0;
    }
    let center = (n_bars - 1) as f32 / 2.0;
    let d = (i as f32 - center).abs();
    if n_bars % 2 == 1 {
        d.round() as usize
    } else {
        (d - 0.5).max(0.0).round() as usize
    }
}

/// Symmetric, center-outwards band lookup shared by `bars` and `mirror`.
/// Bass sits at the center and the spectrum blooms outward to the treble at both edges,
/// so the left and right halves are always exact mirrors of each other.
#[inline]
fn symmetric_band(i: usize, n_bars: usize, n_lanes: usize, bands: &[f32]) -> f32 {
    if bands.is_empty() || n_lanes == 0 {
        return 0.0;
    }
    let lane = symmetric_lane(i, n_bars).min(n_lanes - 1);
    if lane == 0 {
        // Center lane: strongest of the low bands (sub-bass/bass thump anchor).
        let hi = CENTER_AGG.min(bands.len());
        return bands[..hi]
            .iter()
            .fold(0.0f32, |m, &v| m.max(v))
            .clamp(0.0, 1.0);
    }
    let rest_bands = bands.len().saturating_sub(CENTER_AGG);
    let rest_lanes = n_lanes.saturating_sub(1);
    let offset = if rest_bands == 0 || rest_lanes == 0 {
        0
    } else {
        // Rounded linear mapping of remaining lanes onto remaining bands.
        ((lane - 1) * rest_bands + rest_lanes / 2) / rest_lanes
    };
    let idx = (CENTER_AGG + offset).min(bands.len() - 1);
    bands[idx].clamp(0.0, 1.0)
}

/// Blend a bar's tip color toward white for a soft luminous crest.
#[inline]
fn crest(color: Rgb, amount: f32) -> Rgb {
    color.lerp(Rgb::new(255, 255, 255), amount)
}

/// Symmetrical spectrum fountain: smooth gradient columns mirrored left/right around the
/// center, with bass at the center, treble at the edges, a hot luminous crest on every bar,
/// and a faint glowing floor line.
pub fn draw_bars(
    screen: &mut ScreenBuffer,
    theme: &Theme,
    grad: &GradientConfig,
    cfg: &Config,
    bands: &[f32],
) {
    let height = screen.height;
    let width = screen.width;
    if height == 0 || width == 0 || bands.is_empty() {
        return;
    }
    let bar_w = cfg.visual.bar_width.max(1);
    let gap = cfg.visual.bar_gap;
    let (n_bars, offset) = bars_layout(width, bar_w, gap);
    let lanes = symmetric_lanes(n_bars);

    // Soft glowing floor line across the whole width (bars overwrite it where they stand).
    let floor_fg = theme.sample(0.18).scale(0.34);
    let floor_y = (height - 1) as i32;
    for x in 0..width {
        screen.put(x as i32, floor_y, '▁', floor_fg, 0);
    }

    for i in 0..n_bars {
        let value = symmetric_band(i, n_bars, lanes, bands);
        if value <= 0.0005 {
            continue;
        }
        let x0 = (offset + i * (bar_w + gap)) as i32;
        let eighths = (value * height as f32 * 8.0).round() as usize;
        let full = (eighths / 8).min(height);
        let rem = eighths % 8;
        let top_full_y = height - full; // topmost full cell (valid when full > 0)

        for r in 0..full {
            let y = (height - 1 - r) as i32;
            let v = (r as f32 + 0.65) / height as f32;
            let mut color = theme.color(v, value, grad);
            let is_top = rem == 0 && y as usize == top_full_y;
            let mut attrs = 0;
            if is_top {
                color = crest(color, 0.42);
                attrs = ATTR_BOLD;
            }
            for dx in 0..bar_w {
                screen.put(x0 + dx as i32, y, '█', color, attrs);
            }
        }
        if rem > 0 && full < height {
            let y = (height - 1 - full) as i32;
            let v = (full as f32 + rem as f32 / 8.0) / height as f32;
            let color = crest(theme.color(v, value, grad), 0.48);
            for dx in 0..bar_w {
                screen.put(x0 + dx as i32, y, BLOCKS[rem], color, ATTR_BOLD);
            }
        }
    }
}

/// Fully symmetrical spectrum "eye": bars mirrored left/right around the vertical center
/// (bass in the middle, treble toward the edges) and mirrored up/down around a central
/// horizon. The result is a pulsing diamond of light with luminous crests and a faint
/// glowing axis.
pub fn draw_mirror(
    screen: &mut ScreenBuffer,
    theme: &Theme,
    grad: &GradientConfig,
    cfg: &Config,
    bands: &[f32],
) {
    let height = screen.height;
    let width = screen.width;
    if height == 0 || width == 0 || bands.is_empty() {
        return;
    }
    let bar_w = cfg.visual.bar_width.max(1);
    let gap = cfg.visual.bar_gap;
    let (n_bars, offset) = bars_layout(width, bar_w, gap);
    let lanes = symmetric_lanes(n_bars);

    // Rows above and below the horizontal center boundary.
    let top_rows = height.div_ceil(2);
    let bottom_rows = height - top_rows;

    // Faint glowing horizon line through the middle (bars overwrite it where they stand).
    let axis_fg = theme.sample(0.18).scale(0.32);
    let axis_y = if bottom_rows > 0 {
        top_rows
    } else {
        top_rows.saturating_sub(1)
    };
    for x in 0..width {
        screen.put(x as i32, axis_y as i32, '─', axis_fg, 0);
    }

    for i in 0..n_bars {
        let value = symmetric_band(i, n_bars, lanes, bands);
        if value <= 0.0005 {
            continue;
        }
        let x0 = (offset + i * (bar_w + gap)) as i32;

        // ---- Upper half: grows upward from the center ----
        if top_rows > 0 {
            let eighths = (value * top_rows as f32 * 8.0).round() as usize;
            let full = (eighths / 8).min(top_rows);
            let rem = eighths % 8;
            for r in 0..full {
                let y = (top_rows - 1 - r) as i32;
                let v = 0.5 + 0.5 * ((r as f32 + 0.65) / top_rows as f32);
                let mut color = theme.color(v, value, grad);
                let is_crest = r + 1 == full && rem == 0;
                let mut attrs = 0;
                if is_crest {
                    color = crest(color, 0.42);
                    attrs = ATTR_BOLD;
                }
                for dx in 0..bar_w {
                    screen.put(x0 + dx as i32, y, '█', color, attrs);
                }
            }
            if rem > 0 && full < top_rows {
                let y = (top_rows - 1 - full) as i32;
                let v = 0.5 + 0.5 * ((full as f32 + rem as f32 / 8.0) / top_rows as f32);
                let color = crest(theme.color(v, value, grad), 0.48);
                for dx in 0..bar_w {
                    screen.put(x0 + dx as i32, y, BLOCKS[rem], color, ATTR_BOLD);
                }
            }
        }

        // ---- Lower half: grows downward from the center (exact mirror of the upper half) ----
        if bottom_rows > 0 {
            let eighths = (value * bottom_rows as f32 * 8.0).round() as usize;
            let full = (eighths / 8).min(bottom_rows);
            let rem = eighths % 8;
            for r in 0..full {
                let y = (top_rows + r) as i32;
                let v = 0.5 - 0.5 * ((r as f32 + 0.65) / bottom_rows as f32);
                let mut color = theme.color(v, value, grad);
                let is_crest = r + 1 == full && rem == 0;
                let mut attrs = 0;
                if is_crest {
                    color = crest(color, 0.42);
                    attrs = ATTR_BOLD;
                }
                for dx in 0..bar_w {
                    screen.put(x0 + dx as i32, y, '█', color, attrs);
                }
            }
            if rem > 0 && full < bottom_rows {
                // Top-anchored partial cell, exact mirror of the upper half:
                // reverse video turns the lower-block glyph into a "hole" filled with
                // the terminal's background, leaving the top `rem/8` painted in bar color.
                let y = (top_rows + full) as i32;
                let v = 0.5 - 0.5 * ((full as f32 + rem as f32 / 8.0) / bottom_rows as f32);
                let color = crest(theme.color(v, value, grad), 0.48);
                let glyph = BLOCKS[8 - rem];
                for dx in 0..bar_w {
                    screen.put(x0 + dx as i32, y, glyph, color, ATTR_REVERSE);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Braille waveform mode
// ---------------------------------------------------------------------------

/// High-resolution oscilloscope waveform rendered with Unicode Braille dots.
pub fn draw_braille(
    screen: &mut ScreenBuffer,
    theme: &Theme,
    grad: &GradientConfig,
    cfg: &Config,
    analyzer: &mut SpectrumAnalyzer,
) {
    let mut canvas = BrailleCanvas::new(screen.width, screen.height);
    let dots_w = (screen.width * 2) as i32;
    let dots_h = (screen.height * 4) as i32;
    if dots_w <= 0 || dots_h <= 0 {
        return;
    }

    let gain = analyzer.wave_gain * cfg.visual.braille_scale;
    let wave = analyzer.waveform_snapshot();
    if wave.len() < 2 {
        // Idle: draw a subtle flat baseline.
        let cy = (dots_h - 1) / 2;
        let color = theme.sample(0.25).scale(0.55);
        for x in 0..dots_w {
            canvas.plot(x, cy, color, -0.5);
        }
        canvas.render(screen);
        return;
    }

    let wave_len = wave.len();
    let center = (dots_h as f32 - 1.0) / 2.0;
    let half = (dots_h as f32 * 0.46).max(1.0);
    let y_den = (dots_h - 1).max(1) as f32;

    let mut prev_y: Option<i32> = None;
    for x in 0..dots_w {
        let t = if dots_w <= 1 {
            0.0
        } else {
            x as f32 / (dots_w - 1) as f32
        };
        let pos = t * (wave_len - 1) as f32;
        let i0 = pos.floor() as usize;
        let i1 = (i0 + 1).min(wave_len - 1);
        let frac = pos - i0 as f32;
        let sample = wave[i0] * (1.0 - frac) + wave[i1] * frac;
        let norm = (sample * gain).clamp(-1.0, 1.0);
        let y = (center - norm * half)
            .round()
            .clamp(0.0, (dots_h - 1) as f32) as i32;
        let amp = norm.abs();
        let v = 1.0 - y as f32 / y_den;
        let color = theme.color(v, amp, grad).scale(0.55 + 0.45 * amp);
        let priority = amp + 0.01;

        match prev_y {
            Some(py) => {
                let (lo, hi) = if py <= y { (py, y) } else { (y, py) };
                for yy in lo..=hi {
                    canvas.plot(x, yy, color, priority);
                }
            }
            None => canvas.plot(x, y, color, priority),
        }
        prev_y = Some(y);
    }
    canvas.render(screen);
}

// ---------------------------------------------------------------------------
// Radial mode
// ---------------------------------------------------------------------------

/// Circular frequency pulse rendered with Braille dots.
/// Bass sits at the bottom (6 o'clock) and frequencies rise symmetrically
/// around both sides up to the treble at the top (12 o'clock).
pub fn draw_radial(
    screen: &mut ScreenBuffer,
    theme: &Theme,
    grad: &GradientConfig,
    bands: &[f32],
) {
    let mut canvas = BrailleCanvas::new(screen.width, screen.height);
    let dots_w = (screen.width * 2) as f32;
    let dots_h = (screen.height * 4) as f32;
    if dots_w < 4.0 || dots_h < 4.0 || bands.is_empty() {
        return;
    }
    let cx = (dots_w - 1.0) / 2.0;
    let cy = (dots_h - 1.0) / 2.0;
    let max_r = cx.min(cy) - 0.5;
    if max_r < 3.0 {
        canvas.render(screen);
        return;
    }
    let rin = max_r * 0.24;
    let ring_color = theme.sample(0.22).scale(0.55);
    let band_len = bands.len();
    let span = (max_r - rin).max(1.0);
    let max_r_sq = max_r * max_r;

    for dy in 0..(dots_h as i32) {
        let oy = dy as f32 - cy;
        if oy.abs() > max_r + 0.5 {
            continue;
        }
        let half_sq = max_r_sq - oy * oy;
        if half_sq < 0.0 {
            continue;
        }
        let half = half_sq.sqrt();
        let x_start = (cx - half).floor().max(0.0) as i32;
        let x_end = (cx + half).ceil().min(dots_w - 1.0) as i32;
        for dx in x_start..=x_end {
            let ox = dx as f32 - cx;
            let r2 = ox * ox + oy * oy;
            if r2 > max_r_sq {
                continue;
            }
            let r = r2.sqrt();
            if r < rin - 0.45 {
                continue;
            }
            // Angle measured from straight down: 0 at bottom (bass), PI at top (treble).
            let a = ox.atan2(oy).abs() / std::f32::consts::PI;
            let bi = ((a * (band_len - 1) as f32).round() as usize).min(band_len - 1);
            let amp = bands[bi].clamp(0.0, 1.0);
            let outer = rin + amp * span;

            if amp > 0.012 && r >= rin && r <= outer {
                let v = ((r - rin) / span).clamp(0.0, 1.0);
                let color = theme.color(v, amp, grad);
                let priority = 0.1 + amp + v * 0.05;
                canvas.plot(dx, dy, color, priority);
            } else if (r - rin).abs() <= 0.42 {
                canvas.plot(dx, dy, ring_color, -0.5);
            }
        }
    }
    canvas.render(screen);
}

// ---------------------------------------------------------------------------
// Waterfall mode
// ---------------------------------------------------------------------------

/// Scrolling Braille spectrogram: frequency across the width, time scrolling upward,
/// newest audio appearing along the bottom edge.
pub fn draw_waterfall(
    screen: &mut ScreenBuffer,
    theme: &Theme,
    grad: &GradientConfig,
    history: &VecDeque<Vec<f32>>,
) {
    let w = screen.width;
    let h = screen.height;
    if w == 0 || h == 0 || history.is_empty() {
        return;
    }
    let dots_h = h * 4;
    let hist_len = history.len();
    let threshold = 0.03f32;

    for row in 0..h {
        for col in 0..w {
            let mut mask = 0u8;
            let mut max_amp = 0.0f32;
            for (ly, bits) in BRAILLE_BITS.iter().enumerate() {
                let y = row * 4 + ly;
                let age = dots_h - 1 - y; // 0 = newest dot row (bottom)
                if age >= hist_len {
                    continue;
                }
                let slice = &history[hist_len - 1 - age];
                let x0 = col * 2;
                if x0 >= slice.len() {
                    continue;
                }
                let a0 = slice[x0];
                if a0 > threshold {
                    mask |= bits[0];
                    if a0 > max_amp {
                        max_amp = a0;
                    }
                }
                if x0 + 1 < slice.len() {
                    let a1 = slice[x0 + 1];
                    if a1 > threshold {
                        mask |= bits[1];
                        if a1 > max_amp {
                            max_amp = a1;
                        }
                    }
                }
            }
            if mask != 0 {
                let ch = char::from_u32(0x2800 + mask as u32).unwrap_or(' ');
                let v = 1.0 - (row as f32 + 0.5) / h as f32;
                let amp = max_amp.clamp(0.0, 1.0);
                let color = theme.color(v, amp, grad).scale(0.45 + 0.55 * amp);
                let attrs = if amp > 0.82 { ATTR_BOLD } else { 0 };
                screen.put(col as i32, row as i32, ch, color, attrs);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfg() -> Config {
        Config::default()
    }

    #[test]
    fn layout_is_centered_and_symmetric() {
        let cfg = test_cfg();
        for width in [20usize, 41, 80, 99, 100, 137, 200] {
            let (n_bars, offset) =
                bars_layout(width, cfg.visual.bar_width, cfg.visual.bar_gap);
            assert!(n_bars >= 1);
            let used = n_bars * cfg.visual.bar_width.max(1)
                + n_bars.saturating_sub(1) * cfg.visual.bar_gap;
            assert!(used <= width, "width {width}: used {used}");
            assert!(width - used - offset <= 2, "width {width}: lopsided margins");
            // Left/right margins differ by at most one cell.
            assert!((offset as i32 - (width - used - offset) as i32).abs() <= 2);
        }
    }

    #[test]
    fn lanes_mirror_exactly() {
        for n_bars in 1..=40usize {
            for i in 0..n_bars {
                assert_eq!(
                    symmetric_lane(i, n_bars),
                    symmetric_lane(n_bars - 1 - i, n_bars),
                    "n_bars={n_bars} i={i}"
                );
            }
            let lanes = symmetric_lanes(n_bars);
            assert_eq!(symmetric_lane(0, n_bars), lanes - 1);
            let center = n_bars / 2;
            assert_eq!(symmetric_lane(center, n_bars), 0);
        }
    }

    #[test]
    fn band_count_matches_lanes() {
        let cfg = test_cfg();
        let (n_bars, _) = bars_layout(100, cfg.visual.bar_width, cfg.visual.bar_gap);
        let lanes = symmetric_lanes(n_bars);
        assert_eq!(bars_band_count(100, &cfg), lanes + CENTER_AGG - 1);
    }

    #[test]
    fn symmetric_band_center_uses_lowest_bands() {
        let bands: Vec<f32> = (0..21).map(|i| i as f32 / 20.0).collect();
        let n_bars = 33usize;
        let lanes = symmetric_lanes(n_bars);
        // Center lane picks the strongest of the lowest CENTER_AGG bands.
        let center = symmetric_band(16, n_bars, lanes, &bands);
        assert!((center - 4.0 / 20.0).abs() < 1e-6);
        // Outermost lane reaches the highest band, on both sides.
        let left = symmetric_band(0, n_bars, lanes, &bands);
        let right = symmetric_band(32, n_bars, lanes, &bands);
        assert!((left - 1.0).abs() < 1e-6);
        assert_eq!(left, right);
        // Every mirrored pair matches.
        for i in 0..n_bars {
            assert_eq!(
                symmetric_band(i, n_bars, lanes, &bands),
                symmetric_band(n_bars - 1 - i, n_bars, lanes, &bands)
            );
        }
    }
}
