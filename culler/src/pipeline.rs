//! Decode pipeline: scheduling, caching, worker threads. Wired into the event loop by main (Task 11).

/// A decode request tagged with the generation that was current when it was stamped.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Request {
    pub index: usize,
    pub generation: u64,
}

/// Pure latest-wins scheduler. `generation` bumps once per navigation event.
#[derive(Clone, Copy, Debug, Default)]
pub struct Scheduler {
    // Exercised by `scheduler_tests` below; production staleness checks route
    // through `Pipeline`'s own `AtomicU64` generation counter instead (see
    // `Pipeline::spawn`/`bump`/`enqueue`), so this field is unread outside tests.
    #[allow(dead_code)]
    pub generation: u64,
}

impl Scheduler {
    // Test-only convenience constructor for `scheduler_tests`; `Pipeline`
    // tracks its own generation via `AtomicU64` rather than a `Scheduler`.
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self { generation: 0 }
    }

    /// Advance to a new generation (call once per navigation) and return it.
    // Test-only; see the `generation` field's doc comment above.
    #[allow(dead_code)]
    pub fn advance(&mut self) -> u64 {
        self.generation += 1;
        self.generation
    }

    /// Stamp a request for `index` with generation `gen` (typically `self.generation`).
    // Test-only; production stamps `Request` directly in `Pipeline::enqueue`.
    #[allow(dead_code)]
    pub fn request(&self, index: usize, r#gen: u64) -> Request {
        Request {
            index,
            generation: r#gen,
        }
    }

    /// True if a newer generation has been issued since this request was stamped.
    /// Checked at dequeue and at delivery.
    pub fn is_stale(req: &Request, current_gen: u64) -> bool {
        req.generation < current_gen
    }
}

/// Delivery-time freshness (spec §9/§12): a decoded result is safe to PAINT
/// iff it is for the shot currently shown AND it was not superseded by a
/// later navigation/toggle. Index alone is not enough — e.g. a `Z` toggle
/// bumps the generation and enqueues a `Full` request for the SAME index; a
/// still-in-flight OLD `Fit` decode for that index must not overwrite the
/// fresh `Full` paint just because the index still matches.
pub fn is_fresh_delivery(req: &Request, current_index: usize, current_gen: u64) -> bool {
    req.index == current_index && !Scheduler::is_stale(req, current_gen)
}

#[cfg(test)]
mod scheduler_tests {
    use super::*;

    #[test]
    fn a_request_is_fresh_until_a_newer_generation_is_issued() {
        let mut sch = Scheduler::new();
        let g = sch.advance();
        let r = sch.request(5, g);
        assert!(!Scheduler::is_stale(&r, sch.generation));
        let g2 = sch.advance();
        assert_eq!(g2, g + 1);
        assert!(Scheduler::is_stale(&r, sch.generation)); // superseded
    }

    #[test]
    fn a_batch_shares_one_generation_and_goes_stale_together() {
        let mut sch = Scheduler::new();
        let g = sch.advance();
        let a = sch.request(10, g);
        let b = sch.request(11, g);
        assert!(!Scheduler::is_stale(&a, sch.generation));
        assert!(!Scheduler::is_stale(&b, sch.generation));
        sch.advance();
        assert!(Scheduler::is_stale(&a, sch.generation));
        assert!(Scheduler::is_stale(&b, sch.generation));
    }

    #[test]
    fn generation_starts_at_zero() {
        let sch = Scheduler::new();
        assert_eq!(sch.generation, 0);
    }

    // I2: delivery-time freshness must check BOTH index and generation. A
    // stale-generation Fit decode for the current index (the Z-toggle case:
    // request_current bumps the generation and enqueues a Full request for
    // the same index; an in-flight OLD Fit for that index must not paint
    // over it) must read as not-fresh even though its index matches.
    #[test]
    fn is_fresh_delivery_true_for_same_index_and_current_generation() {
        let req = Request {
            index: 5,
            generation: 2,
        };
        assert!(is_fresh_delivery(&req, 5, 2));
    }

