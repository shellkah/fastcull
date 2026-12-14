# Apply Destination Defaults & Post-Apply Return — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Give the Apply dialog a sensible default destination (`<source>/sorted`) plus a native folder picker, and return the app to the 2a landing screen after a successful apply instead of leaving a session pointing at files the engine just moved.

**Architecture:** Two independent halves. (A) The 2b dialog gets a prefilled destination, a `Choose…` button wired to `rfd`, a state-aware hint line driven by a new `startup::dest_status` classifier, and an auto-computed preview — all routed through one shared validation function so the three entry points can't drift. (B) `main.rs` grows a small `ShellState` owning the landing window plus the current `CullingUi`, so both launch paths can swap back to the landing when an apply (or a crash-recovery resume of *this* session's apply) completes.

**Tech Stack:** Rust 2024 edition, Slint 1.17 (winit + Skia), `rfd` (xdg-desktop-portal on Linux, AppKit on macOS), `clap`, `tempfile` for tests.

**Spec:** [`docs/superpowers/specs/2026-07-27-apply-dest-and-post-apply-design.md`](../specs/2026-07-27-apply-dest-and-post-apply-design.md)

## Global Constraints

- **Package vs binary:** the crate is `culler`, the binary is `fastcull`. Select the package with `-p culler`; the artifact is `target/release/fastcull`.
- **`culler` is a binary crate with no lib target.** Use `cargo test -p culler <filter>`, **never** `cargo test -p culler --lib` (fails with `no library targets found`).
- **`culler-core` is not touched by any task in this plan.** No new dependency, no signature change, no test.
- **Every task must leave all four gates green:** `cargo build --workspace`, `cargo test --workspace`, `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`. A clippy warning fails CI.
- **No dead code between tasks.** `culler` is a binary, so an unused `pub fn` still trips `dead_code` under `-D warnings`. Every helper lands in the same task as its caller.
- **Design invariants that must not break:** v1 performs no deletions; nothing touches disk until Apply; every Apply is a verified move with a journal + breadcrumb; destination = source root stays refused (spec §10); display source is always a JPEG.
- **Slint window rule:** `slint::run_event_loop()` quits when the last window closes, and hiding counts as closing. Every window swap shows the incoming window **before** hiding the outgoing one.
- **Slint callback rule:** never drop a window from inside one of its own callbacks. Defer with `slint::Timer::single_shot`, which is owned by Slint, not by the dropped component.
- **Commit style:** Conventional Commits with the repo's scopes — `feat(ui):`, `fix(core):`, `docs:`, `style:`, `ci:`, `build:`.
- GUI/Slint rendering cannot be unit-tested. Each task pins its decisions as pure functions and finishes with a scripted manual smoke check.
- **Smoke-test fixture:** every manual check below runs against `$SHOTS`, a scratch folder holding 10+ real JPEGs (RAW+JPEG pairs welcome). Set it up once per session and never point it at originals you care about — Apply *moves* files:
  ```bash
  export SHOTS=/tmp/fc-shots
  rm -rf "$SHOTS" && mkdir -p "$SHOTS" && cp ~/Pictures/*.JPG "$SHOTS"/   # or any folder of your own JPEGs
  ls "$SHOTS" | head                                                       # confirm it is not empty
  ```
  Re-run those three lines before each smoke test — a previous Apply empties the folder.

---

## File Structure

| File | Responsibility after this plan |
|---|---|
| `culler/src/startup.rs` | + `DEFAULT_DEST_NAME`, `default_dest`, `DestStatus`, `dest_status` — pure destination classification beside the existing `dest_is_source_root` |
| `culler/src/applyflow.rs` | + one shared dest-validation path, the `Choose…` handler, debounced auto-preview, `landing_notice`; `wire_apply_dialog` / `wire_crash_recovery` gain an `on_applied` sink |
| `culler/src/main.rs` | + `ShellState` (owns both windows and the swap), `refuse_empty` guard; both launch arms go through `ShellState::open_folder` |
| `culler/ui/applydialog.slint` | + `dest-hint` line, `Choose…` button; − `Compute preview` button |
| `culler/ui/app.slint` | + `dest-hint`, `open-apply-dialog()`, `apply-choose-dest()`; − `apply-refresh()` |
| `culler/ui/startup2a.slint` | + `notice` / `notice-warn` pill above the wordmark |
| `docs/specs/2026-07-08-fastcull-design.md`, `docs/design/DESIGN.md`, `README.md` | Documented behavior updated to match |

---

### Task 1: Default destination + state-aware hint

Opening the dialog prefills `<source>/sorted` and says what will happen to that path. One validation function replaces the checks inlined in `on_dest_changed`.

**Files:**
- Modify: `culler/src/startup.rs` (add after `dest_is_source_root`, which ends at line 94; tests into `mod startup_tests`, line 501)
- Modify: `culler/src/applyflow.rs:466-498` (the `on_dest_changed` block)
- Modify: `culler/ui/applydialog.slint:11-14` (properties), `:125-130` (the hardcoded hint line)
- Modify: `culler/ui/app.slint:100-118` (properties + callbacks), `:248-261` (the `ApplyDialog` instantiation)
- Modify: `culler/src/main.rs:526-528` (`Action::OpenApply`)

**Interfaces:**
- Produces: `startup::DEFAULT_DEST_NAME: &str`, `startup::default_dest(&Path) -> PathBuf`, `startup::DestStatus` (6 variants: `Empty`, `SourceRoot`, `NotADirectory`, `ResumeJournal(PathBuf)`, `Existing`, `Fresh`), `startup::dest_status(source: &Path, dest: &Path) -> DestStatus`, `applyflow::refresh_dest_state(&AppWindow, &Path, &Path) -> DestStatus`
- Slint surface: `AppWindow.dest-hint: string` (in), `AppWindow.open-apply-dialog()` (callback)
- Note: the spec's hint table lists five states; this adds `Empty` so the blank field is classified by the same function instead of a special case at every call site.

- [ ] **Step 1: Write the failing tests for the two new `startup.rs` helpers**

Add to `culler/src/startup.rs`, inside `mod startup_tests` (after the existing `dest_equal_source_root_is_refused_subfolder_allowed` test, which ends at line 525):

```rust
    #[test]
    fn default_dest_is_a_source_subfolder_that_is_not_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path();
        let dest = default_dest(src);
        assert_eq!(dest, src.join("sorted"));
        // The whole point of defaulting to a subfolder: it must survive the
        // §10 source-root refusal the dialog applies to every destination.
        assert!(!dest_is_source_root(src, &dest));
    }

    #[test]
    fn dest_status_classifies_every_state() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path();

        assert_eq!(dest_status(src, Path::new("")), DestStatus::Empty);
        assert_eq!(dest_status(src, src), DestStatus::SourceRoot);

        let fresh = src.join("sorted");
        assert_eq!(dest_status(src, &fresh), DestStatus::Fresh);

        std::fs::create_dir(&fresh).unwrap();
        assert_eq!(dest_status(src, &fresh), DestStatus::Existing);

        // A journal in the dest turns Confirm into Resume — it must outrank
        // the plain "existing folder" reading.
        let journal = fresh.join(JOURNAL_FILE);
        std::fs::write(&journal, b"{}").unwrap();
        assert_eq!(dest_status(src, &fresh), DestStatus::ResumeJournal(journal));

        let file = src.join("not-a-folder.txt");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(dest_status(src, &file), DestStatus::NotADirectory);
    }
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p culler startup_tests 2>&1 | tail -20`
Expected: FAIL — compile errors, `cannot find function 'default_dest' in this scope` and `cannot find function 'dest_status' in this scope`.

