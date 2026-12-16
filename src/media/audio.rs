use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use anyhow::{Result, anyhow};
use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};
use cpal::{ErrorKind, SampleFormat};
use ffmpeg::codec;
use ffmpeg::format::{self, Sample, sample::Type as SampleType};
use ffmpeg::media::Type;
use ffmpeg::software::resampling::Context as Resampler;
use ffmpeg::{ChannelLayout, Rational, frame};
use ffmpeg_next as ffmpeg;

use crate::media::source::{decode_next, timestamp_seconds};
use crate::mutex_ext::MutexExt as _;

const OUTPUT_CHANNELS: usize = 2;
const BUFFER_SECONDS: f64 = 0.4;
// shortcut: later sound after a longer gap plays early, raise it if such clips appear.
const MAXIMUM_LEADING_SILENCE_SECONDS: f64 = 60.0;
const NO_OUTPUT: u32 = 0;
const OUTPUT_RETRY_DELAY: Duration = Duration::from_millis(500);

struct Ring {
    samples: VecDeque<f32>,
    base_seconds: f64,
    consumed_samples: u64,
    latency_seconds: f64,
    generation: u64,
    seek: Option<(f64, u64)>,
    quit: bool,
}

struct Shared {
    ring: Mutex<Ring>,
    wake: Condvar,
    playing: AtomicBool,
    enabled: AtomicBool,
    volume_bits: AtomicU32,
    sample_rate: AtomicU32,
    output_opened: AtomicBool,
}

impl Shared {
    fn new() -> Self {
        Self {
            ring: Mutex::new(Ring {
                samples: VecDeque::new(),
                base_seconds: 0.0,
                consumed_samples: 0,
                latency_seconds: 0.0,
                generation: 0,
                seek: Some((0.0, 0)),
                quit: false,
            }),
            wake: Condvar::new(),
            playing: AtomicBool::new(false),
            enabled: AtomicBool::new(true),
            volume_bits: AtomicU32::new(0.8f32.to_bits()),
            sample_rate: AtomicU32::new(NO_OUTPUT),
            output_opened: AtomicBool::new(false),
        }
    }

    fn ring(&self) -> MutexGuard<'_, Ring> {
        self.ring.lock_ignoring_poison()
    }
}

pub struct AudioPlayer {
    shared: Arc<Shared>,
}

impl AudioPlayer {
    pub fn open(path: PathBuf) -> Self {
        let shared = Arc::new(Shared::new());
        thread::spawn({
            let shared = shared.clone();
            move || {
                run(&shared, &path).ok();
            }
        });
        Self { shared }
    }

    pub fn seek(&self, seconds: f64) {
        let mut ring = self.shared.ring();
        ring.generation += 1;
        ring.samples.clear();
        ring.base_seconds = seconds;
        ring.consumed_samples = 0;
        ring.seek = Some((seconds, ring.generation));
        self.shared.wake.notify_all();
    }

    pub fn set_playing(&self, playing: bool) {
        self.shared.playing.store(playing, Ordering::SeqCst);
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.shared.enabled.store(enabled, Ordering::SeqCst);
    }

    pub fn set_volume(&self, volume: f32) {
        self.shared
            .volume_bits
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::SeqCst);
    }

    pub fn take_output_opened(&self) -> bool {
        self.shared.output_opened.swap(false, Ordering::SeqCst)
    }

    pub fn position(&self) -> Option<f64> {
        let rate = self.shared.sample_rate.load(Ordering::SeqCst);
        let ring = self.shared.ring();
        (rate != NO_OUTPUT && ring.consumed_samples > 0 && !ring.samples.is_empty()).then(|| {
            ring.base_seconds
                + ring.consumed_samples as f64 / (f64::from(rate) * OUTPUT_CHANNELS as f64)
                - ring.latency_seconds
        })
    }
}

impl Drop for AudioPlayer {
    fn drop(&mut self) {
        self.set_playing(false);
        self.shared.ring().quit = true;
        self.shared.wake.notify_all();
    }
}

struct AudioSource {
    input: format::context::Input,
    stream_index: usize,
    time_base: Rational,
    decoder: ffmpeg::decoder::Audio,
}

impl AudioSource {
    fn open(path: &Path) -> Result<Self> {
        let input = format::input(path)?;
        let stream = input
            .streams()
            .best(Type::Audio)
            .ok_or_else(|| anyhow!("no audio stream"))?;
        let stream_index = stream.index();
        let time_base = stream.time_base();
        let decoder = codec::context::Context::from_parameters(stream.parameters())?
            .decoder()
            .audio()?;
        Ok(Self {
            input,
            stream_index,
            time_base,
            decoder,
        })
    }