    #[test]
    fn is_fresh_delivery_false_for_same_index_but_stale_generation() {
        // The Z-toggle case: request stamped at generation 1, but a
        // subsequent navigation/toggle bumped the pipeline to generation 2
        // before this result was delivered.
        let req = Request {
            index: 5,
            generation: 1,
        };
        assert!(!is_fresh_delivery(&req, 5, 2));
    }

    #[test]
    fn is_fresh_delivery_false_for_different_index() {
        let req = Request {
            index: 4,
            generation: 2,
        };
        assert!(!is_fresh_delivery(&req, 5, 2));
    }
}

use culler_core::decode::{DecodedImage, TargetSize, decode_with_source_dims, embedded_thumbnail};
use std::collections::HashMap;
use std::sync::Arc;

struct CacheEntry {
    image: Arc<DecodedImage>,
    bytes: usize,
}

/// Memory-budgeted LRU of fit-size RGBA textures, keyed by shot index.
/// Full-resolution decodes never enter here (they go to `FullCache`).
pub struct LruCache {
    budget: usize,
    used: usize,
    order: Vec<usize>, // front = LRU, back = MRU
    map: HashMap<usize, CacheEntry>,
}

impl LruCache {
    pub fn new(budget: usize) -> Self {
        Self {
            budget,
            used: 0,
            order: Vec::new(),
            map: HashMap::new(),
        }
    }

    fn touch(&mut self, key: usize) {
        if let Some(pos) = self.order.iter().position(|&k| k == key) {
            self.order.remove(pos);
            self.order.push(key);
        }
    }

    pub fn get(&mut self, key: usize) -> Option<Arc<DecodedImage>> {
        if self.map.contains_key(&key) {
            self.touch(key);
            self.map.get(&key).map(|e| e.image.clone())
        } else {
            None
        }
    }

    pub fn put(&mut self, key: usize, image: Arc<DecodedImage>) {
        let bytes = image.rgba.len();
        if let Some(old) = self.map.remove(&key) {
            self.used -= old.bytes;
            if let Some(pos) = self.order.iter().position(|&k| k == key) {
                self.order.remove(pos);
            }
        }
        self.used += bytes;
        self.map.insert(key, CacheEntry { image, bytes });
        self.order.push(key);
        self.evict();
    }

    fn evict(&mut self) {
        while self.used > self.budget && self.order.len() > 1 {
            let lru = self.order.remove(0);
            if let Some(e) = self.map.remove(&lru) {
                self.used -= e.bytes;
            }
        }
    }

    pub fn contains(&self, key: usize) -> bool {
        self.map.contains_key(&key)
    }

    // Test-only convenience (cache_tests below): production code checks
    // `contains`/`get` directly and never needs the aggregate counts.
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    #[allow(dead_code)]
    pub fn used_bytes(&self) -> usize {
        self.used
    }
}

/// Indices to prefetch around `current`: current first, then +1,-1,+2,-2,... within [0,len).
/// Forward-biased because navigation usually goes right.
pub fn prefetch_set(current: usize, n: usize, len: usize) -> Vec<usize> {
    let mut out = Vec::new();
    if len == 0 {
        return out;
    }
    let current = current.min(len - 1);
    out.push(current);
    for d in 1..=n {
        if current + d < len {
            out.push(current + d);
        }
        if current >= d {
            out.push(current - d);
        }
    }
    out
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    use culler_core::decode::DecodedImage;
    use std::sync::Arc;

    fn img(bytes: usize) -> Arc<DecodedImage> {
        Arc::new(DecodedImage {
            w: 1,
            h: bytes as u32,
            rgba: vec![0u8; bytes],
        })
    }

    #[test]
    fn lru_evicts_least_recently_used_over_budget() {
        let mut c = LruCache::new(300);
        c.put(0, img(100));
        c.put(1, img(100));
        c.put(2, img(100));
        assert_eq!(c.len(), 3);
        assert!(c.get(0).is_some()); // touch 0 -> now MRU; 1 becomes LRU
        c.put(3, img(100)); // over budget -> evict LRU (1)
        assert!(c.contains(0));
        assert!(!c.contains(1));
        assert!(c.contains(2));
        assert!(c.contains(3));
        assert!(c.used_bytes() <= 300);
    }

    #[test]
    fn lru_get_absent_is_none() {
        let mut c = LruCache::new(100);
        assert!(c.get(42).is_none());
    }

    #[test]
    fn lru_put_same_key_updates_not_duplicates() {
        let mut c = LruCache::new(1000);
        c.put(7, img(100));
        c.put(7, img(200));
        assert_eq!(c.len(), 1);
        assert_eq!(c.used_bytes(), 200);
    }

    #[test]
    fn prefetch_is_forward_biased_and_clamped() {
        assert_eq!(prefetch_set(5, 2, 100), vec![5, 6, 4, 7, 3]);
        assert_eq!(prefetch_set(0, 2, 100), vec![0, 1, 2]); // clamp at start
        assert_eq!(prefetch_set(99, 2, 100), vec![99, 98, 97]); // clamp at end
        assert_eq!(prefetch_set(0, 3, 0), Vec::<usize>::new()); // empty set
    }
}

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};

