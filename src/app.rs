//! RSFusion view controller for the native OpenCode client shell.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use rsfusion::core::{Scalar, View};
use rsfusion::mpsc::Receiver;
use rsfusion::types::Color;

use crate::source::{self, DEMO_SESSION_ID, SourceHandle};
use crate::state::{
    MessageSnapshots, SessionEntry, SourceCommand, SourceEvent, SourceMessage, SourceMode,
    WidgetAction, now_ms,
};
use crate::theme::{Palette, ResolvedTheme, ShellColors};
use crate::widget::{ConversationBridge, ConversationViewState};
use opencode_kit::model::{Message, ProseText};

const LOCAL_NOTICE_TTL_MS: i64 = 5 * 60 * 1000;
const MAX_LOCAL_NOTICES_PER_SESSION: usize = 8;
const RECENT_ECHO_TTL_MS: i64 = 5 * 60 * 1000;
const MAX_RECENT_ECHOES_PER_SESSION: usize = 8;
/// Footer status is capped so no long loading/error/server string can force the
/// native window wider than its declared 920px minimum.
const MAX_FOOTER_STATUS_CHARS: usize = 48;

fn truncate_footer_status(raw: &str) -> String {
    let mut chars = raw.chars();
    let mut out: String = chars.by_ref().take(MAX_FOOTER_STATUS_CHARS).collect();
    if chars.next().is_some() {
        out = out
            .chars()
            .take(MAX_FOOTER_STATUS_CHARS.saturating_sub(1))
            .collect();
        while out.ends_with(' ') {
            out.pop();
        }
        out.push('…');
    }
    out
}

fn demo_fallback_message(reason: &str) -> String {
    format!(
        "Could not start the OpenCode server: {reason}\n\n\
         Starting in demo mode instead.\n\n\
         To use a real server, set OPENCODE_SERVER_URL (for example http://127.0.0.1:4096) \
         and, if needed, OPENCODE_SERVER_PASSWORD, then restart OpenCode Native. \
         You can also install the OpenCode CLI or run `opencode serve --service`."
    )
}

fn show_info_dialog(message: &str) {
    if rsfusion::ports::try_with_services(|_| ()).is_some() {
        rsfusion::msgbox_info!("{message}");
    }
}

#[derive(Clone, Debug)]
struct LocalNotice {
    id: String,
    text: String,
    anchor_id: Option<String>,
    created_ms: i64,
}

#[derive(Clone, Debug)]
struct RecentEcho {
    id: String,
    text: String,
    created_ms: i64,
}

#[derive(Clone, Debug, Default)]
struct SessionOverlays {
    notices: Vec<LocalNotice>,
    recent_echoes: Vec<RecentEcho>,
}

#[derive(Clone, Debug)]
struct Generation {
    session_id: String,
    /// Server-compatible prompt user id (from `client::message_id()` for live).
    user_id: String,
    assistant_id: Option<String>,
    live: bool,
    text: String,
    /// Live prompts become accepted when the worker reports `LivePromptAccepted`;
    /// failures before that point leave the doc, composer and loaded flag untouched.
    accepted: bool,
    /// Actual echo message id reported by the server (may differ from user_id).
    echo_id: Option<String>,
}

enum LoadState {
    Loading(String),
    Ready,
    Failed(String),
}

#[derive(View)]
#[view(path = "app.xml", prepare = "#prepare")]
pub struct App {
    // Worker → UI inbox wired by <mpsc> in app.xml. Widget actions use the
    // ConversationWidget's typed `#[event] onaction` deferred callback instead.
    inbox: Receiver<SourceMessage>,

    // Shared handle passed to the self-drawn conversation widget.
    document: Rc<RefCell<ConversationBridge>>,

    // Native shell bindings.
    filter: Scalar<String>,
    project_rows: Scalar<Vec<Vec<String>>>,
    project_selection: Scalar<Vec<usize>>,
    session_rows: Scalar<Vec<Vec<String>>>,
    session_selection: Scalar<Vec<usize>>,
    sidebar_empty: Scalar<bool>,
    sidebar_empty_text: Scalar<String>,
    show_jump_latest: Scalar<bool>,
    session_title: Scalar<String>,
    session_subtitle: Scalar<String>,
    session_status: Scalar<String>,
    source_badge: Scalar<String>,
    status_line: Scalar<String>,
    composer: Scalar<String>,
    bg_color: Scalar<Color>,
    surface_color: Scalar<Color>,
    fg_color: Scalar<Color>,
    muted_color: Scalar<Color>,
    accent_color: Scalar<Color>,

    // Presentation/domain state (not bound directly).
    inbox_tx: rsfusion::mpsc::Sender<SourceMessage>,
    sessions: Vec<SessionEntry>,
    selected: Option<String>,
    visible_sessions: Vec<String>,
    visible_projects: Vec<Option<String>>,
    selected_project: Option<String>,
    generation: Option<Generation>,
    load_state: LoadState,
    mode: SourceMode,
    canvas_theme: rsfusion::theme::Theme,
    palette: Palette,
    source: Option<SourceHandle>,
    active_generation: Option<u64>,
    overlays: HashMap<String, SessionOverlays>,
    next_local_id: u64,
}

impl App {
    pub fn new(mode: SourceMode) -> Self {
        let (inbox_tx, inbox_rx) = rsfusion::mpsc::channel::<SourceMessage>();
        let resolved = ResolvedTheme::resolve();
        let palette = resolved.palette;
        let canvas_theme = resolved.canvas_theme.clone();
        let shell = palette.shell();
        let bridge = ConversationBridge {
            doc: None,
            session_id: String::new(),
            view: ConversationViewState::LoadingLabel {
                label: format!("Starting {}", mode.label()),
            },
            palette,
            theme: canvas_theme.clone(),
            status: "Starting data source…".into(),
            jump_to_latest: false,
        };
        Self {
            inbox: inbox_rx,
            document: Rc::new(RefCell::new(bridge)),
            filter: Scalar::new(String::new()),
            project_rows: Scalar::new(Vec::new()),
            project_selection: Scalar::new(Vec::new()),
            session_rows: Scalar::new(Vec::new()),
            session_selection: Scalar::new(Vec::new()),
            sidebar_empty: Scalar::new(false),
            sidebar_empty_text: Scalar::new(String::new()),
            show_jump_latest: Scalar::new(false),
            session_title: Scalar::new("OpenCode Native".into()),
            session_subtitle: Scalar::new("Starting…".into()),
            session_status: Scalar::new("—".into()),
            source_badge: Scalar::new(mode.label()),
            status_line: Scalar::new("Starting data source…".into()),
            composer: Scalar::new(String::new()),
            bg_color: Scalar::new(shell.background),
            surface_color: Scalar::new(shell.surface),
            fg_color: Scalar::new(shell.foreground),
            muted_color: Scalar::new(shell.muted),
            accent_color: Scalar::new(shell.accent),
            inbox_tx,
            sessions: Vec::new(),
            selected: None,
            visible_sessions: Vec::new(),
            visible_projects: vec![None],
            selected_project: None,
            generation: None,
            load_state: LoadState::Loading(format!("Starting {}", mode.label())),
            mode,
            canvas_theme,
            palette,
            source: None,
            active_generation: None,
            overlays: HashMap::new(),
            next_local_id: 0,
        }
    }

    fn next_id(&mut self, prefix: &str) -> String {
        self.next_local_id = self.next_local_id.wrapping_add(1);
        format!("{prefix}_{}", self.next_local_id)
    }

    fn set_status(&mut self, text: impl Into<String>) {
        let raw = text.into();
        self.status_line.set(truncate_footer_status(&raw));
    }

    fn ready(&mut self) {
        if self.source.is_some() {
            return;
        }
        self.start_source();
    }

    fn start_source(&mut self) -> bool {
        self.source = None;
        let mode = self.mode.clone();
        self.load_state = LoadState::Loading(format!("Starting {}", mode.label()));
        self.set_status(format!("Starting {}…", mode.label()));
        let handle = source::spawn_source(mode, self.inbox_tx.clone());
        let ok = handle.is_some();
        self.active_generation = handle.as_ref().map(SourceHandle::generation);
        self.source = handle;
        if !ok {
            self.load_state = LoadState::Failed("Could not start the data-source worker.".into());
            self.set_status("Could not start the data-source worker.");
        }
        self.sync_view_and_header();
        ok
    }

    fn prepare(&mut self) {
        // Runs after the active backend is installed and before the XML tree is
        // mounted, so `theme::current()` reflects the real OS palette/fonts.
        let resolved = ResolvedTheme::resolve();
        self.apply_resolved_theme(resolved);
    }

    fn apply_resolved_theme(&mut self, resolved: ResolvedTheme) {
        crate::icons::clear_cache();
        self.palette = resolved.palette;
        self.canvas_theme = resolved.canvas_theme;
        let shell: ShellColors = self.palette.shell();
        self.bg_color.set(shell.background);
        self.surface_color.set(shell.surface);
        self.fg_color.set(shell.foreground);
        self.muted_color.set(shell.muted);
        self.accent_color.set(shell.accent);
        let mut bridge = self.document.borrow_mut();
        bridge.palette = self.palette;
        bridge.theme = self.canvas_theme.clone();
        bridge.status = self.status_line.get().clone();
    }

    fn refresh_theme(&mut self) {
        let resolved = ResolvedTheme::resolve();
        let mode = resolved.mode.label();
        self.apply_resolved_theme(resolved);
        self.set_status(format!("Theme refreshed from OS ({mode})"));
        self.sync_view_and_header();
    }

