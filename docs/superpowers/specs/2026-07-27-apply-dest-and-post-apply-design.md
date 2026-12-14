# FastCull — Apply destination defaults & post-apply return

**Date:** 2026-07-27
**Status:** Designed (brainstormed 2026-07-27), not yet implemented
**Relates to:** [`docs/specs/2026-07-08-fastcull-design.md`](../../specs/2026-07-08-fastcull-design.md) §6 (Apply), §10 (error handling) ·
[`docs/design/DESIGN.md`](../../design/DESIGN.md) §4 screens 2a (startup) / 2b (apply dialog)

Two user-reported problems with the Apply flow, fixed in one pass:

1. **The destination is unguessable.** The 2b dialog opens with an empty free-text
   field; there is no default and no folder picker, so every apply starts by typing an
   absolute path by hand.
2. **The app is a zombie after Apply.** On success the dialog closes and
   `applied` is set, but the in-memory session still points at the *source* paths the
   engine just moved away. The filmstrip stays populated while every decode fails —
   shots you can see but cannot display.

## Decisions locked in (from brainstorming)

| Question | Choice |
|---|---|
| Default destination | **`<source>/sorted`** — the in-place-organizing example the spec itself names (§6). *Not* the source root: that stays refused (§10). |
| How the destination is chosen | **Editable path + `Choose…` button** — keeps typing/pasting (a not-yet-existing path must stay expressible) and adds the same native `rfd` picker the startup screen uses. |
| Preview | **Computed automatically** (on open, after a pick, 350 ms after typing stops). The `Compute preview` button is removed. |
| Post-apply state | **Return to the 2a startup landing** with a success notice. Makes the app loop: land → cull → apply → land. |
| Crash-recovery resume | Same return, when the recovered apply was **this** session's (`from_breadcrumb`) — identical zombie state today. |
| Empty folder | Opening a folder with **no shots and no crash journal** stays on the landing with `no photos found in …` instead of opening a blank culling window. |
| `culler-core` | **Untouched.** Every change is in the `culler` binary + `.slint` files. |

## Architecture

The apply *engine* does not change. `plan`, `apply`, `resume`, the journal, the
breadcrumb, `relocate_session`, the source-root refusal, collision suffixing and
free-space preflight all keep their current behavior and invariants. What changes is
(a) what the dialog puts in the dest field and how you edit it, and (b) what the
application does with its windows once the engine reports success.

### A — Destination default + picker (`applydialog.slint`, `applyflow.rs`, `startup.rs`)

**Default.** `startup::default_dest(source) -> PathBuf` = `source.join("sorted")`,
behind `const DEFAULT_DEST_NAME: &str = "sorted"`. Applied when the dialog opens *and
the field is empty*, so a hand-edited path survives a cancel/reopen within one session.
No CLI flag for the name (YAGNI — bucket names already have overrides; this one has no
demonstrated need).

Opening the dialog moves from `main.rs`'s `Action::OpenApply` (which today only does
`set_apply_open(true)`) to a new `open-apply()` callback registered in
`wire_apply_dialog` and invoked by that same key action, so prefill + validation + first
preview live with the rest of the dialog logic rather than in the key dispatcher.

**Picker.** A `Choose…` button beside the field fires `apply-choose-dest()`, handled in
`applyflow.rs` with the same call shape `main.rs` already uses for the startup picker:

```rust
rfd::FileDialog::new()
    .set_parent(&app.window().window_handle())   // ff9a0ea: unparented pickers stack behind
    .set_directory(start_dir)                    // current dest if it exists, else the source
    .pick_folder()
```

Cancel (`None`) leaves the field untouched. A pick routes through the same validation as
a typed edit.

**One validation path.** The checks currently inlined in `on_dest_changed` (empty →
clear; source root → refuse; crashed journal → resume mode) are extracted into a single
function called by all three entry points — typed edit, picker result, dialog open — so
the three can never drift.

**State-aware hint line.** Today the field's helper text is a static "subfolder of source
is allowed". It becomes a classification, `startup::dest_status(source, dest)`:

| `DestStatus` | Hint | Style |
|---|---|---|
| `SourceRoot` | Destination cannot be the source folder itself (a subfolder is fine). | danger |
| `NotADirectory` | That path exists and is not a folder. | danger |
| `ResumeJournal` | (existing journal report) + Confirm to RESUME this interrupted apply. | danger / gold confirm button |
| `Fresh` | will be created · subfolder of source is allowed | confirm green |
| `Existing` | existing folder — contents merged, collisions auto-suffixed | confirm green |

