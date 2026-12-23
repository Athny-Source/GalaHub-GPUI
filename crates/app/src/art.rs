//! Poster display (U8b): on-disk art from the U8a store (`posters/w342/<key>.jpg`
//! for posters, `posters/w780/<key>.jpg` for backdrops) plus a bounded
//! decoded-texture LRU.
//!
//! `img(path)` on a local `PathBuf` makes GPUI read + decode the file itself;
//! the decoded `RenderImage`s are held by our own [`ArtCache`] (an `ImageCache`
//! entity) so the memory budget is ours, not GPUI's unbounded asset store:
//! over [`TEXTURE_BUDGET_BYTES`] the least-recently-used texture is dropped
//! with `cx.drop_image`. A tile whose file is not on disk yet renders the
//! honest gradient placeholder — no invented art.
//!
//! The keys come from `db::art_keys_by_path` (hub.db `poster_cache` /
//! `backdrop_cache`, read-only): `library_items.path` -> TMDB image stem.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use galahub_core::db::ArtKeys;
use galahub_core::poster_store::{self, ArtKind};
use gpui_kit::{
    App, AppContext as _, Entity, ImageCache, ImageCacheError, ImageCacheItem, RenderImage,
    Resource, Window,
};

/// In-memory budget for decoded poster/backdrop textures (design range
/// 64-128 MB; a w342 poster decodes to ~0.7 MB BGRA, a w780 backdrop ~1.6 MB).
pub const TEXTURE_BUDGET_BYTES: u64 = 96 * 1024 * 1024;

/// `posters/w342/<key>.jpg` / `posters/w780/<key>.jpg` under `data_dir` iff the
/// file is really on disk. `None` = no art yet (honest placeholder tile).
pub fn art_file(data_dir: &Path, kind: ArtKind, key: &str) -> Option<PathBuf> {
    let rel = poster_store::rel_path(kind, key)?;
    let p = poster_store::posters_root(data_dir).join(rel);
    p.is_file().then_some(p)
}

/// The poster file for a `library_items.path`, if hub.db has an `ok` TMDB
/// `poster_cache` row for it AND the U8a store already holds the file.
pub fn poster_for(keys: &ArtKeys, data_dir: &Path, path: &str) -> Option<PathBuf> {
    let key = keys.posters.get(path)?;
    art_file(data_dir, ArtKind::Poster, key)
}

/// The backdrop file (w780) for a `library_items.path`, same rules.
pub fn backdrop_for(keys: &ArtKeys, data_dir: &Path, path: &str) -> Option<PathBuf> {
    let key = keys.backdrops.get(path)?;
    art_file(data_dir, ArtKind::Backdrop, key)
}

/// The poster file for an **explicit TMDB poster URL** (e.g. a recommendation's
/// `poster` column), iff the U8a store already holds `posters/w342/<stem>.jpg`.
/// The key is the URL's image stem ([`poster_store::key_from_url`]), so a
/// recommendation needs no hub.db `poster_cache` row to render. Non-TMDB URLs
/// and missing files yield `None` (honest placeholder).
pub fn poster_for_url(data_dir: &Path, url: &str) -> Option<PathBuf> {
    let key = poster_store::key_from_url(url)?;
    art_file(data_dir, ArtKind::Poster, &key)
}

/// Extracted local cover art for a local file path:
/// `posters/local/<sha1(path)[0..12]>.jpg` iff the file is really on disk.
/// `None` for URLs and when no frame was extracted yet (honest placeholder).
pub fn local_art_file(data_dir: &Path, path: &str) -> Option<PathBuf> {
    if path.contains("://") {
        return None;
    }
    let key = poster_store::local_key(path);
    let rel = poster_store::local_rel_path(&key)?;
    let p = poster_store::posters_root(data_dir).join(rel);
    p.is_file().then_some(p)
}

/// The lookup key an `ImageCache` uses for a GPUI `Resource`: the local path
/// for poster tiles (`Resource::Path`), the URI / embedded name otherwise.
fn resource_key(resource: &Resource) -> String {
    match resource {
        Resource::Path(p) => format!("path:{}", p.display()),
        Resource::Uri(uri) => format!("uri:{uri}"),
        Resource::Embedded(name) => format!("emb:{name}"),
    }
}

