//! Background data sources. All parsing and HTTP work happens on the worker
//! thread; the UI sees only [`SourceEvent`] values arriving through RSFusion's
//! mpsc wake mechanism.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use opencode_kit::client::{Prompt, Server};
use opencode_kit::model::{Message, parse_messages, parse_sessions, parse_wire_page};
use opencode_kit::wire_error::WireError;

use crate::state::{
    DeltaKind, ProjectSeed, SessionSeed, SourceCommand, SourceEvent, SourceMessage, SourceMode,
    assistant_reply_state, last_user_message_id, normalize_project_directory, now_ms,
    project_name_from_directory, redacted_origin, relative_time_label, snapshot_messages,
    snapshots_transcript_signature,
};

const DEMO_CONVERSATION: &[u8] = include_bytes!("../assets/demo_mock.json");
const DEMO_RICH_CONVERSATION: &[u8] = include_bytes!("../assets/demo_conversation.json");
const DEMO_PALETTE: &[u8] = include_bytes!("../assets/demo_palette.json");
const DEMO_RESEARCH: &[u8] = include_bytes!("../assets/demo_research.json");

pub const DEMO_SESSION_ID: &str = "ses_demo_layout";
pub const DEMO_RICH_SESSION_ID: &str = "ses_demo_rich";
pub const DEMO_STREAM_MESSAGE_ID: &str = "msg_demo_stream";

const LIVE_POLL_TIMEOUT: Duration = Duration::from_secs(120);
const LIVE_POLL_INTERVAL: Duration = Duration::from_millis(350);
const LIVE_READ_TIMEOUT: Duration = Duration::from_secs(6);
const LIVE_LIST_TIMEOUT: Duration = Duration::from_secs(5);
const LOCAL_START_TIMEOUT: Duration = Duration::from_secs(15);
const LOCAL_START_POLL: Duration = Duration::from_millis(100);
const LOCAL_PROBE_TIMEOUT: Duration = Duration::from_millis(750);
const SHUTDOWN_JOIN_WAIT: Duration = Duration::from_millis(45);
const SETTLED_REFRESH_DELAY: Duration = Duration::from_millis(350);
const WORKER_TICK_MAX: Duration = Duration::from_millis(20);
static NEXT_SOURCE_GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_source_generation() -> u64 {
    NEXT_SOURCE_GENERATION
        .fetch_add(1, Ordering::Relaxed)
        .max(1)
}

/// Send an event only if this worker has not been cancelled. Checking cancel
/// immediately before every send (including after network calls) plus the
/// generation envelope makes it impossible for a detached stale worker to
/// deliver TranscriptLoaded/LivePromptAccepted/AssistantDone to the UI.
fn emit(
    tx: &rsfusion::mpsc::Sender<SourceMessage>,
    cancel: &AtomicBool,
    generation: u64,
    event: SourceEvent,
) -> bool {
    if cancel.load(Ordering::SeqCst) {
        return false;
    }
    tx.send(SourceMessage { generation, event }).is_ok()
}

const INITIAL_STREAM_CHUNKS: &[&str] = &[
    "\n\nEverything here works offline — run with ",
    "`--live`",
    " (or set ",
    "`OPENCODE_SERVER_URL`",
    ") to connect to an OpenCode server.",
];

/// Pick demo vs live mode from CLI flags and environment.
///
/// Like the OpenCode CLI/Desktop, a normal launch tries the local background
/// server first (reusing `service.json` or starting `opencode serve --service`).
/// A server URL in `OPENCODE_SERVER_URL` is used as-is without starting a local
/// service, and `--demo` forces the offline fixtures.
pub fn resolve_source_mode() -> SourceMode {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--demo") {
        return SourceMode::Demo;
    }
    let env_url = std::env::var("OPENCODE_SERVER_URL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    if let Some(base) = env_url {
        return SourceMode::Live { base };
    }
    if let Some(base) = args.iter().enumerate().find_map(|(index, arg)| {
        if arg == "--server" {
            args.get(index + 1)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        } else {
            arg.strip_prefix("--server=")
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        }
    }) {
        return SourceMode::Live { base };
    }
    let base = opencode_kit::local_service::read_local_service()
        .map(|service| service.base)
        .unwrap_or_else(|| opencode_kit::client::DEFAULT_SERVER.to_owned());
    SourceMode::LiveLocal { base }
}

/// Percent-encode an OpenCode session id as a single URL path segment.
/// Rejects empty ids, `.`/`..` and absurdly long ids.
pub fn encode_path_segment(segment: &str) -> Option<String> {
    if segment.is_empty() || segment == "." || segment == ".." || segment.len() > 512 {
        return None;
    }
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    Some(out)
}

/// Live worker handle: owns the command channel and the worker thread.
///
/// Dropping it signals `Shutdown`, closes the channel, and joins with a bounded
/// wait so app shutdown/restart can never hang indefinitely on a worker stuck
/// in a network call.
pub struct SourceHandle {
    cmd_tx: Option<std::sync::mpsc::Sender<SourceCommand>>,
    join: Option<std::thread::JoinHandle<()>>,
    cancel: Arc<AtomicBool>,
    generation: u64,
}

impl SourceHandle {
    pub fn send(&self, command: SourceCommand) -> Result<(), SourceCommand> {
        match &self.cmd_tx {
            Some(tx) => tx.send(command).map_err(|err| err.0),
            None => Err(command),
        }
    }

    /// A handle backed only by a channel, for tests that inspect commands.
    pub fn detached_for_test(tx: std::sync::mpsc::Sender<SourceCommand>) -> Self {
        Self {
            cmd_tx: Some(tx),
            join: None,
            cancel: Arc::new(AtomicBool::new(false)),
            generation: next_source_generation(),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn is_finished(&self) -> bool {
        self.join.as_ref().is_none_or(|join| join.is_finished())
    }

    fn signal_stop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(SourceCommand::Shutdown);
        }
    }

    fn join_bounded(&mut self) {
        let Some(join) = self.join.take() else {
            return;
        };
        let deadline = Instant::now() + SHUTDOWN_JOIN_WAIT;
        while !join.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(3));
        }
        if join.is_finished() {
            let _ = join.join();
        }
        // If still blocked in a bounded network call, detach instead of
        // hanging the UI shutdown path.
    }

    pub fn shutdown(mut self) {
        self.signal_stop();
        self.join_bounded();
    }
}

impl Drop for SourceHandle {
    fn drop(&mut self) {
        self.signal_stop();
        self.join_bounded();
    }
}

/// Spawn the data-source worker. Returns a handle owning the command channel
/// and worker thread.
pub fn spawn_source(
    mode: SourceMode,
    tx: rsfusion::mpsc::Sender<SourceMessage>,
) -> Option<SourceHandle> {
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let generation = next_source_generation();
    let worker_cancel = Arc::clone(&cancel);
    let worker_tx = tx.clone();
    let manages_local_server = matches!(mode, SourceMode::LiveLocal { .. });
    let spawn = std::thread::Builder::new()
        .name("opencode-source".into())
        .spawn(move || match mode {
            SourceMode::Demo => run_demo(cmd_rx, worker_tx, worker_cancel, generation),
            SourceMode::Live { base } => {
                run_live(cmd_rx, worker_tx, base, false, worker_cancel, generation)
            }
            SourceMode::LiveLocal { base } => {
                run_live(cmd_rx, worker_tx, base, true, worker_cancel, generation)
            }
        });
    match spawn {
        Ok(join) => Some(SourceHandle {
            cmd_tx: Some(cmd_tx),
            join: Some(join),
            cancel,
            generation,
        }),
        Err(err) => {
            let message = format!("Could not start data-source thread: {err}");
            let event = if manages_local_server {
                SourceEvent::FallbackToDemo { reason: message }
            } else {
                SourceEvent::Error {
                    token: None,
                    context: "Worker".into(),
                    message,
                    fatal: true,
                }
            };
            let _ = tx.send(SourceMessage { generation, event });
            None
        }
    }
}

pub fn parse_fixture(bytes: &[u8]) -> Result<Vec<Message>, String> {
    parse_wire_page(bytes)
        .map(|page| page.messages)
        .map_err(|err| format!("fixture parse failed: {err}"))
}

/// Build the deterministic demo workspace. Public so tests can parse and
/// inspect the fixtures without starting a worker thread.
pub fn demo_sessions() -> Result<Vec<SessionSeed>, String> {
    let now = now_ms();
    let conversation = parse_fixture(DEMO_CONVERSATION)?;
    let rich = parse_fixture(DEMO_RICH_CONVERSATION)?;
    let palette = parse_fixture(DEMO_PALETTE)?;
    let research = parse_fixture(DEMO_RESEARCH)?;
    let conversation_snapshots = snapshot_messages(&conversation);
    let rich_snapshots = snapshot_messages(&rich);
    let palette_snapshots = snapshot_messages(&palette);
    let research_snapshots = snapshot_messages(&research);

    Ok(vec![
        SessionSeed {
            // Default selected demo transcript: the clean mock final sequence
            // only (notice, user card, read_file row, streaming Demo reply),
            // so bottom-follow starts without a sliced preceding message.
            id: DEMO_SESSION_ID.into(),
            title: "Refactor transcript layout".into(),
            project: "opencode-native".into(),
            directory: "~/projects/opencode-native".into(),
            model: "Claude Sonnet 4.5".into(),
            updated_label: "now".into(),
            updated_ms: now,
            messages: conversation,
            loaded: true,
            live: false,
            snapshots: Some(conversation_snapshots),
        },
        SessionSeed {
            id: "ses_demo_palette".into(),
            title: "Palette & contrast notes".into(),
            project: "opencode-native".into(),
            directory: "~/projects/opencode-native".into(),
            model: "GPT-5 Mini".into(),
            updated_label: "12m".into(),
            updated_ms: now - 12 * 60_000,
            messages: palette,
            loaded: true,
            live: false,
            snapshots: Some(palette_snapshots),
        },
        SessionSeed {
            // Preserves the richer fixture history (compaction, attachment,
            // reasoning, edit/bash tools + diff, shell note, error/retry).
            id: DEMO_RICH_SESSION_ID.into(),
            title: "Rich transcript fixtures".into(),
            project: "opencode-native".into(),
            directory: "~/projects/opencode-native".into(),
            model: "Claude Sonnet 4.5".into(),
            updated_label: "28m".into(),
            updated_ms: now - 28 * 60_000,
            messages: rich,
            loaded: true,
            live: false,
            snapshots: Some(rich_snapshots),
        },
        SessionSeed {
            id: "ses_demo_research".into(),
            title: "Live mode investigation".into(),
            project: "opencode-rune".into(),
            directory: "~/projects/opencode-rune".into(),
            model: "GPT-5 Mini".into(),
            updated_label: "1h".into(),
            updated_ms: now - 60 * 60_000,
            messages: research,
            loaded: true,
            live: false,
            snapshots: Some(research_snapshots),
        },
    ])
}

struct DemoStream {
    token: u64,
    session_id: String,
    message_id: String,
    chunks: Vec<String>,
    next: usize,
    next_at: Instant,
}

impl DemoStream {
    fn new(
        token: u64,
        session_id: String,
        message_id: String,
        chunks: Vec<String>,
        delay: Duration,
    ) -> Self {
        Self {
            token,
            session_id,
            message_id,
            chunks,
            next: 0,
            next_at: Instant::now() + delay,
        }
    }

    fn initial() -> Self {
        Self::new(
            0,
            DEMO_SESSION_ID.into(),
            DEMO_STREAM_MESSAGE_ID.into(),
            INITIAL_STREAM_CHUNKS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            Duration::from_millis(650),
        )
    }
}

fn demo_reply_chunks(prompt: &str) -> Vec<String> {
    let line = prompt
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim();
    let mut chars = line.chars();
    let mut preview: String = chars.by_ref().take(120).collect();
    if chars.next().is_some() {
        let trimmed = preview.trim_end().len();
        preview.truncate(trimmed);
        preview.push('…');
    }
    vec![
        format!("### Demo reply\n\nI received your message:\n\n> {preview}\n\n"),
        "This response is streamed from a background worker thread and delivered through RSFusion's `mpsc` wake channel. Try folding reasoning, expanding the tool card, dragging to select text, or pressing `Ctrl/Cmd+C` to copy the selection.\n\n".to_string(),
        "```rust\nfn reply() -> &'static str {\n    \"streamed from the local demo source\"\n}\n```\n\n".to_string(),
        "Everything here works offline — run with `--live` (or set `OPENCODE_SERVER_URL`) to connect to an OpenCode server.".to_string(),
    ]
}

