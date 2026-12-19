//! Thin presentation/state layer around opencode-kit's canonical messages.
//!
//! `opencode_kit::model::Message` values stay the source of truth. This module
//! adds what the UI needs: stable per-message versions for layout caching,
//! small mutations used by the demo/live adapters, and the data-source
//! event/command vocabulary. It deliberately stores messages in a plain `Vec`
//! instead of mutating `Transcript::messages` directly (which would stale the
//! kit's incremental index sidecars).

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use opencode_kit::model::{
    Assistant, Attachment, CompactionStatus, Message, Notice, NoticeKind, Part, ProseText,
    ReasoningText, StepError, ToolStatus,
};

/// Shared handle to one session's transcript and presentation metadata.
pub type DocRef = Rc<RefCell<SessionDoc>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeltaKind {
    Text,
    Reasoning,
}

/// Worker/receive-time snapshot of rendered-field signatures and user
/// attachments. Snapshotting here avoids reading the process-global
/// `user_files` store later after another page has overwritten it.
#[derive(Clone, Debug, Default)]
pub struct MessageSnapshots {
    pub signatures: HashMap<String, u64>,
    pub attachments: HashMap<String, Vec<Attachment>>,
}

/// One session's canonical opencode-kit messages plus per-message version stamps.
///
/// Older code mutated `opencode_kit::model::Transcript::messages` directly, which
/// left Transcript's private incremental index/append-proof sidecars stale. This
/// layer deliberately stores the canonical `Message` values in a plain `Vec`
/// instead: all mutations below keep versions and cached signatures consistent,
/// and the UI layout cache compares `(message id, version, width, fonts)` so only
/// changed messages re-layout.
pub struct SessionDoc {
    pub session: String,
    pub messages: Vec<Message>,
    pub versions: HashMap<String, u64>,
    pub revision: u64,
    next_version: u64,
    /// Signatures captured when each message was received/created. Old
    /// signatures are never recomputed from mutable global attachment state.
    signatures: HashMap<String, u64>,
    /// Per-user-message attachment snapshots used for layout and signatures.
    attachments: HashMap<String, Vec<Attachment>>,
}

impl SessionDoc {
    pub fn from_messages(session_id: impl Into<String>, messages: Vec<Message>) -> Self {
        Self::from_snapshots(session_id, messages, None)
    }

    pub fn from_snapshots(
        session_id: impl Into<String>,
        messages: Vec<Message>,
        snapshots: Option<&MessageSnapshots>,
    ) -> Self {
        let mut doc = Self {
            session: session_id.into(),
            messages: Vec::new(),
            versions: HashMap::new(),
            revision: 0,
            next_version: 0,
            signatures: HashMap::new(),
            attachments: HashMap::new(),
        };
        doc.replace_messages_with_snapshots(messages, snapshots);
        doc
    }

    pub fn replace_messages(&mut self, messages: Vec<Message>) {
        self.replace_messages_with_snapshots(messages, None);
    }

    /// Replace the transcript, preserving versions for messages whose cached
    /// signature still matches. Prefer passing worker-computed snapshots so the
    /// UI thread never hashes large payloads or reads mutable attachment globals
    /// for incoming messages; missing entries (local notices/echoes/tests) are
    /// snapshotted only for those new messages.
    pub fn replace_messages_with_snapshots(
        &mut self,
        messages: Vec<Message>,
        snapshots: Option<&MessageSnapshots>,
    ) {
        let old_versions = std::mem::take(&mut self.versions);
        let old_signatures = std::mem::take(&mut self.signatures);
        let old_attachments = std::mem::take(&mut self.attachments);
        let old_messages = std::mem::take(&mut self.messages);
        drop(old_messages);

        let mut new_signatures: HashMap<String, u64> = HashMap::with_capacity(messages.len());
        let mut new_attachments: HashMap<String, Vec<Attachment>> = HashMap::new();
        for msg in &messages {
            let id = msg.id();
            if id.is_empty() {
                continue;
            }
            let files: Vec<Attachment> = match msg {
                Message::User { .. } => {
                    if let Some(snap) = snapshots {
                        if let Some(files) = snap.attachments.get(id) {
                            files.clone()
                        } else if let Some(files) = old_attachments.get(id) {
                            // Injected local echo/notice with no server snapshot:
                            // keep its receive-time attachment copy.
                            files.clone()
                        } else {
                            opencode_kit::model::user_files(id).to_vec()
                        }
                    } else {
                        // Fallback receive-time snapshot for callers that did
                        // not precompute worker snapshots.
                        opencode_kit::model::user_files(id).to_vec()
                    }
                }
                _ => Vec::new(),
            };
            let sig = snapshots
                .and_then(|s| s.signatures.get(id).copied())
                .unwrap_or_else(|| digest_message(msg, &files));
            if matches!(msg, Message::User { .. }) {
                new_attachments.insert(id.to_string(), files);
            }
            let old_sig = old_signatures.get(id).copied();
            let new_version = if old_sig == Some(sig) {
                old_versions.get(id).copied().filter(|&v| v != 0)
            } else {
                None
            };
            let version = match new_version {
                Some(v) => {
                    self.versions.insert(id.to_string(), v);
                    v
                }
                None => self.bump_version(id),
            };
            let _ = version;
            new_signatures.insert(id.to_string(), sig);
        }
        self.messages = messages;
        self.signatures = new_signatures;
        self.attachments = new_attachments;
        self.revision = self.revision.wrapping_add(1).max(1);
    }

    /// Stable receive-time attachment snapshot for a user message.
    pub fn user_attachments(&self, id: &str) -> Option<&[Attachment]> {
        self.attachments.get(id).map(Vec::as_slice)
    }

