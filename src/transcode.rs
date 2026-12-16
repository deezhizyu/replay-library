use std::ffi::OsString;
use std::io::{BufRead as _, BufReader, Read as _};
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};

use crate::export_options::{AudioChoice, VideoCodec, stream_bytes};
use crate::mutex_ext::MutexExt as _;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const OVERSHOOT_SAFETY: f64 = 0.96;
const MAXIMUM_RATE_HEADROOM: f64 = 1.2;
const MAXIMUM_PASSES: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Encoder(&'static str);

impl Encoder {
    pub fn hardware(self) -> bool {
        !self.0.starts_with("lib")
    }
}

const CANDIDATES: [(VideoCodec, [Encoder; 4]); 3] = [
    (
        VideoCodec::Hevc,
        [
            Encoder("hevc_nvenc"),
            Encoder("hevc_amf"),
            Encoder("hevc_qsv"),
            Encoder("libkvazaar"),
        ],
    ),
    (
        VideoCodec::Av1,
        [
            Encoder("av1_nvenc"),
            Encoder("av1_amf"),
            Encoder("av1_qsv"),
            Encoder("libsvtav1"),
        ],
    ),
    (
        VideoCodec::H264,
        [
            Encoder("h264_nvenc"),
            Encoder("h264_amf"),
            Encoder("h264_qsv"),
            Encoder("libopenh264"),
        ],
    ),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Encoders {
    hevc: Option<Encoder>,
    av1: Option<Encoder>,
    h264: Option<Encoder>,
}

impl Encoders {
    pub fn for_codec(&self, codec: VideoCodec) -> Option<Encoder> {
        match codec {
            VideoCodec::Hevc => self.hevc,
            VideoCodec::Av1 => self.av1,
            VideoCodec::H264 => self.h264,
        }
    }
}

pub struct EncoderCatalog(Arc<Mutex<Option<Encoders>>>);

impl gpui::Global for EncoderCatalog {}

impl EncoderCatalog {
    pub fn start() -> Self {
        let slot = Arc::new(Mutex::new(None));
        thread::spawn({
            let slot = slot.clone();
            move || {
                let detected = detect_encoders();
                *slot.lock_ignoring_poison() = Some(detected);
            }
        });
        Self(slot)
    }

    pub fn encoders(&self) -> Option<Encoders> {
        *self.0.lock_ignoring_poison()
    }
}

pub fn ffmpeg_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|executable| {
            executable
                .parent()
                .map(|directory| directory.join("ffmpeg.exe"))
        })
        .unwrap_or_else(|| PathBuf::from("ffmpeg.exe"))
}

