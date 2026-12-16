use std::path::Path;

use anyhow::{Context as _, Result, anyhow};
use ffmpeg::codec::{self, threading};
use ffmpeg::format::{self, context::Input};
use ffmpeg::media::Type;
use ffmpeg::{Packet, Rational, frame};
use ffmpeg_next as ffmpeg;

use crate::library::ClipInfo;

pub struct VideoSource {
    input: Input,
    stream_index: usize,
    decoder: ffmpeg::decoder::Video,
    time_base: Rational,
    frame_rate: f32,
    codec_name: &'static str,
    audio_codec_name: &'static str,
    audio_kbps: u32,
    duration_seconds: f64,
}

impl VideoSource {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with(path, threading::Config::kind(threading::Type::Frame))
    }

    pub fn open_single_threaded(path: &Path) -> Result<Self> {
        Self::open_with(path, threading::Config::kind(threading::Type::None))
    }

    fn open_with(path: &Path, threading: threading::Config) -> Result<Self> {
        let mut input =
            format::input(path).with_context(|| format!("failed to open {}", path.display()))?;
        let stream = input
            .streams()
            .best(Type::Video)
            .ok_or_else(|| anyhow!("no video stream"))?;
        let stream_index = stream.index();
        let time_base = stream.time_base();
        let rate = stream.avg_frame_rate();
        let frame_rate = if rate.denominator() == 0 {
            0.0
        } else {
            rate.numerator() as f32 / rate.denominator() as f32
        };
        let codec_name = codec_display_name(stream.parameters().id());
        let (audio_codec_name, audio_kbps) =
            input
                .streams()
                .best(Type::Audio)
                .map_or(("None", 0), |audio| {
                    let parameters = audio.parameters();
                    let kbps = u32::try_from(parameters.bit_rate() / 1000).unwrap_or(0);
                    (audio_codec_display_name(parameters.id()), kbps)
                });
        let mut context = codec::context::Context::from_parameters(stream.parameters())?;
        context.set_threading(threading);
        let decoder = context.decoder().video()?;
        let duration_seconds = if input.duration() > 0 {
            input.duration() as f64 / f64::from(ffmpeg::ffi::AV_TIME_BASE)
        } else {
            measure_duration(&mut input, stream_index, time_base)?
        };
        Ok(Self {
            input,
            stream_index,
            decoder,
            time_base,
            frame_rate,
            codec_name,
            audio_codec_name,
            audio_kbps,
            duration_seconds,
        })
    }

    pub fn info(&self) -> ClipInfo {
        ClipInfo {
            width: self.decoder.width(),
            height: self.decoder.height(),
            frame_rate: self.frame_rate,
            duration_seconds: self.duration_seconds,
            codec: self.codec_name.to_string(),
            bitrate: u64::try_from(self.input.bit_rate()).unwrap_or(0),
            audio_codec: self.audio_codec_name.to_string(),
            audio_kbps: self.audio_kbps,
        }
    }

    pub fn seek_seconds(&mut self, seconds: f64) -> Result<()> {
        let target = (seconds.max(0.0) * f64::from(ffmpeg::ffi::AV_TIME_BASE)) as i64;
        self.input.seek(target, ..target)?;
        self.decoder.flush();
        Ok(())
    }

    pub fn discard_non_reference_frames(&mut self, discard: bool) {
        let policy = if discard {
            ffmpeg::ffi::AVDiscard::AVDISCARD_NONREF
        } else {
            ffmpeg::ffi::AVDiscard::AVDISCARD_DEFAULT
        };
        unsafe {
            (*self.decoder.as_mut_ptr()).skip_frame = policy;
        }
    }

    pub fn seconds_of(&self, frame: &frame::Video) -> Option<f64> {
        frame
            .pts()
            .map(|timestamp| timestamp_seconds(timestamp, self.time_base))
    }

    pub fn next_frame(&mut self) -> Result<Option<frame::Video>> {
        let mut decoded = frame::Video::empty();
        let received = decode_next(
            &mut self.input,
            self.stream_index,
            &mut self.decoder,
            &mut decoded,
        )?;
        Ok(received.then_some(decoded))
    }
}

pub fn decode_next(
    input: &mut Input,
    stream_index: usize,
    decoder: &mut ffmpeg::decoder::Opened,
    decoded: &mut ffmpeg::Frame,
) -> Result<bool> {
    loop {
        match decoder.receive_frame(decoded) {
            Ok(()) => return Ok(true),
            Err(ffmpeg::Error::Eof) => return Ok(false),
            Err(_) => {}
        }
        match read_packet(input, stream_index)? {
            // A damaged packet may cost a few frames, never the rest of the clip.
            Some(packet) => drop(decoder.send_packet(&packet)),
            None if decoder.send_eof().is_err() => return Ok(false),
            None => {}
        }
    }
}