    pub fn attachments(&self) -> &HashMap<String, Vec<Attachment>> {
        &self.attachments
    }

    #[cfg(test)]
    pub fn cached_signature(&self, id: &str) -> Option<u64> {
        self.signatures.get(id).copied()
    }

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    pub fn message_count(&self) -> usize {
        self.messages.len()
    }

    fn bump_version(&mut self, id: &str) -> u64 {
        self.next_version = self.next_version.wrapping_add(1).max(1);
        self.versions.insert(id.to_string(), self.next_version);
        self.next_version
    }

    /// Record a change to an existing message. Returns true if it was present.
    pub fn touch(&mut self, id: &str) -> bool {
        let found = self.messages.iter().any(|m| m.id() == id);
        if id.is_empty() || !found {
            return false;
        }
        self.bump_version(id);
        self.signatures.remove(id);
        self.revision = self.revision.wrapping_add(1).max(1);
        true
    }

    pub fn message_version(&self, id: &str, index: usize) -> u64 {
        if id.is_empty() {
            return self.revision;
        }
        self.versions
            .get(id)
            .copied()
            .unwrap_or_else(|| (index as u64).wrapping_add(1))
    }

    pub fn find_assistant(&self, id: &str) -> Option<&Assistant> {
        self.messages.iter().find_map(|m| match m {
            Message::Assistant(a) if a.id == id => Some(a),
            _ => None,
        })
    }

    fn find_assistant_mut(&mut self, id: &str) -> Option<&mut Assistant> {
        self.messages.iter_mut().find_map(|m| match m {
            Message::Assistant(a) if a.id == id => Some(a),
            _ => None,
        })
    }

    /// Append a streaming delta to the *trailing* matching part only. If the
    /// message currently ends with another part kind (for example a tool call),
    /// a new trailing text/reasoning part is created instead of appending to an
    /// earlier part out of chronological order.
    pub fn append_delta(&mut self, msg_id: &str, kind: DeltaKind, chunk: &str) -> bool {
        if chunk.is_empty() {
            return false;
        }
        let now = now_ms();
        let Some(assistant) = self.find_assistant_mut(msg_id) else {
            return false;
        };
        match kind {
            DeltaKind::Text => {
                let last_is_text = matches!(assistant.parts.last(), Some(Part::Text { .. }));
                if last_is_text {
                    assistant.parts.update_last(|part| {
                        if let Part::Text { text } = part {
                            text.push_str(chunk);
                        }
                    });
                } else {
                    assistant.parts.push(Part::Text {
                        text: ProseText::live(chunk.to_string()),
                    });
                }
            }
            DeltaKind::Reasoning => {
                let last_is_reasoning =
                    matches!(assistant.parts.last(), Some(Part::Reasoning { .. }));
                if last_is_reasoning {
                    assistant.parts.update_last(|part| {
                        if let Part::Reasoning { text, .. } = part {
                            text.push_str(chunk);
                        }
                    });
                } else {
                    assistant.parts.push(Part::Reasoning {
                        text: ReasoningText::live(chunk.to_string()),
                        started: now,
                        completed: opencode_kit::model::OptTimestamp::NONE,
                    });
                }
            }
        }
        self.bump_version(msg_id);
        self.signatures.remove(msg_id);
        self.revision = self.revision.wrapping_add(1).max(1);
        true
    }

    pub fn add_user_message(&mut self, id: impl Into<String>, text: &str) {
        let id = id.into();
        let msg = Message::User {
            id: id.clone(),
            text: ProseText::live(text.to_string()),
        };
        self.signatures
            .insert(id.clone(), digest_message(&msg, &[]));
        self.attachments.insert(id.clone(), Vec::new());
        self.messages.push(msg);
        self.bump_version(&id);
        self.revision = self.revision.wrapping_add(1).max(1);
    }

    pub fn add_assistant_placeholder(&mut self, id: impl Into<String>, now_ms: i64) {
        let id = id.into();
        let assistant = Assistant {
            id: id.clone(),
            completed: opencode_kit::model::OptTimestamp::NONE,
            parts: vec![Part::Text {
                text: ProseText::live(String::new()),
            }]
            .into(),
            created: now_ms,
            ..Default::default()
        };
        let msg = Message::Assistant(assistant);
        self.signatures
            .insert(id.clone(), digest_message(&msg, &[]));
        self.messages.push(msg);
        self.bump_version(&id);
        self.revision = self.revision.wrapping_add(1).max(1);
    }

    pub fn add_notice(&mut self, id: impl Into<String>, text: &str) {
        let id = id.into();
        let msg = Message::Notice(Notice {
            id: id.clone(),
            kind: NoticeKind::Text(text.to_string()),
        });
        self.signatures
            .insert(id.clone(), digest_message(&msg, &[]));
        self.messages.push(msg);
        self.bump_version(&id);
        self.revision = self.revision.wrapping_add(1).max(1);
    }

    /// Mark an assistant message finished (or failed). Unknown ids are ignored.
    pub fn complete_assistant(&mut self, msg_id: &str, error: Option<String>, now_ms: i64) -> bool {
        let Some(assistant) = self.find_assistant_mut(msg_id) else {
            return false;
        };
        assistant.completed = opencode_kit::model::OptTimestamp::some(now_ms);
        if let Some(error) = error {
            assistant.set_failure(Some(StepError {
                kind: "client".into(),
                message: error.clone(),
                ..Default::default()
            }));
            assistant.set_error(Some(error));
        }
        self.bump_version(msg_id);
        self.signatures.remove(msg_id);
        self.revision = self.revision.wrapping_add(1).max(1);
        true
    }

