slint::include_modules!();

mod applyflow; // Task 12
mod input;
mod pipeline;
mod startup;
mod ui;
mod zoom;

// Bundled IBM Plex fonts (culler/ui/fonts/) need no registration call here: Slint
// 1.17 has no public `register_font_from_path`/`register_font_from_data` free
// function (only a per-renderer trait method used internally by the compiler).
// The supported mechanism is compile-time — `theme.slint` does `import
// "fonts/IBMPlexMono-Regular.ttf";` (etc.) for all 6 weights, and slint-build's
// default `EmbedResourcesKind::EmbedAllResources` embeds the bytes and emits a
// `RegisterCustomFontByMemory` call into the generated component's init code
// automatically, before the window is constructed. See task-1b-report.md.

use clap::Parser;
use culler_core::decode::TargetSize;
use culler_core::model::{SESSION_FILE, Session};
use culler_core::persist::{load_or_fresh, save};
use culler_core::scan::scan;
use input::{
    Action, Filter, InputContext, apply_action, key_to_action, nearest_passing, next_filter,
    parse_tags, passes, step_filtered, to_key,
};
use pipeline::{
    CacheKey, Delivery, DimsMap, FullCache, MiniMapPaint, Pipeline, Shown, Source, ZoomedPaint,
    cache_full, full_keep, interim, layout_source, minimap_paint, should_paint, to_slint_image, up,
    zoomed_paint,
};
use startup::{Cli, reattach, resolve_buckets, validate_buckets};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

const FILMSTRIP_BUFFER: usize = 8;
const CACHE_BUDGET: usize = 512 * 1024 * 1024; // 512 MB of fit-size textures

/// What the loupe is meant to show, as the delivery hop's paint rule
/// (`pipeline::should_paint`) needs it. `index`/`source` are the shot and image
/// `request_current` last asked for (the wanted source), `zoomed` mirrors
/// `ZoomState::active` (every flip of it goes through `request_current`).
/// `painted` is the source of the image on screen when it is one of THAT shot
/// (it differs from `source` between `r` and the new image painting), `None`
/// when the screen shows another shot or nothing (an unzoomed navigation with
/// no cached fit leaves the previous shot up until the decode lands);
/// `showing_full` says it is that image's full-resolution decode. `full_keep`
/// is the keys (shot + source) whose full-res frames may enter `FullCache`
/// (`pipeline::full_keep`).
/// Event-loop state, but behind an `Arc<Mutex>` because the `Pipeline::spawn`
/// closure that reads it must be `Send`.
struct LoupeShown {
    index: usize,
    source: Source,
    zoomed: bool,
    painted: Option<Source>,
    showing_full: bool,
    full_keep: Vec<CacheKey>,
}

impl LoupeShown {
    fn as_shown(&self) -> Shown {
        Shown {
            index: self.index,
            source: self.source,
            zoomed: self.zoomed,
            painted: self.painted,
            showing_full: self.showing_full,
        }
    }
}

/// The loupe viewport in physical px (stage size x display scale factor), the
/// unit the zoom model works in. Read live at each use: Slint's `changed`
/// handlers don't fire at init, so `viewport-changed` alone can't seed a cache.
fn viewport(app: &AppWindow) -> zoom::Size {
    let sf = app.window().scale_factor();
    zoom::Size {
        w: app.get_stage_w() * sf,
        h: app.get_stage_h() * sf,
    }
}

/// The size of the image the loupe lays out against (`DimsMap` entry of the
/// shot `request_current` last asked for, at the painted source —
/// `layout_source`), once a decode of it has reported one.
fn shown_dims(shown: &Mutex<LoupeShown>, dims: &Mutex<DimsMap>) -> Option<(u32, u32)> {
    // Copy the key out: never hold both locks.
    let key = {
        let sh = shown.lock().unwrap();
        CacheKey {
            index: sh.index,
            source: layout_source(sh.source, sh.painted),
        }
    };
    dims.lock().unwrap().get(&key).copied()
}

/// The shown image's source size and the loupe viewport, both physical px —
/// the frame every zoom-model call takes. `None` while the dims are
/// unknown (before its first decode lands, or a failed decode's placeholder):
/// zoom input is then a no-op (R6).
fn zoom_frame(
    app: &AppWindow,
    shown: &Mutex<LoupeShown>,
    dims: &Mutex<DimsMap>,
) -> Option<(zoom::Size, zoom::Size)> {
    let (w, h) = shown_dims(shown, dims)?;
    let photo = zoom::Size {
        w: w as f32,
        h: h as f32,
    };
    Some((photo, viewport(app)))
}

