//! RSFusion view controller for the native OpenCode client shell.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use rsfusion::core::{Scalar, View};
use rsfusion::menu::MenuContext;
use rsfusion::mpsc::Receiver;
use rsfusion::types::Color;

use crate::model_wizard::ModelWizardDialog;
use crate::source::{self, DEMO_SESSION_ID, SourceHandle};
use crate::state::{
    MessageSnapshots, ProjectSeed, SessionDoc, SessionEntry, SessionSeed, SourceCommand,
    SourceEvent, SourceMessage, SourceMode, WidgetAction, normalize_project_directory, now_ms,
    project_name_from_directory, project_seed_from_directory,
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
    /// App-assigned token echoed by worker events for this prompt. Token 0 is
    /// reserved for the demo fixture's initial background stream.
    token: u64,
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

#[derive(Clone, Debug)]
struct ReplacedGeneration {
    session_id: String,
    assistant_id: Option<String>,
}

enum LoadState {
    Loading(String),
    Ready,
    Failed(String),
}

#[derive(View)]
#[view(path = "mainwindow.xml", prepare = "#prepare")]
pub struct App {
    // Worker → UI inbox wired by <mpsc> in mainwindow.xml. Widget actions use the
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
    session_subtitle_prefix: Scalar<String>,
    session_model: Scalar<String>,
    show_model_link: Scalar<bool>,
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
    /// Explicit project list: persists zero-session projects through sidebar
    /// rebuilds and keeps directories for Create session / Create project.
    projects: Vec<ProjectSeed>,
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
    /// Prompt tokens superseded by a session switch; their late worker events
    /// are ignored (or quietly complete an old placeholder) and never change
    /// the active generation/status. Entries intentionally survive later sends.
    superseded_tokens: HashMap<u64, ReplacedGeneration>,
    /// Sessions whose superseded token still awaits its cancellation
    /// completion; sends into these sessions are rejected until it settles.
    pending_superseded: HashMap<String, u64>,
    /// Live DeleteSession commands in flight, deduped until success/failure.
    pending_session_deletes: HashSet<String>,
    next_generation_token: u64,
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
            session_subtitle_prefix: Scalar::new("Starting…".into()),
            session_model: Scalar::new(String::new()),
            show_model_link: Scalar::new(false),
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
            projects: Vec::new(),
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
            superseded_tokens: HashMap::new(),
            pending_superseded: HashMap::new(),
            pending_session_deletes: HashSet::new(),
            next_generation_token: 1,
            next_local_id: 0,
        }
    }

    fn next_id(&mut self, prefix: &str) -> String {
        self.next_local_id = self.next_local_id.wrapping_add(1);
        format!("{prefix}_{}", self.next_local_id)
    }

    fn allocate_generation_token(&mut self) -> u64 {
        let token = self.next_generation_token;
        self.next_generation_token = self.next_generation_token.wrapping_add(1);
        if self.next_generation_token == 0 {
            self.next_generation_token = 1;
        }
        token
    }

    fn current_generation_matches(&self, token: u64, session_id: &str) -> bool {
        self.generation.as_ref().is_some_and(|generation| {
            generation.token == token && generation.session_id == session_id
        })
    }

    fn token_event_matches_current(&self, token: u64) -> bool {
        !self.superseded_tokens.contains_key(&token)
            && self
                .generation
                .as_ref()
                .is_some_and(|generation| generation.token == token)
    }

    fn settle_pending_supersede(&mut self, session_id: &str, token: u64) {
        if self.pending_superseded.get(session_id) == Some(&token) {
            self.pending_superseded.remove(session_id);
        }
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

    fn unique_project_label(&self, base: &str, directory: &str) -> String {
        let taken: HashSet<&str> = self
            .projects
            .iter()
            .map(|project| project.name.as_str())
            .collect();
        if !taken.contains(base) {
            return base.to_string();
        }
        let with_directory = if directory.is_empty() {
            base.to_string()
        } else {
            format!("{base} ({directory})")
        };
        if !taken.contains(with_directory.as_str()) {
            return with_directory;
        }
        let mut suffix = 2u32;
        loop {
            let candidate = format!("{with_directory} #{suffix}");
            if !taken.contains(candidate.as_str()) {
                return candidate;
            }
            suffix += 1;
        }
    }

    /// Merge project definitions in order without dropping distinct projects
    /// (including zero-session projects created locally or registered live).
    /// Normalized directory is the primary identity. Same-basename projects
    /// from different directories are retained with disambiguated display
    /// labels instead of being silently merged/dropped.
    fn merge_project_seeds(&mut self, incoming: impl IntoIterator<Item = ProjectSeed>) {
        for seed in incoming {
            let directory = normalize_project_directory(&seed.directory);
            let base_name = if seed.name.trim().is_empty() {
                if directory.is_empty() {
                    continue;
                }
                project_name_from_directory(&directory)
            } else {
                seed.name.trim().to_string()
            };
            if !directory.is_empty()
                && let Some(existing) = self.projects.iter_mut().find(|p| {
                    !p.directory.trim().is_empty()
                        && normalize_project_directory(&p.directory) == directory
                })
            {
                if existing.name.trim().is_empty() {
                    existing.name = base_name;
                }
                continue;
            }
            if directory.is_empty()
                && self.projects.iter().any(|p| {
                    p.name == base_name && normalize_project_directory(&p.directory).is_empty()
                })
            {
                continue;
            }
            let label = self.unique_project_label(&base_name, &directory);
            self.projects.push(ProjectSeed {
                name: label,
                directory,
            });
        }
    }

    fn align_sessions_to_projects(&mut self) {
        for session in &mut self.sessions {
            let directory = normalize_project_directory(&session.directory);
            if directory.is_empty() {
                continue;
            }
            if let Some(project) = self.projects.iter().find(|project| {
                !project.directory.trim().is_empty()
                    && normalize_project_directory(&project.directory) == directory
            }) {
                session.project = project.name.clone();
            }
        }
    }

    fn ensure_projects_from_sessions(&mut self) {
        // Derive missing projects first so duplicate basenames get their final
        // disambiguated labels, then align each session by directory identity.
        let derived: Vec<ProjectSeed> = self
            .sessions
            .iter()
            .filter(|s| !s.project.trim().is_empty())
            .map(|s| ProjectSeed {
                name: s.project.clone(),
                directory: s.directory.clone(),
            })
            .collect();
        self.merge_project_seeds(derived);
        self.align_sessions_to_projects();
    }

    fn project_name_for_directory(&self, directory: &str) -> Option<String> {
        let directory = normalize_project_directory(directory);
        if directory.is_empty() {
            return None;
        }
        self.projects
            .iter()
            .find(|project| {
                !project.directory.trim().is_empty()
                    && normalize_project_directory(&project.directory) == directory
            })
            .map(|project| project.name.clone())
    }

    fn project_directory(&self, project: &str) -> Option<String> {
        self.projects
            .iter()
            .find(|p| p.name == project && !p.directory.trim().is_empty())
            .map(|p| p.directory.clone())
            .or_else(|| {
                self.sessions
                    .iter()
                    .find(|s| s.project == project && !s.directory.trim().is_empty())
                    .map(|s| s.directory.clone())
            })
    }

    fn merge_live_session_seeds(&mut self, seeds: Vec<SessionSeed>) {
        for mut seed in seeds {
            if seed.id.trim().is_empty() {
                continue;
            }
            let directory = normalize_project_directory(&seed.directory);
            if !directory.is_empty()
                && let Some(project) = self.projects.iter().find(|project| {
                    !project.directory.trim().is_empty()
                        && normalize_project_directory(&project.directory) == directory
                })
            {
                seed.project = project.name.clone();
            }
            if let Some(existing) = self.sessions.iter_mut().find(|s| s.id == seed.id) {
                existing.title = seed.title;
                existing.project = seed.project;
                existing.directory = seed.directory;
                existing.model = seed.model;
                existing.updated_label = seed.updated_label;
                existing.updated_ms = seed.updated_ms;
            } else {
                self.sessions.push(SessionEntry::from_seed(seed));
            }
        }
    }

    fn create_session_target(&self, ctx: MenuContext) -> (String, String, String) {
        if let Some(row) = ctx.row
            && let Some(id) = self.visible_sessions.get(row)
            && let Some(entry) = self.sessions.iter().find(|s| &s.id == id)
        {
            let directory = if entry.directory.trim().is_empty() {
                self.project_directory(&entry.project).unwrap_or_default()
            } else {
                entry.directory.clone()
            };
            return (entry.project.clone(), directory, entry.model.clone());
        }
        if let Some(project) = self
            .selected_project
            .clone()
            .filter(|project| !project.trim().is_empty())
        {
            let directory = self.project_directory(&project).unwrap_or_default();
            let model = self
                .sessions
                .iter()
                .find(|s| s.project == project)
                .map(|s| s.model.clone())
                .or_else(|| self.selected_entry().map(|s| s.model.clone()))
                .unwrap_or_else(|| "Default model".into());
            return (project, directory, model);
        }
        if let Some(entry) = self.selected_entry() {
            let directory = if entry.directory.trim().is_empty() {
                self.project_directory(&entry.project).unwrap_or_default()
            } else {
                entry.directory.clone()
            };
            return (entry.project.clone(), directory, entry.model.clone());
        }
        ("Workspace".into(), String::new(), "Default model".into())
    }

    fn select_project(&mut self, project: &str) {
        self.selected_project = Some(project.to_string());
        self.rebuild_sidebar();
        let selected_visible = self
            .selected
            .as_ref()
            .is_some_and(|id| self.visible_sessions.contains(id));
        if !selected_visible {
            if let Some(first) = self.visible_sessions.first().cloned() {
                self.open_session(first);
            } else {
                self.selected = None;
                self.show_jump_latest.set(false);
                self.rebuild_sidebar();
                self.sync_view_and_header();
            }
        }
    }

    fn project_identity_conflict(&self, seed: &ProjectSeed) -> Option<&str> {
        let directory = normalize_project_directory(&seed.directory);
        if !directory.is_empty()
            && self.projects.iter().any(|project| {
                !project.directory.trim().is_empty()
                    && normalize_project_directory(&project.directory) == directory
            })
        {
            return None;
        }
        self.projects
            .iter()
            .find(|project| {
                normalize_project_directory(&project.directory) != directory
                    && (project.name == seed.name
                        || (!project.directory.trim().is_empty()
                            && project_name_from_directory(&project.directory) == seed.name))
            })
            .map(|project| project.name.as_str())
    }

    fn apply_project_created(
        &mut self,
        project: ProjectSeed,
        projects: Vec<ProjectSeed>,
        sessions: Option<Vec<SessionSeed>>,
        status: String,
    ) {
        let resolved_directory = normalize_project_directory(&project.directory);
        // Register the resolved project before merging the broader server list
        // so a same-basename sibling cannot claim its directory identity first.
        self.merge_project_seeds([project.clone()]);
        self.merge_project_seeds(projects);
        if let Some(seeds) = sessions {
            self.merge_live_session_seeds(seeds);
        }
        let selected_name = self
            .project_name_for_directory(&resolved_directory)
            .or_else(|| {
                resolved_directory
                    .is_empty()
                    .then(|| {
                        self.projects
                            .iter()
                            .find(|candidate| candidate.name == project.name)
                    })
                    .flatten()
                    .map(|candidate| candidate.name.clone())
            });
        let Some(selected_name) = selected_name else {
            self.set_status(format!(
                "{} could not be resolved to a project directory.",
                project.name
            ));
            self.sync_view_and_header();
            return;
        };
        self.set_status(status);
        self.select_project(&selected_name);
        self.sync_view_and_header();
    }

    fn create_project_from_path(&mut self, directory: &std::path::Path) -> bool {
        let Some(seed) = project_seed_from_directory(directory) else {
            self.set_status("Choose a valid project directory.");
            self.sync_view_and_header();
            return false;
        };
        let normalized = normalize_project_directory(&seed.directory);
        if let Some(existing) = self.projects.iter().find(|project| {
            !normalized.is_empty() && normalize_project_directory(&project.directory) == normalized
        }) {
            let name = existing.name.clone();
            self.select_project(&name);
            self.set_status(format!("Selected project {name}"));
            self.sync_view_and_header();
            return true;
        }
        if self.project_identity_conflict(&seed).is_some() {
            self.set_status(format!(
                "{} already exists in another directory.",
                seed.name
            ));
            self.sync_view_and_header();
            return false;
        }
        if matches!(self.mode, SourceMode::Demo) {
            self.merge_project_seeds([seed.clone()]);
            let selected_name = self
                .projects
                .iter()
                .find(|p| normalize_project_directory(&p.directory) == normalized)
                .map(|p| p.name.clone())
                .unwrap_or(seed.name);
            self.select_project(&selected_name);
            self.set_status(format!("Created project {selected_name}"));
            self.sync_view_and_header();
            true
        } else {
            let Some(handle) = &self.source else {
                self.set_status("Data source is not running — cannot create project.");
                self.sync_view_and_header();
                return false;
            };
            if handle
                .send(SourceCommand::CreateProject {
                    name: seed.name,
                    directory: seed.directory,
                })
                .is_err()
            {
                self.source = None;
                self.set_status("Data source is not running — cannot create project.");
                self.sync_view_and_header();
                return false;
            }
            self.set_status("Creating project…");
            self.sync_view_and_header();
            true
        }
    }

    fn create_project(&mut self, _ctx: MenuContext) {
        // `filedialog::pick_directory` requires an installed backend (and
        // panics without one in headless unit tests); guard like the info
        // dialog helper so direct handler calls/headless dispatch are a safe
        // cancellation no-op, while real runs open the native chooser.
        if rsfusion::ports::try_with_services(|_| ()).is_none() {
            return;
        }
        let Some(directory) = rsfusion::filedialog::pick_directory("Create project") else {
            return;
        };
        let _ = self.create_project_from_path(&directory);
    }

    fn open_model_wizard(&mut self) {
        let Some(entry) = self.selected_entry() else {
            self.set_status("Select a session first.");
            self.sync_view_and_header();
            return;
        };
        let session_id = entry.id.clone();
        let current_model = entry.model.clone();
        let directory = if entry.directory.trim().is_empty() {
            self.project_directory(&entry.project).unwrap_or_default()
        } else {
            entry.directory.clone()
        };
        let directory = (!directory.trim().is_empty()).then_some(directory);
        let mode = self.mode.clone();
        let muted = self.palette.shell().muted;
        let Some(dialog) = rsfusion::run_dialog(ModelWizardDialog::new(
            mode,
            directory,
            session_id.clone(),
            current_model,
            muted,
        )) else {
            self.sync_view_and_header();
            return;
        };
        let Some(choice) = dialog.result() else {
            self.sync_view_and_header();
            return;
        };
        if let Some(entry) = self.sessions.iter_mut().find(|session| session.id == session_id) {
            entry.model = if choice.display.trim().is_empty() {
                "Default model".into()
            } else {
                choice.display.clone()
            };
        }
        let status = if choice.variant.trim().is_empty() {
            format!("Model switched to {}", choice.display)
        } else {
            format!("Model switched to {} ({})", choice.display, choice.variant)
        };
        self.rebuild_sidebar();
        self.set_status(status);
        self.sync_view_and_header();
    }

    /// Properly stop/cancel an active generation before switching to a newly
    /// created session. Late completion/cancel-failure events for the replaced
    /// session are suppressed instead of overwriting the new session's status.
    fn supersede_active_generation(&mut self) {
        let Some(old) = self.generation.take() else {
            return;
        };
        self.superseded_tokens.insert(
            old.token,
            ReplacedGeneration {
                session_id: old.session_id.clone(),
                assistant_id: old.assistant_id.clone(),
            },
        );
        if let Some(handle) = &self.source
            && handle
                .send(SourceCommand::Cancel {
                    token: old.token,
                    session_id: old.session_id.clone(),
                })
                .is_ok()
        {
            self.pending_superseded.insert(old.session_id, old.token);
        }
    }

    fn create_session(&mut self, ctx: MenuContext) {
        let (project, directory, model) = self.create_session_target(ctx);
        if matches!(self.mode, SourceMode::Demo) {
            let id = self.next_id("ses_local");
            let now = now_ms();
            self.merge_project_seeds([ProjectSeed {
                name: project.clone(),
                directory: directory.clone(),
            }]);
            let entry = SessionEntry {
                id: id.clone(),
                title: "New session".into(),
                project: project.clone(),
                directory,
                model,
                updated_label: "now".into(),
                updated_ms: now,
                loaded: true,
                live: false,
                load_error: None,
                doc: Rc::new(RefCell::new(SessionDoc::from_messages(
                    id.clone(),
                    Vec::new(),
                ))),
            };
            self.sessions.insert(0, entry);
            // Cancel/finish the old worker generation before selecting the new
            // session so it is immediately sendable and late old events are
            // suppressed.
            self.supersede_active_generation();
            self.set_status(format!("Created new session in {project}"));
            self.open_session(id);
        } else {
            if directory.trim().is_empty() {
                self.set_status("Create or select a project first.");
                self.sync_view_and_header();
                return;
            }
            let Some(handle) = &self.source else {
                self.set_status("Data source is not running — cannot create session.");
                self.sync_view_and_header();
                return;
            };
            if handle
                .send(SourceCommand::CreateSession { project, directory })
                .is_err()
            {
                self.source = None;
                self.set_status("Data source is not running — cannot create session.");
                self.sync_view_and_header();
                return;
            }
            self.set_status("Creating session…");
            self.sync_view_and_header();
        }
    }

    /// Remove a session locally and resolve selection sensibly. Caller sets
    /// the final status and syncs.
    fn remove_session_local(&mut self, session_id: &str) -> bool {
        let was_selected = self.selected.as_deref() == Some(session_id);
        let old_index = self.visible_sessions.iter().position(|id| id == session_id);
        if self
            .generation
            .as_ref()
            .is_some_and(|g| g.session_id == session_id)
        {
            self.generation = None;
        }
        self.overlays.remove(session_id);
        self.pending_superseded.remove(session_id);
        self.superseded_tokens
            .retain(|_, stale| stale.session_id != session_id);
        self.pending_session_deletes.remove(session_id);
        self.sessions.retain(|s| s.id != session_id);
        if was_selected {
            self.rebuild_sidebar();
            let next = old_index.and_then(|index| {
                if self.visible_sessions.is_empty() {
                    None
                } else {
                    Some(self.visible_sessions[index.min(self.visible_sessions.len() - 1)].clone())
                }
            });
            if let Some(next_id) = next {
                self.open_session(next_id);
            } else {
                self.selected = None;
                self.show_jump_latest.set(false);
                self.rebuild_sidebar();
            }
        } else {
            self.rebuild_sidebar();
        }
        was_selected
    }

    fn delete_session(&mut self, ctx: MenuContext) {
        let Some(row) = ctx.row else {
            self.set_status("Right-click a session row to delete it.");
            self.sync_view_and_header();
            return;
        };
        let Some(session_id) = self.visible_sessions.get(row).cloned() else {
            self.set_status("That session is no longer available.");
            self.sync_view_and_header();
            return;
        };
        if !self.sessions.iter().any(|s| s.id == session_id) {
            self.set_status("That session is no longer available.");
            self.sync_view_and_header();
            return;
        }
        if matches!(self.mode, SourceMode::Demo) {
            let generation_token = self
                .generation
                .as_ref()
                .filter(|g| g.session_id == session_id)
                .map(|g| g.token);
            if let Some(token) = generation_token
                && let Some(handle) = &self.source
            {
                let _ = handle.send(SourceCommand::Cancel {
                    token,
                    session_id: session_id.clone(),
                });
            }
            self.remove_session_local(&session_id);
            self.set_status("Session deleted");
            self.sync_view_and_header();
        } else {
            if self.pending_session_deletes.contains(&session_id) {
                self.set_status("Deleting session…");
                self.sync_view_and_header();
                return;
            }
            let Some(handle) = &self.source else {
                self.set_status("Data source is not running — cannot delete session.");
                self.sync_view_and_header();
                return;
            };
            if handle
                .send(SourceCommand::DeleteSession {
                    session_id: session_id.clone(),
                })
                .is_err()
            {
                self.source = None;
                self.set_status("Data source is not running — cannot delete session.");
                self.sync_view_and_header();
                return;
            }
            self.pending_session_deletes.insert(session_id);
            self.set_status("Deleting session…");
            self.sync_view_and_header();
        }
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
                            message: "No messages in this session yet. Send a prompt below.".into(),
                        }
                    } else {
                        ConversationViewState::Ready
                    }
                }
                None if self.sessions.is_empty() => ConversationViewState::Empty {
                    message: "No sessions yet. Right-click Sessions to create one.".into(),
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
            let label = if s.directory.is_empty() {
                s.project.clone()
            } else {
                format!("{} · {}", s.project, s.directory)
            };
            let show_model_link = !s.model.trim().is_empty();
            self.session_subtitle_prefix.set(if show_model_link {
                format!("{label} ·")
            } else {
                label
            });
            self.session_model.set(s.model.clone());
            self.show_model_link.set(show_model_link);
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
            self.session_subtitle_prefix
                .set("Use the sidebar to choose a conversation".into());
            self.session_model.set(String::new());
            self.show_model_link.set(false);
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
        self.ensure_projects_from_sessions();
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

        // Projects: explicit project list (including zero-session entries)
        // preserves insertion order; "All projects" is index 0.
        let mut projects: Vec<Option<String>> = vec![None];
        for project in &self.projects {
            let key = Some(project.name.clone());
            if !project.name.trim().is_empty() && !projects.contains(&key) {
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
        if !selected_visible {
            if let Some(first) = self.visible_sessions.first().cloned() {
                self.open_session(first);
            } else {
                self.selected = None;
                self.show_jump_latest.set(false);
                self.rebuild_sidebar();
            }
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
        // Keep replacement suppression until the old cancellation has settled;
        // reject sends into a session whose superseded token is still pending.
        if self.pending_superseded.contains_key(&session_id) {
            self.set_status("Previous generation is still stopping.");
            self.sync_view_and_header();
            return;
        }
        let token = self.allocate_generation_token();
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
            token,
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
                token,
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
                token,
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
                        token: generation.token,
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
        self.projects.clear();
        self.overlays.clear();
        self.superseded_tokens.clear();
        self.pending_superseded.clear();
        self.pending_session_deletes.clear();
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
                projects,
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
                self.superseded_tokens.clear();
                self.pending_superseded.clear();
                self.pending_session_deletes.clear();
                self.merge_project_seeds(projects);
                let entries: Vec<SessionEntry> =
                    sessions.into_iter().map(SessionEntry::from_seed).collect();
                self.sessions = entries;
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
                            token: 0,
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
                // Compute the visible session list under the active project and
                // search filter before choosing any fallback selection. A
                // selected zero-session project must stay empty instead of
                // displaying an out-of-filter first session.
                self.selected = None;
                self.rebuild_sidebar();
                self.selected = preserve
                    .filter(|id| self.visible_sessions.contains(id))
                    .or_else(|| self.visible_sessions.first().cloned());
                self.rebuild_sidebar();
                self.sync_view_and_header();
                if let Some(selected) = self.selected.clone() {
                    self.request_load_if_needed(&selected);
                    self.sync_view_and_header();
                }
            }
            SourceEvent::TranscriptLoaded {
                token,
                session_id,
                messages,
                snapshots,
                status,
            } => {
                if let Some(token) = token {
                    if self.superseded_tokens.contains_key(&token) {
                        return;
                    }
                    if let Some(current) = &self.generation
                        && current.token != token
                        && current.session_id == session_id
                    {
                        // A poll/refresh page from an older token in the same
                        // session must not overwrite the active generation.
                        return;
                    }
                }
                self.apply_transcript(&session_id, messages, snapshots);
                let suppress_status = token.is_some_and(|token| {
                    self.generation
                        .as_ref()
                        .is_some_and(|current| current.token != token)
                });
                if !suppress_status {
                    self.set_status(status);
                }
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
                token,
                session_id,
                message_id,
                kind,
                chunk,
            } => {
                if self.superseded_tokens.contains_key(&token)
                    || !self.current_generation_matches(token, &session_id)
                {
                    return;
                }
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
                token,
                session_id,
                message_id,
                cancelled,
                error,
            } => {
                // A replaced stale generation may emit its cancelled completion
                // after the user switched/created a new session (or even sent
                // again later with a new token). Quietly finish its old
                // placeholder, settle its pending cancel marker, and suppress
                // all status/generation updates.
                if let Some(stale) = self.superseded_tokens.get(&token).cloned() {
                    if stale.session_id == session_id
                        && let Some(entry) = self.sessions.iter().find(|s| s.id == session_id)
                        && let Some(aid) = message_id.as_deref().or(stale.assistant_id.as_deref())
                    {
                        let mut doc = entry.doc.borrow_mut();
                        let already_error = doc
                            .find_assistant(aid)
                            .map(|a| a.has_error())
                            .unwrap_or(false);
                        if !already_error {
                            let _ = doc.complete_assistant(aid, None, now_ms());
                        }
                    }
                    self.settle_pending_supersede(&session_id, token);
                    return;
                }
                // Only the current token may complete/change global status.
                if !self.current_generation_matches(token, &session_id) {
                    return;
                }
                // A session may have been deleted while a worker reply was in
                // flight; never create stale notices/status for it.
                if !self.sessions.iter().any(|s| s.id == session_id) {
                    self.generation = None;
                    self.rebuild_sidebar();
                    if self.selected.as_deref() == Some(session_id.as_str()) {
                        self.sync_view_and_header();
                    }
                    return;
                }
                let generation = self
                    .generation
                    .as_ref()
                    .filter(|g| g.token == token && g.session_id == session_id)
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
                token,
                session_id,
                message,
            } => {
                if self.superseded_tokens.contains_key(&token) {
                    self.settle_pending_supersede(&session_id, token);
                    return;
                }
                if !self.current_generation_matches(token, &session_id) {
                    return;
                }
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
                token,
                session_id,
                message_id,
            } => {
                if self.superseded_tokens.contains_key(&token) {
                    return;
                }
                let echo = self.generation.as_mut().and_then(|g| {
                    if g.token == token && g.session_id == session_id && g.live && !g.accepted {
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
                let Some((echo_id, text)) = echo else {
                    // Late/duplicate acceptance for a replaced or completed
                    // generation must not update status or UI state.
                    return;
                };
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
                self.set_status("Prompt accepted — waiting for the reply…");
                self.rebuild_sidebar();
                if self.selected.as_deref() == Some(session_id.as_str()) {
                    self.sync_view_and_header();
                }
            }
            SourceEvent::SessionCreated { session, status } => {
                let id = session.id.clone();
                if !id.trim().is_empty() {
                    let directory = normalize_project_directory(&session.directory);
                    let project_name = if !directory.is_empty()
                        && let Some(project) = self.projects.iter().find(|project| {
                            !project.directory.trim().is_empty()
                                && normalize_project_directory(&project.directory) == directory
                        }) {
                        project.name.clone()
                    } else {
                        session.project.clone()
                    };
                    self.merge_project_seeds([ProjectSeed {
                        name: project_name.clone(),
                        directory: session.directory.clone(),
                    }]);
                    let project_label = self
                        .project_name_for_directory(&session.directory)
                        .unwrap_or(project_name);
                    if !self.sessions.iter().any(|s| s.id == id) {
                        let mut entry = SessionEntry::from_seed(session);
                        entry.project = project_label;
                        self.sessions.insert(0, entry);
                    }
                }
                if !id.trim().is_empty() {
                    self.supersede_active_generation();
                }
                self.set_status(status);
                if !id.trim().is_empty() {
                    self.open_session(id);
                } else {
                    self.rebuild_sidebar();
                    self.sync_view_and_header();
                }
            }
            SourceEvent::SessionCreateFailed { message } => {
                self.set_status(format!("Could not create session: {message}"));
                self.sync_view_and_header();
            }
            SourceEvent::SessionDeleted { session_id, status } => {
                self.pending_session_deletes.remove(&session_id);
                self.remove_session_local(&session_id);
                self.set_status(status);
                self.sync_view_and_header();
            }
            SourceEvent::SessionDeleteFailed {
                session_id,
                message,
            } => {
                self.pending_session_deletes.remove(&session_id);
                self.set_status(format!("Could not delete session: {message}"));
                self.sync_view_and_header();
            }
            SourceEvent::ProjectCreated {
                project,
                projects,
                sessions,
                status,
            } => {
                self.apply_project_created(project, projects, sessions, status);
            }
            SourceEvent::ProjectCreateFailed { message } => {
                self.set_status(format!("Could not create project: {message}"));
                self.sync_view_and_header();
            }
            SourceEvent::FallbackToDemo { reason } => {
                self.fallback_to_demo(reason);
            }
            SourceEvent::Status { token, message } => {
                if token.is_some_and(|token| !self.token_event_matches_current(token)) {
                    return;
                }
                self.set_status(message);
                self.sync_view_and_header();
            }
            SourceEvent::Error {
                token,
                context,
                message,
                fatal,
            } => {
                if token.is_some_and(|token| !self.token_event_matches_current(token)) {
                    return;
                }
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
            projects: Vec::new(),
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
            projects: Vec::new(),
            status: "live ready".into(),
        });
        (app, rx)
    }

    fn pump_inbox(app: &mut App) -> usize {
        let mut count = 0;
        while let Ok(message) = app.inbox.try_recv() {
            count += 1;
            app.on_source_message(message);
        }
        count
    }

    fn wait_for_inbox(
        app: &mut App,
        timeout: std::time::Duration,
        mut predicate: impl FnMut(&App) -> bool,
    ) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            pump_inbox(app);
            if predicate(app) {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    struct TestHttpServer {
        base: String,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl TestHttpServer {
        fn start(handler: impl Fn(&str) -> String + Send + 'static) -> Self {
            use std::io::{Read, Write};
            use std::net::TcpListener;
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let thread_stop = std::sync::Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                while !thread_stop.load(std::sync::atomic::Ordering::SeqCst) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(std::time::Duration::from_millis(3));
                        continue;
                    };
                    let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(250)));
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let mut expected = None;
                    loop {
                        match stream.read(&mut chunk) {
                            Ok(0) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&chunk[..n]);
                                if expected.is_none()
                                    && let Some(header_end) =
                                        buf.windows(4).position(|window| window == b"\r\n\r\n")
                                {
                                    let headers = String::from_utf8_lossy(&buf[..header_end + 4]);
                                    let content_length = headers
                                        .lines()
                                        .find_map(|line| {
                                            line.split_once(':').and_then(|(name, value)| {
                                                name.eq_ignore_ascii_case("content-length")
                                                    .then(|| value.trim().parse::<usize>().ok())
                                                    .flatten()
                                            })
                                        })
                                        .unwrap_or(0);
                                    expected = Some(header_end + 4 + content_length);
                                }
                                if expected.is_some_and(|total| buf.len() >= total) {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    if buf.is_empty() {
                        continue;
                    }
                    let request = String::from_utf8_lossy(&buf).to_string();
                    let body = handler(&request);
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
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

    impl Drop for TestHttpServer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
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
        let xml = include_str!("../views/mainwindow.xml");
        assert!(xml.contains("<Shortcut key=\"Enter\" onpressed=\"#send\"/>"));
        assert!(!xml.contains("<Shortcut key=\"Escape\""));
        assert!(!xml.contains("Refresh theme"));
        assert!(xml.contains("Enter sends · Shift+Enter adds a line"));
        assert!(xml.contains("Enter sends · Shift+Enter adds a line · F5"));
        assert!(
            !xml.contains("placeholder=\"Message OpenCode"),
            "composer TextArea should not show a placeholder"
        );
        assert!(xml.contains("Jump to latest"));
        assert!(!xml.contains("Ctrl/Cmd+C copies · F5 refreshes"));
    }

    #[test]
    fn composer_enter_shortcut_is_nested_registered_and_dispatches_send() {
        use rsfusion::ports::dummy::DummyBackend;
        use rsfusion::runner::{dispatch_event_public, flush_view_public};
        use rsfusion::shortcut::{Key, Modifiers};
        use rsfusion::tree::Event;

        let (mut app, rx) = demo_app_with_channel();
        app.generation = None;
        app.composer.set("enter prompt".into());
        let before = app.sessions[0].doc.borrow().message_count();
        let mut view = IntoView::into_view(app);
        let mut tree = view.view();
        let mut backend = DummyBackend::new();
        flush_view_public(&mut view, &mut tree, &mut backend);

        let areas: Vec<_> = tree
            .all_nodes()
            .into_iter()
            .filter(|id| tree.node(*id).kind == WidgetKind::TextArea)
            .collect();
        assert_eq!(areas.len(), 1);
        let composer = areas[0];
        let fields: Vec<_> = tree
            .all_nodes()
            .into_iter()
            .filter(|id| tree.node(*id).kind == WidgetKind::TextField)
            .collect();
        assert_eq!(fields.len(), 1, "search field");
        let search = fields[0];

        // Root shortcuts stay F5-only; Enter is registered only on the
        // composer TextArea, and the search TextField has no shortcuts.
        let root = View::shortcuts(&view);
        assert_eq!(root.len(), 1);
        assert_eq!(root[0].key, Key::F5);
        assert_eq!(root[0].mods, Modifiers::default());
        assert_eq!(root[0].action.as_deref(), Some("refresh"));
        assert!(root.iter().all(|shortcut| shortcut.key != Key::Enter));
        assert!(root.iter().all(|shortcut| shortcut.key != Key::Escape));

        let bindings = tree.widget_shortcuts(composer);
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].key, Key::Enter);
        assert_eq!(bindings[0].mods, Modifiers::default());
        assert_eq!(bindings[0].action.as_deref(), Some("send"));
        // Plain Enter matches; Shift+Enter is intentionally unmatched so the
        // native editor inserts a newline.
        assert!(bindings[0].matches_pressed(Key::Enter, false, false, false, false));
        assert!(!bindings[0].matches_pressed(Key::Enter, false, true, false, false));
        assert!(tree.widget_shortcuts(search).is_empty());
        assert_eq!(backend.widget_shortcuts(composer).unwrap().len(), 1);
        assert!(backend.widget_shortcuts(search).is_none());
        let widget_shortcut_counts: usize = tree
            .all_nodes()
            .into_iter()
            .map(|id| tree.widget_shortcuts(id).len())
            .sum();
        assert_eq!(widget_shortcut_counts, 1, "only composer Enter is widget-scoped");

        // Dispatching the nested shortcut's controller action runs existing
        // App::send: submits command, updates transcript, clears composer.
        dispatch_event_public(
            &mut view,
            &mut tree,
            &mut backend,
            composer,
            Event::Shortcut("send".into()),
        );
        assert_eq!(view.state().composer.get(), "");
        assert_eq!(view.state().status_line.get(), "Sending to demo worker…");
        assert_eq!(
            view.state().sessions[0].doc.borrow().message_count(),
            before + 2
        );
        match rx.try_recv().expect("send command from shortcut") {
            SourceCommand::SendPrompt {
                session_id,
                text,
                token,
                ..
            } => {
                assert_eq!(session_id, DEMO_SESSION_ID);
                assert_eq!(text, "enter prompt");
                assert_eq!(view.state().generation.as_ref().unwrap().token, token);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn composer_enter_shortcut_empty_whitespace_keeps_composer_and_reports_noop() {
        use rsfusion::ports::dummy::DummyBackend;
        use rsfusion::runner::{dispatch_event_public, flush_view_public};
        use rsfusion::tree::Event;

        let (mut app, rx) = demo_app_with_channel();
        app.generation = None;
        app.composer.set("   \n\t  ".into());
        let before = app.sessions[0].doc.borrow().message_count();
        let mut view = IntoView::into_view(app);
        let mut tree = view.view();
        let mut backend = DummyBackend::new();
        flush_view_public(&mut view, &mut tree, &mut backend);
        let composer = tree
            .all_nodes()
            .into_iter()
            .find(|id| tree.node(*id).kind == WidgetKind::TextArea)
            .expect("composer TextArea");

        dispatch_event_public(
            &mut view,
            &mut tree,
            &mut backend,
            composer,
            Event::Shortcut("send".into()),
        );
        assert_eq!(view.state().composer.get(), "   \n\t  ");
        assert_eq!(
            view.state().status_line.get(),
            "Nothing to send — type a message first."
        );
        assert!(view.state().generation.is_none());
        assert_eq!(
            view.state().sessions[0].doc.borrow().message_count(),
            before
        );
        assert!(rx.try_recv().is_err(), "empty Enter must not send a command");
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
        let token = app.generation.as_ref().unwrap().token;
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
            token,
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
            token,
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
        let token = app.generation.as_ref().unwrap().token;
        app.on_source_event(SourceEvent::AssistantDone {
            token,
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
        let token = app.generation.as_ref().unwrap().token;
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
            token,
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
            token: Some(token),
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
        let token = app.generation.as_ref().unwrap().token;
        let _ = rx.try_recv(); // SendPrompt
        app.on_source_event(SourceEvent::LivePromptAccepted {
            token,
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
                token: None,
                message: "stale worker status".into(),
            },
        });
        assert!(!app.status_line.get().contains("stale"));
        app.on_source_message(SourceMessage {
            generation: active,
            event: SourceEvent::Status {
                token: None,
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
            token: None,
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
            token: None,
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
        let token = app.generation.as_ref().unwrap().token;
        app.on_source_event(SourceEvent::LivePromptAccepted {
            token,
            session_id: "ses_live".into(),
            message_id: Some("msg_recent_echo".into()),
        });
        // Generation finishes/clears before a stale page arrives without the echo.
        app.generation = None;
        app.on_source_event(SourceEvent::TranscriptLoaded {
            token: None,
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
            token: None,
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
            token: None,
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
            token: generation.token,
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
            token: None,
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
            token: before_gen.token,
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
    fn resolved_theme_follows_os_current_in_app_and_bridge() {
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
        let curr = ResolvedTheme::resolve();
        app.apply_resolved_theme(curr);
        assert_eq!(
            app.document.borrow().theme.palette,
            rsfusion::theme::current().palette
        );
        assert_eq!(
            rsfusion::theme::current().dark,
            app.palette.mode == crate::theme::ThemeMode::Dark
        );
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
            projects: Vec::new(),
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
            token: None,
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
    fn header_exposes_model_as_hyperlink_and_hides_link_without_selection() {
        let (app, _rx) = demo_app_with_channel();
        assert!(*app.show_model_link.get());
        assert!(!app.session_model.get().trim().is_empty());
        assert!(app.session_subtitle_prefix.get().contains('·'));

        let mut view = IntoView::into_view(app);
        {
            let tree = view.view();
            let links: Vec<_> = tree
                .all_nodes()
                .into_iter()
                .filter(|id| tree.node(*id).kind == WidgetKind::Hyperlink)
                .collect();
            assert_eq!(links.len(), 1);
            assert!(tree.node(links[0]).callback.is_some());
        }

        let mut app: App = <App as IntoView>::take_state(view).expect("state");
        app.selected = None;
        app.sync_view_and_header();
        assert!(!*app.show_model_link.get());
        assert_eq!(
            app.session_subtitle_prefix.get(),
            "Use the sidebar to choose a conversation"
        );
        assert!(app.session_model.get().is_empty());
    }

    #[test]
    fn in_flight_load_replacement_preserves_accepted_local_echo() {
        let (mut app, _rx) = live_app_with_channel();
        app.composer.set("hello live".into());
        app.send();
        let echo_id = app.generation.as_ref().unwrap().user_id.clone();
        let token = app.generation.as_ref().unwrap().token;
        app.on_source_event(SourceEvent::LivePromptAccepted {
            token,
            session_id: "ses_live".into(),
            message_id: Some(echo_id.clone()),
        });
        // A stale LoadSession response for the same session arrives before the
        // server page includes the prompt: the accepted echo must not vanish.
        app.on_source_event(SourceEvent::TranscriptLoaded {
            token: None,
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
            token: None,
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
    fn context_menus_wire_tables_filter_row_only_and_dispatch_through_runner() {
        use rsfusion::menu::{MenuContext, MenuWhen};
        use rsfusion::ports::dummy::DummyBackend;
        use rsfusion::runner::{dispatch_event_public, flush_view_public};
        use rsfusion::tree::Event;

        let (mut app, _rx) = demo_app_with_channel();
        app.generation = None;
        let mut view = IntoView::into_view(app);
        let mut tree = view.view();
        let tables: Vec<_> = tree
            .all_nodes()
            .into_iter()
            .filter(|id| tree.node(*id).kind == WidgetKind::Table)
            .collect();
        assert!(tables.len() >= 2, "expected project + session tables");
        assert_eq!(
            tree.node(tables[0]).contextmenu.as_deref(),
            Some("project_menu")
        );
        assert_eq!(
            tree.node(tables[1]).contextmenu.as_deref(),
            Some("session_menu")
        );

        let menus = View::menus(&view);
        let project_menu = menus
            .iter()
            .find(|menu| menu.id == "project_menu")
            .expect("project menu");
        let session_menu = menus
            .iter()
            .find(|menu| menu.id == "session_menu")
            .expect("session menu");
        let labels = |items: &[rsfusion::menu::MenuItem]| -> Vec<String> {
            items.iter().map(|item| item.label.clone()).collect()
        };
        let row = MenuContext {
            row: Some(1),
            x: None,
            y: None,
        };
        let empty = MenuContext::default();
        assert_eq!(
            labels(&project_menu.filtered_items(&empty)),
            vec!["Create project"]
        );
        assert_eq!(
            labels(&project_menu.filtered_items(&row)),
            vec!["Create project"]
        );
        assert_eq!(
            labels(&session_menu.filtered_items(&empty)),
            vec!["Create session"]
        );
        assert_eq!(
            labels(&session_menu.filtered_items(&row)),
            vec!["Create session", "Delete session"]
        );
        let delete_item = session_menu
            .items
            .iter()
            .find(|item| item.label == "Delete session")
            .expect("delete item");
        assert_eq!(delete_item.when, MenuWhen::Row);

        let mut backend = DummyBackend::new();
        flush_view_public(&mut view, &mut tree, &mut backend);

        // Empty-area right-click on Sessions opens the filtered menu and
        // dispatches Create session through the XML-typed handler.
        backend.set_context_menu_response(None);
        dispatch_event_public(
            &mut view,
            &mut tree,
            &mut backend,
            tables[1],
            Event::ContextMenuRequest {
                row: None,
                x: None,
                y: None,
            },
        );
        assert_eq!(
            labels(backend.last_context_menu_items()),
            vec!["Create session"]
        );

        let before = {
            let state = view.state();
            state.sessions.len()
        };
        backend.set_context_menu_response(Some(0));
        dispatch_event_public(
            &mut view,
            &mut tree,
            &mut backend,
            tables[1],
            Event::ContextMenuRequest {
                row: None,
                x: None,
                y: None,
            },
        );
        let (after, selected) = {
            let state = view.state();
            (state.sessions.len(), state.selected.clone())
        };
        assert_eq!(after, before + 1);
        assert!(
            selected
                .as_deref()
                .is_some_and(|id| id.starts_with("ses_local_"))
        );

        // Row context request advertises Delete session and dispatches it.
        backend.set_context_menu_response(None);
        dispatch_event_public(
            &mut view,
            &mut tree,
            &mut backend,
            tables[1],
            Event::ContextMenuRequest {
                row: Some(1),
                x: None,
                y: None,
            },
        );
        assert_eq!(
            labels(backend.last_context_menu_items()),
            vec!["Create session", "Delete session"]
        );
        let row_session_id = {
            let state = view.state();
            state.visible_sessions[1].clone()
        };
        backend.set_context_menu_response(Some(1));
        dispatch_event_public(
            &mut view,
            &mut tree,
            &mut backend,
            tables[1],
            Event::ContextMenuRequest {
                row: Some(1),
                x: None,
                y: None,
            },
        );
        let state = view.state();
        assert!(!state.sessions.iter().any(|s| s.id == row_session_id));
        drop(state);

        // Project context request invokes Create project; without an active
        // native dialog backend the picker cancels and leaves state unchanged.
        let projects_before = {
            let state = view.state();
            state.projects.clone()
        };
        backend.set_context_menu_response(Some(0));
        dispatch_event_public(
            &mut view,
            &mut tree,
            &mut backend,
            tables[0],
            Event::ContextMenuRequest {
                row: Some(0),
                x: None,
                y: None,
            },
        );
        assert_eq!(
            labels(backend.last_context_menu_items()),
            vec!["Create project"]
        );
        assert_eq!(view.state().projects, projects_before);
    }

    #[test]
    fn demo_create_session_from_row_empty_current_and_fallback_projects() {
        let (mut app, rx) = demo_app_with_channel();
        assert!(app.generation.is_some());
        // Row target: rich session.
        let rich_row = app
            .visible_sessions
            .iter()
            .position(|id| id == source::DEMO_RICH_SESSION_ID)
            .unwrap();
        app.create_session(MenuContext {
            row: Some(rich_row),
            x: None,
            y: None,
        });
        let created_id = app.selected.clone().expect("new session selected");
        assert!(created_id.starts_with("ses_local_"));
        let created = app
            .sessions
            .iter()
            .find(|s| s.id == created_id)
            .expect("created session");
        assert_eq!(created.title, "New session");
        assert_eq!(created.project, "opencode-native");
        assert_eq!(created.directory, "~/projects/opencode-native");
        assert!(created.loaded);
        assert!(!created.live);
        assert_eq!(created.doc.borrow().message_count(), 0);
        assert!(matches!(
            app.document.borrow().view,
            ConversationViewState::Empty { .. }
        ));
        assert_eq!(app.session_title.get(), "New session");
        assert!(app.status_line.get().contains("Created new session"));
        assert!(app.visible_sessions.contains(&created_id));
        assert!(app.generation.is_none());

        // Creating the new session cancelled/finished the previous demo
        // generation before replacing it.
        assert!(matches!(
            rx.try_recv().expect("cancel old generation"),
            SourceCommand::Cancel { session_id, .. } if session_id == DEMO_SESSION_ID
        ));

        // The freshly created demo session is immediately sendable and the
        // worker can stream a reply for its arbitrary session id.
        app.composer.set("hello new session".into());
        app.send();
        let sent_token = app.generation.as_ref().unwrap().token;
        let (sent_session, assistant_id) = match rx.try_recv().expect("send command") {
            SourceCommand::SendPrompt {
                session_id,
                assistant_id,
                text,
                ..
            } => {
                assert_eq!(session_id, created_id);
                assert_eq!(text, "hello new session");
                (session_id, assistant_id.expect("assistant id"))
            }
            other => panic!("unexpected command: {other:?}"),
        };
        app.on_source_event(SourceEvent::AssistantDelta {
            token: sent_token,
            session_id: sent_session.clone(),
            message_id: assistant_id.clone(),
            kind: crate::state::DeltaKind::Text,
            chunk: "streamed reply".into(),
        });
        app.on_source_event(SourceEvent::AssistantDone {
            token: sent_token,
            session_id: sent_session.clone(),
            message_id: Some(assistant_id),
            cancelled: false,
            error: None,
        });
        assert!(app.generation.is_none());
        {
            let created = app.sessions.iter().find(|s| s.id == sent_session).unwrap();
            let doc = created.doc.borrow();
            assert_eq!(doc.message_count(), 2);
            assert!(doc.messages().iter().any(|m| match m {
                Message::Assistant(a) => a.parts.iter().any(|p| matches!(
                    p,
                    opencode_kit::model::Part::Text { text } if text.as_cow().contains("streamed reply")
                )),
                _ => false,
            }));
        }

        // Empty-area context uses the selected project when not All projects.
        let rune_idx = app
            .visible_projects
            .iter()
            .position(|p| p.as_deref() == Some("opencode-rune"))
            .unwrap();
        app.project_clicked(rune_idx);
        app.generation = None;
        app.create_session(MenuContext::default());
        let rune_session_id = app.selected.clone().unwrap();
        let rune_session = app
            .sessions
            .iter()
            .find(|s| s.id == rune_session_id)
            .unwrap();
        assert_eq!(rune_session.project, "opencode-rune");
        assert_eq!(rune_session.directory, "~/projects/opencode-rune");

        // With All projects selected, empty-area Create session falls back to
        // the currently selected session's project.
        app.project_clicked(0);
        app.open_session("ses_demo_research".into());
        app.create_session(MenuContext::default());
        let current_session_id = app.selected.clone().unwrap();
        let current_session = app
            .sessions
            .iter()
            .find(|s| s.id == current_session_id)
            .unwrap();
        assert_eq!(current_session.project, "opencode-rune");
        assert_eq!(current_session.directory, "~/projects/opencode-rune");

        // No selection/project fallback creates a Workspace project/session.
        let mut bare = App::new(SourceMode::Demo);
        bare.create_session(MenuContext::default());
        let workspace_id = bare.selected.clone().expect("fallback selected");
        let workspace = bare.sessions.iter().find(|s| s.id == workspace_id).unwrap();
        assert_eq!(workspace.project, "Workspace");
        assert_eq!(workspace.directory, "");
        assert!(bare.projects.iter().any(|p| p.name == "Workspace"));
    }

    #[test]
    fn demo_delete_session_resolves_visible_row_reselects_and_handles_empty_state() {
        let (mut app, rx) = demo_app_with_channel();
        assert_eq!(
            app.generation.as_ref().map(|g| g.session_id.as_str()),
            Some(DEMO_SESSION_ID)
        );
        app.push_local_notice(DEMO_SESSION_ID, "temporary notice");

        // Delete a non-selected row by its visible row index.
        let palette_row = app
            .visible_sessions
            .iter()
            .position(|id| id == "ses_demo_palette")
            .unwrap();
        app.delete_session(MenuContext {
            row: Some(palette_row),
            x: None,
            y: None,
        });
        assert!(app.sessions.iter().all(|s| s.id != "ses_demo_palette"));
        assert_eq!(app.selected.as_deref(), Some(DEMO_SESSION_ID));
        assert!(app.generation.is_some());
        assert_eq!(app.project_rows.get()[0][1], "3");

        // Delete the selected session whose generation is active: the worker
        // is cancelled, generation resets, overlay drops, and the next visible
        // session is selected.
        let default_row = app
            .visible_sessions
            .iter()
            .position(|id| id == DEMO_SESSION_ID)
            .unwrap();
        app.delete_session(MenuContext {
            row: Some(default_row),
            x: None,
            y: None,
        });
        assert!(app.generation.is_none());
        assert!(matches!(
            rx.try_recv(),
            Ok(SourceCommand::Cancel { session_id, .. }) if session_id == DEMO_SESSION_ID
        ));
        assert!(app.sessions.iter().all(|s| s.id != DEMO_SESSION_ID));
        assert!(!app.overlays.contains_key(DEMO_SESSION_ID));
        assert_eq!(app.selected.as_deref(), Some(source::DEMO_RICH_SESSION_ID));
        assert_eq!(app.session_title.get(), "Rich transcript fixtures");
        assert!(matches!(
            app.document.borrow().view,
            ConversationViewState::Ready
        ));

        // Filtering only exposes one row: deleting it leaves no visible session
        // and must show the Empty conversation/header state, not stale content.
        app.filter.set("Rich transcript".into());
        app.filter_changed();
        assert_eq!(app.visible_sessions.len(), 1);
        app.delete_session(MenuContext {
            row: Some(0),
            x: None,
            y: None,
        });
        assert!(app.selected.is_none());
        assert!(matches!(
            app.document.borrow().view,
            ConversationViewState::Empty { .. }
        ));
        assert!(app.document.borrow().doc.is_none());
        assert_eq!(app.session_title.get(), "No session selected");
        assert_eq!(app.session_status.get(), "—");
    }

    #[test]
    fn deleting_last_session_shows_empty_state_and_keeps_explicit_projects() {
        let (mut app, _rx) = demo_app_with_channel();
        app.generation = None;
        for _ in 0..4 {
            let selected_id = app.selected.clone().expect("selected session");
            let row = app
                .visible_sessions
                .iter()
                .position(|id| id == &selected_id)
                .unwrap();
            app.delete_session(MenuContext {
                row: Some(row),
                x: None,
                y: None,
            });
        }
        assert!(app.sessions.is_empty());
        assert!(app.selected.is_none());
        assert!(matches!(
            app.document.borrow().view,
            ConversationViewState::Empty { .. }
        ));
        assert!(app.document.borrow().doc.is_none());
        assert_eq!(app.session_title.get(), "No session selected");
        assert!(app.projects.iter().any(|p| p.name == "opencode-native"));
        assert_eq!(app.project_rows.get()[0][1], "0");
        assert!(*app.sidebar_empty.get());
    }

    #[test]
    fn project_seed_from_directory_derives_basename_and_rejects_invalid() {
        let seed = project_seed_from_directory(std::path::Path::new("/work/demo-app"))
            .expect("valid directory");
        assert_eq!(seed.name, "demo-app");
        assert_eq!(seed.directory, "/work/demo-app");
        let trailing = project_seed_from_directory(std::path::Path::new("/work/demo-app/"))
            .expect("trailing slash");
        assert_eq!(trailing.name, "demo-app");
        assert_eq!(trailing.directory, "/work/demo-app");
        assert_eq!(normalize_project_directory("/work/a/../b//c/"), "/work/b/c");
        assert!(project_seed_from_directory(std::path::Path::new("")).is_none());
        assert!(project_seed_from_directory(std::path::Path::new("/")).is_none());
    }

    #[test]
    fn demo_create_project_adds_zero_session_project_and_session_in_it() {
        let (mut app, rx) = demo_app_with_channel();
        app.generation = None;
        assert!(app.create_project_from_path(std::path::Path::new("/work/new-project")));
        assert!(
            app.projects
                .iter()
                .any(|p| p.name == "new-project" && p.directory == "/work/new-project")
        );
        assert_eq!(app.selected_project.as_deref(), Some("new-project"));
        assert!(app.selected.is_none());
        assert!(matches!(
            app.document.borrow().view,
            ConversationViewState::Empty { .. }
        ));
        let rows = app.project_rows.get();
        assert_eq!(
            rows.iter()
                .find(|row| row[0] == "new-project")
                .map(|row| row[1].as_str()),
            Some("0")
        );
        assert!(
            app.visible_projects
                .iter()
                .any(|p| p.as_deref() == Some("new-project"))
        );
        assert!(*app.sidebar_empty.get());
        assert!(
            app.sidebar_empty_text
                .get()
                .contains("No sessions in this project")
        );

        // Persists through sidebar rebuilds/filtering, and duplicate directories
        // select the existing project rather than adding duplicates.
        app.filter.set("no-match".into());
        app.filter_changed();
        app.filter.set(String::new());
        app.filter_changed();
        assert!(app.create_project_from_path(std::path::Path::new("/work/new-project")));
        assert_eq!(
            app.projects
                .iter()
                .filter(|p| p.name == "new-project")
                .count(),
            1
        );
        assert!(
            app.project_rows
                .get()
                .iter()
                .any(|row| row[0] == "new-project" && row[1] == "0")
        );

        // Create session from the empty projects-filtered Sessions list.
        let project_idx = app
            .visible_projects
            .iter()
            .position(|p| p.as_deref() == Some("new-project"))
            .unwrap();
        app.project_clicked(project_idx);
        app.create_session(MenuContext::default());
        let created_id = app.selected.clone().expect("new session selected");
        let created = app.sessions.iter().find(|s| s.id == created_id).unwrap();
        assert_eq!(created.project, "new-project");
        assert_eq!(created.directory, "/work/new-project");
        assert!(matches!(
            app.document.borrow().view,
            ConversationViewState::Empty { .. }
        ));
        assert_eq!(
            app.project_rows
                .get()
                .iter()
                .find(|row| row[0] == "new-project")
                .unwrap()[1],
            "1"
        );
        app.composer.set("hello project".into());
        app.send();
        assert!(matches!(
            rx.try_recv(),
            Ok(SourceCommand::SendPrompt { session_id, .. }) if session_id == created_id
        ));
    }

    #[test]
    fn create_project_dialog_cancellation_is_a_noop() {
        let (mut app, _rx) = demo_app_with_channel();
        app.generation = None;
        let projects_before = app.projects.clone();
        let selected_before = app.selected.clone();
        let project_before = app.selected_project.clone();
        let status_before = app.status_line.get().clone();
        app.create_project(MenuContext::default());
        assert_eq!(app.projects, projects_before);
        assert_eq!(app.selected, selected_before);
        assert_eq!(app.selected_project, project_before);
        assert_eq!(app.status_line.get(), &status_before);
    }

    #[test]
    fn live_context_actions_send_worker_commands_and_reconcile_events() {
        let (mut app, rx) = live_app_with_channel();
        let before = app.sessions.len();

        // Create session: command first, state unchanged until event.
        app.create_session(MenuContext::default());
        match rx.try_recv().expect("create session command") {
            SourceCommand::CreateSession { project, directory } => {
                assert_eq!(project, "proj");
                assert_eq!(directory, "/tmp/proj");
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert_eq!(app.sessions.len(), before);
        app.on_source_event(SourceEvent::SessionCreateFailed {
            message: "server refused".into(),
        });
        assert!(app.status_line.get().contains("server refused"));
        assert_eq!(app.sessions.len(), before);

        app.create_session(MenuContext::default());
        let _ = rx.try_recv();
        let created_seed = SessionSeed {
            id: "ses_created".into(),
            title: "New session".into(),
            project: "proj".into(),
            directory: "/tmp/proj".into(),
            model: "Model".into(),
            updated_label: "now".into(),
            updated_ms: now_ms(),
            messages: Vec::new(),
            loaded: true,
            live: true,
            snapshots: None,
        };
        app.on_source_event(SourceEvent::SessionCreated {
            session: created_seed,
            status: "Created session in proj".into(),
        });
        assert_eq!(app.selected.as_deref(), Some("ses_created"));
        assert_eq!(app.sessions.len(), before + 1);
        let new_row = app
            .visible_sessions
            .iter()
            .position(|id| id == "ses_created")
            .unwrap();

        // Delete session: only removed on success; failure preserves state.
        app.delete_session(MenuContext {
            row: Some(new_row),
            x: None,
            y: None,
        });
        match rx.try_recv().expect("delete session command") {
            SourceCommand::DeleteSession { session_id } => assert_eq!(session_id, "ses_created"),
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(app.sessions.iter().any(|s| s.id == "ses_created"));
        app.on_source_event(SourceEvent::SessionDeleteFailed {
            session_id: "ses_created".into(),
            message: "delete refused".into(),
        });
        assert!(app.sessions.iter().any(|s| s.id == "ses_created"));
        assert!(app.status_line.get().contains("delete refused"));
        app.delete_session(MenuContext {
            row: Some(new_row),
            x: None,
            y: None,
        });
        let _ = rx.try_recv();
        app.on_source_event(SourceEvent::SessionDeleted {
            session_id: "ses_created".into(),
            status: "Session deleted".into(),
        });
        assert!(!app.sessions.iter().any(|s| s.id == "ses_created"));
        assert_eq!(app.selected.as_deref(), Some("ses_live"));

        // Create project: command only; failure leaves state, success registers.
        assert!(app.create_project_from_path(std::path::Path::new("/tmp/newproj")));
        match rx.try_recv().expect("create project command") {
            SourceCommand::CreateProject { name, directory } => {
                assert_eq!(name, "newproj");
                assert_eq!(directory, "/tmp/newproj");
            }
            other => panic!("unexpected command: {other:?}"),
        }
        app.on_source_event(SourceEvent::ProjectCreateFailed {
            message: "location denied".into(),
        });
        assert!(!app.projects.iter().any(|p| p.name == "newproj"));
        assert!(app.status_line.get().contains("location denied"));

        assert!(app.create_project_from_path(std::path::Path::new("/tmp/newproj")));
        let _ = rx.try_recv();
        app.on_source_event(SourceEvent::ProjectCreated {
            project: ProjectSeed {
                name: "newproj".into(),
                directory: "/tmp/newproj".into(),
            },
            projects: vec![
                ProjectSeed {
                    name: "proj".into(),
                    directory: "/tmp/proj".into(),
                },
                ProjectSeed {
                    name: "newproj".into(),
                    directory: "/tmp/newproj".into(),
                },
            ],
            sessions: None,
            status: "Project ready: newproj".into(),
        });
        assert!(app.projects.iter().any(|p| p.name == "newproj"));
        assert_eq!(app.selected_project.as_deref(), Some("newproj"));
        assert!(app.selected.is_none());
        assert!(matches!(
            app.document.borrow().view,
            ConversationViewState::Empty { .. }
        ));
        assert!(app.sidebar_empty_text.get().contains("No sessions"));
    }

    #[test]
    fn live_delete_active_generation_clears_it_on_success_and_missing_source_is_noop() {
        let (mut app, rx) = live_app_with_channel();
        app.composer.set("hello".into());
        app.send();
        assert!(matches!(
            rx.try_recv(),
            Ok(SourceCommand::SendPrompt { .. })
        ));
        assert_eq!(
            app.generation.as_ref().map(|g| g.session_id.as_str()),
            Some("ses_live")
        );
        let row = app
            .visible_sessions
            .iter()
            .position(|id| id == "ses_live")
            .unwrap();
        app.delete_session(MenuContext {
            row: Some(row),
            x: None,
            y: None,
        });
        assert!(matches!(
            rx.try_recv(),
            Ok(SourceCommand::DeleteSession { session_id }) if session_id == "ses_live"
        ));
        // Still active until server confirms deletion.
        assert!(app.generation.is_some());
        app.on_source_event(SourceEvent::SessionDeleted {
            session_id: "ses_live".into(),
            status: "Session deleted".into(),
        });
        assert!(app.generation.is_none());
        assert!(!app.sessions.iter().any(|s| s.id == "ses_live"));
        assert_eq!(app.selected.as_deref(), Some("ses_unloaded"));

        // Missing source leaves all state untouched with a clear error.
        app.source = None;
        let sessions_before: Vec<String> = app.sessions.iter().map(|s| s.id.clone()).collect();
        let projects_before = app.projects.clone();
        let selected_before = app.selected.clone();
        app.create_session(MenuContext::default());
        assert!(app.status_line.get().contains("not running"));
        app.delete_session(MenuContext {
            row: Some(0),
            x: None,
            y: None,
        });
        assert!(app.status_line.get().contains("not running"));
        assert!(!app.create_project_from_path(std::path::Path::new("/tmp/no-source")));
        assert!(app.status_line.get().contains("not running"));
        assert_eq!(
            app.sessions
                .iter()
                .map(|s| s.id.clone())
                .collect::<Vec<_>>(),
            sessions_before
        );
        assert_eq!(app.projects, projects_before);
        assert_eq!(app.selected, selected_before);
    }

    #[test]
    fn initial_refresh_keeps_selected_zero_session_project_empty() {
        let (mut app, rx) = demo_app_with_channel();
        app.generation = None;
        assert!(app.create_project_from_path(std::path::Path::new("/work/empty-proj")));
        assert_eq!(app.selected_project.as_deref(), Some("empty-proj"));
        assert!(app.selected.is_none());
        assert!(matches!(
            app.document.borrow().view,
            ConversationViewState::Empty { .. }
        ));

        app.refresh();
        assert!(matches!(
            rx.try_recv(),
            Ok(SourceCommand::Refresh { selected: None })
        ));
        app.on_source_event(SourceEvent::Initial {
            mode: SourceMode::Demo,
            sessions: source::demo_sessions().expect("demo fixtures"),
            projects: Vec::new(),
            status: "refreshed".into(),
        });
        assert_eq!(app.selected_project.as_deref(), Some("empty-proj"));
        assert!(app.selected.is_none());
        assert!(app.visible_sessions.is_empty());
        assert!(matches!(
            app.document.borrow().view,
            ConversationViewState::Empty { .. }
        ));
        assert!(app.document.borrow().doc.is_none());
        assert_eq!(app.session_title.get(), "No session selected");
        assert_eq!(app.session_status.get(), "—");
        assert_eq!(app.status_line.get(), "refreshed");
        assert!(
            app.project_rows
                .get()
                .iter()
                .any(|row| row[0] == "empty-proj" && row[1] == "0")
        );
    }

    #[test]
    fn duplicate_project_basename_in_different_directory_is_rejected() {
        let (mut app, _rx) = demo_app_with_channel();
        app.generation = None;
        assert!(app.create_project_from_path(std::path::Path::new("/work/alpha/shared")));
        assert_eq!(app.selected_project.as_deref(), Some("shared"));
        let projects_before = app.projects.clone();
        let selected_before = app.selected.clone();

        // Same basename in a different directory must not silently redirect
        // selection to the existing project or corrupt project state.
        assert!(!app.create_project_from_path(std::path::Path::new("/work/beta/shared")));
        assert!(
            app.status_line
                .get()
                .contains("already exists in another directory")
        );
        assert_eq!(app.projects, projects_before);
        assert_eq!(app.selected_project.as_deref(), Some("shared"));
        assert_eq!(app.selected, selected_before);
        assert_eq!(
            app.projects
                .iter()
                .filter(|project| project.name == "shared")
                .count(),
            1
        );
        assert_eq!(
            app.projects
                .iter()
                .find(|project| project.name == "shared")
                .unwrap()
                .directory,
            "/work/alpha/shared"
        );

        // Lexically identical directories (trailing slash) select the existing
        // project instead of duplicating it.
        assert!(app.create_project_from_path(std::path::Path::new("/work/alpha/shared/")));
        assert_eq!(app.projects, projects_before);
        assert!(app.status_line.get().contains("Selected project shared"));
    }

    #[test]
    fn live_project_events_prefer_directory_identity_and_reject_name_collisions() {
        let (mut app, rx) = live_app_with_channel();
        assert!(
            app.projects
                .iter()
                .any(|project| project.name == "proj" && project.directory == "/tmp/proj")
        );

        // A resolved project with the same directory (normalized) but another
        // name resolves to the existing directory-identified project.
        app.on_source_event(SourceEvent::ProjectCreated {
            project: ProjectSeed {
                name: "alias".into(),
                directory: "/tmp/proj/".into(),
            },
            projects: vec![
                ProjectSeed {
                    name: "alias".into(),
                    directory: "/tmp/proj/".into(),
                },
                ProjectSeed {
                    name: "other".into(),
                    directory: "/tmp/other".into(),
                },
            ],
            sessions: None,
            status: "Project ready: proj".into(),
        });
        assert_eq!(app.selected_project.as_deref(), Some("proj"));
        assert!(!app.projects.iter().any(|project| project.name == "alias"));
        assert_eq!(
            app.projects
                .iter()
                .filter(|project| {
                    normalize_project_directory(&project.directory) == "/tmp/proj"
                })
                .count(),
            1
        );
        assert!(
            app.projects
                .iter()
                .any(|project| project.name == "other" && project.directory == "/tmp/other")
        );

        // Session seeds also align by directory.
        app.on_source_event(SourceEvent::SessionCreated {
            session: SessionSeed {
                id: "ses_dir_aligned".into(),
                title: "Aligned".into(),
                project: "alias".into(),
                directory: "/tmp/proj/".into(),
                model: "Model".into(),
                updated_label: "now".into(),
                updated_ms: now_ms(),
                messages: Vec::new(),
                loaded: true,
                live: true,
                snapshots: None,
            },
            status: "Created session in proj".into(),
        });
        assert_eq!(
            app.sessions
                .iter()
                .find(|session| session.id == "ses_dir_aligned")
                .unwrap()
                .project,
            "proj"
        );

        // Creating a same-basename project in another directory is rejected
        // before sending any worker command.
        assert!(!app.create_project_from_path(std::path::Path::new("/tmp/other/proj")));
        assert!(
            app.status_line
                .get()
                .contains("already exists in another directory")
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn live_create_session_empty_workspace_requires_project() {
        let mut app = App::new(SourceMode::Live {
            base: "http://127.0.0.1:4096".into(),
        });
        let (tx, rx) = std::sync::mpsc::channel();
        app.source = Some(SourceHandle::detached_for_test(tx));
        app.active_generation = app.source.as_ref().map(SourceHandle::generation);
        app.on_source_event(SourceEvent::Initial {
            mode: SourceMode::Live {
                base: "http://127.0.0.1:4096".into(),
            },
            sessions: Vec::new(),
            projects: Vec::new(),
            status: "Connected — no sessions found on this server".into(),
        });
        app.create_session(MenuContext::default());
        assert_eq!(app.status_line.get(), "Create or select a project first.");
        assert!(rx.try_recv().is_err());
        assert!(app.sessions.is_empty());
        assert!(app.projects.is_empty());
        assert!(app.selected.is_none());
    }

    #[test]
    fn live_delete_session_dedupes_pending_requests() {
        let (mut app, rx) = live_app_with_channel();
        let row = app
            .visible_sessions
            .iter()
            .position(|id| id == "ses_live")
            .unwrap();
        app.delete_session(MenuContext {
            row: Some(row),
            x: None,
            y: None,
        });
        assert!(matches!(
            rx.try_recv(),
            Ok(SourceCommand::DeleteSession { session_id }) if session_id == "ses_live"
        ));
        app.delete_session(MenuContext {
            row: Some(row),
            x: None,
            y: None,
        });
        assert!(
            rx.try_recv().is_err(),
            "pending duplicate delete must not send a second command"
        );
        assert_eq!(app.status_line.get(), "Deleting session…");

        app.on_source_event(SourceEvent::SessionDeleteFailed {
            session_id: "ses_live".into(),
            message: "temporary error".into(),
        });
        assert!(app.pending_session_deletes.is_empty());
        app.delete_session(MenuContext {
            row: Some(row),
            x: None,
            y: None,
        });
        assert!(matches!(
            rx.try_recv(),
            Ok(SourceCommand::DeleteSession { session_id }) if session_id == "ses_live"
        ));
        app.on_source_event(SourceEvent::SessionDeleted {
            session_id: "ses_live".into(),
            status: "Session deleted".into(),
        });
        assert!(app.pending_session_deletes.is_empty());
    }

    #[test]
    fn real_demo_worker_create_new_session_cancels_active_generation() {
        let mut app = App::new(SourceMode::Demo);
        app.ready();
        assert!(wait_for_inbox(
            &mut app,
            std::time::Duration::from_secs(3),
            |app| { app.sessions.len() == 4 && app.selected.is_some() && app.generation.is_some() }
        ));
        let old_id = app.generation.as_ref().unwrap().session_id.clone();
        assert_eq!(old_id, DEMO_SESSION_ID);

        // Create a new session before the fixture's initial stream can emit
        // chunks; the old worker generation must be cancelled, not orphaned.
        app.create_session(MenuContext::default());
        let new_id = app.selected.clone().expect("new demo session");
        assert_ne!(new_id, old_id);
        assert!(app.generation.is_none());
        assert!(app.status_line.get().contains("Created new session"));
        assert!(
            app.superseded_tokens
                .values()
                .any(|stale| stale.session_id == old_id)
        );
        assert!(app.pending_superseded.contains_key(&old_id));

        // Let the old stream's first chunk deadline pass; no stale deltas,
        // status overwrites, or cancellation notice may leak into the UI.
        let mut stale_deltas = 0;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(900);
        while std::time::Instant::now() < deadline {
            while let Ok(message) = app.inbox.try_recv() {
                if matches!(
                    &message.event,
                    SourceEvent::AssistantDelta { session_id, .. } if session_id == &old_id
                ) {
                    stale_deltas += 1;
                }
                app.on_source_message(message);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(stale_deltas, 0, "replaced demo stream continued emitting");
        assert!(app.status_line.get().contains("Created new session"));
        let old_doc_debug = format!(
            "{:?}",
            app.sessions
                .iter()
                .find(|session| session.id == old_id)
                .unwrap()
                .doc
                .borrow()
                .messages()
        );
        assert!(!old_doc_debug.contains("Generation cancelled"));

        // The new session is immediately usable and completes normally.
        app.composer.set("hello new demo".into());
        app.send();
        assert!(wait_for_inbox(
            &mut app,
            std::time::Duration::from_secs(4),
            |app| {
                app.generation.is_none()
                    && app
                        .sessions
                        .iter()
                        .find(|session| session.id == new_id)
                        .is_some_and(|session| session.doc.borrow().message_count() == 2)
            }
        ));
        assert!(app.status_line.get().contains("Ready"));
        let new_doc_debug = format!(
            "{:?}",
            app.sessions
                .iter()
                .find(|session| session.id == new_id)
                .unwrap()
                .doc
                .borrow()
                .messages()
        );
        assert!(new_doc_debug.contains("Demo reply"));
    }

    #[test]
    fn real_demo_worker_rejects_old_session_send_until_superseded_cancel_settles() {
        let mut app = App::new(SourceMode::Demo);
        app.ready();
        assert!(wait_for_inbox(
            &mut app,
            std::time::Duration::from_secs(3),
            |app| { app.sessions.len() == 4 && app.selected.is_some() && app.generation.is_some() }
        ));
        let old_session = DEMO_SESSION_ID.to_string();
        let old_token = app.generation.as_ref().unwrap().token;
        assert_eq!(old_token, 0);

        app.create_session(MenuContext::default());
        assert!(app.pending_superseded.contains_key(&old_session));

        // Immediately switch back and attempt to send before the worker has
        // processed the superseded cancellation: rejected without mutation.
        app.open_session(old_session.clone());
        let before_count = app
            .sessions
            .iter()
            .find(|session| session.id == old_session)
            .unwrap()
            .doc
            .borrow()
            .message_count();
        app.composer.set("after cancel".into());
        app.send();
        assert_eq!(
            app.status_line.get(),
            "Previous generation is still stopping."
        );
        assert!(app.generation.is_none());
        assert_eq!(app.composer.get(), "after cancel");
        assert_eq!(
            app.sessions
                .iter()
                .find(|session| session.id == old_session)
                .unwrap()
                .doc
                .borrow()
                .message_count(),
            before_count
        );

        // Process the real worker's stale-token cancellation completion.
        assert!(wait_for_inbox(
            &mut app,
            std::time::Duration::from_secs(3),
            |app| !app.pending_superseded.contains_key(&old_session)
        ));
        assert!(app.superseded_tokens.contains_key(&old_token));
        assert!(app.generation.is_none());
        assert_eq!(
            app.status_line.get(),
            "Previous generation is still stopping."
        );

        // Now the retry is accepted with a fresh token and completes normally.
        app.send();
        let new_token = app.generation.as_ref().unwrap().token;
        assert_ne!(new_token, old_token);
        assert!(wait_for_inbox(
            &mut app,
            std::time::Duration::from_secs(4),
            |app| {
                app.generation.is_none()
                    && app
                        .sessions
                        .iter()
                        .find(|session| session.id == old_session)
                        .is_some_and(|session| {
                            session.doc.borrow().message_count() == before_count + 2
                        })
            }
        ));
        assert!(app.status_line.get().contains("Ready"));
        let debug = format!(
            "{:?}",
            app.sessions
                .iter()
                .find(|session| session.id == old_session)
                .unwrap()
                .doc
                .borrow()
                .messages()
        );
        assert!(debug.contains("after cancel"));
    }

    #[test]
    fn real_live_worker_delays_old_session_resend_until_superseded_cancel_settles() {
        #[derive(Default)]
        struct MockState {
            live_echoes: Vec<String>,
            interrupts: usize,
            requests: Vec<String>,
        }
        fn prompt_echo_id(req: &str) -> String {
            req.find("\"id\":\"")
                .and_then(|pos| {
                    let rest = &req[pos + 6..];
                    rest.find('"').map(|end| rest[..end].to_string())
                })
                .unwrap_or_else(|| "msg_fallback".into())
        }
        let state = std::sync::Arc::new(std::sync::Mutex::new(MockState::default()));
        let handler_state = std::sync::Arc::clone(&state);
        let server = TestHttpServer::start(move |req| {
            let first = req.lines().next().unwrap_or("").to_string();
            {
                let mut mock = handler_state.lock().unwrap();
                mock.requests.push(req.to_string());
                if first.starts_with("POST /api/session/ses_live/prompt") {
                    let id = prompt_echo_id(req);
                    mock.live_echoes.push(id.clone());
                    return format!(r#"{{"data":{{"id":"{id}"}}}}"#);
                }
                if first.starts_with("POST /api/session/ses_live/interrupt") {
                    mock.interrupts += 1;
                }
            }
            if first.starts_with("POST /api/session/ses_live/interrupt") {
                // Hold the cancellation response long enough for the UI to
                // navigate back to the old session and attempt another send.
                std::thread::sleep(std::time::Duration::from_millis(300));
                return r#"{"interrupted":true}"#.to_string();
            }
            if first.starts_with("POST /api/session ") {
                return r#"{"data":{"id":"ses_new","title":"New session","location":{"directory":"/tmp/liveproj"},"time":{"created":100,"updated":200},"model":{"id":"m","providerID":"p"}}}"#.to_string();
            }
            if first.starts_with("GET /api/session?") {
                return r#"{"data":[{"id":"ses_live","title":"Live session","location":{"directory":"/tmp/liveproj"},"time":{"created":1,"updated":2},"model":{"id":"m","providerID":"p"}}]}"#.to_string();
            }
            if first.starts_with("GET /api/project") {
                return r#"{"data":[]}"#.to_string();
            }
            if first.starts_with("GET /api/session/ses_live/message") {
                let mock = handler_state.lock().unwrap();
                return match mock.live_echoes.as_slice() {
                    [] => r#"{"data":[]}"#.to_string(),
                    [first] => format!(
                        r#"{{"data":[{{"id":"{first}","type":"user","time":{{"created":1}},"text":"old prompt"}}]}}"#
                    ),
                    [first, second, ..] => format!(
                        r#"{{"data":[{{"id":"{first}","type":"user","time":{{"created":1}},"text":"old prompt"}},{{"id":"{second}","type":"user","time":{{"created":2}},"text":"resend old session"}},{{"id":"msg_resend_reply","type":"assistant","time":{{"created":3,"completed":4}},"content":[{{"type":"text","text":"resend reply"}}]}}]}}"#
                    ),
                };
            }
            if first.starts_with("GET /api/session/ses_new/message") {
                return r#"{"data":[]}"#.to_string();
            }
            "{}".to_string()
        });

        let mut app = App::new(SourceMode::Live {
            base: server.base.clone(),
        });
        app.ready();
        assert!(wait_for_inbox(
            &mut app,
            std::time::Duration::from_secs(4),
            |app| {
                app.sessions.iter().any(|session| session.id == "ses_live")
                    && app.selected.as_deref() == Some("ses_live")
                    && app.source.is_some()
            }
        ));
        app.composer.set("old prompt".into());
        app.send();
        let old_token = app.generation.as_ref().unwrap().token;
        assert!(wait_for_inbox(
            &mut app,
            std::time::Duration::from_secs(3),
            |app| {
                app.generation
                    .as_ref()
                    .is_some_and(|generation| generation.accepted)
            }
        ));

        // Create a new session while the old poll is active. The mock delays
        // the interrupt response so the old cancellation stays pending.
        app.create_session(MenuContext::default());
        assert!(wait_for_inbox(
            &mut app,
            std::time::Duration::from_secs(4),
            |app| {
                app.selected.as_deref() == Some("ses_new")
                    && app.generation.is_none()
                    && app.superseded_tokens.contains_key(&old_token)
                    && app.pending_superseded.contains_key("ses_live")
            }
        ));
        assert!(
            wait_for_inbox(&mut app, std::time::Duration::from_secs(3), |_| {
                state.lock().unwrap().interrupts > 0
            }),
            "old live generation was not interrupted"
        );
        assert!(app.pending_superseded.contains_key("ses_live"));

        // Return to the old session before the delayed cancel completes and
        // attempt to send: it must be rejected with no mutation or command.
        app.open_session("ses_live".into());
        app.composer.set("resend old session".into());
        app.send();
        assert_eq!(
            app.status_line.get(),
            "Previous generation is still stopping."
        );
        assert!(app.generation.is_none());
        assert_eq!(app.composer.get(), "resend old session");

        // Once the worker reports the stale-token cancellation, the pending
        // marker clears without letting its delayed settled refresh overwrite
        // status; the resend then runs under a fresh token and completes.
        assert!(wait_for_inbox(
            &mut app,
            std::time::Duration::from_secs(4),
            |app| !app.pending_superseded.contains_key("ses_live")
        ));
        assert!(app.superseded_tokens.contains_key(&old_token));
        assert_eq!(
            app.status_line.get(),
            "Previous generation is still stopping."
        );
        app.send();
        let new_token = app.generation.as_ref().unwrap().token;
        assert_ne!(new_token, old_token);
        assert!(wait_for_inbox(
            &mut app,
            std::time::Duration::from_secs(4),
            |app| {
                app.generation.is_none()
                    && app.selected.as_deref() == Some("ses_live")
                    && app
                        .sessions
                        .iter()
                        .find(|session| session.id == "ses_live")
                        .is_some_and(|session| {
                            let doc = session.doc.borrow();
                            doc.message_count() == 3
                                && format!("{:?}", doc.messages()).contains("resend reply")
                        })
            }
        ));
        assert!(app.status_line.get().contains("Ready"));
        let mock = state.lock().unwrap();
        assert_eq!(mock.interrupts, 1);
        assert_eq!(
            mock.requests
                .iter()
                .filter(|req| req.starts_with("POST /api/session/ses_live/prompt"))
                .count(),
            2
        );
    }

    #[test]
    fn real_live_worker_create_new_session_cancels_active_mock_generation() {
        #[derive(Default)]
        struct MockState {
            live_echo_id: Option<String>,
            new_echo_id: Option<String>,
            interrupts: usize,
            requests: Vec<String>,
        }
        fn prompt_echo_id(req: &str) -> String {
            req.find("\"id\":\"")
                .and_then(|pos| {
                    let rest = &req[pos + 6..];
                    rest.find('"').map(|end| rest[..end].to_string())
                })
                .unwrap_or_else(|| "msg_fallback".into())
        }
        let state = std::sync::Arc::new(std::sync::Mutex::new(MockState::default()));
        let handler_state = std::sync::Arc::clone(&state);
        let server = TestHttpServer::start(move |req| {
            let first = req.lines().next().unwrap_or("").to_string();
            let mut mock = handler_state.lock().unwrap();
            mock.requests.push(req.to_string());
            if first.starts_with("POST /api/session/ses_live/prompt") {
                let id = prompt_echo_id(req);
                mock.live_echo_id = Some(id.clone());
                return format!(r#"{{"data":{{"id":"{id}"}}}}"#);
            }
            if first.starts_with("POST /api/session/ses_new/prompt") {
                let id = prompt_echo_id(req);
                mock.new_echo_id = Some(id.clone());
                return format!(r#"{{"data":{{"id":"{id}"}}}}"#);
            }
            if first.starts_with("POST /api/session/ses_live/interrupt") {
                mock.interrupts += 1;
                return r#"{"interrupted":true}"#.to_string();
            }
            if first.starts_with("POST /api/session ") {
                return r#"{"data":{"id":"ses_new","title":"New session","location":{"directory":"/tmp/liveproj"},"time":{"created":100,"updated":200},"model":{"id":"m","providerID":"p"}}}"#.to_string();
            }
            if first.starts_with("GET /api/session?") {
                return r#"{"data":[{"id":"ses_live","title":"Live session","location":{"directory":"/tmp/liveproj"},"time":{"created":1,"updated":2},"model":{"id":"m","providerID":"p"}}]}"#.to_string();
            }
            if first.starts_with("GET /api/project") {
                return r#"{"data":[]}"#.to_string();
            }
            if first.starts_with("GET /api/session/ses_live/message") {
                if let Some(id) = &mock.live_echo_id {
                    return format!(
                        r#"{{"data":[{{"id":"{id}","type":"user","time":{{"created":1}},"text":"hello live"}}]}}"#
                    );
                }
                return r#"{"data":[]}"#.to_string();
            }
            if first.starts_with("GET /api/session/ses_new/message") {
                if let Some(id) = &mock.new_echo_id {
                    return format!(
                        r#"{{"data":[{{"id":"{id}","type":"user","time":{{"created":1}},"text":"hello new"}},{{"id":"msg_new_reply","type":"assistant","time":{{"created":2,"completed":3}},"content":[{{"type":"text","text":"new live reply"}}]}}]}}"#
                    );
                }
                return r#"{"data":[]}"#.to_string();
            }
            "{}".to_string()
        });

        let mut app = App::new(SourceMode::Live {
            base: server.base.clone(),
        });
        app.ready();
        assert!(wait_for_inbox(
            &mut app,
            std::time::Duration::from_secs(4),
            |app| {
                app.sessions.iter().any(|session| session.id == "ses_live")
                    && app.selected.as_deref() == Some("ses_live")
                    && app.source.is_some()
            }
        ));
        assert!(
            app.projects
                .iter()
                .any(|project| project.name == "liveproj" && project.directory == "/tmp/liveproj")
        );

        // Start a live generation that keeps polling the mock server.
        app.composer.set("hello live".into());
        app.send();
        assert!(wait_for_inbox(
            &mut app,
            std::time::Duration::from_secs(3),
            |app| {
                app.generation
                    .as_ref()
                    .is_some_and(|generation| generation.accepted)
            }
        ));

        // Creating a new session while that poll is active must stop/cancel the
        // old generation before replacing it.
        app.create_session(MenuContext::default());
        assert!(wait_for_inbox(
            &mut app,
            std::time::Duration::from_secs(4),
            |app| {
                app.selected.as_deref() == Some("ses_new")
                    && app.generation.is_none()
                    && app
                        .superseded_tokens
                        .values()
                        .any(|stale| stale.session_id == "ses_live")
            }
        ));
        assert!(
            wait_for_inbox(&mut app, std::time::Duration::from_secs(3), |_| {
                state.lock().unwrap().interrupts > 0
            }),
            "old live generation was not interrupted"
        );
        assert_eq!(app.status_line.get(), "Created session in liveproj");
        let old_doc_debug = format!(
            "{:?}",
            app.sessions
                .iter()
                .find(|session| session.id == "ses_live")
                .unwrap()
                .doc
                .borrow()
                .messages()
        );
        assert!(!old_doc_debug.contains("Generation cancelled"));

        // Wait past the settled-refresh delay: stale status/transcript from the
        // replaced session must be suppressed.
        let drain_until = std::time::Instant::now() + std::time::Duration::from_millis(550);
        while std::time::Instant::now() < drain_until {
            pump_inbox(&mut app);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(app.status_line.get(), "Created session in liveproj");
        assert!(app.generation.is_none());

        // The newly created session sends and finishes a real live poll.
        app.composer.set("hello new".into());
        app.send();
        assert!(wait_for_inbox(
            &mut app,
            std::time::Duration::from_secs(4),
            |app| {
                app.selected.as_deref() == Some("ses_new")
                    && app.generation.is_none()
                    && app
                        .sessions
                        .iter()
                        .find(|session| session.id == "ses_new")
                        .is_some_and(|session| {
                            let doc = session.doc.borrow();
                            doc.message_count() == 2
                                && format!("{:?}", doc.messages()).contains("new live reply")
                        })
            }
        ));
        assert!(app.status_line.get().contains("Ready"));
        let requests = state.lock().unwrap().requests.clone();
        assert!(
            requests
                .iter()
                .any(|req| { req.starts_with("POST /api/session/ses_live/interrupt") })
        );
        assert!(
            requests
                .iter()
                .any(|req| req.starts_with("POST /api/session/ses_new/prompt"))
        );
    }

    #[test]
    fn demo_send_into_superseded_session_rejects_until_cancel_and_ignores_old_token() {
        let (mut app, rx) = demo_app_with_channel();
        let old_session = DEMO_SESSION_ID.to_string();
        let old_token = app.generation.as_ref().unwrap().token;
        assert_eq!(old_token, 0);

        app.create_session(MenuContext::default());
        assert!(matches!(
            rx.try_recv().expect("superseded cancel command"),
            SourceCommand::Cancel { token, session_id }
                if token == old_token && session_id == old_session
        ));
        assert!(app.pending_superseded.contains_key(&old_session));
        assert!(app.superseded_tokens.contains_key(&old_token));

        // Switch back to the old session and try to send before the delayed
        // cancellation completion arrives: reject without mutating doc/composer.
        app.open_session(old_session.clone());
        let before_count = app
            .sessions
            .iter()
            .find(|session| session.id == old_session)
            .unwrap()
            .doc
            .borrow()
            .message_count();
        app.composer.set("second prompt".into());
        app.send();
        assert_eq!(
            app.status_line.get(),
            "Previous generation is still stopping."
        );
        assert!(app.generation.is_none());
        assert_eq!(app.composer.get(), "second prompt");
        assert!(rx.try_recv().is_err());
        assert_eq!(
            app.sessions
                .iter()
                .find(|session| session.id == old_session)
                .unwrap()
                .doc
                .borrow()
                .message_count(),
            before_count
        );

        // Late old-token deltas/status are suppressed.
        app.on_source_event(SourceEvent::AssistantDelta {
            token: old_token,
            session_id: old_session.clone(),
            message_id: source::DEMO_STREAM_MESSAGE_ID.into(),
            kind: crate::state::DeltaKind::Text,
            chunk: "STALE_DELTA".into(),
        });
        app.on_source_event(SourceEvent::Status {
            token: Some(old_token),
            message: "STALE_STATUS".into(),
        });
        assert!(!app.status_line.get().contains("STALE"));
        let old_doc_debug = format!(
            "{:?}",
            app.sessions
                .iter()
                .find(|session| session.id == old_session)
                .unwrap()
                .doc
                .borrow()
                .messages()
        );
        assert!(!old_doc_debug.contains("STALE_DELTA"));

        // Delayed cancellation settles the pending marker quietly and keeps
        // the token permanently suppressed (not cleared merely by sending).
        app.on_source_event(SourceEvent::AssistantDone {
            token: old_token,
            session_id: old_session.clone(),
            message_id: Some(source::DEMO_STREAM_MESSAGE_ID.into()),
            cancelled: true,
            error: None,
        });
        assert!(!app.pending_superseded.contains_key(&old_session));
        assert!(app.superseded_tokens.contains_key(&old_token));
        assert_eq!(
            app.status_line.get(),
            "Previous generation is still stopping."
        );
        let old_doc_debug = format!(
            "{:?}",
            app.sessions
                .iter()
                .find(|session| session.id == old_session)
                .unwrap()
                .doc
                .borrow()
                .messages()
        );
        assert!(!old_doc_debug.contains("Generation cancelled"));

        // Now sending succeeds with a fresh token.
        app.composer.set("fresh prompt".into());
        app.send();
        let (new_token, new_assistant_id) = match rx.try_recv().expect("new send command") {
            SourceCommand::SendPrompt {
                token,
                session_id,
                assistant_id,
                text,
                ..
            } => {
                assert_eq!(session_id, old_session);
                assert_eq!(text, "fresh prompt");
                assert_ne!(token, old_token);
                (token, assistant_id.expect("demo assistant id"))
            }
            other => panic!("unexpected command: {other:?}"),
        };
        assert_eq!(app.generation.as_ref().unwrap().token, new_token);
        assert!(app.composer.get().is_empty());

        // Another late old-token completion/status after the new send must not
        // clobber the current generation or footer status.
        app.on_source_event(SourceEvent::AssistantDone {
            token: old_token,
            session_id: old_session.clone(),
            message_id: Some(source::DEMO_STREAM_MESSAGE_ID.into()),
            cancelled: true,
            error: None,
        });
        app.on_source_event(SourceEvent::Status {
            token: Some(old_token),
            message: "STALE_AFTER_SEND".into(),
        });
        assert_eq!(app.generation.as_ref().unwrap().token, new_token);
        assert_eq!(app.status_line.get(), "Sending to demo worker…");

        app.on_source_event(SourceEvent::Status {
            token: Some(new_token),
            message: "Demo reply streaming…".into(),
        });
        app.on_source_event(SourceEvent::AssistantDelta {
            token: new_token,
            session_id: old_session.clone(),
            message_id: new_assistant_id.clone(),
            kind: crate::state::DeltaKind::Text,
            chunk: "fresh text".into(),
        });
        app.on_source_event(SourceEvent::AssistantDone {
            token: new_token,
            session_id: old_session.clone(),
            message_id: Some(new_assistant_id),
            cancelled: false,
            error: None,
        });
        assert!(app.generation.is_none());
        assert!(app.status_line.get().contains("Ready"));
        let new_doc_debug = format!(
            "{:?}",
            app.sessions
                .iter()
                .find(|session| session.id == old_session)
                .unwrap()
                .doc
                .borrow()
                .messages()
        );
        assert!(new_doc_debug.contains("fresh text"));
    }

    #[test]
    fn live_session_created_and_live_prompt_accepted_tokens_cannot_cross_clobber() {
        let (mut app, rx) = live_app_with_channel();
        app.composer.set("first live".into());
        app.send();
        let old_token = app.generation.as_ref().unwrap().token;
        let _ = rx.try_recv().expect("initial send command");

        // Session creation arrives while the old generation is still awaiting
        // acceptance; supersede cancels it and selects the new session.
        app.on_source_event(SourceEvent::SessionCreated {
            session: SessionSeed {
                id: "ses_created".into(),
                title: "New session".into(),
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
            status: "Created session in proj".into(),
        });
        assert!(matches!(
            rx.try_recv().expect("superseded cancel"),
            SourceCommand::Cancel { token, session_id }
                if token == old_token && session_id == "ses_live"
        ));
        assert_eq!(app.selected.as_deref(), Some("ses_created"));
        assert!(app.pending_superseded.contains_key("ses_live"));
        assert!(app.superseded_tokens.contains_key(&old_token));
        let status_after_create = app.status_line.get().clone();
        assert_eq!(status_after_create, "Created session in proj");

        // A delayed acceptance for the replaced generation must not update
        // status, add an echo, or clear composer.
        app.composer.set("old composer text".into());
        app.on_source_event(SourceEvent::LivePromptAccepted {
            token: old_token,
            session_id: "ses_live".into(),
            message_id: Some("msg_old_accept".into()),
        });
        assert_eq!(app.status_line.get(), &status_after_create);
        assert!(app.generation.is_none());
        assert_eq!(app.composer.get(), "old composer text");
        assert!(
            !format!(
                "{:?}",
                app.sessions
                    .iter()
                    .find(|session| session.id == "ses_live")
                    .unwrap()
                    .doc
                    .borrow()
                    .messages()
            )
            .contains("msg_old_accept")
        );

        // Switching to the old session and trying to send before its delayed
        // cancellation completes is rejected.
        app.open_session("ses_live".into());
        app.composer.set("replacement prompt".into());
        app.send();
        assert_eq!(
            app.status_line.get(),
            "Previous generation is still stopping."
        );
        assert!(app.generation.is_none());
        assert_eq!(app.composer.get(), "replacement prompt");
        assert!(rx.try_recv().is_err());

        // Delayed cancellation completion settles pending suppression quietly;
        // a stale settled-refresh page for the old token is also ignored.
        app.on_source_event(SourceEvent::AssistantDone {
            token: old_token,
            session_id: "ses_live".into(),
            message_id: None,
            cancelled: true,
            error: None,
        });
        app.on_source_event(SourceEvent::TranscriptLoaded {
            token: Some(old_token),
            session_id: "ses_live".into(),
            messages: Vec::new(),
            snapshots: None,
            status: "Stopped — session refreshed".into(),
        });
        assert!(!app.pending_superseded.contains_key("ses_live"));
        assert!(app.superseded_tokens.contains_key(&old_token));
        assert_eq!(
            app.status_line.get(),
            "Previous generation is still stopping."
        );

        // Sending into the old session now succeeds, with a new token.
        app.send();
        let new_token = match rx.try_recv().expect("new live send") {
            SourceCommand::SendPrompt {
                token,
                session_id,
                text,
                ..
            } => {
                assert_eq!(session_id, "ses_live");
                assert_eq!(text, "replacement prompt");
                assert_ne!(token, old_token);
                token
            }
            other => panic!("unexpected command: {other:?}"),
        };
        assert_eq!(app.generation.as_ref().unwrap().token, new_token);
        assert!(!app.generation.as_ref().unwrap().accepted);

        // Late old-token acceptance/completion must not match or clear the new
        // generation/status.
        app.on_source_event(SourceEvent::LivePromptAccepted {
            token: old_token,
            session_id: "ses_live".into(),
            message_id: Some("msg_old_accept_2".into()),
        });
        app.on_source_event(SourceEvent::AssistantDone {
            token: old_token,
            session_id: "ses_live".into(),
            message_id: None,
            cancelled: true,
            error: None,
        });
        assert_eq!(app.generation.as_ref().unwrap().token, new_token);
        assert!(!app.generation.as_ref().unwrap().accepted);
        assert_eq!(app.status_line.get(), "Sending prompt to server…");

        // The new token is accepted and completes normally; stale status/error
        // events for the old token are ignored.
        app.on_source_event(SourceEvent::LivePromptAccepted {
            token: new_token,
            session_id: "ses_live".into(),
            message_id: Some("msg_new_accept".into()),
        });
        assert!(app.generation.as_ref().unwrap().accepted);
        assert_eq!(app.generation.as_ref().unwrap().token, new_token);
        assert!(app.status_line.get().contains("Prompt accepted"));
        app.on_source_event(SourceEvent::Status {
            token: Some(old_token),
            message: "STALE_OLD_STATUS".into(),
        });
        app.on_source_event(SourceEvent::Error {
            token: Some(old_token),
            context: "Refresh session".into(),
            message: "stale old error".into(),
            fatal: false,
        });
        assert!(!app.status_line.get().contains("STALE"));
        assert!(app.status_line.get().contains("Prompt accepted"));
        app.on_source_event(SourceEvent::AssistantDone {
            token: new_token,
            session_id: "ses_live".into(),
            message_id: Some("msg_new_reply".into()),
            cancelled: false,
            error: None,
        });
        assert!(app.generation.is_none());
        assert!(app.status_line.get().contains("Ready"));
    }

    #[test]
    fn server_projects_with_duplicate_basenames_group_by_directory_and_disambiguate() {
        let mut app = App::new(SourceMode::Live {
            base: "http://127.0.0.1:4096".into(),
        });
        let (tx, rx) = std::sync::mpsc::channel();
        app.source = Some(SourceHandle::detached_for_test(tx));
        app.active_generation = app.source.as_ref().map(SourceHandle::generation);
        let seed = |id: &str, title: &str, project: &str, directory: &str| SessionSeed {
            id: id.into(),
            title: title.into(),
            project: project.into(),
            directory: directory.into(),
            model: "Model".into(),
            updated_label: "now".into(),
            updated_ms: now_ms(),
            messages: Vec::new(),
            loaded: true,
            live: true,
            snapshots: None,
        };
        app.on_source_event(SourceEvent::Initial {
            mode: SourceMode::Live {
                base: "http://127.0.0.1:4096".into(),
            },
            sessions: vec![
                seed("ses_a", "Alpha session", "shared", "/tmp/a/shared"),
                seed("ses_b", "Beta session", "shared", "/tmp/b/shared"),
            ],
            projects: vec![
                ProjectSeed {
                    name: "shared".into(),
                    directory: "/tmp/a/shared".into(),
                },
                ProjectSeed {
                    name: "shared".into(),
                    directory: "/tmp/b/shared".into(),
                },
            ],
            status: "connected".into(),
        });
        assert_eq!(app.projects.len(), 2);
        let first_label = app.projects[0].name.clone();
        let second_label = app.projects[1].name.clone();
        assert_eq!(first_label, "shared");
        assert_eq!(second_label, "shared (/tmp/b/shared)");
        assert_ne!(first_label, second_label);
        assert_eq!(
            app.sessions
                .iter()
                .find(|s| s.id == "ses_a")
                .unwrap()
                .project,
            first_label
        );
        assert_eq!(
            app.sessions
                .iter()
                .find(|s| s.id == "ses_b")
                .unwrap()
                .project,
            second_label
        );
        let rows = app.project_rows.get();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], vec!["All projects".to_string(), "2".to_string()]);
        assert!(
            rows.iter()
                .any(|row| row[0] == first_label && row[1] == "1")
        );
        assert!(
            rows.iter()
                .any(|row| row[0] == second_label && row[1] == "1")
        );

        // Search filter still matches directory identity while All is selected.
        app.filter.set("/tmp/b/shared".into());
        app.filter_changed();
        assert_eq!(app.visible_sessions, vec!["ses_b".to_string()]);
        app.filter.set(String::new());
        app.filter_changed();

        // Selecting the second project filters/selects only its session and
        // Create session sends that directory with the disambiguated label.
        let second_index = app
            .visible_projects
            .iter()
            .position(|project| project.as_deref() == Some(second_label.as_str()))
            .unwrap();
        app.project_clicked(second_index);
        assert_eq!(app.selected_project.as_deref(), Some(second_label.as_str()));
        assert_eq!(app.visible_sessions, vec!["ses_b".to_string()]);
        assert_eq!(app.selected.as_deref(), Some("ses_b"));
        app.create_session(MenuContext::default());
        match rx.try_recv().expect("create session command") {
            SourceCommand::CreateSession { project, directory } => {
                assert_eq!(project, second_label);
                assert_eq!(directory, "/tmp/b/shared");
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // A server SessionCreated with the raw basename still attaches by
        // directory to the disambiguated project.
        app.on_source_event(SourceEvent::SessionCreated {
            session: seed("ses_c", "Gamma session", "shared", "/tmp/b/shared"),
            status: "Created session in shared".into(),
        });
        assert_eq!(
            app.sessions
                .iter()
                .find(|s| s.id == "ses_c")
                .unwrap()
                .project,
            second_label
        );

        // Existing directory selects the matching project without a command;
        // a new same-basename directory is rejected without mutating state.
        assert!(app.create_project_from_path(std::path::Path::new("/tmp/b/shared")));
        assert_eq!(app.selected_project.as_deref(), Some(second_label.as_str()));
        assert!(app.status_line.get().contains("Selected project"));
        assert!(rx.try_recv().is_err());
        let projects_before = app.projects.clone();
        assert!(!app.create_project_from_path(std::path::Path::new("/tmp/c/shared")));
        assert!(
            app.status_line
                .get()
                .contains("already exists in another directory")
        );
        assert_eq!(app.projects, projects_before);
        assert!(rx.try_recv().is_err());

        // A server-resolved ProjectCreated with the same basename in another
        // directory is retained under a distinct directory label.
        app.on_source_event(SourceEvent::ProjectCreated {
            project: ProjectSeed {
                name: "shared".into(),
                directory: "/tmp/c/shared".into(),
            },
            projects: vec![
                ProjectSeed {
                    name: "shared".into(),
                    directory: "/tmp/a/shared".into(),
                },
                ProjectSeed {
                    name: "shared".into(),
                    directory: "/tmp/b/shared".into(),
                },
                ProjectSeed {
                    name: "shared".into(),
                    directory: "/tmp/c/shared".into(),
                },
            ],
            sessions: None,
            status: "Project ready: shared".into(),
        });
        let third_label = "shared (/tmp/c/shared)";
        assert_eq!(app.projects.len(), 3);
        assert!(
            app.projects
                .iter()
                .any(|project| project.name == third_label && project.directory == "/tmp/c/shared")
        );
        assert_eq!(app.selected_project.as_deref(), Some(third_label));
        assert!(app.selected.is_none());
        assert!(matches!(
            app.document.borrow().view,
            ConversationViewState::Empty { .. }
        ));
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
            projects: Vec::new(),
            status: "demo ready".into(),
        });
        app.open_session(source::DEMO_RICH_SESSION_ID.into());
        assert_eq!(app.selected.as_deref(), Some(source::DEMO_RICH_SESSION_ID));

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
            token: None,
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
