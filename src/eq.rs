//! Graphic equalizer shared by streaming and offline playback.
//!
//! The streaming path wraps librespot's sink, while downloaded files are
//! wrapped with a rodio `Source`. Both use the same [`EqProcessor`], so a
//! preset behaves identically regardless of where the audio comes from.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use librespot_playback::audio_backend::{Sink, SinkResult};
use librespot_playback::convert::Converter;
use librespot_playback::decoder::AudioPacket;
use librespot_playback::{NUM_CHANNELS, SAMPLE_RATE};
use rodio::Source;
use rodio::source::SeekError;
use serde::{Deserialize, Serialize};

/// Number of ISO-style bands. This is also the length of every preset.
pub const BAND_COUNT: usize = 10;

/// Centre frequencies for the bands above, in ascending order, with labels
/// short enough to fit in the settings overlay.
pub const BANDS: [(u32, &str); BAND_COUNT] = [
    (31, "31 Hz"),
    (62, "62 Hz"),
    (125, "125 Hz"),
    (250, "250 Hz"),
    (500, "500 Hz"),
    (1_000, "1 kHz"),
    (2_000, "2 kHz"),
    (4_000, "4 kHz"),
    (8_000, "8 kHz"),
    (16_000, "16 kHz"),
];

/// Boost/cut range in dB. Larger values quickly eat the headroom of 16-bit
/// Spotify source material, so keep the UI in a useful range.
pub const MIN_GAIN_DB: f32 = -12.0;
pub const MAX_GAIN_DB: f32 = 12.0;

/// Roughly one octave of bandwidth per band, matching the ISO spacing above.
const BAND_Q: f32 = 1.41;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum EqPreset {
    #[default]
    Flat,
    BassBoost,
    TrebleBoost,
    Vocal,
    Rock,
    Pop,
    Jazz,
    Classical,
    Electronic,
    /// Set automatically after a band is adjusted by hand.
    Custom,
}

impl EqPreset {
    /// Presets shown in the settings overlay. `Custom` is not cycled through:
    /// it only describes manually adjusted bands.
    pub const SELECTABLE: [Self; 9] = [
        Self::Flat,
        Self::BassBoost,
        Self::TrebleBoost,
        Self::Vocal,
        Self::Rock,
        Self::Pop,
        Self::Jazz,
        Self::Classical,
        Self::Electronic,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Flat => "Flat",
            Self::BassBoost => "Bass Boost",
            Self::TrebleBoost => "Treble Boost",
            Self::Vocal => "Vocal",
            Self::Rock => "Rock",
            Self::Pop => "Pop",
            Self::Jazz => "Jazz",
            Self::Classical => "Classical",
            Self::Electronic => "Electronic",
            Self::Custom => "Custom",
        }
    }

    pub fn gains(self) -> [f32; BAND_COUNT] {
        match self {
            Self::Flat => [0.0; BAND_COUNT],
            Self::BassBoost => [6.0, 5.0, 4.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            Self::TrebleBoost => [0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 2.0, 3.5, 4.5, 5.0],
            Self::Vocal => [-2.0, -1.0, 0.0, 1.0, 2.0, 4.0, 4.0, 2.0, 0.0, -1.0],
            Self::Rock => [4.5, 3.5, 2.0, 0.5, -1.0, -0.5, 1.0, 2.5, 3.5, 4.0],
            Self::Pop => [-1.0, 0.0, 1.0, 3.0, 4.0, 2.0, 0.0, 1.0, 2.0, 1.0],
            Self::Jazz => [3.0, 2.0, 1.0, 2.0, 0.0, 0.0, 1.0, 2.0, 2.0, 3.0],
            Self::Classical => [2.0, 1.0, 0.0, 0.0, 0.0, 1.0, 2.0, 3.0, 3.0, 2.0],
            Self::Electronic => [5.0, 4.0, 2.0, 0.0, -1.0, 0.0, 1.0, 3.0, 4.0, 5.0],
            Self::Custom => [0.0; BAND_COUNT],
        }
    }

    pub fn next(self, forward: bool) -> Self {
        let index = Self::SELECTABLE.iter().position(|preset| *preset == self);
        let len = Self::SELECTABLE.len();
        let next = match (index, forward) {
            (Some(index), true) => (index + 1) % len,
            (Some(index), false) => (index + len - 1) % len,
            (None, true) => 0,
            (None, false) => len - 1,
        };
        Self::SELECTABLE[next]
    }
}