    fn seek_seconds(&mut self, seconds: f64) {
        let target = (seconds.max(0.0) * f64::from(ffmpeg::ffi::AV_TIME_BASE)) as i64;
        self.input.seek(target, ..target).ok();
        self.decoder.flush();
    }

    fn seconds_of(&self, frame: &frame::Audio) -> Option<f64> {
        frame
            .pts()
            .map(|timestamp| timestamp_seconds(timestamp, self.time_base))
    }

    fn next_frame(&mut self) -> Option<frame::Audio> {
        let mut decoded = frame::Audio::empty();
        decode_next(
            &mut self.input,
            self.stream_index,
            &mut self.decoder,
            &mut decoded,
        )
        .is_ok_and(|received| received)
        .then_some(decoded)
    }
}

fn run(shared: &Arc<Shared>, path: &Path) -> Result<()> {
    let mut source = AudioSource::open(path)?;
    loop {
        match open_output(shared) {
            Ok((_stream, output_rate)) => decode_loop(shared, &mut source, output_rate)?,
            Err(error) => eprintln!("failed to open the audio output: {error:#}"),
        }
        let ring = shared.ring();
        if ring.quit {
            return Ok(());
        }
        drop(shared.wake.wait_timeout(ring, OUTPUT_RETRY_DELAY));
    }
}

fn open_output(shared: &Arc<Shared>) -> Result<(cpal::Stream, u32)> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or_else(|| anyhow!("no audio output device"))?;
    let supported = device.default_output_config()?;
    if supported.sample_format() != SampleFormat::F32 {
        return Err(anyhow!("unsupported output sample format"));
    }
    let output_rate = supported.sample_rate();
    let output_channels = usize::from(supported.channels());
    shared.sample_rate.store(output_rate, Ordering::SeqCst);
    let callback_shared = shared.clone();
    let error_shared = shared.clone();
    let stream = device.build_output_stream(
        supported.config(),
        move |buffer: &mut [f32], callback| {
            let timestamp = callback.timestamp();
            let until_heard = timestamp.playback.duration_since(timestamp.callback);
            let buffer_seconds = (buffer.len() / output_channels) as f64 / f64::from(output_rate);
            fill_buffer(
                &callback_shared,
                buffer,
                output_channels,
                until_heard.as_secs_f64() + buffer_seconds,
            );
        },
        move |error| {
            eprintln!("audio output error: {error}");
            let still_running = matches!(
                error.kind(),
                ErrorKind::Xrun | ErrorKind::RealtimeDenied | ErrorKind::DeviceChanged
            );
            if !still_running {
                error_shared.sample_rate.store(NO_OUTPUT, Ordering::SeqCst);
            }
        },
        None,
    )?;
    stream.play()?;
    shared.output_opened.store(true, Ordering::SeqCst);
    Ok((stream, output_rate))
}

fn decode_loop(shared: &Shared, source: &mut AudioSource, output_rate: u32) -> Result<()> {
    let decoder = &source.decoder;
    let layout = if decoder.channel_layout().is_empty() {
        ChannelLayout::default(i32::from(decoder.channels()))
    } else {
        decoder.channel_layout()
    };
    let input_rate = decoder.rate().max(1) as usize;
    let output_format = Sample::F32(SampleType::Packed);
    let mut resampler = Resampler::get(
        decoder.format(),
        layout,
        decoder.rate(),
        output_format,
        ChannelLayout::STEREO,
        output_rate,
    )?;
    let capacity = (f64::from(output_rate) * OUTPUT_CHANNELS as f64 * BUFFER_SECONDS) as usize;
    let mut generation = 0;
    let mut trim_until: Option<f64> = None;
    let mut ended = false;
    loop {
        {
            let mut ring = shared.ring();
            loop {
                if ring.quit || shared.sample_rate.load(Ordering::SeqCst) == NO_OUTPUT {
                    return Ok(());
                }
                if let Some((seconds, new_generation)) = ring.seek.take() {
                    generation = new_generation;
                    trim_until = Some(seconds);
                    ended = false;
                    drop(ring);
                    source.seek_seconds(seconds);
                    ring = shared.ring();
                    continue;
                }
                if !ended && ring.samples.len() < capacity {
                    break;
                }
                ring = shared
                    .wake
                    .wait_timeout(ring, Duration::from_millis(20))
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .0;
            }
        }
        let Some(decoded) = source.next_frame() else {
            ended = true;
            continue;
        };
        let start_seconds = source.seconds_of(&decoded);
        let pending = resampler
            .delay()
            .map_or(0, |delay| usize::try_from(delay.output).unwrap_or(0));
        let room = (decoded.samples() * output_rate as usize).div_ceil(input_rate) + pending + 1;
        let mut converted = frame::Audio::new(output_format, room, ChannelLayout::STEREO);
        if resampler.run(&decoded, &mut converted).is_err() || converted.samples() == 0 {
            continue;
        }
        let mut samples: VecDeque<f32> = converted.plane::<f32>(0)
            [..converted.samples() * OUTPUT_CHANNELS]
            .iter()
            .copied()
            .collect();
        if let (Some(target), Some(start)) = (trim_until, start_seconds) {
            let frame_seconds = converted.samples() as f64 / f64::from(output_rate);
            if start + frame_seconds <= target {
                continue;
            }
            align_to_target(&mut samples, start - target, output_rate);
        }
        trim_until = None;
        let mut ring = shared.ring();
        if ring.generation == generation {
            ring.samples.extend(samples);
        }
    }
}

