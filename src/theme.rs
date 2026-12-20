//! Color themes and the 24-bit multi-stop gradient engine.

use std::fs;
use std::path::PathBuf;

use crate::config::{Config, GradientConfig, GradientMode};

/// Packed sRGB color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Parse `#rrggbb` (the leading `#` is optional).
    pub fn from_hex(input: &str) -> Option<Self> {
        let s = input.trim().trim_start_matches('#');
        if s.len() != 6 || !s.is_ascii() {
            return None;
        }
        let r = u8::from_str_radix(&s[0..2], 16).ok()?;
        let g = u8::from_str_radix(&s[2..4], 16).ok()?;
        let b = u8::from_str_radix(&s[4..6], 16).ok()?;
        Some(Self { r, g, b })
    }

    pub fn lerp(self, other: Self, t: f32) -> Self {
        let t = t.clamp(0.0, 1.0);
        let mix = |a: u8, b: u8| -> u8 {
            (a as f32 + (b as f32 - a as f32) * t).round().clamp(0.0, 255.0) as u8
        };
        Self {
            r: mix(self.r, other.r),
            g: mix(self.g, other.g),
            b: mix(self.b, other.b),
        }
    }

    pub fn scale(self, factor: f32) -> Self {
        let f = factor.max(0.0);
        Self {
            r: (self.r as f32 * f).round().clamp(0.0, 255.0) as u8,
            g: (self.g as f32 * f).round().clamp(0.0, 255.0) as u8,
            b: (self.b as f32 * f).round().clamp(0.0, 255.0) as u8,
        }
    }

    pub fn luminance(self) -> f32 {
        0.2126 * self.r as f32 + 0.7152 * self.g as f32 + 0.0722 * self.b as f32
    }

    /// Convert to the nearest xterm-256 palette index (used as a compatibility fallback).
    pub fn ansi256(self) -> u8 {
        // Grayscale ramp (232..=255) is more accurate for near-neutral colors.
        if (self.r as i32 - self.g as i32).abs() < 10
            && (self.g as i32 - self.b as i32).abs() < 10
            && (self.r as i32 - self.b as i32).abs() < 10
        {
            let gray = (self.r as u32 + self.g as u32 + self.b as u32) / 3;
            if gray < 8 {
                return 16;
            }
            if gray > 248 {
                return 231;
            }
            let idx = ((gray as f32 - 8.0) / 10.0).round() as u8;
            return 232 + idx.min(23);
        }
        let q = |v: u8| -> u8 {
            let v = v as f32 / 255.0;
            if v < 0.06 {
                0
            } else {
                ((v * 5.0).round() as u8).min(5)
            }
        };
        let (ri, gi, bi) = (q(self.r), q(self.g), q(self.b));
        16 + 36 * ri + 6 * gi + bi
    }
}

/// A gradient theme with a precomputed 256-entry lookup table for fast sampling.
#[derive(Debug, Clone)]
pub struct Theme {
    pub name: String,
    pub stops: Vec<Rgb>,
    lut: Vec<Rgb>,
    pub mode: Option<GradientMode>,
    pub vertical_mix: Option<f32>,
    pub amplitude_mix: Option<f32>,
}

impl Theme {
    pub fn from_stops(
        name: impl Into<String>,
        stops: Vec<Rgb>,
        mode: Option<GradientMode>,
        vertical_mix: Option<f32>,
        amplitude_mix: Option<f32>,
    ) -> Option<Self> {
        if stops.is_empty() {
            return None;
        }
        // Build a 256-step LUT by linear interpolation across the stops.
        let mut lut = Vec::with_capacity(256);
        if stops.len() == 1 {
            lut.resize(256, stops[0]);
        } else {
            let segments = stops.len() - 1;
            for i in 0..256 {
                let t = i as f32 / 255.0;
                let pos = t * segments as f32;
                let idx = (pos.floor() as usize).min(segments - 1);
                let frac = pos - idx as f32;
                lut.push(stops[idx].lerp(stops[idx + 1], frac));
            }
        }
        Some(Self {
            name: name.into(),
            stops,
            lut,
            mode,
            vertical_mix,
            amplitude_mix,
        })
    }

    /// Sample the gradient at `t` in [0, 1].
    #[inline]
    pub fn sample(&self, t: f32) -> Rgb {
        let idx = (t.clamp(0.0, 1.0) * 255.0).round() as usize;
        self.lut[idx.min(255)]
    }

    /// Color for a cell combining a vertical coordinate `v` (0 = bottom, 1 = top)
    /// and an amplitude `amp` (0..1).
    #[inline]
    pub fn color(&self, v: f32, amp: f32, global: &GradientConfig) -> Rgb {
        let mode = self.mode.unwrap_or(global.mode);
        let vm = self.vertical_mix.unwrap_or(global.vertical_mix);
        let am = self.amplitude_mix.unwrap_or(global.amplitude_mix);
        let t = match mode {
            GradientMode::Vertical => v,
            GradientMode::Amplitude => amp,
            GradientMode::Blend => {
                let sum = vm + am;
                if sum <= 1e-4 {
                    v
                } else {
                    (v * vm + amp * am) / sum
                }
            }
        };
        self.sample(t)
    }

