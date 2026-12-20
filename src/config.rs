//! Configuration model, default config generation, validation and live reload support.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};

/// Visual rendering mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Bars,
    Braille,
    Mirror,
    Radial,
    Waterfall,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Bars => "bars",
            Mode::Braille => "braille",
            Mode::Mirror => "mirror",
            Mode::Radial => "radial",
            Mode::Waterfall => "waterfall",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Mode::Bars => Mode::Braille,
            Mode::Braille => Mode::Mirror,
            Mode::Mirror => Mode::Radial,
            Mode::Radial => Mode::Waterfall,
            Mode::Waterfall => Mode::Bars,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Mode::Bars => Mode::Waterfall,
            Mode::Braille => Mode::Bars,
            Mode::Mirror => Mode::Braille,
            Mode::Radial => Mode::Mirror,
            Mode::Waterfall => Mode::Radial,
        }
    }
}

/// Audio capture backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioBackend {
    Auto,
    Pulse,
    Fifo,
    Stdin,
}

/// Raw PCM sample format for FIFO/stdin capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SampleFormat {
    S16le,
    S32le,
    F32le,
}

impl SampleFormat {
    pub fn bytes_per_sample(self) -> usize {
        match self {
            SampleFormat::S16le => 2,
            SampleFormat::S32le | SampleFormat::F32le => 4,
        }
    }
}

/// How the theme gradient is distributed across the visualization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GradientMode {
    Vertical,
    Amplitude,
    Blend,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    /// Target frames per second (5-240).
    pub fps: u32,
    /// Active visual mode.
    pub mode: Mode,
    /// Active theme name.
    pub theme: String,
    /// Enable the auto-hiding HUD.
    pub hud: bool,
    /// Milliseconds the HUD stays visible after the last interaction.
    pub hud_timeout_ms: u64,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            fps: 60,
            mode: Mode::Bars,
            theme: "tokyo-night".to_string(),
            hud: true,
            hud_timeout_ms: 3200,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    pub backend: AudioBackend,
    /// PulseAudio/PipeWire source name, or "auto" for the default sink's monitor.
    pub source: String,
    pub fifo_path: PathBuf,
    pub sample_rate: u32,
    pub channels: u16,
    #[serde(rename = "format")]
    pub sample_format: SampleFormat,
    /// Requested capture buffer/latency in milliseconds.
    pub buffer_ms: u32,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            backend: AudioBackend::Auto,
            source: "auto".to_string(),
            fifo_path: PathBuf::from("/tmp/sawari.fifo"),
            sample_rate: 48_000,
            channels: 2,
            sample_format: SampleFormat::S16le,
            buffer_ms: 80,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DspConfig {
    pub fft_size: usize,
    pub min_freq: f32,
    pub max_freq: f32,
    pub sensitivity: f32,
    /// Bar falloff gravity: 0.0 = floating, 1.0 = instant drop.
    pub gravity: f32,
    /// Temporal smoothing applied to rising values (0.0 = raw, 0.98 = very smooth).
    pub smoothing: f32,
    pub noise_floor_db: f32,
    pub ceiling_db: f32,
    pub a_weighting: bool,
    pub agc: bool,
    pub agc_target: f32,
}

