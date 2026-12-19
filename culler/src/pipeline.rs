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
use culler_core::develop::develop_with_source_dims_while;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

/// Which image of a shot a decode is: the camera's own (its JPEG, or a RAW-only
/// shot's embedded preview) or our develop of its RAW. One RAW path yields both.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Source {
    Camera,
    Developed,
}

impl Source {
    pub fn other(self) -> Source {
        match self {
            Source::Camera => Source::Developed,
            Source::Developed => Source::Camera,
        }
    }
}

/// A cached image's identity: the shot and which of its images.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct CacheKey {
    pub index: usize,
    pub source: Source,
}

/// One decode, in priority order. `path` is the file to decode (`Developed`:
/// the RAW).
#[derive(Clone, Debug, PartialEq)]
pub struct Want {
    pub key: CacheKey,
    pub path: PathBuf,
    pub target: TargetSize,
    pub thumb_first: bool, // filmstrip: try embedded EXIF thumbnail for instant first paint
    /// `Developed` wants only: the shot's camera image (`request_for(shot, false, false).0`),
    /// decoded in place of the develop if it fails. `None` for `Camera` wants.
    pub fallback: Option<PathBuf>,
}

/// Full-resolution source size per decoded image (`DecodeResult::source_dims`).
/// Keyed by `CacheKey`, not path: a RAW's camera preview and its develop share
/// one path but not one size.
pub type DimsMap = HashMap<CacheKey, (u32, u32)>;

/// Neighbours prefetched each side of the current shot.
pub const PREFETCH_N: usize = 4;

/// The fit decode's bounding box.
pub const FIT_BOX: (u32, u32) = (1600, 1000);

struct CacheEntry {
    image: Arc<DecodedImage>,
    bytes: usize,
}

/// Memory-budgeted LRU of fit-size RGBA textures, keyed by shot index and source.
/// Full-resolution decodes never enter here (they go to `FullCache`).
pub struct LruCache {
    budget: usize,
    used: usize,
    order: Vec<CacheKey>, // front = LRU, back = MRU
    map: HashMap<CacheKey, CacheEntry>,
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

    fn touch(&mut self, key: CacheKey) {
        if let Some(pos) = self.order.iter().position(|&k| k == key) {
            self.order.remove(pos);
            self.order.push(key);
        }
    }

    pub fn get(&mut self, key: CacheKey) -> Option<Arc<DecodedImage>> {
        if self.map.contains_key(&key) {
            self.touch(key);
            self.map.get(&key).map(|e| e.image.clone())
        } else {
            None
        }
    }

    /// Like `get`, without refreshing recency.
    pub fn peek(&self, key: CacheKey) -> Option<Arc<DecodedImage>> {
        self.map.get(&key).map(|e| e.image.clone())
    }