    /// A subtle dark background tinted by this theme (used for HUD and overlays).
    pub fn dark_bg(&self) -> Rgb {
        let base = self.stops[0].scale(0.10);
        Rgb::new(
            base.r.saturating_add(8),
            base.g.saturating_add(9),
            base.b.saturating_add(13),
        )
    }

    /// Accent color used for HUD highlights and borders.
    pub fn accent(&self) -> Rgb {
        self.sample(0.8)
    }

    /// Muted foreground color for HUD body text.
    pub fn muted_fg(&self) -> Rgb {
        let c = self.sample(0.35);
        Rgb::new(
            (c.r as u16 * 3 / 4 + 50).min(255) as u8,
            (c.g as u16 * 3 / 4 + 50).min(255) as u8,
            (c.b as u16 * 3 / 4 + 50).min(255) as u8,
        )
    }
}

pub fn builtin_themes() -> Vec<Theme> {
    let defs: &[(&str, &[&str])] = &[
        (
            "tokyo-night",
            &["#3d59a1", "#7aa2f7", "#7dcfff", "#bb9af7", "#f7768e"],
        ),
        (
            "cyberpunk",
            &["#00f0ff", "#5b2eff", "#ff00a0", "#ff5f1f", "#ffe600"],
        ),
        (
            "crimson",
            &["#7f1d1d", "#dc2626", "#f43f5e", "#fb7185", "#fde68a"],
        ),
        (
            "monochrome",
            &["#3f3f46", "#71717a", "#a1a1aa", "#d4d4d8", "#fafafa"],
        ),
        (
            "gruvbox",
            &[
                "#458588", "#83a598", "#8ec07c", "#b8bb26", "#fabd2f", "#fe8019", "#fb4934",
            ],
        ),
        (
            "matrix",
            &["#003b00", "#007a00", "#00b000", "#00e600", "#7dff7d", "#d8ffd8"],
        ),
    ];
    defs.iter()
        .filter_map(|(name, hexes)| {
            let stops: Vec<Rgb> = hexes.iter().filter_map(|h| Rgb::from_hex(h)).collect();
            Theme::from_stops(*name, stops, None, None, None)
        })
        .collect()
}

fn cache_dir() -> PathBuf {
    dirs::cache_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join(".cache")))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn extract_hex_colors(text: &str) -> Vec<Rgb> {
    let bytes = text.as_bytes();
    let mut colors = Vec::new();
    let mut i = 0usize;
    while i + 7 <= bytes.len() {
        if bytes[i] == b'#' {
            // Work on bytes: slicing `text` here could split a multi-byte UTF-8 char.
            let candidate = &bytes[i + 1..i + 7];
            if candidate.iter().all(u8::is_ascii_hexdigit) {
                // All-ASCII hex digits, so this is always valid UTF-8.
                let candidate = std::str::from_utf8(candidate).unwrap_or_default();
                if let Some(rgb) = Rgb::from_hex(candidate) {
                    colors.push(rgb);
                }
                i += 7;
                continue;
            }
        }
        i += 1;
    }
    colors
}

/// Build a pleasing dark-to-bright gradient from any wal/wallust palette file.
fn load_palette(paths: &[PathBuf]) -> Option<Vec<Rgb>> {
    for path in paths {
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        let colors = extract_hex_colors(&text);
        if colors.len() < 3 {
            continue;
        }
        // Deduplicate and sort by luminance so any palette layout yields a smooth gradient.
        let mut unique: Vec<Rgb> = Vec::new();
        for c in colors {
            if !unique.iter().any(|u| (u.r as i16 - c.r as i16).abs() + (u.g as i16 - c.g as i16).abs() + (u.b as i16 - c.b as i16).abs() < 12) {
                unique.push(c);
            }
        }
        if unique.len() < 3 {
            continue;
        }
        unique.sort_by(|a, b| a.luminance().partial_cmp(&b.luminance()).unwrap_or(std::cmp::Ordering::Equal));
        // Pick up to 8 evenly spread stops.
        let stops = if unique.len() <= 8 {
            unique
        } else {
            (0..8)
                .map(|i| unique[i * (unique.len() - 1) / 7])
                .collect()
        };
        return Some(stops);
    }
    None
}

fn wal_paths() -> Vec<PathBuf> {
    let cache = cache_dir();
    vec![
        cache.join("wal").join("colors"),
        cache.join("wal").join("colors.json"),
        cache.join("wal").join("colors.sh"),
    ]
}

fn wallust_paths() -> Vec<PathBuf> {
    let cache = cache_dir();
    vec![
        cache.join("wallust").join("colors"),
        cache.join("wallust").join("colors.json"),
        cache.join("wallust").join("colors.sh"),
    ]
}