/// A job for a worker. `req` carries the generation for latest-wins dropping.
pub struct DecodeRequest {
    pub req: Request,
    pub path: PathBuf,
    pub target: TargetSize,
    pub thumb_first: bool, // filmstrip: try embedded EXIF thumbnail for instant first paint
}

/// A decoded result handed back to the event loop.
pub struct DecodeResult {
    pub req: Request,
    pub target: TargetSize,
    pub image: Arc<DecodedImage>,
    /// The photo this result was decoded from.
    pub path: PathBuf,
    /// Full-resolution oriented size; `None` for the EXIF-thumbnail fast path
    /// and for placeholders (neither knows the real source size).
    pub source_dims: Option<(u32, u32)>,
}

/// Marshal straight-RGBA8 into a `slint::Image` (the ONLY such conversion in the app).
pub fn to_slint_image(img: &DecodedImage) -> Image {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(img.w, img.h);
    let bytes = buf.make_mut_bytes();
    let n = bytes.len().min(img.rgba.len());
    bytes[..n].copy_from_slice(&img.rgba[..n]);
    Image::from_rgba8(buf)
}

/// Worker pool + shared generation counter. Requests stamp the current generation;
/// stale ones are dropped at dequeue here and at delivery in `on_ready`.
pub struct Pipeline {
    tx: Sender<DecodeRequest>,
    pub generation: Arc<AtomicU64>,
}

impl Pipeline {
    /// Spawn `workers` decode threads. `on_ready` runs on a worker thread; it should
    /// re-check staleness and marshal onto the event loop via `invoke_from_event_loop`.
    pub fn spawn<F>(workers: usize, on_ready: F) -> Self
    where
        F: Fn(DecodeResult) + Send + Sync + 'static,
    {
        let (tx, rx) = channel::<DecodeRequest>();
        let rx = Arc::new(Mutex::new(rx));
        let generation = Arc::new(AtomicU64::new(0));
        let on_ready = Arc::new(on_ready);
        for _ in 0..workers.max(1) {
            let rx = rx.clone();
            let generation = generation.clone();
            let on_ready = on_ready.clone();
            std::thread::spawn(move || {
                loop {
                    let job = {
                        let guard = rx.lock().unwrap();
                        guard.recv()
                    };
                    let Ok(job) = job else { break }; // channel closed -> exit
                    // DROP AT DEQUEUE
                    if Scheduler::is_stale(&job.req, generation.load(Ordering::SeqCst)) {
                        continue;
                    }
                    // Filmstrip fast path: embedded EXIF thumbnail first, refined later.
                    if job.thumb_first
                        && let Some(t) = embedded_thumbnail(&job.path)
                    {
                        on_ready(DecodeResult {
                            req: job.req,
                            target: job.target,
                            image: Arc::new(t),
                            path: job.path.clone(),
                            source_dims: None,
                        });
                    }
                    match decode_with_source_dims(&job.path, job.target) {
                        Ok((img, dims)) => on_ready(DecodeResult {
                            req: job.req,
                            target: job.target,
                            image: Arc::new(img),
                            path: job.path.clone(),
                            source_dims: Some(dims),
                        }),
                        Err(e) => {
                            // I1 follow-up: placeholder only for the current shot
                            // (thumb_first=false); neighbor tiles keep their
                            // embedded thumbnail or grey rather than being blacked out.
                            if !job.thumb_first {
                                on_ready(DecodeResult {
                                    req: job.req,
                                    target: job.target,
                                    image: Arc::new(placeholder_image()),
                                    path: job.path.clone(),
                                    source_dims: None,
                                });
                            }
                            eprintln!("decode {:?} failed: {:?}", job.path, e);
                        }
                    }
                }
            });
        }
        Pipeline { tx, generation }
    }