    pub fn put(&mut self, key: CacheKey, image: Arc<DecodedImage>) {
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

    pub fn contains(&self, key: CacheKey) -> bool {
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

/// Shared by every test module in pipeline.rs and ui.rs.
#[cfg(test)]
pub(crate) mod test_keys {
    use super::*;

    pub(crate) const C: Source = Source::Camera;
    pub(crate) const D: Source = Source::Developed;

    pub(crate) fn k(index: usize, source: Source) -> CacheKey {
        CacheKey { index, source }
    }
}

#[cfg(test)]
mod cache_tests {
    use super::test_keys::*;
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
        c.put(k(0, C), img(100));
        c.put(k(1, C), img(100));
        c.put(k(2, C), img(100));
        assert_eq!(c.len(), 3);
        assert!(c.get(k(0, C)).is_some()); // touch 0 -> now MRU; 1 becomes LRU
        c.put(k(3, C), img(100)); // over budget -> evict LRU (1)
        assert!(c.contains(k(0, C)));
        assert!(!c.contains(k(1, C)));
        assert!(c.contains(k(2, C)));
        assert!(c.contains(k(3, C)));
        assert!(c.used_bytes() <= 300);
    }

    #[test]
    fn lru_get_absent_is_none() {
        let mut c = LruCache::new(100);
        assert!(c.get(k(42, C)).is_none());
    }

    #[test]
    fn lru_put_same_key_updates_not_duplicates() {
        let mut c = LruCache::new(1000);
        c.put(k(7, C), img(100));
        c.put(k(7, C), img(200));
        assert_eq!(c.len(), 1);
        assert_eq!(c.used_bytes(), 200);
    }

    #[test]
    fn camera_entry_never_serves_developed() {
        let mut c = LruCache::new(1000);
        c.put(k(3, C), img(100));
        assert!(c.get(k(3, D)).is_none() && !c.contains(k(3, D)) && c.peek(k(3, D)).is_none());
        assert!(c.get(k(3, C)).is_some());
    }

    #[test]
    fn developed_entry_never_serves_camera() {
        let mut c = LruCache::new(1000);
        c.put(k(3, D), img(100));
        assert!(c.get(k(3, C)).is_none() && !c.contains(k(3, C)) && c.peek(k(3, C)).is_none());
        assert!(c.get(k(3, D)).is_some());
    }

    #[test]
    fn byte_accounting_unchanged_with_keys() {
        let mut c = LruCache::new(300);
        c.put(k(1, C), img(100));
        c.put(k(1, D), img(100));
        assert_eq!((c.len(), c.used_bytes()), (2, 200)); // two sources, two entries
        c.put(k(1, C), img(50)); // same key: replaced, not duplicated
        assert_eq!(c.used_bytes(), 150);
        c.put(k(2, D), img(100));
        c.put(k(3, D), img(100)); // 350 > 300: the LRU entry, (1, D), goes
        assert!(!c.contains(k(1, D)) && c.contains(k(1, C)));
        assert_eq!(c.used_bytes(), 250);
    }

    #[test]
    fn peek_does_not_refresh_recency() {
        let mut c = LruCache::new(200);
        c.put(k(1, C), img(100));
        c.put(k(2, C), img(100));
        assert!(c.peek(k(1, C)).is_some());
        c.put(k(3, C), img(100)); // (1, C) is still the LRU entry
        assert!(!c.contains(k(1, C)) && c.contains(k(2, C)));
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
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Condvar, Mutex};

/// A job for a worker. `req` carries the generation for latest-wins dropping.
pub struct DecodeRequest {
    pub req: Request,
    pub want: Want,
}

/// A decoded result handed back to the event loop.
pub struct DecodeResult {
    pub req: Request,
    /// Which image of the shot this is.
    pub source: Source,
    pub target: TargetSize,
    pub image: Arc<DecodedImage>,
    /// Full-resolution oriented size; `None` for the EXIF-thumbnail fast path
    /// and for placeholders (neither knows the real source size).
    pub source_dims: Option<(u32, u32)>,
    /// True only on a `run_develop` fallback: the develop failed, and this is
    /// the camera image (or a placeholder) standing in for it.
    pub develop_failed: bool,
}

/// The EXIF-thumbnail first paint is a camera render: only a `Camera` want may
/// take it (cached under a `Developed` key it would paint as "developed").
fn takes_exif_thumbnail(w: &Want) -> bool {
    w.thumb_first && w.key.source == Source::Camera
}

/// Marshal straight-RGBA8 into a `slint::Image` (the ONLY such conversion in the app).
pub fn to_slint_image(img: &DecodedImage) -> Image {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(img.w, img.h);
    let bytes = buf.make_mut_bytes();
    let n = bytes.len().min(img.rgba.len());
    bytes[..n].copy_from_slice(&img.rgba[..n]);
    Image::from_rgba8(buf)
}

/// Worker pool + shared generation counter + the develop lane. Requests stamp the
/// current generation; stale ones are dropped at dequeue here and at delivery in
/// `on_ready`. The develop lane drops by key instead (`DevelopQueue`), not by generation.
pub struct Pipeline {
    tx: Sender<DecodeRequest>,
    pub generation: Arc<AtomicU64>,
    lane: Arc<Lane>,
}

/// A job's identity on the develop lane: the shot's image and whether it is the
/// full-resolution frame. Fit and Full of one shot are separate jobs. Never
/// compare `Want`s for identity: they carry more than which job they are.
pub type JobId = (CacheKey, bool);

pub fn job_id(w: &Want) -> JobId {
    (w.key, w.target == TargetSize::Full)
}

/// The develop lane's schedule (pure; the lane thread wraps it in a lock). The
/// latest batch replaces the pending jobs, in priority order, and the running
/// develop keeps going only while that batch still lists it.
///
/// A develop that finished (delivered or failed) while the latest batch listed it
/// is remembered in `done` and not queued again while batches keep listing it: the
/// delivery hop caches its result
/// on the event loop only after `finish`, so a `request_current` in that gap still
/// sees the job as uncached and lists it. An id a batch no longer lists drops out
/// of `done`, so a later batch wanting it runs it again. Residual: a delivered
/// result the hop doesn't cache, while every batch keeps listing it, won't re-run
/// (the hop caches every Fit, and a listed Full is in the keep set). A job that was
/// unwanted when it finished never enters `done` (the hop may drop its frame), so
/// one re-wanted before the hop caches it may develop twice.
#[derive(Default)]
pub struct DevelopQueue {
    /// The latest batch's job ids, in priority order.
    wanted: Vec<JobId>,
    generation: u64,
    pending: VecDeque<(Request, Want)>,
    running: Option<(Request, Want)>,
    /// Finished jobs whose result may not be cached yet.
    done: Vec<JobId>,
    closed: bool,
}

impl DevelopQueue {
    /// Adopt `batch` (highest priority first) as the whole of what is wanted.
    pub fn replace(&mut self, batch: Vec<Want>, generation: u64) {
        if self.closed {
            return;
        }
        self.wanted = batch.iter().map(job_id).collect();
        self.generation = generation;
        let wanted = &self.wanted;
        self.done.retain(|id| wanted.contains(id));
        let running = self.running.as_ref().map(|(_, w)| job_id(w));
        let done = &self.done;
        self.pending = batch
            .into_iter()
            .filter(|w| Some(job_id(w)) != running && !done.contains(&job_id(w)))
            .map(|w| {
                let req = Request {
                    index: w.key.index,
                    generation,
                };
                (req, w)
            })
            .collect();
    }

    /// Take the next job to run, or `None` when idle or closed.
    pub fn next(&mut self) -> Option<(Request, Want)> {
        if self.closed {
            return None;
        }
        let job = self.pending.pop_front()?;
        self.running = Some(job.clone());
        Some(job)
    }

    /// Whether the latest batch still lists `id` (false once closed).
    pub fn still_wanted(&self, id: JobId) -> bool {
        !self.closed && self.wanted.contains(&id)
    }

    /// The running job ended. One that gave up but is wanted again goes back at
    /// its batch place; a finished one (delivered or failed) is never requeued.
    pub fn finish(&mut self, abandoned: bool) {
        let Some((_, want)) = self.running.take() else {
            return;
        };
        let id = job_id(&want);
        if !abandoned {
            if self.wanted.contains(&id) {
                self.done.push(id);
            }
            return;
        }
        if self.closed || self.pending.iter().any(|(_, w)| job_id(w) == id) {
            return;
        }
        let Some(place) = self.wanted.iter().position(|j| *j == id) else {
            return;
        };
        let at = self
            .pending
            .iter()
            .position(|(_, w)| {
                self.wanted
                    .iter()
                    .position(|j| *j == job_id(w))
                    .is_some_and(|p| p > place)
            })
            .unwrap_or(self.pending.len());
        let req = Request {
            index: want.key.index,
            generation: self.generation,
        };
        self.pending.insert(at, (req, want));
    }

    /// Stop for good: nothing is wanted, nothing runs.
    pub fn close(&mut self) {
        self.closed = true;
        self.pending.clear();
        self.wanted.clear();
        self.done.clear();
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }
}

/// The develop lane's shared state: its schedule and the wake-up for its thread.
struct Lane {
    queue: Mutex<DevelopQueue>,
    ready: Condvar,
}

/// How one develop job ended.
pub enum DevelopOutcome {
    /// Finished: a result to deliver (a failed develop delivers its camera fallback).
    Done(Option<DecodeResult>),
    /// Gave up because nobody wants it any more; wanted again, it runs again.
    Abandoned,
}

/// Run one develop. `still_wanted` is polled by the develop at its checkpoints.
pub fn run_develop(
    req: Request,
    w: &Want,
    still_wanted: &(dyn Fn() -> bool + Sync),
) -> DevelopOutcome {
    match develop_with_source_dims_while(&w.path, w.target, still_wanted) {
        Ok(Some((img, dims))) => DevelopOutcome::Done(Some(DecodeResult {
            req,
            source: Source::Developed,
            target: w.target,
            image: Arc::new(img),
            source_dims: Some(dims),
            develop_failed: false,
        })),
        Ok(None) => DevelopOutcome::Abandoned,
        Err(e) => {
            eprintln!("develop {:?} failed: {:?}", w.path, e);
            // The failure must always reach the hop, whatever `thumb_first` says:
            // a neighbour's develop still running when the user lands on it keeps
            // its flag, and dropping its result would leave the current shot under
            // `RAW...` with nothing recorded. Not re-checked against `still_wanted`:
            // the camera decode is cheap and it is what records the failure. The
            // result is `Camera`-sourced: nothing is ever cached under `Developed`
            // that isn't a real develop. A `Full` want falls back at fit size
            // (and reports that target): the hop would drop a full-size camera
            // decode (only `Developed` is kept for a Full), and the re-route
            // requests the camera Full on the JPEG queue anyway — so the lane
            // never spends ~180 MB and 100+ ms on it. The fit result is cached
            // as the camera interim.
            let target = match w.target {
                TargetSize::Full => TargetSize::Fit(FIT_BOX.0, FIT_BOX.1),
                t => t,
            };
            let camera = w.fallback.as_deref().and_then(|p| {
                decode_with_source_dims(p, target)
                    .map_err(|e| eprintln!("camera fallback {p:?} failed: {e:?}"))
                    .ok()
            });
            let (image, source_dims) = match camera {
                Some((img, dims)) => (img, Some(dims)),
                None => (placeholder_image(), None),
            };
            DevelopOutcome::Done(Some(DecodeResult {
                req,
                source: Source::Camera,
                target,
                image: Arc::new(image),
                source_dims,
                develop_failed: true,
            }))
        }
    }
}

/// True for the develop pool's workers (`develop-<digits>`), not the lane thread.
fn is_develop_pool_thread(name: Option<&str>) -> bool {
    name.and_then(|n| n.strip_prefix("develop-"))
        .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
}

/// Silence the panic message on the develop pool's workers: a caught rawler
/// panic already reaches the user as a `DecodeError`, and a damaged file would
/// otherwise print thousands of lines. Every other thread keeps the old hook.
pub fn quiet_develop_panics() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !is_develop_pool_thread(std::thread::current().name()) {
            previous(info);
        }
    }));
}

