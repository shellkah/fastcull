# Handover: Developed RAW view

**Spec:** `docs/superpowers/specs/2026-12-14-raw-develop-design.md`

## Launch: paste into a fresh session once the zoom work is pushed

Use `superpowers:autopilot` to finish the developed RAW view in `/home/fxxx/projects/fastcull`, picking the run up where the planning session left it.

- **Already done, don't redo:** brainstorming, the spec and its builder check, the "theirs" questions, and the run notes. The spec at `/home/fxxx/projects/fastcull/docs/superpowers/specs/2026-12-14-raw-develop-design.md` is approved; its `## Run notes` section answers autopilot's step-2 questions. The split is also done: the index is `/home/fxxx/projects/fastcull/docs/superpowers/plans/2026-12-14-raw-develop-index.md`. Don't invoke writing-plans to split again.
- **Start here:**
  1. Note the current branch; it is the PR's base.
  2. Check that the zoom-navigation work is actually implemented on it, in code and not only the design doc (`git log`, and look for the zoom level / mini-map code in `culler/src` and `culler/ui`). If it isn't, stop and ask: it's a blocker.
  3. Commit the untracked planning files on this branch, naming them explicitly so nothing else is swept in: the spec, the index, `…-part-1-engine.md`, `…-part-2-draft.md` and this handover file.
  4. Create the run folder and `state.md` as autopilot step 2 says.
  5. Run the step-3 pre-flight.
- **Part 1:** already written and reviewed by the user: `/home/fxxx/projects/fastcull/docs/superpowers/plans/2026-12-14-raw-develop-part-1-engine.md`. Don't dispatch a writer for it. Run the cross-part check on it against the current code (`[WRITER_REPORT]`: "pre-written in the planning session and reviewed by the user; no writer report"), then execute it with the "Part 1 of 2" prompt below. Suggested executor model: Opus, since Task 3 leaves real judgment on binning and demosaic.
- **Part 2:** dispatch the part writer as usual (`[UNDER_AUTOPILOT]` yes, output `/home/fxxx/projects/fastcull/docs/superpowers/plans/2026-12-14-raw-develop-part-2-app-wiring.md`). Tell it to start from the reviewed draft `/home/fxxx/projects/fastcull/docs/superpowers/plans/2026-12-14-raw-develop-part-2-draft.md`, keeping its intent, tests and toast copy, and re-planning it against the post-zoom code in Part 1's worktree. It appends its own handover section below.
- **Finish:** open the PR and summarize as autopilot steps 5–6 say. The PR's open items must include the interactive GUI smoke checklist (spec §10), the release dry-run, and the spec §9 timings that Part 1 measured.

## Part 1 of 2: Develop engine

Execute part 1 of 2 of the implementation plan at `docs/superpowers/plans/2026-12-14-raw-develop-part-1-engine.md` (spec: `docs/superpowers/specs/2026-12-14-raw-develop-design.md`).

- **Skill:** use `superpowers:subagent-driven-development`.
- **Why this mode:** the panic boundary and the image maths need an independent reviewer per task; every past phase of this project had real defects caught at that gate.
- **Branch:** work on branch `feat/raw-develop`.
- **Workspace:** set up the workspace as the skill says.
- **Not the last part:** when the final review passes, report and stop without running `superpowers:finishing-a-development-branch`; the next part continues on this branch. Before you stop, check off every task of this part in its plan file: the next part's completeness check reads those checkboxes.

## Part 2 of 2: App wiring

Execute part 2 of 2 of the implementation plan at `docs/superpowers/plans/2026-12-14-raw-develop-part-2-app-wiring.md` (spec: `docs/superpowers/specs/2026-12-14-raw-develop-design.md`).

- **Skill:** use `superpowers:subagent-driven-development`.
- **Why this mode:** the five tasks build on each other's types (`Source`, `CacheKey`, `Want`, the paint rules), and their failure modes, such as a JPEG painted under an accent RAW badge or a develop lane that loses or repeats work, show up only as timing in the GUI, so each task needs its own reviewer before the next one builds on it.
- **Branch:** work on branch `feat/raw-develop`.
- **Previous part:** continue on that branch in the worktree part 1 used (`/home/fxxx/projects/fastcull/.worktrees/feat-raw-develop`). First check that part 1 is complete: every task in `docs/superpowers/plans/2026-12-14-raw-develop-part-1-engine.md` is checked off (its executor ticks them only after its final review passes). If it is not, stop and say so.
- **Last part:** this is the last part. When the final review passes, check off every task of this part in its plan file, report (including Task 5's PR open items), and stop. Do not run `superpowers:finishing-a-development-branch`: autopilot opens the PR.