    /// Bump the shared generation (call once per navigation) and return the new value.
    pub fn bump(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Enqueue a request stamped with the current generation.
    pub fn enqueue(&self, index: usize, path: PathBuf, target: TargetSize, thumb_first: bool) {
        let r#gen = self.generation.load(Ordering::SeqCst);
        let _ = self.tx.send(DecodeRequest {
            req: Request {
                index,
                generation: r#gen,
            },
            path,
            target,
            thumb_first,
        });
    }
}

/// Two-frame cache of full-resolution decodes (current + preloaded next), kept OUT
/// of the fit-size LRU so a ~180 MB RGBA decode never evicts prefetched neighbors
/// (§12). Keyed by (index, decode path) so a RAW/JPEG toggle never serves the
/// wrong source. Oldest-inserted is evicted first.
pub struct FullCache {
    cap: usize,
    /// Oldest first.
    entries: Vec<(usize, PathBuf, Arc<DecodedImage>)>,
}

impl FullCache {
    pub fn new(cap: usize) -> Self {
        Self {
            cap,
            entries: Vec::new(),
        }
    }

    /// The cached full decode of `path` at `index`, if any.
    pub fn get(&self, index: usize, path: &Path) -> Option<Arc<DecodedImage>> {
        self.entries
            .iter()
            .find(|(i, p, _)| *i == index && p == path)
            .map(|(_, _, img)| img.clone())
    }

    /// Insert as newest; replaces an existing (index, path) entry, else evicts
    /// the oldest at capacity.
    pub fn put(&mut self, index: usize, path: PathBuf, img: Arc<DecodedImage>) {
        self.entries
            .retain(|(i, p, _)| !(*i == index && *p == path));
        if self.cap > 0 && self.entries.len() >= self.cap {
            self.entries.remove(0);
        }
        self.entries.push((index, path, img));
    }

    /// Drop every entry whose index is not in `keep` (any path).
    pub fn retain_only(&mut self, keep: &[usize]) {
        self.entries.retain(|(i, _, _)| keep.contains(i));
    }
}

/// What the loupe shows right after a navigation while zoomed, before the new
/// photo's own decode lands: never the previous photo.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Interim {
    Full,
    Fit,
    Clear,
}

pub fn interim(full_cached: bool, fit_cached: bool) -> Interim {
    if full_cached {
        Interim::Full
    } else if fit_cached {
        Interim::Fit
    } else {
        Interim::Clear
    }
}

/// What `request_current` does to the loupe while zoomed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ZoomedPaint {
    /// Paint the cached full-res frame.
    Full,
    /// Paint the cached fit decode (soft until the full-res one lands).
    Fit,
    /// Blank the loupe: what is up is not this shot.
    Clear,
    /// Leave the screen alone: it already shows this shot.
    Keep,
}

/// The zoomed paint decision. `same`: the request is for the shot + file
/// already requested. `painted` / `showing_full`: the loupe holds an image of
/// that shot / its full-res frame (as last recorded). What is on screen counts
/// only when `same` — after a navigation it is the previous shot, however it
/// got there, so it is replaced or blanked, never kept.
pub fn zoomed_paint(i: Interim, same: bool, painted: bool, showing_full: bool) -> ZoomedPaint {
    let painted = same && painted;
    if painted && showing_full {
        return ZoomedPaint::Keep; // the sharpest image is already up
    }
    match i {
        Interim::Full => ZoomedPaint::Full,
        Interim::Fit => ZoomedPaint::Fit,
        Interim::Clear if painted => ZoomedPaint::Keep,
        Interim::Clear => ZoomedPaint::Clear,
    }
}

