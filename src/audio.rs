use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::{
    collections::VecDeque,
    io::Write,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Default)]
pub struct Clock {
    started: Option<Instant>,
    resumed: Option<Instant>,
    paused: Option<Instant>,
    excluded: Duration,
    stopped: Option<Instant>,
}

impl Clock {
    pub fn start(&mut self) {
        let now = Instant::now();
        *self = Self {
            started: Some(now),
            resumed: Some(now),
            ..Self::default()
        };
    }
    pub fn pause(&mut self) {
        if self.paused.is_none() {
            self.paused = Some(Instant::now());
        }
    }
    pub fn resume(&mut self) {
        if let Some(at) = self.paused.take() {
            let now = Instant::now();
            self.excluded += now.saturating_duration_since(at);
            self.resumed = Some(now);
        }
    }
    pub fn stop(&mut self) {
        if self.stopped.is_none() {
            self.stopped = Some(self.paused.unwrap_or_else(Instant::now));
        }
    }
    pub fn running(&self) -> bool {
        self.started.is_some() && self.paused.is_none() && self.stopped.is_none()
    }
    pub fn elapsed(&self) -> Duration {
        self.started
            .map(|at| {
                self.stopped
                    .or(self.paused)
                    .unwrap_or_else(Instant::now)
                    .saturating_duration_since(at)
                    .saturating_sub(self.excluded)
            })
            .unwrap_or_default()
    }
}

#[derive(Default)]
struct Resampler {
    frames: VecDeque<[f32; 2]>,
    position: f64,
}

impl Resampler {
    #[cfg(test)]
    fn process(&mut self, input: &[[f32; 2]], input_rate: u32, output_rate: u32) -> Vec<[f32; 2]> {
        let mut output = Vec::new();
        self.process_into(input, input_rate, output_rate, &mut output);
        output
    }

    fn process_into(
        &mut self,
        input: &[[f32; 2]],
        input_rate: u32,
        output_rate: u32,
        output: &mut Vec<[f32; 2]>,
    ) {
        output.clear();
        if input_rate == output_rate {
            output.extend_from_slice(input);
            return;
        }
        self.frames.extend(input.iter().copied());
        let step = input_rate as f64 / output_rate as f64;
        output.reserve((input.len() as f64 / step).ceil() as usize + 1);
        while self.position + 1.0 < self.frames.len() as f64 {
            let left = self.position.floor() as usize;
            let fraction = self.position.fract() as f32;
            let a = self.frames[left];
            let b = self.frames[left + 1];
            output.push([
                a[0] + (b[0] - a[0]) * fraction,
                a[1] + (b[1] - a[1]) * fraction,
            ]);
            self.position += step;
        }
        let consumed = (self.position.floor() as usize).min(self.frames.len().saturating_sub(1));
        self.frames.drain(..consumed);
        self.position -= consumed as f64;
    }
}

#[derive(Default)]
struct Samples {
    first: u64,
    samples: VecDeque<[f32; 2]>,
    segment: Option<Instant>,
    packet_end: Option<cpal::StreamInstant>,
    next_frame: Option<u64>,
    resampler: Resampler,
    output: Vec<[f32; 2]>,
}

impl Samples {
    fn push_packet(
        &mut self,
        input: &[[f32; 2]],
        input_rate: u32,
        rate: u32,
        capture: cpal::StreamInstant,
        at: f64,
        segment: Instant,
    ) {
        let gap = self.packet_end.and_then(|end| {
            capture
                .duration_since(&end)
                .or_else(|| end.duration_since(&capture))
        });
        if self.segment != Some(segment) || gap.is_some_and(|gap| gap > Duration::from_millis(2)) {
            self.resampler = Resampler::default();
            self.next_frame = None;
            self.segment = Some(segment);
        }
        self.packet_end = capture.add(Duration::from_secs_f64(
            input.len() as f64 / input_rate as f64,
        ));
        let mut values = std::mem::take(&mut self.output);
        self.resampler
            .process_into(input, input_rate, rate, &mut values);
        let first = self
            .next_frame
            .unwrap_or_else(|| at.max(0.0).round() as u64);
        self.next_frame = Some(first + values.len() as u64);
        self.insert(first, &values, rate);
        self.output = values;
    }