`NotADirectory` is new: today such a path fails only at apply time, inside `mkdir_p`, as
`Could not create destination …`. `SourceRoot` and `ResumeJournal` keep their current
wording and their current effect on the confirm button.

**Auto-preview.** `compute_preview` currently runs only on the `Compute preview` button,
and the confirm button is gated on `preview-ready`. The button is removed; the preview
computes on dialog open, on a picker result, and 350 ms after the last keystroke
(a restartable `slint::Timer` held in the closure, matching the existing debounced-
autosave idiom). A dest that fails validation clears `preview-ready` as it does today,
which keeps the confirm button disabled.

### B — Post-apply return to the landing (`main.rs`, `startup2a.slint`, `applyflow.rs`)

**Why a shell.** Today's two launch paths diverge: the CLI arm builds a `CullingUi` and
runs the loop; the picker arm creates a `StartupWindow`, builds the `CullingUi` inside
`on_open_folder`, and stashes it in an `Rc<RefCell<Option<CullingUi>>>`. Returning to
the landing has to work from both, and the CLI arm has no landing window at all. So both
paths go through one shell:

```rust
struct ShellState {
    startup: StartupWindow,
    current: RefCell<Option<CullingUi>>,
    buckets: [String; 5],
    auto_advance: bool,
}
```

- `open_folder(path)` — build the culling UI → `show()` it → `startup.hide()` → drop the
  previous `CullingUi`. On error, stay on the landing and set `error`.
- `finish_session(notice, warn)` — `current.take()` → `flush_on_exit(&ui)` →
  set the landing notice → `startup.show()` → `ui.app.hide()` → drop.

The CLI arm builds the shell too and immediately calls `open_folder(cli_source)`; a
failure there keeps today's behavior (message on stderr, non-zero exit) rather than
dropping into the landing, so scripted use still fails loudly.

**Three ordering rules this design depends on:**

1. **Always show before hiding.** `slint::run_event_loop()` quits when the last window
   closes, and hiding counts. Both transitions show the incoming window first.
2. **Never drop a window inside its own callback.** The apply-finished sink is owned by
   the very `AppWindow` that `finish_session` destroys, so the sink schedules it with
   `slint::Timer::single_shot(Duration::ZERO, …)` — the timer is self-owned by Slint, not
   by the `CullingUi`, so it survives the drop. (`slint::invoke_from_event_loop` is not
   usable here: it requires `Send`, and the shell is `Rc`/`RefCell`.)
3. **Weak, not strong, back-references.** Callbacks inside a `CullingUi` capture
   `Weak<ShellState>` so shell → `CullingUi` → callback → shell is not a reference cycle,
   matching the `as_weak()` idiom used throughout the app.