    fn on_source_message(&mut self, message: SourceMessage) {
        if self.active_generation == Some(message.generation) {
            self.on_source_event(message.event);
        }
    }

    fn prune_session_overlays(&mut self, session_id: &str) {
        let now = now_ms();
        let mut removed_ids = Vec::new();
        {
            let overlays = self.overlays.entry(session_id.to_string()).or_default();
            overlays.notices.retain(|n| {
                let keep = now.saturating_sub(n.created_ms) <= LOCAL_NOTICE_TTL_MS;
                if !keep {
                    removed_ids.push(n.id.clone());
                }
                keep
            });
            overlays
                .recent_echoes
                .retain(|e| now.saturating_sub(e.created_ms) <= RECENT_ECHO_TTL_MS);
            if overlays.notices.len() > MAX_LOCAL_NOTICES_PER_SESSION {
                let drain = overlays.notices.len() - MAX_LOCAL_NOTICES_PER_SESSION;
                for removed in overlays.notices.drain(0..drain) {
                    removed_ids.push(removed.id);
                }
            }
            if overlays.recent_echoes.len() > MAX_RECENT_ECHOES_PER_SESSION {
                let drain = overlays.recent_echoes.len() - MAX_RECENT_ECHOES_PER_SESSION;
                overlays.recent_echoes.drain(0..drain);
            }
        }
        if !removed_ids.is_empty()
            && let Some(entry) = self.sessions.iter().find(|s| s.id == session_id)
        {
            let mut doc = entry.doc.borrow_mut();
            for id in removed_ids {
                doc.remove_message(&id);
            }
        }
    }

    fn session_overlays(&mut self, session_id: &str) -> (Vec<LocalNotice>, Vec<RecentEcho>) {
        self.prune_session_overlays(session_id);
        let overlays = self.overlays.entry(session_id.to_string()).or_default();
        (overlays.notices.clone(), overlays.recent_echoes.clone())
    }

    fn push_local_notice(&mut self, session_id: &str, text: &str) {
        self.prune_session_overlays(session_id);
        let anchor_id = self
            .sessions
            .iter()
            .find(|s| s.id == session_id)
            .and_then(|entry| {
                entry
                    .doc
                    .borrow()
                    .messages()
                    .iter()
                    .rev()
                    .find(|m| !m.id().starts_with("msg_local_notice"))
                    .map(|m| m.id().to_string())
            });
        let id = self.next_id("msg_local_notice");
        let notice = LocalNotice {
            id: id.clone(),
            text: text.to_string(),
            anchor_id,
            created_ms: now_ms(),
        };
        if let Some(entry) = self.sessions.iter().find(|s| s.id == session_id) {
            entry.doc.borrow_mut().add_notice(&id, text);
        }
        let overlays = self.overlays.entry(session_id.to_string()).or_default();
        overlays.notices.push(notice);
        while overlays.notices.len() > MAX_LOCAL_NOTICES_PER_SESSION {
            let removed = overlays.notices.remove(0);
            if let Some(entry) = self.sessions.iter().find(|s| s.id == session_id) {
                entry.doc.borrow_mut().remove_message(&removed.id);
            }
        }
    }

    fn record_recent_echo(&mut self, session_id: &str, id: &str, text: &str) {
        self.prune_session_overlays(session_id);
        let overlays = self.overlays.entry(session_id.to_string()).or_default();
        if let Some(existing) = overlays.recent_echoes.iter_mut().find(|e| e.id == id) {
            existing.text = text.to_string();
            existing.created_ms = now_ms();
        } else {
            overlays.recent_echoes.push(RecentEcho {
                id: id.to_string(),
                text: text.to_string(),
                created_ms: now_ms(),
            });
        }
        let len = overlays.recent_echoes.len();
        if len > MAX_RECENT_ECHOES_PER_SESSION {
            overlays
                .recent_echoes
                .drain(0..len - MAX_RECENT_ECHOES_PER_SESSION);
        }
    }

    fn selected_entry(&self) -> Option<&SessionEntry> {
        self.selected
            .as_ref()
            .and_then(|id| self.sessions.iter().find(|s| &s.id == id))
    }

    fn sync_view_and_header(&mut self) {
        struct SelectedInfo {
            id: String,
            title: String,
            project: String,
            directory: String,
            model: String,
            loaded: bool,
            load_error: Option<String>,
            doc: Rc<RefCell<crate::state::SessionDoc>>,
        }
        let selected_info = self.selected_entry().map(|s| SelectedInfo {
            id: s.id.clone(),
            title: s.title.clone(),
            project: s.project.clone(),
            directory: s.directory.clone(),
            model: s.model.clone(),
            loaded: s.loaded,
            load_error: s.load_error.clone(),
            doc: Rc::clone(&s.doc),
        });
        let count = selected_info
            .as_ref()
            .map(|s| s.doc.borrow().message_count())
            .unwrap_or(0);
        let generating_here = selected_info.as_ref().is_some_and(|s| {
            self.generation
                .as_ref()
                .is_some_and(|g| g.session_id == s.id)
        });

        let view = match &self.load_state {
            LoadState::Failed(message) => ConversationViewState::Error {
                message: message.clone(),
            },
            LoadState::Loading(label) if self.sessions.is_empty() => {
                ConversationViewState::LoadingLabel {
                    label: label.clone(),
                }
            }
            _ => match &selected_info {
                Some(s) => {
                    if !s.loaded {
                        match &s.load_error {
                            Some(message) => ConversationViewState::Error {
                                message: format!("Could not load {}: {message}", s.title),
                            },
                            None => ConversationViewState::LoadingLabel {
                                label: format!("Loading {}…", s.title),
                            },
                        }
                    } else if count == 0 {
                        ConversationViewState::Empty {
                            message: "No messages in this session yet. Send a prompt below."
                                .into(),
                        }
                    } else {
                        ConversationViewState::Ready
                    }
                }
                None if self.sessions.is_empty() => ConversationViewState::Empty {
                    message: "No sessions available. Start an OpenCode server and run with --live, or use the demo workspace."
                        .into(),
                },
                None => ConversationViewState::Empty {
                    message: "Choose a session from the sidebar.".into(),
                },
            },
        };

        if !matches!(view, ConversationViewState::Ready) {
            // Loading/Error/Empty state screens have no scrollable conversation;
            // clear stale Jump-to-latest visibility published while detached.
            self.show_jump_latest.set(false);
        }

        if let Some(s) = &selected_info {
            self.session_title.set(s.title.clone());
            let subtitle = if s.directory.is_empty() {
                format!("{} · {}", s.project, s.model)
            } else {
                format!("{} · {} · {}", s.project, s.directory, s.model)
            };
            self.session_subtitle.set(subtitle);
            let status = if generating_here {
                if self.generation.as_ref().is_some_and(|g| g.live) {
                    if self.generation.as_ref().is_some_and(|g| !g.accepted) {
                        "Sending…".into()
                    } else {
                        "Generating…".into()
                    }
                } else {
                    "Streaming…".into()
                }
            } else if !s.loaded {
                if s.load_error.is_some() {
                    "Load failed".into()
                } else {
                    "Loading…".into()
                }
            } else if count == 0 {
                "No messages".into()
            } else {
                format!("{count} messages")
            };
            self.session_status.set(status);
        } else {
            self.session_title.set("No session selected".into());
            self.session_subtitle
                .set("Use the sidebar to choose a conversation".into());
            self.session_status.set("—".into());
        }

        self.source_badge.set(self.mode.label());
        let doc = selected_info.as_ref().map(|s| Rc::clone(&s.doc));
        let session_id = selected_info
            .as_ref()
            .map(|s| s.id.clone())
            .unwrap_or_default();
        let status = self.status_line.get().clone();
        let palette = self.palette;
        let theme = self.canvas_theme.clone();
        let mut bridge = self.document.borrow_mut();
        bridge.doc = doc;
        bridge.session_id = session_id;
        bridge.palette = palette;
        bridge.theme = theme;
        bridge.status = status;
        bridge.view = view;
    }

