# opencode-native

A native OpenCode client prototype built with RSFusion (native Qt5/Win32/AppKit
widgets + a self-drawn canvas) and the reusable headless `opencode-kit` client
and message model.

The app is safe Rust (`#![forbid(unsafe_code)]` plus Cargo's `unsafe_code =
"forbid"` lint) and works offline with a rich demo conversation. It always
follows the OS-resolved RSFusion theme and OS UI/monospace fonts, and can also
connect to a real OpenCode server with `--live` / `OPENCODE_SERVER_URL`.

## Run

```sh
# Offline demo (default): three sessions, rich conversation, worker-driven streaming
cargo run

# The app always follows rsfusion::theme::current() (OS palette + OS fonts).
# Use the header "Refresh theme" button to re-query the OS palette/fonts.

# Live server mode (lists sessions, loads messages, submits prompts, polls replies)
cargo run -- --live
OPENCODE_SERVER_URL=http://127.0.0.1:4096 cargo run -- --live
OPENCODE_SERVER_URL=http://127.0.0.1:4096 OPENCODE_SERVER_PASSWORD=... cargo run -- --live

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
  native multiline `TextArea`; global Enter/Escape shortcuts were removed
  because a global Enter shortcut did not fire inside the native `TextArea` and
  a global Escape stole Escape from the focused conversation. Empty or
  whitespace-only input is rejected.
- **F5** or **Refresh** reloads the data source. **Retry** on an error state
  refreshes and can respawn a missing/dead worker.
- **Refresh theme** re-queries `rsfusion::theme::current()` and re-applies the
  OS palette/fonts (there is no forced light/dark override).
- Sidebar: filter projects (`All projects` + one row per project), search
  sessions, click a session to open it; an empty search/project shows a short
  empty-state hint. Streaming rows keep a fixed two-character indicator slot so
  titles do not shift.
- Conversation: mouse wheel / Up / Down / PgUp / PgDn / Home / End scroll (when
  the conversation widget is focused); the view follows new messages at the
  bottom unless you scroll away. When detached, the widget emits
  `FollowBottomChanged` through the existing action channel and the native shell
  shows a real **↓ Jump to latest** button row outside the canvas (never
  overlapping content/controls or clipping a strip into the conversation); the
  scrollbar is draggable. Footer status is capped to 48 chars with an ellipsis
  and paired with a short shortcut hint so F5/loading/error states stay within
  the 920 px minimum width.
- Click **Reasoning**, a tool card, or a shell note to fold/expand it. Click
  **Copy** on code blocks, tool input/output, user messages, or errors to copy
  with the native clipboard. Drag inside message text to select (cross-line
  selection works) and press **Ctrl/Cmd+C** to copy, **Ctrl/Cmd+A** to select
  all, or **Escape** to clear selection (when the conversation widget has
  focus).
- User bubbles have **Copy** and **Edit**; **Edit** loads the prompt back into
  the composer via a widget-action channel into app state.

## Files

| File | Responsibility |
|---|---|
| `views/app.xml` | RSFusion XML shell: window outer margin, `Splitter`, project/session `Table`s, search `TextField`, empty-search hint, session header, `TextArea` composer, conditional native **↓ Jump to latest** row outside the canvas, Send/Cancel/Refresh/Refresh theme buttons, F5 shortcut, mpsc wiring. |
| `src/app.rs` | `App` view controller. `prepare` reads `theme::current()`, `apply_resolved_theme` maps OS palette/fonts into app state; sidebar projection, send/cancel/refresh, worker lifecycle, recoverable load errors, source event handling. |
| `src/state.rs` | Presentation layer around opencode-kit's canonical `Message` values (stored in a plain `Vec` to avoid mutating `Transcript::messages` directly and staling its private incremental index). `SessionDoc` caches per-message version stamps plus receive-time signatures and user attachment snapshots (`MessageSnapshots`), so replacements never recompute old hashes or reread overwritten globals. Defines `SourceEvent`/`SourceMessage`/`SourceCommand`/`WidgetAction`, redacted URL origins. |
| `src/source.rs` | Worker-thread data sources. Demo parses fixture JSON with `opencode_kit::model::parse_wire_page` and schedules streaming deltas. Live uses `opencode_kit::client::{Server, Prompt}` with bounded-timeout requests, worker-side page snapshot/digest work, generation-tagged events with pre-send cancellation checks, inline message reads, polling, delayed post-cancel refresh, and a `SourceHandle` with a short cooperative shutdown/join bound. |
| `assets/*.json` | Demo conversation pages in OpenCode wire format. Primary fixture includes compaction, user Markdown + PNG image attachment, assistant reasoning/Markdown/code/tool calls with unified diff + test output, a notice, a shell note, an assistant error card, and an incomplete streaming assistant reply. |
| `src/widget.rs` | `ConversationWidget` (`#[derive(Widget)] #[widget(draw)]`, `SelfDrawn`): viewport/message `push_clip`/`pop_clip`, per-message layout/font cache, virtualized painting, hit regions, rounded panels, scrollbar, follow-bottom action reporting/jump request consumption, fold/copy controls, selection validation/clipboard, hover/toast, loading/empty/error states (bounded error panel), image painting via `Canvas::draw_image`. |
| `src/layout.rs` | Pure message layout engine: user bubbles using receive-time attachment snapshots, assistant cards, collapsed/expanded reasoning (pre-parse caps; collapsed large reasoning avoids full decompression/char counting), compact tool cards that lazily materialize/decode details only when expanded, notices, compaction cards, shell notes, Markdown blocks, square-bordered image blocks, controls, selection metadata, shaped-prefix hit-test helpers, and bounded wrapping/visual-line caps. |
| `src/markdown.rs` | Small Markdown parser: ATX headings, paragraphs, bullets/numbered lists, quotes, rules, fenced/unclosed fences, inline code/bold/italic/strike/link. |
| `src/text.rs` | `FontSet` derived from `rsfusion::theme::Theme` UI/monospace `FontSpec`s, `TextMetrics`, `CanvasMeasurer` (`Canvas::with_theme` + `set_font_spec`), deterministic `FixedMetrics` for tests, UTF-8-safe wrapping and character hit mapping. |
| `src/theme.rs` | `ResolvedTheme` and the richer `Palette` mapped/derived from RSFusion's generic OS palette; all text roles, including a contrast-fitted `AccentText` for labels/links/tool names on tinted panels, fit to >=4.5:1 with a guaranteed black/white fallback. |
| `src/paint.rs` | Thin app-specific wrappers over RSFusion's Canvas primitives: palette-resolved rects, native `fill_round_rect`/`draw_round_rect` panels, lines, dots, and `draw_image`. |
| `src/image.rs` | App-side image decoding seam: expands opencode-kit `Attachment` PNG bytes into `rsfusion::canvas::RgbaImage` (plus a raw RGBA helper), with pixel-count limits and a content-digest-keyed decoded-byte LRU cache (64 MiB budget); JPEG/WebP and `media:<hash>` refs are clear extension points/safely skipped. |

## Theme, Canvas and image integration

- **Theme**: `App::prepare` runs after RSFusion installs the backend and queries
  `rsfusion::theme::current()`. `ResolvedTheme` maps the generic OS `Palette`
  (`background`, `surface`, `border`, `foreground`, `muted_foreground`, `accent`,
  `selection`, `link`, `error`, `success`) into all app roles, deriving tints
  with blends and contrast fitting. The app has no forced Light/Dark override
  or theme environment variable: OS colors and fonts are authoritative because
  RSFusion does not currently expose an app-wide native theme override. All
  derived text roles, including faint labels, small/code/tool/error/notice text
  and controls, are fitted to >=4.5:1 against their backgrounds; `fit_text`
  always falls back to whichever of the requested fallback, black, or white
  maximizes contrast. `FontSet` uses the theme's `ui_font`/`monospace_font`
  families and sizes for every canvas role; text measurement uses
  `Canvas::with_theme` and `set_font_spec`, and painting uses matching
  `FontSpec`s. Draw, layout and hit-testing all read the same `ConversationBridge`
  theme snapshot; changing font metrics invalidates the layout cache.
- **Canvas**: the conversation widget pushes a viewport clip around message
  painting and a per-message clip around each visible message, relying on
  `Canvas::push_clip`/`pop_clip` instead of manual pixel clamping. Panels use
  native `Canvas::fill_round_rect`/`draw_round_rect`; virtualization/culling
  (skip messages/lines outside the viewport, cache per-message layouts) remains.
  Follow-bottom state is reported to the native shell via `WidgetAction`; the
  native **↓ Jump to latest** button row sits outside the canvas and requests a
  bottom jump by setting the bridge flag consumed on the next draw. There is no
  in-canvas overlay band or pill, so content and controls are never sliced by a
  reserved strip.
- **Images & attachment snapshots**: the primary fixture's first user message
  carries an inline PNG attachment (`layout-sketch.png`). Worker/receive-time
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

**Demo (default)** — fully works offline:
- Sessions/projects sidebar, filtering, session switching, empty-search hint.
- Rich fixture parsed on the worker thread through opencode-kit's lenient wire parser.
- Initial streaming assistant reply grows via worker deltas arriving over RSFusion's mpsc wake; Cancel stops it and appends a notice.
- Sending a demo prompt validates the worker channel first, then appends canonical
  `User` + `Assistant` messages and streams a reply in chunks. Empty input or a
  closed source channel never adds phantom messages, clears the composer, or
  flips loaded state.
- Conversation interactions: folds, copy, selection, draggable scrollbar,
  follow-bottom with native **↓ Jump to latest** row, image rendering, OS theme
  refresh. Demo reply quotes use character-safe truncation at 120 characters
  with trailing-whitespace trim plus an ellipsis.

**Live (`--live` / `OPENCODE_SERVER_URL` / `OPENCODE_NATIVE_LIVE=1`)** — compiled and wired:
- Resolves base URL from `OPENCODE_SERVER_URL`, else registered `service.json`, else `http://127.0.0.1:4096`. `Server::new` also picks up `OPENCODE_SERVER_PASSWORD` / local service credentials.
- UI-facing server labels/errors show only a redacted origin (scheme + host[:port]): userinfo, path, query and fragment secrets are never displayed. Session IDs are validated and percent-encoded as single path segments before every request.
- Worker checks reachability (250 ms TCP), lists root sessions, and loads session message pages with `Server::get_within` (bounded timeout) **without** the experimental media-URI capability header, so attachments arrive inline for local PNG decoding and rendered `RgbaImage` blocks.
- Sending uses `Server::send` with `Prompt { id: Some(user_id), text, .. }`, where `user_id` comes from `opencode_kit::client::message_id()` (a server-compatible ascending id). The actual returned echo id (`data.id`, or fallback `user_id`) is stored in `Generation.echo_id` and used consistently for `LivePromptAccepted`, the local echo, and reconciliation. A live send does not mutate the doc, composer or loaded flag until acceptance; acceptance also marks an unloaded/load-error session loaded and clears its load error. Pre-accept failures are clean no-ops with the composer preserved.
- Local notices are tracked separately with bounded TTL/capacity and inserted at stable anchor positions on page replacement (not appended forever). Accepted echoes are tracked in a bounded recent-echo set independent of active generation, so a stale page after generation clears cannot erase them; once the server page includes the echo, retention stops. Worker events carry a source generation token, are checked for cancellation immediately before every send (including after network calls), and stale generations are ignored by the UI.
- The worker polls the message page every ~350 ms (signature-compared, unchanged message versions preserved) until the assistant step completes/errors or 120 s elapses. The timeout is checked before and after every network attempt, so repeated failures still end the generation with a timeout error. An explicit `after_id` missing from the page keeps waiting instead of falling back to an older user turn; fallback only applies when no prompt id was recorded.
- Cancel calls `Server::stop` on the encoded segment and inspects `Ok(Option<bool>)`: only `Some(true)` counts as success. `Some(false)`, `None`, or errors emit `CancelFailed`, surface in status/notice, and keep the generation/poll active for retry. Successful cancel emits the cancellation notice immediately and schedules a delayed settled refresh (350 ms) instead of racing an immediate stale reload; notices are preserved through it.
- Nonfatal load failures enter a recoverable Error view with Retry; Retry/Refresh respawns a missing/dead worker and reloads.
- `SourceHandle` owns the worker join handle and on drop sends Shutdown, closes the channel, cancels cooperative loops, and joins with a short bounded wait (~45 ms), detaching if a bounded network call is still in flight so UI shutdown/restart never blocks; detached workers cannot emit stale events because of the cancel flag and generation envelope.
- Limitation: live mode uses polling rather than `/api/event` SSE, does not create new sessions if the server has none, and was not run against a live OpenCode server in this environment.

## Dependencies

`Cargo.toml` depends on local `rsfusion` and `opencode-kit` paths. Because
`opencode-kit` lives inside the `opencode-rune` workspace and inherits its git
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
  `rsfusion::theme::current()`, with an explicit **Refresh theme** action.
- **No OS theme-change notification/repaint hook**: `theme::current()` refreshes
  the cached snapshot, but a running window is not repainted automatically when
  the desktop switches appearance; the user must press **Refresh theme**.
- **No generic widget timer/repaint scheduling hook**: toast expiry is timestamped
  and hides on the next draw/event, because widgets cannot schedule a delayed
  repaint themselves. A `request_repaint_after(duration)` hook would let toasts
  disappear even when the pointer is idle.
- **No enabled/disabled binding on `Button`/native controls**: Send/Cancel stay
  visually enabled and enforce guards in app logic; a disabled state binding
  would improve affordance.
- **No composer container/TextArea padding or generic submit hook**: outer shell
  spacing comes from the window margin/spacings; native `TextField`/`TextArea`
  internal padding is whatever the platform control provides, and there is no
  `on_submit` for multiline TextArea (so we removed the global Enter/Escape
  shortcuts). Container `padding` props and a TextArea submit callback would let
  the app restore keyboard-first sending without hacks.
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

`cargo test` covers 105 headless tests, including targeted regressions for this pass:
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
- demo fixture parsing via opencode-kit (`User`, `Assistant`, `Note`, `Compaction`,
  `Notice`, `Tool` with diff output and assistant error + decoded PNG attachment);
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
- app shell widget tree, removed global Enter/Escape shortcuts, demo initial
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
  Ready -> Loading/Error/Empty transitions while detached.

`cargo clippy --all-targets` is clean for this crate (the only warning is the
upstream `net-trust` deprecated `rustls::crypto::ring::default_provider` call).
Smoke-tested `QT_QPA_PLATFORM=offscreen` launch and Xvfb checks at 920×600 and
1240×820 in the system light theme: F5 leaves the window at 920×600 with the
capped footer status/hint, scrolling up shows the native **↓ Jump to latest** row
outside the canvas, and clicking it returns to bottom and hides the row. The
scrolled/top view verifies the square-bordered PNG attachment.