    /// Remove one message by id (used to roll back unaccepted local echoes).
    pub fn remove_message(&mut self, id: &str) -> bool {
        let Some(pos) = self.messages.iter().position(|m| m.id() == id) else {
            return false;
        };
        self.messages.remove(pos);
        self.versions.remove(id);
        self.signatures.remove(id);
        self.attachments.remove(id);
        self.revision = self.revision.wrapping_add(1).max(1);
        true
    }
}

fn hash_attachments<'a>(
    files: impl IntoIterator<Item = &'a opencode_kit::model::Attachment>,
    h: &mut impl Hasher,
) {
    let mut count = 0usize;
    for att in files {
        count += 1;
        att.mime.hash(h);
        att.name.hash(h);
        att.media.hash(h);
        att.bytes.len().hash(h);
        att.bytes.as_ref().hash(h);
    }
    count.hash(h);
}

fn hash_json(v: &serde_json::Value, h: &mut impl Hasher) {
    use serde_json::Value;
    match v {
        Value::Null => 0u8.hash(h),
        Value::Bool(b) => {
            1u8.hash(h);
            b.hash(h);
        }
        Value::Number(n) => {
            2u8.hash(h);
            n.to_string().hash(h);
        }
        Value::String(s) => {
            3u8.hash(h);
            s.hash(h);
        }
        Value::Array(a) => {
            4u8.hash(h);
            a.len().hash(h);
            for item in a {
                hash_json(item, h);
            }
        }
        Value::Object(map) => {
            5u8.hash(h);
            map.len().hash(h);
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for key in keys {
                key.hash(h);
                hash_json(&map[key], h);
            }
        }
    }
}

fn hash_part(part: &Part, h: &mut impl Hasher) {
    match part {
        Part::Text { text } => {
            0u8.hash(h);
            text.content_hash().hash(h);
            text.len().hash(h);
        }
        Part::Reasoning {
            text,
            started,
            completed,
        } => {
            1u8.hash(h);
            text.content_hash().hash(h);
            text.len().hash(h);
            started.hash(h);
            completed.hash(h);
        }
        Part::Tool(tool) => {
            2u8.hash(h);
            tool.id.hash(h);
            tool.name.as_str().hash(h);
            tool_status_code(&tool.status).hash(h);
            tool.title().hash(h);
            let input = tool.payload.input();
            hash_json(&input, h);
            let metadata = tool.payload.metadata();
            hash_json(&metadata, h);
            tool.payload.raw_metadata().hash(h);
            if let Some(output) = tool.payload.output(&tool.status) {
                output.len().hash(h);
                output.as_ref().hash(h);
            } else {
                (-1i64).hash(h);
            }
            tool.payload.output_len(&tool.status).hash(h);
            tool.payload.summary().error().hash(h);
            hash_attachments(tool.files(), h);
        }
    }
}

fn hash_assistant(a: &Assistant, h: &mut impl Hasher) {
    a.id.hash(h);
    a.completed.hash(h);
    a.created.hash(h);
    a.cost.to_bits().hash(h);
    match a.model.as_deref() {
        Some(model) => {
            true.hash(h);
            model.id.hash(h);
            model.provider.hash(h);
            model.variant.hash(h);
        }
        None => false.hash(h),
    }
    a.agent.as_deref().hash(h);
    a.error().hash(h);
    if let Some(failure) = a.failure() {
        true.hash(h);
        failure.kind.hash(h);
        failure.message.hash(h);
        failure.status.hash(h);
        failure.retry_after_ms.hash(h);
        failure.body.hash(h);
    } else {
        false.hash(h);
    }
    if let Some(retry) = a.retry() {
        true.hash(h);
        retry.attempt.hash(h);
        retry.at.hash(h);
        retry.message.hash(h);
    } else {
        false.hash(h);
    }
    a.changed().hash(h);
    a.parts.len().hash(h);
    for (idx, part) in a.parts.iter().enumerate() {
        idx.hash(h);
        hash_part(part, h);
    }
}

