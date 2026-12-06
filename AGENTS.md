# AGENTS.md

Flatline is a small video player for everything `yt-dlp` can reach. It is
written in Rust, it draws its interface with Slint and it plays with libmpv.

This file is the contract for every agent and every contributor working in
this repository. Read it before changing anything.

## Mandatory workflow for code changes

Unless the request explicitly says otherwise, **every** request that edits
code must end with the same sequence, in this order. This is the default and
it applies automatically; do not ask whether to run it.

1. **Address everything.** Re-read the request and confirm that **all** the
   requested tweaks, issues and features are implemented. Do not stop after
   the first item and do not leave an item for later.
2. **Run the full checks.** Run the verification checklist below after the
   edits, fix every failure, and run it again until all four checks pass.
3. **Bump versions.** Only after the checks pass, increment the patch version:
   - **Always** bump `app-core` (the main application version, rendered by the executable).
   - **Only** bump other crates that were actually edited/touched in this change.
   - Each crate has its own `version` in its `Cargo.toml` (no `version.workspace`).
   - All crates start at `0.4.80`.
4. **Commit.** Commit the change with a message that says what was done.
5. **Push to `dev`.** Push the commit to the `dev` branch.
6. **Write the final technical report.** The report is the final output. For
   each requested fix, tweak or feature, address it one by one and then
   provide the diagnosis, the fix or implementation, the rationale,
   justification and reasoning for the change, and finally a simplified
   explanation of what was done and why.

This workflow applies **only** to requests that edit the code. Requests that
do not change code — preparing a release, running GitHub Actions, answering
code questions, or reading code — must **not** run it.

## Release from `dev` to `main`

Work on `dev` by default. Keep `main` for changes that have been tested and
solidified; do not develop directly on `main`.

To release, first confirm the working tree is clean and `dev` is the current
branch. **The changelog must contain ONLY commits that are on `dev` but not on
`main` (i.e., since the last `dev`→`main` merge).** Compare `dev` with `main`
from their merge base and collect the commit subjects since the previous merge.
Use those subjects to prepare a concise, grouped changelog; do not infer
additional changes from diffs or other notes. Do not include older changes that
were already released. Check that `app-core`'s `version` in
`crates/app-core/Cargo.toml` on `dev` is higher than the version on `main`, and
that the corresponding `v<version>` tag has not already been released.

Update this file on `dev` if the release procedure changes, then create a
`--no-ff` merge commit on `main` whose message contains the prepared
changelog. The Release workflow uses that merge commit message as the GitHub
release body after the Build workflow succeeds on `main`. Push `main` to
trigger the build and release workflows, then return to `dev` for all further
work. Check the GitHub Actions run and report whether the build and release
completed successfully. If the status cannot be checked, leave that check to
the user and say why.

After returning to `dev`, remove generated build output such as `target/`
and `dist/` so the workspace is clean. Keep `.flatline/`, which holds
downloaded runtime dependencies and state rather than build output.

### The pre-test on `dev`

The `dev-test` workflow is the pre-test for `main`. It runs the same checks
as a release — the tests and the Windows and Linux builds — but it never
creates a release, so it is safe to run on `dev` as often as needed. It is
triggered by a push to `dev` or by hand with `workflow_dispatch`.

The automated release stays on `main`: the `Build` workflow runs on every push
to `main` and the `Release` workflow publishes the release when that build
succeeds.

## The isolation rule

This is the rule the whole repository is built around. It is not a style
preference — it is checked by `cargo xtask isolation`, which fails the build
when it is broken.

> **A crate owns exactly one capability, knows nothing about its siblings,
> and can be used, tested and understood on its own.**

Concretely:

* A crate that does not need another crate must not depend on it, not even
  "just for a type". If two capabilities need the same data, the data lives
  in `media-model` and both crates depend on that — never on each other.
* Capabilities are wired together in **one** place, `app-core`. It is the
  only crate that knows more than one other crate exists.
* Dependencies point **down** the ladder, never sideways and never up.

The ladder:

| Layer | Crates | May depend on |
| --- | --- | --- |
| 0 — foundation | `app-logging`, `media-model` | nothing |
| 1 — capabilities | `database`, `image-process`, `library`, `playback-engine`, `settings`, `stream-resolver`, `storyboard`, `ui-kit`, `updater`, `update-patcher`, `web-session`, `ytdlp-tool`, `source-youtube`, `source-twitch` | `app-logging`, plus `database`/`media-model`/`image-process`/`web-session` where needed |
| 2 — adapter | `video-surface`, `web-session-view` | one capability each, plus `app-logging` and source plugins where needed |
| 3 — composition root | `app-core` | everything |

`app-logging` is shared infrastructure: it owns no application domain and
lets any crate report to the single log file without depending on a sibling.

`video-surface` is the single exception the ladder allows: the mpv render
context belongs to the player, but it can only be created while a UI toolkit
holds an OpenGL context. The coupling is deliberate, narrow and documented
in that crate.

`web-session-view` is the same kind of exception: the webview that signs the
user in belongs to the sign-in capability, but it can only be created inside
an event loop of its own. It therefore lives in its own program
(`flatline-session`), and the player only starts it — it never links the
browser into the player.