- [ ] **Step 3: Implement the helpers**

Add to `culler/src/startup.rs` immediately after `dest_is_source_root` (i.e. after line 94):

```rust
/// Default destination folder name the Apply dialog prefills: `<source>/sorted`
/// — the in-place-organizing layout spec §6 names ("a fresh subfolder of the
/// source is allowed and gives in-place organizing"). NOT the source root,
/// which stays refused (§10).
pub const DEFAULT_DEST_NAME: &str = "sorted";

/// The Apply dialog's prefilled destination for `source`.
pub fn default_dest(source: &Path) -> PathBuf {
    source.join(DEFAULT_DEST_NAME)
}

/// What the Apply dialog should say about a typed or picked destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DestStatus {
    /// Nothing typed yet — no hint, no error, nothing to preview.
    Empty,
    /// The source root itself — refused (spec §10).
    SourceRoot,
    /// Exists and is not a directory: `apply`'s `mkdir_p` could never create it.
    NotADirectory,
    /// An interrupted apply's journal is sitting there (carries its path, so
    /// the caller renders the report without probing the disk a second time).
    ResumeJournal(PathBuf),
    /// An existing folder — a re-apply merges into it, collisions auto-suffixed.
    Existing,
    /// Does not exist yet — `apply` creates it.
    Fresh,
}

/// Classify `dest` for the Apply dialog. Order is load-bearing: the source-root
/// refusal outranks everything, then a path that could never be created, then a
/// crashed journal (which turns Confirm into Resume) ahead of the plain
/// "existing folder" reading.
pub fn dest_status(source: &Path, dest: &Path) -> DestStatus {
    if dest.as_os_str().is_empty() {
        return DestStatus::Empty;
    }
    if dest_is_source_root(source, dest) {
        return DestStatus::SourceRoot;
    }
    if dest.exists() && !dest.is_dir() {
        return DestStatus::NotADirectory;
    }
    match find_crashed_apply(dest) {
        Some(journal) => DestStatus::ResumeJournal(journal),
        None if dest.is_dir() => DestStatus::Existing,
        None => DestStatus::Fresh,
    }
}
```

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p culler startup_tests`
Expected: PASS — the two new tests plus the existing `startup_tests` cases.

- [ ] **Step 5: Add the `dest-hint` property and the `open-apply-dialog` callback to the Slint surface**

In `culler/ui/app.slint`, in the apply-dialog property block (after `in property <string> dest-error;`, line 102):

```slint
    // Green helper line under the dest field — what will happen to the typed
    // path (created / merged into). Set from `applyflow::refresh_dest_state`
    // alongside `dest-error`; exactly one of the two is ever non-empty.
    in property <string> dest-hint;
```

In the same file's callback list (after `callback dest-changed(string);`, line 115):

```slint
    // Fired by `A` (main.rs `Action::OpenApply`). Rust prefills the default
    // destination, validates it and opens the dialog — so the prefill and the
    // dialog's other entry points share one code path in `applyflow`.
    callback open-apply-dialog();
```

In the `ApplyDialog` instantiation (after `dest-error: root.dest-error;`, line 250):

```slint
            dest-hint: root.dest-hint;
```

In `culler/ui/applydialog.slint`, after `in property <string> dest-error;` (line 12):

```slint
    in property <string> dest-hint;
```

- [ ] **Step 6: Render the hint from the property instead of hardcoding it**

In `culler/ui/applydialog.slint`, replace lines 125-130:

```slint
            if root.dest-error == "" && root.dest != "": Text {
                text: "subfolder of source is allowed";
                font-family: Theme.font-mono;
                font-size: 11px;
                color: Theme.accent-confirm;
            }
```

with:

```slint
            if root.dest-hint != "": Text {
                text: root.dest-hint;
                font-family: Theme.font-mono;
                font-size: 11px;
                color: Theme.accent-confirm;
                wrap: word-wrap;
            }
```

- [ ] **Step 7: Replace the inlined validation with the shared function**

In `culler/src/applyflow.rs`, extend the `crate::startup` import on line 15:

```rust
use crate::startup::{
    DestStatus, default_dest, dest_is_source_root, dest_status, find_crashed_apply, journal_counts,
    journal_report,
};
```

Then replace the whole `// Destination typed:` block (lines 466-498) with:

```rust
    // Destination typed: validate through the one shared path below.
    {
        let session = session.clone();
        let app_w = app.as_weak();
        app.on_dest_changed(move |dest_str| {
            let Some(app) = app_w.upgrade() else { return };
            let source = session.borrow().source_dir.clone();
            refresh_dest_state(&app, &source, &PathBuf::from(dest_str.to_string()));
        });
    }

    // `A` pressed: prefill the default destination (only when the field is
    // empty, so a hand-edited path survives a cancel/reopen), validate it, and
    // open the dialog.
    {
        let session = session.clone();
        let app_w = app.as_weak();
        app.on_open_apply_dialog(move || {
            let Some(app) = app_w.upgrade() else { return };
            let source = session.borrow().source_dir.clone();
            if app.get_dest_path().is_empty() {
                let d = default_dest(&source).to_string_lossy().into_owned();
                app.set_dest_path(d.into());
            }
            let dest = PathBuf::from(app.get_dest_path().to_string());
            refresh_dest_state(&app, &source, &dest);
            app.set_apply_open(true);
        });
    }
```

