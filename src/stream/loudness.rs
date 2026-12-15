use std::sync::{Arc, Weak, mpsc};
use std::time::Duration;

use rodio::Source;

use super::{Shared, TrackDecoder};
use crate::audio::{AudioCmd, AudioHandle};

const CHUNK: usize = 8192;
const POOL: usize = 8;
const PREVIEW_SECS: u64 = 12;
const MAX_ANALYSIS_SECS: u64 = 60;

#[derive(Clone, Copy, Debug)]
pub(super) struct Measurement {
    pub(super) lufs: f32,
    pub(super) peak: f32,
}

impl Measurement {
    fn valid(self) -> bool {
        self.lufs.is_finite() && (-70.0..=20.0).contains(&self.lufs)
            && self.peak.is_finite() && self.peak > 0.0 && self.peak <= 16.0
    }
}

#[derive(Clone, Copy, Default)]
struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
    z: [f64; 2],
}

impl Biquad {
    fn shelf(rate: f64) -> Self {
        let k = (std::f64::consts::PI * 1681.974450955533 / rate).tan();
        let q = 0.7071752369554196;
        let vh = 10f64.powf(3.999843853973347 / 20.0);
        let vb = vh.powf(0.4996667741545416);
        let a0 = 1.0 + k / q + k * k;
        Self {
            b: [(vh + vb * k / q + k * k) / a0, 2.0 * (k * k - vh) / a0, (vh - vb * k / q + k * k) / a0],
            a: [2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0],
            z: [0.0; 2],
        }
    }

    fn highpass(rate: f64) -> Self {
        let k = (std::f64::consts::PI * 38.13547087602444 / rate).tan();
        let q = 0.5003270373238773;
        let a0 = 1.0 + k / q + k * k;
        Self {
            b: [1.0, -2.0, 1.0],
            a: [2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0],
            z: [0.0; 2],
        }
    }

    fn process(&mut self, x: f64) -> f64 {
        let y = self.b[0] * x + self.z[0];
        self.z[0] = self.b[1] * x - self.a[0] * y + self.z[1];
        self.z[1] = self.b[2] * x - self.a[1] * y;
        y
    }
}

struct Meter {
    channels: usize,
    rate: u32,
    filters: [(Biquad, Biquad); 2],
    samples: u64,
    hop_samples: u64,
    hop_energy: f64,
    hops: [f64; 4],
    hop_index: usize,
    blocks: Vec<f64>,
    peak: f32,
    bad: bool,
}

impl Meter {
    fn new(rate: u32, channels: usize) -> Option<Self> {
        if !(16_000..=384_000).contains(&rate) || !matches!(channels, 1 | 2) {
            return None;
        }
        Some(Self {
            channels, rate,
            filters: [(Biquad::shelf(rate as f64), Biquad::highpass(rate as f64)); 2],
            samples: 0, hop_samples: (rate as u64 / 10) * channels as u64,
            hop_energy: 0.0, hops: [0.0; 4], hop_index: 0, blocks: Vec::new(), peak: 0.0, bad: false,
        })
    }

    fn push(&mut self, samples: &[f32]) {
        for &sample in samples {
            if !sample.is_finite() || sample.abs() > 16.0 {
                self.bad = true;
                return;
            }
            let ch = (self.samples % self.channels as u64) as usize;
            self.peak = self.peak.max(sample.abs());
            let (shelf, highpass) = &mut self.filters[ch];
            let x = highpass.process(shelf.process(sample as f64));
            self.hop_energy += x * x;
            self.samples += 1;
            if self.samples % self.hop_samples == 0 {
                self.hops[self.hop_index % 4] = self.hop_energy * self.channels as f64 / self.hop_samples as f64;
                self.hop_index += 1;
                self.hop_energy = 0.0;
                if self.hop_index >= 4 {
                    self.blocks.push(self.hops.iter().sum::<f64>() / 4.0);
                }
            }
        }
    }

    fn result(&self) -> Option<Measurement> {
        if self.bad || self.blocks.is_empty() { return None; }
        let absolute = 10f64.powf((-70.0 + 0.691) / 10.0);
        let average = |threshold: f64| {
            let (sum, count) = self.blocks.iter().filter(|&&e| e >= threshold)
                .fold((0.0, 0usize), |(sum, count), e| (sum + e, count + 1));
            (count > 0).then(|| sum / count as f64)
        };
        let relative = average(absolute)? / 10.0;
        let energy = average(absolute.max(relative))?;
        let result = Measurement { lufs: (-0.691 + 10.0 * energy.log10()) as f32, peak: self.peak };
        result.valid().then_some(result)
    }

    fn duration_ms(&self) -> u64 {
        self.samples * 1000 / (self.rate as u64 * self.channels as u64)
    }
}

struct Tap {
    send: mpsc::SyncSender<Vec<f32>>,
    recycled: mpsc::Receiver<Vec<f32>>,
    buffer: Vec<f32>,
}

impl Tap {
    fn new(shared: &Arc<Shared>, rate: u32, channels: usize, audio: AudioHandle) -> Option<Self> {
        let mut meter = Meter::new(rate, channels)?;
        let (send, recv) = mpsc::sync_channel::<Vec<f32>>(POOL + 1);
        let (recycle, recycled) = mpsc::sync_channel(POOL);
        for _ in 1..POOL { recycle.try_send(Vec::with_capacity(CHUNK)).ok()?; }
        let weak = Arc::downgrade(shared);
        std::thread::Builder::new().name("addon-loudness".into()).spawn(move || {
            let mut next_preview_ms = PREVIEW_SECS * 1000;
            while let Ok(mut samples) = recv.recv() {
                if !audio.loudness_analysis_enabled() { return; }
                meter.push(&samples);
                samples.clear();
                let _ = recycle.try_send(samples);
                if meter.bad { return; }
                if meter.duration_ms() >= next_preview_ms {
                    if let Some(result) = meter.result() {
                        publish_preview(&weak, result, &audio);
                        return;
                    }
                    next_preview_ms = meter.duration_ms() + 2_000;
                }
                if meter.duration_ms() >= MAX_ANALYSIS_SECS * 1000 { return; }
            }
        }).ok()?;
        Some(Self { send, recycled, buffer: Vec::with_capacity(CHUNK) })
    }

