//! Terminal UI: flicker-free double-buffered renderer, HUD, help overlay and event loop.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::{self, BufWriter, Stdout, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal::{self, disable_raw_mode, enable_raw_mode};

use crate::audio::{self, AudioCapture};
use crate::cli::Cli;
use crate::config::{load_existing, Config, ConfigWatcher, Mode};
use crate::dsp::SpectrumAnalyzer;
use crate::modes::{self, Cell, ScreenBuffer, ATTR_BOLD};
use crate::theme::{Rgb, Theme, ThemeEngine};

const HUD_FADE_SECS: f32 = 0.45;

// ---------------------------------------------------------------------------
// Terminal session & diff renderer
// ---------------------------------------------------------------------------

struct TerminalSession {
    stdout: BufWriter<Stdout>,
    prev: Vec<Cell>,
    prev_w: usize,
    prev_h: usize,
    force_redraw: bool,
    body: String,
    truecolor: bool,
}

impl TerminalSession {
    fn enter(truecolor: bool) -> Result<Self> {
        enable_raw_mode().context("enabling raw terminal mode")?;
        let mut out = io::stdout();
        // Alternate screen, hide cursor, disable line wrap, clear screen.
        if let Err(err) = write!(out, "\x1b[?1049h\x1b[?25l\x1b[?7l\x1b[2J\x1b[H")
            .and_then(|_| out.flush())
        {
            let _ = disable_raw_mode();
            return Err(err).context("initializing terminal");
        }
        Ok(Self {
            stdout: BufWriter::with_capacity(1 << 16, out),
            prev: Vec::new(),
            prev_w: 0,
            prev_h: 0,
            force_redraw: true,
            body: String::with_capacity(1 << 16),
            truecolor,
        })
    }

    fn restore(&mut self) {
        // Reset SGR, re-enable wrap, show cursor, leave alternate screen.
        let _ = self.stdout.write_all(b"\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1049l");
        let _ = self.stdout.flush();
        let _ = disable_raw_mode();
    }

    fn mark_resized(&mut self) {
        self.force_redraw = true;
    }

    /// Push only the cells that changed since the previous frame.
    fn present(&mut self, screen: &ScreenBuffer) -> io::Result<()> {
        let n = screen.cells.len();
        let dims_changed =
            self.prev.len() != n || self.prev_w != screen.width || self.prev_h != screen.height;
        if dims_changed || self.force_redraw {
            // Choose a cell value that can never equal a real rendered cell so every cell diffs.
            self.prev = vec![
                Cell {
                    ch: '\0',
                    fg: Rgb::new(0, 0, 0),
                    bg: None,
                    attrs: 0,
                };
                n
            ];
            self.prev_w = screen.width;
            self.prev_h = screen.height;
            self.force_redraw = false;
            self.body.clear();
            self.body.push_str("\x1b[0m\x1b[2J");
        } else {
            self.body.clear();
        }
        let start_len = self.body.len();

        let mut last_emitted: Option<(usize, usize)> = None;
        let mut cur_style: Option<(Rgb, Option<Rgb>, u8)> = None;
        for y in 0..screen.height {
            for x in 0..screen.width {
                let idx = y * screen.width + x;
                let cell = screen.cells[idx];
                if cell == self.prev[idx] {
                    continue;
                }
                let adjacent = matches!(last_emitted, Some((lx, ly)) if ly == y && lx + 1 == x);
                if !adjacent {
                    let _ = write!(self.body, "\x1b[{};{}H", y + 1, x + 1);
                }
                let style = (cell.fg, cell.bg, cell.attrs);
                if cur_style != Some(style) {
                    write_sgr(&mut self.body, cell.fg, cell.bg, cell.attrs, self.truecolor);
                    cur_style = Some(style);
                }
                self.body.push(cell.ch);
                self.prev[idx] = cell;
                last_emitted = Some((x, y));
            }
        }

        let changed = self.body.len() > start_len;
        if changed {
            // Synchronized update markers prevent tearing on supporting terminals.
            self.stdout.write_all(b"\x1b[?2026h")?;
            self.stdout.write_all(self.body.as_bytes())?;
            self.stdout.write_all(b"\x1b[0m\x1b[?2026l")?;
            self.stdout.flush()?;
        }
        Ok(())
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        self.restore();
    }
}

