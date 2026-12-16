use std::collections::HashMap;
use std::sync::Arc;

use gpui::{
    App, Entity, ImageCache, ImageCacheError, RenderImage, Resource, RetainAllImageCache, Window,
};

const MAXIMUM_THUMBNAILS: usize = 400;

pub struct ThumbnailCache {
    images: Entity<RetainAllImageCache>,
    last_used: HashMap<Resource, u64>,
    loads: u64,
}

impl ThumbnailCache {
    pub fn new(cx: &mut App) -> Self {
        Self {
            images: RetainAllImageCache::new(cx),
            last_used: HashMap::new(),
            loads: 0,
        }
    }
}

impl ImageCache for ThumbnailCache {
    fn load(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        self.loads += 1;
        self.last_used.insert(resource.clone(), self.loads);
        let evicted = take_least_recent(&mut self.last_used, MAXIMUM_THUMBNAILS);
        self.images.update(cx, |images, cx| {
            if let Some(evicted) = evicted {
                images.remove(&evicted, window, cx);
            }
            images.load(resource, window, cx)
        })
    }
}

fn take_least_recent<K: Clone + Eq + std::hash::Hash>(
    last_used: &mut HashMap<K, u64>,
    maximum: usize,
) -> Option<K> {
    if last_used.len() <= maximum {
        return None;
    }
    let oldest = last_used
        .iter()
        .min_by_key(|(_, used)| **used)
        .map(|(key, _)| key.clone())?;
    last_used.remove(&oldest);
    Some(oldest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_least_recently_used_thumbnail_is_evicted() {
        let mut last_used = HashMap::from([("first", 4), ("second", 2), ("third", 3)]);
        assert_eq!(take_least_recent(&mut last_used, 3), None);
        assert_eq!(take_least_recent(&mut last_used, 2), Some("second"));
        assert_eq!(last_used.len(), 2);
    }
}