/// Shot indices whose full-res frames are worth holding (spec §3.6 memory
/// bound): the current one, plus the preload while zoomed. The delivery hop
/// drops any other full decode rather than let a late one evict these.
pub fn full_keep(cur: usize, preload: Option<usize>, zoomed: bool) -> Vec<usize> {
    let mut keep = vec![cur];
    if zoomed {
        keep.extend(preload);
    }
    keep
}

/// A decode result as seen by the delivery hop. `fresh` is the caller's
/// `is_fresh_delivery` result. `real`: a decode of the file itself
/// (`source_dims` known), not an EXIF thumbnail or a failed decode's
/// placeholder.
pub struct Delivery<'a> {
    pub index: usize,
    pub path: &'a Path,
    pub full: bool,
    pub fresh: bool,
    pub real: bool,
}

/// What the loupe is showing right now.
pub struct Shown<'a> {
    pub index: usize,
    pub path: &'a Path,
    pub zoomed: bool,
    pub showing_full: bool,
}

/// Whether a delivery may paint. Full ignores generation on purpose: an in-flight
/// preload that lands after the user navigated onto it paints rather than being
/// decoded twice — but only once (an R5 duplicate's second result would be a
/// second ~180 MB marshal of the frame already up), and never a failed decode's
/// placeholder over a good fit. Fit keeps the I2 freshness rule and never
/// overwrites a Full frame already on screen; a stale Fit paints only if it is
/// the shown shot's own real decode (it replaces an EXIF-thumbnail interim).
pub fn should_paint(d: &Delivery, now: &Shown) -> bool {
    let shown = d.index == now.index && d.path == now.path;
    if d.full {
        d.real && now.zoomed && shown && !now.showing_full
    } else if d.fresh {
        !(now.zoomed && now.showing_full)
    } else {
        d.real && shown && !now.showing_full
    }
}

/// Whether a full-res delivery may enter `FullCache`: a real decode (a cached
/// placeholder would be served forever and never retried) of a shot in the
/// keep-set (R8).
pub fn cache_full(d: &Delivery, keep: &[usize]) -> bool {
    d.full && d.real && keep.contains(&d.index)
}

/// What `request_current` does to the mini-map while zoomed. It only ever
/// shows a fit-size decode: the full-res frame would be a second ~180 MB
/// texture (and an aliased one) for a 168 px thumbnail.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MiniMapPaint {
    /// Show this shot's cached fit decode.
    Fit,
    /// Leave it: it already holds this shot's fit, or nothing.
    Keep,
    /// Empty it until this shot's fit decode lands.
    Clear,
}

/// `same` / `painted` as for `zoomed_paint`, read before this request paints:
/// while this shot is up, every paint of it also set the mini-map to its fit
/// (or left it empty), so keeping it is safe; after a navigation it holds the
/// previous shot's.
pub fn minimap_paint(fit_cached: bool, same: bool, painted: bool) -> MiniMapPaint {
    if fit_cached {
        MiniMapPaint::Fit
    } else if same && painted {
        MiniMapPaint::Keep
    } else {
        MiniMapPaint::Clear
    }
}

#[cfg(test)]
mod full_cache_tests {
    use super::*;
    use std::path::Path;

    fn img() -> Arc<DecodedImage> {
        Arc::new(DecodedImage {
            w: 1,
            h: 1,
            rgba: vec![0; 4],
        })
    }

    #[test]
    fn full_cache_misses_on_other_path() {
        let mut c = FullCache::new(2);
        c.put(3, PathBuf::from("a.jpg"), img());
        assert!(c.get(3, Path::new("a.jpg")).is_some());
        assert!(c.get(3, Path::new("a.raf")).is_none());
        assert!(c.get(4, Path::new("a.jpg")).is_none());
    }