impl Pipeline {
    /// Spawn `workers` decode threads plus the `develop-lane` thread. `on_ready` runs
    /// on a worker thread or on the lane thread; it should re-check staleness and
    /// marshal onto the event loop via `invoke_from_event_loop`. It may still run
    /// after `Drop` closed the lane (a develop already past its last checkpoint):
    /// the hop's `weak.upgrade()` drops that result.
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
                    let want = &job.want;
                    // Filmstrip fast path: embedded EXIF thumbnail first, refined later.
                    if takes_exif_thumbnail(want)
                        && let Some(t) = embedded_thumbnail(&want.path)
                    {
                        on_ready(DecodeResult {
                            req: job.req,
                            source: want.key.source,
                            target: want.target,
                            image: Arc::new(t),
                            source_dims: None,
                            develop_failed: false,
                        });
                    }
                    // `Developed` wants never reach this queue: they run on the develop lane.
                    debug_assert_eq!(want.key.source, Source::Camera);
                    let decoded = decode_with_source_dims(&want.path, want.target).map(Some);
                    match decoded {
                        Ok(Some((img, dims))) => on_ready(DecodeResult {
                            req: job.req,
                            source: want.key.source,
                            target: want.target,
                            image: Arc::new(img),
                            source_dims: Some(dims),
                            develop_failed: false,
                        }),
                        Ok(None) => {} // abandoned: nobody wants it any more
                        Err(e) => {
                            // I1 follow-up: placeholder only for the current shot
                            // (thumb_first=false); neighbor tiles keep their
                            // embedded thumbnail or grey rather than being blacked out.
                            if !want.thumb_first {
                                on_ready(DecodeResult {
                                    req: job.req,
                                    source: want.key.source,
                                    target: want.target,
                                    image: Arc::new(placeholder_image()),
                                    source_dims: None,
                                    develop_failed: false,
                                });
                            }
                            eprintln!("decode {:?} failed: {:?}", want.path, e);
                        }
                    }
                }
            });
        }
        let lane = Arc::new(Lane {
            queue: Mutex::new(DevelopQueue::default()),
            ready: Condvar::new(),
        });
        {
            // One thread: a develop already uses the whole develop pool. It holds
            // the lane, never the Pipeline, so dropping the Pipeline can close it.
            let lane = lane.clone();
            let on_ready = on_ready.clone();
            std::thread::Builder::new()
                .name("develop-lane".into())
                .spawn(move || {
                    loop {
                        let (req, want) = {
                            let mut q = lane.queue.lock().unwrap();
                            loop {
                                if q.is_closed() {
                                    return;
                                }
                                if let Some(job) = q.next() {
                                    break job;
                                }
                                q = lane.ready.wait(q).unwrap();
                            }
                        };
                        // No lock is held while the develop or `on_ready` runs.
                        let id = job_id(&want);
                        let outcome = run_develop(req, &want, &|| {
                            lane.queue.lock().unwrap().still_wanted(id)
                        });
                        lane.queue
                            .lock()
                            .unwrap()
                            .finish(matches!(outcome, DevelopOutcome::Abandoned));
                        if let DevelopOutcome::Done(Some(result)) = outcome {
                            on_ready(result);
                        }
                    }
                })
                .expect("spawn develop lane");
        }
        Pipeline {
            tx,
            generation,
            lane,
        }
    }

    /// Bump the shared generation (call once per navigation) and return the new value.
    pub fn bump(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Replace the develop lane's work with `batch`: `Developed` wants in priority
    /// order, stamped with the current generation. An empty batch (JPEG mode)
    /// abandons a running develop.
    pub fn submit_develops(&self, batch: Vec<Want>) {
        let r#gen = self.generation.load(Ordering::SeqCst);
        self.lane.queue.lock().unwrap().replace(batch, r#gen);
        self.lane.ready.notify_one();
    }

    /// Enqueue a `Camera` request stamped with the current generation.
    pub fn enqueue(&self, want: Want) {
        debug_assert_eq!(want.key.source, Source::Camera);
        let r#gen = self.generation.load(Ordering::SeqCst);
        let _ = self.tx.send(DecodeRequest {
            req: Request {
                index: want.key.index,
                generation: r#gen,
            },
            want,
        });
    }
}

impl Drop for Pipeline {
    /// Stop the develop lane: the running develop gives up at its next checkpoint.
    fn drop(&mut self) {
        self.lane.queue.lock().unwrap().close();
        self.lane.ready.notify_all();
    }
}

/// Two-frame cache of full-resolution decodes (current + preloaded next), kept OUT
/// of the fit-size LRU so a ~180 MB RGBA decode never evicts prefetched neighbors
/// (§12). Keyed by (index, source): a RAF's camera preview and its develop share
/// one path, and a toggle must never serve the wrong one. Oldest-inserted is
/// evicted first.
pub struct FullCache {
    cap: usize,
    /// Oldest first.
    entries: Vec<(CacheKey, Arc<DecodedImage>)>,
}

impl FullCache {
    pub fn new(cap: usize) -> Self {
        Self {
            cap,
            entries: Vec::new(),
        }
    }

    /// The cached full decode for `key`, if any.
    pub fn get(&self, key: CacheKey) -> Option<Arc<DecodedImage>> {
        self.entries
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, img)| img.clone())
    }

    /// Insert as newest; replaces an existing `key` entry, else evicts the
    /// oldest at capacity.
    pub fn put(&mut self, key: CacheKey, img: Arc<DecodedImage>) {
        self.entries.retain(|(k, _)| *k != key);
        if self.cap > 0 && self.entries.len() >= self.cap {
            self.entries.remove(0);
        }
        self.entries.push((key, img));
    }

    /// Drop every entry whose key is not in `keep`.
    pub fn retain_only(&mut self, keep: &[CacheKey]) {
        self.entries.retain(|(k, _)| keep.contains(k));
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

/// What is on screen, as it bears on the request being made.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Up {
    /// Another shot, or nothing: replace or blank it, never keep it.
    Nothing,
    /// This shot, but the other source's image (`r` pressed, the wanted
    /// source not painted yet): keep it until the wanted one paints.
    OtherSource,
    /// The wanted source's fit decode.
    Fit,
    /// The wanted source's full-res frame.
    Full,
}