    fn push(&mut self, sample: f32) -> bool {
        self.buffer.push(sample);
        if self.buffer.len() < CHUNK { return true; }
        let Ok(mut next) = self.recycled.try_recv() else { return false; };
        next.clear();
        self.send.try_send(std::mem::replace(&mut self.buffer, next)).is_ok()
    }

    fn finish(mut self) {
        if !self.buffer.is_empty() {
            let _ = self.send.try_send(std::mem::take(&mut self.buffer));
        }
    }
}

fn conservative_measurement(loudness_db: Option<f32>, result: Measurement) -> Measurement {
    let estimated = loudness_db.filter(|v| v.is_finite()).unwrap_or(0.0).max(0.0);
    let correction = (result.lufs + 14.0).max(estimated);
    Measurement { lufs: correction - 14.0, peak: 1.0 }
}

fn publish_preview(shared: &Weak<Shared>, result: Measurement, audio: &AudioHandle) {
    let Some(shared) = shared.upgrade() else { return; };
    let estimate = conservative_measurement(shared.loudness_db, result);
    let correction = estimate.lufs + 14.0;
    if shared.measured_loudness.set(estimate).is_ok() {
        log::info!("audio: addon loudness preview {:.2} LUFS, applied estimate {:.2} dB above target", result.lufs, correction);
        audio.send(AudioCmd::Refresh);
    }
}

pub(crate) struct MeasuredDecoder {
    pub(super) inner: TrackDecoder,
    tap: Option<Tap>,
    rate: u32,
    channels: usize,
}

impl MeasuredDecoder {
    pub(super) fn wrap(inner: TrackDecoder, shared: &Arc<Shared>, audio: AudioHandle) -> TrackDecoder {
        if shared.info.is_none() || shared.replay_gain.get().is_some_and(Option::is_some) || shared.measured_loudness.get().is_some() {
            return inner;
        }
        let rate = inner.sample_rate().get();
        let channels = inner.channels().get() as usize;
        if Meter::new(rate, channels).is_none() { return inner; }
        if !audio.loudness_analysis_enabled() { return inner; }
        let Some(tap) = Tap::new(shared, rate, channels, audio) else { return inner; };
        TrackDecoder::Measured(Box::new(Self { inner, tap: Some(tap), rate, channels }))
    }

    pub(super) fn next(&mut self) -> Option<f32> {
        let sample = self.inner.next();
        if let Some(value) = sample {
            if let Some(tap) = self.tap.as_mut() {
                if tap.buffer.is_empty() && (self.inner.sample_rate().get() != self.rate || self.inner.channels().get() as usize != self.channels) {
                    self.tap = None;
                } else if !tap.push(value) {
                    self.tap = None;
                }
            }
        } else if let Some(tap) = self.tap.take() {
            tap.finish();
        }
        sample
    }

    pub(super) fn seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        self.tap = None;
        self.inner.try_seek(pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loudness_reference_sine_at_multiple_rates() {
        for rate in [44_100, 48_000, 96_000, 192_000] {
            let mut meter = Meter::new(rate, 1).unwrap();
            let samples: Vec<_> = (0..rate * 2).map(|i| (std::f64::consts::TAU * 997.0 * i as f64 / rate as f64).sin() as f32 * 0.1).collect();
            for chunk in samples.chunks(8192) { meter.push(chunk); }
            let result = meter.result().unwrap();
            assert!((result.lufs + 23.0).abs() < 0.15, "{} Hz: {}", rate, result.lufs);
            assert!((result.peak - 0.1).abs() < 0.0001);
        }
    }

    #[test]
    fn loudness_stereo_and_silence_gate() {
        let rate = 48_000;
        let mut meter = Meter::new(rate, 2).unwrap();
        let samples: Vec<_> = (0..rate * 2).flat_map(|i| {
            let x = (std::f64::consts::TAU * 997.0 * i as f64 / rate as f64).sin() as f32 * 0.1;
            [x, x]
        }).collect();
        meter.push(&samples);
        let before = meter.result().unwrap().lufs;
        assert!((before + 20.0).abs() < 0.15);
        meter.push(&vec![0.0; rate as usize * 8]);
        assert!((meter.result().unwrap().lufs - before).abs() < 0.5);
        assert!(Meter::new(rate, 6).is_none());
        let mut silent = Meter::new(rate, 1).unwrap();
        silent.push(&vec![0.0; rate as usize]);
        assert!(silent.result().is_none());
    }

    #[test]
    fn loudness_preview_never_increases_gain() {
        let quiet = Measurement { lufs: -25.0, peak: 0.5 };
        let loud = Measurement { lufs: -8.0, peak: 0.95 };
        assert_eq!(conservative_measurement(None, quiet).lufs, -14.0);
        assert_eq!(conservative_measurement(Some(5.0), quiet).lufs, -9.0);
        assert_eq!(conservative_measurement(Some(-3.0), quiet).lufs, -14.0);
        assert_eq!(conservative_measurement(Some(2.0), loud).lufs, -8.0);
        assert_eq!(conservative_measurement(None, loud).peak, 1.0);
    }
}