And add `refresh_dest_state` as a free function above `wire_apply_dialog` (i.e. before line 452's `pub fn wire_apply_dialog`):

```rust
/// Validate `dest` and push the resulting error/hint + resume flag onto the
/// dialog, returning the classification for the caller. THE one validation
/// path: typed edit, `Choose…` pick and dialog-open all call this, so the §10
/// source-root refusal and the crashed-journal probe can never drift between
/// them. Always clears `preview-ready` — a dest that just changed has no valid
/// preview until one is recomputed.
fn refresh_dest_state(app: &AppWindow, source: &Path, dest: &Path) -> DestStatus {
    app.set_preview_ready(false);
    let status = dest_status(source, dest);
    let (error, hint) = match &status {
        DestStatus::Empty => (String::new(), String::new()),
        DestStatus::SourceRoot => (
            "Destination cannot be the source folder itself (a subfolder is fine).".to_string(),
            String::new(),
        ),
        DestStatus::NotADirectory => (
            "That path already exists and is not a folder.".to_string(),
            String::new(),
        ),
        DestStatus::ResumeJournal(journal) => {
            let report = journal_report(journal).unwrap_or_default();
            (
                format!("{report}\nConfirm to RESUME this interrupted apply."),
                String::new(),
            )
        }
        DestStatus::Existing => (
            String::new(),
            "existing folder — contents merged, collisions auto-suffixed".to_string(),
        ),
        DestStatus::Fresh => (
            String::new(),
            "will be created · a subfolder of the source is fine".to_string(),
        ),
    };
    app.set_dest_error(error.into());
    app.set_dest_hint(hint.into());
    app.set_resume_mode(matches!(status, DestStatus::ResumeJournal(_)));
    status
}
```

- [ ] **Step 8: Route the `A` key through the new callback**

In `culler/src/main.rs`, replace lines 526-528:

```rust
                Action::OpenApply => {
                    app.set_apply_open(true);
                }
```

with:

```rust
                Action::OpenApply => {
                    // Prefill + validate + open, all in `applyflow`'s handler —
                    // the dialog's state belongs with the rest of its wiring,
                    // not in the key dispatcher.
                    app.invoke_open_apply_dialog();
                }
```

- [ ] **Step 9: Run the gates**

Run: `cargo build --workspace && cargo test --workspace && cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings`
Expected: all four succeed. Every name in the `use crate::startup::{…}` list stays used — `find_crashed_apply` still backs the resume branch in `on_apply_confirmed`, `dest_is_source_root` still guards it.

- [ ] **Step 10: Smoke-test the dialog**

Run: `cargo run -p culler -- "$SHOTS"`
Then: press `A`.
Expected: the destination field is prefilled with `<that folder>/sorted`, and the green line under it reads `will be created · a subfolder of the source is fine`. Clear the field and type the source folder's own path: the red §10 refusal appears and the green line disappears. Type a path to an existing file: `That path already exists and is not a folder.` Press `Escape` and `A` again: the field still holds whatever you last typed.

- [ ] **Step 11: Commit**

```bash
git add culler/src/startup.rs culler/src/applyflow.rs culler/src/main.rs culler/ui/app.slint culler/ui/applydialog.slint
git commit -m "feat(ui): prefill <source>/sorted as the apply destination with a state-aware hint"
```

---

### Task 2: `Choose…` folder picker in the Apply dialog

**Files:**
- Modify: `culler/ui/applydialog.slint:105-117` (the `dest-row`)
- Modify: `culler/ui/app.slint` (callback + forwarding)
- Modify: `culler/src/applyflow.rs` (handler + `existing_ancestor`; test into `mod applyflow_tests`, line 823)

**Interfaces:**
- Consumes: `applyflow::refresh_dest_state` (Task 1)
- Produces: `applyflow::existing_ancestor(&Path) -> Option<PathBuf>`; Slint `AppWindow.apply-choose-dest()`

- [ ] **Step 1: Write the failing test for the picker's start directory**

Add to `culler/src/applyflow.rs`, inside `mod applyflow_tests` (after the `mk_shot` helper, which ends at line 836):

```rust
    #[test]
    fn existing_ancestor_walks_up_to_the_first_real_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        // An existing folder is its own answer.
        assert_eq!(existing_ancestor(dir), Some(dir.to_path_buf()));
        // The prefilled default does not exist yet — the picker must still
        // open somewhere sensible, i.e. the source folder above it.
        assert_eq!(existing_ancestor(&dir.join("sorted")), Some(dir.to_path_buf()));
        assert_eq!(
            existing_ancestor(&dir.join("sorted/02_keep/deeper")),
            Some(dir.to_path_buf())
        );
        // An empty path has no ancestor at all; the caller falls back.
        assert_eq!(existing_ancestor(std::path::Path::new("")), None);
    }
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo test -p culler existing_ancestor 2>&1 | tail -20`
Expected: FAIL — compile error, `cannot find function 'existing_ancestor' in this scope`.

- [ ] **Step 3: Implement `existing_ancestor`**

Add to `culler/src/applyflow.rs` directly below `probe_cross_fs` (which ends at line 191):

```rust
/// Nearest existing DIRECTORY at or above `p` — where the `Choose…` picker
/// opens for a destination that may not exist yet. Deliberately not merged
/// with `probe_cross_fs`'s similar walk above: that one wants any existing
/// ancestor (including a file) to hand `free_space`, this one must hand the
/// picker a directory.
fn existing_ancestor(p: &Path) -> Option<PathBuf> {
    let mut probe = p;
    loop {
        if probe.is_dir() {
            return Some(probe.to_path_buf());
        }
        probe = probe.parent()?;
    }
}
```

- [ ] **Step 4: Run the test to verify it passes**

Run: `cargo test -p culler existing_ancestor`
Expected: PASS.

- [ ] **Step 5: Add the button to the dialog**

In `culler/ui/applydialog.slint`, add the callback beside the others (after `callback dest-changed(string);`, line 31):

```slint
    callback choose-dest();
```

Replace the `dest-row` block (lines 105-117):

```slint
            dest-row := Rectangle {
                height: 34px;
                background: Theme.input-inset;
                border-radius: Theme.r-md;
                border-width: 1px;
                border-color: Theme.border-input;
                LineEdit {
                    text <=> root.dest;
                    placeholder-text: "/path/to/destination (a source subfolder is allowed)";
                    font-family: Theme.font-mono;
                    edited(t) => { root.dest-changed(t); }
                }
            }
```

with:

```slint
            // Field + picker. The field keeps its explicit stretch and the
            // button an explicit width, so the button never gets squeezed by a
            // long path (a HorizontalLayout would otherwise share the width).
            dest-row := HorizontalLayout {
                height: 34px;
                spacing: 8px;
                Rectangle {
                    horizontal-stretch: 1;
                    background: Theme.input-inset;
                    border-radius: Theme.r-md;
                    border-width: 1px;
                    border-color: Theme.border-input;
                    LineEdit {
                        text <=> root.dest;
                        placeholder-text: "/path/to/destination (a source subfolder is allowed)";
                        font-family: Theme.font-mono;
                        edited(t) => { root.dest-changed(t); }
                    }
                }
                choose-btn := Rectangle {
                    width: choose-text.preferred-width + 24px;
                    background: transparent;
                    border-radius: Theme.r-md;
                    border-width: 1px;
                    border-color: Theme.border-btn;
                    choose-text := Text {
                        text: "Choose…";
                        font-family: Theme.font-sans;
                        font-weight: 600;
                        font-size: 13px;
                        color: Theme.text-muted;
                        x: (parent.width - self.width) / 2;
                        height: parent.height;
                        vertical-alignment: center;
                    }
                    TouchArea { clicked => { root.choose-dest(); } }
                }
            }
```

- [ ] **Step 6: Forward the callback through `app.slint`**

In `culler/ui/app.slint`, add to the callback list (after the `open-apply-dialog()` callback added in Task 1):

```slint
    // `Choose…` in the 2b dialog — opens the same native folder picker the 2a
    // startup screen uses (`applyflow`), then revalidates the picked path.
    callback apply-choose-dest();
```

And in the `ApplyDialog` instantiation, beside `dest-changed(d) => { root.dest-changed(d); }`:

```slint
            choose-dest() => { root.apply-choose-dest(); }
```

- [ ] **Step 7: Wire the picker in Rust**

In `culler/src/applyflow.rs`, add this block inside `wire_apply_dialog`, directly after the `on_open_apply_dialog` block from Task 1:

```rust
    // `Choose…`: the same native folder picker the 2a startup screen uses
    // (rfd — xdg-desktop-portal on Linux, AppKit on macOS). Blocking on the UI
    // thread, exactly like the startup one.
    {
        let session = session.clone();
        let app_w = app.as_weak();
        app.on_apply_choose_dest(move || {
            let Some(app) = app_w.upgrade() else { return };
            let source = session.borrow().source_dir.clone();
            let current = PathBuf::from(app.get_dest_path().to_string());
            // Open where the user already is: the typed dest, or the nearest
            // existing folder above it (the prefilled default does not exist
            // yet), falling back to the source folder.
            let start = existing_ancestor(&current).unwrap_or_else(|| source.clone());
            // set_parent: without a parent window id the portal has nothing to
            // be transient-for, and the WM is free to leave the picker stacked
            // behind us (ff9a0ea).
            let picked = rfd::FileDialog::new()
                .set_parent(&app.window().window_handle())
                .set_directory(&start)
                .pick_folder();
            // Cancelled -> leave the field exactly as it was.
            if let Some(path) = picked {
                app.set_dest_path(path.to_string_lossy().into_owned().into());
                refresh_dest_state(&app, &source, &path);
            }
        });
    }
```

- [ ] **Step 8: Run the gates**

Run: `cargo build --workspace && cargo test --workspace && cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings`
Expected: all four succeed.

- [ ] **Step 9: Smoke-test the picker**

Run: `cargo run -p culler -- "$SHOTS"`
Then: press `A`, click `Choose…`.
Expected: the native folder picker opens **in front of** the app, showing the source folder's contents. Pick a different folder → the field updates and the hint switches to `existing folder — contents merged, collisions auto-suffixed`. Re-open it and cancel → the field is unchanged. Confirm the `Choose…` button stays fully visible with a very long path in the field.

- [ ] **Step 10: Commit**

```bash
git add culler/src/applyflow.rs culler/ui/app.slint culler/ui/applydialog.slint
git commit -m "feat(ui): add a native folder picker to the apply destination field"
```

---

### Task 3: Auto-computed preview

The `Compute preview` button goes away; the preview computes on open, after a pick, and 350 ms after the last keystroke.

**Files:**
- Modify: `culler/src/applyflow.rs` (`on_apply_refresh` block at lines 500-517 is deleted; new helpers + debounce)
- Modify: `culler/ui/applydialog.slint:64` (panel height), `:132-147` (the button)
- Modify: `culler/ui/app.slint` (remove `apply-refresh`)

**Interfaces:**
- Consumes: `applyflow::refresh_dest_state` (Task 1), `startup::DestStatus` (Task 1), `applyflow::compute_preview` / `to_ui_preview` (existing, lines 198 / 428)
- Produces: `applyflow::preview_allowed(&DestStatus) -> bool`, `applyflow::refresh_preview(&AppWindow, &Session, &[String; 5])`
- Removes: Slint `AppWindow.apply-refresh()`, `ApplyDialog.refresh()`

- [ ] **Step 1: Write the failing test for the preview gate**

Add to `culler/src/applyflow.rs`, inside `mod applyflow_tests`:

```rust
    #[test]
    fn preview_is_computed_only_for_destinations_that_could_receive_a_move() {
        // `DestStatus` is already in scope through the module's `use super::*`.
        // Refused destinations must not show bucket counts they can never
        // deliver — the confirm button is gated on `preview-ready`.
        assert!(!preview_allowed(&DestStatus::Empty));
        assert!(!preview_allowed(&DestStatus::SourceRoot));
        assert!(!preview_allowed(&DestStatus::NotADirectory));
        // Fresh and existing both apply normally.
        assert!(preview_allowed(&DestStatus::Fresh));
        assert!(preview_allowed(&DestStatus::Existing));
        // Resume mode still previews: confirm heals the journal, then applies.
        assert!(preview_allowed(&DestStatus::ResumeJournal(
            std::path::PathBuf::from("/tmp/.fastcull-apply.json")
        )));
    }
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo test -p culler preview_allowed 2>&1 | tail -20`
Expected: FAIL — compile error, `cannot find function 'preview_allowed' in this scope`.

- [ ] **Step 3: Implement the gate and the preview refresher**

Add to `culler/src/applyflow.rs`, directly above `refresh_dest_state`:

```rust
/// True when a preview is worth computing for this destination state. A
/// refused destination (source root, or a path that is not a folder) must not
/// show bucket counts it can never deliver; a resume-mode destination still
/// previews, because confirming there heals the journal and then applies.
fn preview_allowed(status: &DestStatus) -> bool {
    !matches!(
        status,
        DestStatus::Empty | DestStatus::SourceRoot | DestStatus::NotADirectory
    )
}

/// Compute the plan preview for the dialog's current destination and push it
/// onto the UI. Callers gate on `preview_allowed` first.
fn refresh_preview(app: &AppWindow, session: &Session, buckets: &[String; 5]) {
    let dest = PathBuf::from(app.get_dest_path().to_string());
    let (_planned, preview) = compute_preview(session, &dest, buckets);
    app.set_preview(to_ui_preview(&preview));
    app.set_preview_ready(true);
}
```

- [ ] **Step 4: Run the test to verify it passes**

Run: `cargo test -p culler preview_allowed`
Expected: PASS.

- [ ] **Step 5: Delete the manual-refresh handler**

In `culler/src/applyflow.rs`, delete the entire `// Compute preview.` block (lines 500-517, the one registering `app.on_apply_refresh`). `compute_preview` and `to_ui_preview` stay — `refresh_preview` now calls them.

- [ ] **Step 6: Compute the preview from the three entry points**

In `wire_apply_dialog`, add the debounce timer just above the `on_dest_changed` block:

```rust
    // 350 ms debounce for typed edits: `compute_preview` stats every file of
    // every shot, so it must not run per keystroke. `Timer::start` on a
    // running timer restarts it. Held in an `Rc` so every closure that
    // (re)starts it shares the one timer.
    let preview_debounce = Rc::new(slint::Timer::default());
```

Replace the `on_dest_changed` body (written in Task 1) with:

```rust
        app.on_dest_changed(move |dest_str| {
            let Some(app) = app_w.upgrade() else { return };
            let source = session.borrow().source_dir.clone();
            let status = refresh_dest_state(&app, &source, &PathBuf::from(dest_str.to_string()));
            if !preview_allowed(&status) {
                return; // nothing to debounce; the field is already red
            }
            let app_w = app_w.clone();
            let session = session.clone();
            let buckets = buckets.clone();
            preview_debounce.start(
                slint::TimerMode::SingleShot,
                std::time::Duration::from_millis(350),
                move || {
                    let Some(app) = app_w.upgrade() else { return };
                    let s = session.borrow();
                    refresh_preview(&app, &s, &buckets);
                },
            );
        });
```

That closure needs `buckets` and `preview_debounce` in scope, so extend the block's capture preamble (currently `let session = session.clone(); let app_w = app.as_weak();`) to:

```rust
        let session = session.clone();
        let buckets = buckets.clone();
        let preview_debounce = preview_debounce.clone();
        let app_w = app.as_weak();
```

In the `on_open_apply_dialog` block, add `let buckets = buckets.clone();` to its capture preamble and replace the two lines after the prefill:

```rust
            let dest = PathBuf::from(app.get_dest_path().to_string());
            refresh_dest_state(&app, &source, &dest);
            app.set_apply_open(true);
```

with:

```rust
            let dest = PathBuf::from(app.get_dest_path().to_string());
            let status = refresh_dest_state(&app, &source, &dest);
            if preview_allowed(&status) {
                refresh_preview(&app, &session.borrow(), &buckets);
            }
            app.set_apply_open(true);
        });
```

In the `on_apply_choose_dest` block, add `let buckets = buckets.clone();` to its capture preamble and replace:

```rust
            if let Some(path) = picked {
                app.set_dest_path(path.to_string_lossy().into_owned().into());
                refresh_dest_state(&app, &source, &path);
            }
```

with:

```rust
            if let Some(path) = picked {
                app.set_dest_path(path.to_string_lossy().into_owned().into());
                let status = refresh_dest_state(&app, &source, &path);
                if preview_allowed(&status) {
                    refresh_preview(&app, &session.borrow(), &buckets);
                }
            }
```

- [ ] **Step 7: Remove the button from the dialog**

In `culler/ui/applydialog.slint`, delete the `callback refresh();` line (line 32) and the whole `preview-btn := Rectangle { … }` block (lines 132-147).

Update the panel height (line 64) — the removed button and its spacing were 40px:

```slint
        height: root.apply-running ? 170px : (root.preview-ready ? 440px : 220px);
```

In `culler/ui/app.slint`, delete `callback apply-refresh();` and the `refresh() => { root.apply-refresh(); }` line from the `ApplyDialog` instantiation.

- [ ] **Step 8: Run the gates**

Run: `cargo build --workspace && cargo test --workspace && cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings`
Expected: all four succeed.

- [ ] **Step 9: Smoke-test the auto-preview**

Run: `cargo run -p culler -- "$SHOTS"`
Then: tier a few shots, press `A`.
Expected: the bucket table with its counts is already on screen — no button to press — and `Move shots` is enabled immediately. Edit the path: counts blank briefly, then reappear ~⅓ s after you stop typing. Type the source root: the table stays hidden and `Move shots` is disabled. Confirm the panel has no clipped text and no large gap above the buttons; if it does, adjust the two height literals on line 64.

- [ ] **Step 10: Commit**

```bash
git add culler/src/applyflow.rs culler/ui/app.slint culler/ui/applydialog.slint
git commit -m "feat(ui): compute the apply preview automatically, drop the refresh button"
```

---

### Task 4: App shell owning both windows

Behavior-neutral refactor. Both launch paths go through one `ShellState`, which is what makes "return to the landing" possible from either.

**Files:**
- Modify: `culler/src/main.rs:800-876` (`fn main`), plus the new struct above it

**Interfaces:**
- Produces: `main::ShellState { startup: StartupWindow, current: RefCell<Option<CullingUi>>, buckets: [String; 5], auto_advance: bool }` and `ShellState::open_folder(self: &Rc<Self>, PathBuf) -> Result<(), Box<dyn std::error::Error>>`

- [ ] **Step 1: Add the shell**

In `culler/src/main.rs`, insert directly after `fn modal_owns_input` (which ends at line 100):

```rust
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
    fn open_folder(self: &Rc<Self>, path: std::path::PathBuf) -> Result<(), Box<dyn std::error::Error>> {
        let ui = build_culling_ui(path, self.buckets.clone(), self.auto_advance)?;
        ui.app.show()?;
        let _ = self.startup.hide();
        self.startup.set_error("".into());
        let previous = self.current.borrow_mut().replace(ui);
        drop(previous); // after the RefCell borrow above has ended
        Ok(())
    }
}
```

- [ ] **Step 2: Route both launch paths through it**

In `culler/src/main.rs`, replace everything from `match cli.source {` (line 816) to the **end of `fn main`** (line 876, i.e. including the trailing `Ok(())` and its closing brace) with:

```rust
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
```

- [ ] **Step 3: Run the gates**

Run: `cargo build --workspace && cargo test --workspace && cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings`
Expected: all four succeed.

- [ ] **Step 4: Smoke-test both launch paths (unchanged behavior)**

Run: `cargo run -p culler -- "$SHOTS"`
Expected: the culling window opens directly, exactly as before; tier a few shots, quit with `Q`, relaunch and confirm the decisions persisted.

Run: `cargo run -p culler`
Expected: the landing screen appears; `Open source folder…` opens the picker in front; picking a folder swaps to the culling window; cancelling leaves the landing up. Pick a folder that is not readable (e.g. `/root`) and confirm the red error line appears on the landing instead of a crash.

- [ ] **Step 5: Commit**

```bash
git add culler/src/main.rs
git commit -m "refactor: route both launch paths through one window shell"
```

---

### Task 5: Return to the landing after a successful apply

**Files:**
- Modify: `culler/ui/startup2a.slint` (notice pill)
- Modify: `culler/src/applyflow.rs` (`landing_notice`, `wire_apply_dialog` signature + success branch; test into `mod applyflow_tests`)
- Modify: `culler/src/main.rs` (`build_culling_ui` signature at line 109, its `wire_apply_dialog` call at line 709, `ShellState::finish_session`, the `on_applied` closure in `open_folder`)

**Interfaces:**
- Consumes: `ShellState` (Task 4), `applyflow::crash_success_message` (existing, line 678)
- Produces: `applyflow::landing_notice(summary: &str, dest: &Path) -> (String, bool)`; `wire_apply_dialog(&AppWindow, Rc<RefCell<Session>>, [String; 5], Rc<Cell<bool>>, Rc<dyn Fn(String, bool)>)`; `build_culling_ui(PathBuf, [String; 5], bool, Rc<dyn Fn(String, bool)>) -> Result<CullingUi, Box<dyn Error>>`; `ShellState::finish_session(&self, &str, bool)`; Slint `StartupWindow.notice: string`, `StartupWindow.notice-warn: bool`

- [ ] **Step 1: Write the failing test for the notice formatter**

Add to `culler/src/applyflow.rs`, inside `mod applyflow_tests`:

```rust
    #[test]
    fn landing_notice_puts_the_destination_under_the_counts_and_flags_warnings() {
        let dest = std::path::Path::new("/home/y/shoot/sorted");

        let (text, warn) = landing_notice("Applied: 218 shots, 431 files moved, 218 sidecars written.", dest);
        assert_eq!(
            text,
            "✓ Applied: 218 shots, 431 files moved, 218 sidecars written.\n→ /home/y/shoot/sorted"
        );
        assert!(!warn);

        // The I3 warning tail must survive: the window that renders it today is
        // about to be hidden, so the landing is the only place it can be seen.
        let report = ApplyReport {
            moved_shots: 3,
            moved_files: 5,
            sidecars_written: 3,
            stopped_at: None,
        };
        let summary = crash_success_message(&report, &Some("audit copy failed".to_string()));
        let (text, warn) = landing_notice(&summary, dest);
        assert!(warn);
        assert!(text.starts_with("✓ Recovered: 3 shots, 5 files moved, 3 sidecars written.\n→ /home/y/shoot/sorted"));
        assert!(text.ends_with("Warning: audit copy failed"));
    }
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo test -p culler landing_notice 2>&1 | tail -20`
Expected: FAIL — compile error, `cannot find function 'landing_notice' in this scope`.

- [ ] **Step 3: Implement `landing_notice`**

Add to `culler/src/applyflow.rs`, directly below `crash_success_message` (which ends at line 689):

```rust
/// Format the 2a landing notice for a completed apply or resume, returning
/// `(text, warn)`.
///
/// `summary` is the worker's already-formatted success message — "Applied: N
/// shots, …" from `wire_apply_dialog`'s success branch or "Recovered: …" from
/// `crash_success_message` — so the counts are worded in exactly one place.
/// Both producers append an optional I3 relocation warning as a
/// `"\n\nWarning: …"` tail; it is split off here so the destination line can
/// sit directly under the counts and the warning stays last, and it sets the
/// amber flag.
pub fn landing_notice(summary: &str, dest: &Path) -> (String, bool) {
    match summary.split_once("\n\nWarning:") {
        Some((counts, warning)) => (
            format!(
                "✓ {}\n→ {}\n\nWarning:{}",
                counts.trim_end(),
                dest.display(),
                warning
            ),
            true,
        ),
        None => (
            format!("✓ {}\n→ {}", summary.trim_end(), dest.display()),
            false,
        ),
    }
}
```

- [ ] **Step 4: Run the test to verify it passes**

Run: `cargo test -p culler landing_notice`
Expected: PASS.

- [ ] **Step 5: Add the notice pill to the landing screen**

In `culler/ui/startup2a.slint`, add the properties after `in property <string> error;` (line 39):

```slint
    // Post-apply summary (spec: return to 2a after a successful apply). Green
    // normally, amber when the apply carried an I3 warning — the culling
    // window that used to show that text is hidden by the time this appears.
    in property <string> notice;
    in property <bool> notice-warn;
```

Replace the `column`'s height binding (line 64) with:

```slint
            // Grows for the notice pill and/or the error line. Deriving the
            // pill's height from its text's `preferred-height` is safe here
            // (unlike the width direction this file's header warns about):
            // the text's width comes from the column's LITERAL 520px, so
            // nothing loops back. A real loop would fail the Slint build.
            height: 350px
                + (root.error != "" ? 36px : 0px)
                + (root.notice != "" ? notice-box.height + 20px : 0px);
```

Insert the pill as the first child of `column`, directly above `logo := Image` (line 72):

```slint
            notice-box := Rectangle {
                y: 0px;
                width: parent.width;
                height: root.notice == "" ? 0px : notice-text.preferred-height + 20px;
                visible: root.notice != "";
                background: Theme.panel-toast;
                border-radius: Theme.r-lg;
                border-width: 1px;
                border-color: root.notice-warn ? Theme.accent-warn : Theme.accent-confirm;
                notice-text := Text {
                    x: 12px;
                    y: 10px;
                    width: parent.width - 24px;
                    text: root.notice;
                    font-family: Theme.font-mono;
                    font-size: 12px;
                    color: root.notice-warn ? Theme.accent-warn : Theme.accent-confirm;
                    wrap: word-wrap;
                }
            }
```

And push the logo below it — replace `y: 0px;` in the `logo := Image` block (line 73) with:

```slint
                y: root.notice == "" ? 0px : notice-box.height + 20px;
```

- [ ] **Step 6: Hand the apply sink a completion callback**

In `culler/src/applyflow.rs`, change `wire_apply_dialog`'s signature (line 452):

```rust
pub fn wire_apply_dialog(
    app: &AppWindow,
    session: Rc<RefCell<Session>>,
    buckets: [String; 5],
    applied: std::rc::Rc<std::cell::Cell<bool>>,
    // Called once a successful apply has retired this session: `(notice, warn)`
    // for the 2a landing. The shell owns what happens next (window swap); this
    // module only reports the outcome.
    on_applied: Rc<dyn Fn(String, bool)>,
) {
```

In the completion sink (the `app.on_apply_finished` block, lines 528-551), add `let on_applied = on_applied.clone();` to its capture preamble, change `app.set_dest_error(msg);` to `app.set_dest_error(msg.clone());`, and replace the toast at the end of the `if ok` branch:

```rust
                // Toast (Task 9b, DESIGN §4 2g): shortened per the task brief
                // rather than echoing the full "Applied: N shots, ..." message.
                // tier-keep (code 1) is the closest available "confirm" dot —
                // Toast only supports a leading dot, not 2g's per-message
                // border tinting (kept out to stay a single reusable pill).
                app.invoke_show_toast("✓ apply complete".into(), 1);
```

with:

```rust
                // Hand the shell the summary; it swaps back to the 2a landing.
                // No toast on this path — the window that would render it is
                // about to be hidden, and the landing notice says more.
                let dest = PathBuf::from(app.get_dest_path().to_string());
                let (notice, warn) = landing_notice(&msg.to_string(), &dest);
                on_applied(notice, warn);
```

- [ ] **Step 7: Thread the callback through `build_culling_ui`**

In `culler/src/main.rs`, change the signature (line 109) and the `wire_apply_dialog` call (line 709):

```rust
fn build_culling_ui(
    source: std::path::PathBuf,
    buckets: [String; 5],
    auto_advance: bool,
    on_applied: Rc<dyn Fn(String, bool)>,
) -> Result<CullingUi, Box<dyn std::error::Error>> {
```

```rust
    applyflow::wire_apply_dialog(
        &app,
        session.clone(),
        buckets,
        applied.clone(),
        on_applied.clone(),
    );
```

- [ ] **Step 8: Implement the return in the shell**

In `culler/src/main.rs`, add to `impl ShellState`, below `open_folder`:

```rust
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
        if self.startup.show().is_err() {
            // The landing will not come up: keep the culling window rather
            // than leaving zero visible windows, which would quit the loop.
            *self.current.borrow_mut() = Some(ui);
            return;
        }
        let _ = ui.app.hide();
        drop(ui);
    }
```

In `open_folder`, clear the notice next to the error clear:

```rust
        self.startup.set_error("".into());
        self.startup.set_notice("".into());
```

and build the callback — replace `open_folder`'s first line with:

```rust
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
```

- [ ] **Step 9: Run the gates**

Run: `cargo build --workspace && cargo test --workspace && cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings`
Expected: all four succeed.

- [ ] **Step 10: Smoke-test the post-apply return — the bug this plan exists to fix**

Refresh the fixture (Apply moves files, so a re-run needs a repopulated folder), then:

```bash
rm -rf "$SHOTS" && mkdir -p "$SHOTS" && cp ~/Pictures/*.JPG "$SHOTS"/
cargo run -p culler -- "$SHOTS"
```
Tier every shot, press `A`, confirm the prefilled `$SHOTS/sorted`, press `Move shots`.
Expected: the dialog closes and the **landing screen** appears with a green pill reading `✓ Applied: N shots, M files moved, …` over `→ /tmp/fc-shots/sorted`. No dead filmstrip. `ls /tmp/fc-shots/sorted` shows the bucket folders and `.fastcull.json`. Click `Open source folder…`, pick another folder of shots: culling starts fresh, the notice is gone, and the previous session's thumbnails are not present.

- [ ] **Step 11: Commit**

```bash
git add culler/src/applyflow.rs culler/src/main.rs culler/ui/startup2a.slint
git commit -m "feat(ui): return to the startup screen after a successful apply"
```

---

### Task 6: Same return after a crash-recovery resume

`wire_crash_recovery`'s success path drops into culling a source whose files the resume just moved — the identical zombie state, when the recovered apply was this session's own.

**Files:**
- Modify: `culler/src/applyflow.rs:699-760` (`wire_crash_recovery` signature + completion sink)
- Modify: `culler/src/main.rs:735` (the `wire_crash_recovery` call)

**Interfaces:**
- Consumes: `applyflow::landing_notice` (Task 5), the `on_applied` sink (Task 5)
- Produces: `applyflow::CrashOutcome` (`ShowFailure` | `EndSession` | `ResumeCulling`), `applyflow::crash_outcome(ok: bool, from_breadcrumb: bool) -> CrashOutcome`, `wire_crash_recovery(&AppWindow, Rc<RefCell<Session>>, Rc<Cell<bool>>, CrashInfo, Rc<dyn Fn(String, bool)>)`

- [ ] **Step 1: Write the failing test for the completion routing**

Add to `culler/src/applyflow.rs`, inside `mod applyflow_tests`:

```rust
    #[test]
    fn crash_outcome_routes_failure_our_own_apply_and_someone_elses() {
        assert_eq!(crash_outcome(false, true), CrashOutcome::ShowFailure);
        assert_eq!(crash_outcome(false, false), CrashOutcome::ShowFailure);
        // Breadcrumb == this session's OWN apply: the source it was culling is
        // empty now, so the session is over and the landing takes over.
        assert_eq!(crash_outcome(true, true), CrashOutcome::EndSession);
        // Source-dir probe == the source was a prior run's destination; that
        // apply is not ours, so culling continues.
        assert_eq!(crash_outcome(true, false), CrashOutcome::ResumeCulling);
    }
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo test -p culler crash_outcome 2>&1 | tail -20`
Expected: FAIL — compile error, `cannot find function 'crash_outcome' in this scope`.

- [ ] **Step 3: Implement the routing decision**

Add to `culler/src/applyflow.rs`, directly below `landing_notice`:

```rust
/// What `wire_crash_recovery`'s completion sink must do with a finished resume
/// — extracted from the closure so the three-way routing is unit-testable
/// without a Slint event loop, the convention `crash_success_message` and
/// `modal_owns_input` already set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashOutcome {
    /// The resume failed: keep the 2d panel open, showing the report.
    ShowFailure,
    /// OUR OWN interrupted apply finished (breadcrumb channel): the source is
    /// empty now, so the session ends on the 2a landing.
    EndSession,
    /// Someone else's apply finished (source-dir probe: the source was itself
    /// a prior run's destination). The current session is untouched — keep
    /// culling it.
    ResumeCulling,
}

pub fn crash_outcome(ok: bool, from_breadcrumb: bool) -> CrashOutcome {
    match (ok, from_breadcrumb) {
        (false, _) => CrashOutcome::ShowFailure,
        (true, true) => CrashOutcome::EndSession,
        (true, false) => CrashOutcome::ResumeCulling,
    }
}
```

- [ ] **Step 4: Run the test to verify it passes**

Run: `cargo test -p culler crash_outcome`
Expected: PASS.

- [ ] **Step 5: Extend the signature**

In `culler/src/applyflow.rs`, change `wire_crash_recovery` (line 699):

```rust
pub fn wire_crash_recovery(
    app: &AppWindow,
    session: Rc<RefCell<Session>>,
    applied: Rc<Cell<bool>>,
    crash: crate::startup::CrashInfo,
    // Same sink `wire_apply_dialog` gets: a recovered apply of OUR OWN shoot
    // ends the session exactly like a dialog apply does.
    on_applied: Rc<dyn Fn(String, bool)>,
) {
```

- [ ] **Step 6: Route the completion through `crash_outcome`**

In the `app.on_crash_finished` block (lines 733-759), add `let on_applied = on_applied.clone();` to its capture preamble, then replace the whole `if ok { … } else { … }` body — from `if ok {` down to the closing brace before `});` — with a match on the new outcome:

```rust
            match crash_outcome(ok, crash.from_breadcrumb) {
                CrashOutcome::ShowFailure => {
                    // Keep the panel open so the user sees why it failed and can
                    // retry (Resume apply again) or quit.
                    app.set_crash_report(msg);
                    app.set_crash_report_open(true);
                }
                CrashOutcome::EndSession => {
                    app.set_crash_open(false);
                    // This shoot's own apply just completed: mirror the
                    // on-disk breadcrumb clear in the live session, and — I-1
                    // style — do not let main's autosave timer / exit-flush
                    // resurrect the now-retired source `.fastcull.json`; the
                    // audit record lives in `dest`. The source is empty now, so
                    // the culling view behind this panel would be a zombie —
                    // end the session on the landing, like a dialog apply.
                    session.borrow_mut().pending_apply = None;
                    applied.set(true);
                    let (notice, warn) = landing_notice(&msg.to_string(), &crash.dest);
                    on_applied(notice, warn);
                }
                CrashOutcome::ResumeCulling => {
                    app.set_crash_open(false); // drop into culling
                    app.invoke_show_toast("✓ recovery complete".into(), 1);
                }
            }
```

`msg` is moved in the `ShowFailure` arm and only borrowed in `EndSession`; the arms are exclusive, so the borrow checker accepts both.

- [ ] **Step 7: Pass the sink from `main.rs`**

In `culler/src/main.rs`, change line 735:

```rust
        applyflow::wire_crash_recovery(&app, session.clone(), applied.clone(), crash, on_applied);
```

`on_applied` is the parameter added to `build_culling_ui` in Task 5; the `wire_apply_dialog` call above it already clones, so this last use can move it.

- [ ] **Step 8: Run the gates**

Run: `cargo build --workspace && cargo test --workspace && cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings`
Expected: all four succeed.

- [ ] **Step 9: Smoke-test a recovered apply**

Simulate an interrupted apply of our own shoot — use a *large* fixture (200+ JPEGs) so the apply lasts long enough to kill:
```bash
rm -rf /tmp/fc-crash && mkdir -p /tmp/fc-crash && cp ~/Pictures/*.JPG /tmp/fc-crash/
cargo run -p culler -- /tmp/fc-crash
```
Tier the shots, press `A`, accept `/tmp/fc-crash/sorted`, press `Move shots`, and **kill the process mid-apply** (`pkill -9 fastcull` from another terminal). Relaunch `cargo run -p culler -- /tmp/fc-crash`.
Expected: the gold 2d crash-recovery panel appears; `Resume apply` finishes the move and the app lands on the **startup screen** with `✓ Recovered: …` over `→ /tmp/fc-crash/sorted` — not on a culling view of an emptied folder.

Then check the other channel is untouched: `cargo run -p culler -- /tmp/fc-crash/sorted` with a hand-made journal there (`echo '{}' > /tmp/fc-crash/sorted/.fastcull-apply.json` produces an unreadable-journal panel; that path only needs to still show the panel and its toast, and stay in culling).

- [ ] **Step 10: Commit**

```bash
git add culler/src/applyflow.rs culler/src/main.rs
git commit -m "feat(ui): end the session on the landing after recovering our own apply"
```

---

### Task 7: Refuse to open a folder with nothing to cull

**Files:**
- Modify: `culler/src/main.rs` (`refuse_empty` beside `modal_owns_input`; guard inside `build_culling_ui` after line 140; test module appended at the end of the file)

**Interfaces:**
- Produces: `main::refuse_empty(no_shots: bool, crash: bool) -> bool`

- [ ] **Step 1: Write the failing test**

In `culler/src/main.rs`, append a new module at the **very end of the file**, after `mod modal_owns_input_tests` (which ends at line 893). Clippy's `items_after_test_module` fires on non-test items after a test module, so nothing but `#[cfg(test)]` modules may follow:

```rust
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
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo test -p culler open_guard 2>&1 | tail -20`
Expected: FAIL — compile error, `cannot find function 'refuse_empty' in this scope`.

- [ ] **Step 3: Implement the predicate and the guard**

In `culler/src/main.rs`, add directly after `fn modal_owns_input` (line 100), before `struct ShellState`:

```rust
/// A folder with no shots is only worth opening when there is a crashed apply
/// to recover there — otherwise the culling window comes up blank, which is
/// exactly what re-opening a shoot right after applying it would produce.
fn refuse_empty(no_shots: bool, crash: bool) -> bool {
    no_shots && !crash
}
```

In `build_culling_ui`, insert directly after `let startup_crash = scan.crash;` (line 140):

```rust
    if refuse_empty(session.shots.is_empty(), startup_crash.is_some()) {
        return Err(format!("no photos found in {}", source.display()).into());
    }
```

- [ ] **Step 4: Run the test to verify it passes**

Run: `cargo test -p culler open_guard`
Expected: PASS.

- [ ] **Step 5: Run the gates**

Run: `cargo build --workspace && cargo test --workspace && cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings`
Expected: all four succeed.

- [ ] **Step 6: Smoke-test both directions**

```bash
mkdir -p /tmp/fc-empty
cargo run -p culler -- /tmp/fc-empty; echo "exit=$?"
```
Expected: no window; `no photos found in /tmp/fc-empty` on stderr and a non-zero exit.

Run: `cargo run -p culler`, then pick `/tmp/fc-empty` in the picker.
Expected: the landing stays up with the red line `could not open folder: no photos found in /tmp/fc-empty`.

Finally re-run the Task 5 smoke test and, from the landing, re-open the just-applied source folder: same message, instead of a blank culling window.

- [ ] **Step 7: Commit**

```bash
git add culler/src/main.rs
git commit -m "feat: refuse to open a folder with no shots and no apply to recover"
```

---

### Task 8: Documentation

**Files:**
- Modify: `docs/specs/2026-07-08-fastcull-design.md:139-142` (§6 Apply step 1)
- Modify: `docs/specs/2026-07-08-fastcull-design.md:169-172` (§6 "Consequence of move semantics")
- Modify: `docs/design/DESIGN.md` (screens 2a and 2b entries in §4)
- Modify: `README.md:141-142`

- [ ] **Step 1: Update the spec's Apply workflow**

In `docs/specs/2026-07-08-fastcull-design.md`, replace §6's step 1:

```markdown
1. Choose a **destination folder** — any folder **except the source itself**.
   A fresh subfolder of the source is allowed and gives in-place organizing
   (`shoot/sorted/`).
```

with:

```markdown
1. Choose a **destination folder** — any folder **except the source itself**.
   The dialog opens prefilled with `<source>/sorted`, the in-place-organizing
   default; the path stays editable and a **Choose…** button opens the same
   native folder picker the startup screen uses. The preview below it
   recomputes automatically as the destination changes *(rev 5)*.
```

- [ ] **Step 2: Document the post-apply return**

In the same file, append to the "**Consequence of move semantics:**" paragraph (which ends with "No duplication, no extra disk."):

```markdown

**After Apply:** the session is over — its record now lives in the destination
and the source no longer holds the shots. The app returns to the startup
landing screen with a summary notice (amber if the apply reported a warning),
ready for the next folder, rather than holding a filmstrip of files that have
moved. A crash-recovery resume of the session's *own* interrupted apply ends
the same way. Opening a folder with no shots and no interrupted apply to
recover is refused with `no photos found in …` *(rev 5)*.
```

- [ ] **Step 3: Update the UI design doc**

In `docs/design/DESIGN.md` §4, add to the 2a (startup) entry:

```markdown
Also the post-apply destination: a summary notice pill sits above the wordmark
(`accent-confirm`, or `accent-warn` when the apply reported a warning) after a
session ends, cleared when the next folder opens.
```

and to the 2b (apply-dialog) entry:

```markdown
The destination field is prefilled with `<source>/sorted` and pairs with a
`Choose…` button (native folder picker). There is no *Compute preview* button:
the bucket table recomputes on open, after a pick, and 350 ms after typing
stops. The helper line under the field states what will happen to the path
(created / merged into) or why it is refused.
```

- [ ] **Step 4: Update the README**

In `README.md`, replace lines 141-142:

```markdown
then press **`A`** to Apply — files are *moved* into per-tier bucket folders
under a destination you choose, with tags + rating written as XMP sidecars.
```

with:

```markdown
then press **`A`** to Apply — files are *moved* into per-tier bucket folders
under a destination you choose (prefilled with `<source>/sorted`; **Choose…**
opens a folder picker), with tags + rating written as XMP sidecars. When the
move finishes the app returns to the startup screen with a summary, ready for
the next shoot.
```

- [ ] **Step 5: Run the full gate suite one last time**

Run: `cargo build --workspace && cargo test --workspace && cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings`
Expected: all four succeed.

- [ ] **Step 6: Commit**

```bash
git add docs/specs/2026-07-08-fastcull-design.md docs/design/DESIGN.md README.md
git commit -m "docs: apply-destination default, folder picker, post-apply return"
```

---

## Notes for the implementer

- **Line numbers** are from the state of the repo at plan time (`3cdd9b8`). Earlier tasks shift later ones — locate the code by the quoted text, not the number.
- **Slint property/callback naming:** `dest-hint` becomes `set_dest_hint`, `open-apply-dialog()` becomes `on_open_apply_dialog` / `invoke_open_apply_dialog`, `notice-warn` becomes `set_notice_warn`. Slint regenerates bindings via `culler/build.rs` on every `cargo build`; a typo in a `.slint` name surfaces as a missing Rust method.
- **A binding loop in a `.slint` file fails the build**, it does not misrender at runtime. If Task 5's notice-pill height trips one, fall back to a fixed `height: root.notice-warn ? 96px : 64px` and re-check that a long destination path is not clipped.
- **`compute_preview` is UI-thread I/O** (a `metadata` call per file of every shot). That is unchanged from today's button; the 350 ms debounce is what keeps it to one run per edit burst.
- **Do not** add a delete/unlink path, change move semantics, or touch `culler-core` anywhere in this plan.