/// Read what is up for a request of `wanted`. `same_shot`: the request is for
/// the shot already requested. `painted` / `showing_full`: the source of the
/// image the loupe holds (`None`: another shot's, or nothing) and whether it
/// is a full-res frame, as last recorded. After a navigation what is on screen
/// is the previous shot, however it got there, so it counts as `Nothing`.
pub fn up(same_shot: bool, painted: Option<Source>, showing_full: bool, wanted: Source) -> Up {
    match painted {
        Some(p) if same_shot && p != wanted => Up::OtherSource,
        Some(_) if same_shot && showing_full => Up::Full,
        Some(_) if same_shot => Up::Fit,
        _ => Up::Nothing,
    }
}

/// Which source's dims lay out the zoom: the painted image's, so `r` while
/// zoomed keeps the other source in place until the wanted one paints.
pub fn layout_source(wanted: Source, painted: Option<Source>) -> Source {
    painted.unwrap_or(wanted)
}

/// The zoomed paint decision (see `Up`).
pub fn zoomed_paint(i: Interim, up: Up) -> ZoomedPaint {
    if up == Up::Full {
        return ZoomedPaint::Keep; // the sharpest image is already up
    }
    match i {
        Interim::Full => ZoomedPaint::Full,
        Interim::Fit => ZoomedPaint::Fit,
        Interim::Clear if up == Up::Nothing => ZoomedPaint::Clear,
        Interim::Clear => ZoomedPaint::Keep,
    }
}