`update-patcher` follows the same helper pattern: the player downloads and
stages an update, then starts the helper and exits. The helper waits for the
player process to close, copies staged files over the app directory, removes
temporary files, and relaunches the player.

When you add a crate, put it on the ladder and extend the table in
`xtask/src/isolation.rs` in the same change. The checker reads the real
dependency graph with `cargo metadata`, so a rule that is not in the table
is not enforced.

### What this buys

* Every capability can be tested on its own. `stream-resolver` has tests that
  never start a player.
* A crash in one capability cannot take another one with it.
* The look of the player, the way it is resolved and the way it is played
  can each change without touching the others.
* A new agent can read one crate and understand it completely.

## Setup commands

- Install dependencies: `cargo xtask setup` — downloads `libmpv` for Windows
  into `.flatline/deps/mpv`. On Linux and macOS the system `libmpv` is used.
- Build everything: `cargo xtask build` — the one command that prepares the
  dependencies, compiles every crate and collects the result in `dist/`.
- Build without packaging: `cargo build --workspace`
- Run the player: `cargo run -p app-core`
- Test: `cargo test --workspace`
- Lint: `cargo clippy --workspace --all-targets -- -D warnings`
- Format: `cargo fmt --all`
- Check the isolation rules: `cargo xtask isolation`

`cargo run -p app-core` is enough to try it: the player downloads `yt-dlp`
for itself when it is missing, and looks for a newer one on every start.

## Verification checklist

When asked to "do checks" or verify changes, run at minimum:

1. `cargo fmt --all` — ensures consistent formatting (CI fails without it)
2. `cargo test --workspace` — all unit tests pass
3. `cargo clippy --workspace --all-targets -- -D warnings` — no warnings
4. `cargo xtask isolation` — isolation rules satisfied

This sequence mirrors the `dev-test` workflow and the release build pipeline.

## Project layout

- `crates/app-core` — the composition root: the window, the wiring and the
  `flatline` binary. The only crate that knows the others exist.
- `crates/app-logging` — the shared log: one async queue and a single
  logfile with `DEBUG|NOTICE|WARNING|ERROR` levels for the whole program.
- `crates/media-model` — the shared vocabulary: media sources, stream
  catalogs, qualities and playback plans.
- `crates/database` — opens and configures `app.db` for the rest of the app.
- `crates/library` — what Flatline keeps between runs: queue/history models
  on top of `database` and the thumbnail cache beside it.
- `crates/playback-engine` — the libmpv wrapper: transport control, state
  and the OpenGL renderer.
- `crates/settings` — loads bundled JSON preferences and selects streams
  from a media catalog.
- `crates/video-surface` — the adapter that binds the mpv renderer into a
  Slint window.
- `crates/stream-resolver` — turns a URL into a catalog of streams and
  decides which streams to play.
- `crates/updater` — checks for a newer Flatline release and installs it.
- `crates/update-patcher` — the `update-patcher` helper: applies a staged update after Flatline exits and relaunches it.
- `crates/ytdlp-tool` — finds, installs and updates the `yt-dlp` executable,
  and provisions the Deno runtime that solves the EJS challenges next to it.
- `crates/storyboard` — cuts preview images out of a media with `ffmpeg`.
- `crates/ui-kit` — the Slint components, the theme and the widgets.
- `crates/web-session` — knows when a service demands a signed-in session and
  keeps the Netscape cookie file `yt-dlp` reads.
- `crates/web-session-view` — the `flatline-session` helper: a Tauri webview
  that signs the user in and exports the cookies.
- `crates/sources/source-youtube` — YouTube-specific session/cookie and URL
  deviations, registered as an internal source plugin.
- `crates/sources/source-twitch` — Twitch-specific session/cookie and URL
  deviations, registered as an internal source plugin.
- `xtask` — the build task: dependency provisioning, the isolation check
  and packaging.
- `.flatline/` — downloaded dependencies. Not part of the repository.

## Code style

- Rust 2024, rustfmt with the settings in `rustfmt.toml`.
- `cargo clippy --workspace --all-targets -- -D warnings` has to stay quiet.
- Every public item carries a doc comment that says *what it is for*, not
  what it does. The crate level comment says which layer the crate sits on.
- Errors are values. A capability returns `Result` with its own error type
  and never panics on bad input.
- No `unwrap()` outside tests, except where the invariant is documented
  right above the line.
- Comments explain *why*, never *what*. The code already says what.
- **UI Layout**: Never hardcode element coordinates (`x:`, `y:`), absolute
  pixel offsets, or explicit positions in Slint components. All UI layout
  must use Slint's implicit layout system: `HorizontalLayout`,
  `VerticalLayout`, `CrossAxisLayout` and their `padding` / `spacing`
  properties to control gaps between elements. When placing an element
  inside a container, wrap it in the appropriate layout and use the
  layout's `padding` / `spacing` to control spacing, rather than assigning
  `x:` / `y:` literal values. Centering may use `(parent.width - self.width)
  / 2` or similar computed expressions that reference the container's
  dimensions, but absolute pixel offsets are prohibited. All gap / inter-element
  spacing must be declared via `padding` on the layout container or the
  `spacing` property of `HorizontalLayout` / `VerticalLayout`. The `x:` and
  `y:` properties on a component should only reference the parent container
  (e.g. `parent.width`, `parent.height`) or use computed relative expressions
  — never bare numbers like `10px` or `0px` unless they are zero and
  used inside a layout that manages positioning.