    fn insert(&mut self, at: u64, values: &[[f32; 2]], rate: u32) {
        if self.samples.is_empty() {
            self.first = at;
        }
        let end = self.first + self.samples.len() as u64;
        if at > end {
            let gap = (at - end).min(rate as u64);
            self.samples
                .extend(std::iter::repeat_n([0.0; 2], gap as usize));
            if at - end > gap {
                self.samples.clear();
                self.first = at;
            }
        }
        let skip = end.saturating_sub(at) as usize;
        self.samples.extend(values.iter().skip(skip).copied());
        while self.samples.len() > rate as usize * 2 {
            self.samples.pop_front();
            self.first += 1;
        }
    }

    fn read(&mut self, at: u64) -> [f32; 2] {
        while self.first < at && !self.samples.is_empty() {
            self.samples.pop_front();
            self.first += 1;
        }
        if self.first == at {
            if let Some(value) = self.samples.pop_front() {
                self.first += 1;
                return value;
            }
        }
        [0.0; 2]
    }
}

#[derive(Default)]
pub struct Track {
    pub muted: AtomicBool,
    pub gain: AtomicU32,
    pub peak: AtomicU32,
    samples: Mutex<Samples>,
}

pub struct AudioShared {
    pub clock: Mutex<Clock>,
    pub tracks: [Track; 2],
    pub sample_rate: AtomicU32,
    pub error: Mutex<Option<String>>,
}

impl Default for AudioShared {
    fn default() -> Self {
        Self {
            clock: Mutex::new(Clock::default()),
            tracks: [Track::default(), Track::default()],
            sample_rate: AtomicU32::new(48000),
            error: Mutex::new(None),
        }
    }
}

impl AudioShared {
    pub fn reset(&self) {
        *self.clock.lock().unwrap() = Clock::default();
        for track in &self.tracks {
            *track.samples.lock().unwrap() = Samples::default();
        }
    }

    pub fn mix_into(&self, first: u64, count: usize, result: &mut Vec<f32>) {
        let mut mic = self.tracks[0].samples.lock().unwrap();
        let mut sound = self.tracks[1].samples.lock().unwrap();
        result.clear();
        result.reserve(count * 2);
        for index in first..first + count as u64 {
            let a = mic.read(index);
            let b = sound.read(index);
            for channel in 0..2 {
                result.push(a[channel] + b[channel]);
            }
        }
    }

    #[cfg(test)]
    fn mix(&self, first: u64, count: usize) -> Vec<f32> {
        let mut result = Vec::with_capacity(count * 2);
        self.mix_into(first, count, &mut result);
        result
    }
}

pub struct AudioEngine {
    streams: Vec<cpal::Stream>,
    pub shared: Arc<AudioShared>,
}

pub fn devices() -> (Vec<String>, Vec<String>) {
    let host = cpal::default_host();
    fn names(
        devices: Result<impl Iterator<Item = cpal::Device>, cpal::DevicesError>,
    ) -> Vec<String> {
        devices
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|d| d.name().ok())
            .collect()
    }
    (names(host.input_devices()), names(host.output_devices()))
}

impl AudioEngine {
    pub fn new(shared: Arc<AudioShared>) -> Self {
        Self {
            streams: Vec::new(),
            shared,
        }
    }

    pub fn reopen(&mut self, mic: &str, sound: &str) -> Vec<String> {
        self.streams.clear();
        let mut errors = Vec::new();
        for (index, name) in [mic, sound].iter().enumerate() {
            match open_stream(index, name, self.shared.clone()) {
                Ok(stream) => self.streams.push(stream),
                Err(error) => errors.push(format!(
                    "{}: {error}",
                    if index == 0 {
                        "Microphone"
                    } else {
                        "System audio"
                    }
                )),
            }
        }
        errors
    }
}

