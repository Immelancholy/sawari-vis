//! DSP pipeline: Hann-windowed FFT, A-weighted log-spaced frequency bands,
//! automatic gain control, temporal smoothing and gravity/falloff physics.

use std::f32::consts::PI;
use std::sync::Arc;

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

use crate::audio::RingBuffer;
use crate::config::DspConfig;

/// Size of the oscilloscope ring buffer (samples).
const WAVE_CAPACITY: usize = 8192;

pub struct SpectrumAnalyzer {
    sample_rate: f32,
    fft_size: usize,
    fft: Arc<dyn Fft<f32>>,
    window: Vec<f32>,
    window_scale: f32,

    // Chronological sample history used for FFT frames.
    history: Vec<f32>,
    history_pos: usize,
    history_filled: usize,

    // Oscilloscope waveform ring.
    wave_ring: Vec<f32>,
    wave_pos: usize,
    wave_filled: usize,
    wave_out: Vec<f32>,
    wave_peak_env: f32,
    pub wave_gain: f32,

    // Scratch buffers.
    incoming: Vec<f32>,
    work: Vec<Complex<f32>>,
    fft_scratch: Vec<Complex<f32>>,
    bin_power: Vec<f32>,
    a_weights: Vec<f32>,
    a_weighting_enabled: bool,

    // Log band layout cache.
    band_count: usize,
    band_ranges: Vec<(usize, usize)>,
    layout_key: Option<(usize, usize, u32, u32)>,

    // Per-band state.
    pub raw: Vec<f32>,
    target: Vec<f32>,
    smooth: Vec<f32>,
    pub bars: Vec<f32>,
    pub peaks: Vec<f32>,

    // AGC state.
    agc_level: f32,
    pub agc_gain: f32,
    stale_time: f32,
}

impl SpectrumAnalyzer {
    pub fn new(sample_rate: u32, fft_size: usize, a_weighting: bool) -> Self {
        let rate = sample_rate.max(1000) as f32;
        let fft_size = fft_size.max(64).next_power_of_two();
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(fft_size);

        let window: Vec<f32> = (0..fft_size)
            .map(|i| 0.5 * (1.0 - (2.0 * PI * i as f32 / fft_size as f32).cos()))
            .collect();
        let window_sum: f32 = window.iter().sum();
        // Window-normalized amplitude scale: a full-scale sine yields ~1.0.
        let window_scale = if window_sum > 0.0 { 2.0 / window_sum } else { 0.0 };

        let scratch_len = fft.get_inplace_scratch_len();
        let n_bins = fft_size / 2 + 1;
        let a_weights = (0..n_bins)
            .map(|k| {
                let freq = k as f32 * rate / fft_size as f32;
                a_weight_amplitude(freq)
            })
            .collect();

        let mut analyzer = Self {
            sample_rate: rate,
            fft_size,
            fft,
            window,
            window_scale,
            history: vec![0.0; fft_size],
            history_pos: 0,
            history_filled: 0,
            wave_ring: vec![0.0; WAVE_CAPACITY],
            wave_pos: 0,
            wave_filled: 0,
            wave_out: Vec::with_capacity(WAVE_CAPACITY),
            wave_peak_env: 0.0,
            wave_gain: 1.0,
            incoming: Vec::with_capacity(16384),
            work: vec![Complex::new(0.0, 0.0); fft_size],
            fft_scratch: vec![Complex::new(0.0, 0.0); scratch_len],
            bin_power: vec![0.0; n_bins],
            a_weights,
            a_weighting_enabled: a_weighting,
            band_count: 0,
            band_ranges: Vec::new(),
            layout_key: None,
            raw: Vec::new(),
            target: Vec::new(),
            smooth: Vec::new(),
            bars: Vec::new(),
            peaks: Vec::new(),
            agc_level: 0.0,
            agc_gain: 1.0,
            stale_time: 0.0,
        };
        analyzer.reset_band_state(0);
        analyzer
    }

    /// Drain up to `max_samples` from the audio ring into the analysis history.
    pub fn ingest(&mut self, ring: &RingBuffer, max_samples: usize) -> usize {
        self.incoming.clear();
        let n = ring.pop_into(&mut self.incoming, max_samples);
        if n == 0 {
            return 0;
        }
        for idx in 0..self.incoming.len() {
            let sample = self.incoming[idx];
            self.push_history(sample);
            self.wave_ring[self.wave_pos] = sample;
            self.wave_pos = (self.wave_pos + 1) % WAVE_CAPACITY;
            if self.wave_filled < WAVE_CAPACITY {
                self.wave_filled += 1;
            }
        }
        n
    }