#[cfg(test)]
thread_local! {
    static HASH_MESSAGE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn hash_message_calls_reset() {
    HASH_MESSAGE_CALLS.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn hash_message_calls() -> usize {
    HASH_MESSAGE_CALLS.with(|c| c.get())
}

/// Deterministic signature of every rendered message field, including the
/// supplied receive-time snapshot of user attachments.
fn hash_message(m: &Message, files: &[Attachment], h: &mut impl Hasher) {
    #[cfg(test)]
    HASH_MESSAGE_CALLS.with(|c| c.set(c.get().saturating_add(1)));
    m.id().hash(h);
    match m {
        Message::User { id, text } => {
            0u8.hash(h);
            id.hash(h);
            text.content_hash().hash(h);
            text.len().hash(h);
            hash_attachments(files.iter(), h);
        }
        Message::Assistant(a) => {
            1u8.hash(h);
            hash_assistant(a, h);
        }
        Message::Note {
            id,
            text,
            failed,
            step,
        } => {
            2u8.hash(h);
            id.hash(h);
            text.hash(h);
            failed.hash(h);
            hash_assistant(step, h);
        }
        Message::Compaction(c) => {
            3u8.hash(h);
            c.id.hash(h);
            (c.status as u8).hash(h);
            c.manual.hash(h);
            c.native.hash(h);
            c.summary.hash(h);
            c.error.hash(h);
            c.created.hash(h);
            if let Some(tokens) = &c.tokens {
                tokens.input.hash(h);
                tokens.output.hash(h);
                tokens.cache_read.hash(h);
                tokens.cache_write.hash(h);
                tokens.reasoning.hash(h);
            }
        }
        Message::Notice(n) => {
            4u8.hash(h);
            n.id.hash(h);
            format!("{:?}", n.kind).hash(h);
        }
    }
}

fn digest_message(m: &Message, files: &[Attachment]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    hash_message(m, files, &mut h);
    h.finish()
}

/// Snapshot signatures and user attachment bytes for a received page. Intended
/// to run on the data-source worker (or at receive time in demo/tests) so the
/// UI thread never hashes large payloads or rereads overwritten globals.
pub fn snapshot_messages(messages: &[Message]) -> MessageSnapshots {
    let mut snapshots = MessageSnapshots::default();
    for msg in messages {
        let id = msg.id();
        if id.is_empty() {
            continue;
        }
        let files: Vec<Attachment> = match msg {
            Message::User { .. } => opencode_kit::model::user_files(id).to_vec(),
            _ => Vec::new(),
        };
        let sig = digest_message(msg, &files);
        if matches!(msg, Message::User { .. }) {
            snapshots.attachments.insert(id.to_string(), files);
        }
        snapshots.signatures.insert(id.to_string(), sig);
    }
    snapshots
}

/// Order-sensitive transcript signature computed from per-message digests
/// already present in `snapshots`. Used by the live poller on the worker.
pub fn snapshots_transcript_signature(messages: &[Message], snapshots: &MessageSnapshots) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    messages.len().hash(&mut h);
    for msg in messages {
        let id = msg.id();
        id.hash(&mut h);
        snapshots
            .signatures
            .get(id)
            .copied()
            .unwrap_or_else(|| digest_message(msg, &[]))
            .hash(&mut h);
    }
    h.finish()
}

pub fn transcript_signature(messages: &[Message]) -> u64 {
    let snapshots = snapshot_messages(messages);
    snapshots_transcript_signature(messages, &snapshots)
}

fn tool_status_code(status: &ToolStatus) -> u8 {
    match status {
        ToolStatus::Pending => 0,
        ToolStatus::Running => 1,
        ToolStatus::Completed => 2,
        ToolStatus::Error => 3,
    }
}

/// Display-safe origin for a server URL: strips userinfo, path, query and
/// fragment so passwords/tokens never leak into UI status text.
pub fn redacted_origin(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "(unknown server)".into();
    }
    let (scheme, rest) = match trimmed.split_once("://") {
        Some((scheme, rest)) => (Some(scheme), rest),
        None => (None, trimmed),
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = host.trim();
    if host.is_empty() {
        return scheme
            .map(|s| format!("{s}://(redacted)"))
            .unwrap_or_else(|| "(redacted)".into());
    }
    match scheme {
        Some(scheme) if !scheme.is_empty() => format!("{scheme}://{host}"),
        _ => host.to_string(),
    }
}

/// An explicit project entry shown in the sidebar even when it has no sessions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectSeed {
    pub name: String,
    pub directory: String,
}

/// Basename-derived project name with the same normalization used by live
/// session seeds.
pub fn project_name_from_directory(directory: &str) -> String {
    let normalized = normalize_project_directory(directory);
    normalized
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("Workspace")
        .to_string()
}

/// Lightweight lexical normalization for project directories (trim, unify
/// separators, resolve `.`/`..` segments, collapse duplicate slashes, strip
/// trailing separators). Used as the primary project identity without touching
/// the filesystem.
pub fn normalize_project_directory(directory: &str) -> String {
    let replaced = directory.trim().replace('\\', "/");
    if replaced.is_empty() {
        return String::new();
    }
    let absolute = replaced.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in replaced.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if absolute {
        if joined.is_empty() {
            "/".into()
        } else {
            format!("/{joined}")
        }
    } else {
        joined
    }
}

/// Pure helper used by the Create project menu action (and tests, without the
/// native directory picker): derive a project name from the directory basename.
pub fn project_seed_from_directory(directory: &std::path::Path) -> Option<ProjectSeed> {
    let directory_string = normalize_project_directory(&directory.to_string_lossy());
    if directory_string.is_empty() {
        return None;
    }
    let name = directory
        .file_name()
        .and_then(|part| part.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())?
        .to_string();
    Some(ProjectSeed {
        name,
        directory: directory_string,
    })
}

/// A worker-built session handed to the UI.
#[derive(Clone, Debug)]
pub struct SessionSeed {
    pub id: String,
    pub title: String,
    pub project: String,
    pub directory: String,
    pub model: String,
    pub updated_label: String,
    pub updated_ms: i64,
    pub messages: Vec<Message>,
    pub loaded: bool,
    pub live: bool,
    pub snapshots: Option<MessageSnapshots>,
}

impl Default for SessionSeed {
    fn default() -> Self {
        Self {
            id: String::new(),
            title: String::new(),
            project: String::new(),
            directory: String::new(),
            model: String::new(),
            updated_label: String::new(),
            updated_ms: 0,
            messages: Vec::new(),
            loaded: true,
            live: false,
            snapshots: None,
        }
    }
}

#[derive(Clone)]
pub struct SessionEntry {
    pub id: String,
    pub title: String,
    pub project: String,
    pub directory: String,
    pub model: String,
    pub updated_label: String,
    pub updated_ms: i64,
    pub loaded: bool,
    pub live: bool,
    /// Nonfatal load failure shown as a recoverable Error view with Retry.
    pub load_error: Option<String>,
    pub doc: DocRef,
}