fn emit_demo_initial(
    tx: &rsfusion::mpsc::Sender<SourceMessage>,
    cancel: &AtomicBool,
    generation: u64,
) -> bool {
    match demo_sessions() {
        Ok(sessions) => emit(
            tx,
            cancel,
            generation,
            SourceEvent::Initial {
                mode: SourceMode::Demo,
                sessions,
                projects: Vec::new(),
                status:
                    "Demo workspace loaded — fixtures parsed on the worker thread with opencode-kit"
                        .into(),
            },
        ),
        Err(err) => emit(
            tx,
            cancel,
            generation,
            SourceEvent::Error {
                token: None,
                context: "Demo fixture".into(),
                message: err,
                fatal: true,
            },
        ),
    }
}

fn run_demo(
    cmd_rx: Receiver<SourceCommand>,
    tx: rsfusion::mpsc::Sender<SourceMessage>,
    cancel: Arc<AtomicBool>,
    generation: u64,
) {
    if cancel.load(Ordering::SeqCst) || !emit_demo_initial(&tx, &cancel, generation) {
        return;
    }
    let mut active: Option<DemoStream> = Some(DemoStream::initial());

    loop {
        if cancel.load(Ordering::SeqCst) {
            return;
        }
        let now = Instant::now();
        if let Some(stream) = active.as_mut()
            && now >= stream.next_at
        {
            if stream.next < stream.chunks.len() {
                let chunk = stream.chunks[stream.next].clone();
                let ev = SourceEvent::AssistantDelta {
                    token: stream.token,
                    session_id: stream.session_id.clone(),
                    message_id: stream.message_id.clone(),
                    kind: DeltaKind::Text,
                    chunk,
                };
                if !emit(&tx, &cancel, generation, ev) {
                    return;
                }
                stream.next += 1;
                stream.next_at = now + Duration::from_millis(180);
            } else {
                let done = active.take().expect("active stream");
                let ev = SourceEvent::AssistantDone {
                    token: done.token,
                    session_id: done.session_id,
                    message_id: Some(done.message_id),
                    cancelled: false,
                    error: None,
                };
                if !emit(&tx, &cancel, generation, ev) {
                    return;
                }
            }
        }

        let wait = match &active {
            Some(stream) => {
                let due = stream.next_at.saturating_duration_since(Instant::now());
                due.min(WORKER_TICK_MAX).max(Duration::from_millis(5))
            }
            None => WORKER_TICK_MAX,
        };
        match cmd_rx.recv_timeout(wait) {
            Ok(SourceCommand::SendPrompt {
                token,
                session_id,
                assistant_id,
                text,
                ..
            }) => {
                // Never replace an active demo stream silently: terminate it
                // first with its own token so the UI can reject late events.
                if let Some(previous) = active.take()
                    && !emit(
                        &tx,
                        &cancel,
                        generation,
                        SourceEvent::AssistantDone {
                            token: previous.token,
                            session_id: previous.session_id,
                            message_id: Some(previous.message_id),
                            cancelled: true,
                            error: None,
                        },
                    )
                {
                    return;
                }
                let message_id = assistant_id.unwrap_or_else(|| "msg_demo_reply".into());
                let chunks = demo_reply_chunks(&text);
                active = Some(DemoStream::new(
                    token,
                    session_id,
                    message_id,
                    chunks,
                    Duration::from_millis(260),
                ));
                let _ = emit(
                    &tx,
                    &cancel,
                    generation,
                    SourceEvent::Status {
                        token: Some(token),
                        message: "Demo reply streaming…".into(),
                    },
                );
            }
            Ok(SourceCommand::Cancel { token, session_id }) => {
                let matches_active = active
                    .as_ref()
                    .is_some_and(|stream| stream.session_id == session_id && stream.token == token);
                if matches_active {
                    if let Some(stream) = active.take() {
                        let _ = emit(
                            &tx,
                            &cancel,
                            generation,
                            SourceEvent::AssistantDone {
                                token: stream.token,
                                session_id: stream.session_id,
                                message_id: Some(stream.message_id),
                                cancelled: true,
                                error: None,
                            },
                        );
                    }
                } else {
                    // A stale cancel for an old token must not disturb a newer
                    // stream; acknowledge only the requested token.
                    let _ = emit(
                        &tx,
                        &cancel,
                        generation,
                        SourceEvent::AssistantDone {
                            token,
                            session_id,
                            message_id: None,
                            cancelled: true,
                            error: None,
                        },
                    );
                }
            }
            Ok(SourceCommand::Refresh { .. }) => {
                if let Some(previous) = active.take()
                    && !emit(
                        &tx,
                        &cancel,
                        generation,
                        SourceEvent::AssistantDone {
                            token: previous.token,
                            session_id: previous.session_id,
                            message_id: Some(previous.message_id),
                            cancelled: true,
                            error: None,
                        },
                    )
                {
                    return;
                }
                active = Some(DemoStream::initial());
                if !emit_demo_initial(&tx, &cancel, generation) {
                    return;
                }
            }
            Ok(SourceCommand::LoadSession { session_id }) => {
                let _ = emit(
                    &tx,
                    &cancel,
                    generation,
                    SourceEvent::Status {
                        token: None,
                        message: format!("Session {session_id} is already loaded (demo)"),
                    },
                );
            }
            Ok(SourceCommand::CreateSession { .. }) | Ok(SourceCommand::CreateProject { .. }) => {
                // Demo creates sessions/projects locally on the UI thread.
            }
            Ok(SourceCommand::DeleteSession { session_id }) => {
                // Demo deletion is local; still stop a matching demo stream if
                // one was requested through the worker.
                if active.as_ref().is_some_and(|s| s.session_id == session_id) {
                    active = None;
                }
            }
            Ok(SourceCommand::Shutdown) => return,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

// ── Live source ───────────────────────────────────────────────────────────

struct LivePoll {
    token: u64,
    session_id: String,
    /// Explicit user prompt id used as the anchor for assistant replies. `None`
    /// only when no id could be recorded, in which case the last user message
    /// is used as the fallback anchor.
    after_message_id: Option<String>,
    started: Instant,
    next_at: Instant,
    last_sig: Option<u64>,
    reply_message_id: Option<String>,
    /// Consecutive polls where the latest assistant step looked finished but
    /// the server's active-session state could not be read. Used as a bounded
    /// fallback grace period instead of ending the poll immediately.
    unknown_finish_polls: u8,
}

fn project_name(directory: &str) -> String {
    project_name_from_directory(directory)
}

fn project_seeds_from_server(projects: &[opencode_kit::model::Project]) -> Vec<ProjectSeed> {
    let mut out: Vec<ProjectSeed> = Vec::new();
    for project in projects {
        let directory = normalize_project_directory(&project.directory);
        if directory.is_empty() {
            continue;
        }
        let name = if project.name.trim().is_empty() {
            project_name(&directory)
        } else {
            project.name.trim().to_string()
        };
        if out
            .iter()
            .any(|seed| seed.name == name && seed.directory == directory)
        {
            continue;
        }
        out.push(ProjectSeed { name, directory });
    }
    out
}

/// Project listing uses the same bounded timeout policy as the session list
/// instead of Server::projects' default write/read deadline.
fn list_live_projects(server: &Server) -> Vec<ProjectSeed> {
    server
        .get_within("/api/project", LIVE_LIST_TIMEOUT)
        .map(|value| {
            let projects = opencode_kit::model::parse_projects(&value);
            project_seeds_from_server(&projects)
        })
        .unwrap_or_default()
}

fn live_session_seed_from_info(
    info: &opencode_kit::model::SessionInfo,
    requested_project: &str,
    requested_directory: &str,
    now: i64,
) -> SessionSeed {
    let directory = if info.directory.as_str().is_empty() {
        requested_directory.to_string()
    } else {
        info.directory.as_str().to_string()
    };
    let project = if requested_project.trim().is_empty() {
        project_name(&directory)
    } else {
        requested_project.to_string()
    };
    let title = if info.title.trim().is_empty() {
        "New session".to_string()
    } else {
        info.title.to_string()
    };
    SessionSeed {
        id: info.id.as_str().to_string(),
        title,
        project,
        directory,
        model: info
            .model
            .as_deref()
            .map(|m| m.display())
            .unwrap_or_else(|| "Default model".into()),
        updated_label: "now".into(),
        updated_ms: now,
        messages: Vec::new(),
        loaded: true,
        live: true,
        snapshots: None,
    }
}

fn wire_error_text(err: &WireError) -> String {
    if let Some(message) = err.message() {
        message.to_owned()
    } else {
        err.to_string()
    }
}

fn list_live_sessions(server: &Server) -> Result<Vec<SessionSeed>, WireError> {
    let value = server.get_within(
        "/api/session?parentID=null&archived=false&order=desc&limit=500",
        LIVE_LIST_TIMEOUT,
    )?;
    let now = now_ms();
    let infos = parse_sessions(&value);
    Ok(infos
        .into_iter()
        .filter(|info| !info.id.as_str().is_empty())
        .map(|info| {
            let updated = info.active_ms();
            let directory = info.directory.as_str().to_owned();
            SessionSeed {
                id: info.id.as_str().to_owned(),
                title: if info.title.trim().is_empty() {
                    "Untitled session".into()
                } else {
                    info.title.to_string()
                },
                project: project_name(&directory),
                directory,
                model: info
                    .model
                    .as_deref()
                    .map(|m| m.display())
                    .unwrap_or_else(|| "Default model".into()),
                updated_label: relative_time_label(updated, now),
                updated_ms: updated,
                messages: Vec::new(),
                loaded: false,
                live: true,
                snapshots: None,
            }
        })
        .collect())
}

/// Fetch a session's latest message page with **inline** attachment bytes.
///
/// `get_within` deliberately does not attach the experimental media-URI
/// capability header, so servers return inline bytes that our local
/// `RgbaImage` decoder can render without a second fetch.
fn load_live_messages(server: &Server, session_id: &str) -> Result<Vec<Message>, String> {
    let segment =
        encode_path_segment(session_id).ok_or_else(|| "Invalid session id.".to_string())?;
    let path = format!("/api/session/{segment}/message?limit=120&order=desc");
    let value = server
        .get_within(&path, LIVE_READ_TIMEOUT)
        .map_err(|err| wire_error_text(&err))?;
    let page = if value.is_array() {
        serde_json::json!({ "data": value })
    } else {
        value
    };
    Ok(parse_messages(&page))
}

fn server_from_local_service(service: &opencode_kit::local_service::LocalService) -> Server {
    let server = Server::new(&service.base);
    match service.password.as_deref().filter(|p| !p.is_empty()) {
        Some(password) => server.with_password(password),
        None => server,
    }
}

fn is_opencode_server(server: &Server) -> bool {
    server
        .get_within("/api/info", LOCAL_PROBE_TIMEOUT)
        .ok()
        .and_then(|value| opencode_kit::servers::probe::ServerInfo::from_json(&value))
        .is_some()
}

fn healthy_registered_server() -> Option<Server> {
    let service = opencode_kit::local_service::read_local_service()?;
    let server = server_from_local_service(&service);
    is_opencode_server(&server).then_some(server)
}

fn cli_binary_name() -> &'static str {
    if cfg!(windows) {
        "opencode.exe"
    } else {
        "opencode"
    }
}

fn cli_binary_names() -> &'static [&'static str] {
    if cfg!(windows) {
        &["opencode.exe", "opencode.cmd", "opencode.bat"]
    } else {
        &["opencode"]
    }
}

fn home_directory() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
}