/// Install a SIGTERM/SIGINT handler that requests a clean quit of the Slint
/// event loop, so `app.run()` returns and the normal exit-flush (final
/// debounced autosave) runs on kill instead of losing the last <2s of
/// decisions. Signal-safe: `signal-hook`'s `Signals` iterator runs the loop in
/// a DEDICATED THREAD (the OS signal handler it installs only writes to a
/// self-pipe — async-signal-safe); from that ordinary thread we hop onto the
/// event loop via `slint::invoke_from_event_loop` and call
/// `slint::quit_event_loop()`. We never touch the session/UI from the handler.
fn install_signal_quit_handler() -> std::io::Result<()> {
    use signal_hook::consts::{SIGINT, SIGTERM};
    use signal_hook::iterator::Signals;
    let mut signals = Signals::new([SIGINT, SIGTERM])?;
    std::thread::spawn(move || {
        // Block until the first SIGINT/SIGTERM.
        if signals.forever().next().is_some() {
            // Retry the already-received quit request until the Slint event loop
            // is up and accepts it. The handler is installed before the backend
            // exists (to also cover the interactive picker wait), so a signal
            // delivered during the initial scan would otherwise be lost —
            // invoke_from_event_loop returns Err until the loop is running.
            // Retry (not `signals.forever()` again, which would block for a
            // brand-new signal supervised environments never send) so the quit
            // still fires once the loop starts. A signal arriving after a normal
            // exit just spins harmlessly until the process ends.
            loop {
                if slint::invoke_from_event_loop(|| {
                    let _ = slint::quit_event_loop();
                })
                .is_ok()
                {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    });
    Ok(())
}

/// Everything `main` must keep alive across the culling event loop, for
/// EITHER entry path (Task B: the CLI fast path and the 2a folder-picker
/// path both call `build_culling_ui` and get one of these back). Before this
/// extraction, `pipeline`/`autosave_timer` were kept alive implicitly by
/// living on `main`'s stack until `app.run()` returned; now that
/// construction happens in a helper function, the caller must hold this
/// struct until after the event loop returns, or their worker threads/timer
/// stop.
struct CullingUi {
    app: AppWindow,
    session: Rc<RefCell<Session>>,
    applied: Rc<std::cell::Cell<bool>>,
    source: std::path::PathBuf,
    // keep-alives: these must outlive the event loop or their timers/threads stop
    _pipeline: Arc<pipeline::Pipeline>,
    _autosave_timer: slint::Timer,
}

/// True when a full-screen modal owns input, so the filmstrip and the debounced
/// autosave must both stand down. Tag entry (2f) is intentionally excluded — it
/// keeps the photo/filmstrip live by design.
fn modal_owns_input(crash_open: bool, apply_open: bool, help_open: bool) -> bool {
    crash_open || apply_open || help_open
}

/// `modal_owns_input` read off the window: the filmstrip, the autosave timer
/// and the loupe's pointer handlers all check it.
fn modal_open(app: &AppWindow) -> bool {
    modal_owns_input(
        app.get_crash_open(),
        app.get_apply_open(),
        app.get_help_open(),
    )
}

/// A folder with no shots is only worth opening when there is a crashed apply
/// to recover there — otherwise the culling window comes up blank, which is
/// exactly what re-opening a shoot right after applying it would produce.
fn refuse_empty(no_shots: bool, crash: bool) -> bool {
    no_shots && !crash
}

/// Owns the two top-level windows and the swap between them: the 2a landing
/// and, when a folder is open, the culling window. Both launch paths (a CLI
/// source argument and the landing's folder picker) go through `open_folder`,
/// so returning to the landing works from either — before this, the CLI arm
/// had no landing window at all and could only ever cull one folder.
struct ShellState {
    startup: StartupWindow,
    current: RefCell<Option<CullingUi>>,
    buckets: [String; 5],
    auto_advance: bool,
}

impl ShellState {
    /// Scan `path` and swap the culling window in.
    ///
    /// SHOW BEFORE HIDE: `slint::run_event_loop` quits when the last window
    /// closes and hiding counts as closing, so there must never be a moment
    /// with no visible window. The previous session is dropped only after the
    /// new one is up — dropping a `CullingUi` frees its 512 MB decode cache and
    /// closes its decode channel, which is what makes the three worker threads
    /// exit (`pipeline.rs`: "channel closed -> exit"). `Drop for Pipeline` also
    /// closes the develop lane; its in-flight develop gives up at its next checkpoint.
    ///
    /// Takes `&Rc<Self>` because a later task hands the built UI a weak
    /// self-reference for the post-apply return.
    fn open_folder(
        self: &Rc<Self>,
        path: std::path::PathBuf,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let shell_w = Rc::downgrade(self);
        let on_applied: Rc<dyn Fn(String, bool)> = Rc::new(move |notice, warn| {
            let shell_w = shell_w.clone();
            // Deferred one event-loop turn: `finish_session` DROPS the culling
            // window, and this runs inside that very window's callback. The
            // timer is owned by Slint, so it survives the drop.
            // `invoke_from_event_loop` cannot be used here — it requires
            // `Send`, and the shell is `Rc`/`RefCell` on the UI thread.
            slint::Timer::single_shot(std::time::Duration::ZERO, move || {
                if let Some(shell) = shell_w.upgrade() {
                    shell.finish_session(&notice, warn);
                }
            });
        });
        let ui = build_culling_ui(path, self.buckets.clone(), self.auto_advance, on_applied)?;
        // Distinguish a window failure from a folder failure: the caller
        // prefixes "could not open folder", which would otherwise misreport a
        // compositor/platform error as a bad folder (the pre-shell picker arm
        // had a separate "could not open the culling window" message here).
        ui.app
            .show()
            .map_err(|e| format!("the culling window would not open: {e}"))?;
        let _ = self.startup.hide();
        // Cleared only on success, on purpose (not moved earlier): a failed
        // open leaves the previous notice/error standing, so re-opening the
        // shoot that was just applied keeps the green "Applied ... -> .../sorted"
        // pill up to explain why that folder now looks empty, rather than
        // wiping it out from under the "no photos found in ..." error.
        self.startup.set_error("".into());
        self.startup.set_notice("".into());
        let previous = self.current.borrow_mut().replace(ui);
        drop(previous); // after the RefCell borrow above has ended
        Ok(())
    }

    /// Retire the current culling session and return to the 2a landing with a
    /// notice. SHOW BEFORE HIDE, as in `open_folder`.
    ///
    /// MUST NOT run from inside a callback of the window it drops — callers
    /// schedule it with `slint::Timer::single_shot`.
    fn finish_session(&self, notice: &str, warn: bool) {
        let Some(ui) = self.current.borrow_mut().take() else {
            return;
        };
        // No-op once `applied` is set (the session record lives in dest now);
        // correct anyway for any future non-apply way out of a session.
        flush_on_exit(&ui);
        self.startup.set_notice(notice.into());
        self.startup.set_notice_warn(warn);
        self.startup.set_error("".into());
        if let Err(e) = self.startup.show() {
            // The landing will not come up: keep the culling window rather
            // than leaving zero visible windows, which would quit the loop.
            eprintln!(
                "warning: could not show the landing screen after apply: {e}; the apply itself \
                 succeeded, leaving the culling window open instead"
            );
            *self.current.borrow_mut() = Some(ui);
            return;
        }
        let _ = ui.app.hide();
        drop(ui);
    }
}

/// Build the culling UI for `source`: load-or-fresh, scan, reattach, crash
/// detection/routing (Task A3's 2d panel), the `AppWindow`, all event-loop
/// wiring (decode pipeline, key dispatch, filmstrip clicks, tag entry, apply
/// dialog, crash recovery), and the debounced-autosave timer. Does NOT show
/// the window, run the event loop, install the signal handler, or perform
/// the exit-flush — those are entry-path-specific and stay in `main` (Task B
/// extraction; behavior-preserving for the CLI fast path).
fn build_culling_ui(
    source: std::path::PathBuf,
    buckets: [String; 5],
    auto_advance: bool,
    on_applied: Rc<dyn Fn(String, bool)>,
) -> Result<CullingUi, Box<dyn std::error::Error>> {
    // Startup: load-or-fresh, always rescan, reattach by stem.
    let prev = load_or_fresh(&source)?; // corrupt -> .bad + Ok(None), reported by core
    let scanned = scan(&source)?;
    let mut session = reattach(&source, scanned, prev);

    // Crash detection (spec §6 rev 3; DESIGN.md §4 2d): the session
    // breadcrumb points at the in-flight dest of a crashed apply — that is
    // what makes "detected on next launch" work, since the journal lives in
    // DEST while launches open SOURCE. `find_startup_crash` (Task A1) routes
    // both detection channels (breadcrumb + source-dir probe) into one
    // result; a breadcrumb whose dest carries no journal is stale (crash
    // before the first journal write, or a vanished dest) and is cleared
    // rather than haunting every future launch. Done before wrapping
    // `session` in Rc/RefCell — this is a plain startup check, not part of
    // the live event-loop state. The `Found` arm is handled below, once
    // `app`/`session`/`applied` exist (Task A3 wires the 2d panel there).
    let scan = startup::find_startup_crash(&mut session, &source);
    if let Some(d) = scan.stale_cleared.as_ref() {
        // Autosave the cleared breadcrumb immediately so a repeat crash
        // right after launch can't resurrect it from the on-disk session.
        let _ = save(&session, &source.join(SESSION_FILE));
        eprintln!(
            "stale pending_apply breadcrumb cleared (no journal at {}); proceeding",
            d.display()
        );
    }
    let startup_crash = scan.crash; // Option<CrashInfo>, handled after the app is built

    if refuse_empty(session.shots.is_empty(), startup_crash.is_some()) {
        return Err(format!("no photos found in {}", source.display()).into());
    }

    let app = AppWindow::new()?;
    let session = Rc::new(RefCell::new(session));
    let filter = Rc::new(RefCell::new(Filter::All));
    // Loupe zoom (zoom.rs): pure view state — nothing about it is saved, so no
    // zoom path ever sets `dirty`.
    let zoom = Rc::new(RefCell::new(zoom::ZoomState::default()));
    // Sticky "prefer RAW" display source (r): persists across navigation like zoom.
    let show_raw = Rc::new(std::cell::Cell::new(false));
    let cache = Arc::new(Mutex::new(pipeline::LruCache::new(CACHE_BUDGET)));
    // Full-res frames while zoomed: the current shot + the preloaded next one
    // (spec §3.6). Kept out of the fit LRU so they never evict its neighbors.
    let full = Arc::new(Mutex::new(FullCache::new(2)));
    // Filled by the delivery hop (a `Send` closure, hence Arc<Mutex>).
    let dims: Arc<Mutex<DimsMap>> = Arc::new(Mutex::new(HashMap::new()));
    // Shots whose develop failed (indices: one folder only). Written by the
    // delivery hop, read by request_current, refresh_view and the `r` arm.
    let failures = Arc::new(Mutex::new(ui::DevelopFailures::default()));
    // `usize::MAX` = nothing requested yet, so the first request is never "same".
    let shown = Arc::new(Mutex::new(LoupeShown {
        index: usize::MAX,
        source: Source::Camera,
        zoomed: false,
        painted: None,
        showing_full: false,
        full_keep: Vec::new(),
    }));
    // Direction of the last navigation: the full-res preload follows it.
    let last_forward = Rc::new(Cell::new(true));
    // Wheel travel (logical px) not yet turned into a zoom step.
    let wheel_acc = Rc::new(Cell::new(0.0f32));
    // The shot the loupe is showing — the delivery-time freshness check reads
    // this on the event loop before painting any decode result.
    let current_shot = Arc::new(std::sync::atomic::AtomicUsize::new(
        session.borrow().current,
    ));
    // Mirrors `pipeline.generation` at the moment `request_current` last
    // bumped it (I2). `Pipeline::bump()` happens before the current-shot
    // `enqueue`, so this is the SAME generation stamped onto that request's
    // `Request.generation` — a delivery whose `req.generation` is older than
    // this is a superseded decode (e.g. a `Z`-toggle's stale `Fit`) and must
    // not paint even if its index still matches the current shot.
    let current_gen = Arc::new(std::sync::atomic::AtomicU64::new(0));
    // Debounced-autosave dirty flag (spec §12: never a sync fsync per keypress).
    let dirty = Rc::new(std::cell::Cell::new(false));
    // Set by applyflow's on_apply_finished once a successful apply retires
    // source/.fastcull.json into dest. Post-apply, the session record lives
    // in dest; the autosave timer and exit-flush below must not resurrect
    // the retired source copy.
    let applied = Rc::new(std::cell::Cell::new(false));

    // Decode pipeline. on_ready DROPS STALE RESULTS AT DELIVERY (§12): results
    // land in completion order, so a prefetched NEIGHBOR or a superseded decode
    // must never repaint the loupe — cache everything, paint only the current
    // shot's result. (This check is load-bearing: without it, holding → paints
    // whichever of the ±N prefetches decodes last.)
    let weak = app.as_weak();
    let cache_w = cache.clone();
    let full_w = full.clone();
    let dims_w = dims.clone();
    let failures_w = failures.clone();
    let shown_w = shown.clone();
    let cur_w = current_shot.clone();
    let gen_w = current_gen.clone();
    let pipeline = Arc::new(Pipeline::spawn(3, move |res| {
        let weak = weak.clone();
        let cache_w = cache_w.clone();
        let full_w = full_w.clone();
        let dims_w = dims_w.clone();
        let failures_w = failures_w.clone();
        let shown_w = shown_w.clone();
        let cur_w = cur_w.clone();
        let gen_w = gen_w.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(app) = weak.upgrade() {
                // I2: freshness gates the PAINT only — index alone is not
                // enough (a still-in-flight OLD Fit for the current index
                // must not overwrite a fresh Full after a `Z` toggle bumps
                // the generation). `should_paint` keeps that rule for Fit
                // results (bar the shown shot's own real fit, which may
                // replace a thumbnail interim); a Full one paints only while
                // zoomed AND for the exact shot + source on screen, whatever
                // its generation, so a preload that lands after the user
                // flipped onto it is used rather than decoded twice — once,
                // and never a failed decode's placeholder. Fit caching stays
                // unconditional below: a decoded image is valid for its index
                // regardless of staleness. Full caching is not (R8,
                // `cache_full`): only real decodes of the keep-set's shots
                // may enter the cap-2 `FullCache`, so a late, no-longer-
                // wanted full decode can't evict the current or preload frame
                // (spec §3.6 memory bound) and a placeholder is never served
                // in place of a retry.
                let is_fresh = pipeline::is_fresh_delivery(
                    &res.req,
                    cur_w.load(Ordering::SeqCst),
                    gen_w.load(Ordering::SeqCst),
                );
                let key = CacheKey {
                    index: res.req.index,
                    source: res.source,
                };
                // A develop that failed arrives as the `Camera` image it fell back
                // to (never cached under `Developed`): remember it, then cache and
                // paint-check it like any other camera delivery.
                if res.develop_failed {
                    failures_w.lock().unwrap().record(key.index);
                }
                // A neighbour's placeholder is dropped: that tile keeps its
                // thumbnail or grey, as for a neighbour's failed JPEG decode, and
                // landing on the shot later requests its camera image.
                if res.develop_failed
                    && res.source_dims.is_none()
                    && key.index != cur_w.load(Ordering::SeqCst)
                {
                    return;
                }
                // Source size first: the zoom geometry and the R6 gate read it.
                if let Some(d) = res.source_dims {
                    dims_w.lock().unwrap().insert(key, d);
                }
                let is_full = matches!(res.target, TargetSize::Full);
                let (paint, for_shown, zoomed, keep_full) = {
                    let sh = shown_w.lock().unwrap();
                    let d = Delivery {
                        index: key.index,
                        source: key.source,
                        full: is_full,
                        fresh: is_fresh,
                        real: res.source_dims.is_some(),
                    };
                    (
                        should_paint(&d, &sh.as_shown()),
                        key.index == sh.index && key.source == sh.source,
                        sh.zoomed,
                        cache_full(&d, &sh.full_keep),
                    )
                };
                if is_full {
                    if keep_full {
                        full_w.lock().unwrap().put(key, res.image.clone());
                    }
                    if paint {
                        // The mini-map is left alone: it holds this shot's
                        // fit, or stays empty until that lands — never a
                        // second texture of the full frame.
                        ui::set_loupe(&app, &res.image);
                        let mut sh = shown_w.lock().unwrap();
                        let source_changed = sh.painted != Some(res.source);
                        sh.painted = Some(res.source);
                        sh.showing_full = true;
                        drop(sh);
                        // The HUD follows the painted source; refresh only when
                        // that changed (a refresh rebuilds the filmstrip, which
                        // JPEG mode must not pay for). The hop reaches
                        // `refresh_view` through the callback, and only with
                        // no guard held (it locks the same mutexes).
                        if source_changed {
                            app.invoke_thumbs_updated();
                        }
                    }
                } else {
                    cache_w.lock().unwrap().put(key, res.image.clone());
                    if paint {
                        let image = ui::set_loupe(&app, &res.image);
                        let mut sh = shown_w.lock().unwrap();
                        sh.painted = Some(res.source);
                        sh.showing_full = false;
                        drop(sh);
                        app.set_minimap_image(image); // same texture, no copy
                    } else if zoomed && for_shown && res.source_dims.is_some() {
                        // A full-res frame is already up: the fit decode
                        // still makes the best mini-map thumbnail.
                        app.set_minimap_image(to_slint_image(&res.image));
                    }
                    // Neighbor prefetches land here too (spec §12 "tiles
                    // refine lazily") — hop through the Send-safe slint
                    // callback rather than capturing refresh_view (an
                    // Rc-based closure) directly in this Send closure.
                    app.invoke_thumbs_updated();
                }
                // The shown image's size may just have become known: re-lay
                // the zoom out. Same Send-safe hop — `viewport-changed`'s
                // handler is the Rc-held `relayout`.
                if for_shown && res.source_dims.is_some() {
                    app.invoke_viewport_changed();
                }
                // Last, with every guard dropped (the handler locks the same
                // mutexes): the shot now routes to `Camera`, whose image is cached.
                if res.develop_failed && key.index == cur_w.load(Ordering::SeqCst) {
                    app.invoke_develop_failed();
                }
            }
        });
    }));

    // Helper: push the zoom view (geometry, mini-map box, %) for the current
    // shot onto the loupe. Cheap — never decodes — so pan/drag/wheel/mini-map
    // and every resize call only this (Review Focus 5). Also the
    // `viewport-changed` handler, which is how the Send delivery hop reaches it.
    let relayout = {
        let zoom = zoom.clone();
        let shown = shown.clone();
        let dims = dims.clone();
        let app_w = app.as_weak();
        move || {
            let Some(app) = app_w.upgrade() else { return };
            let d = shown_dims(&shown, &dims);
            ui::apply_zoom_layout(&app, &zoom.borrow(), d, app.window().scale_factor());
        }
    };

    // Helper: (re)request current + prefetch neighbors after any navigation,
    // and after every flip of zoom on/off (the decode target changes).
    let request_current = {
        let session = session.clone();
        let filter = filter.clone();
        let zoom = zoom.clone();
        let show_raw = show_raw.clone();
        let failures = failures.clone();
        let cache = cache.clone();
        let full = full.clone();
        let shown = shown.clone();
        let last_forward = last_forward.clone();
        let wheel_acc = wheel_acc.clone();
        let pipeline = pipeline.clone();
        let current_shot = current_shot.clone();
        let current_gen = current_gen.clone();
        let relayout = relayout.clone();
        let app_w = app.as_weak();
        move || {
            {
                let s = session.borrow();
                if s.shots.is_empty() {
                    return;
                }
                // I2: bump BEFORE storing/enqueuing, and store the SAME value
                // that `enqueue` below will stamp onto this request's
                // `Request.generation` — so the freshly-enqueued current
                // request can never be seen as stale by `on_ready`.
                let new_gen = pipeline.bump(); // latest-wins: supersede in-flight requests
                current_gen.store(new_gen, Ordering::SeqCst);
                let cur = s.current;
                current_shot.store(cur, Ordering::SeqCst); // delivery freshness anchor
                let z = *zoom.borrow();
                let failed = |i: usize| failures.lock().unwrap().failed(i);
                // A failure found while this shot was a neighbour: tell the user
                // the first time they land on it.
                let toast = failures
                    .lock()
                    .unwrap()
                    .take_toast(cur, &s.shots[cur], show_raw.get());
                if let Some(t) = toast
                    && let Some(app) = app_w.upgrade()
                {
                    app.invoke_show_toast(t.into(), -1);
                }
                let (_, source) = ui::request_for(&s.shots[cur], show_raw.get(), failed(cur));
                let cur_key = CacheKey { index: cur, source };
                // Point the delivery hop's paint rule at this shot + source.
                // `same`: the shot + source already requested (a zoom flip, a
                // click on the current tile). That does NOT mean it is on
                // screen — an unzoomed navigation with no cached fit leaves
                // the previous shot up until its decode lands — which is what
                // `painted` tracks.
                // Same shot, other source (`r`): that image is still this
                // shot's and still on screen, so `painted` stays (`Up::OtherSource`).
                let (same, on_screen) = {
                    let mut sh = shown.lock().unwrap();
                    let same_shot = sh.index == cur;
                    let same = same_shot && sh.source == source;
                    let on_screen = up(same_shot, sh.painted, sh.showing_full, source);
                    if !same_shot {
                        // Whatever is up is another shot's.
                        sh.painted = None;
                        sh.showing_full = false;
                    }
                    sh.index = cur;
                    sh.source = source;
                    sh.zoomed = z.active;
                    (same, on_screen)
                };
                // Leftover wheel travel was scrolled at another photo or
                // zoom: drop it on navigation and on leaving zoom.
                if !same || !z.active {
                    wheel_acc.set(0.0);
                }
                // Full-res frames worth holding (spec §3.6 memory bound): the
                // current one, plus while zoomed the next shot in the
                // direction of travel, preloaded below. Not zoomed: only the
                // current one's, so `Z` right back is instant. The delivery
                // hop caches no other full decode (R8).
                let preload = if z.active {
                    step_filtered(&s, *filter.borrow(), last_forward.get())
                } else {
                    None
                };
                let preload_key = preload.map(|p| {
                    let (_, source) = ui::request_for(&s.shots[p], show_raw.get(), failed(p));
                    CacheKey { index: p, source }
                });
                let keep = full_keep(cur_key, preload_key, z.active);
                full.lock().unwrap().retain_only(&keep);
                shown.lock().unwrap().full_keep = keep;
                let mark = |painted: Option<Source>, full: bool| {
                    let mut sh = shown.lock().unwrap();
                    sh.painted = painted;
                    sh.showing_full = full;
                };
                if z.active {
                    let full_img = full.lock().unwrap().get(cur_key);
                    let fit_img = cache.lock().unwrap().get(cur_key);
                    // Show something of THIS shot at once, never the previous
                    // one (spec §3.6): its cached full-res frame, else its fit
                    // decode scaled to the zoom (soft until the full lands),
                    // else nothing — unless this shot is already up.
                    if let Some(app) = app_w.upgrade() {
                        let mut fit_up = None;
                        let i = interim(full_img.is_some(), fit_img.is_some());
                        match zoomed_paint(i, on_screen) {
                            ZoomedPaint::Full => {
                                if let Some(img) = &full_img {
                                    ui::set_loupe(&app, img);
                                    mark(Some(source), true);
                                }
                            }
                            ZoomedPaint::Fit => {
                                if let Some(img) = &fit_img {
                                    fit_up = Some(ui::set_loupe(&app, img));
                                    mark(Some(source), false);
                                }
                            }
                            ZoomedPaint::Clear => {
                                ui::clear_loupe(&app);
                                mark(None, false);
                            }
                            // Already up (e.g. its full frame: skip a ~180 MB
                            // re-marshal).
                            ZoomedPaint::Keep => {}
                        }
                        // Mini-map: this shot's fit decode only, never the
                        // full-res frame.
                        match minimap_paint(fit_img.is_some(), on_screen) {
                            MiniMapPaint::Fit => {
                                if let Some(img) = &fit_img {
                                    let thumb = fit_up.unwrap_or_else(|| to_slint_image(img));
                                    app.set_minimap_image(thumb);
                                }
                            }
                            MiniMapPaint::Keep => {}
                            MiniMapPaint::Clear => app.set_minimap_image(slint::Image::default()),
                        }
                    }
                } else {
                    // Show the cached fit decode immediately. The mini-map
                    // (hidden until zoom) takes the same texture, so it never
                    // holds another shot's fit while this one is up.
                    if let Some(app) = app_w.upgrade()
                        && let Some(img) = cache.lock().unwrap().get(cur_key)
                    {
                        app.set_minimap_image(ui::set_loupe(&app, &img));
                        mark(Some(source), false);
                    }
                }
                // The decodes, in priority order: current (fit first while
                // zoomed — quick, it becomes the soft interim + mini-map while
                // the full-res one decodes), zoom's preload, then neighbour
                // prefetches (thumb_first: an embedded EXIF thumbnail paints the
                // filmstrip tile instantly, spec §12; the current-shot request
                // wants the real decode, not a low-res thumbnail flash). No
                // pending-set (R5): a request dropped as stale never delivers,
                // so tracking in-flight decodes would leak.
                let ctx = ui::WantCtx {
                    show_raw: show_raw.get(),
                    zoomed: z.active,
                    preload,
                    failed: &failed,
                    fit_cached: &|key| cache.lock().unwrap().contains(key),
                    full_cached: &|key| full.lock().unwrap().get(key).is_some(),
                };
                let (develops, camera): (Vec<_>, Vec<_>) = ui::wants(&s, &ctx)
                    .into_iter()
                    .partition(|w| w.key.source == Source::Developed);
                for w in camera {
                    pipeline.enqueue(w);
                }
                // Every call, even empty: JPEG mode's empty batch abandons a running develop.
                pipeline.submit_develops(develops);
            }
            // The photo (or zoom mode) changed: re-lay out for the new dims.
            relayout();
        }
    };

    // Refresh HUD + filmstrip from current state.
    let refresh_view = {
        let session = session.clone();
        let filter = filter.clone();
        let show_raw = show_raw.clone();
        let failures = failures.clone();
        let cache = cache.clone();
        let shown = shown.clone();
        let app_w = app.as_weak();
        move || {
            let Some(app) = app_w.upgrade() else { return };
            let s = session.borrow();
            let failed = |i: usize| failures.lock().unwrap().failed(i);
            let wanted = s.shots.get(s.current).map_or(Source::Camera, |shot| {
                ui::request_for(shot, show_raw.get(), failed(s.current)).1
            });
            let painted = {
                let sh = shown.lock().unwrap();
                (sh.index == s.current).then_some(sh.painted).flatten()
            };
            let h = ui::hud_text(&s, *filter.borrow(), wanted, painted);
            app.set_hud_tier(h.tier.into());
            app.set_hud_tags(h.tags.into());
            app.set_hud_counts(h.counts.into());
            app.set_hud_progress(h.progress.into());
            app.set_filter_label(h.filter_label.into());
            app.set_hud_filename(h.filename.into());
            app.set_hud_has_raw(h.has_raw);
            app.set_hud_showing_raw(h.showing_raw);
            app.set_hud_raw_pending(h.raw_pending);
            app.set_hud_raw_only(h.raw_only);
            app.set_hud_position(h.position.into());
            app.set_hud_exif(h.exif.into());
            let c = s.counts();
            app.set_count_best(c.bests as i32);
            app.set_count_pick(c.picks as i32);
            app.set_count_keep(c.keep as i32);
            app.set_count_rest(c.rest as i32);
            app.set_count_reject(c.rejected as i32);
            let mut cache = cache.lock().unwrap();
            let grey = pipeline::grey_thumb();
            // The shot's wanted image, else the other source's (a tile never
            // goes grey while its develop is pending), else grey.
            let mut thumb_for = |i: usize| {
                let (_, source) = ui::request_for(&s.shots[i], show_raw.get(), failed(i));
                let key = CacheKey { index: i, source };
                cache
                    .get(key)
                    .or_else(|| {
                        cache.peek(CacheKey {
                            source: source.other(),
                            ..key
                        })
                    })
                    .map(|im| to_slint_image(&im))
                    .unwrap_or_else(|| grey.clone())
            };
            ui::refresh_filmstrip(&app, &s, *filter.borrow(), FILMSTRIP_BUFFER, &mut thumb_for);
        }
    };

    // Lazy tile refinement (spec §12): the decode pipeline's event-loop hop
    // (on_ready, above) invokes this slint callback after a prefetched
    // neighbor's FIT-target result is cached, so the filmstrip repaints from
    // grey without waiting for the next user event. Registered here (after
    // refresh_view exists) rather than captured in the pipeline closure
    // itself, since that closure must stay Send and refresh_view holds Rc
    // state.
    {
        let refresh_view = refresh_view.clone();
        app.on_thumbs_updated(move || {
            refresh_view();
        });
    }

    // A develop failed for the current shot (raised by the delivery hop, which
    // holds no guard): it now routes to `Camera`, whose image is cached, so it
    // paints at once under a dim badge.
    {
        let request_current = request_current.clone();
        let refresh_view = refresh_view.clone();
        app.on_develop_failed(move || {
            request_current();
            refresh_view();
        });
    }

    // Toast (Task 9b, DESIGN §4 2g): a single transient pill, auto-cleared by
    // a restartable SingleShot timer — repeated calls just push the clear
    // time back (`Timer::start`'s doc: "If the timer has been started
    // previously, then it will be restarted"). `Timer` itself isn't `Clone`,
    // so it's wrapped in `Rc` — that lets this closure be `.clone()`d for the
    // `show-toast` Slint callback below without a second timer/duplicated
    // clear logic.
    let show_toast = {
        let app_w = app.as_weak();
        let timer: Rc<slint::Timer> = Rc::new(slint::Timer::default());
        move |text: String, code: i32| {
            let Some(app) = app_w.upgrade() else { return };
            app.set_toast_text(text.into());
            app.set_toast_code(code);
            let app_w2 = app_w.clone();
            timer.start(
                slint::TimerMode::SingleShot,
                std::time::Duration::from_millis(2500),
                move || {
                    if let Some(app) = app_w2.upgrade() {
                        app.set_toast_text("".into());
                    }
                },
            );
        }
    };
    // `show-toast` callback: lets applyflow (Task 12, a separate module) reach
    // the same helper on apply completion without threading an extra Rc
    // closure through `wire_apply_dialog`'s signature (Task 9b amendment —
    // "expose as an AppWindow callback ... pick the simpler").
    {
        let show_toast = show_toast.clone();
        app.on_show_toast(move |text, code| show_toast(text.to_string(), code));
    }

    // Helper: run one zoom-model mutation against the current frame (photo +
    // viewport, physical px). A flip of zoom on/off re-requests the current
    // shot (Full while zoomed, Fit when not); anything else only re-lays out —
    // pan, drag, wheel and mini-map never decode (Review Focus 5). A no-op
    // while the shot's source size is unknown (R6). Never sets `dirty`: zoom
    // is view state, nothing about it is saved.
    let zoom_apply = {
        let shown = shown.clone();
        let zoom = zoom.clone();
        let dims = dims.clone();
        let request_current = request_current.clone();
        let relayout = relayout.clone();
        let app_w = app.as_weak();
        move |f: &dyn Fn(&mut zoom::ZoomState, zoom::Size, zoom::Size)| {
            let Some(app) = app_w.upgrade() else { return };
            let Some((photo, vp)) = zoom_frame(&app, &shown, &dims) else {
                return;
            };
            let was = zoom.borrow().active;
            f(&mut zoom.borrow_mut(), photo, vp);
            if zoom.borrow().active != was {
                request_current();
            } else {
                relayout();
            }
        }
    };
    // Helper: leave zoom (Z / Esc / double-click while zoomed). Needs no
    // source size, so it works even while R6 holds back every other zoom input.
    let leave_zoom = {
        let zoom = zoom.clone();
        let request_current = request_current.clone();
        move || {
            if zoom.borrow().active {
                zoom.borrow_mut().exit();
                request_current();
            }
        }
    };

    // Key dispatch: pure map -> action -> mutate model or UI state, then refresh.
    {
        let session = session.clone();
        let filter = filter.clone();
        let zoom = zoom.clone();
        let show_raw = show_raw.clone();
        let failures = failures.clone();
        let last_forward = last_forward.clone();
        let request_current = request_current.clone();
        let zoom_apply = zoom_apply.clone();
        let leave_zoom = leave_zoom.clone();
        let refresh_view = refresh_view.clone();
        let app_w = app.as_weak();
        let source = source.clone();
        let dirty = dirty.clone();
        let show_toast = show_toast.clone();
        let applied = applied.clone();
        app.on_key_pressed(move |text, ctrl, shift| {
            let Some(app) = app_w.upgrade() else {
                return false;
            };
            // Crash-recovery gate (Task A3) FIRST, ahead of every other
            // context: the 2d panel is shown at launch, before culling ever
            // starts, and has no keyboard dismiss (matches the design) — so
            // it swallows every key rather than letting any culling/help/tag/
            // apply keymap leak through underneath it.
            if app.get_crash_open() {
                return true;
            }
            // Help overlay gating (Task 9b) FIRST and separate from the pure
            // §9 keymap below: while it's open, only `?`/Escape do anything
            // (close it) and every other key is swallowed outright, so none
            // of the loupe/tag/apply keymaps can leak through underneath the
            // sheet.
            if app.get_help_open() {
                if text == "?" || text == "Escape" {
                    app.set_help_open(false);
                }
                return true;
            }
            // M-1: Apply dialog keyboard dismiss, mirroring the help_open
            // gate above — Escape closes it, but only when the worker
            // thread isn't mid-apply (abandoning the progress view would
            // orphan the journal-polling UI with no way back to see the
            // outcome). The pure §9 keymap stays inert for ApplyDialog
            // either way (key_to_action returns None for ctx != Loupe).
            if app.get_apply_open() && text == "Escape" && !app.get_apply_running() {
                app.set_apply_open(false);
                return true;
            }
            let ctx = if app.get_help_open() {
                // Unreachable given the early return above — kept so the pure
                // layer stays inert here too if that gate is ever changed
                // (belt and braces, key_to_action already treats Help like
                // any other non-Loupe modal context).
                InputContext::Help
            } else if app.get_tag_open() {
                InputContext::TagEntry
            } else if app.get_apply_open() {
                InputContext::ApplyDialog
            } else if zoom.borrow().active {
                // Zoom mode: arrows pan (never navigate), Esc leaves zoom.
                InputContext::LoupeZoomed
            } else {
                InputContext::Loupe
            };
            let Some(key) = to_key(&text) else {
                return false;
            };
            let mods = input::Modifiers {
                control: ctrl,
                shift,
                ..Default::default()
            };
            let Some(action) = key_to_action(key, mods, ctx) else {
                return false;
            };
            match action {
                Action::CycleFilter => {
                    let nf = next_filter(*filter.borrow());
                    *filter.borrow_mut() = nf;
                    // Snap the loupe onto the new working set: if the current
                    // shot no longer passes, jump to the nearest shot that does
                    // (at/after current, else before) so the big image follows
                    // the filter instead of lingering on a now-hidden shot until
                    // the next Space. `nearest_passing` mirrors the filmstrip's
                    // own re-centering (ui::build_filmstrip_window), so the loupe
                    // and the strip stay in agreement. No match anywhere -> stay
                    // put (nothing better to show; the strip just goes empty).
                    let snap = {
                        let s = session.borrow();
                        if passes(nf, s.decision(s.current)) {
                            None
                        } else {
                            nearest_passing(&s, nf, s.current)
                        }
                    };
                    if let Some(idx) = snap {
                        {
                            let mut s = session.borrow_mut();
                            last_forward.set(idx >= s.current);
                            s.current = idx;
                            s.mark_visited(idx);
                        }
                        dirty.set(true); // current moved -> debounced autosave persists it
                        request_current();
                    }
                    refresh_view();
                    // Toast (DESIGN §4 2g): the new filter's label + a dot in
                    // its tier color; `All` has no ladder floor, so no dot.
                    let (label, code) = match nf {
                        Filter::All => ("filter: All", -1),
                        Filter::Keep => ("filter: >=Keep", 1),
                        Filter::Pick => ("filter: >=Pick", 2),
                        Filter::Best => ("filter: >=Best", 3),
                        Filter::Rejects => ("filter: Rejects", 4),
                    };
                    show_toast(label.to_string(), code);
                }
                // Zoom actions get explicit arms — they must never reach
                // `other =>` below, which sets `dirty` (zoom is never saved).
                Action::ToggleZoom => {
                    // Z: entering needs this shot's source size (R6); leaving never does.
                    if zoom.borrow().active {
                        leave_zoom();
                    } else {
                        zoom_apply(&|z, photo, vp| z.toggle(photo, vp));
                    }
                }
                // + / −: one step about the centre of the screen.
                Action::ZoomIn => {
                    zoom_apply(&|z, photo, vp| {
                        z.zoom_step(true, (vp.w / 2.0, vp.h / 2.0), photo, vp)
                    });
                }
                Action::ZoomOut => {
                    zoom_apply(&|z, photo, vp| {
                        z.zoom_step(false, (vp.w / 2.0, vp.h / 2.0), photo, vp)
                    });
                }
                Action::Pan(dir, amount) => {
                    zoom_apply(&|z, photo, vp| z.pan(dir, amount, photo, vp));
                }
                Action::ExitZoom => leave_zoom(),
                Action::ToggleRawPreview => {
                    let outcome = {
                        let s = session.borrow();
                        s.shots.get(s.current).map(|shot| {
                            ui::on_raw_key(
                                shot,
                                show_raw.get(),
                                failures.lock().unwrap().failed(s.current),
                            )
                        })
                    };
                    if let Some(o) = outcome {
                        if o.flip {
                            show_raw.set(!show_raw.get());
                            request_current(); // re-decode current at the new source
                            refresh_view(); // repaint the badge + filename now
                        }
                        show_toast(o.toast, -1);
                    }
                }
                Action::OpenTagEntry => {
                    // Prefill existing tags, then leave the caret on a fresh empty
                    // segment (trailing ", ") so the autocomplete shows ALL tags by
                    // default — the user can Tab straight into the list. Fire
                    // tag_changed once to populate that initial list.
                    let prefill = {
                        let s = session.borrow();
                        let existing = s.decision(s.current).tags.join(", ");
                        if existing.is_empty() {
                            String::new()
                        } else {
                            format!("{existing}, ")
                        }
                    };
                    app.set_tag_text(prefill.clone().into());
                    app.set_tag_active_index(-1);
                    app.set_tag_open(true);
                    app.invoke_tag_changed(prefill.into());
                }
                Action::OpenApply => {
                    // Prefill + validate + open, all in `applyflow`'s handler —
                    // the dialog's state belongs with the rest of its wiring,
                    // not in the key dispatcher.
                    app.invoke_open_apply_dialog();
                }
                Action::ForceSave => {
                    // Ctrl+S: immediate, and the debounce flag is satisfied.
                    // I4: post-apply, the session record lives in dest; do
                    // not resurrect the retired source copy (mirrors the
                    // autosave timer + exit-flush guards on `applied.get()`
                    // above/below).
                    dirty.set(false);
                    if applied.get() {
                        show_toast(
                            "session already applied (record is in the destination)".to_string(),
                            -1,
                        );
                    } else {
                        let _ = save(&session.borrow(), &source.join(SESSION_FILE));
                        show_toast("session saved".to_string(), -1);
                    }
                }
                Action::ToggleHelp => {
                    app.set_help_open(true);
                }
                Action::ToggleFullscreen => {
                    // F11: OS-level window fullscreen. The winit backend is
                    // enabled, so Slint's `Window::set_fullscreen` toggles it
                    // live. Orthogonal to focus mode (Enter) — the two compose
                    // into a fully immersive view. No model/session change, so no
                    // dirty flag and no refresh.
                    let w = app.window();
                    w.set_fullscreen(!w.is_fullscreen());
                }
                Action::ToggleFocus => {
                    // Enter: in-app focus/zen mode — hide every HUD panel and the
                    // filmstrip so only the photo (plus a faint "press enter to
                    // exit" hint) remains. Pure view state on the AppWindow; the
                    // `.slint` `visible:` bindings + the filmstrip `if` do the
                    // hiding. Navigation still works while it's on.
                    app.set_focus_mode(!app.get_focus_mode());
                }
                Action::Undo => {
                    // Session::undo() (culler-core, untouched here) only
                    // returns whether it reverted anything — not which stem
                    // or tier. The toast approximates with the CURRENT shot
                    // (the shot a tier/tag edit almost always targets) rather
                    // than threading a richer return type back through core.
                    let reverted = session.borrow_mut().undo();
                    let (text, code) = if reverted {
                        dirty.set(true);
                        refresh_view();
                        let s = session.borrow();
                        let cur = s.current;
                        let text = match s.shots.get(cur) {
                            Some(shot) => format!("undo {}", shot.stem),
                            None => "undo".to_string(),
                        };
                        (text, ui::tier_color_code(s.decision(cur)))
                    } else {
                        ("nothing to undo".to_string(), -1)
                    };
                    show_toast(text, code);
                }
                other => {
                    let before = session.borrow().current;
                    apply_action(
                        other,
                        &mut session.borrow_mut(),
                        auto_advance,
                        *filter.borrow(),
                    );
                    let after = session.borrow().current;
                    if after != before {
                        last_forward.set(after > before); // steers the full-res preload
                        request_current();
                    }
                    // Autosave is DEBOUNCED (flag + timer below) — a synchronous
                    // serialize+fsync per keypress fights §12 sub-frame navigation.
                    dirty.set(true);
                    refresh_view();
                }
            }
            true
        });
    }

    // Filmstrip click -> jump.
    {
        let session = session.clone();
        let filter = filter.clone();
        let last_forward = last_forward.clone();
        let request_current = request_current.clone();
        let refresh_view = refresh_view.clone();
        let dirty = dirty.clone();
        let app_w = app.as_weak();
        app.on_film_clicked(move |offset| {
            // Modal-isolation belt (F3/F5): the modal's TouchArea backdrop should
            // already swallow this click, but never mutate session.current/visited
            // or mark dirty if a click ever reaches here while a modal owns input.
            if app_w.upgrade().is_some_and(|a| modal_open(&a)) {
                return;
            }
            let (indices, _) =
                ui::build_filmstrip_window(&session.borrow(), *filter.borrow(), FILMSTRIP_BUFFER);
            if let Some(&idx) = indices.get(offset as usize) {
                let cur = session.borrow().current;
                if idx != cur {
                    last_forward.set(idx > cur); // steers the full-res preload
                }
                session.borrow_mut().current = idx;
                session.borrow_mut().mark_visited(idx);
                dirty.set(true); // picked up by the debounced autosave
                request_current();
                refresh_view();
            }
        });
    }

    // Resize / F11 while zoomed: keep the % and the spot, re-clamp (spec §4
    // call 7). May fire several times per resize — relayout only, so cheap.
    app.on_viewport_changed(relayout.clone());

    // Loupe pointer input -> zoom (loupe.slint / hud.slint report it; zoom.rs
    // owns the math). Slint hands us logical px; the zoom model works in
    // physical px, so pointer values are scaled by the window's scale factor.
    // Each handler carries the filmstrip's modal belt: a wheel event over a
    // modal's backdrop is not swallowed by its TouchArea and would reach here.
    {
        let zoom_apply = zoom_apply.clone();
        let app_w = app.as_weak();
        app.on_loupe_drag(move |dx, dy| {
            let Some(app) = app_w.upgrade() else { return };
            if modal_open(&app) {
                return;
            }
            let sf = app.window().scale_factor();
            zoom_apply(&|z, photo, vp| z.drag_by(dx * sf, dy * sf, photo, vp));
        });
    }
    {
        let zoom_apply = zoom_apply.clone();
        let wheel_acc = wheel_acc.clone();
        let app_w = app.as_weak();
        app.on_loupe_wheel(move |delta_y, x, y| {
            let Some(app) = app_w.upgrade() else { return };
            if modal_open(&app) {
                return;
            }
            // Positive delta-y = wheel turned away from the user (winit
            // `LineDelta` y > 0, X11 button 4) = zoom in, toward the pointer.
            let (steps, rest) = zoom::wheel_steps(wheel_acc.get(), delta_y);
            wheel_acc.set(rest);
            if steps == 0 {
                return;
            }
            let sf = app.window().scale_factor();
            let at = (x * sf, y * sf);
            zoom_apply(&|z, photo, vp| {
                for _ in 0..steps.unsigned_abs() {
                    z.zoom_step(steps > 0, at, photo, vp);
                }
            });
        });
    }
    {
        let zoom = zoom.clone();
        let zoom_apply = zoom_apply.clone();
        let leave_zoom = leave_zoom.clone();
        let app_w = app.as_weak();
        app.on_loupe_double_click(move |x, y| {
            let Some(app) = app_w.upgrade() else { return };
            if modal_open(&app) {
                return;
            }
            // Zoomed: back to the whole photo. Fit: zoom in on the clicked spot.
            if zoom.borrow().active {
                leave_zoom();
            } else {
                let sf = app.window().scale_factor();
                let at = (x * sf, y * sf);
                zoom_apply(&|z, photo, vp| z.double_click(at, photo, vp));
            }
        });
    }
    {
        let zoom_apply = zoom_apply.clone();
        let app_w = app.as_weak();
        app.on_minimap_pick(move |fx, fy| {
            if app_w.upgrade().is_some_and(|a| modal_open(&a)) {
                return;
            }
            // Photo fractions: no scale factor involved.
            zoom_apply(&|z, photo, vp| z.center_on(fx, fy, photo, vp));
        });
    }

    // Tag entry commit / cancel.
    {
        let session = session.clone();
        let refresh_view = refresh_view.clone();
        let dirty = dirty.clone();
        let app_w = app.as_weak();
        app.on_tag_committed(move |text| {
            let Some(app) = app_w.upgrade() else { return };
            let idx = session.borrow().current;
            session.borrow_mut().set_tags(idx, parse_tags(&text));
            app.set_tag_open(false);
            dirty.set(true); // picked up by the debounced autosave
            refresh_view();
        });
    }
    {
        let app_w = app.as_weak();
        app.on_tag_cancelled(move || {
            if let Some(a) = app_w.upgrade() {
                a.set_tag_open(false);
            }
        });
    }
    {
        let session = session.clone();
        let app_w = app.as_weak();
        app.on_tag_changed(move |text| {
            if let Some(app) = app_w.upgrade() {
                let counts = session.borrow().tag_counts();
                let (last, exclude) = ui::tag_segments(&text);
                let model: Vec<crate::TagSuggestion> =
                    ui::suggest_tags_counted(&counts, &last, &exclude)
                        .into_iter()
                        .map(|(prefix, rest, count)| crate::TagSuggestion {
                            prefix: prefix.into(),
                            rest: rest.into(),
                            count,
                        })
                        .collect();
                app.set_tag_suggestions(Rc::new(slint::VecModel::from(model)).into());
                app.set_tag_active_index(-1); // rebuilt list -> no active row
            }
        });
    }
    // Accept a highlighted/clicked suggestion into the current comma-segment,
    // then leave the entry open (trailing ", ") so the user can keep adding
    // tags. Rebuilds suggestions for the now-empty next segment. Distinct from
    // `on_tag_committed`, which finalizes the whole field and closes.
    {
        let session = session.clone();
        let app_w = app.as_weak();
        app.on_tag_accept_suggestion(move |index| {
            let Some(app) = app_w.upgrade() else { return };
            let text = app.get_tag_text().to_string();
            let counts = session.borrow().tag_counts();
            let (last, exclude) = ui::tag_segments(&text);
            let rows = ui::suggest_tags_counted(&counts, &last, &exclude);
            if let Some((prefix, rest, _)) = rows.get(index as usize) {
                let chosen = format!("{prefix}{rest}");
                let mut kept = exclude.clone();
                kept.push(chosen);
                let new_text = format!("{}, ", kept.join(", "));
                app.set_tag_text(new_text.clone().into());
                app.set_tag_active_index(-1);
                app.invoke_tag_changed(new_text.into());
            }
        });
    }

    // Apply dialog callbacks are wired in Task 12 (applyflow).
    applyflow::wire_apply_dialog(
        &app,
        session.clone(),
        buckets,
        applied.clone(),
        on_applied.clone(),
    );

    // Crash-recovery startup screen (Task A3, DESIGN.md §4 2d): shown
    // INSTEAD of the culling view when `find_startup_crash` (above) found a
    // genuine interrupted apply. Seeds the panel's journal path + done/total
    // from the journal on disk, then hands off to `wire_crash_recovery` for
    // show-report/resume/completion — the CLI fast path with no crash
    // (`scan.crash == None`) leaves `crash-open` at its `false` default and
    // behaves exactly as before.
    if let Some(crash) = startup_crash {
        app.set_crash_journal_path(crash.journal.display().to_string().into());
        // F4: a corrupt/unreadable journal must not read as "0 of 0 moves
        // completed" (which looks like an empty no-op) — distinguish the
        // parse-error case explicitly so the panel can show "journal
        // unreadable — see report" instead.
        match startup::journal_counts(&crash.journal) {
            Ok((done, total)) => {
                app.set_crash_done(done as i32);
                app.set_crash_total(total as i32);
                app.set_crash_unreadable(false);
            }
            Err(_) => {
                app.set_crash_unreadable(true);
            }
        }
        app.set_crash_open(true);
        applyflow::wire_crash_recovery(&app, session.clone(), applied.clone(), crash, on_applied);
    }

    // Debounced autosave: flush the dirty flag at most every 2s, off the hot
    // key path. The Timer binding must outlive run() or it is cancelled.
    let autosave_timer = slint::Timer::default();
    {
        let session = session.clone();
        let source = source.clone();
        let dirty = dirty.clone();
        let applied = applied.clone();
        let app_w = app.as_weak();
        autosave_timer.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_secs(2),
            move || {
                // I-1: post-apply, the session record lives in dest; do not
                // resurrect the retired source copy. F3/F5: any full-screen
                // modal (crash-recovery 2d, ApplyDialog 2b/2c, KeySheet 2e)
                // freezes every other input path (on_key_pressed,
                // on_film_clicked) — this un-gated timer must not be the one
                // path that still silently persists state while a frozen
                // decision point is up.
                if !applied.get()
                    && !app_w.upgrade().is_some_and(|a| modal_open(&a))
                    && dirty.replace(false)
                {
                    let _ = save(&session.borrow(), &source.join(SESSION_FILE));
                }
            },
        );
    }

    // First paint.
    {
        let mut s = session.borrow_mut();
        if !s.shots.is_empty() {
            let cur = s.current;
            s.mark_visited(cur);
        }
    }
    request_current();
    refresh_view();

    Ok(CullingUi {
        app,
        session,
        applied,
        source,
        _pipeline: pipeline,
        _autosave_timer: autosave_timer,
    })
}