    #[test]
    fn full_cache_evicts_oldest_at_cap() {
        let mut c = FullCache::new(2);
        c.put(1, PathBuf::from("1.jpg"), img());
        c.put(2, PathBuf::from("2.jpg"), img());
        c.put(3, PathBuf::from("3.jpg"), img());
        assert!(c.get(1, Path::new("1.jpg")).is_none());
        assert!(c.get(2, Path::new("2.jpg")).is_some());
        assert!(c.get(3, Path::new("3.jpg")).is_some());
        // Re-put counts as newest: 2 survives the next insert, 3 goes.
        c.put(2, PathBuf::from("2.jpg"), img());
        c.put(4, PathBuf::from("4.jpg"), img());
        assert!(c.get(3, Path::new("3.jpg")).is_none());
        assert!(c.get(2, Path::new("2.jpg")).is_some());
        assert!(c.get(4, Path::new("4.jpg")).is_some());
    }

    #[test]
    fn retain_only_drops_others() {
        let mut c = FullCache::new(2);
        c.put(1, PathBuf::from("1.jpg"), img());
        c.put(2, PathBuf::from("2.jpg"), img());
        c.retain_only(&[2, 9]);
        assert!(c.get(1, Path::new("1.jpg")).is_none());
        assert!(c.get(2, Path::new("2.jpg")).is_some());
    }

    #[test]
    fn interim_prefers_full_then_fit() {
        assert_eq!(interim(true, true), Interim::Full);
        assert_eq!(interim(true, false), Interim::Full);
        assert_eq!(interim(false, true), Interim::Fit);
    }

    #[test]
    fn interim_clears_when_nothing_cached() {
        assert_eq!(interim(false, false), Interim::Clear);
    }

    #[test]
    fn zoomed_paint_never_keeps_another_shots_image() {
        // Navigation (`!same`): whatever is up — even a full frame — is the
        // previous shot's, so it is replaced or blanked.
        for (painted, full) in [(false, false), (true, false), (true, true)] {
            assert_eq!(
                zoomed_paint(Interim::Clear, false, painted, full),
                ZoomedPaint::Clear
            );
            assert_eq!(
                zoomed_paint(Interim::Fit, false, painted, full),
                ZoomedPaint::Fit
            );
            assert_eq!(
                zoomed_paint(Interim::Full, false, painted, full),
                ZoomedPaint::Full
            );
        }
    }

    #[test]
    fn zoomed_paint_blanks_a_stale_screen_on_the_same_request() {
        // The review repro: unzoomed nav to B with no fit cached leaves A up
        // (`same` but not `painted`); Z / + / wheel must blank, not zoom A.
        assert_eq!(
            zoomed_paint(Interim::Clear, true, false, false),
            ZoomedPaint::Clear
        );
        // Stale `showing_full` without `painted` is not trusted either.
        assert_eq!(
            zoomed_paint(Interim::Clear, true, false, true),
            ZoomedPaint::Clear
        );
    }

    #[test]
    fn zoomed_paint_keeps_this_shot_when_nothing_better_is_cached() {
        // E.g. Z on a shot whose fit is up but already left the LRU.
        assert_eq!(
            zoomed_paint(Interim::Clear, true, true, false),
            ZoomedPaint::Keep
        );
        // Its full frame is up: never re-marshal it or downgrade to the fit.
        for i in [Interim::Full, Interim::Fit, Interim::Clear] {
            assert_eq!(zoomed_paint(i, true, true, true), ZoomedPaint::Keep);
        }
        // A fit is up but a full frame is cached: upgrade.
        assert_eq!(
            zoomed_paint(Interim::Full, true, true, false),
            ZoomedPaint::Full
        );
    }

    #[test]
    fn full_keep_is_current_plus_preload_only_while_zoomed() {
        assert_eq!(full_keep(5, Some(6), true), vec![5, 6]);
        assert_eq!(full_keep(5, None, true), vec![5]);
        assert_eq!(full_keep(5, Some(6), false), vec![5]);
        assert_eq!(full_keep(5, None, false), vec![5]);
    }