fn search_opencode_cli_in(
    path_var: Option<&std::ffi::OsStr>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(path_var) = path_var {
        for dir in std::env::split_paths(path_var) {
            for name in cli_binary_names() {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    let mut candidates = Vec::new();
    if let Some(home) = home {
        candidates.push(home.join(".opencode").join("bin").join(cli_binary_name()));
        candidates.push(home.join(".bun").join("bin").join(cli_binary_name()));
        candidates.push(home.join(".local").join("bin").join(cli_binary_name()));
    }
    #[cfg(target_os = "macos")]
    {
        candidates.push(PathBuf::from("/opt/homebrew/bin/opencode"));
        candidates.push(PathBuf::from("/usr/local/bin/opencode"));
    }
    #[cfg(target_os = "linux")]
    {
        candidates.push(PathBuf::from("/usr/local/bin/opencode"));
        candidates.push(PathBuf::from("/usr/bin/opencode"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn find_opencode_cli() -> Result<PathBuf, String> {
    if let Some(explicit) = std::env::var_os("OPENCODE_BIN").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Ok(path);
        }
        return Err(format!(
            "OPENCODE_BIN points to {}, which is not a file.",
            path.display()
        ));
    }
    let path_var = std::env::var_os("PATH");
    let home = home_directory();
    search_opencode_cli_in(path_var.as_deref(), home.as_deref()).ok_or_else(|| {
        "OpenCode CLI (`opencode`) was not found on PATH or in standard install locations."
            .to_string()
    })
}

fn opencode_command(cli: &Path) -> Command {
    #[cfg(windows)]
    {
        let lower = cli.to_string_lossy().to_ascii_lowercase();
        if lower.ends_with(".cmd") || lower.ends_with(".bat") {
            let mut command = Command::new("cmd.exe");
            command.arg("/c").arg(cli);
            return command;
        }
    }
    Command::new(cli)
}

fn spawn_local_opencode_service(cli: &Path) -> Result<Child, String> {
    let mut command = opencode_command(cli);
    command.arg("serve").arg("--service");
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
        .spawn()
        .map_err(|err| format!("Could not start `{} serve --service`: {err}", cli.display()))
}

fn reap_service_child(mut child: Child) {
    let _ = std::thread::Builder::new()
        .name("opencode-service".into())
        .spawn(move || {
            let _ = child.wait();
        });
}

fn wait_for_local_service(mut child: Child, cancel: &AtomicBool) -> Result<Server, String> {
    let deadline = Instant::now() + LOCAL_START_TIMEOUT;
    loop {
        if cancel.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("OpenCode server startup was cancelled.".into());
        }
        if let Some(server) = healthy_registered_server() {
            reap_service_child(child);
            return Ok(server);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if let Some(server) = healthy_registered_server() {
                    return Ok(server);
                }
                return Err(format!(
                    "`opencode serve --service` exited before the server became ready ({status})."
                ));
            }
            Ok(None) => {}
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "Could not check the OpenCode server process: {err}"
                ));
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "Timed out after {}s waiting for the local OpenCode server to start.",
                LOCAL_START_TIMEOUT.as_secs()
            ));
        }
        std::thread::sleep(LOCAL_START_POLL);
    }
}

/// Reuse a healthy registered/plain local OpenCode server, or start the shared
/// `opencode serve --service` daemon when none is running.
fn ensure_local_server(
    base_hint: &str,
    tx: &rsfusion::mpsc::Sender<SourceMessage>,
    generation: u64,
    cancel: &AtomicBool,
) -> Result<Server, String> {
    if let Some(server) = healthy_registered_server() {
        return Ok(server);
    }
    if cancel.load(Ordering::SeqCst) {
        return Err("OpenCode server startup was cancelled.".into());
    }
    let default = Server::new(opencode_kit::client::DEFAULT_SERVER);
    if is_opencode_server(&default) {
        return Ok(default);
    }
    if base_hint.trim_end_matches('/') != default.base.trim_end_matches('/') {
        let hinted = Server::new(base_hint);
        if is_opencode_server(&hinted) {
            return Ok(hinted);
        }
    }
    if cancel.load(Ordering::SeqCst) {
        return Err("OpenCode server startup was cancelled.".into());
    }
    if !emit(
        tx,
        cancel,
        generation,
        SourceEvent::Loading {
            label: "Starting local OpenCode server…".into(),
        },
    ) {
        return Err("OpenCode server startup was cancelled.".into());
    }
    let cli = find_opencode_cli()?;
    let child = spawn_local_opencode_service(&cli)?;
    wait_for_local_service(child, cancel)
}

#[derive(Clone, Copy)]
enum ConnectFailure {
    FallbackDemo,
    Fatal,
}

fn emit_connect_failure(
    tx: &rsfusion::mpsc::Sender<SourceMessage>,
    cancel: &AtomicBool,
    generation: u64,
    failure: ConnectFailure,
    message: String,
) {
    let event = match failure {
        ConnectFailure::FallbackDemo => SourceEvent::FallbackToDemo { reason: message },
        ConnectFailure::Fatal => SourceEvent::Error {
            token: None,
            context: "Connect".into(),
            message,
            fatal: true,
        },
    };
    let _ = emit(tx, cancel, generation, event);
}

fn connect_live(
    server: Server,
    tx: &rsfusion::mpsc::Sender<SourceMessage>,
    generation: u64,
    selected: Option<&str>,
    cancel: &AtomicBool,
    failure: ConnectFailure,
) -> Option<Server> {
    let base = server.base.clone();
    let shown = redacted_origin(&base);
    if cancel.load(Ordering::SeqCst) {
        return None;
    }
    if !emit(
        tx,
        cancel,
        generation,
        SourceEvent::Loading {
            label: format!("Connecting to {shown}…"),
        },
    ) {
        return None;
    }
    if cancel.load(Ordering::SeqCst) {
        return None;
    }
    let reachable = server.reachable();
    if cancel.load(Ordering::SeqCst) {
        return None;
    }
    if !reachable {
        emit_connect_failure(
            tx,
            cancel,
            generation,
            failure,
            format!("No OpenCode server is listening at {shown}."),
        );
        return None;
    }
    if cancel.load(Ordering::SeqCst) {
        return None;
    }
    let listed = list_live_sessions(&server);
    if cancel.load(Ordering::SeqCst) {
        return None;
    }
    let mut sessions = match listed {
        Ok(sessions) => sessions,
        Err(err) => {
            emit_connect_failure(
                tx,
                cancel,
                generation,
                failure,
                format!(
                    "{shown} did not answer as an OpenCode server: {}",
                    wire_error_text(&err)
                ),
            );
            return None;
        }
    };
    let load_id = selected
        .filter(|id| sessions.iter().any(|s| s.id == *id))
        .map(str::to_owned)
        .or_else(|| sessions.first().map(|s| s.id.clone()));
    let projects = list_live_projects(&server);
    if cancel.load(Ordering::SeqCst) {
        return None;
    }
    let mut load_error = None;
    if let Some(id) = load_id {
        if cancel.load(Ordering::SeqCst) {
            return None;
        }
        let loaded = load_live_messages(&server, &id);
        if cancel.load(Ordering::SeqCst) {
            return None;
        }
        match loaded {
            Ok(messages) => {
                let snapshots = snapshot_messages(&messages);
                if let Some(seed) = sessions.iter_mut().find(|s| s.id == id) {
                    seed.messages = messages;
                    seed.snapshots = Some(snapshots);
                    seed.loaded = true;
                }
            }
            Err(err) => load_error = Some(err),
        }
    }
    if cancel.load(Ordering::SeqCst) {
        return None;
    }
    let status = if sessions.is_empty() {
        "Connected — no sessions found on this server".to_string()
    } else if let Some(err) = load_error {
        format!("Connected — loaded session list, message read failed: {err}")
    } else {
        format!(
            "Connected to {shown} — {} session(s) listed",
            sessions.len()
        )
    };
    if !emit(
        tx,
        cancel,
        generation,
        SourceEvent::Initial {
            mode: SourceMode::Live {
                base: redacted_origin(&base),
            },
            sessions,
            projects,
            status,
        },
    ) {
        return None;
    }
    Some(server)
}

/// How many extra polls to wait when the latest assistant step already looks
/// finished but `/api/session/active` could not tell us whether the turn is
/// still running.
const UNKNOWN_FINISH_GRACE_POLLS: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionActivity {
    Running,
    Idle,
    Unknown,
}

/// Whether `session_id` still has a running execution on the server.
///
/// One OpenCode turn can contain several assistant messages (steps): a
/// tool-calling step's message receives `time.completed` before the next step
/// and its assistant message exist. Only the session's active state tells us
/// whether the whole turn has finished.
fn session_activity(server: &Server, session_id: &str) -> SessionActivity {
    let Ok(value) = server.get_within("/api/session/active", LIVE_READ_TIMEOUT) else {
        return SessionActivity::Unknown;
    };
    let Some(active) = value.get("data").and_then(serde_json::Value::as_object) else {
        return SessionActivity::Unknown;
    };
    if active.contains_key(session_id) {
        SessionActivity::Running
    } else {
        SessionActivity::Idle
    }
}

/// Poll one in-flight prompt; returns true when the poll should end.
fn poll_live_once(
    server: &Server,
    active: &mut LivePoll,
    tx: &rsfusion::mpsc::Sender<SourceMessage>,
    cancel: &AtomicBool,
    generation: u64,
) -> bool {
    let session_id = active.session_id.clone();
    if cancel.load(Ordering::SeqCst) {
        return true;
    }
    if active.started.elapsed() >= LIVE_POLL_TIMEOUT {
        let reply_id = active.reply_message_id.clone();
        let _ = emit(
            tx,
            cancel,
            generation,
            SourceEvent::AssistantDone {
                token: active.token,
                session_id,
                message_id: reply_id,
                cancelled: false,
                error: Some("Timed out waiting for the server to finish.".into()),
            },
        );
        return true;
    }
    let after = active.after_message_id.clone();
    let loaded = load_live_messages(server, &session_id);
    if cancel.load(Ordering::SeqCst) {
        return true;
    }
    match loaded {
        Ok(messages) => {
            // Digest work happens here on the worker, once per changed page,
            // and is handed to the UI as a receive-time snapshot.
            let snapshots = snapshot_messages(&messages);
            let sig = snapshots_transcript_signature(&messages, &snapshots);
            if active.last_sig != Some(sig) {
                active.last_sig = Some(sig);
                if !emit(
                    tx,
                    cancel,
                    generation,
                    SourceEvent::TranscriptLoaded {
                        token: Some(active.token),
                        session_id: session_id.clone(),
                        messages: messages.clone(),
                        snapshots: Some(snapshots),
                        status: "Streaming from server…".into(),
                    },
                ) {
                    return true;
                }
            }
            // An explicit prompt id that has not appeared in the page yet means
            // the page is still behind: keep waiting rather than anchoring to an
            // older user turn. Only fall back when no id was recorded at all.
            let after_id = match after {
                Some(id) => Some(id),
                None => last_user_message_id(&messages),
            };
            if let Some((assistant_id, finished, error)) =
                assistant_reply_state(&messages, after_id.as_deref())
            {
                active.reply_message_id = Some(assistant_id.clone());
                if finished {
                    let activity = session_activity(server, &session_id);
                    if cancel.load(Ordering::SeqCst) {
                        return true;
                    }
                    let done = match activity {
                        SessionActivity::Running => {
                            // The step finished, but the turn is still running
                            // and may open another assistant message next.
                            active.unknown_finish_polls = 0;
                            false
                        }
                        SessionActivity::Idle => {
                            active.unknown_finish_polls = 0;
                            true
                        }
                        SessionActivity::Unknown => {
                            if active.unknown_finish_polls < UNKNOWN_FINISH_GRACE_POLLS {
                                active.unknown_finish_polls += 1;
                                false
                            } else {
                                active.unknown_finish_polls = 0;
                                true
                            }
                        }
                    };
                    if done {
                        let _ = emit(
                            tx,
                            cancel,
                            generation,
                            SourceEvent::AssistantDone {
                                token: active.token,
                                session_id,
                                message_id: Some(assistant_id),
                                cancelled: false,
                                error,
                            },
                        );
                        return true;
                    }
                } else {
                    active.unknown_finish_polls = 0;
                }
            }
            if active.started.elapsed() >= LIVE_POLL_TIMEOUT {
                let reply_id = active.reply_message_id.clone();
                let _ = emit(
                    tx,
                    cancel,
                    generation,
                    SourceEvent::AssistantDone {
                        token: active.token,
                        session_id,
                        message_id: reply_id,
                        cancelled: false,
                        error: Some("Timed out waiting for the server to finish.".into()),
                    },
                );
                return true;
            }
            active.next_at = Instant::now() + LIVE_POLL_INTERVAL;
            false
        }
        Err(err) => {
            let _ = emit(
                tx,
                cancel,
                generation,
                SourceEvent::Error {
                    token: Some(active.token),
                    context: "Refresh session".into(),
                    message: err,
                    fatal: false,
                },
            );
            if active.started.elapsed() >= LIVE_POLL_TIMEOUT {
                let reply_id = active.reply_message_id.clone();
                let _ = emit(
                    tx,
                    cancel,
                    generation,
                    SourceEvent::AssistantDone {
                        token: active.token,
                        session_id,
                        message_id: reply_id,
                        cancelled: false,
                        error: Some(
                            "Timed out waiting for the server (last refresh failed).".into(),
                        ),
                    },
                );
                return true;
            }
            active.next_at = Instant::now() + Duration::from_secs(1);
            false
        }
    }
}