/// Holds all available themes and the current selection.
pub struct ThemeEngine {
    pub themes: Vec<Theme>,
    pub index: usize,
}

impl ThemeEngine {
    /// Rebuild the theme list from config + palette caches.
    /// `preferred_name` selects the active theme; if missing, falls back to `tokyo-night`.
    pub fn build(cfg: &Config, preferred_name: Option<&str>) -> (Self, Option<String>) {
        let mut themes = builtin_themes();

        if let Some(stops) = load_palette(&wal_paths()) {
            if let Some(theme) = Theme::from_stops("wal", stops, None, None, None) {
                themes.push(theme);
            }
        }
        if let Some(stops) = load_palette(&wallust_paths()) {
            if let Some(theme) = Theme::from_stops("wallust", stops, None, None, None) {
                themes.push(theme);
            }
        }

        let mut custom_names: Vec<&String> = cfg.themes.keys().collect();
        custom_names.sort();
        for name in custom_names {
            if let Some(custom) = cfg.themes.get(name) {
                let stops: Vec<Rgb> = custom
                    .stops
                    .iter()
                    .filter_map(|s| Rgb::from_hex(s))
                    .collect();
                if let Some(theme) = Theme::from_stops(
                    name.clone(),
                    stops,
                    custom.mode,
                    custom.vertical_mix,
                    custom.amplitude_mix,
                ) {
                    // Custom themes may shadow built-ins intentionally.
                    if let Some(existing) = themes.iter_mut().find(|t| t.name == *name) {
                        *existing = theme;
                    } else {
                        themes.push(theme);
                    }
                }
            }
        }

        let desired = preferred_name.unwrap_or(&cfg.general.theme);
        let mut notice = None;
        let index = match themes.iter().position(|t| t.name == desired) {
            Some(idx) => idx,
            None => {
                notice = Some(format!(
                    "theme '{}' not found — using 'tokyo-night'",
                    desired
                ));
                themes
                    .iter()
                    .position(|t| t.name == "tokyo-night")
                    .unwrap_or(0)
            }
        };

        (Self { themes, index }, notice)
    }

    pub fn current(&self) -> &Theme {
        &self.themes[self.index.min(self.themes.len().saturating_sub(1))]
    }

    pub fn current_name(&self) -> &str {
        &self.current().name
    }

    pub fn next(&mut self) -> &Theme {
        if !self.themes.is_empty() {
            self.index = (self.index + 1) % self.themes.len();
        }
        self.current()
    }

    pub fn prev(&mut self) -> &Theme {
        if !self.themes.is_empty() {
            self.index = (self.index + self.themes.len() - 1) % self.themes.len();
        }
        self.current()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_parsing() {
        assert_eq!(Rgb::from_hex("#7aa2f7"), Some(Rgb::new(0x7a, 0xa2, 0xf7)));
        assert_eq!(Rgb::from_hex("ffffff"), Some(Rgb::new(255, 255, 255)));
        assert_eq!(Rgb::from_hex("#xyzxyz"), None);
        assert_eq!(Rgb::from_hex("#fff"), None);
    }

    #[test]
    fn gradient_blends_stops() {
        let theme = Theme::from_stops(
            "test",
            vec![Rgb::new(0, 0, 0), Rgb::new(255, 255, 255)],
            None,
            None,
            None,
        )
        .unwrap();
        let g = GradientConfig {
            mode: crate::config::GradientMode::Vertical,
            ..GradientConfig::default()
        };
        let c = theme.color(0.5, 0.0, &g);
        assert!((c.r as i32 - 128).abs() <= 2);
        // Blend mode mixes vertical position and amplitude.
        let g = GradientConfig::default();
        let c = theme.color(1.0, 1.0, &g);
        assert!(c.r >= 250);
    }

    #[test]
    fn builtins_exist() {
        let themes = builtin_themes();
        for name in [
            "tokyo-night",
            "cyberpunk",
            "crimson",
            "monochrome",
            "gruvbox",
            "matrix",
        ] {
            assert!(themes.iter().any(|t| t.name == name), "missing {name}");
        }
    }

    #[test]
    fn palette_extraction_sorted() {
        let colors = extract_hex_colors("a=#000000\nb=#ffffff\nc=#ff0000\n");
        assert_eq!(colors.len(), 3);
    }

    #[test]
    fn palette_extraction_survives_non_ascii() {
        // A '#' followed by multi-byte UTF-8 (e.g. a wallpaper path in colors.json)
        // must not panic on a char boundary.
        let colors = extract_hex_colors("\"wallpaper\": \"/home/u/#ab壁紙.png\",\n\"c\": \"#7aa2f7\"\n#ab");
        assert_eq!(colors, vec![Rgb::new(0x7a, 0xa2, 0xf7)]);
    }
}