    #[inline]
    fn push_history(&mut self, sample: f32) {
        self.history[self.history_pos] = sample;
        self.history_pos = (self.history_pos + 1) % self.fft_size;
        if self.history_filled < self.fft_size {
            self.history_filled += 1;
        }
    }

    fn reset_band_state(&mut self, band_count: usize) {
        self.band_count = band_count;
        self.raw = vec![0.0; band_count];
        self.target = vec![0.0; band_count];
        self.smooth = vec![0.0; band_count];
        self.bars = vec![0.0; band_count];
        self.peaks = vec![0.0; band_count];
    }

    fn update_band_layout(&mut self, band_count: usize, cfg: &DspConfig) {
        let key = (
            band_count,
            self.fft_size,
            cfg.min_freq.to_bits(),
            cfg.max_freq.to_bits(),
        );
        if self.layout_key == Some(key) && self.band_count == band_count {
            return;
        }
        if self.band_count != band_count {
            self.reset_band_state(band_count);
        }
        self.layout_key = Some(key);
        self.band_ranges.clear();
        self.band_ranges.reserve(band_count);

        let max_bin = self.fft_size / 2;
        // Bands above Nyquist would all collapse onto the last bin and render as a
        // flat run of identical bars, so cap the range at half the sample rate.
        let nyquist = self.sample_rate / 2.0;
        let min_f = cfg.min_freq.max(1.0).min(nyquist / 2.0);
        let max_f = cfg.max_freq.min(nyquist).max(min_f * 2.0);
        let ratio = max_f / min_f;
        for i in 0..band_count {
            let f0 = min_f * ratio.powf(i as f32 / band_count as f32);
            let f1 = min_f * ratio.powf((i + 1) as f32 / band_count as f32);
            let lo = ((f0 * self.fft_size as f32 / self.sample_rate).round() as usize).clamp(1, max_bin);
            let hi = ((f1 * self.fft_size as f32 / self.sample_rate).round() as usize).clamp(lo, max_bin);
            self.band_ranges.push((lo, hi));
        }
    }