impl SessionEntry {
    pub fn from_seed(seed: SessionSeed) -> Self {
        let doc = Rc::new(RefCell::new(SessionDoc::from_snapshots(
            seed.id.clone(),
            seed.messages,
            seed.snapshots.as_ref(),
        )));
        Self {
            id: seed.id,
            title: if seed.title.trim().is_empty() {
                "Untitled session".into()
            } else {
                seed.title
            },
            project: if seed.project.trim().is_empty() {
                "Workspace".into()
            } else {
                seed.project
            },
            directory: seed.directory,
            model: if seed.model.trim().is_empty() {
                "Default model".into()
            } else {
                seed.model
            },
            updated_label: seed.updated_label,
            updated_ms: seed.updated_ms,
            loaded: seed.loaded,
            live: seed.live,
            load_error: None,
            doc,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceMode {
    Demo,
    /// Explicit server URL passed by the user (`OPENCODE_SERVER_URL`): connect to
    /// it only; do not try to start a local background service.
    Live {
        base: String,
    },
    /// Local OpenCode server mode: discover `service.json`, reuse a running
    /// server, or start `opencode serve --service` when none is running.
    LiveLocal {
        base: String,
    },
}

impl SourceMode {
    pub fn label(&self) -> String {
        match self {
            SourceMode::Demo => "DEMO · local fixture".into(),
            SourceMode::Live { base } | SourceMode::LiveLocal { base } => {
                format!("LIVE · {}", redacted_origin(base))
            }
        }
    }
}

/// Commands sent from the single-threaded UI to the data-source worker.
#[derive(Clone, Debug)]
pub enum SourceCommand {
    LoadSession {
        session_id: String,
    },
    SendPrompt {
        /// App-assigned prompt/generation token (0 is reserved for the demo
        /// fixture's initial stream).
        token: u64,
        session_id: String,
        user_id: String,
        assistant_id: Option<String>,
        text: String,
    },
    Cancel {
        token: u64,
        session_id: String,
    },
    Refresh {
        selected: Option<String>,
    },
    CreateSession {
        project: String,
        directory: String,
    },
    DeleteSession {
        session_id: String,
    },
    CreateProject {
        name: String,
        directory: String,
    },
    Shutdown,
}

/// Events delivered from the worker to the UI through RSFusion's mpsc wake.
#[derive(Clone, Debug)]
pub enum SourceEvent {
    Loading {
        label: String,
    },
    Initial {
        mode: SourceMode,
        sessions: Vec<SessionSeed>,
        projects: Vec<ProjectSeed>,
        status: String,
    },
    TranscriptLoaded {
        /// `Some` for prompt/poll-originated refreshes; `None` for explicit
        /// session loads and initial page replacement.
        token: Option<u64>,
        session_id: String,
        messages: Vec<Message>,
        snapshots: Option<MessageSnapshots>,
        status: String,
    },
    AssistantDelta {
        token: u64,
        session_id: String,
        message_id: String,
        kind: DeltaKind,
        chunk: String,
    },
    AssistantDone {
        token: u64,
        session_id: String,
        message_id: Option<String>,
        cancelled: bool,
        error: Option<String>,
    },
    LoadFailed {
        session_id: String,
        message: String,
    },
    CancelFailed {
        token: u64,
        session_id: String,
        message: String,
    },
    LivePromptAccepted {
        token: u64,
        session_id: String,
        message_id: Option<String>,
    },
    SessionCreated {
        session: SessionSeed,
        status: String,
    },
    SessionCreateFailed {
        message: String,
    },
    SessionDeleted {
        session_id: String,
        status: String,
    },
    SessionDeleteFailed {
        session_id: String,
        message: String,
    },
    ProjectCreated {
        project: ProjectSeed,
        projects: Vec<ProjectSeed>,
        /// Refreshed live session list when available; the UI merges only
        /// missing sessions so active/loaded transcripts are not discarded.
        sessions: Option<Vec<SessionSeed>>,
        status: String,
    },
    ProjectCreateFailed {
        message: String,
    },
    Status {
        token: Option<u64>,
        message: String,
    },
    /// The live source could not start or reach the OpenCode server. The UI
    /// shows an informational dialog with this reason and falls back to demo mode.
    FallbackToDemo {
        reason: String,
    },
    Error {
        token: Option<u64>,
        context: String,
        message: String,
        fatal: bool,
    },
}

/// Envelope tagging every worker event with its source generation so detached
/// stale workers cannot mutate UI state even if an event races cancellation.
#[derive(Clone, Debug)]
pub struct SourceMessage {
    pub generation: u64,
    pub event: SourceEvent,
}

/// App-level actions emitted by the self-drawn conversation widget through its
/// typed `#[event] onaction` callback (drained by the runner's deferred queue).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WidgetAction {
    EditPrompt {
        text: String,
    },
    Reload,
    /// Emitted by the self-drawn conversation when its follow-bottom state
    /// changes, so the native shell can show/hide a real "Jump to latest"
    /// button outside the canvas.
    FollowBottomChanged {
        follow_bottom: bool,
    },
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

pub fn relative_time_label(ms: i64, now: i64) -> String {
    if ms <= 0 {
        return "—".into();
    }
    let diff = (now - ms).max(0) / 1000;
    if diff < 60 {
        "now".into()
    } else if diff < 3600 {
        format!("{}m", diff / 60)
    } else if diff < 86_400 {
        format!("{}h", diff / 3600)
    } else {
        format!("{}d", diff / 86_400)
    }
}

/// A short last-user-message label used by the live poller.
pub fn last_user_message_id(messages: &[Message]) -> Option<String> {
    messages.iter().rev().find_map(|m| match m {
        Message::User { id, .. } => Some(id.clone()),
        _ => None,
    })
}

/// Find the latest assistant message after `after_id` (or the last assistant
/// if `after_id` is `None`), returning `(id, finished, error)`.
pub fn assistant_reply_state(
    messages: &[Message],
    after_id: Option<&str>,
) -> Option<(String, bool, Option<String>)> {
    let start = match after_id {
        Some(id) => messages.iter().position(|m| m.id() == id)? + 1,
        None => 0,
    };
    let assistant = messages[start..].iter().rev().find_map(|m| match m {
        Message::Assistant(a) => Some(a),
        _ => None,
    })?;
    let finished = assistant.completed.is_some() || assistant.has_error();
    Some((
        assistant.id.clone(),
        finished,
        assistant.error().map(str::to_owned),
    ))
}

/// Whether a compaction message is still running (useful for status labels).
pub fn compaction_label(status: CompactionStatus) -> &'static str {
    match status {
        CompactionStatus::Running => "compacting",
        CompactionStatus::Completed => "compacted",
        CompactionStatus::Failed => "compaction failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opencode_kit::model::parse_messages;
    use serde_json::json;

    fn sample_messages() -> Vec<Message> {
        parse_messages(&json!({"data": [
            {"id": "u1", "type": "user", "time": {"created": 1}, "text": "hello"},
            {"id": "a1", "type": "assistant", "time": {"created": 2}, "content": [
                {"type": "text", "text": "partial"}
            ]}
        ]}))
    }

    #[test]
    fn doc_tracks_versions_and_streaming_deltas() {
        let mut doc = SessionDoc::from_messages("ses_test", sample_messages());
        assert_eq!(doc.message_count(), 2);
        let v1 = doc.message_version("a1", 1);
        assert!(doc.append_delta("a1", DeltaKind::Text, " more"));
        let v2 = doc.message_version("a1", 1);
        assert_ne!(v1, v2);
        let text = doc
            .messages()
            .iter()
            .find_map(|m| match m {
                Message::Assistant(a) if a.id == "a1" => match &a.parts[0] {
                    Part::Text { text } => Some(text.as_cow().into_owned()),
                    _ => None,
                },
                _ => None,
            })
            .unwrap();
        assert_eq!(text, "partial more");
        assert!(doc.complete_assistant("a1", None, 123));
        let assistant = doc.find_assistant("a1").unwrap();
        assert!(assistant.completed.is_some());
        assert!(!doc.complete_assistant("missing", None, 123));
    }

    #[test]
    fn doc_adds_user_assistant_and_notice_with_stable_ids() {
        let mut doc = SessionDoc::from_messages("ses_test", Vec::new());
        doc.add_user_message("u2", "hi");
        doc.add_assistant_placeholder("a2", 10);
        assert!(doc.append_delta("a2", DeltaKind::Reasoning, "thinking"));
        assert!(doc.append_delta("a2", DeltaKind::Text, "answer"));
        doc.add_notice("n1", "cancelled");
        let ids: Vec<&str> = doc.messages().iter().map(|m| m.id()).collect();
        assert_eq!(ids, vec!["u2", "a2", "n1"]);
        assert!(doc.message_version("a2", 1) > doc.message_version("u2", 0));
    }

    #[test]
    fn replace_messages_invalidates_changed_ids_and_keeps_unchanged_versions() {
        let mut doc = SessionDoc::from_messages("ses_test", sample_messages());
        let before_u = doc.message_version("u1", 0);
        let before_a = doc.message_version("a1", 1);
        doc.replace_messages(parse_messages(&json!({"data": [
            {"id": "u1", "type": "user", "time": {"created": 1}, "text": "hello"},
            {"id": "a1", "type": "assistant", "time": {"created": 2}, "content": [
                {"type": "text", "text": "partial more"}
            ]}
        ]})));
        assert_eq!(before_u, doc.message_version("u1", 0));
        assert_ne!(before_a, doc.message_version("a1", 1));
        assert!(doc.revision >= 1);

        let before_u = doc.message_version("u1", 0);
        doc.replace_messages(parse_messages(&json!({"data": [
            {"id": "u1", "type": "user", "time": {"created": 1}, "text": "changed"}
        ]})));
        assert_ne!(before_u, doc.message_version("u1", 0));
    }

    #[test]
    fn signature_changes_with_content_and_completion() {
        let messages = sample_messages();
        let a = transcript_signature(&messages);
        let mut doc = SessionDoc::from_messages("s", messages);
        doc.append_delta("a1", DeltaKind::Text, "!");
        let b = transcript_signature(doc.messages());
        assert_ne!(a, b);
    }

    #[test]
    fn relative_labels_and_reply_state_work() {
        assert_eq!(relative_time_label(0, 1000), "—");
        assert_eq!(relative_time_label(100_000, 100_000 + 59_000), "now");
        assert_eq!(relative_time_label(100_000, 100_000 + 120_000), "2m");
        let messages = sample_messages();
        let (id, finished, error) = assistant_reply_state(&messages, Some("u1")).unwrap();
        assert_eq!(id, "a1");
        assert!(!finished);
        assert!(error.is_none());
    }

    fn tool_assistant(
        input: serde_json::Value,
        metadata: serde_json::Value,
        output: &str,
    ) -> Assistant {
        let wire = json!({"data": [{
            "id": "a_tool",
            "type": "assistant",
            "time": {"created": 1, "completed": 2},
            "content": [{
                "type": "tool",
                "id": "call_1",
                "name": "edit",
                "state": {
                    "status": "completed",
                    "input": input,
                    "metadata": metadata,
                    "content": [{"type": "text", "text": output}]
                }
            }]
        }]});
        parse_messages(&wire)
            .into_iter()
            .find_map(|m| match m {
                Message::Assistant(a) => Some(a),
                _ => None,
            })
            .expect("assistant tool fixture")
    }

    fn sig_of(msg: &Message) -> u64 {
        transcript_signature(std::slice::from_ref(msg))
    }

    #[test]
    fn signatures_cover_tool_input_metadata_title_and_long_output_tail() {
        let base = tool_assistant(json!({"filePath": "src/a.rs"}), json!({"x": 1}), "short");
        let base_msg = Message::Assistant(base.clone());
        let base_sig = sig_of(&base_msg);

        let changed_input =
            tool_assistant(json!({"filePath": "src/b.rs"}), json!({"x": 1}), "short");
        assert_ne!(base_sig, sig_of(&Message::Assistant(changed_input)));

        let changed_meta =
            tool_assistant(json!({"filePath": "src/a.rs"}), json!({"x": 2}), "short");
        assert_ne!(base_sig, sig_of(&Message::Assistant(changed_meta)));

        // Change the tool name (and therefore its title) while keeping the rest equal.
        let mut renamed = base.clone();
        renamed.parts.update(0, |part| {
            if let Part::Tool(tool) = part {
                tool.name = opencode_kit::model::intern_tool_name("write");
            }
        });
        assert_ne!(base_sig, sig_of(&Message::Assistant(renamed)));

        // >2048-byte outputs differing only at the last byte must invalidate.
        let mut out_a = "x".repeat(4096);
        out_a.push('A');
        let mut out_b = "x".repeat(4096);
        out_b.push('B');
        let long_a = tool_assistant(json!({"filePath": "src/a.rs"}), json!({"x": 1}), &out_a);
        let long_b = tool_assistant(json!({"filePath": "src/a.rs"}), json!({"x": 1}), &out_b);
        assert_ne!(
            sig_of(&Message::Assistant(long_a)),
            sig_of(&Message::Assistant(long_b))
        );
    }

    #[test]
    fn signatures_cover_assistant_metadata_note_step_and_compaction_flags() {
        let base = tool_assistant(json!({"filePath": "src/a.rs"}), json!({"x": 1}), "out");
        let base_sig = sig_of(&Message::Assistant(base.clone()));

        let mut with_model = base.clone();
        with_model.model = Some(std::sync::Arc::new(opencode_kit::model::ModelRef {
            id: "model-a".into(),
            provider: "prov".into(),
            variant: "high".into(),
        }));
        assert_ne!(base_sig, sig_of(&Message::Assistant(with_model)));

        let mut with_agent = base.clone();
        with_agent.agent = Some(opencode_kit::model::intern_agent("build"));
        assert_ne!(base_sig, sig_of(&Message::Assistant(with_agent)));

        let mut with_changed = base.clone();
        with_changed.set_changed(vec!["src/a.rs".into()]);
        assert_ne!(base_sig, sig_of(&Message::Assistant(with_changed)));

        let mut with_failure = base.clone();
        with_failure.set_failure(Some(StepError {
            kind: "provider.transport".into(),
            message: "boom".into(),
            status: Some(503),
            ..Default::default()
        }));
        assert_ne!(base_sig, sig_of(&Message::Assistant(with_failure)));

        // Note.step changes must invalidate even with identical note text.
        let note_a = Message::Note {
            id: "note".into(),
            text: "$ cmd".into(),
            failed: false,
            step: Box::new(base.clone()),
        };
        let mut step_b = base.clone();
        step_b.parts.update(0, |part| {
            if let Part::Tool(tool) = part {
                tool.payload = opencode_kit::model::ToolPayload::new(
                    "edit",
                    json!({"filePath": "src/a.rs"}),
                    json!({"x": 2}),
                );
            }
        });
        let note_b = Message::Note {
            id: "note".into(),
            text: "$ cmd".into(),
            failed: false,
            step: Box::new(step_b),
        };
        assert_ne!(sig_of(&note_a), sig_of(&note_b));

        // Compaction manual/native flags change rendered metadata/title.
        let comp = |manual: bool, native: bool| {
            Message::Compaction(opencode_kit::model::Compaction {
                id: "c".into(),
                status: CompactionStatus::Completed,
                manual,
                summary: "summary".into(),
                native,
                ..Default::default()
            })
        };
        assert_ne!(sig_of(&comp(true, false)), sig_of(&comp(false, false)));
        assert_ne!(sig_of(&comp(false, false)), sig_of(&comp(false, true)));
    }

    #[test]
    fn append_delta_only_extends_trailing_matching_part() {
        let mut assistant = Assistant {
            id: "a_stream".into(),
            parts: vec![
                Part::Text {
                    text: ProseText::live("before".into()),
                },
                Part::tool(
                    "call",
                    "bash",
                    ToolStatus::Completed,
                    Vec::new(),
                    opencode_kit::model::ToolPayload::new("bash", json!({}), json!({})),
                ),
            ]
            .into(),
            ..Default::default()
        };
        let _ = &mut assistant;
        let mut doc = SessionDoc::from_messages("s", vec![Message::Assistant(assistant)]);
        assert!(doc.append_delta("a_stream", DeltaKind::Text, "after"));
        let a = doc.find_assistant("a_stream").unwrap();
        assert_eq!(a.parts.len(), 3);
        match &a.parts[0] {
            Part::Text { text } => assert_eq!(text.as_cow(), "before"),
            _ => panic!("first part should stay text"),
        }
        match &a.parts[2] {
            Part::Text { text } => assert_eq!(text.as_cow(), "after"),
            _ => panic!("trailing text part should be created"),
        }
        assert!(doc.append_delta("a_stream", DeltaKind::Text, " more"));
        let a = doc.find_assistant("a_stream").unwrap();
        match a.parts.last().unwrap() {
            Part::Text { text } => assert_eq!(text.as_cow(), "after more"),
            _ => panic!("last part should be text"),
        }
        // A reasoning delta after trailing text opens a new trailing reasoning part.
        assert!(doc.append_delta("a_stream", DeltaKind::Reasoning, "think"));
        let a = doc.find_assistant("a_stream").unwrap();
        assert_eq!(a.parts.len(), 4);
        assert!(matches!(a.parts.last(), Some(Part::Reasoning { .. })));
    }

    #[test]
    fn explicit_missing_after_id_does_not_fall_back_to_old_turn() {
        let mut messages = sample_messages();
        // Mark the old assistant finished; an explicit missing prompt id must keep waiting.
        if let Message::Assistant(a) = &mut messages[1] {
            a.completed = opencode_kit::model::OptTimestamp::some(9);
        }
        assert!(assistant_reply_state(&messages, Some("u_missing")).is_none());
        let old = assistant_reply_state(&messages, Some("u1")).unwrap();
        assert_eq!(old.0, "a1");
        let fallback = assistant_reply_state(&messages, None).unwrap();
        assert_eq!(fallback.0, "a1");
    }

    fn user_msg_wire(id: &str, text: &str, file_data: &str) -> Message {
        let wire = json!({"data": [{
            "id": id,
            "type": "user",
            "time": {"created": 1},
            "text": text,
            "files": [{"type": "file", "mime": "image/png", "name": "same.png", "data": file_data}]
        }]});
        parse_messages(&wire).remove(0)
    }

    #[test]
    fn replacing_attachment_same_id_and_text_invalidates_user_version_from_snapshots() {
        let msg_a = user_msg_wire("u_attach", "same text", "AQID");
        let snap_a = snapshot_messages(std::slice::from_ref(&msg_a));
        let mut doc = SessionDoc::from_snapshots("s", vec![msg_a.clone()], Some(&snap_a));
        let v1 = doc.message_version("u_attach", 0);
        let sig1 = doc.cached_signature("u_attach").unwrap();
        let bytes_a = doc.user_attachments("u_attach").unwrap()[0].bytes.clone();

        // Parse a new page with the same message id/text but different bytes.
        let msg_b = user_msg_wire("u_attach", "same text", "BAUG");
        let snap_b = snapshot_messages(std::slice::from_ref(&msg_b));
        assert_ne!(snap_a.signatures["u_attach"], snap_b.signatures["u_attach"]);
        doc.replace_messages_with_snapshots(vec![msg_b.clone()], Some(&snap_b));
        let v2 = doc.message_version("u_attach", 0);
        assert_ne!(v1, v2);
        assert_ne!(sig1, doc.cached_signature("u_attach").unwrap());
        let bytes_b = doc.user_attachments("u_attach").unwrap()[0].bytes.clone();
        assert_ne!(bytes_a.as_ref(), bytes_b.as_ref());
        assert_eq!(bytes_b.as_ref(), b"\x04\x05\x06");
        // Receive-time snapshot for the old message was not overwritten.
        assert_eq!(bytes_a.as_ref(), b"\x01\x02\x03");

        // Fallback replace_messages (no explicit snapshot) still compares against
        // the cached old signature and picks up the current global attachment.
        let msg_c = user_msg_wire("u_attach", "same text", "BwgJ");
        doc.replace_messages(vec![msg_c]);
        let v3 = doc.message_version("u_attach", 0);
        assert_ne!(v2, v3);
        assert_eq!(
            doc.user_attachments("u_attach").unwrap()[0].bytes.as_ref(),
            b"\x07\x08\x09"
        );

        // A media-ref change (same id/text, different blob hash) also invalidates.
        let wire_media = json!({"data": [{
            "id": "u_attach",
            "type": "user",
            "time": {"created": 1},
            "text": "same text",
            "files": [{"type": "file", "mime": "image/png", "name": "same.png", "uri": format!("media:{}", "a".repeat(64))}]
        }]});
        let msg_media = parse_messages(&wire_media).remove(0);
        let snap_media = snapshot_messages(std::slice::from_ref(&msg_media));
        doc.replace_messages_with_snapshots(vec![msg_media], Some(&snap_media));
        assert_ne!(v3, doc.message_version("u_attach", 0));
        assert_eq!(
            doc.user_attachments("u_attach").unwrap()[0]
                .media
                .as_deref()
                .map(str::len),
            Some(64)
        );
    }

    fn huge_tool_message(tail: char) -> Message {
        let mut output = "x".repeat(200_000);
        output.push(tail);
        let wire = json!({"data": [{
            "id": "a_big",
            "type": "assistant",
            "time": {"created": 1, "completed": 2},
            "content": [{
                "type": "tool",
                "id": "call_big",
                "name": "bash",
                "state": {
                    "status": "completed",
                    "input": {"command": "cat big"},
                    "content": [{"type": "text", "text": output}]
                }
            }]
        }]});
        parse_messages(&wire).remove(0)
    }

    #[test]
    fn repeated_large_payload_replacements_use_worker_snapshots_without_ui_hashing() {
        let msg_a = huge_tool_message('A');
        let snap_a = snapshot_messages(std::slice::from_ref(&msg_a));
        let mut doc = SessionDoc::from_snapshots("s", vec![msg_a.clone()], Some(&snap_a));
        let v1 = doc.message_version("a_big", 0);

        hash_message_calls_reset();
        doc.replace_messages_with_snapshots(vec![msg_a.clone()], Some(&snap_a));
        assert_eq!(hash_message_calls(), 0, "UI rehashed with worker snapshots");
        assert_eq!(doc.message_version("a_big", 0), v1);

        // A changed large output is hashed once for the incoming snapshot (on
        // the worker path in production), never for the old cached message.
        let msg_b = huge_tool_message('B');
        let snap_b = snapshot_messages(std::slice::from_ref(&msg_b));
        hash_message_calls_reset();
        doc.replace_messages_with_snapshots(vec![msg_b.clone()], Some(&snap_b));
        assert_eq!(hash_message_calls(), 0);
        assert_ne!(doc.message_version("a_big", 0), v1);

        // Even the fallback path computes only the incoming message digest,
        // never recomputing the old large payload.
        hash_message_calls_reset();
        doc.replace_messages(vec![huge_tool_message('C')]);
        assert_eq!(hash_message_calls(), 1, "old large payload was rehashed");
    }
}