/// Byte-budgeted LRU bookkeeping for decoded textures (pure, unit-tested).
#[derive(Debug, Default)]
pub struct TextureLru {
    cap_bytes: u64,
    tick: u64,
    total: u64,
    map: HashMap<String, Entry>,
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    bytes: u64,
    used_at: u64,
}

#[allow(dead_code)] // cap/total/len/touch/forget: LRU surface used by tests + U8c stats
impl TextureLru {
    pub fn new(cap_bytes: u64) -> Self {
        Self { cap_bytes, ..Default::default() }
    }

    pub fn cap(&self) -> u64 {
        self.cap_bytes
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Mark `key` as just-used. Returns false when it is not cached.
    pub fn touch(&mut self, key: &str) -> bool {
        self.tick += 1;
        match self.map.get_mut(key) {
            Some(e) => {
                e.used_at = self.tick;
                true
            }
            None => false,
        }
    }

    /// Record a decoded texture of `bytes`. Returns the keys to evict (oldest
    /// use first, besides `key` itself; a texture larger than the whole budget
    /// is evicted immediately and never cached).
    pub fn record(&mut self, key: String, bytes: u64) -> Vec<String> {
        self.tick += 1;
        if let Some(old) = self.map.remove(&key) {
            self.total -= old.bytes;
        }
        if bytes > self.cap_bytes {
            return vec![key];
        }
        self.map.insert(key.clone(), Entry { bytes, used_at: self.tick });
        self.total += bytes;
        let mut evicted = Vec::new();
        while self.total > self.cap_bytes {
            let victim = self
                .map
                .iter()
                .filter(|(k, _)| **k != key)
                .min_by_key(|(_, e)| e.used_at)
                .map(|(k, _)| k.clone());
            match victim {
                Some(v) => {
                    if let Some(e) = self.map.remove(&v) {
                        self.total -= e.bytes;
                    }
                    evicted.push(v);
                }
                None => break,
            }
        }
        evicted
    }

    /// Forget a key (e.g. after the file changed on disk).
    pub fn forget(&mut self, key: &str) -> bool {
        match self.map.remove(key) {
            Some(e) => {
                self.total -= e.bytes;
                true
            }
            None => false,
        }
    }
}

/// GPUI `ImageCache` for poster art. Holds the in-flight / loaded
/// `ImageCacheItem`s keyed by resource and enforces [`TextureLru`] by dropping
/// the least-recently-used decoded image (`cx.drop_image`).
pub struct ArtCache {
    lru: TextureLru,
    items: HashMap<String, ImageCacheItem>,
}

impl ArtCache {
    pub fn new(cap_bytes: u64) -> Self {
        Self { lru: TextureLru::new(cap_bytes), items: HashMap::new() }
    }

    /// Create the app's cache entity (drops held images on release).
    pub fn new_entity(cap_bytes: u64, cx: &mut App) -> Entity<Self> {
        let e = cx.new(|_| Self::new(cap_bytes));
        cx.observe_release(&e, |cache, cx| {
            for (_, item) in std::mem::take(&mut cache.items) {
                if let Some(Ok(image)) = item.get() {
                    cx.drop_image(image, None);
                }
            }
        })
        .detach();
        e
    }

    /// Decoded textures currently held **and** their in-memory byte total. Both
    /// come from the same LRU source so they can never disagree: the old
    /// `held()` read `items.len()` while `held_bytes()` read the LRU, so a
    /// texture present in `items` but not yet recorded in the LRU (still
    /// `use_image`-pending) reported `"N held (0.0 MB)"` (A2-07).
    #[allow(dead_code)] // U8c: Settings cache stats line
    pub fn texture_stats(&self) -> (usize, u64) {
        (self.lru.len(), self.lru.total())
    }

    /// Decoded textures currently held (count) — derived from the LRU, the same
    /// source as [`ArtCache::held_bytes`] (A2-07).
    #[allow(dead_code)] // U8c: Settings cache stats line
    pub fn held(&self) -> usize {
        self.lru.len()
    }