    fn rebuild_sidebar(&mut self) {
        let snapshot: Vec<(String, String, String, String, String, String)> = self
            .sessions
            .iter()
            .map(|s| {
                (
                    s.id.clone(),
                    s.title.clone(),
                    s.project.clone(),
                    s.directory.clone(),
                    s.model.clone(),
                    s.updated_label.clone(),
                )
            })
            .collect();
        let generating_id = self.generation.as_ref().map(|g| g.session_id.clone());

        // Projects: preserve first-seen order; "All projects" is index 0.
        let mut projects: Vec<Option<String>> = vec![None];
        for (_, _, project, _, _, _) in &snapshot {
            let key = Some(project.clone());
            if !projects.contains(&key) {
                projects.push(key);
            }
        }
        if let Some(selected) = &self.selected_project
            && !projects
                .iter()
                .any(|p| p.as_deref() == Some(selected.as_str()))
        {
            self.selected_project = None;
        }
        let mut project_rows: Vec<Vec<String>> = Vec::new();
        for project in &projects {
            match project {
                None => project_rows.push(vec!["All projects".into(), snapshot.len().to_string()]),
                Some(name) => {
                    let count = snapshot
                        .iter()
                        .filter(|(_, _, project, _, _, _)| project == name)
                        .count();
                    project_rows.push(vec![name.clone(), count.to_string()]);
                }
            }
        }
        let project_index = projects
            .iter()
            .position(|p| p == &self.selected_project)
            .unwrap_or(0);
        self.visible_projects = projects;
        self.project_rows.set(project_rows);
        self.project_selection.set(vec![project_index]);

        let filter = self.filter.get().trim().to_lowercase();
        let mut visible_sessions = Vec::new();
        let mut session_rows = Vec::new();
        for (id, title, project, directory, model, updated) in &snapshot {
            if let Some(selected_project) = &self.selected_project
                && project != selected_project
            {
                continue;
            }
            if !filter.is_empty()
                && !title.to_lowercase().contains(&filter)
                && !project.to_lowercase().contains(&filter)
                && !directory.to_lowercase().contains(&filter)
                && !model.to_lowercase().contains(&filter)
            {
                continue;
            }
            visible_sessions.push(id.clone());
            // Fixed-width two-character indicator slot keeps titles aligned as
            // streaming starts/stops.
            let marker = if generating_id.as_deref() == Some(id.as_str()) {
                "● "
            } else {
                "○ "
            };
            session_rows.push(vec![format!("{marker}{title}"), updated.clone()]);
        }
        let empty = session_rows.is_empty();
        self.sidebar_empty.set(empty);
        self.sidebar_empty_text.set(if empty {
            if !filter.is_empty() {
                "No sessions match your search.".into()
            } else if self.selected_project.is_some() {
                "No sessions in this project.".into()
            } else {
                "No sessions available.".into()
            }
        } else {
            String::new()
        });
        self.visible_sessions = visible_sessions;
        self.session_rows.set(session_rows);
        let selection = self
            .selected
            .as_ref()
            .and_then(|id| self.visible_sessions.iter().position(|s| s == id))
            .map(|idx| vec![idx])
            .unwrap_or_default();
        self.session_selection.set(selection);
    }

    fn request_load_if_needed(&mut self, session_id: &str) {
        let needs_load = self
            .sessions
            .iter()
            .find(|s| s.id == session_id)
            .map(|s| s.live && !s.loaded)
            .unwrap_or(false);
        if !needs_load {
            return;
        }
        if let Some(entry) = self.sessions.iter_mut().find(|s| s.id == session_id) {
            entry.load_error = None;
        }
        let sent = self
            .source
            .as_ref()
            .map(|handle| {
                handle
                    .send(SourceCommand::LoadSession {
                        session_id: session_id.to_owned(),
                    })
                    .is_ok()
            })
            .unwrap_or(false);
        if sent {
            self.set_status(format!("Loading session {session_id}…"));
        } else if self.source.is_some() {
            // A closed channel means the worker is gone; drop the dead handle so
            // Retry/Refresh can respawn it.
            self.source = None;
            self.set_status("Data source stopped — press Refresh to restart.");
        }
    }

    fn open_session(&mut self, id: String) {
        let selection_changed = self.selected.as_deref() != Some(id.as_str());
        if selection_changed {
            self.selected = Some(id.clone());
            self.show_jump_latest.set(false);
        }
        self.request_load_if_needed(&id);
        self.rebuild_sidebar();
        self.sync_view_and_header();
    }

    fn project_clicked(&mut self, index: usize) {
        let Some(project) = self.visible_projects.get(index).cloned() else {
            return;
        };
        self.selected_project = project;
        self.rebuild_sidebar();
        let selected_visible = self
            .selected
            .as_ref()
            .is_some_and(|id| self.visible_sessions.contains(id));
        if !selected_visible && let Some(first) = self.visible_sessions.first().cloned() {
            self.open_session(first);
        }
        self.set_status(if self.visible_sessions.is_empty() {
            format!(
                "No sessions in {}",
                self.selected_project.as_deref().unwrap_or("the workspace")
            )
        } else {
            format!(
                "{} session(s) in {}",
                self.visible_sessions.len(),
                self.selected_project.as_deref().unwrap_or("all projects")
            )
        });
        self.sync_view_and_header();
    }

    fn filter_changed(&mut self) {
        self.rebuild_sidebar();
        self.set_status(format!(
            "{} session(s) match the filter",
            self.visible_sessions.len()
        ));
        self.sync_view_and_header();
    }

    fn session_clicked(&mut self, index: usize) {
        if let Some(id) = self.visible_sessions.get(index).cloned() {
            self.open_session(id);
        }
    }

    fn composer_changed(&mut self) {
        if !self.composer.get().trim().is_empty()
            && self.status_line.get().starts_with("Nothing to send")
        {
            self.set_status(String::new());
        }
    }

    fn send(&mut self) {
        let text = self.composer.get().trim().to_string();
        if text.is_empty() {
            self.set_status("Nothing to send — type a message first.");
            return;
        }
        if self.generation.is_some() {
            self.set_status("Still generating — press Cancel first.");
            return;
        }
        let Some(session_info) = self
            .selected_entry()
            .map(|s| (s.id.clone(), s.live, Rc::clone(&s.doc)))
        else {
            self.set_status("No session selected — pick one in the sidebar first.");
            return;
        };
        let (session_id, live, doc) = session_info;
        let user_id = if live {
            // Server-compatible ascending id so local echo and server page
            // reconcile under the same message id.
            opencode_kit::client::message_id()
        } else {
            self.next_id("msg_local_user")
        };
        let assistant_id = if live {
            None
        } else {
            Some(self.next_id("msg_demo_assistant"))
        };
        let command = SourceCommand::SendPrompt {
            session_id: session_id.clone(),
            user_id: user_id.clone(),
            assistant_id: assistant_id.clone(),
            text: text.clone(),
        };
        // Validate/send to the worker first. A closed/missing source must not
        // leave phantom messages, clear the composer, or flip loaded state.
        let sent = self
            .source
            .as_ref()
            .map(|handle| handle.send(command).is_ok())
            .unwrap_or(false);
        if !sent {
            if self.source.is_some() {
                self.source = None;
            }
            self.set_status("Data source is not running — press Refresh or restart.");
            self.sync_view_and_header();
            return;
        }
        if live {
            // Wait for LivePromptAccepted before touching the doc/composer/loaded
            // flag so a failed prompt is a clean no-op.
            self.generation = Some(Generation {
                session_id: session_id.clone(),
                user_id,
                assistant_id: None,
                live: true,
                text,
                accepted: false,
                echo_id: None,
            });
            self.set_status("Sending prompt to server…");
        } else {
            {
                let mut doc = doc.borrow_mut();
                doc.add_user_message(&user_id, &text);
                if let Some(aid) = &assistant_id {
                    doc.add_assistant_placeholder(aid, now_ms());
                }
            }
            self.generation = Some(Generation {
                session_id,
                user_id,
                assistant_id,
                live: false,
                text: text.clone(),
                accepted: true,
                echo_id: None,
            });
            self.composer.set(String::new());
            self.set_status("Sending to demo worker…");
        }
        self.rebuild_sidebar();
        self.sync_view_and_header();
    }

    fn cancel(&mut self) {
        let Some(generation) = self.generation.clone() else {
            self.set_status("Nothing to cancel.");
            return;
        };
        let sent = self
            .source
            .as_ref()
            .map(|handle| {
                handle
                    .send(SourceCommand::Cancel {
                        session_id: generation.session_id.clone(),
                    })
                    .is_ok()
            })
            .unwrap_or(false);
        if sent {
            self.set_status("Cancelling…");
        } else {
            self.set_status("Cancel failed: data source is not running.");
        }
        self.sync_view_and_header();
    }

    fn refresh(&mut self) {
        let selected = self.selected.clone();
        let mut sent = false;
        if let Some(handle) = &self.source
            && handle
                .send(SourceCommand::Refresh {
                    selected: selected.clone(),
                })
                .is_ok()
        {
            sent = true;
        }
        if !sent {
            // Retry from an error/fatal state must be able to respawn a missing
            // or dead worker.
            let _ = self.start_source();
            if self.source.is_some() {
                self.set_status("Restarted data source — loading sessions…");
            }
            return;
        }
        for entry in &mut self.sessions {
            entry.load_error = None;
        }
        if matches!(self.load_state, LoadState::Failed(_)) {
            self.load_state = LoadState::Loading("Reconnecting…".into());
        }
        self.set_status("Refreshing data source…");
        self.rebuild_sidebar();
        self.sync_view_and_header();
    }

    fn jump_to_latest(&mut self) {
        self.document.borrow_mut().jump_to_latest = true;
        self.show_jump_latest.set(false);
        self.sync_view_and_header();
    }

    fn on_widget_action(&mut self, action: WidgetAction) {
        match action {
            WidgetAction::EditPrompt { text } => {
                self.composer.set(text);
                self.set_status("Loaded into composer — edit and press Send.");
                self.sync_view_and_header();
            }
            WidgetAction::Reload => self.refresh(),
            WidgetAction::FollowBottomChanged { follow_bottom } => {
                self.show_jump_latest.set(!follow_bottom);
            }
        }
    }