    /// A real decode (source size known).
    fn d<'a>(index: usize, path: &'a str, full: bool, fresh: bool) -> Delivery<'a> {
        Delivery {
            index,
            path: Path::new(path),
            full,
            fresh,
            real: true,
        }
    }

    /// An EXIF thumbnail or a failed decode's placeholder.
    fn not_real<'a>(index: usize, path: &'a str, full: bool, fresh: bool) -> Delivery<'a> {
        Delivery {
            real: false,
            ..d(index, path, full, fresh)
        }
    }

    fn now<'a>(index: usize, path: &'a str, zoomed: bool, showing_full: bool) -> Shown<'a> {
        Shown {
            index,
            path: Path::new(path),
            zoomed,
            showing_full,
        }
    }

    #[test]
    fn full_paints_for_current_path_even_if_generation_old() {
        // fresh = false models a preload from an older generation.
        assert!(should_paint(
            &d(5, "5.jpg", true, false),
            &now(5, "5.jpg", true, false)
        ));
    }

    #[test]
    fn full_never_paints_when_not_zoomed_or_other_index_or_path() {
        let n = now(5, "5.jpg", true, false);
        assert!(!should_paint(
            &d(5, "5.jpg", true, true),
            &now(5, "5.jpg", false, false)
        ));
        assert!(!should_paint(&d(6, "5.jpg", true, true), &n));
        assert!(!should_paint(&d(5, "5.raf", true, true), &n));
    }

    #[test]
    fn fit_paints_when_fresh_unless_full_already_shown() {
        assert!(should_paint(
            &d(5, "5.jpg", false, true),
            &now(5, "5.jpg", false, false)
        ));
        assert!(should_paint(
            &d(5, "5.jpg", false, true),
            &now(5, "5.jpg", true, false)
        ));
        assert!(!should_paint(
            &d(5, "5.jpg", false, true),
            &now(5, "5.jpg", true, true)
        ));
        // showing_full while not zoomed is stale state; Fit still paints.
        assert!(should_paint(
            &d(5, "5.jpg", false, true),
            &now(5, "5.jpg", false, true)
        ));
    }

    #[test]
    fn duplicate_full_does_not_repaint() {
        // The R5 duplicate request (flipping onto an in-flight preload): its
        // second result is the frame already up — no second ~180 MB marshal.
        for fresh in [false, true] {
            assert!(!should_paint(
                &d(5, "5.jpg", true, fresh),
                &now(5, "5.jpg", true, true)
            ));
        }
    }

    #[test]
    fn failed_full_never_paints_or_caches() {
        // A failed full decode's placeholder must not cover a good fit, nor
        // be cached (it would be served forever, never retried).
        let failed = not_real(5, "5.jpg", true, true);
        assert!(!should_paint(&failed, &now(5, "5.jpg", true, false)));
        assert!(!cache_full(&failed, &[5, 6]));
    }

    #[test]
    fn cache_full_keeps_real_frames_in_the_keep_set_only() {
        assert!(cache_full(&d(5, "5.jpg", true, false), &[5, 6]));
        assert!(cache_full(&d(6, "6.jpg", true, true), &[5, 6]));
        // R8: a late full decode outside the keep-set is dropped.
        assert!(!cache_full(&d(7, "7.jpg", true, true), &[5, 6]));
        // Fit results go to the LRU, never here.
        assert!(!cache_full(&d(5, "5.jpg", false, true), &[5, 6]));
    }

    #[test]
    fn stale_fit_of_the_shown_shot_paints() {
        // The shown shot's own real fit decode that landed stale (e.g. the
        // prefetch job whose EXIF thumbnail is what the LRU served as the
        // interim): paint it over the ~160 px mush. I2-safe: it is this
        // shot's file and never replaces a full frame.
        assert!(should_paint(
            &d(5, "5.jpg", false, false),
            &now(5, "5.jpg", true, false)
        ));
        assert!(should_paint(
            &d(5, "5.jpg", false, false),
            &now(5, "5.jpg", false, false)
        ));
    }

    #[test]
    fn stale_fit_never_paints_another_shot_a_thumbnail_or_over_full() {
        let zoomed = now(5, "5.jpg", true, false);
        // I2: another shot, or another file of this shot (RAW toggle).
        assert!(!should_paint(&d(4, "4.jpg", false, false), &zoomed));
        assert!(!should_paint(&d(5, "5.raf", false, false), &zoomed));
        // A stale thumbnail or placeholder is never better than what is up.
        assert!(!should_paint(&not_real(5, "5.jpg", false, false), &zoomed));
        assert!(!should_paint(
            &not_real(5, "5.jpg", false, false),
            &now(5, "5.jpg", false, false)
        ));
        // Never over the full frame.
        assert!(!should_paint(
            &d(5, "5.jpg", false, false),
            &now(5, "5.jpg", true, true)
        ));
    }

    #[test]
    fn minimap_only_ever_shows_a_fit_of_this_shot() {
        for (same, painted) in [(false, false), (false, true), (true, false), (true, true)] {
            assert_eq!(minimap_paint(true, same, painted), MiniMapPaint::Fit);
        }
        // No fit cached: this shot already up keeps its own (fit or empty)
        // thumbnail; anything else is another shot's, so it is cleared —
        // never replaced by the full-res frame.
        assert_eq!(minimap_paint(false, true, true), MiniMapPaint::Keep);
        assert_eq!(minimap_paint(false, true, false), MiniMapPaint::Clear);
        assert_eq!(minimap_paint(false, false, true), MiniMapPaint::Clear);
        assert_eq!(minimap_paint(false, false, false), MiniMapPaint::Clear);
    }
}