fn open_stream(index: usize, name: &str, shared: Arc<AudioShared>) -> Result<cpal::Stream, String> {
    let host = cpal::default_host();
    let device = if name.is_empty() {
        if index == 0 {
            host.default_input_device()
        } else {
            host.default_output_device()
        }
    } else {
        let devices = if index == 0 {
            host.input_devices()
        } else {
            host.output_devices()
        }
        .map_err(|e| e.to_string())?;
        devices
            .into_iter()
            .find(|device| device.name().ok().as_deref() == Some(name))
    }
    .ok_or("Device unavailable")?;
    let supported = if index == 0 {
        device.default_input_config()
    } else {
        device.default_output_config()
    }
    .map_err(|e| e.to_string())?;
    let config = supported.config();
    let error_state = shared.clone();
    let error = move |err: cpal::StreamError| {
        *error_state.error.lock().unwrap() = Some(format!("Audio device disconnected: {err}"));
    };
    let channels = config.channels as usize;
    let input_rate = config.sample_rate.0;
    let mut input = Vec::new();
    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => device.build_input_stream(
            &config,
            move |data: &[f32], info| {
                accept(
                    data.iter().copied(),
                    channels,
                    input_rate,
                    index,
                    &shared,
                    info.timestamp(),
                    &mut input,
                )
            },
            error,
            None,
        ),
        cpal::SampleFormat::I16 => device.build_input_stream(
            &config,
            move |data: &[i16], info| {
                accept(
                    data.iter().map(|v| *v as f32 / 32768.0),
                    channels,
                    input_rate,
                    index,
                    &shared,
                    info.timestamp(),
                    &mut input,
                )
            },
            error,
            None,
        ),
        cpal::SampleFormat::I32 => device.build_input_stream(
            &config,
            move |data: &[i32], info| {
                accept(
                    data.iter().map(|v| *v as f32 / 2147483648.0),
                    channels,
                    input_rate,
                    index,
                    &shared,
                    info.timestamp(),
                    &mut input,
                )
            },
            error,
            None,
        ),
        _ => return Err("Unsupported audio sample format".into()),
    }
    .map_err(|e| e.to_string())?;
    stream.play().map_err(|e| e.to_string())?;
    Ok(stream)
}

fn accept(
    data: impl Iterator<Item = f32>,
    channels: usize,
    input_rate: u32,
    index: usize,
    shared: &AudioShared,
    timestamp: cpal::InputStreamTimestamp,
    input: &mut Vec<[f32; 2]>,
) {
    let timing = {
        let clock = shared.clock.lock().unwrap();
        if clock.running() {
            let segment = clock.resumed.unwrap();
            let segment_start = segment
                .saturating_duration_since(clock.started.unwrap())
                .saturating_sub(clock.excluded);
            Some((clock.elapsed(), segment, segment_start))
        } else {
            None
        }
    };
    let track = &shared.tracks[index];
    let gain = if track.muted.load(Ordering::Relaxed) {
        0.0
    } else {
        track.gain.load(Ordering::Relaxed) as f32 / 100.0
    };
    input.clear();
    let mut frame = [0.0; 2];
    let mut peak = 0.0f32;
    for (i, value) in data.enumerate() {
        let channel = i % channels;
        if channel < 2 {
            frame[channel] = if value.is_finite() { value * gain } else { 0.0 };
            peak = peak.max(frame[channel].abs());
        }
        if channel + 1 == channels {
            if channels == 1 {
                frame[1] = frame[0];
            }
            input.push(frame);
        }
    }
    track.peak.store(peak.min(1.0).to_bits(), Ordering::Relaxed);
    let Some((elapsed, segment, segment_start)) = timing else {
        return;
    };
    if input.is_empty() {
        return;
    }
    let rate = shared.sample_rate.load(Ordering::Relaxed);
    let age = timestamp
        .callback
        .duration_since(&timestamp.capture)
        .unwrap_or_else(|| Duration::from_secs_f64(input.len() as f64 / input_rate as f64));
    let first = elapsed.as_secs_f64() - age.as_secs_f64();
    let skip = (((segment_start.as_secs_f64() - first).max(0.0) * input_rate as f64).ceil()
        as usize)
        .min(input.len());
    if skip == input.len() {
        return;
    }
    let skipped = Duration::from_secs_f64(skip as f64 / input_rate as f64);
    let capture = timestamp.capture.add(skipped).unwrap_or(timestamp.capture);
    let at = (first + skipped.as_secs_f64()) * rate as f64;
    track.samples.lock().unwrap().push_packet(
        &input[skip..],
        input_rate,
        rate,
        capture,
        at,
        segment,
    );
}