    /// Replace a session's messages while injecting tracked local notices at
    /// stable anchors and preserving recent accepted echoes independent of any
    /// active generation. Both overlay sets have bounded TTL and capacity.
    fn apply_transcript(
        &mut self,
        session_id: &str,
        messages: Vec<Message>,
        snapshots: Option<MessageSnapshots>,
    ) {
        let (notices, echoes) = self.session_overlays(session_id);
        if let Some(entry) = self.sessions.iter_mut().find(|s| s.id == session_id) {
            let old_messages = entry.doc.borrow().messages().to_vec();
            let mut incoming_ids: HashSet<String> =
                messages.iter().map(|m| m.id().to_string()).collect();
            let server_ids = incoming_ids.clone();
            let mut result = messages;
            let mut last_placed: HashMap<Option<String>, usize> = HashMap::new();

            for notice in &notices {
                let msg = Message::Notice(opencode_kit::model::Notice {
                    id: notice.id.clone(),
                    kind: opencode_kit::model::NoticeKind::Text(notice.text.clone()),
                });
                let pos = if let Some(anchor) = &notice.anchor_id {
                    let anchor_pos = result
                        .iter()
                        .rposition(|m| m.id() == anchor.as_str())
                        .map(|i| i + 1);
                    let prev_pos = last_placed.get(&Some(anchor.clone())).map(|i| i + 1);
                    anchor_pos
                        .into_iter()
                        .chain(prev_pos)
                        .max()
                        .unwrap_or(result.len())
                } else {
                    result.len()
                };
                let pos = pos.min(result.len());
                result.insert(pos, msg);
                last_placed.insert(notice.anchor_id.clone(), pos);
            }

            for echo in &echoes {
                if incoming_ids.contains(&echo.id) {
                    continue;
                }
                if let Some(old) = old_messages.iter().find(|m| m.id() == echo.id) {
                    result.push(old.clone());
                } else {
                    result.push(Message::User {
                        id: echo.id.clone(),
                        text: ProseText::live(echo.text.clone()),
                    });
                }
                incoming_ids.insert(echo.id.clone());
            }

            {
                let mut doc = entry.doc.borrow_mut();
                doc.replace_messages_with_snapshots(result, snapshots.as_ref());
            }
            entry.loaded = true;
            entry.load_error = None;
            // Once the server page includes an echo, stop preserving it.
            if let Some(overlays) = self.overlays.get_mut(session_id) {
                overlays
                    .recent_echoes
                    .retain(|echo| !server_ids.contains(&echo.id));
            }
        }
    }

    fn fallback_to_demo(&mut self, reason: String) {
        let message = demo_fallback_message(&reason);
        self.mode = SourceMode::Demo;
        self.source = None;
        self.active_generation = None;
        self.generation = None;
        self.selected = None;
        self.sessions.clear();
        self.overlays.clear();
        self.visible_sessions.clear();
        self.visible_projects = vec![None];
        self.selected_project = None;
        self.load_state = LoadState::Loading("Starting DEMO · local fixture".into());
        let _ = self.start_source();
        self.set_status("Server unavailable — using demo mode.");
        self.sync_view_and_header();
        show_info_dialog(&message);
    }

    fn on_source_event(&mut self, event: SourceEvent) {
        match event {
            SourceEvent::Loading { label } => {
                if self.sessions.is_empty() {
                    self.load_state = LoadState::Loading(label.clone());
                    self.set_status(label);
                    self.sync_view_and_header();
                } else {
                    self.set_status(label);
                    self.sync_view_and_header();
                }
            }
            SourceEvent::Initial {
                mode,
                sessions,
                status,
            } => {
                // Keep an explicit `Live` mode exactly as supplied (possibly
                // credentialed) for respawns; managed local mode follows the
                // daemon's actual registered origin.
                if let (SourceMode::LiveLocal { .. }, SourceMode::Live { base }) =
                    (&self.mode, &mode)
                {
                    self.mode = SourceMode::LiveLocal { base: base.clone() };
                }
                let preserve = self.selected.clone();
                self.load_state = LoadState::Ready;
                let entries: Vec<SessionEntry> =
                    sessions.into_iter().map(SessionEntry::from_seed).collect();
                self.sessions = entries;
                self.selected = preserve
                    .filter(|id| self.sessions.iter().any(|s| &s.id == id))
                    .or_else(|| self.sessions.first().map(|s| s.id.clone()));
                self.set_status(status);

                // Demo: the fixture's last assistant message starts streaming.
                self.generation = None;
                if matches!(self.mode, SourceMode::Demo)
                    && let Some(entry) = self.sessions.iter().find(|s| s.id == DEMO_SESSION_ID)
                {
                    let doc = entry.doc.borrow();
                    let user_id =
                        crate::state::last_user_message_id(doc.messages()).unwrap_or_default();
                    if let Some((id, false, _)) = crate::state::assistant_reply_state(
                        doc.messages(),
                        crate::state::last_user_message_id(doc.messages()).as_deref(),
                    ) {
                        self.generation = Some(Generation {
                            session_id: entry.id.clone(),
                            user_id,
                            assistant_id: Some(id),
                            live: false,
                            text: String::new(),
                            accepted: true,
                            echo_id: None,
                        });
                    }
                }
                self.rebuild_sidebar();
                self.sync_view_and_header();
                if let Some(selected) = self.selected.clone() {
                    self.request_load_if_needed(&selected);
                    self.sync_view_and_header();
                }
            }
            SourceEvent::TranscriptLoaded {
                session_id,
                messages,
                snapshots,
                status,
            } => {
                self.apply_transcript(&session_id, messages, snapshots);
                self.set_status(status);
                self.rebuild_sidebar();
                if self.selected.as_deref() == Some(session_id.as_str()) {
                    self.sync_view_and_header();
                }
            }
            SourceEvent::LoadFailed {
                session_id,
                message,
            } => {
                if let Some(entry) = self.sessions.iter_mut().find(|s| s.id == session_id) {
                    entry.load_error = Some(message.clone());
                    entry.loaded = false;
                }
                self.set_status(format!("Could not load session: {message}"));
                self.rebuild_sidebar();
                if self.selected.as_deref() == Some(session_id.as_str()) {
                    self.sync_view_and_header();
                }
            }
            SourceEvent::AssistantDelta {
                session_id,
                message_id,
                kind,
                chunk,
            } => {
                if let Some(entry) = self.sessions.iter().find(|s| s.id == session_id) {
                    let mut doc = entry.doc.borrow_mut();
                    let _ = doc.append_delta(&message_id, kind, &chunk);
                }
                if self.selected.as_deref() == Some(session_id.as_str()) {
                    let status = self.session_status.get().clone();
                    if status.is_empty() || status == "No messages" {
                        self.sync_view_and_header();
                    }
                }
            }
            SourceEvent::AssistantDone {
                session_id,
                message_id,
                cancelled,
                error,
            } => {
                let generation = self
                    .generation
                    .as_ref()
                    .filter(|g| g.session_id == session_id)
                    .cloned();
                // A live prompt that failed before the server accepted it is a
                // clean no-op: no phantom user/assistant messages, composer and
                // loaded flag untouched.
                if generation.as_ref().is_some_and(|g| g.live && !g.accepted)
                    && error.is_some()
                    && !cancelled
                {
                    self.generation = None;
                    let status = format!(
                        "Request failed: {}",
                        error.as_deref().unwrap_or("unknown error")
                    );
                    self.set_status(status);
                    self.rebuild_sidebar();
                    if self.selected.as_deref() == Some(session_id.as_str()) {
                        self.sync_view_and_header();
                    }
                    return;
                }
                let target_id = message_id
                    .clone()
                    .or_else(|| generation.as_ref().and_then(|g| g.assistant_id.clone()));
                let mut notice: Option<String> = None;
                if let Some(entry) = self.sessions.iter().find(|s| s.id == session_id) {
                    let mut doc = entry.doc.borrow_mut();
                    let mut completed = false;
                    if let Some(aid) = target_id.as_deref() {
                        let already_error = doc
                            .find_assistant(aid)
                            .map(|a| a.has_error())
                            .unwrap_or(false);
                        let apply_error = if already_error { None } else { error.clone() };
                        completed = doc.complete_assistant(aid, apply_error, now_ms());
                    }
                    if cancelled {
                        notice = Some("Generation cancelled".into());
                    } else if let Some(err) = &error
                        && !completed
                    {
                        notice = Some(format!("Request failed: {err}"));
                    }
                }
                if let Some(text) = notice {
                    self.push_local_notice(&session_id, &text);
                }
                if generation.is_some() {
                    self.generation = None;
                }
                let status = if cancelled {
                    "Cancelled.".to_string()
                } else if let Some(err) = &error {
                    format!("Request failed: {err}")
                } else {
                    "Ready.".to_string()
                };
                self.set_status(status);
                self.rebuild_sidebar();
                if self.selected.as_deref() == Some(session_id.as_str()) {
                    self.sync_view_and_header();
                }
            }
            SourceEvent::CancelFailed {
                session_id,
                message,
            } => {
                self.push_local_notice(
                    &session_id,
                    &format!("Could not stop generation: {message}"),
                );
                self.set_status(format!("Cancel failed: {message}"));
                self.rebuild_sidebar();
                if self.selected.as_deref() == Some(session_id.as_str()) {
                    self.sync_view_and_header();
                }
            }
            SourceEvent::LivePromptAccepted {
                session_id,
                message_id,
            } => {
                let echo = self.generation.as_mut().and_then(|g| {
                    if g.session_id == session_id && g.live && !g.accepted {
                        g.accepted = true;
                        let echo_id = message_id
                            .filter(|id| !id.is_empty())
                            .unwrap_or_else(|| g.user_id.clone());
                        g.echo_id = Some(echo_id.clone());
                        Some((echo_id, g.text.clone()))
                    } else {
                        None
                    }
                });
                if let Some((echo_id, text)) = echo {
                    if let Some(entry) = self.sessions.iter_mut().find(|s| s.id == session_id) {
                        {
                            let mut doc = entry.doc.borrow_mut();
                            if !doc.messages().iter().any(|m| m.id() == echo_id.as_str()) {
                                doc.add_user_message(&echo_id, &text);
                            }
                        }
                        // Acceptance makes an unloaded/load-error session usable
                        // immediately (the local echo is already visible).
                        entry.loaded = true;
                        entry.load_error = None;
                    }
                    self.record_recent_echo(&session_id, &echo_id, &text);
                    if self.composer.get().trim() == text {
                        self.composer.set(String::new());
                    }
                }
                self.set_status("Prompt accepted — waiting for the reply…");
                self.rebuild_sidebar();
                if self.selected.as_deref() == Some(session_id.as_str()) {
                    self.sync_view_and_header();
                }
            }
            SourceEvent::FallbackToDemo { reason } => {
                self.fallback_to_demo(reason);
            }
            SourceEvent::Status { message } => {
                self.set_status(message);
                self.sync_view_and_header();
            }
            SourceEvent::Error {
                context,
                message,
                fatal,
            } => {
                if fatal {
                    let full = if context.is_empty() {
                        message
                    } else {
                        format!("{context}: {message}")
                    };
                    self.load_state = LoadState::Failed(full.clone());
                    self.set_status(full);
                    self.sync_view_and_header();
                } else {
                    self.set_status(format!("{context}: {message}"));
                    self.sync_view_and_header();
                }
            }
        }
    }
}