fn flat_gains() -> Vec<f32> {
    vec![0.0; BAND_COUNT]
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EqSettings {
    /// Equalizers start disabled so upgrading does not change the sound.
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub preset: EqPreset,
    #[serde(default = "flat_gains")]
    pub gains: Vec<f32>,
}

impl Default for EqSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            preset: EqPreset::Flat,
            gains: flat_gains(),
        }
    }
}

impl EqSettings {
    /// Repair old or hand-edited config values: exactly ten finite gains,
    /// clamped to the supported range. A named preset whose gains no longer
    /// match is downgraded to `Custom` so the overlay is not misleading.
    pub fn normalized(mut self) -> Self {
        self.gains.resize(BAND_COUNT, 0.0);
        self.gains.truncate(BAND_COUNT);
        for gain in &mut self.gains {
            if !gain.is_finite() {
                *gain = 0.0;
            }
            *gain = gain.clamp(MIN_GAIN_DB, MAX_GAIN_DB);
        }
        if self.preset != EqPreset::Custom && self.gains != self.preset.gains() {
            self.preset = EqPreset::Custom;
        }
        self
    }

    /// Controls the preamp below unity so boosted bands do not clip. Positive
    /// preset gains lower the whole signal by the largest boost, keeping the
    /// EQ relative instead of simply making everything louder.
    fn preamp(&self) -> f64 {
        let max_boost = self.gains.iter().copied().fold(0.0_f32, f32::max).max(0.0);
        10.0_f64.powf(-f64::from(max_boost) / 20.0)
    }
}

/// A cheap, cloneable handle shared by the UI and the audio thread.
#[derive(Clone)]
pub struct EqHandle {
    settings: Arc<RwLock<EqSettings>>,
    version: Arc<AtomicU64>,
}

impl Default for EqHandle {
    fn default() -> Self {
        Self::new(EqSettings::default())
    }
}

impl EqHandle {
    pub fn new(settings: EqSettings) -> Self {
        Self {
            settings: Arc::new(RwLock::new(settings.normalized())),
            version: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn settings(&self) -> EqSettings {
        self.settings
            .read()
            .map(|settings| settings.clone())
            .unwrap_or_default()
    }

    fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    fn update(&self, update: impl FnOnce(&mut EqSettings)) {
        {
            let Ok(mut settings) = self.settings.write() else {
                return;
            };
            let mut next = settings.clone();
            update(&mut next);
            *settings = next.normalized();
        }
        // Release pairs with the audio thread's Acquire load, so it either sees
        // both the new gains and the new version or neither.
        self.version.fetch_add(1, Ordering::Release);
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.update(|settings| settings.enabled = enabled);
    }

    pub fn toggle_enabled(&self) -> bool {
        let enabled = !self.settings().enabled;
        self.set_enabled(enabled);
        enabled
    }

    pub fn set_preset(&self, preset: EqPreset) {
        self.update(|settings| {
            settings.preset = preset;
            settings.gains = preset.gains().to_vec();
        });
    }

    pub fn adjust_band(&self, band: usize, delta_db: f32) {
        if band >= BAND_COUNT {
            return;
        }
        self.update(|settings| {
            settings.preset = EqPreset::Custom;
            settings.gains[band] =
                (settings.gains[band] + delta_db).clamp(MIN_GAIN_DB, MAX_GAIN_DB);
        });
    }

    pub fn reset_bands(&self) {
        self.set_preset(EqPreset::Flat);
    }
}

#[derive(Debug, Clone, Copy)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

impl Biquad {
    fn bypass() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
        }
    }