impl Default for DspConfig {
    fn default() -> Self {
        Self {
            fft_size: 4096,
            min_freq: 20.0,
            max_freq: 20_000.0,
            sensitivity: 1.0,
            gravity: 0.55,
            smoothing: 0.72,
            noise_floor_db: -68.0,
            ceiling_db: -3.0,
            a_weighting: true,
            agc: true,
            agc_target: 0.78,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VisualConfig {
    /// Width of each bar in terminal cells (1-12).
    pub bar_width: usize,
    /// Gap between bars in terminal cells (0-8).
    pub bar_gap: usize,
    /// Waveform amplitude multiplier for braille mode.
    pub braille_scale: f32,
    /// Spectrogram scroll speed in braille dot-rows per second.
    pub waterfall_speed: f32,
}

impl Default for VisualConfig {
    fn default() -> Self {
        Self {
            bar_width: 2,
            bar_gap: 1,
            braille_scale: 1.0,
            waterfall_speed: 30.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GradientConfig {
    pub mode: GradientMode,
    pub vertical_mix: f32,
    pub amplitude_mix: f32,
}

impl Default for GradientConfig {
    fn default() -> Self {
        Self {
            mode: GradientMode::Blend,
            vertical_mix: 0.55,
            amplitude_mix: 0.45,
        }
    }
}

/// A user-defined theme from `[themes.<name>]` in config.toml.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomTheme {
    /// Hex color stops, e.g. ["#7aa2f7", "#bb9af7", "#ff9e64"].
    pub stops: Vec<String>,
    #[serde(default)]
    pub vertical_mix: Option<f32>,
    #[serde(default)]
    pub amplitude_mix: Option<f32>,
    #[serde(default)]
    pub mode: Option<GradientMode>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub general: GeneralConfig,
    pub audio: AudioConfig,
    pub dsp: DspConfig,
    pub visual: VisualConfig,
    pub gradient: GradientConfig,
    pub themes: HashMap<String, CustomTheme>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            general: GeneralConfig::default(),
            audio: AudioConfig::default(),
            dsp: DspConfig::default(),
            visual: VisualConfig::default(),
            gradient: GradientConfig::default(),
            themes: HashMap::new(),
        }
    }
}

impl Config {
    /// Clamp and repair configuration values so the application stays robust.
    pub fn sanitize(&mut self) {
        self.general.fps = self.general.fps.clamp(5, 240);
        self.general.hud_timeout_ms = self.general.hud_timeout_ms.clamp(500, 60_000);
        if self.general.theme.trim().is_empty() {
            self.general.theme = "tokyo-night".to_string();
        }

        self.audio.sample_rate = self.audio.sample_rate.clamp(8_000, 192_000);
        self.audio.channels = self.audio.channels.clamp(1, 8);
        self.audio.buffer_ms = self.audio.buffer_ms.clamp(20, 2_000);
        if self.audio.source.trim().is_empty() {
            self.audio.source = "auto".to_string();
        }

        // FFT size must be a power of two in a sensible range.
        let mut fft = self.dsp.fft_size.clamp(256, 16384);
        fft = fft.next_power_of_two();
        if fft > 16384 {
            fft = 16384;
        }
        self.dsp.fft_size = fft;
        self.dsp.min_freq = self.dsp.min_freq.clamp(10.0, 1000.0);
        self.dsp.max_freq = self.dsp.max_freq.clamp(self.dsp.min_freq * 2.0, 24_000.0);
        self.dsp.sensitivity = self.dsp.sensitivity.clamp(0.1, 8.0);
        self.dsp.gravity = self.dsp.gravity.clamp(0.0, 1.0);
        self.dsp.smoothing = self.dsp.smoothing.clamp(0.0, 0.98);
        self.dsp.noise_floor_db = self.dsp.noise_floor_db.clamp(-120.0, -10.0);
        self.dsp.ceiling_db = self
            .dsp
            .ceiling_db
            .clamp(self.dsp.noise_floor_db + 5.0, 12.0);
        self.dsp.agc_target = self.dsp.agc_target.clamp(0.1, 1.5);

        self.visual.bar_width = self.visual.bar_width.clamp(1, 16);
        self.visual.bar_gap = self.visual.bar_gap.clamp(0, 12);
        self.visual.braille_scale = self.visual.braille_scale.clamp(0.1, 8.0);
        self.visual.waterfall_speed = self.visual.waterfall_speed.clamp(2.0, 240.0);

        self.gradient.vertical_mix = self.gradient.vertical_mix.clamp(0.0, 1.0);
        self.gradient.amplitude_mix = self.gradient.amplitude_mix.clamp(0.0, 1.0);
        // Remove incomplete custom themes rather than panicking later.
        self.themes.retain(|name, theme| {
            !name.trim().is_empty() && !theme.stops.is_empty() && theme.stops.iter().all(|s| !s.trim().is_empty())
        });
    }
}

/// Default config location (`$XDG_CONFIG_HOME/sawari/config.toml` or `~/.config/sawari/config.toml`).
pub fn default_config_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("SAWARI_CONFIG") {
        if !explicit.trim().is_empty() {
            return PathBuf::from(explicit);
        }
    }
    dirs::config_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join(".config")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("sawari")
        .join("config.toml")
}

/// Load the configuration, generating a richly commented default file on first run.
/// Returns the config and whether a new file was created.
pub fn load_or_create(path: &Path) -> Result<(Config, bool)> {
    let created = if path.exists() {
        false
    } else {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating config directory {}", parent.display()))?;
        }
        fs::write(path, default_config_template())
            .with_context(|| format!("writing default config to {}", path.display()))?;
        true
    };

    let text = fs::read_to_string(path)
        .with_context(|| format!("reading config file {}", path.display()))?;
    let mut config: Config = toml::from_str(&text)
        .with_context(|| format!("parsing config file {}", path.display()))?;
    config.sanitize();
    Ok((config, created))
}

/// Load an existing config without creating one (used by the hot-reload watcher).
pub fn load_existing(path: &Path) -> Result<Config> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("reading config file {}", path.display()))?;
    let mut config: Config = toml::from_str(&text)
        .with_context(|| format!("parsing config file {}", path.display()))?;
    config.sanitize();
    Ok(config)
}