fn write_sgr(out: &mut String, fg: Rgb, bg: Option<Rgb>, attrs: u8, truecolor: bool) {
    out.push_str("\x1b[0");
    if attrs & ATTR_BOLD != 0 {
        out.push_str(";1");
    }
    if attrs & modes::ATTR_DIM != 0 {
        out.push_str(";2");
    }
    if attrs & modes::ATTR_REVERSE != 0 {
        out.push_str(";7");
    }
    if truecolor {
        let _ = write!(out, ";38;2;{};{};{}", fg.r, fg.g, fg.b);
    } else {
        let _ = write!(out, ";38;5;{}", fg.ansi256());
    }
    if let Some(bg) = bg {
        if truecolor {
            let _ = write!(out, ";48;2;{};{};{}", bg.r, bg.g, bg.b);
        } else {
            let _ = write!(out, ";48;5;{}", bg.ansi256());
        }
    }
    out.push('m');
}

fn emergency_restore() {
    let mut out = io::stdout();
    let _ = out.write_all(b"\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1049l");
    let _ = out.flush();
    let _ = disable_raw_mode();
}

fn detect_truecolor() -> bool {
    if let Ok(v) = std::env::var("SAWARI_TRUECOLOR") {
        let v = v.trim().to_ascii_lowercase();
        if v == "0" || v == "false" || v == "no" {
            return false;
        }
        if v == "1" || v == "true" || v == "yes" {
            return true;
        }
    }
    if let Ok(ct) = std::env::var("COLORTERM") {
        let ct = ct.to_ascii_lowercase();
        if ct.contains("truecolor") || ct.contains("24bit") {
            return true;
        }
    }
    let term = std::env::var("TERM").unwrap_or_default().to_ascii_lowercase();
    if term == "dumb" || term == "linux" || term == "screen" || term.starts_with("vt") {
        return false;
    }
    true
}

// ---------------------------------------------------------------------------
// Application state
// ---------------------------------------------------------------------------

struct App {
    cfg: Config,
    cli: Cli,
    config_path: PathBuf,
    watcher: Option<ConfigWatcher>,
    capture: AudioCapture,
    analyzer: SpectrumAnalyzer,
    themes: ThemeEngine,
    mode: Mode,
    paused: bool,
    show_help: bool,
    hud_until: Instant,
    status: Option<(String, Instant)>,
    waterfall_history: VecDeque<Vec<f32>>,
    waterfall_acc: f32,
    waterfall_dots_w: usize,
    measured_fps: f32,
    fps_frames: u32,
    fps_timer: Instant,
    last_tick: Instant,
    drain_scratch: Vec<f32>,
    width: usize,
    height: usize,
    quit: bool,
}

impl App {
    #[allow(clippy::too_many_arguments)]
    fn new(
        cfg: Config,
        cli: Cli,
        config_path: PathBuf,
        watcher: Option<ConfigWatcher>,
        capture: AudioCapture,
        analyzer: SpectrumAnalyzer,
        themes: ThemeEngine,
        notice: Option<String>,
        created: bool,
    ) -> Self {
        let now = Instant::now();
        let timeout = Duration::from_millis(cfg.general.hud_timeout_ms);
        let mode = cfg.general.mode;
        let fps = cfg.general.fps as f32;
        let mut app = Self {
            cfg,
            cli,
            config_path,
            watcher,
            capture,
            analyzer,
            themes,
            mode,
            paused: false,
            show_help: false,
            hud_until: now + timeout,
            status: None,
            waterfall_history: VecDeque::new(),
            waterfall_acc: 0.0,
            waterfall_dots_w: 0,
            measured_fps: fps,
            fps_frames: 0,
            fps_timer: now,
            last_tick: now,
            drain_scratch: Vec::with_capacity(32768),
            width: 1,
            height: 1,
            quit: false,
        };
        if let Some(text) = notice {
            app.set_status(text, 8.0);
        } else if created {
            app.set_status(
                format!("created default config at {}", app.config_path.display()),
                5.0,
            );
        }
        app
    }

    fn bump_hud(&mut self) {
        let timeout = Duration::from_millis(self.cfg.general.hud_timeout_ms);
        self.hud_until = Instant::now() + timeout;
    }

