//! Command-line interface for Sawari.

use std::path::PathBuf;

use clap::{Parser, ValueEnum};

use crate::config::{AudioBackend, Config, Mode};

/// Visual mode names accepted on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ModeArg {
    Bars,
    Braille,
    Mirror,
    Radial,
    Waterfall,
}

/// Audio backend names accepted on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BackendArg {
    /// Automatically pick PulseAudio/PipeWire, falling back to FIFO.
    Auto,
    /// Capture the monitor source of the default PulseAudio/PipeWire sink.
    Pulse,
    /// Read raw PCM from a FIFO (named pipe).
    Fifo,
    /// Read raw PCM from standard input.
    Stdin,
}

/// Sawari (サワリ) — a high-performance, ultra-customizable terminal audio visualizer.
#[derive(Parser, Debug, Clone)]
#[command(
    name = "sawari",
    version,
    about = "Sawari (サワリ) — terminal audio visualizer",
    long_about = "Sawari is a fast, ultra-customizable terminal audio visualizer inspired by the \
Japanese concept of acoustic resonance. It captures desktop audio through PulseAudio/PipeWire \
monitor sources automatically, or reads raw PCM from a FIFO/stdin."
)]
pub struct Cli {
    /// Visual mode: bars, braille, mirror, radial, waterfall
    #[arg(long, value_enum, value_name = "MODE")]
    pub mode: Option<ModeArg>,

    /// Color theme (built-in, custom from config, wal or wallust)
    #[arg(long, value_name = "THEME")]
    pub theme: Option<String>,

    /// List available audio devices/sources and exit
    #[arg(long)]
    pub list_devices: bool,

    /// Read raw PCM from a FIFO (defaults to /tmp/sawari.fifo; use '-' for stdin)
    #[arg(long, num_args = 0..=1, default_missing_value = "/tmp/sawari.fifo", value_name = "PATH")]
    pub fifo: Option<PathBuf>,

    /// Explicitly select the audio backend
    #[arg(long, value_enum, value_name = "BACKEND")]
    pub backend: Option<BackendArg>,

    /// PulseAudio/PipeWire source name ("auto" = monitor of the default sink)
    #[arg(long, value_name = "SOURCE")]
    pub source: Option<String>,

    /// Target frame rate (5-240)
    #[arg(long, value_name = "FPS", value_parser = clap::value_parser!(u32).range(5..=240))]
    pub fps: Option<u32>,

    /// Disable the on-screen HUD
    #[arg(long)]
    pub no_hud: bool,

    /// Use an alternative config file
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,
}

impl Cli {
    /// Apply command-line overrides on top of a loaded config.
    /// Re-applied after config hot-reloads so CLI flags keep taking precedence.
    pub fn apply_overrides(&self, cfg: &mut Config) {
        if let Some(mode) = self.mode {
            cfg.general.mode = Mode::from(mode);
        }
        if let Some(theme) = &self.theme {
            cfg.general.theme = theme.clone();
        }
        if let Some(fps) = self.fps {
            cfg.general.fps = fps;
        }
        if self.no_hud {
            cfg.general.hud = false;
        }
        if let Some(backend) = self.backend {
            cfg.audio.backend = AudioBackend::from(backend);
        }
        if let Some(source) = &self.source {
            cfg.audio.source = source.clone();
        }
        if let Some(path) = &self.fifo {
            if path.as_os_str() == "-" {
                cfg.audio.backend = AudioBackend::Stdin;
            } else {
                cfg.audio.fifo_path = path.clone();
                cfg.audio.backend = AudioBackend::Fifo;
            }
        }
        cfg.sanitize();
    }
}

impl From<ModeArg> for Mode {
    fn from(value: ModeArg) -> Self {
        match value {
            ModeArg::Bars => Self::Bars,
            ModeArg::Braille => Self::Braille,
            ModeArg::Mirror => Self::Mirror,
            ModeArg::Radial => Self::Radial,
            ModeArg::Waterfall => Self::Waterfall,
        }
    }
}

impl From<BackendArg> for AudioBackend {
    fn from(value: BackendArg) -> Self {
        match value {
            BackendArg::Auto => Self::Auto,
            BackendArg::Pulse => Self::Pulse,
            BackendArg::Fifo => Self::Fifo,
            BackendArg::Stdin => Self::Stdin,
        }
    }
}