/// Flush any still-debounced state on the way out, for either entry path
/// (Task B). I-1: post-apply, the session record lives in dest; do not
/// resurrect the retired source copy.
fn flush_on_exit(ui: &CullingUi) {
    if !ui.applied.get() {
        let _ = save(&ui.session.borrow(), &ui.source.join(SESSION_FILE));
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    pipeline::quiet_develop_panics();
    let cli = Cli::parse();
    let auto_advance = !cli.no_auto_advance;
    let buckets = resolve_buckets(&cli);
    if let Err(msg) = validate_buckets(&buckets) {
        eprintln!("{msg}");
        return Err(msg.into());
    }

    // Signal-driven clean-flush works for either window (Task C) — installed
    // once, up front, so it's live even during the 2a picker's wait for a
    // folder choice, not just once culling starts.
    if let Err(e) = install_signal_quit_handler() {
        eprintln!("warning: could not install SIGTERM/SIGINT clean-flush handler: {e}");
    }

    // One shell for both entry paths (Task B + post-apply return): the landing
    // window always exists, even when a CLI source argument goes straight into
    // culling, so a finished session has somewhere to return to.
    let shell = Rc::new(ShellState {
        startup: StartupWindow::new()?,
        current: RefCell::new(None),
        buckets,
        auto_advance,
    });

    {
        let shell_w = Rc::downgrade(&shell);
        let startup_w = shell.startup.as_weak();
        shell.startup.on_open_folder(move || {
            let (Some(shell), Some(startup)) = (shell_w.upgrade(), startup_w.upgrade()) else {
                return;
            };
            // set_parent: without a parent window id the portal has nothing to
            // be transient-for, and the WM is free to leave the picker stacked
            // behind (and unfocused under) us.
            let picked = rfd::FileDialog::new()
                .set_parent(&startup.window().window_handle())
                .pick_folder();
            // No selection (dialog cancelled) — stay on the startup screen,
            // no error to show.
            if let Some(path) = picked
                && let Err(e) = shell.open_folder(path)
            {
                startup.set_error(format!("could not open folder: {e}").into());
            }
        });
    }

    match cli.source {
        // CLI-arg fast path: a folder that cannot be opened stays a hard error
        // exit rather than dropping into the landing, so scripted use fails loudly.
        Some(source) => shell.open_folder(source)?,
        None => shell.startup.show()?,
    }
    slint::run_event_loop()?;
    if let Some(ui) = shell.current.borrow().as_ref() {
        flush_on_exit(ui);
    }
    Ok(())
}

// Placed after `main` (not immediately below `modal_owns_input`, this crate
// root's usual test-module convention): clippy's `items_after_test_module`
// only fires in the binary's root module and wants test modules to trail
// every other item here, `fn main` included.
#[cfg(test)]
mod modal_owns_input_tests {
    use super::*;

    #[test]
    fn modal_owns_input_covers_crash_apply_help_not_none() {
        assert!(!modal_owns_input(false, false, false));
        assert!(modal_owns_input(true, false, false));
        assert!(modal_owns_input(false, true, false));
        assert!(modal_owns_input(false, false, true));
    }
}

#[cfg(test)]
mod open_guard_tests {
    use super::*;

    #[test]
    fn empty_folder_opens_only_when_there_is_a_crash_to_recover() {
        // The blank-window case: re-opening a shoot right after applying it.
        assert!(refuse_empty(true, false));
        // A crashed apply must still open even with zero shots, or the 2d
        // recovery panel becomes unreachable.
        assert!(!refuse_empty(true, true));
        // Anything with shots opens.
        assert!(!refuse_empty(false, false));
        assert!(!refuse_empty(false, true));
    }
}