    fn set_status(&mut self, text: impl Into<String>, secs: f32) {
        self.status = Some((text.into(), Instant::now() + Duration::from_secs_f32(secs)));
        self.bump_hud();
    }

    fn resize(&mut self, width: usize, height: usize) {
        self.width = width.max(1);
        self.height = height.max(1);
        let dots_w = self.width * 2;
        if dots_w != self.waterfall_dots_w {
            self.waterfall_dots_w = dots_w;
            self.waterfall_history.clear();
            self.waterfall_acc = 0.0;
        }
        self.bump_hud();
    }

    fn current_band_count(&self) -> usize {
        match self.mode {
            Mode::Bars | Mode::Mirror => {
                modes::bars_band_count(self.width, &self.cfg).max(1)
            }
            Mode::Braille => 1,
            Mode::Radial => 128,
            Mode::Waterfall => (self.width * 2).max(1),
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> Result<()> {
        if key.kind != KeyEventKind::Press {
            return Ok(());
        }
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.quit = true
            }
            KeyCode::Esc => {
                if self.show_help {
                    self.show_help = false;
                } else {
                    self.quit = true;
                }
            }
            KeyCode::Char('m') | KeyCode::Tab => {
                self.mode = self.mode.next();
                self.waterfall_history.clear();
                self.waterfall_acc = 0.0;
                self.bump_hud();
            }
            KeyCode::BackTab => {
                self.mode = self.mode.prev();
                self.waterfall_history.clear();
                self.waterfall_acc = 0.0;
                self.bump_hud();
            }
            KeyCode::Char('t') => {
                self.themes.next();
                self.bump_hud();
            }
            KeyCode::Char('T') => {
                self.themes.prev();
                self.bump_hud();
            }
            KeyCode::Char('+') | KeyCode::Char('=') => {
                self.cfg.dsp.sensitivity = (self.cfg.dsp.sensitivity + 0.1).clamp(0.1, 8.0);
                self.bump_hud();
            }
            KeyCode::Char('-') | KeyCode::Char('_') => {
                self.cfg.dsp.sensitivity = (self.cfg.dsp.sensitivity - 0.1).clamp(0.1, 8.0);
                self.bump_hud();
            }
            KeyCode::Up => {
                // Snappier physics: stronger gravity, less smoothing.
                self.cfg.dsp.gravity = (self.cfg.dsp.gravity + 0.05).clamp(0.0, 1.0);
                self.cfg.dsp.smoothing = (self.cfg.dsp.smoothing - 0.03).clamp(0.0, 0.98);
                self.bump_hud();
            }
            KeyCode::Down => {
                // Floatier physics: gentler gravity, more smoothing.
                self.cfg.dsp.gravity = (self.cfg.dsp.gravity - 0.05).clamp(0.0, 1.0);
                self.cfg.dsp.smoothing = (self.cfg.dsp.smoothing + 0.03).clamp(0.0, 0.98);
                self.bump_hud();
            }
            KeyCode::Char('p') => {
                self.paused = !self.paused;
                self.bump_hud();
            }
            KeyCode::Char('h') => {
                self.cfg.general.hud = !self.cfg.general.hud;
                self.bump_hud();
            }
            KeyCode::Char('?') | KeyCode::F(1) => {
                self.show_help = !self.show_help;
                self.bump_hud();
            }
            KeyCode::Char('r') => self.reload_config(),
            _ => {}
        }
        Ok(())
    }
}

