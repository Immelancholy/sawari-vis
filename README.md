# Sawari (サワリ)

A high-performance, ultra-customizable terminal audio visualizer written in Rust — a modern
drop-in replacement for `cava`. Captures desktop audio automatically through PulseAudio /
PipeWire monitor sources, or reads raw PCM from a FIFO / stdin.

## Features

- **5 live-switchable visual modes** (`m` / `Tab`): `bars` (bilateral symmetric spectrum fountain with luminous crests and a glowing floor), `braille`, `mirror` (fully symmetric spectrum eye mirrored left/right and up/down around a glowing horizon), `radial`, `waterfall`
- **24-bit TrueColor multi-stop gradient engine** with vertical, amplitude, and blended gradients
  - Built-in themes: `tokyo-night`, `cyberpunk`, `crimson`, `monochrome`, `gruvbox`, `matrix`
  - Custom hex-array themes in `config.toml` (`[themes.<name>]`)
  - `wal` and `wallust` palette import (reads `~/.cache/wal/colors*` / `~/.cache/wallust/colors*`)
  - Automatic 256-color fallback for terminals without TrueColor (override with `SAWARI_TRUECOLOR=0|1`)
- **DSP**: `rustfft` + Hann windowing, logarithmic binning (20 Hz – 20 kHz), A-weighting,
  automatic gain control (AGC), smooth gravity / peak-hold physics
- **Audio backends**: PulseAudio/PipeWire monitor capture (`libpulse-binding`), raw PCM FIFO, stdin
  (16-bit LE, 32-bit LE, or f32 LE; mono or stereo downmix)
- **Hot-reloading config** at `~/.config/sawari/config.toml` (auto-generated with comments)
- **Flicker-free diff renderer** with double buffering and synchronized output (`?2026`),
  alternate screen, resize handling, and guaranteed terminal restoration (including panics / signals)

---

## Screenshots

<p align="center">
  <img src="s1.png" width="48%" alt="Screenshot 1">
  <img src="s2.png" width="48%" alt="Screenshot 2">
</p>
<p align="center">
  <img src="s3.png" width="48%" alt="Screenshot 3">
  <img src="s4.png" width="48%" alt="Screenshot 4">
</p>

## Build & Install

On Arch Linux, install [`sawari-git`](https://aur.archlinux.org/packages/sawari-git) from the AUR:

```sh
paru -S sawari-git   # or: yay -S sawari-git
```

From source:

```sh
cargo build --release
install -Dm755 target/release/sawari ~/.local/bin/sawari
```

## Usage

```sh
sawari                         # PulseAudio/PipeWire monitor of the default sink, falls back to FIFO
sawari --mode radial           # start in a specific mode
sawari --theme cyberpunk       # start with a specific theme
sawari --list-devices          # list sinks, sources and monitor sources
sawari --source <name>         # capture a specific PulseAudio/PipeWire source
sawari --fifo                  # read raw PCM from /tmp/sawari.fifo
sawari --fifo -                # read raw PCM from stdin
sawari --fps 120 --no-hud      # override frame rate / hide the HUD
sawari --config ./my.toml      # use an alternative config file
```

### Feed audio through a FIFO / stdin

The FIFO backend expects raw PCM with the format configured in `config.toml`
(default: 48 kHz, stereo, `s16le`):

```sh
ffmpeg -i song.mp3 -f s16le -ac 2 -ar 48000 - | tee /tmp/sawari.fifo > /dev/null
# or
ffmpeg -i song.mp3 -f s16le -ac 2 -ar 48000 - | sawari --fifo -
```

## Controls

| Key | Action |
| --- | --- |
| `m` / `Tab` | Switch visual mode forward |
| `Shift+Tab` | Switch visual mode backward |
| `t` / `T` | Cycle theme forward / backward |
| `+` / `-` | Adjust sensitivity / gain live |
| `Up` / `Down` | Physics: snappier / floatier (gravity + smoothing) |
| `p` | Pause / freeze frame (HUD stays visible) |
| `h` | Toggle auto-hiding HUD |
| `r` | Force config reload |
| `?` / `F1` | Toggle help overlay |
| `q` / `Esc` / `Ctrl+C` | Clean exit |

## Configuration

On first launch Sawari creates `~/.config/sawari/config.toml` (or `$XDG_CONFIG_HOME/sawari/config.toml`)
with documented defaults. Edit it while Sawari is running and changes apply instantly.

Custom themes:

```toml
[themes.aurora]
stops = ["#00ffaa", "#0066ff", "#ff00aa"]
mode = "blend"          # vertical | amplitude | blend
vertical_mix = 0.5
amplitude_mix = 0.5
```

## Layout

```
src/main.rs     entry point, CLI dispatch, --list-devices
src/cli.rs      clap CLI definition and config overrides
src/config.rs   config structs, defaults, template generation, hot-reload watcher
src/audio.rs    lock-free ring buffer, PulseAudio capture, FIFO/stdin PCM readers
src/dsp.rs      FFT spectrum analyzer, log bands, A-weighting, AGC, physics
src/theme.rs    color/gradient engine, built-in & custom themes, wal/wallust import
src/modes.rs    double-buffered screen, Braille canvas, the five visualization modes
src/ui.rs       terminal session, diff renderer, HUD, overlays, event loop
```