pub(crate) fn write_audio(
    path: &std::path::Path,
    rate: u32,
    audio: Arc<AudioShared>,
    stop: Arc<AtomicBool>,
) -> Result<(), String> {
    let mut writer =
        std::io::BufWriter::new(std::fs::File::create(path).map_err(|e| e.to_string())?);
    let mut written = 0;
    let mut samples = Vec::with_capacity(rate as usize / 5);
    let mut bytes = Vec::with_capacity(rate as usize / 5 * 4);
    loop {
        let stopping = stop.load(Ordering::Relaxed);
        let elapsed = audio.clock.lock().unwrap().elapsed();
        let available = ((if stopping {
            elapsed
        } else {
            elapsed.saturating_sub(Duration::from_millis(250))
        })
        .as_secs_f64()
            * rate as f64) as u64;
        let count = available.saturating_sub(written).min(rate as u64 / 10) as usize;
        audio.mix_into(written, count, &mut samples);
        bytes.clear();
        for value in &samples {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        writer.write_all(&bytes).map_err(|e| e.to_string())?;
        written += count as u64;
        if stopping && written >= available {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    writer.flush().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream_time(frames: usize, rate: u32) -> cpal::StreamInstant {
        cpal::StreamInstant::new(100, 0)
            .add(Duration::from_secs_f64(frames as f64 / rate as f64))
            .unwrap()
    }

    #[test]
    fn packet_delivery_jitter_does_not_insert_silence_or_drop_samples() {
        let rate = 48000;
        let segment = Instant::now();
        let mut samples = Samples::default();
        let mut reference = Vec::new();
        for packet in 0..120 {
            let count = [240, 480, 720, 96][packet % 4];
            let first = reference.len();
            let input: Vec<_> = (first..first + count)
                .map(|frame| {
                    let value = (frame as f64 * 997.0 * std::f64::consts::TAU / rate as f64).sin()
                        as f32
                        * 0.3;
                    [value, -value]
                })
                .collect();
            let jitter = if packet == 0 {
                0.0
            } else {
                [144.0, -96.0, 720.0, -240.0][packet % 4]
            };
            samples.push_packet(
                &input,
                rate,
                rate,
                stream_time(first, rate),
                first as f64 + jitter,
                segment,
            );
            reference.extend(input);
        }
        for (index, expected) in reference.into_iter().enumerate() {
            assert_eq!(
                samples.read(index as u64),
                expected,
                "Discontinuity at sample {index}"
            );
        }
    }

    #[test]
    fn resampling_keeps_phase_across_uneven_packets() {
        for (input_rate, output_rate) in [(44100, 48000), (48000, 44100)] {
            let input: Vec<_> = (0..input_rate)
                .map(|frame| {
                    let value = (frame as f64 * 997.0 * std::f64::consts::TAU / input_rate as f64)
                        .sin() as f32
                        * 0.3;
                    [value; 2]
                })
                .collect();
            let whole = Resampler::default().process(&input, input_rate, output_rate);
            let mut resampler = Resampler::default();
            let mut split = Vec::new();
            let mut offset = 0;
            let mut packet = 0;
            while offset < input.len() {
                let count = [257, 193, 511, 128, 997][packet % 5].min(input.len() - offset);
                split.extend(resampler.process(
                    &input[offset..offset + count],
                    input_rate,
                    output_rate,
                ));
                offset += count;
                packet += 1;
            }
            assert_eq!(split.len(), whole.len());
            assert!(split.len().abs_diff(output_rate as usize) <= 2);
            let mut signal = 0.0;
            let mut noise = 0.0;
            for (index, (a, b)) in split.iter().zip(&whole).enumerate() {
                assert!(
                    (a[0] - b[0]).abs() < 0.00001,
                    "Packet boundary changed the waveform"
                );
                let expected =
                    (index as f64 * 997.0 * std::f64::consts::TAU / output_rate as f64).sin() * 0.3;
                signal += expected * expected;
                noise += (a[0] as f64 - expected).powi(2);
            }
            let snr = 10.0 * (signal / noise).log10();
            assert!(snr > 45.0, "Resampling SNR is too low: {snr:.2} dB");
            println!("{input_rate} → {output_rate}: {snr:.2} dB SNR");
        }
    }

    #[test]
    fn real_device_gaps_remain_silent_and_pause_preserves_buffered_audio() {
        let segment = Instant::now();
        let mut samples = Samples::default();
        samples.push_packet(
            &[[0.25; 2]; 480],
            48000,
            48000,
            stream_time(0, 48000),
            0.0,
            segment,
        );
        samples.push_packet(
            &[[0.5; 2]; 480],
            48000,
            48000,
            stream_time(5280, 48000),
            5280.0,
            segment,
        );
        assert_eq!(samples.read(479), [0.25; 2]);
        for frame in 480..5280 {
            assert_eq!(samples.read(frame), [0.0; 2]);
        }
        assert_eq!(samples.read(5280), [0.5; 2]);
        let mut paused = Samples::default();
        paused.push_packet(
            &[[0.25; 2]; 480],
            48000,
            48000,
            stream_time(0, 48000),
            0.0,
            segment,
        );
        paused.push_packet(
            &[[0.5; 2]; 480],
            48000,
            48000,
            stream_time(48480, 48000),
            480.0,
            segment + Duration::from_secs(1),
        );
        assert_eq!(paused.read(479), [0.25; 2]);
        assert_eq!(paused.read(480), [0.5; 2]);
    }

    #[test]
    #[ignore]
    fn native_loopback_captures_sound_and_applies_mute() {
        let host = cpal::default_host();
        let device = host.default_output_device().unwrap();
        let config = device.default_output_config().unwrap();
        assert_eq!(config.sample_format(), cpal::SampleFormat::F32);
        let rate = config.sample_rate().0;
        let channels = config.channels() as usize;
        let mut frame = 0u64;
        let tone = device
            .build_output_stream(
                &config.config(),
                move |data: &mut [f32], _| {
                    for output in data.chunks_mut(channels) {
                        let value = (frame as f32 * 440.0 * std::f32::consts::TAU / rate as f32)
                            .sin()
                            * 0.015;
                        output.fill(value);
                        frame += 1;
                    }
                },
                |error| panic!("{error}"),
                None,
            )
            .unwrap();
        let shared = Arc::new(AudioShared::default());
        shared.tracks[0].muted.store(true, Ordering::Relaxed);
        shared.tracks[1].gain.store(100, Ordering::Relaxed);
        let mut engine = AudioEngine::new(shared.clone());
        assert!(engine.reopen("", "").is_empty());
        shared.clock.lock().unwrap().start();
        tone.play().unwrap();
        std::thread::sleep(Duration::from_millis(600));
        let waveform = shared.mix(12000, 6000);
        let audible = waveform
            .iter()
            .copied()
            .map(f32::abs)
            .reduce(f32::max)
            .unwrap();
        assert!(
            audible > 0.0001,
            "Loopback did not capture the test tone: {audible}"
        );
        let mono: Vec<_> = waveform
            .chunks_exact(2)
            .map(|frame| frame[0] as f64)
            .collect();
        let mut sine = 0.0;
        let mut cosine = 0.0;
        let mut energy = 0.0;
        for (index, sample) in mono.iter().enumerate() {
            let phase = index as f64 * 440.0 * std::f64::consts::TAU / 48000.0;
            sine += sample * phase.sin();
            cosine += sample * phase.cos();
            energy += sample * sample;
        }
        let tone_energy = 2.0 * (sine * sine + cosine * cosine) / mono.len() as f64;
        let snr = 10.0 * (tone_energy / (energy - tone_energy).max(1e-15)).log10();
        let largest_step = mono
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).abs())
            .fold(0.0, f64::max);
        assert!(
            largest_step < audible as f64 * 0.3,
            "Abrupt audio discontinuity: {largest_step}"
        );
        assert!(
            snr > 28.0,
            "Loopback test tone contains noise: {snr:.2} dB SNR"
        );
        println!("Native loopback: {snr:.2} dB SNR, largest step {largest_step:.6}");
        shared.tracks[1].muted.store(true, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(500));
        let muted = shared
            .mix(38000, 4000)
            .into_iter()
            .map(f32::abs)
            .reduce(f32::max)
            .unwrap();
        assert_eq!(muted, 0.0, "Muted audio leaked into recording");
        shared.tracks[1].muted.store(false, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(500));
        let restored = shared
            .mix(62000, 4000)
            .into_iter()
            .map(f32::abs)
            .reduce(f32::max)
            .unwrap();
        assert!(restored > 0.0001);
        println!("Loopback peak {audible}, muted {muted}, restored {restored}");
    }
    #[test]
    fn silence_gaps_and_overlapping_audio_are_aligned() {
        let mut samples = Samples::default();
        samples.insert(2, &[[0.3, 0.4], [0.5, 0.6]], 48000);
        samples.insert(3, &[[0.9, 0.9], [0.7, 0.8]], 48000);
        assert_eq!(samples.read(0), [0.0; 2]);
        assert_eq!(samples.read(2), [0.3, 0.4]);
        assert_eq!(samples.read(3), [0.5, 0.6]);
        assert_eq!(samples.read(4), [0.7, 0.8]);
    }

    #[test]
    fn mixing_keeps_headroom_until_output_limiting() {
        let shared = AudioShared::default();
        for track in &shared.tracks {
            track
                .samples
                .lock()
                .unwrap()
                .insert(0, &[[0.8, -0.8]], 48000);
        }
        assert_eq!(shared.mix(0, 1), [1.6, -1.6]);
    }

    #[test]
    fn buffered_mixing_replaces_previous_samples_and_handles_empty_blocks() {
        let shared = AudioShared::default();
        shared.tracks[0]
            .samples
            .lock()
            .unwrap()
            .insert(0, &[[0.25, -0.5], [0.75, 0.5]], 48000);
        let mut result = vec![9.0; 16];
        shared.mix_into(0, 1, &mut result);
        assert_eq!(result, [0.25, -0.5]);
        shared.mix_into(1, 1, &mut result);
        assert_eq!(result, [0.75, 0.5]);
        shared.mix_into(2, 0, &mut result);
        assert!(result.is_empty());
    }

    #[test]
    fn pcm_writer_preserves_stereo_sample_order_and_drains_on_stop() {
        let shared = Arc::new(AudioShared::default());
        shared.tracks[0]
            .samples
            .lock()
            .unwrap()
            .insert(0, &[[0.25, -0.5]; 48], 48000);
        shared.tracks[1]
            .samples
            .lock()
            .unwrap()
            .insert(0, &[[0.75, 0.25]; 48], 48000);
        let started = Instant::now();
        *shared.clock.lock().unwrap() = Clock {
            started: Some(started),
            stopped: Some(started + Duration::from_millis(1)),
            ..Clock::default()
        };
        let folder =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/audio-tests");
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join(format!(
            "pcm-{}-{}.f32",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        write_audio(&path, 48000, shared, Arc::new(AtomicBool::new(true))).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        let samples: Vec<_> = bytes
            .chunks_exact(4)
            .map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap()))
            .collect();
        assert_eq!(samples, [1.0, -0.25].repeat(48));
    }

    #[test]
    fn pause_is_excluded_from_recording_time() {
        let mut clock = Clock::default();
        clock.start();
        clock.pause();
        let before = clock.elapsed();
        std::thread::sleep(Duration::from_millis(25));
        assert_eq!(clock.elapsed(), before);
        clock.resume();
        assert!(clock.elapsed() >= before);
    }
}