impl App {
    fn reload_config(&mut self) {
        match load_existing(&self.config_path) {
            Ok(mut new_cfg) => {
                self.cli.apply_overrides(&mut new_cfg);
                let old_audio = self.cfg.audio.clone();
                let old_theme_name = self.cfg.general.theme.clone();
                let old_mode = self.cfg.general.mode;
                let old_fft = self.cfg.dsp.fft_size;
                let old_rate = self.cfg.audio.sample_rate;
                let current_theme_name = self.themes.current_name().to_string();
                let mut notes: Vec<String> = Vec::new();
                let mut analyzer_rebuilt = false;

                if audio_settings_differ(&old_audio, &new_cfg.audio) {
                    match audio::start(&new_cfg.audio) {
                        Ok(capture) => {
                            self.capture = capture;
                            if let Some(n) = &self.capture.notice {
                                notes.push(n.clone());
                            }
                            notes.push(format!(
                                "audio: {} ({})",
                                self.capture.backend, self.capture.description
                            ));
                            if new_cfg.audio.sample_rate != old_rate {
                                self.analyzer = SpectrumAnalyzer::new(
                                    new_cfg.audio.sample_rate,
                                    new_cfg.dsp.fft_size,
                                    new_cfg.dsp.a_weighting,
                                );
                                self.waterfall_history.clear();
                                self.waterfall_acc = 0.0;
                                analyzer_rebuilt = true;
                            }
                        }
                        Err(err) => {
                            notes.push(format!("audio reload failed: {err}"));
                            new_cfg.audio = old_audio.clone();
                        }
                    }
                }
                if !analyzer_rebuilt && new_cfg.dsp.fft_size != old_fft {
                    self.analyzer = SpectrumAnalyzer::new(
                        new_cfg.audio.sample_rate,
                        new_cfg.dsp.fft_size,
                        new_cfg.dsp.a_weighting,
                    );
                    self.waterfall_history.clear();
                    self.waterfall_acc = 0.0;
                }

                let preferred = if new_cfg.general.theme != old_theme_name {
                    Some(new_cfg.general.theme.as_str())
                } else {
                    Some(current_theme_name.as_str())
                };
                let (engine, theme_notice) = ThemeEngine::build(&new_cfg, preferred);
                self.themes = engine;
                if let Some(n) = theme_notice {
                    notes.push(n);
                }

                if new_cfg.general.mode != old_mode {
                    self.mode = new_cfg.general.mode;
                    self.waterfall_history.clear();
                    self.waterfall_acc = 0.0;
                }

                self.cfg = new_cfg;
                if self.paused {
                    // stay paused; nothing else to preserve
                }
                self.bump_hud();
                if notes.is_empty() {
                    self.set_status("config reloaded", 1.8);
                } else {
                    self.set_status(format!("config reloaded - {}", notes.join("; ")), 5.5);
                }
            }
            Err(err) => {
                self.set_status(format!("config error: {err:#}"), 5.5);
            }
        }
    }

    fn tick(&mut self) {
        let now = Instant::now();
        let dt = (now - self.last_tick).as_secs_f32().clamp(0.0005, 0.25);
        self.last_tick = now;

        // Measured render rate for the HUD.
        self.fps_frames += 1;
        let elapsed = self.fps_timer.elapsed().as_secs_f32();
        if elapsed >= 0.4 {
            self.measured_fps = self.fps_frames as f32 / elapsed;
            self.fps_frames = 0;
            self.fps_timer = Instant::now();
        }

        if self.paused {
            // Drain incoming audio so unpausing resumes live without a backlog.
            loop {
                self.drain_scratch.clear();
                let n = self.capture.ring.pop_into(&mut self.drain_scratch, 32768);
                if n < 32768 {
                    break;
                }
            }
            return;
        }

        let band_count = self.current_band_count();
        let new_samples = self.analyzer.ingest(&self.capture.ring, 32768);
        self.analyzer.process(dt, band_count, &self.cfg.dsp, new_samples);

        if self.mode == Mode::Waterfall {
            let dots_w = self.width * 2;
            if dots_w != self.waterfall_dots_w {
                self.waterfall_dots_w = dots_w;
                self.waterfall_history.clear();
                self.waterfall_acc = 0.0;
            }
            self.waterfall_acc += dt * self.cfg.visual.waterfall_speed;
            let max_rows = (self.height * 4).max(1);
            let mut pushed = 0;
            while self.waterfall_acc >= 1.0 && pushed < 4 {
                self.waterfall_acc -= 1.0;
                if dots_w > 0 {
                    self.waterfall_history.push_back(self.analyzer.bands().to_vec());
                    while self.waterfall_history.len() > max_rows {
                        self.waterfall_history.pop_front();
                    }
                }
                pushed += 1;
            }
            if self.waterfall_acc > 4.0 {
                self.waterfall_acc = 4.0;
            }
        }
    }