    /// Run one analysis frame.
    ///
    /// * `dt` — seconds since the previous frame (for frame-rate independent physics)
    /// * `band_count` — number of log-spaced bands to produce
    /// * `cfg` — current DSP settings (supports live reload)
    /// * `new_samples` — number of samples ingested this frame
    pub fn process(&mut self, dt: f32, band_count: usize, cfg: &DspConfig, new_samples: usize) {
        let dt = dt.clamp(0.001, 0.25);
        let band_count = band_count.max(1);
        self.update_band_layout(band_count, cfg);

        if self.a_weighting_enabled != cfg.a_weighting {
            self.a_weighting_enabled = cfg.a_weighting;
        }

        // If no samples arrive (e.g. FIFO with no writer), flush the FFT window with
        // silence so bars decay naturally instead of freezing on the last frame.
        if new_samples == 0 {
            self.stale_time += dt;
            if self.stale_time > 0.1 {
                let zeros = ((dt * self.sample_rate) as usize).clamp(1, self.fft_size);
                for _ in 0..zeros {
                    self.push_history(0.0);
                    self.wave_ring[self.wave_pos] = 0.0;
                    self.wave_pos = (self.wave_pos + 1) % WAVE_CAPACITY;
                    if self.wave_filled < WAVE_CAPACITY {
                        self.wave_filled += 1;
                    }
                }
            }
        } else {
            self.stale_time = 0.0;
        }

        // ---- Windowed FFT ----
        self.work.fill(Complex::new(0.0, 0.0));
        let filled = self.history_filled.min(self.fft_size);
        let start_in_history = (self.history_pos + self.fft_size - filled) % self.fft_size;
        let offset = self.fft_size - filled;
        for i in 0..filled {
            let sample = self.history[(start_in_history + i) % self.fft_size];
            let w = self.window[offset + i];
            self.work[offset + i] = Complex::new(sample * w, 0.0);
        }
        let fft = Arc::clone(&self.fft);
        fft.process_with_scratch(&mut self.work, &mut self.fft_scratch);

        // ---- Per-bin power with window normalization and A-weighting ----
        let scale_sq = self.window_scale * self.window_scale;
        let n_bins = self.fft_size / 2 + 1;
        for k in 0..n_bins {
            let c = self.work[k];
            let mut p = (c.re * c.re + c.im * c.im) * scale_sq;
            if cfg.a_weighting {
                let aw = self.a_weights[k];
                p *= aw * aw;
            }
            self.bin_power[k] = p;
        }

        // ---- Log-spaced band aggregation ----
        // Hann window energy is spread over ~1.5 bins; dividing by that constant
        // gives a full-scale sine an amplitude of ~1.0 in its band.
        const HANN_ENBW: f32 = 1.5;
        for (i, &(lo, hi)) in self.band_ranges.iter().enumerate() {
            let mut sum = 0.0f32;
            for k in lo..=hi {
                sum += self.bin_power[k];
            }
            let amp = (sum / HANN_ENBW).max(0.0).sqrt();
            self.raw[i] = amp;
        }

        // ---- Automatic gain control ----
        let raw_peak = self.raw.iter().copied().fold(0.0f32, f32::max);
        if cfg.agc {
            let attack = 1.0 - (-dt / 0.06).exp();
            let release = 1.0 - (-dt / 1.1).exp();
            let coef = if raw_peak > self.agc_level { attack } else { release };
            self.agc_level += (raw_peak - self.agc_level) * coef;

            let gate = 10.0f32.powf((cfg.noise_floor_db - 6.0) / 20.0);
            let target_lin = 10.0f32.powf(
                (cfg.noise_floor_db + cfg.agc_target * (cfg.ceiling_db - cfg.noise_floor_db)) / 20.0,
            );
            let target_gain = if self.agc_level < gate {
                // Silence: relax toward unity slowly instead of amplifying noise.
                1.0
            } else {
                (target_lin / self.agc_level).clamp(0.25, 24.0)
            };
            let gain_coef = if target_gain < self.agc_gain {
                1.0 - (-dt / 0.12).exp() // quickly turn down when loud
            } else {
                1.0 - (-dt / 0.55).exp() // gently lift quiet passages
            };
            self.agc_gain += (target_gain - self.agc_gain) * gain_coef;
        } else {
            self.agc_gain = 1.0;
            self.agc_level = raw_peak;
        }

        // ---- dB mapping, smoothing and gravity ----
        let gate = 10.0f32.powf((cfg.noise_floor_db - 6.0) / 20.0);
        let gate_factor = (raw_peak / gate).clamp(0.0, 1.0);
        let gain = self.agc_gain * cfg.sensitivity;
        let range = (cfg.ceiling_db - cfg.noise_floor_db).max(1.0);
        let smooth_alpha = 1.0 - cfg.smoothing.powf(dt * 60.0);
        let attack_alpha = 1.0 - 0.32f32.powf(dt * 60.0);
        let fall_speed = 0.32 + cfg.gravity * 2.5; // normalized height / second
        let peak_fall = 0.18 + cfg.gravity * 0.45;

        for i in 0..band_count {
            let amp = self.raw[i] * gain;
            let db = 20.0 * (amp + 1e-9).log10();
            let norm = ((db - cfg.noise_floor_db) / range).clamp(0.0, 1.0) * gate_factor;

            self.target[i] += (norm - self.target[i]) * smooth_alpha;
            let t = self.target[i];
            let cur = self.bars[i];
            if t >= cur {
                self.bars[i] = cur + (t - cur) * attack_alpha;
            } else {
                self.bars[i] = (cur - fall_speed * dt).max(t);
            }
            // peak-hold caps for a subtle sparkle on top of bars
            if self.bars[i] >= self.peaks[i] {
                self.peaks[i] = self.bars[i];
            } else {
                self.peaks[i] = (self.peaks[i] - peak_fall * dt).max(self.bars[i]);
            }
            self.smooth[i] = self.target[i];
        }

        // ---- Oscilloscope waveform auto-scale ----
        let wave_peak = if self.wave_filled == 0 {
            0.0
        } else {
            let n = self.wave_filled.min(2048);
            let cap = WAVE_CAPACITY;
            let mut peak = 0.0f32;
            for i in 0..n {
                let idx = (self.wave_pos + cap - 1 - i) % cap;
                peak = peak.max(self.wave_ring[idx].abs());
            }
            peak
        };
        let w_attack = 1.0 - (-dt / 0.05).exp();
        let w_release = 1.0 - (-dt / 0.6).exp();
        let w_coef = if wave_peak > self.wave_peak_env { w_attack } else { w_release };
        self.wave_peak_env += (wave_peak - self.wave_peak_env) * w_coef;
        let target_wave_gain = (0.85 / self.wave_peak_env.max(0.0035)).clamp(0.25, 40.0);
        self.wave_gain += (target_wave_gain - self.wave_gain) * (1.0 - (-dt / 0.25).exp());
    }