    /// Decoded bytes currently held per the LRU (A2-07).
    #[allow(dead_code)] // U8c: Settings cache stats line
    pub fn held_bytes(&self) -> u64 {
        self.lru.total()
    }
}

#[cfg(test)]
impl ArtCache {
    /// Test seam: record a decoded texture in the LRU — exactly what [`ArtCache`]
    /// does as an `ImageCache` on a successful decode — without a GPUI
    /// `Window`/`App` (which the private `items` map would otherwise require).
    pub(crate) fn record_for_test(&mut self, key: &str, bytes: u64) {
        let _ = self.lru.record(key.to_string(), bytes);
    }
}

impl ImageCache for ArtCache {
    fn load(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        let key = resource_key(resource);
        let item = self
            .items
            .entry(key.clone())
            .or_insert_with(|| ImageCacheItem::new(resource, cx));
        let result = item.use_image(window);
        if let Some(Ok(image)) = &result {
            let size = image.size(0);
            let bytes = (size.width.0.max(0) as u64) * (size.height.0.max(0) as u64) * 4;
            let evicted = self.lru.record(key, bytes);
            for victim in evicted {
                if let Some(item) = self.items.remove(&victim)
                    && let Some(Ok(old)) = item.get()
                {
                    cx.drop_image(old, Some(window));
                }
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poster_url_lookup_uses_the_image_stem() {
        let dir = temp_dir("urlposter");
        std::fs::write(dir.join("posters").join("w342").join("8cdWjvZQUExUUTzyp4t6EDMubfO.jpg"), b"\xff\xd8\xff")
            .unwrap();
        assert_eq!(
            poster_for_url(&dir, "https://image.tmdb.org/t/p/w342/8cdWjvZQUExUUTzyp4t6EDMubfO.jpg"),
            Some(dir.join("posters").join("w342").join("8cdWjvZQUExUUTzyp4t6EDMubfO.jpg"))
        );
        // A w500 URL maps to the SAME w342 file (we store by image stem, not
        // size) — only a non-TMDB URL or an undownloaded stem is None.
        assert_eq!(
            poster_for_url(&dir, "https://image.tmdb.org/t/p/w500/8cdWjvZQUExUUTzyp4t6EDMubfO.jpg"),
            Some(dir.join("posters").join("w342").join("8cdWjvZQUExUUTzyp4t6EDMubfO.jpg"))
        );
        assert_eq!(poster_for_url(&dir, "https://example.com/x.jpg"), None);
        // TMDB URL whose file is not downloaded yet -> placeholder
        assert_eq!(poster_for_url(&dir, "https://image.tmdb.org/t/p/w342/notdownloaded.jpg"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lru_caches_under_budget_and_evicts_least_recently_used() {
        let mut lru = TextureLru::new(300);
        assert!(lru.record("a".into(), 100).is_empty());
        assert!(lru.record("b".into(), 100).is_empty());
        assert!(lru.record("c".into(), 100).is_empty());
        assert_eq!((lru.len(), lru.total()), (3, 300));
        // Touch "a" so "b" becomes the oldest.
        assert!(lru.touch("a"));
        assert!(!lru.touch("zz"));
        let evicted = lru.record("d".into(), 100);
        assert_eq!(evicted, vec!["b".to_string()]);
        assert_eq!((lru.len(), lru.total()), (3, 300));
        // Updating an existing key replaces its bytes, no double-charge.
        let evicted = lru.record("a".into(), 150);
        assert_eq!(evicted, vec!["c".to_string()], "150 over 300 evicts the oldest");
        assert_eq!((lru.len(), lru.total()), (2, 250));
    }

    #[test]
    fn lru_evicts_multiple_and_never_caches_oversize_textures() {
        let mut lru = TextureLru::new(250);
        lru.record("a".into(), 100);
        lru.record("b".into(), 100);
        let evicted = lru.record("c".into(), 200);
        assert_eq!(evicted.len(), 2, "both older textures freed");
        assert_eq!((lru.len(), lru.total()), (1, 200));
        let evicted = lru.record("huge".into(), 400);
        assert_eq!(evicted, vec!["huge".to_string()]);
        assert_eq!((lru.len(), lru.total()), (1, 200), "oversize is not cached");
        assert!(lru.forget("c"));
        assert!(!lru.forget("c"));
        assert_eq!(lru.total(), 0);
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("galahub_art_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("posters").join("w342")).unwrap();
        dir
    }

    #[test]
    fn art_file_requires_the_file_on_disk_under_the_u8a_layout() {
        let dir = temp_dir("layout");
        std::fs::write(dir.join("posters").join("w342").join("abc123.jpg"), b"\xff\xd8\xff").unwrap();
        assert_eq!(
            art_file(&dir, ArtKind::Poster, "abc123"),
            Some(dir.join("posters").join("w342").join("abc123.jpg"))
        );
        assert_eq!(art_file(&dir, ArtKind::Poster, "missing"), None, "no file = placeholder");
        assert_eq!(art_file(&dir, ArtKind::Backdrop, "abc123"), None, "w780 absent");
        assert_eq!(art_file(&dir, ArtKind::Poster, "../escape"), None, "bad key rejected");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn poster_lookup_uses_hub_keys_and_skips_rows_without_files() {
        let dir = temp_dir("lookup");
        std::fs::write(dir.join("posters").join("w342").join("k1.jpg"), b"\xff\xd8\xff").unwrap();
        let mut keys = ArtKeys::default();
        keys.posters.insert("nepu:1".into(), "k1".into());
        keys.posters.insert("nepu:2".into(), "k2".into());
        assert!(poster_for(&keys, &dir, "nepu:1").is_some());
        assert!(poster_for(&keys, &dir, "nepu:2").is_none(), "key known, file not fetched yet");
        assert!(poster_for(&keys, &dir, "unknown").is_none());
        assert!(backdrop_for(&keys, &dir, "nepu:1").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resource_keys_are_stable_per_variant() {
        let p = Resource::Path(PathBuf::from("D:/posters/w342/k.jpg").into());
        assert!(resource_key(&p).starts_with("path:"));
        assert_eq!(resource_key(&p), resource_key(&p));
        assert_ne!(
            resource_key(&Resource::Embedded("a".into())),
            resource_key(&Resource::Embedded("b".into()))
        );
    }

    #[test]
    fn local_art_file_is_the_hash_path_only_when_extracted() {
        let dir = temp_dir("localart");
        let path = "D:/media/unmatched.mkv";
        assert_eq!(local_art_file(&dir, path), None, "nothing extracted yet");
        let key = poster_store::local_key(path);
        let p = dir.join("posters").join("local").join(format!("{key}.jpg"));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, &[0xFFu8, 0xD8, 0xFF]).unwrap();
        assert_eq!(local_art_file(&dir, path), Some(p));
        assert_eq!(local_art_file(&dir, "D:/media/other.mkv"), None);
        assert_eq!(local_art_file(&dir, "https://example.com/x.mp4"), None, "urls never local art");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn held_and_held_bytes_share_one_source_and_never_desync() {
        // A2-07: the old held() read items.len() while held_bytes() read the LRU,
        // so a use_image-pending texture printed "N held (0.0 MB)". Both now read
        // the same LRU, so they cannot disagree.
        let mut cache = ArtCache::new(TEXTURE_BUDGET_BYTES);
        assert_eq!(cache.texture_stats(), (0, 0), "nothing decoded = 0 held / 0 bytes");
        cache.record_for_test("a", 1000);
        cache.record_for_test("b", 2000);
        assert_eq!(cache.held(), 2);
        assert_eq!(cache.held_bytes(), 3000);
        assert_eq!(
            cache.texture_stats(),
            (cache.held(), cache.held_bytes()),
            "texture_stats, held and held_bytes agree by construction"
        );
        // A held count of N implies N LRU entries, so bytes are never a spurious 0.
        assert_eq!(cache.held(), 2);
        assert!(cache.held_bytes() > 0);
    }
}