    fn render(&mut self, screen: &mut ScreenBuffer, now: Instant) {
        screen.clear();
        if screen.width == 0 || screen.height == 0 {
            return;
        }
        {
            let cfg = &self.cfg;
            let grad = &cfg.gradient;
            let theme = self.themes.current();
            match self.mode {
                Mode::Bars => {
                    modes::draw_bars(screen, theme, grad, cfg, self.analyzer.bands())
                }
                Mode::Mirror => {
                    modes::draw_mirror(screen, theme, grad, cfg, self.analyzer.bands())
                }
                Mode::Braille => {
                    modes::draw_braille(screen, theme, grad, cfg, &mut self.analyzer)
                }
                Mode::Radial => modes::draw_radial(screen, theme, grad, self.analyzer.bands()),
                Mode::Waterfall => {
                    modes::draw_waterfall(screen, theme, grad, &self.waterfall_history)
                }
            }
        }
        self.draw_overlays(screen, now);
    }

    fn draw_overlays(&self, screen: &mut ScreenBuffer, now: Instant) {
        let theme = self.themes.current();
        let cfg = &self.cfg;
        let hud_visible = cfg.general.hud && (self.paused || now < self.hud_until);
        if hud_visible && screen.height > 0 {
            draw_hud(
                screen,
                theme,
                cfg,
                self.mode,
                self.themes.current_name(),
                self.capture.backend,
                self.measured_fps,
                self.paused,
                now,
                self.hud_until,
            );
        }
        if let Some((text, until)) = &self.status {
            if now < *until && screen.height > 0 {
                draw_status(screen, theme, (screen.height - 1) as i32, text);
            }
        }
        if self.show_help {
            draw_help(screen, theme);
        }
    }
}

fn audio_settings_differ(a: &crate::config::AudioConfig, b: &crate::config::AudioConfig) -> bool {
    a.backend != b.backend
        || a.source != b.source
        || a.fifo_path != b.fifo_path
        || a.sample_rate != b.sample_rate
        || a.channels != b.channels
        || a.sample_format != b.sample_format
        || a.buffer_ms != b.buffer_ms
}

// ---------------------------------------------------------------------------
// HUD, status toast and help overlay
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn draw_hud(
    screen: &mut ScreenBuffer,
    theme: &Theme,
    cfg: &Config,
    mode: Mode,
    theme_name: &str,
    backend: &str,
    fps: f32,
    paused: bool,
    now: Instant,
    hud_until: Instant,
) {
    if screen.width == 0 || screen.height == 0 {
        return;
    }
    let alpha = if paused {
        1.0
    } else {
        let rem = hud_until.saturating_duration_since(now).as_secs_f32();
        (rem / HUD_FADE_SECS).clamp(0.0, 1.0)
    };
    if alpha <= 0.01 {
        return;
    }

    let bg = theme.dark_bg();
    let brand = theme.accent();
    let bright = Rgb::new(226, 230, 240);
    let muted = theme.muted_fg();

    let mut segs: Vec<(String, Rgb, u8)> = Vec::with_capacity(20);
    segs.push((" sawari ".to_string(), brand, ATTR_BOLD));
    segs.push(("│ ".to_string(), muted, 0));
    segs.push((mode.name().to_string(), bright, ATTR_BOLD));
    segs.push((" · ".to_string(), muted, 0));
    segs.push((theme_name.to_string(), theme.sample(0.72), 0));
    segs.push((" · ".to_string(), muted, 0));
    segs.push((backend.to_string(), bright, 0));
    segs.push((" · ".to_string(), muted, 0));
    segs.push((format!("{fps:.0}fps"), bright, 0));
    segs.push((" · ".to_string(), muted, 0));
    segs.push((format!("gain {:.2}", cfg.dsp.sensitivity), bright, 0));
    segs.push((" · ".to_string(), muted, 0));
    segs.push((
        format!("g{:.2} s{:.2}", cfg.dsp.gravity, cfg.dsp.smoothing),
        bright,
        0,
    ));
    if paused {
        segs.push((" · ".to_string(), muted, 0));
        segs.push(("PAUSED".to_string(), Rgb::new(255, 176, 84), ATTR_BOLD));
    }
    segs.push((" ".to_string(), muted, 0));

    if alpha < 1.0 {
        for (_, fg, attrs) in segs.iter_mut() {
            *fg = bg.lerp(*fg, alpha);
            *attrs &= !ATTR_BOLD;
        }
    }

    let x0 = if screen.width > 4 { 1usize } else { 0 };
    let max_w = screen.width.saturating_sub(x0 * 2);
    if max_w == 0 {
        return;
    }
    let mut total = 0usize;
    for (text, _, _) in &segs {
        if total >= max_w {
            break;
        }
        let remaining = max_w - total;
        total += text.chars().count().min(remaining);
    }
    if total == 0 {
        return;
    }
    screen.fill_rect(x0 as i32, 0, total, 1, bg);
    let mut x = x0 as i32;
    let end_x = (x0 + total) as i32;
    'outer: for (text, fg, attrs) in &segs {
        for ch in text.chars() {
            if x >= end_x || x as usize >= screen.width {
                break 'outer;
            }
            screen.put_bg(x, 0, ch, *fg, Some(bg), *attrs);
            x += 1;
        }
    }
}

