use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use ffmpeg::format::Pixel;
use ffmpeg::software::scaling::Flags;
use ffmpeg_next as ffmpeg;
use gpui::{App, RenderImage};

use crate::media::convert::{FrameConverter, fit_within};
use crate::media::render_image::from_bgra;
use crate::media::source::VideoSource;
use crate::mutex_ext::MutexExt as _;

pub const PLAYER_TILE_COUNT: usize = 28;
pub const HOVER_TILE_COUNT: usize = 12;
const TILE_WIDTH: u32 = 192;
const TILE_HEIGHT: u32 = 108;

#[derive(Clone)]
pub struct Filmstrip {
    tiles: Arc<Mutex<Vec<Option<Arc<RenderImage>>>>>,
    finished: Arc<AtomicBool>,
}

impl Filmstrip {
    pub fn start(
        path: PathBuf,
        duration_seconds: f64,
        tile_count: usize,
        open: fn(&Path) -> anyhow::Result<VideoSource>,
    ) -> Self {
        let tiles = Arc::new(Mutex::new(vec![None; tile_count]));
        let finished = Arc::new(AtomicBool::new(false));
        thread::spawn({
            let tiles = tiles.clone();
            let finished = finished.clone();
            move || {
                fill(&path, duration_seconds, tiles, open);
                finished.store(true, Ordering::SeqCst);
            }
        });
        Self { tiles, finished }
    }

    pub fn tiles(&self) -> Vec<Option<Arc<RenderImage>>> {
        self.tiles.lock_ignoring_poison().clone()
    }

    pub fn tile_at(&self, fraction: f64) -> Option<Arc<RenderImage>> {
        let tiles = self.tiles();
        let index = ((fraction.clamp(0.0, 1.0) * tiles.len() as f64) as usize).min(tiles.len() - 1);
        tiles[index]
            .clone()
            .or_else(|| tiles.iter().flatten().next().cloned())
    }

    pub fn finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }

    pub fn release_images(&self, cx: &mut App) {
        for image in self.tiles().into_iter().flatten() {
            cx.drop_image(image, None);
        }
    }
}

fn fill(
    path: &Path,
    duration_seconds: f64,
    tiles: Arc<Mutex<Vec<Option<Arc<RenderImage>>>>>,
    open: fn(&Path) -> anyhow::Result<VideoSource>,
) {
    let Ok(mut source) = open(path) else {
        return;
    };
    let mut converter = FrameConverter::new(Pixel::BGRA, Flags::BILINEAR);
    let tile_count = tiles.lock_ignoring_poison().len();
    for index in 0..tile_count {
        let nobody_is_waiting = Arc::strong_count(&tiles) == 1;
        if nobody_is_waiting {
            return;
        }
        let position = duration_seconds * (index as f64 + 0.5) / tile_count as f64;
        if source.seek_seconds(position).is_err() {
            continue;
        }
        let Ok(Some(decoded)) = source.next_frame() else {
            continue;
        };
        let (width, height) =
            fit_within(decoded.width(), decoded.height(), TILE_WIDTH, TILE_HEIGHT);
        let image = converter
            .convert_packed(&decoded, width, height)
            .and_then(|bytes| from_bgra(width, height, bytes));
        if let Ok(image) = image {
            tiles.lock_ignoring_poison()[index] = Some(image);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn an_unreadable_clip_still_finishes() {
        let strip = Filmstrip::start(PathBuf::from("missing.mp4"), 10.0, 4, VideoSource::open);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !strip.finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(strip.finished());
        assert!(strip.tiles().iter().all(Option::is_none));
    }
}