/// Default configuration file with rich comments.
pub fn default_config_template() -> String {
    let d = Config::default();
    format!(
        r##"# ═══════════════════════════════════════════════════════════════════════════
#  Sawari (サワリ) — Terminal Audio Visualizer
#  Config file: ~/.config/sawari/config.toml
#  Changes are hot-reloaded instantly while Sawari is running.
# ═══════════════════════════════════════════════════════════════════════════

[general]
# Target frame rate (5-240). Rendering is diff-based and flicker-free.
fps = {fps}
# Visual mode: "bars" | "braille" | "mirror" | "radial" | "waterfall"
# Press `m` or Tab in the app to cycle modes live.
mode = "{mode}"
# Color theme: "tokyo-night" | "cyberpunk" | "crimson" | "monochrome" |
# "gruvbox" | "matrix" | "wal" | "wallust" | any custom theme name below.
# Press `t` in the app to cycle themes live.
theme = "{theme}"
# Show the subtle auto-hiding HUD (press `h` to toggle at runtime).
hud = {hud}
# How long the HUD remains visible after the last key press (milliseconds).
hud_timeout_ms = {hud_timeout}

[audio]
# Capture backend: "auto" | "pulse" | "fifo" | "stdin"
# "auto" tries PulseAudio/PipeWire (monitor of the default sink) first and
# falls back to the FIFO if no sound server is reachable.
backend = "{backend}"
# PulseAudio/PipeWire source name. "auto" picks the monitor source of the
# current default sink so desktop audio works out of the box.
# Run `sawari --list-devices` to see available sources and monitors.
source = "{source}"
# FIFO (named pipe) used by the fifo backend. Created automatically if missing.
# Send raw PCM, e.g.:  ffmpeg -i song.mp3 -f s16le -ac 2 -ar 48000 - | \
#                      tee /tmp/sawari.fifo > /dev/null
fifo_path = "{fifo_path}"
# Format of raw PCM read from the FIFO/stdin (Pulse capture always adapts).
sample_rate = {sample_rate}
channels = {channels}
# Sample format: "s16le" | "s32le" | "f32le"
format = "{sample_format}"
# Requested capture buffer/latency in milliseconds (20-2000).
buffer_ms = {buffer_ms}

[dsp]
# FFT window size (power of two, 256-16384). 4096 gives ~85 ms windows at 48 kHz
# with ~11.7 Hz resolution, resolving bass detail nicely.
fft_size = {fft_size}
# Frequency range mapped to the visualization (Hz).
min_freq = {min_freq}
max_freq = {max_freq}
# Input gain multiplier (adjust live with `+` / `-`).
sensitivity = {sensitivity}
# Falloff physics: 0.0 = floating/ethereal, 1.0 = instant drop.
# Adjust live with Up / Down.
gravity = {gravity}
# Temporal smoothing (0.0 = raw and jittery, 0.98 = very smooth).
# Up/Down adjust gravity and smoothing together for a pleasing feel.
smoothing = {smoothing}
# dB mapping window. Lower noise_floor_db reveals quieter detail.
noise_floor_db = {noise_floor_db}
ceiling_db = {ceiling_db}
# Apply A-weighting (perceptual loudness compensation, reduces bass dominance).
a_weighting = {a_weighting}
# Automatic gain control keeps quiet passages visible without clipping loud ones.
agc = {agc}
agc_target = {agc_target}

[visual]
# Classic bar width in terminal cells (1-16) and gap between bars (0-12).
bar_width = {bar_width}
bar_gap = {bar_gap}
# Amplitude multiplier for the braille waveform mode.
braille_scale = {braille_scale}
# Spectrogram scroll speed in braille dot-rows per second (waterfall mode).
waterfall_speed = {waterfall_speed}

[gradient]
# How colors flow: "vertical" | "amplitude" | "blend"
mode = "{gradient_mode}"
vertical_mix = {vertical_mix}
amplitude_mix = {amplitude_mix}

# ─────────────────────────────────────────────────────────────────────────────
#  Custom themes
#  Define any number of themes; they are appended to the built-in list and
#  can be selected with `--theme NAME` or cycled with `t`.
# ─────────────────────────────────────────────────────────────────────────────
# [themes.sunset]
# stops = ["#2b1055", "#7597de", "#ff7e5f", "#feb47b"]
# mode = "blend"          # optional: vertical | amplitude | blend
# vertical_mix = 0.5
# amplitude_mix = 0.5
"##,
        fps = d.general.fps,
        mode = d.general.mode.name(),
        theme = d.general.theme,
        hud = d.general.hud,
        hud_timeout = d.general.hud_timeout_ms,
        backend = match d.audio.backend {
            AudioBackend::Auto => "auto",
            AudioBackend::Pulse => "pulse",
            AudioBackend::Fifo => "fifo",
            AudioBackend::Stdin => "stdin",
        },
        source = d.audio.source,
        fifo_path = d.audio.fifo_path.display(),
        sample_rate = d.audio.sample_rate,
        channels = d.audio.channels,
        sample_format = match d.audio.sample_format {
            SampleFormat::S16le => "s16le",
            SampleFormat::S32le => "s32le",
            SampleFormat::F32le => "f32le",
        },
        buffer_ms = d.audio.buffer_ms,
        fft_size = d.dsp.fft_size,
        min_freq = d.dsp.min_freq,
        max_freq = d.dsp.max_freq,
        sensitivity = d.dsp.sensitivity,
        gravity = d.dsp.gravity,
        smoothing = d.dsp.smoothing,
        noise_floor_db = d.dsp.noise_floor_db,
        ceiling_db = d.dsp.ceiling_db,
        a_weighting = d.dsp.a_weighting,
        agc = d.dsp.agc,
        agc_target = d.dsp.agc_target,
        bar_width = d.visual.bar_width,
        bar_gap = d.visual.bar_gap,
        braille_scale = d.visual.braille_scale,
        waterfall_speed = d.visual.waterfall_speed,
        gradient_mode = match d.gradient.mode {
            GradientMode::Vertical => "vertical",
            GradientMode::Amplitude => "amplitude",
            GradientMode::Blend => "blend",
        },
        vertical_mix = d.gradient.vertical_mix,
        amplitude_mix = d.gradient.amplitude_mix,
    )
}