fn draw_status(screen: &mut ScreenBuffer, theme: &Theme, y: i32, text: &str) {
    if y < 0 || screen.width == 0 {
        return;
    }
    let bg = theme.dark_bg();
    let fg = Rgb::new(255, 205, 130);
    let x0 = if screen.width > 4 { 1usize } else { 0 };
    let max_w = screen.width.saturating_sub(x0 * 2);
    if max_w == 0 {
        return;
    }
    let content = format!(" {} ", text.replace(['\n', '\r'], " "));
    let chars: Vec<char> = content.chars().take(max_w).collect();
    let w = chars.len();
    screen.fill_rect(x0 as i32, y, w, 1, bg);
    for (i, ch) in chars.into_iter().enumerate() {
        screen.put_bg(x0 as i32 + i as i32, y, ch, fg, Some(bg), 0);
    }
}

fn draw_help(screen: &mut ScreenBuffer, theme: &Theme) {
    if screen.width < 24 || screen.height < 6 {
        return;
    }
    let entries: [(&str, &str); 10] = [
        ("m / Tab", "switch visual mode"),
        ("Shift+Tab", "switch visual mode backward"),
        ("t / T", "cycle theme forward / backward"),
        ("+ / -", "adjust sensitivity / gain"),
        ("Up / Down", "physics: snappier / floatier"),
        ("p", "pause / freeze frame"),
        ("h", "toggle HUD"),
        ("r", "reload config file"),
        ("? / F1", "toggle this help"),
        ("q / Esc", "quit"),
    ];
    let title = " Sawari - controls ";
    let key_w = entries.iter().map(|e| e.0.len()).max().unwrap_or(8);
    let desc_w = entries.iter().map(|e| e.1.len()).max().unwrap_or(20);
    let content_w = (key_w + 2 + desc_w).max(title.chars().count());
    let box_w = (content_w + 5).min(screen.width).max(24.min(screen.width));
    let max_entries = screen.height.saturating_sub(3).min(entries.len());
    if max_entries == 0 {
        return;
    }
    let shown = &entries[..max_entries];
    let box_h = shown.len() + 3;
    let x0 = ((screen.width - box_w) / 2) as i32;
    let y0 = ((screen.height - box_h) / 2) as i32;

    let bg = theme.dark_bg();
    let border = theme.accent();
    let key_fg = theme.sample(0.75);
    let desc_fg = Rgb::new(214, 218, 228);
    let title_fg = theme.accent();
    let inner_x = x0 + 2;
    let inner_w = box_w.saturating_sub(4);

    screen.fill_rect(x0, y0, box_w, box_h, bg);
    for i in 0..box_w {
        let ci = i as i32;
        let (top_ch, bot_ch) = if i == 0 {
            ('╭', '╰')
        } else if i == box_w - 1 {
            ('╮', '╯')
        } else {
            ('─', '─')
        };
        screen.put_bg(x0 + ci, y0, top_ch, border, Some(bg), 0);
        screen.put_bg(
            x0 + ci,
            y0 + box_h as i32 - 1,
            bot_ch,
            border,
            Some(bg),
            0,
        );
    }
    for row in 1..box_h - 1 {
        screen.put_bg(x0, y0 + row as i32, '│', border, Some(bg), 0);
        screen.put_bg(
            x0 + box_w as i32 - 1,
            y0 + row as i32,
            '│',
            border,
            Some(bg),
            0,
        );
    }
    screen.put_str_bg(
        inner_x,
        y0 + 1,
        title,
        title_fg,
        Some(bg),
        ATTR_BOLD,
        inner_w,
    );

    for (idx, (key, desc)) in shown.iter().enumerate() {
        let y = y0 + 2 + idx as i32;
        let mut x = inner_x;
        let kchars: Vec<char> = key.chars().take(key_w).collect();
        for ch in &kchars {
            screen.put_bg(x, y, *ch, key_fg, Some(bg), ATTR_BOLD);
            x += 1;
        }
        for _ in 0..(key_w - kchars.len()) {
            screen.put_bg(x, y, ' ', desc_fg, Some(bg), 0);
            x += 1;
        }
        for _ in 0..2 {
            screen.put_bg(x, y, ' ', desc_fg, Some(bg), 0);
            x += 1;
        }
        let used = key_w + 2;
        let desc_max = inner_w.saturating_sub(used);
        screen.put_str_bg(x, y, desc, desc_fg, Some(bg), 0, desc_max);
    }
}