fn align_to_target(samples: &mut VecDeque<f32>, offset_seconds: f64, output_rate: u32) {
    let offset = (offset_seconds.abs().min(MAXIMUM_LEADING_SILENCE_SECONDS)
        * f64::from(output_rate)) as usize
        * OUTPUT_CHANNELS;
    if offset_seconds < 0.0 {
        samples.drain(..offset.min(samples.len()));
    } else {
        samples.resize(samples.len() + offset, 0.0);
        samples.rotate_right(offset);
    }
}

fn fill_buffer(shared: &Shared, buffer: &mut [f32], output_channels: usize, latency_seconds: f64) {
    let audible = shared.playing.load(Ordering::SeqCst) && shared.enabled.load(Ordering::SeqCst);
    if !audible {
        buffer.fill(0.0);
        return;
    }
    let volume = f32::from_bits(shared.volume_bits.load(Ordering::SeqCst));
    let mut ring = shared.ring();
    ring.latency_seconds = latency_seconds;
    for frame in buffer.chunks_mut(output_channels) {
        let (left, right) = match (ring.samples.pop_front(), ring.samples.pop_front()) {
            (Some(left), Some(right)) => {
                ring.consumed_samples += OUTPUT_CHANNELS as u64;
                (left, right)
            }
            _ => (0.0, 0.0),
        };
        for (channel, sample) in frame.iter_mut().enumerate() {
            *sample = if channel == 0 { left } else { right } * volume;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::thread::JoinHandle;

    use super::*;
    use crate::media::source::tests::{bundled_ffmpeg, damage_packets, temporary_clip};

    #[test]
    fn position_is_what_is_heard_and_none_once_the_audio_ran_out() {
        let shared = Shared::new();
        shared.sample_rate.store(48_000, Ordering::SeqCst);
        {
            let mut ring = shared.ring();
            ring.consumed_samples = 96_000;
            ring.samples.extend([0.0; 4]);
        }
        let audio = AudioPlayer {
            shared: Arc::new(shared),
        };
        assert_eq!(audio.position(), Some(1.0));
        audio.shared.ring().latency_seconds = 0.25;
        assert_eq!(audio.position(), Some(0.75));
        audio.shared.ring().samples.clear();
        assert_eq!(audio.position(), None);
    }

    const LEVEL_STEP: f32 = 0.08;

    fn staircase_clip(name: &str) -> PathBuf {
        let path = temporary_clip(&format!("{name}.mp4"));
        bundled_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "color=c=gray:s=160x90:r=30:d=10",
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=0.08*(1+floor(t))*sin(2*PI*1000*t):s=48000:d=10,pan=stereo|c0=c0|c1=c0",
            "-c:v",
            "libopenh264",
            "-g",
            "30",
            "-c:a",
            "aac",
            path.to_str().unwrap(),
        ]);
        path
    }

    struct Decoding {
        player: AudioPlayer,
        worker: Option<JoinHandle<()>>,
        rate: u32,
    }

    impl Drop for Decoding {
        fn drop(&mut self) {
            self.player.shared.ring().quit = true;
            self.player.shared.wake.notify_all();
            if let Some(worker) = self.worker.take() {
                worker.join().unwrap();
            }
        }
    }

    impl Decoding {
        fn start(path: &Path, rate: u32) -> Self {
            let shared = Arc::new(Shared::new());
            shared.sample_rate.store(rate, Ordering::SeqCst);
            let mut source = AudioSource::open(path).unwrap();
            let worker = thread::spawn({
                let shared = shared.clone();
                move || decode_loop(&shared, &mut source, rate).unwrap()
            });
            Self {
                player: AudioPlayer { shared },
                worker: Some(worker),
                rate,
            }
        }

        fn take(&self, seconds: f64) -> Vec<f32> {
            let wanted = (seconds * f64::from(self.rate)) as usize * OUTPUT_CHANNELS;
            let mut taken = Vec::with_capacity(wanted);
            let mut idle_rounds = 0;
            while taken.len() < wanted && idle_rounds < 60 {
                let mut ring = self.player.shared.ring();
                let count = (wanted - taken.len()).min(ring.samples.len());
                idle_rounds = if count == 0 { idle_rounds + 1 } else { 0 };
                taken.extend(ring.samples.drain(..count));
                drop(ring);
                thread::sleep(Duration::from_millis(5));
            }
            taken
        }
    }

    fn peak(samples: &[f32]) -> f32 {
        samples
            .iter()
            .fold(0.0, |peak, sample| peak.max(sample.abs()))
    }

    fn assert_second(samples: &[f32], second: u32) {
        let expected = LEVEL_STEP * (second + 1) as f32;
        let actual = peak(samples);
        assert!(
            (actual - expected).abs() < LEVEL_STEP / 2.0,
            "expected the sound of second {second} ({expected}), got {actual}"
        );
    }

    #[test]
    fn sound_after_a_seek_starts_at_the_target() {
        let path = staircase_clip("seek");
        let decoding = Decoding::start(&path, 48_000);
        assert_second(&decoding.take(0.2), 0);
        for (target, second) in [(5.3, 5), (2.6, 2), (8.1, 8), (0.0, 0)] {
            decoding.player.seek(target);
            assert_second(&decoding.take(0.2), second);
        }
        for step in 0..60 {
            decoding.player.seek(f64::from(step) * 0.1);
            if step % 7 == 0 {
                thread::sleep(Duration::from_millis(3));
            }
        }
        decoding.player.seek(6.3);
        assert_second(&decoding.take(0.3), 6);
        drop(decoding);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn sound_that_starts_after_the_picture_waits_for_its_time() {
        let path = temporary_clip("late.mp4");
        bundled_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "color=c=gray:s=160x90:r=30:d=3",
            "-itsoffset",
            "1",
            "-f",
            "lavfi",
            "-i",
            "sine=f=1000:r=48000:d=2",
            "-c:v",
            "libopenh264",
            "-c:a",
            "aac",
            path.to_str().unwrap(),
        ]);
        let decoding = Decoding::start(&path, 48_000);
        assert!(peak(&decoding.take(0.9)) < 0.01);
        assert!(peak(&decoding.take(0.3)) > 0.05);
        decoding.player.seek(0.5);
        assert!(peak(&decoding.take(0.4)) < 0.01);
        assert!(peak(&decoding.take(0.3)) > 0.05);
        drop(decoding);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn a_faster_device_still_plays_the_whole_clip() {
        let path = staircase_clip("rate");
        let decoding = Decoding::start(&path, 96_000);
        let samples = decoding.take(11.0);
        let seconds = samples.len() as f64 / (96_000.0 * OUTPUT_CHANNELS as f64);
        assert!((seconds - 10.0).abs() < 0.05, "{seconds}");
        assert_second(&samples[samples.len() - 96_000..], 9);
        decoding.player.seek(3.2);
        assert_second(&decoding.take(0.2), 3);
        drop(decoding);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn damaged_packets_do_not_end_the_sound() {
        let path = staircase_clip("damaged");
        damage_packets(&path, Type::Audio, 100..110);
        let decoding = Decoding::start(&path, 48_000);
        let samples = decoding.take(11.0);
        assert_second(&samples[samples.len() - 48_000..], 9);
        drop(decoding);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn decoding_stops_for_a_reopen_when_the_output_is_lost() {
        let path = staircase_clip("lost");
        let mut decoding = Decoding::start(&path, 48_000);
        decoding.take(0.1);
        decoding
            .player
            .shared
            .sample_rate
            .store(NO_OUTPUT, Ordering::SeqCst);
        decoding.worker.take().unwrap().join().unwrap();
        assert_eq!(decoding.player.position(), None);
        std::fs::remove_file(path).ok();
    }
}