pub fn timestamp_seconds(timestamp: i64, time_base: Rational) -> f64 {
    timestamp as f64 * f64::from(time_base.numerator()) / f64::from(time_base.denominator())
}

fn measure_duration(input: &mut Input, stream_index: usize, time_base: Rational) -> Result<f64> {
    let mut end = 0;
    while let Some(packet) = read_packet(input, stream_index)? {
        end = end.max(packet.pts().unwrap_or(0) + packet.duration());
    }
    input.seek(0, ..)?;
    Ok(timestamp_seconds(end, time_base))
}

fn codec_display_name(identifier: codec::Id) -> &'static str {
    match identifier {
        codec::Id::HEVC => "HEVC",
        codec::Id::H264 => "H.264",
        codec::Id::AV1 => "AV1",
        codec::Id::VP9 => "VP9",
        _ => "Video",
    }
}

fn audio_codec_display_name(identifier: codec::Id) -> &'static str {
    match identifier {
        codec::Id::AAC => "AAC",
        codec::Id::OPUS => "Opus",
        _ => "Audio",
    }
}

pub fn read_packet(input: &mut Input, stream_index: usize) -> Result<Option<Packet>> {
    loop {
        let mut packet = Packet::empty();
        match packet.read(input) {
            Ok(()) if packet.stream() == stream_index => return Ok(Some(packet)),
            Ok(()) | Err(ffmpeg::Error::InvalidData) => {}
            Err(ffmpeg::Error::Eof) => return Ok(None),
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(test)]
pub mod tests {
    use std::path::PathBuf;

    use super::*;

    pub fn bundled_ffmpeg(arguments: &[&str]) {
        let output = std::process::Command::new(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("third_party/ffmpeg/bin/ffmpeg.exe"),
        )
        .args(["-nostdin", "-v", "error", "-y"])
        .args(arguments)
        .output()
        .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    pub fn temporary_clip(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("replay-{}-{name}", std::process::id()))
    }

    pub fn damage_packets(path: &Path, kind: Type, packets: std::ops::Range<usize>) {
        let mut input = format::input(path).unwrap();
        let stream_index = input.streams().best(kind).unwrap().index();
        let mut spans = Vec::new();
        while let Some(packet) = read_packet(&mut input, stream_index).unwrap() {
            spans.push((packet.position() as usize, packet.size()));
        }
        drop(input);
        let mut bytes = std::fs::read(path).unwrap();
        for (position, size) in &spans[packets] {
            bytes[*position..position + size].fill(0xff);
        }
        std::fs::write(path, bytes).unwrap();
    }

    const PICTURE: &str = "testsrc2=s=320x180:r=30:d=4";

    fn last_frame_seconds(source: &mut VideoSource) -> f64 {
        let mut last = 0.0;
        while let Some(frame) = source.next_frame().unwrap() {
            last = source.seconds_of(&frame).unwrap_or(last);
        }
        last
    }

    #[test]
    fn damaged_video_packets_do_not_end_the_clip() {
        let path = temporary_clip("damaged-video.mp4");
        let target = path.to_str().unwrap();
        bundled_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            PICTURE,
            "-c:v",
            "libopenh264",
            "-g",
            "30",
            target,
        ]);
        damage_packets(&path, Type::Video, 40..45);
        let mut source = VideoSource::open(&path).unwrap();
        let last = last_frame_seconds(&mut source);
        drop(source);
        std::fs::remove_file(&path).ok();
        assert!(last > 3.9, "{last}");
    }

    #[test]
    fn a_clip_without_a_stored_length_is_measured() {
        let whole = temporary_clip("whole.mkv");
        let cut = temporary_clip("cut.mkv");
        let target = whole.to_str().unwrap();
        bundled_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            PICTURE,
            "-c:v",
            "libopenh264",
            "-g",
            "30",
            "-f",
            "matroska",
            "-live",
            "1",
            target,
        ]);
        let bytes = std::fs::read(&whole).unwrap();
        std::fs::write(&cut, &bytes[..bytes.len() * 3 / 4]).unwrap();
        let stored = format::input(&cut).unwrap().duration();
        let mut source = VideoSource::open(&cut).unwrap();
        let duration = source.info().duration_seconds;
        let last = last_frame_seconds(&mut source);
        drop(source);
        std::fs::remove_file(&whole).ok();
        std::fs::remove_file(&cut).ok();
        assert!(stored <= 0, "the fixture has a stored length: {stored}");
        assert!((1.0..4.0).contains(&duration), "{duration}");
        assert!((duration - last).abs() < 0.1, "{duration} {last}");
    }
}