**Plumbing the outcome.** `build_culling_ui` takes an `on_applied: Rc<dyn Fn(String, bool)>`
(notice text, warn flag) and passes it to `wire_apply_dialog` and `wire_crash_recovery`.
The apply sink calls it *instead of* the current close-dialog-and-toast branch; the crash
sink calls it only when `crash.from_breadcrumb` is true (a source-dir-probe recovery is
someone else's apply — the user keeps culling, exactly as today). Success/failure routing
is otherwise unchanged: a failed apply keeps the dialog open with its error, and the
in-flight breadcrumb/journal handling is untouched.

Dropping a `CullingUi` is clean and already verified: it frees the 512 MB decode cache,
and the pipeline's `Sender` drop makes each worker's `recv()` return `Err` so the three
decode threads exit (`pipeline.rs`, "channel closed -> exit"). A worker that finishes a
decode after the drop hops to the event loop and finds a dead `Weak<AppWindow>` — a no-op.

**The landing notice.** `startup2a.slint` gains `in property <string> notice` and
`in property <bool> notice-warn`, rendered as a pill at the top of the centered column
(above the logo lockup), `wrap: word-wrap`, with the column's fixed height extended the
way it already is for `error`. Green (`accent-confirm`) normally, amber (`accent-warn`)
when the apply returned a warning. Text comes from a pure formatter:

```
✓ Applied 218 shots · 431 files · 218 sidecars
  → /home/y/shoot/sorted
```

Recovery says `✓ Recovered …`, mirroring `crash_success_message`. A warning (today only
the "photos moved, audit copy could not be written" case) is appended to the notice
instead of being lost with the window it was rendered in. Opening a folder clears both
`notice` and `error`.

The success toast is dropped from this path — the window carrying it is about to be
hidden, and the notice says more.

**Empty-folder guard.** `build_culling_ui` refuses when the scanned session has no shots
*and* `find_startup_crash` found nothing to recover (a crash must still open, even with
zero shots, or the recovery panel becomes unreachable). The landing then shows
`no photos found in <path>`. This is what the most likely post-apply click — re-open the
same shoot, now emptied into buckets — would otherwise produce: a blank culling window.
Behavior change to note: `fastcull <empty-dir>` now exits with that message instead of
opening an empty window.

## Implementation surface

| File | Change |
|---|---|
| `culler/src/startup.rs` | `DEFAULT_DEST_NAME`, `default_dest`, `DestStatus` + `dest_status` (+ tests) |
| `culler/src/applyflow.rs` | shared dest validation, `open-apply` prefill, `apply-choose-dest` (rfd), debounced auto-preview, `on_applied` plumbing, `landing_notice` |
| `culler/src/main.rs` | `ShellState` + `open_folder`/`finish_session`, both launch arms, `build_culling_ui` signature + empty guard |
| `culler/ui/applydialog.slint` | `Choose…` button, state-aware hint, `Compute preview` removed, panel-height ternaries |
| `culler/ui/app.slint` | forward `apply-choose-dest` / `open-apply` |
| `culler/ui/startup2a.slint` | `notice` / `notice-warn` pill + column height |
| `docs/specs/2026-07-08-fastcull-design.md` | §6 default destination + post-apply return; §10 unchanged refusal noted |
| `docs/design/DESIGN.md` | 2a notice, 2b picker button / no preview button |

## Testing

`culler` is a binary crate with no lib target (`cargo test -p culler <filter>`, never
`--lib`), and Slint surfaces cannot be unit-tested — so each decision comes out of its
closure as a pure function and is pinned there, the convention `modal_owns_input` and
`crash_success_message` already set.

- `startup.rs`: `default_dest` is `<source>/sorted` and is *not* refused by
  `dest_is_source_root`; `dest_status` returns each of its five variants (tempdir
  fixtures, matching the existing `dest_is_source_root` test).
- `applyflow.rs`: `landing_notice` for applied/recovered × warning/no-warning.
- `main.rs`: the open guard as a pure predicate over (no shots, crash present).
- `culler-core`: no changes, no new tests.
- Gates: `cargo build --workspace`, `cargo test --workspace`, `cargo fmt --all -- --check`,
  `cargo clippy --workspace --all-targets -- -D warnings`.
- Manual smoke (GUI can only be verified by driving it): open a scratch folder of shots,
  `A` → confirm the field pre-fills `<source>/sorted` with the preview already computed →
  `Choose…` → pick elsewhere → confirm the hint and preview follow → apply → confirm the
  landing appears with the notice → open the next folder → confirm the previous session is
  gone (no stale filmstrip) → re-open the emptied source and confirm `no photos found`.

## Risks

- **Window lifetime.** Both hazards (last-window-closes-quits-the-loop, dropping a window
  inside its own callback) are addressed by the ordering rules above; they are the single
  most likely source of a crash or a silent exit in this change.
- **UI-thread I/O.** Auto-preview does the same per-shot `metadata` walk the button does
  today, now unprompted; the 350 ms debounce bounds it to one run per edit burst. A very
  large shoot on a cold network mount could stutter — pre-existing cost, newly automatic.
- **`rfd` blocks the UI thread** while the picker is open. Already true of the startup
  picker; unchanged here.
- **CLI behavior change** for empty folders (above).

## Non-goals

- No recursive scan, and no "review what you just applied" mode — the destination holds
  only bucket subfolders, so re-opening it finds no top-level shots by design.
- No deletions, no copy mode, no change to move semantics: Apply stays a verified move,
  nothing touches disk until Apply, rejects still go to `00_rejected` (v1 never unlinks).
- Destination = source root stays refused (§10).
- No recents list, no folder drag-and-drop (both still DEFER in DESIGN §4 2a).
- No `--dest-name` flag.