/// Watches the config file and emits debounced change notifications.
pub struct ConfigWatcher {
    _watcher: RecommendedWatcher,
    pub rx: std::sync::mpsc::Receiver<()>,
}

impl ConfigWatcher {
    pub fn new(path: &Path) -> Result<Self> {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let parent_of = |p: &Path| {
            p.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."))
        };
        let parent = parent_of(path);

        // If the config file is a symlink (e.g. managed by GNU Stow), edits land on the
        // target file, so its directory has to be watched as well.
        let target = fs::canonicalize(path)
            .ok()
            .filter(|t| fs::canonicalize(&parent).map(|p| parent_of(t) != p).unwrap_or(true));

        let mut file_names: Vec<std::ffi::OsString> =
            path.file_name().map(|n| n.to_os_string()).into_iter().collect();
        if let Some(name) = target.as_ref().and_then(|t| t.file_name()) {
            file_names.push(name.to_os_string());
        }

        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(event) = res {
                // Only react to events that actually name our config file; unrelated
                // activity in the same directory (and empty-path notifications) is ignored.
                let relevant = event.paths.iter().any(|p| {
                    p.file_name()
                        .is_some_and(|n| file_names.iter().any(|f| f.as_os_str() == n))
                });
                if relevant {
                    // Debounce: editors often emit several events for a single save.
                    let _ = tx.send(());
                }
            }
        })
        .context("creating config file watcher")?;
        watcher
            .watch(&parent, RecursiveMode::NonRecursive)
            .with_context(|| format!("watching config directory {}", parent.display()))?;
        if let Some(target) = &target {
            let target_dir = parent_of(target);
            // Best effort: hot reload through the symlink's own directory still works.
            let _ = watcher.watch(&target_dir, RecursiveMode::NonRecursive);
        }

        Ok(Self {
            _watcher: watcher,
            rx,
        })
    }

    /// Return true if the config changed since the last call (already debounced).
    pub fn poll_changed(&self) -> bool {
        let mut changed = false;
        while self.rx.try_recv().is_ok() {
            changed = true;
        }
        if changed {
            // Small debounce window so we read the fully written file.
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(35) {
                std::thread::sleep(Duration::from_millis(5));
                while self.rx.try_recv().is_ok() {}
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_template_roundtrips() {
        let text = default_config_template();
        let parsed: Config = toml::from_str(&text).expect("template should parse");
        let d = Config::default();
        assert_eq!(parsed.general.fps, d.general.fps);
        assert_eq!(parsed.general.mode, d.general.mode);
        assert_eq!(parsed.general.theme, d.general.theme);
        assert_eq!(parsed.audio.fifo_path, d.audio.fifo_path);
        assert_eq!(parsed.dsp.fft_size, d.dsp.fft_size);
        assert_eq!(parsed.visual.bar_width, d.visual.bar_width);
        assert_eq!(parsed.gradient.mode, d.gradient.mode);
    }

    #[test]
    fn watcher_follows_symlinked_config() {
        let root = std::env::temp_dir().join(format!("sawari-watch-{}", std::process::id()));
        let real_dir = root.join("dotfiles");
        let link_dir = root.join("config");
        fs::create_dir_all(&real_dir).unwrap();
        fs::create_dir_all(&link_dir).unwrap();
        let real = real_dir.join("config.toml");
        let link = link_dir.join("config.toml");
        fs::write(&real, "").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let watcher = ConfigWatcher::new(&link).unwrap();
        fs::write(&real, "[general]\nfps = 30\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut changed = false;
        while !changed && Instant::now() < deadline {
            changed = watcher.poll_changed();
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = fs::remove_dir_all(&root);
        assert!(changed, "editing the symlink target must trigger a reload");
    }

    #[test]
    fn sanitize_repairs_invalid_values() {
        let mut c = Config::default();
        c.general.fps = 0;
        c.dsp.fft_size = 300;
        c.dsp.min_freq = 500.0;
        c.dsp.max_freq = 100.0;
        c.sanitize();
        assert_eq!(c.general.fps, 5);
        assert_eq!(c.dsp.fft_size, 512);
        assert!(c.dsp.max_freq >= c.dsp.min_freq * 2.0);
    }
}