fn ffmpeg_command() -> Command {
    let mut command = Command::new(ffmpeg_path());
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

pub fn detect_encoders() -> Encoders {
    let handles: Vec<_> = CANDIDATES
        .iter()
        .map(|(codec, candidates)| {
            let codec = *codec;
            let candidates = *candidates;
            thread::spawn(move || {
                (
                    codec,
                    candidates
                        .into_iter()
                        .find(|encoder| encoder_works(encoder.0)),
                )
            })
        })
        .collect();
    let mut encoders = Encoders::default();
    for (codec, found) in handles.into_iter().filter_map(|handle| handle.join().ok()) {
        match codec {
            VideoCodec::Hevc => encoders.hevc = found,
            VideoCodec::Av1 => encoders.av1 = found,
            VideoCodec::H264 => encoders.h264 = found,
        }
    }
    encoders
}

fn encoder_works(name: &str) -> bool {
    ffmpeg_command()
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=640x360:r=30:d=0.2",
            "-frames:v",
            "3",
            "-c:v",
            name,
            "-f",
            "null",
            "-",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[derive(Clone, Debug)]
pub struct JobSpec {
    pub input: PathBuf,
    pub output: PathBuf,
    pub start_seconds: f64,
    pub duration_seconds: f64,
    pub width: u32,
    pub height: u32,
    pub frame_rate: u32,
    pub source_height: u32,
    pub source_frame_rate: f32,
    pub encoder: Encoder,
    pub codec: VideoCodec,
    pub audio: AudioChoice,
    pub video_kbps: u32,
    pub audio_kbps: u32,
    pub target_bytes: Option<u64>,
}

fn rate_arguments(encoder: &str, video_kbps: u32) -> Vec<String> {
    let maximum = (f64::from(video_kbps) * MAXIMUM_RATE_HEADROOM) as u32;
    let buffer = video_kbps * 2;
    let bitrate = format!("{video_kbps}k");
    let maximum = format!("{maximum}k");
    let buffer = format!("{buffer}k");
    let words: &[&str] = match encoder {
        name if name.ends_with("_amf") => &[
            "-rc", "vbr_peak", "-quality", "balanced", "-b:v", &bitrate, "-maxrate", &maximum,
        ],
        name if name.ends_with("_nvenc") => &[
            "-preset", "p5", "-rc", "vbr", "-b:v", &bitrate, "-maxrate", &maximum, "-bufsize",
            &buffer,
        ],
        name if name.ends_with("_qsv") => {
            &["-preset", "medium", "-b:v", &bitrate, "-maxrate", &maximum]
        }
        "libsvtav1" => &["-preset", "8", "-b:v", &bitrate],
        "libopenh264" => &["-rc_mode", "bitrate", "-b:v", &bitrate],
        _ => &["-b:v", &bitrate],
    };
    words.iter().map(|word| (*word).to_string()).collect()
}

fn audio_arguments(spec: &JobSpec) -> Vec<String> {
    let encoder = match spec.audio {
        AudioChoice::Aac => "aac",
        AudioChoice::Opus => "libopus",
    };
    vec![
        "-c:a".into(),
        encoder.into(),
        "-b:a".into(),
        format!("{}k", spec.audio_kbps),
    ]
}

fn video_filters(spec: &JobSpec) -> Option<String> {
    let mut filters = Vec::new();
    if spec.height != spec.source_height {
        filters.push(format!(
            "scale={}:{}:flags=bicubic",
            spec.width, spec.height
        ));
    }
    if spec.frame_rate != spec.source_frame_rate.round() as u32 {
        filters.push(format!("fps={}", spec.frame_rate));
    }
    (!filters.is_empty()).then(|| filters.join(","))
}

pub fn build_arguments(spec: &JobSpec, partial_output: &Path) -> Vec<OsString> {
    let mut arguments: Vec<OsString> = [
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-nostdin",
        "-progress",
        "pipe:1",
        "-nostats",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    let mut push = |words: Vec<String>| arguments.extend(words.into_iter().map(OsString::from));
    push(vec!["-ss".into(), format!("{:.3}", spec.start_seconds)]);
    arguments.push("-i".into());
    arguments.push(spec.input.as_os_str().to_owned());
    let mut push = |words: Vec<String>| arguments.extend(words.into_iter().map(OsString::from));
    push(vec![
        "-t".into(),
        format!("{:.3}", spec.duration_seconds),
        "-map".into(),
        "0:v:0".into(),
        "-map".into(),
        "0:a:0?".into(),
    ]);
    if let Some(filters) = video_filters(spec) {
        push(vec!["-vf".into(), filters]);
    }
    push(vec!["-c:v".into(), spec.encoder.0.into()]);
    push(rate_arguments(spec.encoder.0, spec.video_kbps));
    if spec.codec == VideoCodec::Hevc {
        push(vec!["-tag:v".into(), "hvc1".into()]);
    }
    if spec.codec == VideoCodec::H264 {
        // H.264 hardware encoders reject the 10-bit pictures of HDR recordings.
        push(vec!["-pix_fmt".into(), "yuv420p".into()]);
    }
    push(audio_arguments(spec));
    push(vec![
        "-movflags".into(),
        "+faststart".into(),
        "-f".into(),
        "mp4".into(),
    ]);
    arguments.push(partial_output.as_os_str().to_owned());
    arguments
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ProgressSnapshot {
    pub output_seconds: f64,
    pub speed: f64,
}

pub fn apply_progress_line(line: &str, snapshot: &mut ProgressSnapshot) -> bool {
    let Some((key, value)) = line.trim().split_once('=') else {
        return false;
    };
    match key {
        "out_time_us" | "out_time_ms" => {
            if let Ok(microseconds) = value.trim().parse::<i64>() {
                snapshot.output_seconds = (microseconds as f64 / 1_000_000.0).max(0.0);
            }
        }
        "speed" => {
            snapshot.speed = value
                .trim()
                .trim_end_matches('x')
                .trim()
                .parse()
                .unwrap_or(snapshot.speed)
        }
        "progress" => return true,
        _ => {}
    }
    false
}

pub fn next_pass_bitrate(
    pass: u32,
    video_kbps: u32,
    audio_bytes: u64,
    target_bytes: u64,
    actual_bytes: u64,
) -> Option<u32> {
    let target_video_bytes = target_bytes.saturating_sub(audio_bytes);
    let actual_video_bytes = actual_bytes.saturating_sub(audio_bytes);
    if pass >= MAXIMUM_PASSES || actual_bytes <= target_bytes || target_video_bytes == 0 {
        return None;
    }
    let shrink = target_video_bytes as f64 / actual_video_bytes as f64 * OVERSHOOT_SAFETY;
    Some((f64::from(video_kbps) * shrink).max(1.0) as u32)
}

#[derive(Clone, Debug, PartialEq)]
pub enum JobPhase {
    Running {
        fraction: f64,
        speed: f64,
        elapsed_seconds: f64,
        remaining_seconds: f64,
        pass: u32,
    },
    Done {
        bytes: u64,
        took_seconds: f64,
    },
    Failed(String),
    Cancelled,
}

fn partial_path(output: &Path) -> PathBuf {
    output.with_extension("mp4.part")
}

pub struct JobHandle {
    partial: PathBuf,
    phase: Arc<Mutex<JobPhase>>,
    cancelled: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
}

impl JobHandle {
    pub fn phase(&self) -> JobPhase {
        self.phase.lock_ignoring_poison().clone()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(mut child) = self.child.lock_ignoring_poison().take() {
            child.kill().ok();
            child.wait().ok();
        }
        std::fs::remove_file(&self.partial).ok();
    }
}

impl Drop for JobHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub fn start(spec: JobSpec) -> JobHandle {
    let handle = JobHandle {
        partial: partial_path(&spec.output),
        phase: Arc::new(Mutex::new(JobPhase::Running {
            fraction: 0.0,
            speed: 0.0,
            elapsed_seconds: 0.0,
            remaining_seconds: 0.0,
            pass: 1,
        })),
        cancelled: Arc::new(AtomicBool::new(false)),
        child: Arc::new(Mutex::new(None)),
    };
    let phase = handle.phase.clone();
    let cancelled = handle.cancelled.clone();
    let child = handle.child.clone();
    thread::spawn(move || {
        let outcome = run_passes(spec, &phase, &cancelled, &child);
        let mut phase = phase.lock_ignoring_poison();
        *phase = match outcome {
            _ if cancelled.load(Ordering::SeqCst) => JobPhase::Cancelled,
            Ok(done) => done,
            Err(error) => JobPhase::Failed(format!("{error:#}")),
        };
    });
    handle
}

fn run_passes(
    mut spec: JobSpec,
    phase: &Mutex<JobPhase>,
    cancelled: &AtomicBool,
    child_slot: &Mutex<Option<Child>>,
) -> Result<JobPhase> {
    let started = Instant::now();
    let partial = partial_path(&spec.output);
    let audio_bytes = stream_bytes(spec.audio_kbps, spec.duration_seconds);
    let mut pass = 1;
    loop {
        run_ffmpeg(&spec, &partial, phase, cancelled, child_slot, started, pass)?;
        if cancelled.load(Ordering::SeqCst) {
            std::fs::remove_file(&partial).ok();
            return Ok(JobPhase::Cancelled);
        }
        let bytes = std::fs::metadata(&partial)
            .context("the encoder produced no output file")?
            .len();
        let retry = spec.target_bytes.and_then(|target| {
            next_pass_bitrate(pass, spec.video_kbps, audio_bytes, target, bytes)
        });
        match retry {
            Some(kbps) => {
                spec.video_kbps = kbps;
                pass += 1;
            }
            None => {
                std::fs::rename(&partial, &spec.output)
                    .inspect_err(|_| {
                        std::fs::remove_file(&partial).ok();
                    })
                    .context("failed to move the finished file into place")?;
                return Ok(JobPhase::Done {
                    bytes,
                    took_seconds: started.elapsed().as_secs_f64(),
                });
            }
        }
    }
}

fn run_ffmpeg(
    spec: &JobSpec,
    partial: &Path,
    phase: &Mutex<JobPhase>,
    cancelled: &AtomicBool,
    child_slot: &Mutex<Option<Child>>,
    started: Instant,
    pass: u32,
) -> Result<()> {
    let mut command = ffmpeg_command();
    command
        .args(build_arguments(spec, partial))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut slot = child_slot.lock_ignoring_poison();
    if cancelled.load(Ordering::SeqCst) {
        return Ok(());
    }
    let mut child = command.spawn().context("failed to start ffmpeg")?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("ffmpeg has no output pipe"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("ffmpeg has no error pipe"))?;
    *slot = Some(child);
    drop(slot);
    let error_reader = thread::spawn(move || {
        let mut text = String::new();
        stderr.read_to_string(&mut text).ok();
        text
    });
    let mut snapshot = ProgressSnapshot::default();
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        if apply_progress_line(&line, &mut snapshot) {
            let fraction = (snapshot.output_seconds / spec.duration_seconds).clamp(0.0, 1.0);
            let remaining = if snapshot.speed > 0.0 {
                (spec.duration_seconds - snapshot.output_seconds).max(0.0) / snapshot.speed
            } else {
                0.0
            };
            *phase.lock_ignoring_poison() = JobPhase::Running {
                fraction,
                speed: snapshot.speed,
                elapsed_seconds: started.elapsed().as_secs_f64(),
                remaining_seconds: remaining,
                pass,
            };
        }
    }
    let status = loop {
        let mut slot = child_slot.lock_ignoring_poison();
        let Some(child) = slot.as_mut() else {
            return if cancelled.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(anyhow!("ffmpeg process vanished"))
            };
        };
        if let Some(status) = child.try_wait()? {
            *slot = None;
            break status;
        }
        drop(slot);
        thread::sleep(Duration::from_millis(20));
    };
    let messages = error_reader.join().unwrap_or_default();
    if cancelled.load(Ordering::SeqCst) {
        return Ok(());
    }
    if !status.success() {
        std::fs::remove_file(partial).ok();
        return Err(anyhow!(
            "ffmpeg failed: {}",
            messages.lines().last().unwrap_or("unknown error")
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> JobSpec {
        JobSpec {
            input: PathBuf::from("C:/clips/in.mp4"),
            output: PathBuf::from("D:/out/clip.mp4"),
            start_seconds: 12.3,
            duration_seconds: 19.5,
            width: 1920,
            height: 1080,
            frame_rate: 30,
            source_height: 1440,
            source_frame_rate: 59.94,
            encoder: Encoder("hevc_amf"),
            codec: VideoCodec::Hevc,
            audio: AudioChoice::Aac,
            video_kbps: 12_000,
            audio_kbps: 160,
            target_bytes: None,
        }
    }

    fn joined(spec: &JobSpec) -> String {
        build_arguments(spec, Path::new("D:/out/clip.mp4.part"))
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn arguments_seek_before_the_input_and_set_filters_and_encoder() {
        let text = joined(&spec());
        assert!(text.contains("-ss 12.300 -i C:/clips/in.mp4 -t 19.500"));
        assert!(text.contains("-vf scale=1920:1080:flags=bicubic,fps=30"));
        assert!(text.contains("-c:v hevc_amf -rc vbr_peak"));
        assert!(text.contains("-b:v 12000k -maxrate 14400k"));
        assert!(text.contains("-tag:v hvc1"));
        assert!(text.contains("-c:a aac -b:a 160k"));
        assert!(text.ends_with("-movflags +faststart -f mp4 D:/out/clip.mp4.part"));
    }

    #[test]
    fn unchanged_resolution_and_rate_add_no_filter() {
        let mut unchanged = spec();
        unchanged.height = 1440;
        unchanged.frame_rate = 60;
        unchanged.codec = VideoCodec::H264;
        unchanged.encoder = Encoder("libopenh264");
        let text = joined(&unchanged);
        assert!(!text.contains("-vf"));
        assert!(!text.contains("hvc1"));
        assert!(text.contains("-rc_mode bitrate"));
    }

    #[test]
    fn progress_blocks_are_parsed() {
        let mut snapshot = ProgressSnapshot::default();
        assert!(!apply_progress_line("out_time_us=5500000", &mut snapshot));
        assert!(!apply_progress_line("speed=11.4x", &mut snapshot));
        assert!(apply_progress_line("progress=continue", &mut snapshot));
        assert_eq!(
            snapshot,
            ProgressSnapshot {
                output_seconds: 5.5,
                speed: 11.4
            }
        );
        assert!(!apply_progress_line("speed=N/A", &mut snapshot));
        assert_eq!(snapshot.speed, 11.4);
    }

    #[test]
    fn overshoot_triggers_a_corrected_second_pass() {
        assert_eq!(next_pass_bitrate(1, 1_000, 0, 8_000_000, 7_900_000), None);
        assert_eq!(
            next_pass_bitrate(1, 1_000, 0, 8_000_000, 10_000_000),
            Some(768)
        );
        assert_eq!(
            next_pass_bitrate(2, 768, 0, 8_000_000, 8_400_000),
            Some(702)
        );
        assert_eq!(
            next_pass_bitrate(MAXIMUM_PASSES, 702, 0, 8_000_000, 8_400_000),
            None
        );
    }

    #[test]
    fn a_long_clip_fits_after_one_correction_because_sound_does_not_shrink() {
        let seconds = 600.0;
        let bytes = |kbps: u32| stream_bytes(kbps, seconds);
        let audio = bytes(64);
        let corrected = next_pass_bitrate(1, 150, audio, 8_000_000, audio + bytes(150)).unwrap();
        assert!(audio + bytes(corrected) <= 8_000_000);
        assert!(audio + bytes(corrected) > 7_500_000);
        assert_eq!(
            next_pass_bitrate(1, 150, 9_000_000, 8_000_000, 20_000_000),
            None
        );
    }

    #[test]
    fn h264_always_gets_eight_bit_pictures() {
        let mut high_dynamic_range = spec();
        assert!(!joined(&high_dynamic_range).contains("-pix_fmt"));
        high_dynamic_range.codec = VideoCodec::H264;
        assert!(joined(&high_dynamic_range).contains("-pix_fmt yuv420p"));
    }

    #[test]
    fn only_library_encoders_run_on_the_processor() {
        assert!(Encoder("h264_amf").hardware());
        assert!(!Encoder("libsvtav1").hardware());
    }

    #[test]
    fn a_job_cancelled_before_the_encoder_starts_leaves_the_output_alone() {
        let mut job = spec();
        job.output = std::env::temp_dir().join(format!("replay-cancel-{}.mp4", std::process::id()));
        std::fs::write(&job.output, b"older export").unwrap();
        std::fs::write(partial_path(&job.output), b"cut off").unwrap();
        let outcome = run_passes(
            job.clone(),
            &Mutex::new(JobPhase::Cancelled),
            &AtomicBool::new(true),
            &Mutex::new(None),
        )
        .unwrap();
        let kept = std::fs::read(&job.output).unwrap();
        let partial_left = partial_path(&job.output).exists();
        std::fs::remove_file(&job.output).ok();
        assert_eq!(outcome, JobPhase::Cancelled);
        assert_eq!(kept, b"older export");
        assert!(!partial_left);
    }
}