/// Keys whose full-res frames are worth holding (spec §3.6 memory
/// bound): the current one, plus the preload while zoomed. The delivery hop
/// drops any other full decode rather than let a late one evict these.
pub fn full_keep(cur: CacheKey, preload: Option<CacheKey>, zoomed: bool) -> Vec<CacheKey> {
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
pub struct Delivery {
    pub index: usize,
    pub source: Source,
    pub full: bool,
    pub fresh: bool,
    pub real: bool,
}

/// What the loupe is showing right now. `source` is the wanted one;
/// `painted` the source of the image on screen when it is this shot's, `None`
/// when the screen shows another shot or nothing.
pub struct Shown {
    pub index: usize,
    pub source: Source,
    pub zoomed: bool,
    pub painted: Option<Source>,
    pub showing_full: bool,
}

/// Whether a delivery may paint. Only the wanted shot + source ever does: a
/// camera image never paints while the developed RAW is wanted (no JPEG flash
/// before the RAW). Full ignores generation on purpose: an in-flight preload
/// that lands after the user navigated onto it paints rather than being
/// decoded twice — but only once (an R5 duplicate's second result would be a
/// second ~180 MB marshal of the frame already up), and never a failed decode's
/// placeholder over a good fit. Fit keeps the I2 freshness rule and never
/// overwrites a wanted-source Full frame already on screen; a stale Fit paints
/// only if it is the wanted shot's own real decode (it replaces an
/// EXIF-thumbnail interim, or a develop that kept its old request stamp).
pub fn should_paint(d: &Delivery, now: &Shown) -> bool {
    let wanted = d.index == now.index && d.source == now.source;
    let full_up = now.painted == Some(now.source) && now.showing_full;
    if d.full {
        d.real && now.zoomed && wanted && !full_up
    } else if d.fresh {
        wanted && !(now.zoomed && full_up)
    } else {
        d.real && wanted && !full_up
    }
}

/// Whether a full-res delivery may enter `FullCache`: a real decode (a cached
/// placeholder would be served forever and never retried) of a key in the
/// keep-set (R8).
pub fn cache_full(d: &Delivery, keep: &[CacheKey]) -> bool {
    d.full
        && d.real
        && keep.contains(&CacheKey {
            index: d.index,
            source: d.source,
        })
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

/// `up` as for `zoomed_paint`, read before this request paints: while this
/// shot is up (either source), every paint of it also set the mini-map to its
/// fit (or left it empty), so keeping it is safe; after a navigation it holds
/// the previous shot's.
pub fn minimap_paint(fit_cached: bool, up: Up) -> MiniMapPaint {
    if fit_cached {
        MiniMapPaint::Fit
    } else if up == Up::Nothing {
        MiniMapPaint::Clear
    } else {
        MiniMapPaint::Keep
    }
}

#[cfg(test)]
mod full_cache_tests {
    use super::test_keys::*;
    use super::*;

    fn img() -> Arc<DecodedImage> {
        Arc::new(DecodedImage {
            w: 1,
            h: 1,
            rgba: vec![0; 4],
        })
    }

    #[test]
    fn full_cache_misses_on_other_source() {
        let mut c = FullCache::new(2);
        c.put(k(3, C), img());
        assert!(c.get(k(3, C)).is_some());
        assert!(c.get(k(3, D)).is_none());
        assert!(c.get(k(4, C)).is_none());
    }

    #[test]
    fn full_cache_evicts_oldest_at_cap() {
        let mut c = FullCache::new(2);
        c.put(k(1, C), img());
        c.put(k(2, C), img());
        c.put(k(3, C), img());
        assert!(c.get(k(1, C)).is_none());
        assert!(c.get(k(2, C)).is_some());
        assert!(c.get(k(3, C)).is_some());
        // Re-put counts as newest: 2 survives the next insert, 3 goes.
        c.put(k(2, C), img());
        c.put(k(4, C), img());
        assert!(c.get(k(3, C)).is_none());
        assert!(c.get(k(2, C)).is_some());
        assert!(c.get(k(4, C)).is_some());
    }

    #[test]
    fn retain_only_drops_others() {
        let mut c = FullCache::new(2);
        c.put(k(1, C), img());
        c.put(k(2, C), img());
        c.retain_only(&[k(2, C), k(9, C)]);
        assert!(c.get(k(1, C)).is_none());
        assert!(c.get(k(2, C)).is_some());
        // A key is (index, source): the other source of a kept index goes too.
        c.retain_only(&[k(2, D)]);
        assert!(c.get(k(2, C)).is_none());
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
            let u = up(false, painted.then_some(D), full, D);
            assert_eq!(u, Up::Nothing);
            assert_eq!(zoomed_paint(Interim::Clear, u), ZoomedPaint::Clear);
            assert_eq!(zoomed_paint(Interim::Fit, u), ZoomedPaint::Fit);
            assert_eq!(zoomed_paint(Interim::Full, u), ZoomedPaint::Full);
        }
    }

    #[test]
    fn zoomed_paint_blanks_a_stale_screen_on_the_same_request() {
        // The review repro: unzoomed nav to B with no fit cached leaves A up
        // (`same` but not `painted`); Z / + / wheel must blank, not zoom A.
        // Stale `showing_full` without `painted` is not trusted either.
        for full in [false, true] {
            let u = up(true, None, full, D);
            assert_eq!(u, Up::Nothing);
            assert_eq!(zoomed_paint(Interim::Clear, u), ZoomedPaint::Clear);
        }
    }

    #[test]
    fn zoomed_paint_keeps_this_shot_when_nothing_better_is_cached() {
        // E.g. Z on a shot whose fit is up but already left the LRU.
        assert_eq!(
            zoomed_paint(Interim::Clear, up(true, Some(D), false, D)),
            ZoomedPaint::Keep
        );
        // Its full frame is up: never re-marshal it or downgrade to the fit.
        for i in [Interim::Full, Interim::Fit, Interim::Clear] {
            assert_eq!(
                zoomed_paint(i, up(true, Some(D), true, D)),
                ZoomedPaint::Keep
            );
        }
        // A fit is up but a full frame is cached: upgrade.
        assert_eq!(
            zoomed_paint(Interim::Full, up(true, Some(D), false, D)),
            ZoomedPaint::Full
        );
    }

    #[test]
    fn up_reads_what_is_on_screen_for_this_request() {
        assert_eq!(up(false, Some(D), true, D), Up::Nothing); // another shot
        assert_eq!(up(true, None, false, D), Up::Nothing);
        assert_eq!(up(true, Some(C), true, D), Up::OtherSource); // r: the JPEG's frame is up
        assert_eq!(up(true, Some(D), false, D), Up::Fit);
        assert_eq!(up(true, Some(D), true, D), Up::Full);
    }

    #[test]
    fn zoomed_r_keeps_the_other_source_up() {
        assert_eq!(
            zoomed_paint(Interim::Clear, Up::OtherSource),
            ZoomedPaint::Keep
        ); // never blank
        assert_eq!(
            zoomed_paint(Interim::Fit, Up::OtherSource),
            ZoomedPaint::Fit
        ); // a cached develop paints at once
        assert_eq!(
            zoomed_paint(Interim::Full, Up::OtherSource),
            ZoomedPaint::Full
        );
        assert_eq!(minimap_paint(false, Up::OtherSource), MiniMapPaint::Keep);
    }

    #[test]
    fn layout_follows_the_painted_source() {
        assert_eq!(layout_source(D, Some(C)), C); // r while zoomed: lay out the JPEG still up
        assert_eq!(layout_source(D, None), D);
        assert_eq!(layout_source(D, Some(D)), D);
    }

    #[test]
    fn full_keep_is_current_plus_preload_only_while_zoomed() {
        assert_eq!(
            full_keep(k(5, D), Some(k(6, D)), true),
            vec![k(5, D), k(6, D)]
        );
        assert_eq!(full_keep(k(5, D), None, true), vec![k(5, D)]);
        assert_eq!(full_keep(k(5, D), Some(k(6, D)), false), vec![k(5, D)]);
        assert_eq!(full_keep(k(5, D), None, false), vec![k(5, D)]);
    }

    /// A real decode (source size known).
    fn d(index: usize, source: Source, full: bool, fresh: bool) -> Delivery {
        Delivery {
            index,
            source,
            full,
            fresh,
            real: true,
        }
    }

    /// An EXIF thumbnail or a failed decode's placeholder.
    fn not_real(index: usize, source: Source, full: bool, fresh: bool) -> Delivery {
        Delivery {
            real: false,
            ..d(index, source, full, fresh)
        }
    }

    fn now(index: usize, source: Source, zoomed: bool, showing_full: bool) -> Shown {
        Shown {
            index,
            source,
            zoomed,
            painted: Some(source),
            showing_full,
        }
    }

    /// Index 5, the wanted `source`, with `painted` on screen.
    fn at5(source: Source, painted: Option<Source>, zoomed: bool, showing_full: bool) -> Shown {
        Shown {
            index: 5,
            source,
            zoomed,
            painted,
            showing_full,
        }
    }

    fn del5(source: Source, full: bool, fresh: bool) -> Delivery {
        d(5, source, full, fresh)
    }

    #[test]
    fn should_paint_matrix() {
        // Developed over the camera image after r: unzoomed; zoomed, its fit over the camera's full
        // frame (a soft true image beats a sharp one under a pending badge); zoomed, its full frame.
        assert!(should_paint(
            &del5(D, false, true),
            &at5(D, Some(C), false, false)
        ));
        assert!(should_paint(
            &del5(D, false, true),
            &at5(D, Some(C), true, true)
        ));
        assert!(should_paint(
            &del5(D, true, false),
            &at5(D, Some(C), true, true)
        ));
        // A camera image never paints while the developed RAW is wanted: over a develop,
        // over the previous shot (no JPEG flash when landing in RAW mode), fresh or not.
        for fresh in [false, true] {
            for full in [false, true] {
                assert!(!should_paint(
                    &del5(C, full, fresh),
                    &at5(D, Some(D), true, false)
                ));
                assert!(!should_paint(
                    &del5(C, full, fresh),
                    &at5(D, None, false, false)
                ));
            }
        }
        // r back to the JPEG: the camera image paints over the develop.
        assert!(should_paint(
            &del5(C, false, true),
            &at5(C, Some(D), false, false)
        ));
        // A developed fit never covers the developed full frame.
        assert!(!should_paint(
            &del5(D, false, true),
            &at5(D, Some(D), true, true)
        ));
    }

    #[test]
    fn stale_develop_never_paints_after_navigation() {
        let req = Request {
            index: 5,
            generation: 1,
        };
        let fresh = is_fresh_delivery(&req, 6, 2); // the user moved to 6 meanwhile
        assert!(!fresh);
        let late = Delivery {
            index: 5,
            source: D,
            full: false,
            fresh,
            real: true,
        };
        assert!(!should_paint(
            &late,
            &Shown {
                index: 6,
                source: D,
                zoomed: false,
                painted: None,
                showing_full: false
            }
        ));
    }

    #[test]
    fn full_paints_for_current_path_even_if_generation_old() {
        // fresh = false models a preload from an older generation.
        assert!(should_paint(&d(5, C, true, false), &now(5, C, true, false)));
    }

    #[test]
    fn full_never_paints_when_not_zoomed_or_other_index_or_path() {
        let n = now(5, C, true, false);
        assert!(!should_paint(
            &d(5, C, true, true),
            &now(5, C, false, false)
        ));
        assert!(!should_paint(&d(6, C, true, true), &n));
        assert!(!should_paint(&d(5, D, true, true), &n));
    }

    #[test]
    fn fit_paints_when_fresh_unless_full_already_shown() {
        assert!(should_paint(
            &d(5, C, false, true),
            &now(5, C, false, false)
        ));
        assert!(should_paint(&d(5, C, false, true), &now(5, C, true, false)));
        assert!(!should_paint(&d(5, C, false, true), &now(5, C, true, true)));
        // showing_full while not zoomed is stale state; Fit still paints.
        assert!(should_paint(&d(5, C, false, true), &now(5, C, false, true)));
    }

    #[test]
    fn duplicate_full_does_not_repaint() {
        // The R5 duplicate request (flipping onto an in-flight preload): its
        // second result is the frame already up — no second ~180 MB marshal.
        for fresh in [false, true] {
            assert!(!should_paint(&d(5, C, true, fresh), &now(5, C, true, true)));
        }
    }

    #[test]
    fn failed_full_never_paints_or_caches() {
        // A failed full decode's placeholder must not cover a good fit, nor
        // be cached (it would be served forever, never retried).
        let failed = not_real(5, C, true, true);
        assert!(!should_paint(&failed, &now(5, C, true, false)));
        assert!(!cache_full(&failed, &[k(5, C), k(6, C)]));
    }

    #[test]
    fn cache_full_keeps_real_frames_in_the_keep_set_only() {
        assert!(cache_full(&d(5, C, true, false), &[k(5, C), k(6, C)]));
        assert!(cache_full(&d(6, C, true, true), &[k(5, C), k(6, C)]));
        // R8: a late full decode outside the keep-set is dropped.
        assert!(!cache_full(&d(7, C, true, true), &[k(5, C), k(6, C)]));
        // Fit results go to the LRU, never here.
        assert!(!cache_full(&d(5, C, false, true), &[k(5, C), k(6, C)]));
        // The keep-set is keys: the other source of a kept index is not kept.
        assert!(!cache_full(&d(5, D, true, true), &[k(5, C), k(6, C)]));
    }

    #[test]
    fn stale_fit_of_the_shown_shot_paints() {
        // The shown shot's own real fit decode that landed stale (e.g. the
        // prefetch job whose EXIF thumbnail is what the LRU served as the
        // interim): paint it over the ~160 px mush. I2-safe: it is this
        // shot's file and never replaces a full frame.
        assert!(should_paint(
            &d(5, C, false, false),
            &now(5, C, true, false)
        ));
        assert!(should_paint(
            &d(5, C, false, false),
            &now(5, C, false, false)
        ));
    }

    #[test]
    fn stale_fit_never_paints_another_shot_a_thumbnail_or_over_full() {
        let zoomed = now(5, C, true, false);
        // I2: another shot, or another file of this shot (RAW toggle).
        assert!(!should_paint(&d(4, C, false, false), &zoomed));
        assert!(!should_paint(&d(5, D, false, false), &zoomed));
        // A stale thumbnail or placeholder is never better than what is up.
        assert!(!should_paint(&not_real(5, C, false, false), &zoomed));
        assert!(!should_paint(
            &not_real(5, C, false, false),
            &now(5, C, false, false)
        ));
        // Never over the full frame.
        assert!(!should_paint(
            &d(5, C, false, false),
            &now(5, C, true, true)
        ));
    }

    #[test]
    fn minimap_only_ever_shows_a_fit_of_this_shot() {
        for (same, painted) in [(false, false), (false, true), (true, false), (true, true)] {
            let u = up(same, painted.then_some(C), false, C);
            assert_eq!(minimap_paint(true, u), MiniMapPaint::Fit);
        }
        // No fit cached: this shot already up keeps its own (fit or empty)
        // thumbnail; anything else is another shot's, so it is cleared —
        // never replaced by the full-res frame.
        assert_eq!(
            minimap_paint(false, up(true, Some(C), true, C)),
            MiniMapPaint::Keep
        );
        assert_eq!(
            minimap_paint(false, up(true, None, false, C)),
            MiniMapPaint::Clear
        );
        assert_eq!(
            minimap_paint(false, up(false, Some(C), true, C)),
            MiniMapPaint::Clear
        );
        assert_eq!(
            minimap_paint(false, up(false, None, false, C)),
            MiniMapPaint::Clear
        );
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

#[cfg(test)]
mod worker_tests {
    use super::test_keys::*;
    use super::*;
    use std::path::Path;
    use std::time::Duration;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../culler-core/tests/fixtures")
            .join(name)
    }

    #[test]
    fn one_path_two_sources_two_dims() {
        // A RAW-only DNG: its camera preview and its develop share one path, not one size.
        let (tx, rx) = std::sync::mpsc::channel();
        let p = Pipeline::spawn(2, move |r: DecodeResult| {
            let _ = tx.send(r);
        });
        let dng = fixture("synthetic_bayer.dng");
        for source in [C, D] {
            let want = Want {
                key: k(0, source),
                path: dng.clone(),
                target: TargetSize::Fit(1600, 1000),
                thumb_first: false,
                fallback: None,
            };
            match source {
                C => p.enqueue(want),
                D => p.submit_develops(vec![want]),
            }
        }
        let mut dims = HashMap::new();
        for _ in 0..2 {
            let r = rx.recv_timeout(Duration::from_secs(60)).expect("a result");
            dims.insert(r.source, r.source_dims);
        }
        assert_eq!(dims[&C], Some((74, 112))); // oriented camera preview
        assert_eq!(dims[&D], Some((148, 224))); // oriented develop crop
    }

    #[test]
    fn exif_thumbnail_fast_path_is_camera_only() {
        let w = |source, thumb_first| Want {
            key: k(1, source),
            path: "/s/1.RAF".into(),
            target: TargetSize::Fit(1600, 1000),
            thumb_first,
            fallback: None,
        };
        assert!(takes_exif_thumbnail(&w(C, true)));
        assert!(!takes_exif_thumbnail(&w(C, false)));
        // A RAF's EXIF thumbnail is a camera render: cached under the Developed key it
        // would paint as "developed" under an accent badge.
        assert!(!takes_exif_thumbnail(&w(D, true)));
    }

    fn w(index: usize, full: bool, thumb_first: bool) -> Want {
        Want {
            key: k(index, D),
            path: format!("/s/{index}.RAF").into(),
            target: if full {
                TargetSize::Full
            } else {
                TargetSize::Fit(1600, 1000)
            },
            thumb_first,
            fallback: None,
        }
    }

    #[test]
    fn develop_queue_runs_the_batch_in_priority_order() {
        let mut q = DevelopQueue::default();
        q.replace(
            vec![
                w(5, false, false),
                w(5, true, false),
                w(6, true, false),
                w(6, false, true),
                w(4, false, true),
            ],
            7,
        );
        for (index, full) in [(5, false), (5, true), (6, true), (6, false), (4, false)] {
            let (r, j) = q.next().unwrap();
            assert_eq!(
                (r.index, r.generation, job_id(&j)),
                (index, 7, (k(index, D), full))
            );
            q.finish(false);
        }
        assert!(q.next().is_none());
    }

    #[test]
    fn replace_drops_what_the_new_batch_no_longer_wants() {
        let mut q = DevelopQueue::default();
        q.replace(vec![w(1, false, true), w(2, false, true)], 1);
        let (_, a) = q.next().unwrap();
        q.replace(vec![w(3, false, true)], 2); // a jump: 1 and 2 left the window
        assert!(!q.still_wanted(job_id(&a))); // the running develop gives up at its next checkpoint
        q.finish(true); // abandoned and unwanted: not requeued
        let (r, j) = q.next().unwrap();
        assert_eq!((r.generation, j.key.index), (2, 3));
        assert!(q.next().is_none()); // 2 was dropped
    }

    #[test]
    fn the_running_job_is_not_queued_twice() {
        let mut q = DevelopQueue::default();
        q.replace(vec![w(1, false, true), w(2, false, true)], 1);
        let (_, a) = q.next().unwrap();
        q.replace(vec![w(1, false, true), w(3, false, true)], 2);
        assert!(q.still_wanted(job_id(&a)));
        q.finish(false);
        assert_eq!(q.next().unwrap().1.key.index, 3);
        assert!(q.next().is_none());
    }

    #[test]
    fn an_abandoned_job_wanted_again_keeps_its_batch_place() {
        let mut q = DevelopQueue::default();
        let (a, c, d) = (w(1, false, true), w(3, false, true), w(4, false, true));
        q.replace(vec![a.clone()], 1);
        q.next().unwrap();
        q.replace(vec![], 2);
        q.replace(vec![c, a, d], 3);
        q.finish(true);
        for index in [3, 1, 4] {
            let (r, j) = q.next().unwrap();
            assert_eq!((j.key.index, r.generation), (index, 3));
        }
    }

    #[test]
    fn a_failed_develop_is_not_requeued() {
        let mut q = DevelopQueue::default();
        q.replace(vec![w(1, false, true)], 1);
        q.next().unwrap();
        q.finish(false);
        assert!(q.next().is_none());
    }

    #[test]
    fn fit_and_full_of_one_shot_are_separate_jobs() {
        let mut q = DevelopQueue::default();
        q.replace(vec![w(5, false, false), w(5, true, false)], 1);
        let (_, fit) = q.next().unwrap();
        q.replace(vec![w(5, true, false)], 2);
        assert!(!q.still_wanted(job_id(&fit)));
        assert!(q.still_wanted((k(5, D), true)));
        q.finish(true);
        assert_eq!(job_id(&q.next().unwrap().1), (k(5, D), true));
    }

    #[test]
    fn raw_mode_off_abandons_the_running_develop() {
        let mut q = DevelopQueue::default();
        let a = w(1, false, true);
        q.replace(vec![a.clone()], 1);
        q.next().unwrap();
        q.replace(vec![], 2);
        assert!(!q.still_wanted(job_id(&a)));
        q.finish(true);
        assert!(q.next().is_none());
    }

    #[test]
    fn closing_stops_the_lane() {
        let mut q = DevelopQueue::default();
        let a = w(1, false, true);
        q.replace(vec![a.clone(), w(2, false, true)], 1);
        q.next().unwrap();
        q.close();
        assert!(q.is_closed());
        assert!(!q.still_wanted(job_id(&a)));
        assert!(q.next().is_none());
        q.replace(vec![w(3, false, true)], 2);
        assert!(q.next().is_none());
        q.finish(true);
        assert!(q.next().is_none());
    }

    #[test]
    fn a_finished_develop_is_not_queued_again_by_the_next_batch() {
        let mut q = DevelopQueue::default();
        let (a, b) = (w(1, false, true), w(2, false, true));
        q.replace(vec![a.clone()], 1);
        q.next().unwrap();
        q.finish(false);
        q.replace(vec![a, b], 2);
        assert_eq!(q.next().unwrap().1.key.index, 2);
        assert!(q.next().is_none());
    }

    #[test]
    fn a_finished_develop_unlisted_for_a_batch_runs_again_when_wanted() {
        let mut q = DevelopQueue::default();
        let (a, b) = (w(1, false, true), w(2, false, true));
        q.replace(vec![a.clone()], 1);
        q.next().unwrap();
        q.finish(false);
        q.replace(vec![b], 2); // a is pruned from `done`
        assert_eq!(q.next().unwrap().1.key.index, 2);
        q.finish(false);
        q.replace(vec![a], 3);
        assert_eq!(q.next().unwrap().1.key.index, 1);
    }

    #[test]
    fn a_finished_develop_stays_done_across_batches_that_list_it() {
        let mut q = DevelopQueue::default();
        let (a, b) = (w(1, false, true), w(2, false, true));
        q.replace(vec![a.clone()], 1);
        q.next().unwrap();
        q.finish(false);
        q.replace(vec![a.clone()], 2);
        q.replace(vec![a, b], 3);
        assert_eq!(q.next().unwrap().1.key.index, 2);
        assert!(q.next().is_none());
    }

    #[test]
    fn a_develop_finished_after_leaving_the_batch_can_run_again() {
        let mut q = DevelopQueue::default();
        let (a, b) = (w(1, true, false), w(2, true, false));
        q.replace(vec![a.clone()], 1);
        q.next().unwrap();
        q.replace(vec![b], 2); // a is no longer wanted
        q.finish(false); // a finished anyway
        q.replace(vec![a], 3);
        assert_eq!(job_id(&q.next().unwrap().1), (k(1, D), true));
    }

    #[test]
    fn develop_pool_threads_are_recognised() {
        for name in ["develop-0", "develop-13"] {
            assert!(is_develop_pool_thread(Some(name)), "{name}");
        }
        for name in ["develop-lane", "develop-", "develop-1a", "main"] {
            assert!(!is_develop_pool_thread(Some(name)), "{name}");
        }
        assert!(!is_develop_pool_thread(None));
    }

    #[test]
    fn run_develop_gives_up_when_unwanted() {
        let want = Want {
            key: k(0, D),
            path: fixture("synthetic_bayer.dng"),
            target: TargetSize::Fit(1600, 1000),
            thumb_first: false,
            fallback: None,
        };
        let req = Request {
            index: 0,
            generation: 1,
        };
        assert!(matches!(
            run_develop(req, &want, &|| false),
            DevelopOutcome::Abandoned
        ));
    }

    #[test]
    fn develop_error_returns_camera_image_flagged_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("S.NEF");
        std::fs::write(&bad, b"not a raw at all").unwrap();
        let want = Want {
            key: k(4, D),
            path: bad,
            target: TargetSize::Fit(1600, 1000),
            thumb_first: false,
            fallback: Some(fixture("orientation_6.jpg")),
        };
        let req = Request {
            index: 4,
            generation: 1,
        };
        let DevelopOutcome::Done(Some(r)) = run_develop(req, &want, &|| true) else {
            panic!("expected a fallback image")
        };
        assert_eq!((r.req.index, r.source, r.develop_failed), (4, C, true));
        assert_eq!(r.source_dims, Some((80, 120))); // the JPEG's oriented size: a real image, not a placeholder
    }

    #[test]
    fn failed_full_develop_falls_back_at_fit_size() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("S.NEF");
        std::fs::write(&bad, b"not a raw at all").unwrap();
        let want = Want {
            key: k(4, D),
            path: bad,
            target: TargetSize::Full,
            thumb_first: false,
            fallback: Some(fixture("orientation_6.jpg")),
        };
        let req = Request {
            index: 4,
            generation: 1,
        };
        let DevelopOutcome::Done(Some(r)) = run_develop(req, &want, &|| true) else {
            panic!("expected a fallback image")
        };
        assert_eq!(r.target, TargetSize::Fit(FIT_BOX.0, FIT_BOX.1));
        assert_eq!((r.source, r.develop_failed), (C, true));
        assert_eq!(r.source_dims, Some((80, 120)));
    }

    #[test]
    fn develop_and_camera_failing_still_reports_the_failure() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("S.NEF");
        std::fs::write(&bad, b"not a raw at all").unwrap();
        // A neighbour's develop (thumb_first) still running when the user lands
        // on it must report too, or the current shot is left under `RAW...`.
        for thumb_first in [false, true] {
            for fallback in [Some(dir.path().join("missing.JPG")), None] {
                let want = Want {
                    key: k(4, D),
                    path: bad.clone(),
                    target: TargetSize::Fit(1600, 1000),
                    thumb_first,
                    fallback,
                };
                let req = Request {
                    index: 4,
                    generation: 1,
                };
                let DevelopOutcome::Done(Some(r)) = run_develop(req, &want, &|| true) else {
                    panic!("the failure must reach the hop (thumb_first={thumb_first})")
                };
                assert_eq!(r.source_dims, None);
                assert_eq!((r.source, r.develop_failed), (C, true));
            }
        }
    }

    #[test]
    fn develop_failed_is_false_on_the_jpeg_path() {
        let (tx, rx) = std::sync::mpsc::channel();
        let p = Pipeline::spawn(1, move |r: DecodeResult| {
            let _ = tx.send(r);
        });
        p.enqueue(Want {
            key: k(0, C),
            path: fixture("orientation_6.jpg"),
            target: TargetSize::Fit(1600, 1000),
            thumb_first: false,
            fallback: None,
        });
        let r = rx.recv_timeout(Duration::from_secs(60)).expect("a result");
        assert!(!r.develop_failed);
    }

    #[test]
    fn lane_develops_fit_then_full_in_order() {
        let (tx, rx) = std::sync::mpsc::channel();
        let p = Pipeline::spawn(1, move |r: DecodeResult| {
            let _ = tx.send(r);
        });
        let dng = fixture("synthetic_bayer.dng");
        let want = |target| Want {
            key: k(0, D),
            path: dng.clone(),
            target,
            thumb_first: false,
            fallback: None,
        };
        p.submit_develops(vec![
            want(TargetSize::Fit(1600, 1000)),
            want(TargetSize::Full),
        ]);
        let fit = rx.recv_timeout(Duration::from_secs(60)).expect("fit");
        let full = rx.recv_timeout(Duration::from_secs(60)).expect("full");
        assert_eq!(fit.target, TargetSize::Fit(1600, 1000));
        assert_eq!(full.target, TargetSize::Full);
        for r in [&fit, &full] {
            assert_eq!(r.source, D);
            assert_eq!(r.source_dims, Some((148, 224)));
        }
        assert_eq!((full.image.w, full.image.h), (148, 224));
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