// ---------------------------------------------------------------------------
// Event loop
// ---------------------------------------------------------------------------

fn process_events(
    app: &mut App,
    screen: &mut ScreenBuffer,
    term: &mut TerminalSession,
) -> Result<()> {
    while event::poll(Duration::ZERO)? {
        let ev = event::read()?;
        match ev {
            Event::Key(key) => app.handle_key(key)?,
            Event::Resize(cols, rows) => {
                let w = (cols as usize).max(1);
                let h = (rows as usize).max(1);
                app.resize(w, h);
                screen.resize(w, h);
                term.mark_resized();
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn run(cfg: Config, config_path: PathBuf, cli: Cli, created: bool) -> Result<()> {
    let truecolor = detect_truecolor();
    let capture = audio::start(&cfg.audio).context("starting audio capture")?;
    let analyzer = SpectrumAnalyzer::new(
        cfg.audio.sample_rate,
        cfg.dsp.fft_size,
        cfg.dsp.a_weighting,
    );
    let (themes, theme_notice) = ThemeEngine::build(&cfg, None);
    let mut startup_notice = theme_notice;
    let watcher = match ConfigWatcher::new(&config_path) {
        Ok(w) => Some(w),
        Err(err) => {
            let msg = format!("config hot-reload disabled: {err}");
            startup_notice = Some(match startup_notice {
                Some(n) => format!("{n}; {msg}"),
                None => msg,
            });
            None
        }
    };

    let term_flag = Arc::new(AtomicBool::new(false));
    for sig in [
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGHUP,
    ] {
        let _ = signal_hook::flag::register(sig, Arc::clone(&term_flag));
    }

    // Ensure the terminal is restored if the program panics (release builds abort).
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        emergency_restore();
        prev_hook(info);
    }));

    let mut term = TerminalSession::enter(truecolor)?;
    let (cols, rows) = terminal::size().unwrap_or((80, 24));
    let width = (cols as usize).max(1);
    let height = (rows as usize).max(1);
    let mut screen = ScreenBuffer::new(width, height);
    let mut app = App::new(
        cfg,
        cli,
        config_path,
        watcher,
        capture,
        analyzer,
        themes,
        startup_notice,
        created,
    );
    app.resize(width, height);

    let result = (|| -> Result<()> {
        loop {
            process_events(&mut app, &mut screen, &mut term)?;
            if app.quit || term_flag.load(Ordering::Relaxed) {
                break;
            }

            let reload = app
                .watcher
                .as_ref()
                .map(|w| w.poll_changed())
                .unwrap_or(false);
            if reload {
                app.reload_config();
            }

            let frame_start = Instant::now();
            app.tick();
            app.render(&mut screen, Instant::now());
            term.present(&screen)?;

            let frame_dur = Duration::from_secs_f64(1.0 / app.cfg.general.fps.max(1) as f64);
            loop {
                let elapsed = frame_start.elapsed();
                if elapsed >= frame_dur {
                    break;
                }
                let remaining = frame_dur - elapsed;
                if event::poll(remaining)? {
                    process_events(&mut app, &mut screen, &mut term)?;
                    if app.quit || term_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    // Redraw promptly after input for snappy feedback.
                    break;
                }
            }
            if app.quit || term_flag.load(Ordering::Relaxed) {
                break;
            }
        }
        Ok(())
    })();

    drop(term);
    result
}