    /// Chronological snapshot of recent raw waveform samples (oldest first).
    pub fn waveform_snapshot(&mut self) -> &[f32] {
        self.wave_out.clear();
        let n = self.wave_filled.min(WAVE_CAPACITY);
        if n == 0 {
            return &self.wave_out;
        }
        let start = (self.wave_pos + WAVE_CAPACITY - n) % WAVE_CAPACITY;
        for i in 0..n {
            self.wave_out.push(self.wave_ring[(start + i) % WAVE_CAPACITY]);
        }
        &self.wave_out
    }

    pub fn bands(&self) -> &[f32] {
        &self.bars
    }
}

/// A-weighting curve as a linear amplitude multiplier.
///
/// A(f) = 12194^2 f^4 / ((f^2 + 20.6^2) sqrt((f^2 + 107.7^2)(f^2 + 737.9^2)) (f^2 + 12194^2))
/// with the conventional +2 dB normalization so 1 kHz is 0 dB (gain 1.0).
pub fn a_weight_amplitude(freq: f32) -> f32 {
    if freq <= 1.0 {
        return 0.0;
    }
    let f2 = freq * freq;
    let c20 = 20.6f32 * 20.6;
    let c107 = 107.7f32 * 107.7;
    let c737 = 737.9f32 * 737.9;
    let c12194 = 12194.0f32 * 12194.0;
    let numerator = c12194 * f2 * f2;
    let denominator = (f2 + c20) * ((f2 + c107) * (f2 + c737)).sqrt() * (f2 + c12194);
    let ra = numerator / denominator;
    // Convert to dB with the conventional +2 dB normalization (0 dB at 1 kHz).
    10.0f32.powf((20.0 * ra.max(1e-12).log10() + 2.0) / 20.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DspConfig;

    #[test]
    fn ring_buffer_roundtrip() {
        let ring = RingBuffer::new(1024);
        let input: Vec<f32> = (0..500).map(|i| (i as f32 * 0.01).sin()).collect();
        ring.push_slice(&input);
        assert_eq!(ring.len(), 500);
        let mut out = Vec::new();
        let n = ring.pop_into(&mut out, 1000);
        assert_eq!(n, 500);
        assert_eq!(out.len(), 500);
        for (a, b) in out.iter().zip(input.iter()) {
            assert!((a - b).abs() < 1e-6);
        }
        assert_eq!(ring.len(), 0);
    }

    #[test]
    fn a_weighting_is_unity_at_1khz() {
        let g = a_weight_amplitude(1000.0);
        assert!((g - 1.0).abs() < 0.03, "A-weight at 1 kHz = {g}");
        assert!(a_weight_amplitude(30.0) < 0.05);
        assert!(a_weight_amplitude(3000.0) > 1.0);
    }

    #[test]
    fn bands_stay_below_nyquist() {
        // 16 kHz capture with the default 20 kHz max_freq: every band must still map to
        // distinct bins instead of piling up on the Nyquist bin.
        let cfg = DspConfig::default();
        let mut analyzer = SpectrumAnalyzer::new(16_000, 4096, false);
        analyzer.update_band_layout(64, &cfg);
        let max_bin = 4096 / 2;
        let at_nyquist = analyzer
            .band_ranges
            .iter()
            .filter(|&&(lo, _)| lo == max_bin)
            .count();
        assert!(at_nyquist <= 1, "{at_nyquist} bands collapsed onto the Nyquist bin");
    }

    #[test]
    fn detects_sine_frequency_band() {
        let rate = 48_000usize;
        let ring = RingBuffer::new(1 << 16);
        let mut samples = Vec::new();
        for i in 0..(rate / 2) {
            let t = i as f32 / rate as f32;
            samples.push((2.0 * PI * 1000.0 * t).sin() * 0.5);
        }
        ring.push_slice(&samples);
        let mut cfg = DspConfig::default();
        cfg.agc = false;
        cfg.a_weighting = false;
        let bands = 64;
        let mut analyzer = SpectrumAnalyzer::new(rate as u32, 4096, false);
        let n = analyzer.ingest(&ring, 1 << 16);
        assert!(n > 0);
        analyzer.process(1.0 / 60.0, bands, &cfg, n);
        // Let smoothing/physics settle over several frames.
        for _ in 0..30 {
            analyzer.process(1.0 / 60.0, bands, &cfg, 1);
        }
        let peak_band = analyzer
            .bands()
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.partial_cmp(b.1).unwrap())
            .unwrap()
            .0;
        // 64 log bands 20..20000 Hz: 1 kHz lands at band 36.
        assert_eq!(peak_band, 36, "value {}", analyzer.bands()[peak_band]);
        assert!(
            analyzer.bands()[peak_band] > 0.8,
            "band value {}",
            analyzer.bands()[peak_band]
        );
    }
}
