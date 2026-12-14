slint::include_modules!();

mod applyflow; // Task 12
mod input;
mod pipeline;
mod startup;
mod ui;
#[allow(dead_code)] // layout/exit/label are wired up by later zoom tasks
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
    parse_tags, passes, to_key,
};
use pipeline::{FullCache, Pipeline, prefetch_set, to_slint_image};
use startup::{Cli, reattach, resolve_buckets, validate_buckets};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

const PREFETCH_N: usize = 4;
const FILMSTRIP_BUFFER: usize = 8;
const CACHE_BUDGET: usize = 512 * 1024 * 1024; // 512 MB of fit-size textures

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
    /// exit (`pipeline.rs`: "channel closed -> exit").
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
    let zoom = Rc::new(RefCell::new(zoom::ZoomState::default()));
    // Sticky "prefer RAW" display source (r): persists across navigation like zoom.
    let show_raw = Rc::new(std::cell::Cell::new(false));
    let cache = Arc::new(Mutex::new(pipeline::LruCache::new(CACHE_BUDGET)));
    let full_slot = Arc::new(Mutex::new(FullCache::new(2)));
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
    let full_w = full_slot.clone();
    let cur_w = current_shot.clone();
    let gen_w = current_gen.clone();
    let pipeline = Arc::new(Pipeline::spawn(3, move |res| {
        let weak = weak.clone();
        let cache_w = cache_w.clone();
        let full_w = full_w.clone();
        let cur_w = cur_w.clone();
        let gen_w = gen_w.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(app) = weak.upgrade() {
                // I2: freshness gates the PAINT only — index alone is not
                // enough (a still-in-flight OLD Fit for the current index
                // must not overwrite a fresh Full after a `Z` toggle bumps
                // the generation). Caching stays unconditional below: a
                // decoded image is valid for its index regardless of
                // staleness.
                let is_fresh = pipeline::is_fresh_delivery(
                    &res.req,
                    cur_w.load(Ordering::SeqCst),
                    gen_w.load(Ordering::SeqCst),
                );
                match res.target {
                    TargetSize::Full => {
                        full_w.lock().unwrap().put(
                            res.req.index,
                            res.path.clone(),
                            res.image.clone(),
                        );
                        if is_fresh {
                            ui::set_loupe(&app, &res.image);
                        }
                    }
                    _ => {
                        cache_w
                            .lock()
                            .unwrap()
                            .put(res.req.index, res.image.clone());
                        if is_fresh {
                            ui::set_loupe(&app, &res.image);
                        }
                        // Neighbor prefetches land here too (spec §12 "tiles
                        // refine lazily") — hop through the Send-safe slint
                        // callback rather than capturing refresh_view (an
                        // Rc-based closure) directly in this Send closure.
                        app.invoke_thumbs_updated();
                    }
                }
            }
        });
    }));

    // Helper: (re)request current + prefetch neighbors after any navigation.
    let request_current = {
        let session = session.clone();
        let zoom = zoom.clone();
        let show_raw = show_raw.clone();
        let cache = cache.clone();
        let full_slot = full_slot.clone();
        let pipeline = pipeline.clone();
        let current_shot = current_shot.clone();
        let current_gen = current_gen.clone();
        let app_w = app.as_weak();
        move || {
            let s = session.borrow();
            if s.shots.is_empty() {
                return;
            }
            let (fw, fh) = (1600u32, 1000u32);
            // I2: bump BEFORE storing/enqueuing, and store the SAME value
            // that `enqueue` below will stamp onto this request's
            // `Request.generation` — so the freshly-enqueued current
            // request can never be seen as stale by `on_ready`.
            let new_gen = pipeline.bump(); // latest-wins: supersede in-flight requests
            current_gen.store(new_gen, Ordering::SeqCst);
            let cur = s.current;
            current_shot.store(cur, Ordering::SeqCst); // delivery freshness anchor
            let z = *zoom.borrow();
            // Show the best already-cached scale immediately.
            if let Some(app) = app_w.upgrade() {
                if z.active {
                    if let Some(img) = full_slot
                        .lock()
                        .unwrap()
                        .get(cur, ui::decode_path(&s.shots[cur], show_raw.get()))
                    {
                        ui::set_loupe(&app, &img);
                    }
                } else if let Some(img) = cache.lock().unwrap().get(cur) {
                    ui::set_loupe(&app, &img);
                }
            }
            // Request the exact target for current.
            pipeline.enqueue(
                cur,
                ui::decode_path(&s.shots[cur], show_raw.get()).to_path_buf(),
                z.target(fw, fh),
                false,
            );
            // Prefetch neighbors (fit-size only). thumb_first: true — an
            // embedded EXIF thumbnail paints the filmstrip tile instantly
            // (spec §12), refined by the real decode moments later. The
            // current-shot request above stays `false`: the loupe wants the
            // real decode, not a low-res thumbnail flash.
            for idx in prefetch_set(cur, PREFETCH_N, s.shots.len()) {
                if idx != cur && !cache.lock().unwrap().contains(idx) {
                    pipeline.enqueue(
                        idx,
                        s.shots[idx].display_path().to_path_buf(),
                        TargetSize::Fit(fw, fh),
                        true,
                    );
                }
            }
        }
    };

    // Refresh HUD + filmstrip from current state.
    let refresh_view = {
        let session = session.clone();
        let filter = filter.clone();
        let show_raw = show_raw.clone();
        let cache = cache.clone();
        let app_w = app.as_weak();
        move || {
            let Some(app) = app_w.upgrade() else { return };
            let s = session.borrow();
            let h = ui::hud_text(&s, *filter.borrow(), show_raw.get());
            app.set_hud_tier(h.tier.into());
            app.set_hud_tags(h.tags.into());
            app.set_hud_counts(h.counts.into());
            app.set_hud_progress(h.progress.into());
            app.set_filter_label(h.filter_label.into());
            app.set_hud_filename(h.filename.into());
            app.set_hud_has_raw(h.has_raw);
            app.set_hud_showing_raw(h.showing_raw);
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
            let mut thumb_for = |i: usize| {
                cache
                    .get(i)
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

    // Key dispatch: pure map -> action -> mutate model or UI state, then refresh.
    {
        let session = session.clone();
        let filter = filter.clone();
        let zoom = zoom.clone();
        let show_raw = show_raw.clone();
        let request_current = request_current.clone();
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
                Action::ToggleZoom => {
                    // Temporary wiring until Task 7: current image size + fixed viewport.
                    let img = app.get_current_image().size();
                    let photo = zoom::Size {
                        w: img.width as f32,
                        h: img.height as f32,
                    };
                    let vp = zoom::Size {
                        w: 1600.0,
                        h: 1000.0,
                    };
                    zoom.borrow_mut().toggle(photo, vp);
                    app.set_zoomed(zoom.borrow().active);
                    request_current();
                }
                Action::ToggleRawPreview => {
                    let outcome = {
                        let s = session.borrow();
                        s.shots
                            .get(s.current)
                            .map(|shot| ui::on_raw_key(shot, show_raw.get()))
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
                    if session.borrow().current != before {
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
        let request_current = request_current.clone();
        let refresh_view = refresh_view.clone();
        let dirty = dirty.clone();
        let app_w = app.as_weak();
        app.on_film_clicked(move |offset| {
            // Modal-isolation belt (F3/F5): the modal's TouchArea backdrop should
            // already swallow this click, but never mutate session.current/visited
            // or mark dirty if a click ever reaches here while a modal owns input.
            if app_w.upgrade().is_some_and(|a| {
                modal_owns_input(a.get_crash_open(), a.get_apply_open(), a.get_help_open())
            }) {
                return;
            }
            let (indices, _) =
                ui::build_filmstrip_window(&session.borrow(), *filter.borrow(), FILMSTRIP_BUFFER);
            if let Some(&idx) = indices.get(offset as usize) {
                session.borrow_mut().current = idx;
                session.borrow_mut().mark_visited(idx);
                dirty.set(true); // picked up by the debounced autosave
                request_current();
                refresh_view();
            }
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
                    && !app_w.upgrade().is_some_and(|a| {
                        modal_owns_input(a.get_crash_open(), a.get_apply_open(), a.get_help_open())
                    })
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