## Hardened error handling

Flatline must never die in silence and must never hang without an explanation.
Every change that adds a fallible operation, a background task, a lock or a
call into another crate has to follow these rules. They are not optional and
they are checked in review.

* **Errors are values, and they travel.** A capability returns `Result` with
  its own error type and never panics on bad input. The composition root
  (`app-core`) is the only place that turns those errors into something the
  user sees. Do not swallow an error with `let _ =` when the operation was
  supposed to succeed; at minimum log it at `ERROR`.
* **Fail towards raising an exception.** When a flow cannot continue in any
  sane way, stop it and raise a fatal exception instead of limping on. In
  `app-core` call `crate::fatal::raise(...)`; it logs the message with a
  backtrace and shows the fatal modal. The modal has one confirm button and
  confirming closes the program. Never invent a new way to show a fatal error.
* **Panics are exceptions too.** `app_core::fatal::install_panic_hook()` is
  installed once at startup and routes every panic through the same logged
  exception and modal. Do not replace the panic hook, and do not add code that
  depends on the default hook. A panic on the event loop thread is caught by
  `Shell::run`, which restarts the loop with the fatal modal so the user can
  confirm.
* **No unaccounted-for hangs.** A background thread or task must always have a
  way to finish, fail or be cancelled. A loop that waits on work must also
  have a stop flag and a bounded idle sleep. A blocking call that can wait
  forever needs a timeout or a cancel path. If a task ends early because of an
  error, log it and surface it; do not let it disappear.
* **Locks and shared state.** Prefer handling a poisoned lock over
  `expect(...)`. Where an `expect` is kept, the invariant that guarantees it
  is not poisoned must be documented on the line above. A poisoned lock that
  does panic becomes a fatal exception through the hook, which is the intended
  last resort, not the plan.
* **Never `unwrap()` outside tests**, except where the invariant is documented
  right above the line. This is the same rule as the code style section; it is
  repeated here because it is the first line of defence against a crash.
* **Report, then continue or stop.** A recoverable problem (a failed thumbnail,
  a retryable resolve) is logged at `WARNING` and shown to the user without
  stopping the program. An unrecoverable problem is logged at `ERROR` with a
  backtrace and raised as fatal. Decide which one a failure is before writing
  the `match`.
* **Deterministic outputs.** The same input must produce the same log lines and
  the same user-visible result. Do not log values that change on every tick
  (positions, timers, counters) as part of a flow; log the event, not the
  state.

### Logging discipline

The log is a narrative of what the program did, not a trace of every step.

* Keep `DEBUG` for the start of a flow, its major intermediate steps and its
  completion or error: *opening a URL*, *resolving the playlist*, *checking the
  sources*, *starting playback*, *playback ended*. One line per event.
* Do **not** log per-item work inside a loop (each thumbnail, each queue row,
  each proxy), per-poll status, per-frame player state or anything that repeats
  on a timer. Those lines drown the narrative and are almost always the
  diagnosis leftovers the issue no longer needs.
* Do not log the same event in two layers. If `playback-engine` already logs an
  mpv error, `app-core` must not log it again while draining events.
* `NOTICE` is for user-visible milestones (startup, a playlist was created, an
  update is available). `WARNING` is for something recoverable. `ERROR` is for
  a failure the user may not recover from. A line that fires on every cycle of
  a background loop is almost never `NOTICE`.

## Testing instructions

- Unit tests: `cargo test --workspace`. They live next to the code they
  cover, in a `#[cfg(test)]` module.
- Every new behaviour needs a test. The leaves are cheap to test, so there
  is no excuse.
- The crates that need an external program (`yt-dlp`, `ffmpeg`) are tested
  on their parsing and planning logic, not on the program itself.
- The isolation rules are tested by `cargo xtask isolation`.

## PR & commit conventions

- Work on `dev`; `main` is reserved for tested and solidified releases.
- Conventional commits: `feat:`, `fix:`, `refactor:`, `docs:`, `test:`,
  `chore:`.
- Keep one capability per commit. A commit that touches three crates for
  three different reasons is three commits.
- When you add a crate, the same change has to update the table in
  `xtask/src/isolation.rs` and the layer table above.

## Security

- Never commit secrets. `.env` is in `.gitignore`, and so is `.flatline/`.
- The cookie files under `cache/cookies` and the browser profile under
  `user-data/` hold the credentials of the signed-in services. Both are in
  `.gitignore`.
- The player runs `yt-dlp` with a URL the user typed. It never builds a
  shell command out of it: the URL is passed as a separate argument.
- Downloaded files land in a directory Flatline owns and are replaced
  atomically, so an interrupted download never leaves a broken executable
  behind.