#[cfg(test)]
mod marshal_tests {
    use super::*;
    use culler_core::decode::DecodedImage;

    #[test]
    fn to_slint_image_preserves_dimensions() {
        let d = DecodedImage {
            w: 4,
            h: 3,
            rgba: vec![0u8; 4 * 3 * 4],
        };
        let img = to_slint_image(&d);
        assert_eq!(img.size().width, 4);
        assert_eq!(img.size().height, 3);
    }

    // I1: a decode failure must still deliver SOMETHING to the loupe (spec §10
    // "corrupt/undecodable JPEG -> placeholder tile, still classifiable"), and
    // that tile must be visibly distinct from `grey_thumb`'s not-yet-decoded
    // mid-grey (128,128,128) so a failed decode reads differently from a
    // pending one.
    #[test]
    fn placeholder_image_is_distinct_and_valid() {
        let p = placeholder_image();
        assert_eq!(p.rgba.len(), (p.w as usize) * (p.h as usize) * 4);
        for px in p.rgba.as_chunks::<4>().0 {
            assert_eq!(px[3], 255, "placeholder must be fully opaque");
        }
        assert!(
            p.rgba[0] < 64,
            "placeholder must be a dark tile, not mid-grey"
        );
        assert_ne!(
            (p.rgba[0], p.rgba[1], p.rgba[2]),
            (128, 128, 128),
            "placeholder must differ from grey_thumb's not-yet-decoded grey"
        );
    }
}

/// A 1x1 grey placeholder image for filmstrip tiles not yet decoded.
pub fn grey_thumb() -> Image {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(1, 1);
    buf.make_mut_bytes().copy_from_slice(&[128, 128, 128, 255]);
    Image::from_rgba8(buf)
}

/// A small, visibly-distinct dark tile delivered when a decode fails (spec §10:
/// corrupt/undecodable JPEG, or a stem with only a RAW / no decodable preview,
/// must still yield a "placeholder tile, still classifiable" rather than the
/// loupe silently keeping the previous shot's photo). Deliberately near-black
/// (NOT `grey_thumb`'s mid-grey 128,128,128) so a failed decode reads as
/// visually distinct from a not-yet-decoded tile. Straight RGBA8, fully opaque.
pub fn placeholder_image() -> DecodedImage {
    const W: u32 = 2;
    const H: u32 = 2;
    let mut rgba = Vec::with_capacity((W * H * 4) as usize);
    for _ in 0..(W * H) {
        rgba.extend_from_slice(&[0x1a, 0x1a, 0x1a, 255]);
    }
    DecodedImage { w: W, h: H, rgba }
}