struct SettledRefresh {
    token: u64,
    session_id: String,
    at: Instant,
}

/// Terminate an in-flight live poll before starting a new prompt or
/// reconnecting. Emits a deferred cancelled AssistantDone for the previous
/// session so the UI/generation lifecycle is never silently overwritten.
fn terminate_live_poll(
    server: Option<&Server>,
    poll: &mut Option<LivePoll>,
    settled_refresh: &mut Option<SettledRefresh>,
    tx: &rsfusion::mpsc::Sender<SourceMessage>,
    cancel: &AtomicBool,
    generation: u64,
) -> bool {
    let Some(previous) = poll.take() else {
        return true;
    };
    if settled_refresh
        .as_ref()
        .is_some_and(|refresh| refresh.session_id == previous.session_id)
    {
        *settled_refresh = None;
    }
    if let Some(srv) = server
        && let Some(segment) = encode_path_segment(&previous.session_id)
    {
        let _ = srv.stop(&segment);
    }
    emit(
        tx,
        cancel,
        generation,
        SourceEvent::AssistantDone {
            token: previous.token,
            session_id: previous.session_id,
            message_id: previous.reply_message_id,
            cancelled: true,
            error: None,
        },
    )
}

fn run_live(
    cmd_rx: Receiver<SourceCommand>,
    tx: rsfusion::mpsc::Sender<SourceMessage>,
    mut base: String,
    manage_local: bool,
    cancel: Arc<AtomicBool>,
    generation: u64,
) {
    let initial = if manage_local {
        match ensure_local_server(&base, &tx, generation, &cancel) {
            Ok(server) => {
                base.clone_from(&server.base);
                connect_live(
                    server,
                    &tx,
                    generation,
                    None,
                    &cancel,
                    ConnectFailure::FallbackDemo,
                )
            }
            Err(reason) => {
                let _ = emit(
                    &tx,
                    &cancel,
                    generation,
                    SourceEvent::FallbackToDemo { reason },
                );
                None
            }
        }
    } else {
        connect_live(
            Server::new(&base),
            &tx,
            generation,
            None,
            &cancel,
            ConnectFailure::FallbackDemo,
        )
    };
    let Some(initial) = initial else {
        return;
    };
    let mut server: Option<Server> = Some(initial);
    let mut poll: Option<LivePoll> = None;
    let mut settled_refresh: Option<SettledRefresh> = None;

    loop {
        if cancel.load(Ordering::SeqCst) {
            return;
        }
        if let (Some(srv), Some(active)) = (server.as_ref(), poll.as_mut())
            && Instant::now() >= active.next_at
            && poll_live_once(srv, active, &tx, &cancel, generation)
        {
            poll = None;
        }
        if cancel.load(Ordering::SeqCst) {
            return;
        }
        if settled_refresh
            .as_ref()
            .is_some_and(|refresh| Instant::now() >= refresh.at)
        {
            let refresh = settled_refresh.take().expect("due settled refresh");
            if let Some(srv) = server.as_ref() {
                let loaded = load_live_messages(srv, &refresh.session_id);
                if cancel.load(Ordering::SeqCst) {
                    return;
                }
                match loaded {
                    Ok(messages) => {
                        let snapshots = snapshot_messages(&messages);
                        if !emit(
                            &tx,
                            &cancel,
                            generation,
                            SourceEvent::TranscriptLoaded {
                                token: Some(refresh.token),
                                session_id: refresh.session_id,
                                messages,
                                snapshots: Some(snapshots),
                                status: "Stopped — session refreshed".into(),
                            },
                        ) {
                            return;
                        }
                    }
                    Err(message) => {
                        let _ = emit(
                            &tx,
                            &cancel,
                            generation,
                            SourceEvent::Error {
                                token: Some(refresh.token),
                                context: "Refresh session".into(),
                                message,
                                fatal: false,
                            },
                        );
                    }
                }
            }
        }

        let now = Instant::now();
        let mut next_deadline: Option<Instant> = None;
        if let Some(active) = &poll {
            next_deadline =
                Some(next_deadline.map_or(active.next_at, |d: Instant| d.min(active.next_at)));
        }
        if let Some(refresh) = &settled_refresh {
            next_deadline = Some(next_deadline.map_or(refresh.at, |d: Instant| d.min(refresh.at)));
        }
        let wait = next_deadline
            .map(|deadline| deadline.saturating_duration_since(now))
            .unwrap_or(WORKER_TICK_MAX)
            .min(WORKER_TICK_MAX)
            .max(Duration::from_millis(5));

        match cmd_rx.recv_timeout(wait) {
            Ok(SourceCommand::LoadSession { session_id }) => {
                let Some(srv) = server.as_ref() else {
                    let _ = emit(
                        &tx,
                        &cancel,
                        generation,
                        SourceEvent::LoadFailed {
                            session_id,
                            message: "Not connected — press Retry to reconnect.".into(),
                        },
                    );
                    continue;
                };
                if encode_path_segment(&session_id).is_none() {
                    let _ = emit(
                        &tx,
                        &cancel,
                        generation,
                        SourceEvent::LoadFailed {
                            session_id,
                            message: "Invalid session id.".into(),
                        },
                    );
                    continue;
                }
                let loaded = load_live_messages(srv, &session_id);
                if cancel.load(Ordering::SeqCst) {
                    return;
                }
                match loaded {
                    Ok(messages) => {
                        let count = messages.len();
                        let snapshots = snapshot_messages(&messages);
                        if !emit(
                            &tx,
                            &cancel,
                            generation,
                            SourceEvent::TranscriptLoaded {
                                token: None,
                                session_id,
                                messages,
                                snapshots: Some(snapshots),
                                status: format!("Loaded {count} messages"),
                            },
                        ) {
                            return;
                        }
                    }
                    Err(message) => {
                        let _ = emit(
                            &tx,
                            &cancel,
                            generation,
                            SourceEvent::LoadFailed {
                                session_id,
                                message,
                            },
                        );
                    }
                }
            }
            Ok(SourceCommand::SendPrompt {
                token,
                session_id,
                user_id,
                assistant_id,
                text,
            }) => {
                let Some(srv) = server.as_ref() else {
                    let _ = emit(
                        &tx,
                        &cancel,
                        generation,
                        SourceEvent::AssistantDone {
                            token,
                            session_id,
                            message_id: assistant_id,
                            cancelled: false,
                            error: Some("Not connected to an OpenCode server.".into()),
                        },
                    );
                    continue;
                };
                let Some(segment) = encode_path_segment(&session_id) else {
                    let _ = emit(
                        &tx,
                        &cancel,
                        generation,
                        SourceEvent::AssistantDone {
                            token,
                            session_id,
                            message_id: assistant_id,
                            cancelled: false,
                            error: Some("Invalid session id.".into()),
                        },
                    );
                    continue;
                };
                let prompt = Prompt {
                    id: Some(user_id.clone()),
                    text,
                    ..Default::default()
                };
                // Never overwrite an active poll silently: stop it and emit a
                // cancelled AssistantDone before starting the new prompt.
                if !terminate_live_poll(
                    Some(srv),
                    &mut poll,
                    &mut settled_refresh,
                    &tx,
                    &cancel,
                    generation,
                ) {
                    return;
                }
                settled_refresh = None;
                let sent = srv.send(&segment, &prompt);
                if cancel.load(Ordering::SeqCst) {
                    return;
                }
                match sent {
                    Ok(returned_id) => {
                        let echo_id = returned_id
                            .filter(|id| !id.is_empty())
                            .unwrap_or_else(|| user_id.clone());
                        if !emit(
                            &tx,
                            &cancel,
                            generation,
                            SourceEvent::LivePromptAccepted {
                                token,
                                session_id: session_id.clone(),
                                message_id: Some(echo_id.clone()),
                            },
                        ) {
                            return;
                        }
                        poll = Some(LivePoll {
                            token,
                            session_id,
                            after_message_id: Some(echo_id),
                            started: Instant::now(),
                            next_at: Instant::now() + Duration::from_millis(250),
                            last_sig: None,
                            reply_message_id: None,
                            unknown_finish_polls: 0,
                        });
                    }
                    Err(err) => {
                        let _ = emit(
                            &tx,
                            &cancel,
                            generation,
                            SourceEvent::AssistantDone {
                                token,
                                session_id,
                                message_id: assistant_id,
                                cancelled: false,
                                error: Some(wire_error_text(&err)),
                            },
                        );
                    }
                }
            }
            Ok(SourceCommand::Cancel { token, session_id }) => {
                let Some(srv) = server.as_ref() else {
                    let _ = emit(
                        &tx,
                        &cancel,
                        generation,
                        SourceEvent::CancelFailed {
                            token,
                            session_id,
                            message: "Not connected — cannot stop the session.".into(),
                        },
                    );
                    continue;
                };
                let Some(segment) = encode_path_segment(&session_id) else {
                    let _ = emit(
                        &tx,
                        &cancel,
                        generation,
                        SourceEvent::CancelFailed {
                            token,
                            session_id,
                            message: "Invalid session id.".into(),
                        },
                    );
                    continue;
                };
                if poll
                    .as_ref()
                    .is_some_and(|p| p.session_id == session_id && p.token != token)
                {
                    // Stale cancel for an old token must not stop a newer poll
                    // in the same session; acknowledge only the requested token.
                    let _ = emit(
                        &tx,
                        &cancel,
                        generation,
                        SourceEvent::AssistantDone {
                            token,
                            session_id,
                            message_id: None,
                            cancelled: true,
                            error: None,
                        },
                    );
                    continue;
                }
                let stopped = srv.stop(&segment);
                if cancel.load(Ordering::SeqCst) {
                    return;
                }
                match stopped {
                    Ok(Some(true)) => {
                        let active_matches = poll
                            .as_ref()
                            .is_some_and(|p| p.session_id == session_id && p.token == token);
                        let reply_id = if active_matches {
                            poll.as_ref().and_then(|p| p.reply_message_id.clone())
                        } else {
                            None
                        };
                        if active_matches {
                            poll = None;
                        }
                        if !emit(
                            &tx,
                            &cancel,
                            generation,
                            SourceEvent::AssistantDone {
                                token,
                                session_id: session_id.clone(),
                                message_id: reply_id,
                                cancelled: true,
                                error: None,
                            },
                        ) {
                            return;
                        }
                        // Do not race an immediate stale refresh: schedule a
                        // settled read after the server has finalized the stop.
                        settled_refresh = Some(SettledRefresh {
                            token,
                            session_id,
                            at: Instant::now() + SETTLED_REFRESH_DELAY,
                        });
                    }
                    Ok(other) => {
                        // `interrupted: false` or a missing flag means the
                        // server did not confirm cancellation. Keep the poll/
                        // generation alive and surface a retryable failure.
                        let message = if other == Some(false) {
                            "Server did not interrupt the session (interrupted=false).".into()
                        } else {
                            "Server did not confirm interruption (missing interrupted flag).".into()
                        };
                        let _ = emit(
                            &tx,
                            &cancel,
                            generation,
                            SourceEvent::CancelFailed {
                                token,
                                session_id,
                                message,
                            },
                        );
                    }
                    Err(err) => {
                        let _ = emit(
                            &tx,
                            &cancel,
                            generation,
                            SourceEvent::CancelFailed {
                                token,
                                session_id,
                                message: wire_error_text(&err),
                            },
                        );
                    }
                }
            }
            Ok(SourceCommand::Refresh { selected }) => {
                if !terminate_live_poll(
                    server.as_ref(),
                    &mut poll,
                    &mut settled_refresh,
                    &tx,
                    &cancel,
                    generation,
                ) {
                    return;
                }
                settled_refresh = None;
                if manage_local {
                    match ensure_local_server(&base, &tx, generation, &cancel) {
                        Ok(next) => {
                            base.clone_from(&next.base);
                            server = connect_live(
                                next,
                                &tx,
                                generation,
                                selected.as_deref(),
                                &cancel,
                                ConnectFailure::Fatal,
                            );
                        }
                        Err(reason) => {
                            emit_connect_failure(
                                &tx,
                                &cancel,
                                generation,
                                ConnectFailure::Fatal,
                                reason,
                            );
                            server = None;
                        }
                    }
                } else {
                    server = connect_live(
                        Server::new(&base),
                        &tx,
                        generation,
                        selected.as_deref(),
                        &cancel,
                        ConnectFailure::Fatal,
                    );
                }
            }
            Ok(SourceCommand::CreateSession { project, directory }) => {
                let Some(srv) = server.as_ref() else {
                    let _ = emit(
                        &tx,
                        &cancel,
                        generation,
                        SourceEvent::SessionCreateFailed {
                            message: "Not connected — cannot create a session.".into(),
                        },
                    );
                    continue;
                };
                let created = srv.create_session(&directory);
                if cancel.load(Ordering::SeqCst) {
                    return;
                }
                match created {
                    Ok(info) => {
                        let seed =
                            live_session_seed_from_info(&info, &project, &directory, now_ms());
                        let status = format!("Created session in {}", seed.project);
                        if !emit(
                            &tx,
                            &cancel,
                            generation,
                            SourceEvent::SessionCreated {
                                session: seed,
                                status,
                            },
                        ) {
                            return;
                        }
                    }
                    Err(err) => {
                        let _ = emit(
                            &tx,
                            &cancel,
                            generation,
                            SourceEvent::SessionCreateFailed {
                                message: wire_error_text(&err),
                            },
                        );
                    }
                }
            }
            Ok(SourceCommand::DeleteSession { session_id }) => {
                let Some(srv) = server.as_ref() else {
                    let _ = emit(
                        &tx,
                        &cancel,
                        generation,
                        SourceEvent::SessionDeleteFailed {
                            session_id,
                            message: "Not connected — cannot delete the session.".into(),
                        },
                    );
                    continue;
                };
                let Some(segment) = encode_path_segment(&session_id) else {
                    let _ = emit(
                        &tx,
                        &cancel,
                        generation,
                        SourceEvent::SessionDeleteFailed {
                            session_id,
                            message: "Invalid session id.".into(),
                        },
                    );
                    continue;
                };
                let deleted = srv.delete_session(&segment);
                if cancel.load(Ordering::SeqCst) {
                    return;
                }
                match deleted {
                    Ok(()) => {
                        if poll
                            .as_ref()
                            .is_some_and(|active| active.session_id == session_id)
                        {
                            poll = None;
                        }
                        if settled_refresh
                            .as_ref()
                            .is_some_and(|refresh| refresh.session_id == session_id)
                        {
                            settled_refresh = None;
                        }
                        if !emit(
                            &tx,
                            &cancel,
                            generation,
                            SourceEvent::SessionDeleted {
                                session_id,
                                status: "Session deleted".into(),
                            },
                        ) {
                            return;
                        }
                    }
                    Err(err) => {
                        let _ = emit(
                            &tx,
                            &cancel,
                            generation,
                            SourceEvent::SessionDeleteFailed {
                                session_id,
                                message: wire_error_text(&err),
                            },
                        );
                    }
                }
            }
            Ok(SourceCommand::CreateProject { name, directory }) => {
                let Some(srv) = server.as_ref() else {
                    let _ = emit(
                        &tx,
                        &cancel,
                        generation,
                        SourceEvent::ProjectCreateFailed {
                            message: "Not connected — cannot create a project.".into(),
                        },
                    );
                    continue;
                };
                let opened = srv.open_project(&directory);
                if cancel.load(Ordering::SeqCst) {
                    return;
                }
                match opened {
                    Ok((location, server_projects)) => {
                        let mut projects = project_seeds_from_server(&server_projects);
                        let resolved_directory = [
                            location.canonical.as_str(),
                            location.project_directory.as_str(),
                            location.directory.as_str(),
                            directory.as_str(),
                        ]
                        .into_iter()
                        .map(normalize_project_directory)
                        .find(|candidate| !candidate.is_empty())
                        .unwrap_or_default();
                        let resolved_basename = project_name_from_directory(&resolved_directory);
                        let resolved_name =
                            if resolved_basename == "Workspace" && !name.trim().is_empty() {
                                name.trim().to_string()
                            } else {
                                resolved_basename
                            };
                        let fallback = ProjectSeed {
                            name: resolved_name,
                            directory: resolved_directory.clone(),
                        };
                        let resolved_keys = [
                            normalize_project_directory(&location.directory),
                            normalize_project_directory(&location.canonical),
                            normalize_project_directory(&location.project_directory),
                            normalize_project_directory(&resolved_directory),
                        ]
                        .into_iter()
                        .filter(|key| !key.is_empty())
                        .collect::<Vec<_>>();
                        let project = server_projects
                            .iter()
                            .find(|project| {
                                !location.project_id.is_empty() && project.id == location.project_id
                            })
                            .or_else(|| {
                                server_projects.iter().find(|project| {
                                    let dir = normalize_project_directory(&project.directory);
                                    !dir.is_empty() && resolved_keys.contains(&dir)
                                })
                            })
                            .and_then(|project| {
                                project_seeds_from_server(std::slice::from_ref(project))
                                    .into_iter()
                                    .next()
                            })
                            .or_else(|| {
                                projects
                                    .iter()
                                    .find(|project| {
                                        let dir = normalize_project_directory(&project.directory);
                                        !dir.is_empty() && resolved_keys.contains(&dir)
                                    })
                                    .cloned()
                            })
                            .unwrap_or(fallback);
                        if !projects.iter().any(|candidate| {
                            normalize_project_directory(&candidate.directory)
                                == normalize_project_directory(&project.directory)
                        }) {
                            projects.push(project.clone());
                        }
                        let sessions = list_live_sessions(srv).ok();
                        if cancel.load(Ordering::SeqCst) {
                            return;
                        }
                        let status = format!("Project ready: {}", project.name);
                        if !emit(
                            &tx,
                            &cancel,
                            generation,
                            SourceEvent::ProjectCreated {
                                project,
                                projects,
                                sessions,
                                status,
                            },
                        ) {
                            return;
                        }
                    }
                    Err(err) => {
                        let _ = emit(
                            &tx,
                            &cancel,
                            generation,
                            SourceEvent::ProjectCreateFailed {
                                message: wire_error_text(&err),
                            },
                        );
                    }
                }
            }
            Ok(SourceCommand::Shutdown) => return,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{SourceEvent, redacted_origin};
    use opencode_kit::model::{Message, Part, ToolStatus};

    #[test]
    fn default_demo_session_is_clean_mock_sequence() {
        let sessions = demo_sessions().expect("demo fixtures should parse");
        assert_eq!(sessions.len(), 4);
        let primary = &sessions[0];
        assert_eq!(primary.id, DEMO_SESSION_ID);
        let messages = &primary.messages;
        // The default transcript is exactly the clean mock sequence, so
        // bottom-follow never shows a sliced preceding card.
        let ids: Vec<&str> = messages.iter().map(|m| m.id()).collect();
        assert_eq!(
            ids,
            vec![
                "msg_demo_ready",
                "msg_demo_user3",
                "msg_demo_tool",
                DEMO_STREAM_MESSAGE_ID,
            ]
        );
        assert!(
            !messages
                .iter()
                .any(|m| matches!(m, Message::Assistant(a) if a.has_error()))
        );
        assert!(!messages.iter().any(|m| matches!(m, Message::Compaction(_))));
        assert!(messages.iter().any(|m| matches!(
            m,
            Message::Notice(n) if matches!(&n.kind, opencode_kit::model::NoticeKind::Text(t) if t == "Everything is ready for review.")
        )));
        assert!(primary
            .messages
            .iter()
            .any(|m| matches!(m, Message::User { id, text } if id == "msg_demo_user3" && text.as_cow() == "Test test")));
        let tool_only = primary
            .messages
            .iter()
            .find(|m| m.id() == "msg_demo_tool")
            .expect("standalone read_file tool message");
        assert!(matches!(
            tool_only,
            Message::Assistant(a) if a.parts.iter().any(|p| matches!(
                p,
                Part::Tool(t) if t.name.as_str() == "read_file" && t.status == ToolStatus::Completed
            ))
        ));
        let streaming = messages
            .iter()
            .find_map(|m| match m {
                Message::Assistant(a) if a.id == DEMO_STREAM_MESSAGE_ID => Some(a),
                _ => None,
            })
            .expect("streaming fixture");
        assert!(streaming.completed.is_none());
        let stream_text = streaming
            .parts
            .iter()
            .find_map(|p| match p {
                Part::Text { text } => Some(text.as_cow().into_owned()),
                _ => None,
            })
            .expect("streaming text fixture");
        assert!(stream_text.contains("### Demo reply"));
        assert!(stream_text.contains("`Ctrl/Cmd+C`"));
        assert!(stream_text.contains("fn reply() -> &'static str"));
    }

    #[test]
    fn rich_demo_session_preserves_all_fixture_message_kinds() {
        let sessions = demo_sessions().expect("demo fixtures should parse");
        let rich_session = sessions
            .iter()
            .find(|s| s.id == DEMO_RICH_SESSION_ID)
            .expect("rich fixture session reachable from sidebar");
        assert_eq!(rich_session.title, "Rich transcript fixtures");
        let messages = &rich_session.messages;
        assert!(messages.iter().any(|m| matches!(m, Message::User { .. })));
        assert!(messages.iter().any(|m| matches!(m, Message::Compaction(_))));
        assert!(messages.iter().any(|m| matches!(m, Message::Notice(_))));
        assert!(messages.iter().any(|m| matches!(m, Message::Note { .. })));
        assert!(
            messages
                .iter()
                .any(|m| matches!(m, Message::Assistant(a) if a.has_error()))
        );
        let assistant = messages
            .iter()
            .find_map(|m| match m {
                Message::Assistant(a) if a.id == "msg_demo_assistant1" => Some(a),
                _ => None,
            })
            .expect("rich assistant fixture");
        assert!(
            assistant
                .parts
                .iter()
                .any(|p| matches!(p, Part::Text { .. }))
        );
        assert!(
            assistant
                .parts
                .iter()
                .any(|p| matches!(p, Part::Reasoning { .. }))
        );
        let tools: Vec<_> = assistant
            .parts
            .iter()
            .filter_map(|p| match p {
                Part::Tool(t) => Some(t),
                _ => None,
            })
            .collect();
        assert!(tools.iter().any(|t| t.status == ToolStatus::Completed));
        assert!(tools.iter().any(|t| {
            t.payload
                .output(&t.status)
                .map(|o| o.contains("@@") && o.contains("+ "))
                .unwrap_or(false)
        }));
        assert!(!assistant.changed().is_empty());
        let files = opencode_kit::model::user_files("msg_demo_user1");
        assert_eq!(files.len(), 1);
        let decoded = crate::image::decode_attachment(&files[0]).expect("fixture PNG decodes");
        assert_eq!((decoded.width, decoded.height), (240, 130));
    }

    #[test]
    fn initial_stream_chunks_grow_the_fixture_message() {
        let mut doc = crate::state::SessionDoc::from_messages(
            DEMO_SESSION_ID,
            demo_sessions().unwrap().remove(0).messages,
        );
        let text_len = |doc: &crate::state::SessionDoc| -> usize {
            doc.messages()
                .iter()
                .find_map(|m| match m {
                    Message::Assistant(a) if a.id == DEMO_STREAM_MESSAGE_ID => Some(
                        a.parts
                            .iter()
                            .filter_map(|p| match p {
                                Part::Text { text } => Some(text.len()),
                                _ => None,
                            })
                            .sum::<usize>(),
                    ),
                    _ => None,
                })
                .unwrap()
        };
        let before = text_len(&doc);
        for chunk in INITIAL_STREAM_CHUNKS {
            assert!(doc.append_delta(DEMO_STREAM_MESSAGE_ID, DeltaKind::Text, chunk));
        }
        assert!(text_len(&doc) > before + 100);
    }

    #[test]
    fn session_ids_are_encoded_as_single_safe_segments() {
        assert_eq!(
            encode_path_segment("ses_abc-123").as_deref(),
            Some("ses_abc-123")
        );
        assert_eq!(
            encode_path_segment("ses/../x?token=1&y=2").as_deref(),
            Some("ses%2F..%2Fx%3Ftoken%3D1%26y%3D2")
        );
        assert!(encode_path_segment("").is_none());
        assert!(encode_path_segment(".").is_none());
        assert!(encode_path_segment("..").is_none());
        let encoded = encode_path_segment("a/b").unwrap();
        assert!(!encoded.contains('/'));
    }

    #[test]
    fn redacted_origin_hides_userinfo_path_and_query() {
        assert_eq!(
            redacted_origin("https://user:secret@example.com:8443/api/v1?token=supersecret#frag"),
            "https://example.com:8443"
        );
        assert_eq!(
            redacted_origin("http://127.0.0.1:4096/?password=pw"),
            "http://127.0.0.1:4096"
        );
        assert_eq!(redacted_origin("http://[::1]:4096/x"), "http://[::1]:4096");
        let mode = SourceMode::Live {
            base: "http://alice:pw@example.com/path?token=secret".into(),
        };
        let label = mode.label();
        assert!(!label.contains("alice"));
        assert!(!label.contains("pw"));
        assert!(!label.contains("secret"));
        assert!(label.contains("example.com"));
    }

    #[test]
    fn live_worker_emits_demo_fallback_when_server_is_unreachable() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let (tx, rx) = rsfusion::mpsc::channel::<SourceMessage>();
        let handle = spawn_source(
            SourceMode::Live {
                base: format!("http://{addr}"),
            },
            tx,
        )
        .expect("live worker");
        let fallback = loop {
            let message = wait_message(&rx, Duration::from_secs(3)).expect("fallback event");
            if let SourceEvent::FallbackToDemo { reason } = message.event {
                break reason;
            }
        };
        assert!(fallback.contains("No OpenCode server is listening"));
        drop(handle);
    }

    #[test]
    fn search_opencode_cli_finds_path_and_home_candidates() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "opencode-native-cli-search-{}-{unique}",
            std::process::id()
        ));
        let path_bin = root.join("path-bin");
        let home_bin = root.join("home").join(".opencode").join("bin");
        std::fs::create_dir_all(&path_bin).unwrap();
        std::fs::create_dir_all(&home_bin).unwrap();
        let path_cli = path_bin.join(cli_binary_name());
        let home_cli = home_bin.join(cli_binary_name());
        std::fs::write(&path_cli, b"#!/bin/sh\n").unwrap();
        std::fs::write(&home_cli, b"#!/bin/sh\n").unwrap();

        let from_path =
            search_opencode_cli_in(Some(path_bin.as_os_str()), Some(&root.join("empty-home")));
        assert_eq!(from_path.as_deref(), Some(path_cli.as_path()));
        let from_home = search_opencode_cli_in(None, Some(&root.join("home")));
        assert_eq!(from_home.as_deref(), Some(home_cli.as_path()));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn poll_timeout_is_checked_before_and_after_network_failures() {
        let (tx, rx) = rsfusion::mpsc::channel::<SourceMessage>();
        let cancel = AtomicBool::new(false);
        let mut active = LivePoll {
            token: 1,
            session_id: "ses_timeout".into(),
            after_message_id: None,
            started: Instant::now() - LIVE_POLL_TIMEOUT - Duration::from_secs(1),
            next_at: Instant::now(),
            last_sig: None,
            reply_message_id: None,
            unknown_finish_polls: 0,
        };
        let server = Server::anonymous("http://127.0.0.1:9");
        let ended = poll_live_once(&server, &mut active, &tx, &cancel, 7);
        assert!(ended);
        match rx.try_recv().map(|m| m.event) {
            Ok(SourceEvent::AssistantDone {
                session_id,
                cancelled,
                error: Some(message),
                ..
            }) => {
                assert_eq!(session_id, "ses_timeout");
                assert!(!cancelled);
                assert!(message.to_lowercase().contains("timed out"));
            }
            other => panic!("expected timeout AssistantDone, got {other:?}"),
        }

        // Even an immediately failing load path ends a timed-out poll.
        let (tx2, rx2) = rsfusion::mpsc::channel::<SourceMessage>();
        let mut active2 = LivePoll {
            token: 2,
            session_id: "ses_timeout".into(),
            after_message_id: None,
            started: Instant::now() - Duration::from_secs(130),
            next_at: Instant::now(),
            last_sig: None,
            reply_message_id: None,
            unknown_finish_polls: 0,
        };
        assert!(poll_live_once(&server, &mut active2, &tx2, &cancel, 7));
        assert!(matches!(
            rx2.try_recv().map(|m| m.event),
            Ok(SourceEvent::AssistantDone { error: Some(_), .. })
        ));
    }

    #[test]
    fn dropping_source_handle_stops_demo_worker_within_short_bound() {
        let (tx, rx) = rsfusion::mpsc::channel::<SourceMessage>();
        let handle = spawn_source(SourceMode::Demo, tx).expect("worker");
        let started = Instant::now();
        let mut got_initial = false;
        while started.elapsed() < Duration::from_secs(2) {
            match rx.try_recv() {
                Ok(message) if matches!(message.event, SourceEvent::Initial { .. }) => {
                    got_initial = true;
                    break;
                }
                Ok(_) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        assert!(got_initial);
        let drop_start = Instant::now();
        drop(handle);
        assert!(
            drop_start.elapsed() < Duration::from_millis(200),
            "drop blocked for {:?}",
            drop_start.elapsed()
        );
    }

    fn wait_message(
        rx: &rsfusion::mpsc::Receiver<SourceMessage>,
        timeout: Duration,
    ) -> Option<SourceMessage> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(message) = rx.try_recv() {
                return Some(message);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    struct MockServer {
        base: String,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl MockServer {
        fn start(handler: impl Fn(&str) -> (u16, String, Duration) + Send + 'static) -> Self {
            use std::io::{Read, Write};
            use std::net::TcpListener;
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let thread_stop = Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                while !thread_stop.load(Ordering::SeqCst) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(3));
                        continue;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        continue;
                    }
                    let request = String::from_utf8_lossy(&buf[..n]).to_string();
                    let (status, body, delay) = handler(&request);
                    if !delay.is_zero() {
                        std::thread::sleep(delay);
                    }
                    let reason = if status == 200 { "OK" } else { "Error" };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                }
            });
            Self {
                base: format!("http://{addr}"),
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn mock_route(req: &str) -> (u16, String, Duration) {
        let first = req.lines().next().unwrap_or("");
        if first.starts_with("GET /api/session?") {
            (
                200,
                r#"{"data":[{"id":"ses_mock","title":"Mock","location":{"directory":"/tmp/mock"},"time":{"created":1,"updated":2},"model":{"id":"mock-model","providerID":"p"}}]}"#.into(),
                Duration::ZERO,
            )
        } else if first.contains("/message?") {
            (200, r#"{"data":[]}"#.into(), Duration::ZERO)
        } else if first.starts_with("POST /api/session/ses_mock/interrupt") {
            (200, r#"{"interrupted":false}"#.into(), Duration::ZERO)
        } else {
            (200, "{}".into(), Duration::ZERO)
        }
    }

    #[test]
    fn slow_detached_worker_cannot_emit_events_after_cancel() {
        let server = MockServer::start(|req| {
            let mut out = mock_route(req);
            if req
                .lines()
                .next()
                .unwrap_or("")
                .starts_with("GET /api/session?")
            {
                out.2 = Duration::from_millis(250);
            }
            out
        });
        let (tx, rx) = rsfusion::mpsc::channel::<SourceMessage>();
        let handle = spawn_source(
            SourceMode::Live {
                base: server.base.clone(),
            },
            tx,
        )
        .expect("live worker");
        // Wait for the pre-network Loading event, then let the list request start.
        let loading = wait_message(&rx, Duration::from_secs(2)).expect("loading");
        assert!(matches!(loading.event, SourceEvent::Loading { .. }));
        std::thread::sleep(Duration::from_millis(30));
        let drop_start = Instant::now();
        drop(handle);
        assert!(
            drop_start.elapsed() < Duration::from_millis(200),
            "drop blocked for {:?}",
            drop_start.elapsed()
        );
        // Wait past the slow network response; the detached worker must not
        // deliver Initial/TranscriptLoaded/etc.
        std::thread::sleep(Duration::from_millis(330));
        assert!(
            rx.try_recv().is_err(),
            "detached cancelled worker emitted an event"
        );
    }

    #[test]
    fn mock_interrupted_false_is_reported_as_cancel_failure() {
        let server = MockServer::start(mock_route);
        let (tx, rx) = rsfusion::mpsc::channel::<SourceMessage>();
        let handle = spawn_source(
            SourceMode::Live {
                base: server.base.clone(),
            },
            tx,
        )
        .expect("live worker");
        // Wait for Initial.
        let initial = loop {
            let msg = wait_message(&rx, Duration::from_secs(3)).expect("initial event");
            if matches!(msg.event, SourceEvent::Initial { .. }) {
                break msg;
            }
        };
        if let SourceEvent::Initial { sessions, .. } = &initial.event {
            assert!(sessions[0].snapshots.is_some());
        }
        assert_eq!(initial.generation, handle.generation());
        handle
            .send(SourceCommand::Cancel {
                token: 1,
                session_id: "ses_mock".into(),
            })
            .unwrap();
        let failure = loop {
            let msg = wait_message(&rx, Duration::from_secs(3)).expect("cancel response");
            if let SourceEvent::CancelFailed { message, .. } = msg.event {
                break message;
            }
            if matches!(
                msg.event,
                SourceEvent::AssistantDone {
                    cancelled: true,
                    ..
                }
            ) {
                panic!("interrupted:false must not report successful cancellation");
            }
        };
        assert!(
            failure.contains("interrupted=false"),
            "unexpected cancel failure: {failure}"
        );
        drop(handle);
    }

    fn base64(bytes: &[u8]) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = *chunk.get(1).unwrap_or(&0) as u32;
            let b2 = *chunk.get(2).unwrap_or(&0) as u32;
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(T[((n >> 18) & 63) as usize] as char);
            out.push(T[((n >> 12) & 63) as usize] as char);
            out.push(if chunk.len() > 1 {
                T[((n >> 6) & 63) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                T[(n & 63) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    fn tiny_png() -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, 1, 1);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&[10, 20, 30, 255]).unwrap();
        }
        out
    }

    #[test]
    fn live_message_read_requests_inline_bytes_without_media_capability_and_renders_image() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (req_tx, req_rx) = std::sync::mpsc::channel::<String>();
        let png_b64 = base64(&tiny_png());
        let body = format!(
            "{{\"data\":[{{\"id\":\"u_live_img\",\"type\":\"user\",\"time\":{{\"created\":1}},\"text\":\"look\",\"files\":[{{\"type\":\"file\",\"mime\":\"image/png\",\"name\":\"tiny.png\",\"data\":\"{}\"}}]}}]}}",
            png_b64
        );
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = vec![0u8; 8192];
            let n = stream.read(&mut buf).unwrap();
            req_tx
                .send(String::from_utf8_lossy(&buf[..n]).to_string())
                .unwrap();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });
        let server = Server::anonymous(&format!("http://{addr}"));
        let messages = load_live_messages(&server, "ses/../x?y=1").expect("live page loads");
        let request = req_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        handle.join().unwrap();
        let first = request.lines().next().unwrap();
        assert!(
            first.starts_with("GET /api/session/ses%2F..%2Fx%3Fy%3D1/message?"),
            "request line was {first}"
        );
        let lower = request.to_ascii_lowercase();
        assert!(!lower.contains("x-opencode-capabilities"));
        assert!(!lower.contains("experimental-media-uri"));
        assert_eq!(messages.len(), 1);
        let files = opencode_kit::model::user_files("u_live_img");
        assert_eq!(files.len(), 1);
        let decoded =
            crate::image::decode_attachment_cached(&files[0]).expect("inline live image decodes");
        assert_eq!((decoded.width, decoded.height), (1, 1));
    }

    #[test]
    fn successful_cancel_defers_settled_refresh_after_interrupted_true() {
        let server = MockServer::start(|req| {
            let first = req.lines().next().unwrap_or("");
            if first.starts_with("POST /api/session/ses_mock/interrupt") {
                (200, r#"{"interrupted":true}"#.into(), Duration::ZERO)
            } else {
                mock_route(req)
            }
        });
        let (tx, rx) = rsfusion::mpsc::channel::<SourceMessage>();
        let handle = spawn_source(
            SourceMode::Live {
                base: server.base.clone(),
            },
            tx,
        )
        .expect("live worker");
        loop {
            let msg = wait_message(&rx, Duration::from_secs(3)).expect("initial");
            if matches!(msg.event, SourceEvent::Initial { .. }) {
                break;
            }
        }
        handle
            .send(SourceCommand::Cancel {
                token: 1,
                session_id: "ses_mock".into(),
            })
            .unwrap();
        let done_at = loop {
            let msg = wait_message(&rx, Duration::from_secs(3)).expect("cancel done");
            if let SourceEvent::AssistantDone {
                cancelled: true, ..
            } = msg.event
            {
                break Instant::now();
            }
        };
        // No immediate stale refresh is issued alongside cancellation.
        assert!(
            wait_message(&rx, Duration::from_millis(120)).is_none(),
            "refresh raced the cancellation notice"
        );
        let refreshed = loop {
            let msg = wait_message(&rx, Duration::from_secs(2)).expect("settled refresh");
            if let SourceEvent::TranscriptLoaded { status, .. } = msg.event {
                break status;
            }
        };
        assert!(done_at.elapsed() >= Duration::from_millis(200));
        assert!(refreshed.contains("Stopped"));
        drop(handle);
    }

    #[test]
    fn live_worker_handles_create_delete_session_and_create_project_commands() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_writer = Arc::clone(&seen);
        let server = MockServer::start(move |req| {
            seen_writer.lock().unwrap().push(req.to_string());
            let first = req.lines().next().unwrap_or("");
            if first.starts_with("GET /api/session?") {
                (
                    200,
                    r#"{"data":[{"id":"ses_mock","title":"Mock","location":{"directory":"/tmp/mock"},"time":{"created":1,"updated":2},"model":{"id":"mock-model","providerID":"p"}}]}"#.into(),
                    Duration::ZERO,
                )
            } else if first.starts_with("GET /api/project") {
                (
                    200,
                    r#"{"data":[{"id":"proj_mock","name":"mock","worktree":"/tmp/mock","time":{"active":10}},{"id":"proj_new","name":"newproj","worktree":"/tmp/newproj","time":{"active":11}}]}"#.into(),
                    Duration::ZERO,
                )
            } else if first.starts_with("GET /api/location") {
                (
                    200,
                    r#"{"data":{"directory":"/tmp/newproj","project":{"id":"proj_new","directory":"/tmp/newproj","canonical":"/tmp/newproj"}}}"#.into(),
                    Duration::ZERO,
                )
            } else if first.starts_with("POST /api/session ") {
                (
                    200,
                    r#"{"data":{"id":"ses_created","title":"Fresh session","location":{"directory":"/tmp/mock"},"time":{"created":100,"updated":200},"model":{"id":"m","providerID":"p"}}}"#.into(),
                    Duration::ZERO,
                )
            } else if first.starts_with("DELETE /api/session/ses_created") {
                (200, "{}".into(), Duration::ZERO)
            } else if first.contains("/message?") {
                (200, r#"{"data":[]}"#.into(), Duration::ZERO)
            } else {
                (200, "{}".into(), Duration::ZERO)
            }
        });
        let (tx, rx) = rsfusion::mpsc::channel::<SourceMessage>();
        let handle = spawn_source(
            SourceMode::Live {
                base: server.base.clone(),
            },
            tx,
        )
        .expect("live worker");
        let initial = loop {
            let msg = wait_message(&rx, Duration::from_secs(3)).expect("initial");
            if let SourceEvent::Initial { projects, .. } = &msg.event {
                assert!(projects.iter().any(|p| p.directory == "/tmp/mock"));
                break msg;
            }
        };
        assert_eq!(initial.generation, handle.generation());

        handle
            .send(SourceCommand::CreateSession {
                project: "mock".into(),
                directory: "/tmp/mock".into(),
            })
            .unwrap();
        let created = loop {
            let msg = wait_message(&rx, Duration::from_secs(3)).expect("session created");
            if let SourceEvent::SessionCreated { session, status } = msg.event {
                break (session, status);
            }
        };
        assert_eq!(created.0.id, "ses_created");
        assert_eq!(created.0.title, "Fresh session");
        assert_eq!(created.0.project, "mock");
        assert_eq!(created.0.directory, "/tmp/mock");
        assert!(created.0.loaded && created.0.live);
        assert!(created.1.contains("Created session"));

        handle
            .send(SourceCommand::DeleteSession {
                session_id: "ses_created".into(),
            })
            .unwrap();
        let deleted = loop {
            let msg = wait_message(&rx, Duration::from_secs(3)).expect("session deleted");
            if let SourceEvent::SessionDeleted { session_id, status } = msg.event {
                break (session_id, status);
            }
        };
        assert_eq!(deleted.0, "ses_created");
        assert!(deleted.1.contains("deleted"));

        handle
            .send(SourceCommand::CreateProject {
                name: "newproj".into(),
                directory: "/tmp/newproj".into(),
            })
            .unwrap();
        let project_event = loop {
            let msg = wait_message(&rx, Duration::from_secs(3)).expect("project created");
            if let SourceEvent::ProjectCreated {
                project,
                projects,
                sessions,
                status,
            } = msg.event
            {
                break (project, projects, sessions, status);
            }
        };
        assert_eq!(project_event.0.name, "newproj");
        assert_eq!(project_event.0.directory, "/tmp/newproj");
        assert!(
            project_event
                .1
                .iter()
                .any(|p| p.name == "newproj" && p.directory == "/tmp/newproj")
        );
        assert!(
            project_event
                .2
                .as_ref()
                .is_some_and(|sessions| sessions.iter().any(|s| s.id == "ses_mock"))
        );
        assert!(project_event.3.contains("newproj"));

        let requests = seen.lock().unwrap().clone();
        assert!(
            requests
                .iter()
                .any(|req| { req.starts_with("POST /api/session ") && req.contains("/tmp/mock") })
        );
        assert!(
            requests
                .iter()
                .any(|req| req.starts_with("DELETE /api/session/ses_created"))
        );
        assert!(
            requests
                .iter()
                .any(|req| { req.starts_with("GET /api/location") && req.contains("newproj") })
        );
        drop(handle);
    }

    #[test]
    fn live_worker_reports_create_delete_and_project_failures() {
        let server = MockServer::start(|req| {
            let first = req.lines().next().unwrap_or("");
            if first.starts_with("GET /api/session?") {
                (
                    200,
                    r#"{"data":[{"id":"ses_mock","title":"Mock","location":{"directory":"/tmp/mock"},"time":{"created":1,"updated":2}}]}"#.into(),
                    Duration::ZERO,
                )
            } else if first.starts_with("GET /api/project") {
                (200, r#"{"data":[]}"#.into(), Duration::ZERO)
            } else if first.starts_with("POST /api/session ") {
                (500, r#"{"message":"create denied"}"#.into(), Duration::ZERO)
            } else if first.starts_with("DELETE /api/session/ses_mock") {
                (500, r#"{"message":"delete denied"}"#.into(), Duration::ZERO)
            } else if first.starts_with("GET /api/location") {
                (
                    500,
                    r#"{"message":"location denied"}"#.into(),
                    Duration::ZERO,
                )
            } else if first.contains("/message?") {
                (200, r#"{"data":[]}"#.into(), Duration::ZERO)
            } else {
                (200, "{}".into(), Duration::ZERO)
            }
        });
        let (tx, rx) = rsfusion::mpsc::channel::<SourceMessage>();
        let handle = spawn_source(
            SourceMode::Live {
                base: server.base.clone(),
            },
            tx,
        )
        .expect("live worker");
        loop {
            let msg = wait_message(&rx, Duration::from_secs(3)).expect("initial");
            if matches!(msg.event, SourceEvent::Initial { .. }) {
                break;
            }
        }
        handle
            .send(SourceCommand::CreateSession {
                project: "p".into(),
                directory: "/tmp/p".into(),
            })
            .unwrap();
        let create_err = loop {
            let msg = wait_message(&rx, Duration::from_secs(3)).expect("create failure");
            if let SourceEvent::SessionCreateFailed { message } = msg.event {
                break message;
            }
        };
        assert!(!create_err.is_empty());
        handle
            .send(SourceCommand::DeleteSession {
                session_id: "ses_mock".into(),
            })
            .unwrap();
        let delete_err = loop {
            let msg = wait_message(&rx, Duration::from_secs(3)).expect("delete failure");
            if let SourceEvent::SessionDeleteFailed { message, .. } = msg.event {
                break message;
            }
        };
        assert!(!delete_err.is_empty());
        handle
            .send(SourceCommand::CreateProject {
                name: "p".into(),
                directory: "/tmp/p".into(),
            })
            .unwrap();
        let project_err = loop {
            let msg = wait_message(&rx, Duration::from_secs(3)).expect("project failure");
            if let SourceEvent::ProjectCreateFailed { message } = msg.event {
                break message;
            }
        };
        assert!(!project_err.is_empty());
        drop(handle);
    }

    #[test]
    fn prompt_send_includes_prompt_id_and_acceptance_uses_returned_echo_id() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_writer = Arc::clone(&seen);
        let server = MockServer::start(move |req| {
            seen_writer.lock().unwrap().push(req.to_string());
            let first = req.lines().next().unwrap_or("");
            if first.starts_with("POST /api/session/ses_mock/prompt") {
                (
                    200,
                    r#"{"data":{"id":"msg_prompt_ascending"}}"#.into(),
                    Duration::ZERO,
                )
            } else {
                mock_route(req)
            }
        });
        let (tx, rx) = rsfusion::mpsc::channel::<SourceMessage>();
        let handle = spawn_source(
            SourceMode::Live {
                base: server.base.clone(),
            },
            tx,
        )
        .expect("live worker");
        loop {
            let msg = wait_message(&rx, Duration::from_secs(3)).expect("initial");
            if matches!(msg.event, SourceEvent::Initial { .. }) {
                break;
            }
        }
        handle
            .send(SourceCommand::SendPrompt {
                token: 1,
                session_id: "ses_mock".into(),
                user_id: "msg_prompt_ascending".into(),
                assistant_id: None,
                text: "hello".into(),
            })
            .unwrap();
        let echo_id = loop {
            let msg = wait_message(&rx, Duration::from_secs(3)).expect("accepted event");
            if let SourceEvent::LivePromptAccepted { message_id, .. } = msg.event {
                break message_id;
            }
        };
        assert_eq!(echo_id.as_deref(), Some("msg_prompt_ascending"));
        let prompt_body = seen
            .lock()
            .unwrap()
            .iter()
            .find(|req| req.starts_with("POST /api/session/ses_mock/prompt"))
            .cloned()
            .expect("prompt request");
        assert!(prompt_body.contains("\"id\":\"msg_prompt_ascending\""));
        drop(handle);
    }

    #[test]
    fn live_poll_waits_for_follow_up_assistant_step_before_finishing() {
        use std::sync::Mutex;

        struct State {
            prompt_sent: bool,
            page: u8,
            active_checks: usize,
        }
        let state = Arc::new(Mutex::new(State {
            prompt_sent: false,
            page: 0,
            active_checks: 0,
        }));
        let handler_state = Arc::clone(&state);
        let server = MockServer::start(move |req| {
            let first = req.lines().next().unwrap_or("");
            if first.starts_with("GET /api/session?") {
                return (
                    200,
                    r#"{"data":[{"id":"ses_mock","title":"Mock","location":{"directory":"/tmp/mock"},"time":{"created":1,"updated":2}}]}"#.into(),
                    Duration::ZERO,
                );
            }
            if first.starts_with("GET /api/session/active") {
                let mut st = handler_state.lock().unwrap();
                st.active_checks += 1;
                let body = if st.page == 1 {
                    r#"{"data":{"ses_mock":{"type":"running"}}}"#
                } else {
                    r#"{"data":{}}"#
                };
                return (200, body.into(), Duration::ZERO);
            }
            if first.starts_with("POST /api/session/ses_mock/prompt") {
                handler_state.lock().unwrap().prompt_sent = true;
                return (200, r#"{"data":{"id":"msg_user"}}"#.into(), Duration::ZERO);
            }
            if first.contains("/message?") {
                let mut st = handler_state.lock().unwrap();
                let body = if !st.prompt_sent {
                    r#"{"data":[]}"#
                } else if st.page == 0 {
                    st.page = 1;
                    // Tool-calling step completed, but the turn still has a
                    // follow-up assistant message coming.
                    r#"{"data":[{"id":"msg_user","type":"user","time":{"created":1},"text":"hello"},{"id":"msg_a1","type":"assistant","time":{"created":2,"completed":3},"content":[{"type":"text","text":"step one"}]}]}"#
                } else {
                    st.page = 2;
                    r#"{"data":[{"id":"msg_user","type":"user","time":{"created":1},"text":"hello"},{"id":"msg_a1","type":"assistant","time":{"created":2,"completed":3},"content":[{"type":"text","text":"step one"}]},{"id":"msg_a2","type":"assistant","time":{"created":4,"completed":5},"content":[{"type":"text","text":"step two"}]}]}"#
                };
                return (200, body.into(), Duration::ZERO);
            }
            (200, "{}".into(), Duration::ZERO)
        });
        let (tx, rx) = rsfusion::mpsc::channel::<SourceMessage>();
        let handle = spawn_source(
            SourceMode::Live {
                base: server.base.clone(),
            },
            tx,
        )
        .expect("live worker");
        loop {
            let msg = wait_message(&rx, Duration::from_secs(3)).expect("initial");
            if matches!(msg.event, SourceEvent::Initial { .. }) {
                break;
            }
        }
        handle
            .send(SourceCommand::SendPrompt {
                token: 1,
                session_id: "ses_mock".into(),
                user_id: "msg_user".into(),
                assistant_id: None,
                text: "hello".into(),
            })
            .unwrap();
        let mut saw_step_two = false;
        let done_id = loop {
            let msg = wait_message(&rx, Duration::from_secs(6)).expect("poll events");
            match msg.event {
                SourceEvent::TranscriptLoaded { messages, .. } => {
                    if messages.iter().any(|m| m.id() == "msg_a2") {
                        saw_step_two = true;
                    }
                }
                SourceEvent::AssistantDone {
                    message_id, error, ..
                } => {
                    assert!(error.is_none(), "unexpected error: {error:?}");
                    break message_id;
                }
                _ => {}
            }
        };
        assert!(
            saw_step_two,
            "follow-up assistant step was not delivered before AssistantDone"
        );
        assert_eq!(done_id.as_deref(), Some("msg_a2"));
        let st = state.lock().unwrap();
        assert_eq!(st.page, 2);
        assert!(
            st.active_checks >= 2,
            "poll should re-check active state after the first step finished"
        );
        drop(st);
        drop(handle);
    }

    #[test]
    fn demo_worker_terminates_replaced_streams_before_starting_new_prompt() {
        let (tx, rx) = rsfusion::mpsc::channel::<SourceMessage>();
        let handle = spawn_source(SourceMode::Demo, tx).expect("demo worker");
        loop {
            let msg = wait_message(&rx, Duration::from_secs(3)).expect("initial");
            if matches!(msg.event, SourceEvent::Initial { .. }) {
                break;
            }
        }
        handle
            .send(SourceCommand::SendPrompt {
                token: 1,
                session_id: "ses_a".into(),
                user_id: "u_a".into(),
                assistant_id: Some("asst_a".into()),
                text: "first".into(),
            })
            .unwrap();
        let initial_done = loop {
            let msg = wait_message(&rx, Duration::from_secs(3)).expect("initial termination");
            if let SourceEvent::AssistantDone {
                token,
                session_id,
                message_id,
                cancelled,
                ..
            } = msg.event
            {
                break (token, session_id, message_id, cancelled);
            }
        };
        assert_eq!(initial_done.0, 0);
        assert_eq!(initial_done.1, DEMO_SESSION_ID);
        assert_eq!(initial_done.2.as_deref(), Some(DEMO_STREAM_MESSAGE_ID));
        assert!(initial_done.3);

        // Replace the still-active first prompt without an explicit Cancel:
        // the worker must terminate A before starting B.
        handle
            .send(SourceCommand::SendPrompt {
                token: 2,
                session_id: "ses_b".into(),
                user_id: "u_b".into(),
                assistant_id: Some("asst_b".into()),
                text: "second".into(),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_a_cancelled = false;
        let mut saw_b_delta = false;
        while Instant::now() < deadline && !(saw_a_cancelled && saw_b_delta) {
            let Some(msg) = wait_message(&rx, Duration::from_millis(150)) else {
                continue;
            };
            match msg.event {
                SourceEvent::AssistantDone {
                    token,
                    session_id,
                    message_id,
                    cancelled: true,
                    ..
                } if session_id == "ses_a" => {
                    assert_eq!(token, 1);
                    assert_eq!(message_id.as_deref(), Some("asst_a"));
                    assert!(!saw_b_delta, "B must not start before A terminates");
                    saw_a_cancelled = true;
                }
                SourceEvent::AssistantDelta {
                    token,
                    session_id,
                    message_id,
                    ..
                } if session_id == "ses_b" => {
                    assert_eq!(token, 2);
                    assert_eq!(message_id, "asst_b");
                    saw_b_delta = true;
                }
                _ => {}
            }
        }
        assert!(saw_a_cancelled, "replaced demo stream was not terminated");
        assert!(saw_b_delta, "new demo prompt did not stream");
        drop(handle);
    }

    #[test]
    fn live_worker_terminates_active_poll_before_replacing_prompt() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_writer = Arc::clone(&seen);
        let server = MockServer::start(move |req| {
            seen_writer.lock().unwrap().push(req.to_string());
            let first = req.lines().next().unwrap_or("");
            if first.starts_with("GET /api/session?") {
                (
                    200,
                    r#"{"data":[{"id":"ses_a","title":"A","location":{"directory":"/tmp/p"},"time":{"created":1,"updated":2}},{"id":"ses_b","title":"B","location":{"directory":"/tmp/p"},"time":{"created":1,"updated":2}}]}"#.into(),
                    Duration::ZERO,
                )
            } else if first.starts_with("GET /api/project") {
                (200, r#"{"data":[]}"#.into(), Duration::ZERO)
            } else if first.starts_with("POST /api/session/ses_a/interrupt") {
                (200, r#"{"interrupted":true}"#.into(), Duration::ZERO)
            } else if first.starts_with("POST /api/session/ses_a/prompt") {
                (200, r#"{"data":{"id":"u_a"}}"#.into(), Duration::ZERO)
            } else if first.starts_with("POST /api/session/ses_b/prompt") {
                (200, r#"{"data":{"id":"u_b"}}"#.into(), Duration::ZERO)
            } else if first.contains("/message?") {
                (200, r#"{"data":[]}"#.into(), Duration::ZERO)
            } else {
                (200, "{}".into(), Duration::ZERO)
            }
        });
        let (tx, rx) = rsfusion::mpsc::channel::<SourceMessage>();
        let handle = spawn_source(
            SourceMode::Live {
                base: server.base.clone(),
            },
            tx,
        )
        .expect("live worker");
        loop {
            let msg = wait_message(&rx, Duration::from_secs(3)).expect("initial");
            if matches!(msg.event, SourceEvent::Initial { .. }) {
                break;
            }
        }
        handle
            .send(SourceCommand::SendPrompt {
                token: 1,
                session_id: "ses_a".into(),
                user_id: "u_a".into(),
                assistant_id: None,
                text: "first".into(),
            })
            .unwrap();
        loop {
            let msg = wait_message(&rx, Duration::from_secs(3)).expect("accepted a");
            if matches!(
                msg.event,
                SourceEvent::LivePromptAccepted {
                    token: 1,
                    ref session_id,
                    ..
                } if session_id == "ses_a"
            ) {
                break;
            }
        }
        handle
            .send(SourceCommand::SendPrompt {
                token: 2,
                session_id: "ses_b".into(),
                user_id: "u_b".into(),
                assistant_id: None,
                text: "second".into(),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_a_cancelled = false;
        let mut saw_b_accepted = false;
        while Instant::now() < deadline && !(saw_a_cancelled && saw_b_accepted) {
            let Some(msg) = wait_message(&rx, Duration::from_millis(150)) else {
                continue;
            };
            match msg.event {
                SourceEvent::AssistantDone {
                    token,
                    session_id,
                    cancelled: true,
                    ..
                } if session_id == "ses_a" => {
                    assert_eq!(token, 1);
                    assert!(!saw_b_accepted, "B must not start before A terminates");
                    saw_a_cancelled = true;
                }
                SourceEvent::LivePromptAccepted {
                    token,
                    session_id,
                    message_id,
                    ..
                } if session_id == "ses_b" => {
                    assert_eq!(token, 2);
                    assert_eq!(message_id.as_deref(), Some("u_b"));
                    saw_b_accepted = true;
                }
                _ => {}
            }
        }
        assert!(saw_a_cancelled, "replaced live poll was not terminated");
        assert!(saw_b_accepted, "second live prompt was not accepted");
        let requests = seen.lock().unwrap().clone();
        assert!(
            requests
                .iter()
                .any(|req| req.starts_with("POST /api/session/ses_a/interrupt")),
            "active poll's session was not stopped"
        );
        drop(handle);
    }

    #[test]
    fn live_create_project_uses_resolved_location_directory_and_project_identity() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_writer = Arc::clone(&seen);
        let server = MockServer::start(move |req| {
            seen_writer.lock().unwrap().push(req.to_string());
            let first = req.lines().next().unwrap_or("");
            if first.starts_with("GET /api/session?") {
                (200, r#"{"data":[]}"#.into(), Duration::ZERO)
            } else if first.starts_with("GET /api/project") {
                (
                    200,
                    r#"{"data":[{"id":"proj_resolved","name":"resolved-project","worktree":"/tmp/resolved-dir","time":{"active":1}}]}"#.into(),
                    Duration::ZERO,
                )
            } else if first.starts_with("GET /api/location") {
                (
                    200,
                    r#"{"data":{"directory":"/tmp/resolved-dir","project":{"id":"proj_resolved","directory":"/tmp/resolved-dir","canonical":"/tmp/resolved-dir"}}}"#.into(),
                    Duration::ZERO,
                )
            } else {
                (200, "{}".into(), Duration::ZERO)
            }
        });
        let (tx, rx) = rsfusion::mpsc::channel::<SourceMessage>();
        let handle = spawn_source(
            SourceMode::Live {
                base: server.base.clone(),
            },
            tx,
        )
        .expect("live worker");
        loop {
            let msg = wait_message(&rx, Duration::from_secs(3)).expect("initial");
            if matches!(msg.event, SourceEvent::Initial { .. }) {
                break;
            }
        }
        handle
            .send(SourceCommand::CreateProject {
                name: "requested-alias".into(),
                directory: "/tmp/requested-alias".into(),
            })
            .unwrap();
        let (project, projects, status) = loop {
            let msg = wait_message(&rx, Duration::from_secs(3)).expect("project created");
            if let SourceEvent::ProjectCreated {
                project,
                projects,
                status,
                ..
            } = msg.event
            {
                break (project, projects, status);
            }
        };
        assert_eq!(project.directory, "/tmp/resolved-dir");
        assert_eq!(project.name, "resolved-project");
        assert!(
            projects
                .iter()
                .any(|p| p.name == "resolved-project" && p.directory == "/tmp/resolved-dir")
        );
        assert!(status.contains("resolved-project"));
        let requests = seen.lock().unwrap().clone();
        assert!(requests.iter().any(|req| {
            req.starts_with("GET /api/location") && req.contains("requested-alias")
        }));
        drop(handle);
    }

    #[test]
    fn demo_reply_quote_truncates_long_prompt_with_ellipsis() {
        let long = "word ".repeat(40);
        let chunks = demo_reply_chunks(&long);
        let quote_line = chunks[0]
            .lines()
            .find(|line| line.starts_with("> "))
            .expect("quote line");
        assert!(quote_line.ends_with('…'), "quote line was {quote_line}");
        assert!(quote_line.chars().count() <= 123);
        assert!(quote_line.contains("word"));

        let short = demo_reply_chunks("  hello world  \nsecond line ignored in quote");
        assert!(short[0].contains("> hello world\n\n"));
        assert!(!short[0].contains('…'));

        let multi = demo_reply_chunks("\n\n  first  \nsecond");
        assert!(multi[0].contains("> first\n\n"));
        assert!(
            !multi[0]
                .split("\n\n")
                .nth(1)
                .unwrap_or("")
                .contains("> second")
        );
    }

    #[test]
    fn demo_reply_chunks_include_redesigned_markdown_copy() {
        let chunks = demo_reply_chunks("Test test");
        let joined = chunks.join("");
        assert!(joined.contains("### Demo reply"));
        assert!(joined.contains("> Test test"));
        assert!(joined.contains("`mpsc`"));
        assert!(joined.contains("`Ctrl/Cmd+C`"));
        assert!(joined.contains("```rust\nfn reply() -> &'static str"));
        assert!(joined.contains("`--live`"));
        assert!(joined.contains("`OPENCODE_SERVER_URL`"));
        assert!(joined.contains("Everything here works offline"));
        assert!(!joined.contains("mpsc wake") || joined.contains("`mpsc` wake"));
    }
}