    /// RBJ cookbook peaking EQ, normalised by a0.
    fn peaking(frequency: f32, gain_db: f32, sample_rate: f32) -> Self {
        if gain_db.abs() < 0.01 {
            return Self::bypass();
        }
        let amplitude = 10.0_f64.powf(f64::from(gain_db) / 40.0);
        let omega = std::f64::consts::TAU * f64::from(frequency) / f64::from(sample_rate.max(1.0));
        let alpha = omega.sin() / (2.0 * f64::from(BAND_Q));
        let cos = omega.cos();
        let a0 = 1.0 + alpha / amplitude;
        Self {
            b0: (1.0 + alpha * amplitude) / a0,
            b1: (-2.0 * cos) / a0,
            b2: (1.0 - alpha * amplitude) / a0,
            a1: (-2.0 * cos) / a0,
            a2: (1.0 - alpha / amplitude) / a0,
        }
    }

    fn process(&self, state: &mut BiquadState, sample: f64) -> f64 {
        let output = self.b0 * sample + state.z1;
        state.z1 = self.b1 * sample - self.a1 * output + state.z2;
        state.z2 = self.b2 * sample - self.a2 * output;
        output
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct BiquadState {
    z1: f64,
    z2: f64,
}

/// Applies the shared settings to a stream. Coefficients are only rebuilt when
/// the handle's version changes, so the per-sample path stays cheap.
pub struct EqProcessor {
    handle: EqHandle,
    sample_rate: f32,
    channels: usize,
    version: u64,
    enabled: bool,
    preamp: f64,
    filters: [Biquad; BAND_COUNT],
    states: Vec<[BiquadState; BAND_COUNT]>,
    /// Interleaved channel of the next per-sample value.
    channel: usize,
    /// Refresh the coefficients every few hundred samples on the source path.
    refresh_countdown: u16,
}

impl EqProcessor {
    pub fn new(handle: EqHandle, sample_rate: u32, channels: u16) -> Self {
        let channels = usize::from(channels.max(1));
        Self {
            handle,
            sample_rate: sample_rate as f32,
            channels,
            // Force a refresh on the first sample.
            version: u64::MAX,
            enabled: false,
            preamp: 1.0,
            filters: [Biquad::bypass(); BAND_COUNT],
            states: vec![[BiquadState::default(); BAND_COUNT]; channels],
            channel: 0,
            refresh_countdown: 0,
        }
    }

    fn refresh(&mut self) {
        let version = self.handle.version();
        if version == self.version {
            return;
        }
        self.version = version;
        let settings = self.handle.settings();
        self.enabled = settings.enabled;
        self.preamp = settings.preamp();
        for (filter, (frequency, gain)) in self
            .filters
            .iter_mut()
            .zip(BANDS.iter().zip(settings.gains.iter()))
        {
            *filter = Biquad::peaking(frequency.0 as f32, *gain, self.sample_rate);
        }
        // Old filter state would otherwise ring or click after a preset change.
        self.states = vec![[BiquadState::default(); BAND_COUNT]; self.channels];
        self.channel %= self.channels;
    }

    fn reset_states(&mut self) {
        self.states = vec![[BiquadState::default(); BAND_COUNT]; self.channels];
        self.channel = 0;
    }

    /// Process one interleaved buffer in place. Used by the librespot sink.
    pub fn process_interleaved(&mut self, samples: &mut [f64]) {
        self.refresh();
        if !self.enabled || samples.is_empty() {
            return;
        }
        for (index, sample) in samples.iter_mut().enumerate() {
            let channel = index % self.channels;
            let mut value = *sample;
            for (filter, state) in self.filters.iter().zip(self.states[channel].iter_mut()) {
                value = filter.process(state, value);
            }
            *sample = (value * self.preamp).clamp(-1.0, 1.0);
        }
        self.channel = samples.len() % self.channels;
    }

    /// Process one sample from an interleaved source.
    fn process_sample(&mut self, sample: f64) -> f64 {
        if self.refresh_countdown == 0 {
            self.refresh();
            self.refresh_countdown = 256;
        }
        self.refresh_countdown -= 1;

        let channel = self.channel;
        self.channel = (self.channel + 1) % self.channels;
        if !self.enabled {
            return sample;
        }
        let mut value = sample;
        for (filter, state) in self.filters.iter().zip(self.states[channel].iter_mut()) {
            value = filter.process(state, value);
        }
        (value * self.preamp).clamp(-1.0, 1.0)
    }
}

/// rodio source wrapper used by downloaded-file playback.
pub struct EqSource<S> {
    inner: S,
    processor: EqProcessor,
}

impl<S: Source<Item = f32>> EqSource<S> {
    pub fn new(inner: S, handle: EqHandle) -> Self {
        let processor = EqProcessor::new(handle, inner.sample_rate(), inner.channels());
        Self { inner, processor }
    }
}

impl<S: Source<Item = f32>> Iterator for EqSource<S> {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        let sample = self.inner.next()?;
        Some(self.processor.process_sample(f64::from(sample)) as f32)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl<S: Source<Item = f32>> Source for EqSource<S> {
    fn current_span_len(&self) -> Option<usize> {
        self.inner.current_span_len()
    }

    fn channels(&self) -> u16 {
        self.inner.channels()
    }

    fn sample_rate(&self) -> u32 {
        self.inner.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }

    fn try_seek(&mut self, position: Duration) -> Result<(), SeekError> {
        self.inner.try_seek(position)?;
        self.processor.reset_states();
        Ok(())
    }
}

/// librespot sink wrapper used by streaming playback.
pub struct EqSink {
    inner: Box<dyn Sink>,
    processor: EqProcessor,
}

impl EqSink {
    pub fn new(inner: Box<dyn Sink>, handle: EqHandle) -> Self {
        Self {
            inner,
            processor: EqProcessor::new(handle, SAMPLE_RATE, u16::from(NUM_CHANNELS)),
        }
    }
}

impl Sink for EqSink {
    fn start(&mut self) -> SinkResult<()> {
        self.inner.start()
    }

    fn stop(&mut self) -> SinkResult<()> {
        self.inner.stop()
    }

    fn write(&mut self, packet: AudioPacket, converter: &mut Converter) -> SinkResult<()> {
        let packet = match packet {
            AudioPacket::Samples(mut samples) => {
                self.processor.process_interleaved(&mut samples);
                AudioPacket::Samples(samples)
            }
            // Passthrough decoders produce already-encoded bytes; there is
            // nothing to filter until a later stage.
            other => other,
        };
        self.inner.write(packet, converter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(samples: &[f64]) -> f64 {
        (samples.iter().map(|sample| sample * sample).sum::<f64>() / samples.len() as f64).sqrt()
    }

    #[test]
    fn presets_have_the_right_number_of_bands() {
        for preset in EqPreset::SELECTABLE {
            let gains = preset.gains();
            assert_eq!(gains.len(), BAND_COUNT, "{}", preset.name());
            assert!(gains.iter().all(|gain| gain.is_finite()));
        }
    }

    #[test]
    fn flat_eq_is_transparent_when_enabled() {
        let handle = EqHandle::new(EqSettings {
            enabled: true,
            preset: EqPreset::Flat,
            gains: vec![0.0; BAND_COUNT],
        });
        let mut processor = EqProcessor::new(handle, 44_100, 2);
        let input: Vec<f64> = (0..2048).map(|i| (i as f64 * 0.05).sin() * 0.4).collect();
        let mut output = input.clone();
        processor.process_interleaved(&mut output);
        for (before, after) in input.iter().zip(output.iter()) {
            assert!((before - after).abs() < 1e-9, "{before} -> {after}");
        }
    }

    fn processed_tone_rms(frequency: f64, preset: EqPreset) -> f64 {
        let handle = EqHandle::new(EqSettings {
            enabled: true,
            preset,
            gains: preset.gains().to_vec(),
        });
        let mut processor = EqProcessor::new(handle, 44_100, 1);
        let mut output: Vec<f64> = (0..44_100)
            .map(|i| (std::f64::consts::TAU * frequency * i as f64 / 44_100.0).sin() * 0.1)
            .collect();
        // Process in sink-sized chunks, as librespot does.
        for chunk in output.chunks_mut(2048) {
            processor.process_interleaved(chunk);
        }
        // Skip the filter settling time before comparing levels.
        rms(&output[8_000..])
    }

    #[test]
    fn bass_boost_lifts_lows_relative_to_highs() {
        // The preset applies a matching preamp cut, so compare bands rather
        // than expecting the absolute level to rise.
        let low = processed_tone_rms(100.0, EqPreset::BassBoost);
        let high = processed_tone_rms(8_000.0, EqPreset::BassBoost);
        assert!(
            low > high * 1.5,
            "expected bass boost, low={low} high={high}"
        );
    }

    #[test]
    fn manual_adjustment_marks_the_preset_custom_and_persists() {
        let handle = EqHandle::new(EqSettings::default());
        handle.set_preset(EqPreset::Rock);
        handle.adjust_band(0, 1.0);
        let settings = handle.settings();
        assert_eq!(settings.preset, EqPreset::Custom);
        assert!((settings.gains[0] - 5.5).abs() < f32::EPSILON);
    }

    #[test]
    fn normalization_repairs_bad_config_values() {
        let settings = EqSettings {
            enabled: true,
            preset: EqPreset::Rock,
            gains: vec![100.0, f32::NAN, -100.0],
        }
        .normalized();
        assert_eq!(settings.gains.len(), BAND_COUNT);
        assert_eq!(settings.gains[0], MAX_GAIN_DB);
        assert_eq!(settings.gains[1], 0.0);
        assert_eq!(settings.gains[2], MIN_GAIN_DB);
        assert_eq!(settings.preset, EqPreset::Custom);
    }

    #[test]
    fn changing_the_handle_affects_an_existing_processor() {
        // A running stream must pick up UI changes without being recreated.
        let handle = EqHandle::new(EqSettings::default());
        let mut processor = EqProcessor::new(handle.clone(), 44_100, 1);
        let tone: Vec<f64> = (0..2048)
            .map(|i| (std::f64::consts::TAU * 100.0 * i as f64 / 44_100.0).sin() * 0.2)
            .collect();

        let mut untouched = tone.clone();
        processor.process_interleaved(&mut untouched);
        assert_eq!(untouched, tone, "disabled EQ must pass audio through");

        handle.set_preset(EqPreset::BassBoost);
        handle.set_enabled(true);
        let mut boosted = tone.clone();
        processor.process_interleaved(&mut boosted);
        assert_ne!(boosted, tone, "enabling the EQ should change the output");
    }

    #[test]
    fn presets_cycle_forward_and_backward_through_named_profiles() {
        assert_eq!(EqPreset::Flat.next(true), EqPreset::BassBoost);
        assert_eq!(EqPreset::Flat.next(false), EqPreset::Electronic);
        assert_eq!(EqPreset::Electronic.next(true), EqPreset::Flat);
        // `Custom` is not part of the cycle; continuing from it wraps cleanly.
        assert_eq!(EqPreset::Custom.next(true), EqPreset::Flat);
        assert_eq!(EqPreset::Custom.next(false), EqPreset::Electronic);
    }
}
