# opencode-native

A native OpenCode client prototype built with RSFusion (native Qt5/Win32/AppKit
widgets + a self-drawn canvas) and the reusable headless `opencode-kit` client
and message model.

The app is safe Rust (`#![forbid(unsafe_code)]` plus Cargo's `unsafe_code =
"forbid"` lint). By default it follows the OpenCode CLI/Desktop startup flow:
reuse a running local OpenCode background service registered in `service.json`
(or one listening at `http://127.0.0.1:4096`), or start `opencode serve
--service` when the OpenCode CLI is installed. If starting or connecting to the
server fails (for example the CLI is missing), it shows an **Info** dialog with
guidance including `OPENCODE_SERVER_URL` / `OPENCODE_SERVER_PASSWORD` and starts
in offline demo mode. It always follows the OS-resolved RSFusion theme and OS
UI/monospace fonts.

## Run

```sh
# Default: try the local OpenCode server (reuse/start), fall back to demo with an Info dialog
cargo run

# Force the offline demo: four sessions, clean mock default transcript + rich fixture session, streaming
cargo run -- --demo

# Explicit server URL (no local service is started; falls back to demo if unreachable)
OPENCODE_SERVER_URL=http://127.0.0.1:4096 cargo run
OPENCODE_SERVER_URL=http://127.0.0.1:4096 OPENCODE_SERVER_PASSWORD=... cargo run
cargo run -- --server http://127.0.0.1:4096

# --live is also accepted for compatibility; without a URL it auto-discovers/starts the local service
cargo run -- --live

# The app always follows rsfusion::theme::current() (OS palette + OS fonts).

# Tests
cargo test

# Headless Qt5 smoke run (no real display)
QT_QPA_PLATFORM=offscreen timeout 5s cargo run
```

Linux builds use RSFusion's Qt5 backend when `Qt5Widgets` is discoverable by
pkg-config (it is on this machine). Without a display, use `QT_QPA_PLATFORM=offscreen`
or `xvfb-run`. On a normal desktop just `cargo run`.

### Controls

- **Send** / **Cancel** buttons submit or stop generation. The composer is a
  native multiline `TextArea` with a focus-scoped child
  `<Shortcut key="Enter" onpressed="#send"/>`: plain Enter submits through
  `App::send`, Shift+Enter remains a native newline, and Enter in the session
  search field does nothing. Root-level shortcuts remain F5-only (no global
  Enter/Escape). Empty or whitespace-only Enter still reports the existing
  no-op status without clearing the composer.
- **F5** or **Refresh** reloads the data source. **Retry** on an error state
  refreshes and can respawn a missing/dead worker.
- Sidebar: filter projects (`All projects` + one row per project), search
  sessions, click a session to open it; an empty search/project shows a short
  empty-state hint. Streaming rows keep a fixed two-character indicator slot so
  titles do not shift. Right-click Projects for **Create project** and
  right-click Sessions for **Create session** / row-only **Delete session**
  (RSFusion generic `ContextMenu` + `MenuContext`, wired through XML).
  Creating a project uses the native directory picker and derives the project
  name from the directory basename; project identity prefers the normalized
  directory (same-basename directories elsewhere are rejected with a clear
  status instead of redirecting selection, while server-provided duplicate
  basenames are retained with disambiguated directory labels), and zero-session
  projects persist and can hold newly created sessions. Demo edits are immediate; live
  create/delete/project operations run on the source worker and reconcile on
  success without blocking the UI or corrupting state on failure (empty live
  workspaces require selecting/creating a project first).
- The selected session's **model name** in the header subtitle is an RSFusion
  `Hyperlink` that opens a modal model dialog. Already-connected models are
  listed first (OpenCode Go, OpenCode, then the rest), marked with the current
  model, and applied with **OK / Cancel**; models with variants prompt for a
  variant with **OK / Back / Cancel**. **Add Model…** opens a traditional
  **Next / Previous / Cancel** wizard driven by `/api/integration`: provider,
  sign-in method, form fields (one field per page), API key, OAuth browser/code
  polling, command, or external login. Catalog refresh and model switching
  (`POST /api/session/{id}/model`) run on a small worker; successful adds
  return to the connected-model list with the newly available model selected.
  Demo mode provides fixture providers/models, including adding OpenCode Go.
- Conversation: mouse wheel / Up / Down / PgUp / PgDn / Home / End scroll (when
  the conversation widget is focused); the view follows new messages at the
  bottom unless you scroll away. When detached, the widget emits
  `FollowBottomChanged` via its typed `#[event] onaction` callback; the runner's
  deferred FIFO event queue delivers it after the paint/input pass and flushes
  the binding so the native shell shows/hides a real **↓ Jump to latest** button
  row outside the canvas (never overlapping content/controls or clipping a strip
  into the conversation); the scrollbar is draggable. Footer status is capped to 48 chars with an ellipsis
  and paired with a short `Enter sends · Shift+Enter adds a line · F5` hint so
  F5/loading/error states stay within the 920 px minimum width.
- Click **Reasoning**, a tool card, or a shell note to fold/expand it. Click
  **Copy** on code blocks, tool input/output, user messages, or errors to copy
  with the native clipboard. Drag inside message text to select (cross-line
  selection works) and press **Ctrl/Cmd+C** to copy, **Ctrl/Cmd+A** to select
  all, or **Escape** to clear selection (when the conversation widget has
  focus).
- User bubbles have **Copy** and **Edit**; **Edit** loads the prompt back into
  the composer via the widget's typed deferred `onaction` event into app state.

## Files

| File | Responsibility |
|---|---|
| `views/mainwindow.xml` | RSFusion XML shell: window outer margin, `Splitter`, project/session `Table`s with `contextmenu="project_menu"` / `contextmenu="session_menu"`, root-level `<ContextMenu>` definitions (Create project always; Create session always + Delete session `context="row"`), search `TextField`, empty-search hint, session header with model-name `<Hyperlink onclick="#open_model_wizard">`, `TextArea` composer with nested Enter `<Shortcut onpressed="#send"/>`, conditional native **↓ Jump to latest** row outside the canvas, `ConversationWidget` bound with `onaction="#on_widget_action"`, Send/Cancel/Refresh buttons, root-level F5 shortcut only, worker inbox mpsc wiring. |
| `views/model_wizard.xml` | Modal `Dialog` with connected-model selection (**OK / Cancel** + **Add Model…**), variant selection, and Add Model wizard pages using **Next / Previous / Cancel** for provider, method, one-field-per-page forms, API key, and OAuth/command sign-in. |
| `src/model_wizard.rs` | `ModelWizardDialog` controller and dedicated worker: fetches `/api/provider`, `/api/model`, `/api/integration`, parses OpenCode/Kimi/GLM/free/paid catalogs sorted with OpenCode Go first, runs API-key/key, OAuth browser/code polling, command, external, and form-field sign-in flows with Previous/Cancel cleanup, refreshes catalogs after connecting, and applies the selected model through `Server::switch_model`; demo mode swaps in fixture providers/models. |
| `src/app.rs` | `App` view controller. `prepare` reads `theme::current()`, `apply_resolved_theme` maps OS palette/fonts into app state; explicit `ProjectSeed` list (zero-session projects persist through rebuilds), sidebar projection, send/cancel/refresh, worker lifecycle, recoverable load errors, source event handling, typed `on_widget_action` event handler (EditPrompt, Reload, FollowBottomChanged/Jump row), `MenuContext` handlers for create/delete session and create project (pure `project_seed_from_directory` helper plus safe native directory-picker cancellation), and the model-wizard launcher applying the returned selection to the selected session header. |
| `src/state.rs` | Presentation layer around opencode-kit's canonical `Message` values (stored in a plain `Vec` to avoid mutating `Transcript::messages` directly and staling its private incremental index). `SessionDoc` caches per-message version stamps plus receive-time signatures and user attachment snapshots (`MessageSnapshots`), so replacements never recompute old hashes or reread overwritten globals. Defines `ProjectSeed`, `SourceEvent`/`SourceMessage`/`SourceCommand`/`WidgetAction`, redacted URL origins. |
| `src/source.rs` | Worker-thread data sources. Demo parses fixture JSON with `opencode_kit::model::parse_wire_page` and schedules streaming deltas for any session id. Live uses `opencode_kit::client::{Server, Prompt}` with bounded-timeout requests, worker-side page snapshot/digest work, generation-tagged events with pre-send cancellation checks, inline message reads, polling, delayed post-cancel refresh, live project listing plus `create_session` / `delete_session` / `open_project` commands (refreshing project and session lists, emitting succeeded/failed events), and a `SourceHandle` with a short cooperative shutdown/join bound. |
| `assets/*.json` | Demo conversation pages in OpenCode wire format. `demo_mock.json` is the clean default transcript: success notice card, `Test test` user card, collapsed `read_file src/transcript.rs` tool row, and streaming `Demo reply` assistant card. `demo_conversation.json` backs the separate sidebar session **Rich transcript fixtures**, preserving compaction, user Markdown + PNG attachment, reasoning/Markdown/code/diff/tool calls, shell note, notices, and error/retry fixtures. |
| `src/widget.rs` | `ConversationWidget` (`#[derive(Widget)] #[widget(draw)]`, `SelfDrawn`): exposes typed `#[event] onaction: EventCallback<WidgetAction>` (replacing the old actions mpsc bridge), viewport/message `push_clip`/`pop_clip`, per-message layout/font cache, virtualized painting, hit regions, rounded panels, compact inline-code pills, slim 4px scrollbar thumb painted behind cards (larger invisible drag target; overlapping controls win clicks/hover while exposed slivers stay draggable), follow-bottom event reporting/jump request consumption, fold/copy controls, selection validation/clipboard, hover/toast, loading/empty/error states (bounded error panel), image painting via `Canvas::draw_image`. |
| `src/layout.rs` | Pure message layout engine implementing the transcript redesign: compact mock type/vertical rhythm (~40px notice/tool rows, ~74px user card, ~325px assistant card, ~102px code block at 940px card width), white rounded cards, right-aligned blue user cards with icon buttons, blue-accented assistant cards with local HH:MM timestamps/regular-weight title/rounded capsule quote/inline-code chips/code blocks, standalone full-width icon tool cards with proportional subtle targets, success/error notice cards, reasoning/compaction/shell/error restyling, `Decor::Icon` emissions, lightweight syntax highlighting, plus prior lazy details, caps, selection helpers and tiny-width safety. |
| `src/markdown.rs` | Small Markdown parser: ATX headings, paragraphs, bullets/numbered lists, quotes, rules, fenced/unclosed fences, inline code/bold/italic/strike/link. |
| `src/text.rs` | `FontSet` with the mock logical type scale (13px body, 11px labels/footer/code, 12px meta, regular/medium 16px display headings) and OS-derived monospace family; on Linux prefers installed Lato (and Lato Medium for non-bold headings), while macOS/Windows keep OS UI families. Also `TextMetrics`, `CanvasMeasurer` (`Canvas::with_theme` + `set_font_spec`), deterministic `FixedMetrics` for tests, UTF-8-safe wrapping and character hit mapping. |
| `src/theme.rs` | `ResolvedTheme` and `Palette`: standard light mode maps the transcript-redesign mock tokens exactly (`#f5f5f7` canvas, `#ffffff` cards, `#e2e2e7` borders, `#1d1d1f`/`#6e6e73` text, bright `#007aff` `AccentLabel` + subtle `#9a9aa0` `TextSubtle`, `#e8f1ff`/`#c4ddfb` user card, `#efeff3`/`#f7f7fa` code, `#28c840`/`#ff3b30` icons); dark/high-contrast OS themes derive from `theme::current()` and both label/subtle metadata roles plus all other small text stay fitted >=4.5:1. |
| `src/icons.rs` | Bundled 64x64 alpha-mask PNG icon registry (`Icon` enum, decode/tint/cache by icon+role+color+logical size, `clear_cache` on theme refresh). |
| `src/timefmt.rs` | Safe local `HH:MM` formatting: parses TZif `/etc/localtime` (or fixed `TZ`) without unsafe code; missing/zero timestamps are omitted. |
| `src/paint.rs` | Thin app-specific wrappers over RSFusion's Canvas primitives: palette-resolved rects, native `fill_round_rect`/`draw_round_rect` panels, lines, dots, and `draw_image`. |
| `assets/icons/*.png` | Generated 64x64 monochrome alpha-mask icons (check-circle, alert-circle, info-circle, clock, copy, edit, tool, chevrons, reasoning, terminal, file); `generate_icons.py` documents their generation. |
| `src/image.rs` | App-side image decoding seam: expands opencode-kit `Attachment` PNG bytes into `rsfusion::canvas::RgbaImage` (plus a raw RGBA helper), with pixel-count limits and a content-digest-keyed decoded-byte LRU cache (64 MiB budget); JPEG/WebP and `media:<hash>` refs are clear extension points/safely skipped. |

## Theme, Canvas and image integration

- **Theme**: `App::prepare` runs after RSFusion installs the backend and queries
  `rsfusion::theme::current()`. For standard light OS appearance `ResolvedTheme`
  maps the transcript-redesign mock tokens exactly (sampled from the mock:
  page `#f5f5f7`, cards `#ffffff`, borders `#e2e2e7`, text `#1d1d1f`, muted
  `#6e6e73`, accent `#007aff`, user `#e8f1ff`/`#c4ddfb`, code header `#efeff3`,
  code body `#f7f7fa`, syntax keyword `#0550ae`, string `#0a6e2f`, success icon
  `#28c840`, error icon `#ff3b30`, scrollbar `#c5c5c8`; standard-light labels
  use bright `AccentLabel` `#007aff` and timestamps/tool targets use
  `TextSubtle` `#9a9aa0`). Dark and high-contrast OS themes keep deriving from
  the OS-resolved generic palette (so accessibility settings flow through), and
  those label/subtle roles plus all other text roles remain contrast-fitted
  >=4.5:1. The app has no forced Light/Dark override
  or theme environment variable: OS colors and fonts are authoritative because
  RSFusion does not currently expose an app-wide native theme override. All
  derived text roles, including faint labels, small/code/tool/error/notice text
  and controls, are fitted to >=4.5:1 against their backgrounds; `fit_text`
  always falls back to whichever of the requested fallback, black, or white
  maximizes contrast. `FontSet` uses the OS-resolved monospace family and, on
  Linux, prefers installed Lato (with Lato Medium for non-bold display
  headings) at the measured mock logical scale; macOS/Windows retain their
  OS UI family. Text measurement uses `Canvas::with_theme` and `set_font_spec`,
  and painting uses matching `FontSpec`s. Draw, layout and hit-testing all read
  the same `ConversationBridge` theme snapshot; changing font metrics invalidates
  the layout cache.
- **Icons**: `assets/icons` holds 64x64 monochrome alpha masks decoded and tinted
  app-side into `RgbaImage`s; success/error check/alert masks use transparent
  cutouts so the white card background reads as the white glyph. `Decor::Icon`
  is laid out with hit/control rectangles kept independent, painted through
  `Canvas::draw_image` above hover tints, and cached by
  `(icon, role, color, logical size)`. `apply_resolved_theme` clears the cache on
  theme refresh so bitmaps rebuild with new tokens.
- **Canvas**: the conversation widget pushes a viewport clip around message
  painting and a per-message clip around each visible message, relying on
  `Canvas::push_clip`/`pop_clip` instead of manual pixel clamping. Panels use
  native `Canvas::fill_round_rect`/`draw_round_rect`; virtualization/culling
  (skip messages/lines outside the viewport, cache per-message layouts) remains.
  Follow-bottom state is reported to the native shell via `WidgetAction`; the
  native **↓ Jump to latest** button row sits outside the canvas and requests a
  bottom jump by setting the bridge flag consumed on the next draw. There is no
  in-canvas overlay band or pill, so content and controls are never sliced by a
  reserved strip. The 4px scrollbar thumb is painted before message cards at the
  card's right edge (inside a larger invisible hit track), so cards cover it and
  it only peeks through gaps like the mock.
- **Typed widget events**: `ConversationWidget` declares `#[event] onaction:
  EventCallback<WidgetAction>` and emits EditPrompt/Reload/FollowBottomChanged
  with `self.onaction.emit(...)`. The XML `onaction="#on_widget_action"` binder
  attaches the tree's `EventQueue`; emissions from draw or input hooks defer
  until the runner drains them FIFO and flushes bindings/layout/redraw again, so
  controller handlers never re-enter a borrowed widget. The worker → UI `inbox`
  remains an mpsc channel; the old `actions` mpsc and `ConversationBridge.actions`
  field are removed.
- **Images & attachment snapshots**: the rich fixture session's first user
  message carries an inline PNG attachment (`layout-sketch.png`). Worker/receive-time
  `MessageSnapshots` capture per-message signatures and user attachment slices
  so replacing an attachment under the same message id/text invalidates the
  message version and layout renders from the snapshot rather than the mutable
  global store. `image::decode_attachment_cached` keys decoded pixels by a
  stable content digest and enforces an LRU decoded-byte budget; user messages
  and expanded tool results lay them out as `Decor::Image` blocks, and the
  widget paints them through `Canvas::draw_image`.
  Image borders are square because rectangular Canvas clips cannot mask rounded
  image corners. `media:<hash>` refs and non-PNG formats are skipped safely; live
  message reads deliberately request inline bytes (no experimental media-URI
  capability header).

## Demo vs live

**Startup (default)** — follows the shared-daemon flow:
- With no explicit server URL (`--demo` absent), it probes the local service
  registration in `<XDG_STATE_HOME or ~/.local/state>/opencode/service.json`
  (plus config-dir fallbacks) and `http://127.0.0.1:4096`.
- If none answers `/api/info`, it resolves `opencode` from `PATH`, standard
  install directories (`~/.opencode/bin`, `~/.bun/bin`, `~/.local/bin`, …), or
  `OPENCODE_BIN`, then starts `opencode serve --service` detached and waits for
  it to register and become ready.
- If the CLI is missing, startup fails, or the server is unreachable, the worker
  emits `FallbackToDemo`; the UI shows a native Info dialog explaining the
  failure and pointing at `OPENCODE_SERVER_URL` (and optional
  `OPENCODE_SERVER_PASSWORD`), then switches to the offline demo source.
- `OPENCODE_SERVER_URL` / `--server` target an explicit server without starting
  a local service; failures there also show the Info dialog and fall back to
  demo. `--demo` forces the offline fixtures with no startup attempt.

**Demo (`--demo` or fallback)** — fully works offline:
- Four sessions/projects sidebar, filtering, session switching, empty-search hint.
  The default **Refactor transcript layout** session contains only the clean mock
  sequence, while **Rich transcript fixtures** (same `opencode-native` project)
  keeps the compaction/attachment/reasoning/edit/bash diff/shell note/error
  fixtures reachable from the sidebar.
- Context menus create/delete sessions and create zero-session projects. New
  demo sessions open empty (ready to send immediately), are inserted at the top
  of the sidebar, and stream replies from the demo worker by session id;
  creating one while another generation is active cancels/replaces the old
  worker stream and suppresses late stale completion/status events using
  explicit per-prompt tokens; sending into that superseded session is rejected
  until its delayed cancellation settles, and old tokens stay suppressed
  afterward. Deleting a
  session resolves the exact visible row, cancels a matching active generation,
  and selects the next visible session or clears to a proper Empty
  conversation/header state when none remain; explicit projects remain with
  count 0. Refresh keeps a selected zero-session project empty instead of
  falling back to an out-of-filter session.
- Fixtures are parsed on the worker thread through opencode-kit's lenient wire parser.
- Initial streaming assistant reply grows via worker deltas arriving over RSFusion's mpsc wake; Cancel stops it and appends a notice. The tail chunks complete the mock's final offline paragraph so the settled 1240×820 bottom-follow view starts cleanly with the green-check `Everything is ready for review.` notice and no partially clipped preceding card: blue `You` card with outlined Copy/Edit icon buttons, collapsed `read_file` tool row with `src/transcript.rs` and Done check, and the `Assistant 14:32` / `Demo reply` card with rounded capsule quote, compact 11px inline-code chips, rust code block Copy button and muted bottom paragraph.
- Sending a demo prompt validates the worker channel first, then appends canonical
  `User` + `Assistant` messages and streams a reply in chunks. Empty input or a
  closed source channel never adds phantom messages, clears the composer, or
  flips loaded state.
- Conversation interactions: folds, copy, selection, draggable scrollbar,
  follow-bottom with native **↓ Jump to latest** row, image rendering, OS theme
  refresh. Demo reply quotes use character-safe truncation at 120 characters
  with trailing-whitespace trim plus an ellipsis.

**Live (default local service / `--live` / `OPENCODE_SERVER_URL` / `--server`)** — compiled and wired:
- Resolves base URL from `OPENCODE_SERVER_URL` / `--server`, else registered `service.json`, else `http://127.0.0.1:4096`. `Server::new` also picks up `OPENCODE_SERVER_PASSWORD` / local service credentials. Local managed mode reuses an `/api/info`-verified server or starts `opencode serve --service` and adopts its registered origin/password; initial startup failures fall back to demo with the Info dialog, while later load failures stay recoverable Error states with Retry.
- UI-facing server labels/errors show only a redacted origin (scheme + host[:port]): userinfo, path, query and fragment secrets are never displayed. Session IDs are validated and percent-encoded as single path segments before every request.
- Worker checks reachability (250 ms TCP), lists root sessions, and loads session message pages with `Server::get_within` (bounded timeout) **without** the experimental media-URI capability header, so attachments arrive inline for local PNG decoding and rendered `RgbaImage` blocks.
- Sending uses `Server::send` with `Prompt { id: Some(user_id), text, .. }`, where `user_id` comes from `opencode_kit::client::message_id()` (a server-compatible ascending id). The actual returned echo id (`data.id`, or fallback `user_id`) is stored in `Generation.echo_id` and used consistently for `LivePromptAccepted`, the local echo, and reconciliation. A live send does not mutate the doc, composer or loaded flag until acceptance; acceptance also marks an unloaded/load-error session loaded and clears its load error. Pre-accept failures are clean no-ops with the composer preserved.
- Local notices are tracked separately with bounded TTL/capacity and inserted at stable anchor positions on page replacement (not appended forever). Accepted echoes are tracked in a bounded recent-echo set independent of active generation, so a stale page after generation clears cannot erase them; once the server page includes the echo, retention stops. Worker events carry a source generation token, are checked for cancellation immediately before every send (including after network calls), and stale generations are ignored by the UI.
- The worker polls the message page every ~350 ms (signature-compared, unchanged message versions preserved) until the assistant turn finishes/errors or 120 s elapses. One turn can contain multiple assistant messages (OpenCode steps), so a completed assistant message is not treated as the end of the turn while `/api/session/active` still reports the session running; when that endpoint is unreadable the poller waits a short bounded grace period before finishing. The timeout is checked before and after every network attempt, so repeated failures still end the generation with a timeout error. An explicit `after_id` missing from the page keeps waiting instead of falling back to an older user turn; fallback only applies when no prompt id was recorded.
- Cancel calls `Server::stop` on the encoded segment and inspects `Ok(Option<bool>)`: only `Some(true)` counts as success. `Some(false)`, `None`, or errors emit `CancelFailed`, surface in status/notice, and keep the generation/poll active for retry. Successful cancel emits the cancellation notice immediately and schedules a delayed settled refresh (350 ms) instead of racing an immediate stale reload; notices are preserved through it.
- Nonfatal load failures enter a recoverable Error view with Retry; Retry/Refresh respawns a missing/dead worker and reloads.
- Context-menu operations are asynchronous worker commands: Create session calls `Server::create_session(directory)` (live empty-directory requests are guarded with `Create or select a project first.`) and inserts/selects the returned session seed; creating while another generation is active cancels/stops the old poll and suppresses stale completion/status including the delayed settled refresh and out-of-order `LivePromptAccepted`. Worker events carry the prompt token so only the current generation can update status/completion; sends to a superseded session wait/reject until its cancellation settles, and superseded tokens remain suppressed across later sends. Delete session calls `Server::delete_session`, dedupes concurrent pending requests for the same session, and removes locally only on success (clearing matching poll/settled refresh and active generation); Create project calls `Server::open_project(directory)`, emits the server-resolved `LocationInfo`/project directory and name (matching existing projects by normalized directory), refreshes server projects and session lists, and surfaces failures in status without mutating local state. Project lists use the same bounded `LIVE_LIST_TIMEOUT` policy as session lists. If no source handle is available the actions show a clear error and leave state unchanged. Replacing an active demo stream or live poll always terminates it first with a cancelled `AssistantDone` rather than overwriting it silently.
- `SourceHandle` owns the worker join handle and on drop sends Shutdown, closes the channel, cancels cooperative loops, and joins with a short bounded wait (~45 ms), detaching if a bounded network call is still in flight so UI shutdown/restart never blocks; detached workers cannot emit stale events because of the cancel flag and generation envelope.
- Limitation: live mode uses polling rather than `/api/event` SSE; create/delete-session and create-project commands are covered by mock HTTP server tests rather than a live OpenCode server in this environment, and deleting a live session relies on the server's `DELETE /api/session/{id}` semantics for stopping any in-flight work.

## Capturing the matching visual-review state

```sh
# Demo mode, default 1240x820 window, system light theme.
# Wait ~2s for the initial streaming chunks to finish, then capture the window
# (or run under Xvfb at 1280x860 and resize to 1240x820).
cargo run
# Xvfb example:
xvfb-run -a -s "-screen 0 1280x860x24" target/debug/opencode-native &
# wait ~2s, then: import -window root /tmp/opencode/redesign.png
```

At a 940px card width (968px canvas) the deterministic layout test and Xvfb
capture measure: notice 40px, user card 74px, tool row 40px, code block 102px,
assistant card 325px, and the full notice→assistant sequence 521px (mock
targets: 40/74/40/102/325/~520).

The default initial 1240×820 view then starts cleanly with the mock sequence:
success notice card, right-aligned blue user card, collapsed full-width tool
row, and the assistant card with `Assistant` + local `HH:MM` (fixture timestamp
renders `14:32` in CET), `Demo reply`, 4px rounded capsule quote bar, compact
inline-code chips (`mpsc` ≈26×15, `Ctrl/Cmd+C` ≈66×15), 11px rust code with
muted footer paragraph. No preceding message is sliced above the notice. Open
**Rich transcript fixtures** in the sidebar to view the preserved earlier
message kinds restyled in the same language (compaction, reasoning, expanded
edit/bash tools + diff, shell note, error card, image attachment) and to test
scrolling/scrollbar/Jump-to-latest behavior in a long transcript.

**Visual approximations due to Canvas limits / design choices**
- Canvas has uniform rounded corners (no per-corner radius), so the code header
  top rounding + square bottom edge is composed from a rounded fill plus a
  square strip; no box shadows are available.
- Inline-code chips use the 11px mono code style with no synthetic horizontal
  expansion and a capped 15px height (14px in the small footer line), so the
  painted pill sits within the glyph bearings while selection/copy still use the
  unmodified source text.
- The Rust `->` token renders as two ASCII glyphs rather than a compact `→`
  ligature: substituting a shorter glyph would change code line selection/copy
  char mapping, so it is left as an intentional minor deviation.
- Icons are bundled raster alpha masks approximating the mock's SF-style glyphs
  (crossed tools, copy, pencil-square, check/alert circles, chevrons, clock,
  lightbulb, terminal, file).
- Syntax highlighting is a lightweight language-agnostic tokenizer for
  keywords/strings/comments, not a full parser.
- Canvas text uses Lato/Lato Medium at the measured mock logical scale on Linux
  (OS SF/UI families on macOS/Windows), so exact glyph shapes/dimensions differ
  from the mock's font.
- Rectangular Canvas clips cannot mask rounded image pixels, so image attachment
  borders remain square.
- Native shell controls/sidebars/text inputs retain OS/Qt widget styling and
  platform inner padding (no unsafe/native padding hacks).

## Dependencies

`Cargo.toml` uses `rsfusion` 0.1.7 from crates.io and a local `opencode-kit`
path. Because `opencode-kit` lives inside the `opencode-rune` workspace and
inherits its git
`rune-core`/`rune-text` pin, two workarounds are documented there:
1. `[patch.crates-io] parley_engine` mirrors `opencode-rune`'s patch at the same git rev.
2. A direct `rustls` dependency enables the `ring` feature `net-trust` assumes
   from app-level feature unification.

`png = "0.18"` is the only added runtime dependency, used by `src/image.rs` to
decode PNG attachments into RSFusion's `RgbaImage`.

## Remaining RSFusion gaps

- **No app-wide native theme override**: RSFusion can resolve and paint the OS
  palette, but window/container backgrounds and uncolored native controls do
  not follow an app-level forced light/dark override. We therefore removed the
  forced Light/Dark toggle and env override and always follow
  `rsfusion::theme::current()` resolved at startup.
- **No OS theme-change notification/repaint hook**: `theme::current()` refreshes
  the cached snapshot, but a running window is not repainted automatically when
  the desktop switches appearance.
- **No generic widget timer/repaint scheduling hook**: toast expiry is timestamped
  and hides on the next draw/event, because widgets cannot schedule a delayed
  repaint themselves. A `request_repaint_after(duration)` hook would let toasts
  disappear even when the pointer is idle.
- **No enabled/disabled binding on `Button`/native controls**: Send/Cancel stay
  visually enabled and enforce guards in app logic; a disabled state binding
  would improve affordance.
- **No composer container/TextArea padding**: outer shell spacing comes from
  the window margin/spacings; native `TextField`/`TextArea` internal padding is
  whatever the platform control provides. Enter-to-send uses RSFusion's
  focus-scoped nested child `<Shortcut>` on the composer (Shift+Enter remains a
  native newline; the search field has no shortcut); generic container padding
  props remain unavailable.
- `<ListBox>` still has no change callback, so the sidebar uses clickable
  `<Table>`s.
- Canvas clips are rectangular, so rounded image borders cannot mask square image
  pixels; image attachment borders are square instead.
- Image decoding is synchronous during layout (now cached per inline attachment
  identity and lazily skipped for collapsed tools); a generic async/off-thread
  decode hook would help first paint of very large attachments.
- Streaming layout is bounded by per-block character/visual-line caps, but there
  is no incremental prefix-layout cache for a growing assistant message.
- Live poll snapshot/digest computation still runs on the worker for each polled
  page (no incremental/delta wire parser integration yet), keeping the UI thread
  free of that work; attachment/image hashing is linear in new page size.

## Tests

`cargo test` covers 160 headless tests, including targeted regressions for this pass:
- text wrapping, long unbreakable words, UTF-8/emoji boundaries, code wrapping,
  char hit mapping, ellipsis;
- markdown parsing (fences/unclosed fences, headings, lists, quotes, inline
  emphasis/links, malformed input);
- theme mapping from RSFusion generic light/dark and synthetic high-contrast OS
  palettes, >=4.5:1 contrast for all small-text pairs, guaranteed black/white
  fallback, OS font propagation;
- full-field message signature invalidation (tool input/metadata/title/long
  output tails, assistant model/agent/changed/failure, Note.step, compaction
  manual/native), trailing-part-only delta streaming, explicit-after-id polling
  behavior;
- layout heights for every `Message` variant, viewport bounds for all message
  types at widths 1..64, huge single-line code/tool stress caps with truncation
  markers, lazy collapsed tool details, cached images, square image border,
  reasoning spacing, shaped-prefix hit testing, selection ranges/copy;
- attachment snapshot/version invalidation (same id/text, changed bytes and
  media hash), worker-snapshot replacement with zero UI hash calls, fallback
  path hashing only incoming large payloads, image content-digest change and
  LRU byte-budget eviction, media-ref skip, live inline-media request fixture;
- pre-parse caps for huge user/expanded-reasoning/compaction text, collapsed
  reasoning without full char counting, huge shell-note/tool-title caps;
- demo fixture parsing via opencode-kit: clean 4-message default mock sequence,
  rich sidebar session preserving `User`, `Assistant`, `Note`, `Compaction`,
  `Notice`, `Tool` with diff output, assistant error + decoded PNG attachment;
- `SessionDoc` versioning, delta streaming, live message replace preserving
  unchanged versions, signatures; short worker-drop bound, slow detached worker
  event suppression, mock `interrupted:false`, deferred settled cancel refresh,
  returned prompt/echo id handling;
- widget layout cache/font invalidation, scrollbar geometry for heights 1..40 and
  integer-overflow saturation, selection clearing/stale-copy rejection, Latest
  band hit-ordering, bounded error panel with reachable Retry, time-based toast
  expiry, hover tint under decor dots, selection copy, click-to-toggle and
  drag-selection end-to-end, draw test with balanced push/pop clips, native
  rounded-rect commands, theme font commands and `DrawCommand::Image`;
- app shell widget tree, F5-only root shortcuts and focus-scoped composer
  Enter shortcut registration/dispatch (Shift+Enter unmatched, search field has
  no shortcut, empty/whitespace Enter no-op preserves composer), demo initial
  loading, empty-send and closed-channel guards, live pre-accept send
  rollback/composer preservation, returned-id echo reconciliation, unloaded
  load-error acceptance, cancel notices at stable anchors with bounded
  capacity/TTL, recent echo survival after generation clears, stale generation
  event rejection, recoverable LoadFailed/Retry with worker respawn, redacted
  URL origin display, empty-transcript clearing, sidebar empty search state,
  OS theme refresh; follow-bottom action drives native Jump button state;
  footer status bounded for longest statuses; demo quote ellipsis/trimming
  tests; widget follow-state reporting and jump-request scroll-to-bottom;
  full-viewport scroll math without any overlay band; stale-visibility guards
  for same-session reselect, non-overflowing content/viewport growth, and
  Ready -> Loading/Error/Empty transitions while detached;
- transcript-redesign geometry/assets: user/notice/tool/code icon emission and
  control hit rects, compact 16px regular/medium headings, 4px rounded quote
  capsule layout, tool target gap/name size, compact 11px inline-code chip
  geometry, scrollbar controls-win-over-hit-strip ordering + exposed thumb drag,
  timestamp formatting (offsets, missing/zero, TZif parser), mock light palette
  tokens and contrast pairs, syntax keyword/string runs, clean default fixture
  and rich-session reachability, icon decode/tint/cache/clear tests (test-only
  thread-isolated cache keys so parallel icon tests stay deterministic), widget
  icon draw_image theme changes, and theme refresh invalidating the icon cache;
- typed `ConversationWidget` events: `EVENT_NAMES` registry check, EventCallback
  capture of emitted FollowBottomChanged/EditPrompt/Reload actions without any
  mpsc channel, and a runner `flush_view_public` integration test proving
  deferred input and draw-time FollowBottomChanged events update the native
  Jump-to-latest button visibility only after the FIFO queue drains and flushes;
- generic context menus and project/session management: XML menu/table wiring
  through `DummyBackend` event dispatch and `MenuWhen::Row` filtering, demo
  create session from row/empty/current project/fallback plus immediate send and
  streamed reply, delete selected/non-selected/filtered/last session with
  generation cancel and Empty header/conversation state, pure
  `project_seed_from_directory` helper, zero-session project persistence and
  creation of a session inside it, dialog cancellation no-op, live command and
  failure reconciliation, missing-source no-ops, and mock HTTP server worker
  tests for create/delete session and open-project commands;
- model wizard: header model-name hyperlink callback, OpenCode Go first sorting
  and current-model marker, variant selection and `POST /api/session/{id}/model`
  switching, Add Model API-key connect + catalog refresh + automatic selection of
  the newly connected model, one-field-per-page provider form plus OAuth pending
  → complete polling, and cancellation/error paths against mock HTTP servers.

`cargo clippy --all-targets` is clean for this crate (the only warning is the
upstream `net-trust` deprecated `rustls::crypto::ring::default_provider` call).
Smoke-tested `QT_QPA_PLATFORM=offscreen` launch and Xvfb checks at 920×600 and
1240×820 in the system light theme (including real Qt/X11 interaction:
composer Enter submits and streams/clears, Shift+Enter inserts a newline without
submitting, and Enter in search leaves the composer untouched); F5 leaves the window at 920×600 with the
capped footer status/hint, the 1240×820 initial view starts cleanly at the mock
sequence with no clipped preceding card (success notice, blue user card with
icon actions, read_file tool row, Assistant 14:32 Demo reply with rounded
capsule quote/compact chips/code/bottom paragraph), while the Rich transcript
fixtures session shows the restyled earlier message kinds and the native
**↓ Jump to latest** row outside the canvas when scrolled up, and clicking it
returns to bottom and hides the row.