/// Entry point used by `main.rs`.
pub fn run() {
    let mode = source::resolve_source_mode();
    rsfusion::runner::run(App::new(mode));
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsfusion::core::View;
    use rsfusion::runner::IntoView;
    use rsfusion::tree::WidgetKind;

    fn demo_app_with_channel() -> (App, std::sync::mpsc::Receiver<SourceCommand>) {
        let mut app = App::new(SourceMode::Demo);
        let (tx, rx) = std::sync::mpsc::channel();
        app.source = Some(SourceHandle::detached_for_test(tx));
        app.active_generation = app.source.as_ref().map(SourceHandle::generation);
        let sessions = source::demo_sessions().expect("demo fixtures");
        app.on_source_event(SourceEvent::Initial {
            mode: SourceMode::Demo,
            sessions,
            status: "demo ready".into(),
        });
        (app, rx)
    }

    fn live_app_with_channel() -> (App, std::sync::mpsc::Receiver<SourceCommand>) {
        let mut app = App::new(SourceMode::Live {
            base: "http://127.0.0.1:4096".into(),
        });
        let (tx, rx) = std::sync::mpsc::channel();
        app.source = Some(SourceHandle::detached_for_test(tx));
        app.active_generation = app.source.as_ref().map(SourceHandle::generation);
        app.mode = SourceMode::Live {
            base: "http://127.0.0.1:4096".into(),
        };
        let sessions = vec![
            crate::state::SessionSeed {
                id: "ses_live".into(),
                title: "Live session".into(),
                project: "proj".into(),
                directory: "/tmp/proj".into(),
                model: "Model".into(),
                updated_label: "now".into(),
                updated_ms: now_ms(),
                messages: Vec::new(),
                loaded: true,
                live: true,
                snapshots: None,
            },
            crate::state::SessionSeed {
                id: "ses_unloaded".into(),
                title: "Unloaded".into(),
                project: "proj".into(),
                directory: "/tmp/proj".into(),
                model: "Model".into(),
                updated_label: "now".into(),
                updated_ms: now_ms(),
                messages: Vec::new(),
                loaded: false,
                live: true,
                snapshots: None,
            },
        ];
        app.on_source_event(SourceEvent::Initial {
            mode: SourceMode::Live {
                base: "http://127.0.0.1:4096".into(),
            },
            sessions,
            status: "live ready".into(),
        });
        (app, rx)
    }

    #[test]
    fn shell_view_builds_all_required_native_widgets_without_misleading_shortcuts() {
        let app = App::new(SourceMode::Demo);
        let mut view = IntoView::into_view(app);
        let tree = view.view();
        let mut kinds: Vec<WidgetKind> = tree
            .all_nodes()
            .into_iter()
            .map(|id| tree.node(id).kind)
            .collect();
        kinds.sort_by_key(|k| format!("{k:?}"));
        for expected in [
            WidgetKind::Window,
            WidgetKind::Splitter,
            WidgetKind::Table,
            WidgetKind::TextField,
            WidgetKind::TextArea,
            WidgetKind::Button,
            WidgetKind::SelfDrawn,
        ] {
            assert!(
                kinds.contains(&expected),
                "expected a {expected:?} widget in the shell"
            );
        }
        let xml = include_str!("../views/app.xml");
        assert!(!xml.contains("<Shortcut key=\"Enter\""));
        assert!(!xml.contains("<Shortcut key=\"Escape\""));
        assert!(xml.contains("Refresh theme"));
        assert!(!xml.contains("Enter sends"));
        assert!(xml.contains("Jump to latest"));
        assert!(xml.contains("Drag to select · Ctrl/Cmd+C · F5"));
        assert!(!xml.contains("Ctrl/Cmd+C copies · F5 refreshes"));
    }

    #[test]
    fn demo_initial_opens_first_session_and_sets_up_streaming() {
        let (mut app, _rx) = demo_app_with_channel();
        assert_eq!(app.sessions.len(), 4);
        assert_eq!(app.selected.as_deref(), Some(DEMO_SESSION_ID));
        assert_eq!(app.visible_sessions.len(), 4);
        assert_eq!(app.project_rows.get().len(), 3); // All + 2 projects
        assert!(app.generation.is_some());
        let bridge = app.document.borrow();
        assert_eq!(bridge.session_id, DEMO_SESSION_ID);
        assert!(matches!(bridge.view, ConversationViewState::Ready));
        assert!(bridge.doc.is_some());
        // Default transcript is only the clean mock sequence (4 messages).
        let default_messages = app.sessions[0].doc.borrow();
        assert_eq!(default_messages.message_count(), 4);
        assert!(
            default_messages
                .messages()
                .iter()
                .all(|m| !matches!(m, Message::Assistant(a) if a.has_error()))
        );
        drop(default_messages);
        drop(bridge);
        assert_eq!(app.session_title.get(), "Refactor transcript layout");

        // The richer fixture history stays reachable from the sidebar.
        assert!(
            app.visible_sessions
                .iter()
                .any(|id| id == source::DEMO_RICH_SESSION_ID)
        );
        let rich = app
            .sessions
            .iter()
            .find(|s| s.id == source::DEMO_RICH_SESSION_ID)
            .expect("rich demo session");
        assert!(
            rich.doc
                .borrow()
                .messages()
                .iter()
                .any(|m| matches!(m, Message::Assistant(a) if a.has_error()))
        );
        app.open_session(source::DEMO_RICH_SESSION_ID.into());
        assert_eq!(app.selected.as_deref(), Some(source::DEMO_RICH_SESSION_ID));
        assert_eq!(
            app.document.borrow().session_id,
            source::DEMO_RICH_SESSION_ID
        );
        assert_eq!(app.session_title.get(), "Rich transcript fixtures");
    }

    #[test]
    fn empty_send_does_not_append_messages_or_clear_input() {
        let (mut app, rx) = demo_app_with_channel();
        app.generation = None;
        app.composer.set("   \n  ".into());
        let before = app.sessions[0].doc.borrow().message_count();
        app.send();
        assert_eq!(app.sessions[0].doc.borrow().message_count(), before);
        assert!(app.status_line.get().contains("Nothing to send"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn demo_send_streams_deltas_and_completes() {
        let (mut app, rx) = demo_app_with_channel();
        app.generation = None;
        app.composer.set("hello worker".into());
        let before = app.sessions[0].doc.borrow().message_count();
        app.send();
        assert_eq!(app.sessions[0].doc.borrow().message_count(), before + 2);
        assert!(app.composer.get().is_empty());
        assert!(app.generation.as_ref().is_some_and(|g| g.accepted));
        let cmd = rx.try_recv().expect("send command");
        let (session_id, assistant_id) = match cmd {
            SourceCommand::SendPrompt {
                session_id,
                assistant_id,
                text,
                ..
            } => {
                assert_eq!(text, "hello worker");
                (session_id, assistant_id.expect("assistant id"))
            }
            other => panic!("unexpected command: {other:?}"),
        };
        app.on_source_event(SourceEvent::AssistantDelta {
            session_id: session_id.clone(),
            message_id: assistant_id.clone(),
            kind: crate::state::DeltaKind::Text,
            chunk: "streamed".into(),
        });
        let doc = app.sessions[0].doc.clone();
        let text = {
            let doc = doc.borrow();
            doc.find_assistant(&assistant_id)
                .and_then(|a| match a.parts.last() {
                    Some(opencode_kit::model::Part::Text { text }) => {
                        Some(text.as_cow().into_owned())
                    }
                    _ => None,
                })
                .unwrap_or_default()
        };
        assert_eq!(text, "streamed");
        app.on_source_event(SourceEvent::AssistantDone {
            session_id,
            message_id: Some(assistant_id.clone()),
            cancelled: false,
            error: None,
        });
        assert!(app.generation.is_none());
        assert!(
            doc.borrow()
                .find_assistant(&assistant_id)
                .unwrap()
                .completed
                .is_some()
        );
    }

    #[test]
    fn failed_send_with_closed_channel_leaves_no_phantom_and_keeps_composer() {
        let (mut app, rx) = demo_app_with_channel();
        app.generation = None;
        drop(rx); // close command channel
        app.composer.set("do not lose me".into());
        let before_msgs = app.sessions[0].doc.borrow().message_count();
        let before_loaded = app.sessions[0].loaded;
        app.send();
        assert_eq!(app.sessions[0].doc.borrow().message_count(), before_msgs);
        assert_eq!(app.sessions[0].loaded, before_loaded);
        assert_eq!(app.composer.get(), "do not lose me");
        assert!(app.generation.is_none());
        assert!(app.status_line.get().contains("not running"));
    }

    #[test]
    fn live_failed_send_before_accept_does_not_mutate_doc_composer_or_loaded() {
        let (mut app, rx) = live_app_with_channel();
        app.on_source_event(SourceEvent::LoadFailed {
            session_id: "ses_unloaded".into(),
            message: "temporary".into(),
        });
        app.open_session("ses_unloaded".into());
        let _ = rx.try_recv(); // drain the LoadSession command from open_session
        app.composer.set("hello live".into());
        let before_msgs = app.sessions[1].doc.borrow().message_count();
        let before_loaded = app.sessions[1].loaded;
        app.send();
        // Command was sent; doc/composer/loaded unchanged while awaiting acceptance.
        assert!(matches!(
            rx.try_recv(),
            Ok(SourceCommand::SendPrompt { .. })
        ));
        assert_eq!(app.sessions[1].doc.borrow().message_count(), before_msgs);
        assert!(!app.sessions[1].loaded);
        assert_eq!(app.composer.get(), "hello live");
        assert!(!before_loaded);
        // Server rejects; should remain a clean no-op with composer preserved.
        app.on_source_event(SourceEvent::AssistantDone {
            session_id: "ses_unloaded".into(),
            message_id: None,
            cancelled: false,
            error: Some("validation failed".into()),
        });
        assert!(app.generation.is_none());
        assert_eq!(app.sessions[1].doc.borrow().message_count(), before_msgs);
        assert!(!app.sessions[1].loaded);
        assert_eq!(app.composer.get(), "hello live");
        assert!(app.status_line.get().contains("validation failed"));
    }

    #[test]
    fn live_send_acceptance_uses_returned_echo_id_when_it_differs_from_prompt_id() {
        let (mut app, rx) = live_app_with_channel();
        app.composer.set("hello live".into());
        app.send();
        let prompt_id = app.generation.as_ref().unwrap().user_id.clone();
        // Server-compatible ascending message id, not a local counter id.
        assert!(prompt_id.starts_with("msg_"), "prompt id was {prompt_id}");
        assert!(
            prompt_id[4..16].chars().all(|c| c.is_ascii_hexdigit()),
            "prompt id was not an ascending server-style id: {prompt_id}"
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(SourceCommand::SendPrompt { .. })
        ));
        assert!(!app.generation.as_ref().unwrap().accepted);
        let returned = "msg_server_returned_echo_42";
        app.on_source_event(SourceEvent::LivePromptAccepted {
            session_id: "ses_live".into(),
            message_id: Some(returned.into()),
        });
        let generation = app.generation.as_ref().unwrap();
        assert!(generation.accepted);
        assert_eq!(generation.echo_id.as_deref(), Some(returned));
        assert!(app.composer.get().is_empty());
        let doc = app.sessions[0].doc.borrow();
        assert!(doc.messages().iter().any(|m| m.id() == returned));
        assert!(!doc.messages().iter().any(|m| m.id() == prompt_id));
        drop(doc);
        // A server page containing the returned echo reconciles without duplicate.
        let server_echo = Message::User {
            id: returned.into(),
            text: ProseText::live("hello live".into()),
        };
        app.on_source_event(SourceEvent::TranscriptLoaded {
            session_id: "ses_live".into(),
            messages: vec![server_echo],
            snapshots: None,
            status: "Streaming from server…".into(),
        });
        assert_eq!(
            app.sessions[0]
                .doc
                .borrow()
                .messages()
                .iter()
                .filter(|m| m.id() == returned)
                .count(),
            1
        );
    }

    #[test]
    fn live_acceptance_on_unloaded_load_error_session_marks_loaded_and_clears_error() {
        let (mut app, rx) = live_app_with_channel();
        app.open_session("ses_unloaded".into());
        let _ = rx.try_recv(); // LoadSession
        app.on_source_event(SourceEvent::LoadFailed {
            session_id: "ses_unloaded".into(),
            message: "timeout".into(),
        });
        assert!(matches!(
            app.document.borrow().view,
            ConversationViewState::Error { .. }
        ));
        app.composer.set("retry live prompt".into());
        app.send();
        let _ = rx.try_recv(); // SendPrompt
        app.on_source_event(SourceEvent::LivePromptAccepted {
            session_id: "ses_unloaded".into(),
            message_id: Some("msg_echo_unloaded".into()),
        });
        let entry = app
            .sessions
            .iter()
            .find(|s| s.id == "ses_unloaded")
            .unwrap();
        assert!(entry.loaded);
        assert!(entry.load_error.is_none());
        assert!(
            entry
                .doc
                .borrow()
                .messages()
                .iter()
                .any(|m| m.id() == "msg_echo_unloaded")
        );
        assert!(matches!(
            app.document.borrow().view,
            ConversationViewState::Ready
        ));
        assert!(!app.session_status.get().contains("Load failed"));
        assert!(app.composer.get().is_empty());
    }

    #[test]
    fn stale_worker_generation_events_are_ignored() {
        let (mut app, _rx) = demo_app_with_channel();
        let active = app.active_generation.expect("active generation");
        app.on_source_message(SourceMessage {
            generation: active.wrapping_add(1),
            event: SourceEvent::Status {
                message: "stale worker status".into(),
            },
        });
        assert!(!app.status_line.get().contains("stale"));
        app.on_source_message(SourceMessage {
            generation: active,
            event: SourceEvent::Status {
                message: "current worker status".into(),
            },
        });
        assert!(app.status_line.get().contains("current worker"));
    }

    #[test]
    fn local_notices_use_stable_anchors_and_bounded_lifetime() {
        let (mut app, _rx) = demo_app_with_channel();
        let base_messages = app.sessions[0].doc.borrow().messages().to_vec();
        let anchor_id = base_messages.last().unwrap().id().to_string();
        app.push_local_notice(DEMO_SESSION_ID, "first notice");
        app.push_local_notice(DEMO_SESSION_ID, "second notice");
        let mut incoming = base_messages.clone();
        incoming.push(Message::User {
            id: "server_extra".into(),
            text: ProseText::live("extra".into()),
        });
        app.on_source_event(SourceEvent::TranscriptLoaded {
            session_id: DEMO_SESSION_ID.into(),
            messages: incoming.clone(),
            snapshots: None,
            status: "reloaded".into(),
        });
        let ids: Vec<String> = app.sessions[0]
            .doc
            .borrow()
            .messages()
            .iter()
            .map(|m| m.id().to_string())
            .collect();
        let anchor_pos = ids.iter().position(|id| id == &anchor_id).unwrap();
        assert!(ids[anchor_pos + 1].starts_with("msg_local_notice"));
        assert!(ids[anchor_pos + 2].starts_with("msg_local_notice"));
        assert_eq!(ids[anchor_pos + 3], "server_extra");
        // Re-applying the same page does not duplicate notices.
        app.on_source_event(SourceEvent::TranscriptLoaded {
            session_id: DEMO_SESSION_ID.into(),
            messages: incoming,
            snapshots: None,
            status: "reloaded".into(),
        });
        let notice_count = app.sessions[0]
            .doc
            .borrow()
            .messages()
            .iter()
            .filter(|m| m.id().starts_with("msg_local_notice"))
            .count();
        assert_eq!(notice_count, 2);

        // Capacity bound: pushing many notices keeps only the newest N.
        for i in 0..12 {
            app.push_local_notice(DEMO_SESSION_ID, &format!("bounded {i}"));
        }
        let notices = app.sessions[0]
            .doc
            .borrow()
            .messages()
            .iter()
            .filter(|m| m.id().starts_with("msg_local_notice"))
            .count();
        assert!(notices <= MAX_LOCAL_NOTICES_PER_SESSION);
        assert!(app.overlays[DEMO_SESSION_ID].notices.len() <= MAX_LOCAL_NOTICES_PER_SESSION);

        // TTL bound: expired notices are pruned from both overlay and doc.
        let overlays = app.overlays.get_mut(DEMO_SESSION_ID).unwrap();
        for notice in &mut overlays.notices {
            notice.created_ms = now_ms() - LOCAL_NOTICE_TTL_MS - 1;
        }
        app.apply_transcript(DEMO_SESSION_ID, base_messages, None);
        assert!(app.overlays[DEMO_SESSION_ID].notices.is_empty());
        assert_eq!(
            app.sessions[0]
                .doc
                .borrow()
                .messages()
                .iter()
                .filter(|m| m.id().starts_with("msg_local_notice"))
                .count(),
            0
        );
    }

    #[test]
    fn recent_echo_survives_generation_clear_until_server_page_contains_it() {
        let (mut app, _rx) = live_app_with_channel();
        app.composer.set("hello live".into());
        app.send();
        app.on_source_event(SourceEvent::LivePromptAccepted {
            session_id: "ses_live".into(),
            message_id: Some("msg_recent_echo".into()),
        });
        // Generation finishes/clears before a stale page arrives without the echo.
        app.generation = None;
        app.on_source_event(SourceEvent::TranscriptLoaded {
            session_id: "ses_live".into(),
            messages: Vec::new(),
            snapshots: None,
            status: "stale page".into(),
        });
        assert!(
            app.sessions[0]
                .doc
                .borrow()
                .messages()
                .iter()
                .any(|m| m.id() == "msg_recent_echo")
        );
        // Still preserved exactly once across another stale page.
        app.on_source_event(SourceEvent::TranscriptLoaded {
            session_id: "ses_live".into(),
            messages: Vec::new(),
            snapshots: None,
            status: "stale page".into(),
        });
        assert_eq!(
            app.sessions[0]
                .doc
                .borrow()
                .messages()
                .iter()
                .filter(|m| m.id() == "msg_recent_echo")
                .count(),
            1
        );
        // Once the server page includes it, reconciliation removes preservation.
        let page = vec![Message::User {
            id: "msg_recent_echo".into(),
            text: ProseText::live("hello live".into()),
        }];
        app.on_source_event(SourceEvent::TranscriptLoaded {
            session_id: "ses_live".into(),
            messages: page,
            snapshots: None,
            status: "caught up".into(),
        });
        assert_eq!(
            app.sessions[0]
                .doc
                .borrow()
                .messages()
                .iter()
                .filter(|m| m.id() == "msg_recent_echo")
                .count(),
            1
        );
        assert!(app.overlays["ses_live"].recent_echoes.is_empty());
    }

    #[test]
    fn cancel_adds_notice_and_notice_survives_transcript_replacement() {
        let (mut app, rx) = demo_app_with_channel();
        app.cancel();
        assert!(matches!(rx.try_recv(), Ok(SourceCommand::Cancel { .. })));
        let generation = app.generation.clone().unwrap();
        let before = app.sessions[0].doc.borrow().message_count();
        app.on_source_event(SourceEvent::AssistantDone {
            session_id: generation.session_id.clone(),
            message_id: generation.assistant_id,
            cancelled: true,
            error: None,
        });
        assert!(app.generation.is_none());
        assert_eq!(app.sessions[0].doc.borrow().message_count(), before + 1);
        assert!(app.status_line.get().contains("Cancelled"));
        // A stale reload afterwards must not wipe the cancellation notice.
        let messages = source::demo_sessions().unwrap().remove(0).messages;
        app.on_source_event(SourceEvent::TranscriptLoaded {
            session_id: generation.session_id,
            messages,
            snapshots: None,
            status: "Stopped — session refreshed".into(),
        });
        assert!(app.sessions[0]
            .doc
            .borrow()
            .messages()
            .iter()
            .any(|m| matches!(m, Message::Notice(n) if format!("{:?}", n.kind).contains("Generation cancelled"))));
    }

    #[test]
    fn cancel_failure_surfaces_error_without_clearing_generation() {
        let (mut app, _rx) = demo_app_with_channel();
        let before_gen = app.generation.clone().unwrap();
        app.on_source_event(SourceEvent::CancelFailed {
            session_id: before_gen.session_id.clone(),
            message: "server refused".into(),
        });
        assert!(app.generation.is_some());
        assert!(app.status_line.get().contains("Cancel failed"));
        assert!(app.sessions[0]
            .doc
            .borrow()
            .messages()
            .iter()
            .any(|m| matches!(m, Message::Notice(n) if format!("{:?}", n.kind).contains("Could not stop generation"))));
    }

    #[test]
    fn sidebar_project_filter_status_and_empty_search_state_work() {
        let (mut app, _rx) = demo_app_with_channel();
        assert_eq!(app.visible_projects.len(), 3);
        let rune_idx = app
            .visible_projects
            .iter()
            .position(|p| p.as_deref() == Some("opencode-rune"))
            .unwrap();
        app.project_clicked(rune_idx);
        assert_eq!(app.visible_sessions.len(), 1);
        assert_eq!(app.selected.as_deref(), Some("ses_demo_research"));
        assert!(app.status_line.get().contains("opencode-rune"));
        // Fixed-width indicator slots: generated and idle rows share prefix shape.
        let rows = app.session_rows.get();
        for row in rows {
            let prefix = row[0].chars().take(2).collect::<String>();
            assert!(prefix == "● " || prefix == "○ ");
        }
        app.filter.set("zzzz-no-match".into());
        app.filter_changed();
        assert!(app.visible_sessions.is_empty());
        assert!(*app.sidebar_empty.get());
        assert!(app.sidebar_empty_text.get().contains("No sessions match"));
        assert!(app.status_line.get().contains("0 session(s)"));
    }

    #[test]
    fn load_failure_is_recoverable_error_state_and_retry_can_respawn() {
        let (mut app, _rx) = live_app_with_channel();
        app.open_session("ses_unloaded".into());
        app.on_source_event(SourceEvent::LoadFailed {
            session_id: "ses_unloaded".into(),
            message: "timeout".into(),
        });
        assert!(matches!(
            app.document.borrow().view,
            ConversationViewState::Error { .. }
        ));
        // Dead/missing worker: Retry (Reload action) must respawn it.
        app.source = None;
        let mode = app.mode.clone();
        assert!(matches!(mode, SourceMode::Live { .. }));
        app.on_widget_action(WidgetAction::Reload);
        assert!(app.source.is_some());
        assert!(matches!(app.load_state, LoadState::Loading(_)));
        // Drop respawned live worker; bounded shutdown should be quick.
        let start = std::time::Instant::now();
        app.source = None;
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn refresh_theme_follows_os_current_and_has_single_status_label() {
        let mut app = App::new(SourceMode::Demo);
        let mut base = rsfusion::theme::Theme::dark();
        base.palette.background = Color::Custom(7, 9, 13);
        base.palette.foreground = Color::Custom(240, 242, 246);
        base.ui_font.family = "Inter Test".into();
        base.ui_font.size = 15;
        base.monospace_font.family = "Mono Test".into();
        base.monospace_font.size = 14;
        let resolved = ResolvedTheme::from_base(base.clone());
        app.apply_resolved_theme(resolved);
        assert_eq!(app.palette.canvas_bg, Color::Custom(7, 9, 13));
        assert_eq!(app.palette.text, Color::Custom(240, 242, 246));
        assert_eq!(app.palette.mode, crate::theme::ThemeMode::Dark);
        assert_eq!(app.bg_color.get(), &Color::Custom(7, 9, 13));
        let bridge = app.document.borrow();
        assert_eq!(bridge.palette.canvas_bg, app.palette.canvas_bg);
        assert_eq!(bridge.theme.ui_font.family, "Inter Test");
        assert_eq!(bridge.theme.ui_font.size, 15);
        assert_eq!(bridge.theme.monospace_font.family, "Mono Test");
        assert_eq!(bridge.theme.monospace_font.size, 14);
        drop(bridge);
        app.refresh_theme();
        let curr = rsfusion::theme::current();
        assert_eq!(app.canvas_theme.palette, curr.palette);
        assert_eq!(app.document.borrow().theme.palette, curr.palette);
        assert_eq!(curr.dark, app.palette.mode == crate::theme::ThemeMode::Dark);
        assert!(
            app.status_line
                .get()
                .starts_with("Theme refreshed from OS (")
        );
        assert!(!app.status_line.get().contains("Dark (Dark)"));
    }

    #[test]
    fn fallback_to_demo_shows_env_hint_and_switches_source_mode() {
        let message = demo_fallback_message("OpenCode CLI was not found");
        assert!(message.contains("OpenCode CLI was not found"));
        assert!(message.contains("OPENCODE_SERVER_URL"));
        assert!(message.contains("OPENCODE_SERVER_PASSWORD"));
        assert!(message.contains("demo mode"));

        let mut app = App::new(SourceMode::LiveLocal {
            base: "http://127.0.0.1:4096".into(),
        });
        app.on_source_event(SourceEvent::FallbackToDemo {
            reason: "OpenCode CLI was not found".into(),
        });
        assert_eq!(app.mode, SourceMode::Demo);
        assert!(app.source.is_some());
        assert!(app.source_badge.get().contains("DEMO"));
        assert!(app.status_line.get().to_lowercase().contains("demo"));
        app.source = None;
    }

    #[test]
    fn managed_local_mode_reports_actual_registered_origin() {
        let mut app = App::new(SourceMode::LiveLocal {
            base: "http://127.0.0.1:4096".into(),
        });
        let sessions = source::demo_sessions().unwrap();
        app.on_source_event(SourceEvent::Initial {
            mode: SourceMode::Live {
                base: "http://127.0.0.1:49374".into(),
            },
            sessions,
            status: "connected".into(),
        });
        assert_eq!(
            app.mode,
            SourceMode::LiveLocal {
                base: "http://127.0.0.1:49374".into()
            }
        );
        assert!(app.source_badge.get().contains("49374"));
    }

    #[test]
    fn fatal_error_shows_error_state_and_reload_action_restarts_missing_worker() {
        let mut app = App::new(SourceMode::Live {
            base: "http://user:pw@127.0.0.1:9/path?token=secret".into(),
        });
        app.on_source_event(SourceEvent::Error {
            context: "Connect".into(),
            message: "refused".into(),
            fatal: true,
        });
        assert!(matches!(
            app.document.borrow().view,
            ConversationViewState::Error { .. }
        ));
        // No pre-installed channel => Reload respawns worker, keeping raw mode.
        app.on_widget_action(WidgetAction::Reload);
        assert!(app.source.is_some());
        assert!(!app.source_badge.get().contains("secret"));
        assert!(!app.source_badge.get().contains("user"));
        app.source = None;
        app.on_widget_action(WidgetAction::EditPrompt {
            text: "edited prompt".into(),
        });
        assert_eq!(app.composer.get(), "edited prompt");
        assert!(app.status_line.get().contains("press Send"));
    }

    #[test]
    fn in_flight_load_replacement_preserves_accepted_local_echo() {
        let (mut app, _rx) = live_app_with_channel();
        app.composer.set("hello live".into());
        app.send();
        let echo_id = app.generation.as_ref().unwrap().user_id.clone();
        app.on_source_event(SourceEvent::LivePromptAccepted {
            session_id: "ses_live".into(),
            message_id: Some(echo_id.clone()),
        });
        // A stale LoadSession response for the same session arrives before the
        // server page includes the prompt: the accepted echo must not vanish.
        app.on_source_event(SourceEvent::TranscriptLoaded {
            session_id: "ses_live".into(),
            messages: Vec::new(),
            snapshots: None,
            status: "Loaded 0 messages".into(),
        });
        let doc = app.sessions[0].doc.borrow();
        assert!(doc.messages().iter().any(|m| m.id() == echo_id));
        assert!(app.sessions[0].loaded);
    }

    #[test]
    fn transcript_loaded_with_empty_messages_clears_old_session_messages() {
        let (mut app, _rx) = live_app_with_channel();
        app.sessions[0]
            .doc
            .borrow_mut()
            .add_user_message("old_u", "stale");
        assert_eq!(app.sessions[0].doc.borrow().message_count(), 1);
        app.on_source_event(SourceEvent::TranscriptLoaded {
            session_id: "ses_live".into(),
            messages: Vec::new(),
            snapshots: None,
            status: "Loaded 0 messages".into(),
        });
        assert_eq!(app.sessions[0].doc.borrow().message_count(), 0);
        assert!(app.sessions[0].loaded);
    }

    #[test]
    fn footer_status_is_bounded_for_longest_statuses() {
        let longest_statuses = [
            "Demo workspace loaded — fixtures parsed on the worker thread with opencode-kit",
            "Connected — loaded session list, message read failed: upstream unexpectedly reset the connection",
            "Connect: No OpenCode server is listening at https://user:secret@example.com:8443. Run without --live for the offline demo, or start `opencode serve`.",
            "Cancel failed: Server did not interrupt the session (interrupted=false).",
            &"x".repeat(500),
        ];
        for raw in longest_statuses {
            let shown = truncate_footer_status(raw);
            assert!(
                shown.chars().count() <= MAX_FOOTER_STATUS_CHARS,
                "footer status too long ({} chars): {shown}",
                shown.chars().count()
            );
            if raw.chars().count() > MAX_FOOTER_STATUS_CHARS {
                assert!(shown.ends_with('…'), "expected ellipsis for {shown}");
            }
        }
        let mut app = App::new(SourceMode::Demo);
        app.set_status("y".repeat(1000));
        let shown = app.status_line.get().clone();
        assert!(shown.chars().count() <= MAX_FOOTER_STATUS_CHARS);
        assert!(shown.ends_with('…'));
    }

    #[test]
    fn typed_widget_events_are_deferred_and_drive_native_jump_visibility() {
        use rsfusion::input::InputEvent;
        use rsfusion::ports::dummy::DummyBackend;
        use rsfusion::runner::{event_public, flush_view_public};
        use rsfusion::tree::Event;
        use rsfusion::types::{PropKind, PropValue};

        let mut app = App::new(SourceMode::Demo);
        let (tx, _rx) = std::sync::mpsc::channel();
        app.source = Some(SourceHandle::detached_for_test(tx));
        app.active_generation = app.source.as_ref().map(SourceHandle::generation);
        let sessions = source::demo_sessions().expect("demo fixtures");
        app.on_source_event(SourceEvent::Initial {
            mode: SourceMode::Demo,
            sessions,
            status: "demo ready".into(),
        });
        app.open_session(source::DEMO_RICH_SESSION_ID.into());
        assert_eq!(
            app.selected.as_deref(),
            Some(source::DEMO_RICH_SESSION_ID)
        );

        let mut view = IntoView::into_view(app);
        let mut tree = view.view();
        let mut backend = DummyBackend::new();
        flush_view_public(&mut view, &mut tree, &mut backend);

        let widget_id = tree
            .all_nodes()
            .into_iter()
            .find(|id| tree.node(*id).kind == WidgetKind::SelfDrawn)
            .expect("conversation widget node");
        let jump_button = tree
            .all_nodes()
            .into_iter()
            .find(|id| {
                tree.node(*id).kind == WidgetKind::Button
                    && matches!(
                        tree.node(*id).get_prop(PropKind::Text),
                        Some(PropValue::Text(text)) if text.contains("Jump to latest")
                    )
            })
            .expect("native Jump-to-latest button");
        assert!(!*view.state().show_jump_latest.get());
        assert_eq!(
            tree.node(jump_button).get_prop(PropKind::Visible),
            Some(&PropValue::Bool(false))
        );

        // Input hook emission is deferred: the controller has not run yet and
        // the action sits on the tree's FIFO EventQueue.
        event_public(
            &mut view,
            &mut tree,
            widget_id,
            Event::Input(InputEvent::Wheel {
                x: 100,
                y: 100,
                delta_x: 0,
                delta_y: 2,
            }),
        );
        assert!(tree.has_pending_events(), "wheel should enqueue an action");
        assert!(
            !*view.state().show_jump_latest.get(),
            "handler must not run synchronously inside the input hook"
        );

        // Runner drains the deferred callback, then flushes bindings/layout so
        // the native Jump row becomes visible.
        flush_view_public(&mut view, &mut tree, &mut backend);
        assert!(*view.state().show_jump_latest.get());
        assert_eq!(
            tree.node(jump_button).get_prop(PropKind::Visible),
            Some(&PropValue::Bool(true))
        );
        assert_eq!(
            backend.prop_value(jump_button, PropKind::Visible),
            Some(&PropValue::Bool(true))
        );

        // Draw-time follow reset: shrink the detached content so it stops
        // overflowing. The widget only discovers this while drawing during the
        // flush; its FollowBottomChanged(true) emission is deferred, drained by
        // the runner, and then hides the native Jump button in the next pass.
        {
            let state = view.state_mut();
            let rich = state
                .sessions
                .iter()
                .find(|s| s.id == source::DEMO_RICH_SESSION_ID)
                .expect("rich session");
            rich.doc.borrow_mut().replace_messages(Vec::new());
        }
        assert!(*view.state().show_jump_latest.get());
        flush_view_public(&mut view, &mut tree, &mut backend);
        assert!(
            !*view.state().show_jump_latest.get(),
            "draw-time FollowBottomChanged(true) should be delivered by flush"
        );
        assert_eq!(
            tree.node(jump_button).get_prop(PropKind::Visible),
            Some(&PropValue::Bool(false))
        );
        assert_eq!(
            backend.prop_value(jump_button, PropKind::Visible),
            Some(&PropValue::Bool(false))
        );
    }

    #[test]
    fn follow_bottom_action_drives_native_jump_button_state() {
        let (mut app, _rx) = demo_app_with_channel();
        assert!(!*app.show_jump_latest.get());
        app.on_widget_action(WidgetAction::FollowBottomChanged {
            follow_bottom: false,
        });
        assert!(*app.show_jump_latest.get());
        app.jump_to_latest();
        assert!(!*app.show_jump_latest.get());
        assert!(app.document.borrow().jump_to_latest);
    }

    #[test]
    fn reselecting_same_session_keeps_native_jump_button_visibility() {
        let (mut app, _rx) = demo_app_with_channel();
        app.on_widget_action(WidgetAction::FollowBottomChanged {
            follow_bottom: false,
        });
        assert!(*app.show_jump_latest.get());
        let same = app.selected.clone().expect("selected session");
        app.open_session(same);
        assert!(
            *app.show_jump_latest.get(),
            "re-selecting the same session must not hide Jump to latest"
        );
        app.open_session("ses_demo_palette".into());
        assert!(!*app.show_jump_latest.get());
    }

    #[test]
    fn publishing_non_ready_state_clears_stale_jump_button_visibility() {
        let (mut app, _rx) = demo_app_with_channel();
        app.on_widget_action(WidgetAction::FollowBottomChanged {
            follow_bottom: false,
        });
        assert!(*app.show_jump_latest.get());
        app.on_source_event(SourceEvent::Error {
            context: "Connect".into(),
            message: "offline".into(),
            fatal: true,
        });
        assert!(matches!(
            app.document.borrow().view,
            ConversationViewState::Error { .. }
        ));
        assert!(!*app.show_jump_latest.get());
    }

    #[test]
    fn applying_theme_refresh_invalidates_icon_cache() {
        let mut app = App::new(SourceMode::Demo);
        let before = crate::icons::clear_count();
        let palette = app.palette;
        let _ = crate::icons::icon_image(
            crate::icons::Icon::Copy,
            crate::theme::PaletteRole::TextMuted,
            palette.color(crate::theme::PaletteRole::TextMuted),
            14,
            14,
        );
        let resolved = ResolvedTheme::from_base(rsfusion::theme::Theme::light());
        app.apply_resolved_theme(resolved);
        assert!(crate::icons::clear_count() > before);
    }
}
