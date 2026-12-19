//! Modal model selector and Add Model wizard.
//!
//! The dialog talks to the OpenCode server on a small worker thread so catalog
//! loads, provider sign-in polling, and model switching never block the UI. The
//! worker delivers results back over RSFusion's mpsc wake channel; the dialog's
//! XML view (views/model_wizard.xml) switches between pages using scalar flags.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use opencode_kit::client::Server;
use opencode_kit::integration::{
    AttemptStatus, Authorization, Field, FieldKind, Integration, Method, MethodKind,
    with_location_query,
};
use opencode_kit::model::ModelRef;
use rsfusion::core::{Scalar, View};
use rsfusion::dialog::{dialog_accept, dialog_cancel};
use rsfusion::mpsc::Receiver;
use rsfusion::types::Color;
use serde_json::{Map, Value};

use crate::state::SourceMode;

const POPULAR_PROVIDERS: [&str; 10] = [
    "opencode-go",
    "opencode",
    "google-ai-plan",
    "openai",
    "anthropic",
    "claude-agent",
    "github-copilot",
    "google",
    "openrouter",
    "vercel",
];
const AUTH_POLL_INTERVAL: Duration = Duration::from_millis(500);
const WORKER_IDLE_TICK: Duration = Duration::from_millis(100);

fn provider_rank(id: &str) -> usize {
    match id {
        "opencode-go" => 0,
        "opencode" => 1,
        _ => POPULAR_PROVIDERS
            .iter()
            .position(|candidate| *candidate == id)
            .map(|index| index + 2)
            .unwrap_or(POPULAR_PROVIDERS.len() + 2),
    }
}

#[derive(Clone, Debug)]
struct ModelOption {
    provider_id: String,
    provider_name: String,
    id: String,
    name: String,
    variants: Vec<String>,
    free: bool,
}

impl ModelOption {
    fn display(&self) -> String {
        if self.name.trim().is_empty() {
            self.id.clone()
        } else {
            self.name.clone()
        }
    }
}

#[derive(Clone, Debug)]
struct IntegrationOption {
    id: String,
    name: String,
    methods: Vec<Method>,
    accounts: usize,
}

impl IntegrationOption {
    fn method_by_index(&self, index: usize) -> Option<&Method> {
        self.methods.get(index)
    }
}

#[derive(Clone, Debug)]
struct AuthInfo {
    attempt: String,
    url: String,
    instructions: String,
    code: bool,
    paste: bool,
    notice: Option<String>,
}

impl From<Authorization> for AuthInfo {
    fn from(auth: Authorization) -> Self {
        Self {
            attempt: auth.attempt,
            url: auth.url,
            instructions: auth.instructions,
            code: auth.code,
            paste: auth.paste,
            notice: auth.notice,
        }
    }
}

/// The selection returned to the main window after a successful apply.
#[derive(Clone, Debug)]
pub struct ModelChoice {
    pub provider: String,
    pub provider_name: String,
    pub id: String,
    pub name: String,
    pub display: String,
    pub variant: String,
}

#[derive(Clone, Debug)]
enum WizardEvent {
    Catalog {
        op_id: u64,
        models: Vec<ModelOption>,
        integrations: Vec<IntegrationOption>,
        connected: Option<String>,
    },
    CatalogFailed {
        op_id: u64,
        message: String,
    },
    OauthStarted {
        op_id: u64,
        auth: AuthInfo,
    },
    CommandStarted {
        op_id: u64,
        integration: String,
        attempt: String,
    },
    AuthProgress {
        op_id: u64,
        message: String,
    },
    CommandProgress {
        op_id: u64,
        output: String,
    },
    AuthFailed {
        op_id: u64,
        message: String,
    },
    Applied {
        op_id: u64,
        model: ModelChoice,
    },
    ApplyFailed {
        op_id: u64,
        message: String,
    },
}

#[derive(Clone, Debug)]
enum WizardCommand {
    LoadCatalog {
        op_id: u64,
    },
    ConnectKey {
        op_id: u64,
        integration: String,
        key: String,
        answer: Option<Value>,
    },
    StartOAuth {
        op_id: u64,
        integration: String,
        method_id: String,
        answer: Option<Value>,
    },
    CompleteOAuth {
        op_id: u64,
        integration: String,
        attempt: String,
        value: String,
    },
    StartCommand {
        op_id: u64,
        integration: String,
        method_id: String,
    },
    ConnectExternal {
        op_id: u64,
        integration: String,
        method_id: String,
        answer: Option<Value>,
    },
    CancelAttempt {
        integration: String,
        attempt: String,
        command: bool,
    },
    ApplyModel {
        op_id: u64,
        session_id: String,
        provider: String,
        id: String,
        name: String,
        provider_name: String,
        variant: String,
    },
    Shutdown,
}

struct WizardWorker {
    cmd_tx: Option<std::sync::mpsc::Sender<WizardCommand>>,
    join: Option<std::thread::JoinHandle<()>>,
    cancel: Arc<AtomicBool>,
}

impl WizardWorker {
    fn spawn(
        mode: SourceMode,
        directory: Option<String>,
        tx: rsfusion::mpsc::Sender<WizardEvent>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let join = std::thread::Builder::new()
            .name("opencode-model-wizard".into())
            .spawn(move || run_worker(mode, directory, cmd_rx, tx, worker_cancel))
            .ok();
        Self {
            cmd_tx: if join.is_some() { Some(cmd_tx) } else { None },
            join,
            cancel,
        }
    }

    fn send(&self, command: WizardCommand) {
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(command);
        }
    }
}

impl Drop for WizardWorker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(WizardCommand::Shutdown);
        }
        let Some(join) = self.join.take() else {
            return;
        };
        let deadline = Instant::now() + Duration::from_millis(80);
        while !join.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        if join.is_finished() {
            let _ = join.join();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    Select,
    Variant,
    Provider,
    Method,
    Form,
    Key,
    Auth,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingOp {
    None,
    ConnectKey,
    StartAuth,
    CompleteAuth,
    Apply,
}

struct FormState {
    integration: IntegrationOption,
    method: Method,
    fields: Vec<Field>,
    answer: Map<String, Value>,
    index: usize,
}

#[derive(Clone, Debug)]
struct AttemptInfo {
    integration: String,
    attempt: String,
    command: bool,
}

/// RSFusion modal dialog for selecting a connected model or adding a provider.
#[derive(View)]
#[view(path = "model_wizard.xml")]
pub struct ModelWizardDialog {
    inbox: Receiver<WizardEvent>,
    worker: Option<WizardWorker>,
    session_id: String,
    current_model: String,

    page: Page,
    busy: bool,
    catalog_loaded: bool,
    pending_op: PendingOp,
    op_id: u64,
    models: Vec<ModelOption>,
    integrations: Vec<IntegrationOption>,
    variant_model: Option<ModelOption>,
    variant_choices: Vec<String>,
    current_integration: Option<IntegrationOption>,
    current_method: Option<Method>,
    form: Option<FormState>,
    form_answer: Map<String, Value>,
    form_choices: Vec<(String, String)>,
    current_attempt: Option<AttemptInfo>,
    applied: Option<ModelChoice>,

    muted_color: Scalar<Color>,
    error_color: Scalar<Color>,
    heading: Scalar<String>,
    notice_text: Scalar<String>,
    has_notice: Scalar<bool>,
    error_text: Scalar<String>,
    has_error: Scalar<bool>,
    page_select: Scalar<bool>,
    page_variant: Scalar<bool>,
    page_provider: Scalar<bool>,
    page_method: Scalar<bool>,
    page_form: Scalar<bool>,
    page_key: Scalar<bool>,
    page_auth: Scalar<bool>,

    select_help: Scalar<String>,
    step_help: Scalar<String>,
    models_empty: Scalar<bool>,
    model_rows: Scalar<Vec<Vec<String>>>,
    model_selection: Scalar<Vec<usize>>,
    variant_help: Scalar<String>,
    variant_rows: Scalar<Vec<Vec<String>>>,
    variant_selection: Scalar<Vec<usize>>,
    provider_rows: Scalar<Vec<Vec<String>>>,
    provider_selection: Scalar<Vec<usize>>,
    method_rows: Scalar<Vec<Vec<String>>>,
    method_selection: Scalar<Vec<usize>>,

    form_title: Scalar<String>,
    form_description: Scalar<String>,
    form_has_description: Scalar<bool>,
    form_placeholder: Scalar<String>,
    form_is_text: Scalar<bool>,
    form_text: Scalar<String>,
    form_is_choice: Scalar<bool>,
    form_choices_rows: Scalar<Vec<Vec<String>>>,
    form_choice_selection: Scalar<Vec<usize>>,
    form_show_custom: Scalar<bool>,
    form_custom: Scalar<String>,

    key_help: Scalar<String>,
    key_input: Scalar<String>,
    auth_title: Scalar<String>,
    auth_message: Scalar<String>,
    auth_output: Scalar<String>,
    auth_has_output: Scalar<bool>,
    auth_url: Scalar<String>,
    auth_has_url: Scalar<bool>,
    auth_input: Scalar<String>,
    auth_has_input: Scalar<bool>,
}

impl ModelWizardDialog {
    pub fn new(
        mode: SourceMode,
        directory: Option<String>,
        session_id: String,
        current_model: String,
        muted: Color,
    ) -> Self {
        let (tx, inbox) = rsfusion::mpsc::channel::<WizardEvent>();
        let worker = WizardWorker::spawn(mode, directory.clone(), tx);
        let mut dialog = Self {
            inbox,
            worker: Some(worker),
            session_id,
            current_model,
            page: Page::Select,
            busy: false,
            catalog_loaded: false,
            pending_op: PendingOp::None,
            op_id: 0,
            models: Vec::new(),
            integrations: Vec::new(),
            variant_model: None,
            variant_choices: Vec::new(),
            current_integration: None,
            current_method: None,
            form: None,
            form_answer: Map::new(),
            form_choices: Vec::new(),
            current_attempt: None,
            applied: None,
            muted_color: Scalar::new(muted),
            error_color: Scalar::new(Color::Red),
            heading: Scalar::new("Select model".into()),
            notice_text: Scalar::new("Loading models…".into()),
            has_notice: Scalar::new(true),
            error_text: Scalar::new(String::new()),
            has_error: Scalar::new(false),
            page_select: Scalar::new(true),
            page_variant: Scalar::new(false),
            page_provider: Scalar::new(false),
            page_method: Scalar::new(false),
            page_form: Scalar::new(false),
            page_key: Scalar::new(false),
            page_auth: Scalar::new(false),
            select_help: Scalar::new("Loading connected models…".into()),
            step_help: Scalar::new(String::new()),
            models_empty: Scalar::new(true),
            model_rows: Scalar::new(Vec::new()),
            model_selection: Scalar::new(Vec::new()),
            variant_help: Scalar::new(String::new()),
            variant_rows: Scalar::new(Vec::new()),
            variant_selection: Scalar::new(Vec::new()),
            provider_rows: Scalar::new(Vec::new()),
            provider_selection: Scalar::new(Vec::new()),
            method_rows: Scalar::new(Vec::new()),
            method_selection: Scalar::new(Vec::new()),
            form_title: Scalar::new(String::new()),
            form_description: Scalar::new(String::new()),
            form_has_description: Scalar::new(false),
            form_placeholder: Scalar::new(String::new()),
            form_is_text: Scalar::new(false),
            form_text: Scalar::new(String::new()),
            form_is_choice: Scalar::new(false),
            form_choices_rows: Scalar::new(Vec::new()),
            form_choice_selection: Scalar::new(Vec::new()),
            form_show_custom: Scalar::new(false),
            form_custom: Scalar::new(String::new()),
            key_help: Scalar::new(String::new()),
            key_input: Scalar::new(String::new()),
            auth_title: Scalar::new(String::new()),
            auth_message: Scalar::new(String::new()),
            auth_output: Scalar::new(String::new()),
            auth_has_output: Scalar::new(false),
            auth_url: Scalar::new(String::new()),
            auth_has_url: Scalar::new(false),
            auth_input: Scalar::new(String::new()),
            auth_has_input: Scalar::new(false),
        };
        dialog.set_page(Page::Select);
        dialog.send(WizardCommand::LoadCatalog { op_id: 0 });
        dialog
    }

    pub fn result(&self) -> Option<ModelChoice> {
        self.applied.clone()
    }

    fn send(&self, command: WizardCommand) {
        if let Some(worker) = &self.worker {
            worker.send(command);
        }
    }

    fn next_op(&mut self) -> u64 {
        self.op_id = self.op_id.wrapping_add(1);
        if self.op_id == 0 {
            self.op_id = 1;
        }
        self.op_id
    }

    fn set_page(&mut self, page: Page) {
        self.page = page;
        self.page_select.set(page == Page::Select);
        self.page_variant.set(page == Page::Variant);
        self.page_provider.set(page == Page::Provider);
        self.page_method.set(page == Page::Method);
        self.page_form.set(page == Page::Form);
        self.page_key.set(page == Page::Key);
        self.page_auth.set(page == Page::Auth);
    }

    fn clear_error(&mut self) {
        self.error_text.set(String::new());
        self.has_error.set(false);
    }

    fn set_error(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.has_error.set(!message.is_empty());
        self.error_text.set(message);
    }

    fn clear_notice(&mut self) {
        self.notice_text.set(String::new());
        self.has_notice.set(false);
    }

    fn set_notice(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.has_notice.set(!message.is_empty());
        self.notice_text.set(message);
    }

    fn selected_index(selection: &[usize]) -> Option<usize> {
        selection.first().copied()
    }

    fn selected_model(&self) -> Option<&ModelOption> {
        let index = Self::selected_index(self.model_selection.get())?;
        self.models.get(index)
    }

    fn matches_current_model(&self, model: &ModelOption) -> bool {
        let current = self.current_model.trim();
        !current.is_empty()
            && (current.eq_ignore_ascii_case(&model.name)
                || current.eq_ignore_ascii_case(&model.id)
                || current.eq_ignore_ascii_case(&model.display()))
    }

    fn rebuild_model_rows(&mut self, selected: Option<usize>) {
        let rows = self
            .models
            .iter()
            .map(|model| {
                let mut label = model.display();
                if self.matches_current_model(model) {
                    label = format!("✓ {label}");
                }
                let mut provider = model.provider_name.clone();
                if model.free {
                    provider.push_str(" · Free");
                }
                vec![label, provider]
            })
            .collect::<Vec<_>>();
        self.models_empty.set(rows.is_empty());
        self.model_rows.set(rows);
        self.model_selection
            .set(selected.into_iter().collect());
    }

    fn rebuild_provider_rows(&mut self) {
        let rows = self
            .integrations
            .iter()
            .map(|integration| {
                let mut label = integration.name.clone();
                if integration.accounts > 0 {
                    label.push_str(" (connected)");
                }
                vec![label]
            })
            .collect::<Vec<_>>();
        self.provider_rows.set(rows);
        if self.integrations.is_empty() {
            self.provider_selection.set(Vec::new());
        } else {
            let current = self
                .provider_selection
                .get()
                .first()
                .copied()
                .filter(|index| *index < self.integrations.len())
                .unwrap_or(0);
            self.provider_selection.set(vec![current]);
        }
    }

    fn selected_integration(&self) -> Option<&IntegrationOption> {
        let index = Self::selected_index(self.provider_selection.get())?;
        self.integrations.get(index)
    }

    fn selected_method(&self) -> Option<&Method> {
        let index = Self::selected_index(self.method_selection.get())?;
        self.current_integration
            .as_ref()
            .and_then(|integration| integration.method_by_index(index))
    }

    fn cancel_pending_attempt(&mut self) {
        if let Some(attempt) = self.current_attempt.take() {
            self.send(WizardCommand::CancelAttempt {
                integration: attempt.integration,
                attempt: attempt.attempt,
                command: attempt.command,
            });
        }
    }

    fn model_ok(&mut self) {
        if self.busy {
            return;
        }
        self.clear_error();
        let Some(model) = self.selected_model().cloned() else {
            self.set_error("Select a model first.");
            return;
        };
        let variants = variant_choices(&model.variants);
        if variants.len() <= 1 {
            self.send_apply(model, String::new());
            return;
        }
        self.variant_model = Some(model.clone());
        self.variant_choices = variants;
        let rows = self
            .variant_choices
            .iter()
            .map(|variant| {
                vec![if variant == "default" {
                    "Default".to_string()
                } else {
                    variant.clone()
                }]
            })
            .collect::<Vec<_>>();
        self.variant_rows.set(rows);
        self.variant_selection.set(vec![0]);
        self.variant_help
            .set(format!("Choose a variant for {}.", model.display()));
        self.heading.set("Select variant".into());
        self.clear_notice();
        self.set_page(Page::Variant);
    }

    fn variant_ok(&mut self) {
        if self.busy {
            return;
        }
        self.clear_error();
        let Some(model) = self.variant_model.clone() else {
            self.set_page(Page::Select);
            return;
        };
        let index = Self::selected_index(self.variant_selection.get()).unwrap_or(0);
        let choice = self
            .variant_choices
            .get(index)
            .cloned()
            .unwrap_or_else(|| "default".into());
        let variant = if choice == "default" {
            String::new()
        } else {
            choice
        };
        self.send_apply(model, variant);
    }

    fn variant_back(&mut self) {
        self.variant_model = None;
        self.clear_error();
        self.clear_notice();
        self.set_page(Page::Select);
        self.heading.set("Select model".into());
        self.select_help
            .set("Choose a connected model, or add a new one.".into());
    }

    fn send_apply(&mut self, model: ModelOption, variant: String) {
        let op_id = self.next_op();
        self.busy = true;
        self.pending_op = PendingOp::Apply;
        self.clear_error();
        self.set_notice(format!("Switching to {}…", model.display()));
        self.send(WizardCommand::ApplyModel {
            op_id,
            session_id: self.session_id.clone(),
            provider: model.provider_id,
            id: model.id,
            name: model.name,
            provider_name: model.provider_name,
            variant,
        });
    }

    fn add_model(&mut self) {
        if self.busy {
            return;
        }
        self.clear_error();
        if !self.catalog_loaded {
            self.set_error("Models are still loading.");
            return;
        }
        if self.integrations.is_empty() {
            self.set_error("No providers are available to add.");
            return;
        }
        self.current_integration = None;
        self.current_method = None;
        self.form = None;
        self.form_answer = Map::new();
        self.clear_notice();
        self.heading.set("Add Model".into());
        self.step_help.set("Choose a provider to connect.".into());
        if self.provider_selection.get().is_empty() {
            self.provider_selection.set(vec![0]);
        }
        self.set_page(Page::Provider);
    }

    fn provider_next(&mut self) {
        if self.busy {
            return;
        }
        self.clear_error();
        let Some(mut integration) = self.selected_integration().cloned() else {
            self.set_error("Select a provider first.");
            return;
        };
        if integration.methods.is_empty()
            && integration.id == "opencode-go"
            && let Some(open_code) = self
                .integrations
                .iter()
                .find(|candidate| candidate.id == "opencode" && !candidate.methods.is_empty())
                .cloned()
        {
            integration = open_code;
        }
        if integration.methods.is_empty() {
            self.set_error("This provider has no available sign-in methods.");
            return;
        }
        self.current_integration = Some(integration.clone());
        if integration.methods.len() == 1 {
            let method = integration.methods[0].clone();
            self.begin_method(integration, method);
            return;
        }
        let rows = integration
            .methods
            .iter()
            .map(|method| vec![method_label(method)])
            .collect::<Vec<_>>();
        self.method_rows.set(rows);
        self.method_selection.set(vec![0]);
        self.step_help
            .set(format!("Choose how to sign in to {}.", integration.name));
        self.set_page(Page::Method);
    }

    fn method_next(&mut self) {
        if self.busy {
            return;
        }
        self.clear_error();
        let Some(integration) = self.current_integration.clone() else {
            self.set_page(Page::Provider);
            return;
        };
        let Some(method) = self.selected_method().cloned() else {
            self.set_error("Select a sign-in method first.");
            return;
        };
        self.begin_method(integration, method);
    }

    fn begin_method(&mut self, integration: IntegrationOption, method: Method) {
        self.current_integration = Some(integration.clone());
        self.current_method = Some(method.clone());
        self.form = None;
        self.form_answer = Map::new();
        self.clear_error();
        self.clear_notice();
        self.current_attempt = None;

        if method.kind != MethodKind::Command && !method.form.is_empty() {
            let fields = method.form.clone();
            let mut answer = Map::new();
            if let Some(index) = advance_field(&fields, 0, &mut answer) {
                self.form = Some(FormState {
                    integration,
                    method,
                    fields,
                    answer,
                    index,
                });
                self.show_form();
                return;
            }
            self.start_auth(integration, method, answer);
            return;
        }
        if method.kind == MethodKind::Key {
            self.key_help
                .set(format!("Enter the API key for {}.", integration.name));
            self.key_input.set(String::new());
            self.step_help.set("Step 2 of 2".into());
            self.set_page(Page::Key);
            return;
        }
        self.start_auth(integration, method, Map::new());
    }

    fn show_form(&mut self) {
        let Some(form) = self.form.as_ref() else {
            return;
        };
        let Some(field) = form.fields.get(form.index).cloned() else {
            return;
        };
        let title = field
            .title
            .clone()
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| field.key.clone());
        let description = field.description.clone().unwrap_or_default();
        self.form_title.set(title);
        self.form_has_description.set(!description.trim().is_empty());
        self.form_description.set(description);
        self.form_placeholder
            .set(field.placeholder.clone().unwrap_or_default());
        self.form_is_text.set(false);
        self.form_is_choice.set(false);
        self.form_show_custom.set(false);
        self.form_text.set(String::new());
        self.form_custom.set(String::new());
        self.form_choices_rows.set(Vec::new());
        self.form_choice_selection.set(Vec::new());
        self.form_choices.clear();

        let existing = form.answer.get(&field.key).cloned().or_else(|| field.default.clone());
        self.set_page(Page::Form);
        let mut choices: Vec<(String, String)> = Vec::new();
        match &field.kind {
            FieldKind::Boolean => {
                let rows = if field.default == Some(Value::Bool(false)) {
                    vec![("false", "No"), ("true", "Yes")]
                } else {
                    vec![("true", "Yes"), ("false", "No")]
                };
                choices.extend(rows.into_iter().map(|(v, l)| (v.to_string(), l.to_string())));
            }
            FieldKind::Multiselect => {
                choices.extend(
                    field
                        .options
                        .iter()
                        .map(|option| (option.value.clone(), option_label(option))),
                );
            }
            FieldKind::String if !field.options.is_empty() => {
                choices.extend(
                    field
                        .options
                        .iter()
                        .map(|option| (option.value.clone(), option_label(option))),
                );
                if field.custom {
                    choices.push(("__custom__".into(), "Custom…".into()));
                }
            }
            _ => {}
        }

        if !choices.is_empty() {
            let existing_text = existing.as_ref().map(value_string).unwrap_or_default();
            let mut selected = if existing_text.is_empty() {
                None
            } else {
                choices
                    .iter()
                    .position(|(value, _)| *value == existing_text)
            };
            if selected.is_none()
                && field.custom
                && !existing_text.is_empty()
                && matches!(field.kind, FieldKind::String)
                && let Some(index) = choices.iter().position(|(value, _)| value == "__custom__")
            {
                selected = Some(index);
                self.form_custom.set(existing_text.clone());
            }
            if selected.is_none() && existing.is_none() && choices.len() == 1 {
                selected = Some(0);
            }
            self.form_show_custom
                .set(field.custom && matches!(field.kind, FieldKind::String));
            let rows = choices
                .iter()
                .map(|(_, label)| vec![label.clone()])
                .collect::<Vec<_>>();
            self.form_choices_rows.set(rows);
            self.form_choice_selection
                .set(selected.into_iter().collect());
            self.form_choices = choices;
            self.form_is_choice.set(true);
        } else {
            self.form_is_text.set(true);
            match &field.kind {
                FieldKind::External { url } => {
                    self.form_text.set(url.clone());
                }
                _ => {
                    self.form_text
                        .set(existing.as_ref().map(value_string).unwrap_or_default());
                }
            }
        }
        self.clear_notice();
    }

    fn form_next(&mut self) {
        if self.busy {
            return;
        }
        self.clear_error();
        let Some(form) = self.form.as_ref() else {
            return;
        };
        let field = match form.fields.get(form.index) {
            Some(field) => field.clone(),
            None => return,
        };
        let text_value = self.form_text.get().clone();
        let custom_value = self.form_custom.get().clone();
        let selected_index = Self::selected_index(self.form_choice_selection.get());
        let choices = self.form_choices.clone();

        if let FieldKind::External { url } = &field.kind
            && !url.is_empty()
        {
            open_auth_url(url);
        }
        let value = match parse_form_value(
            &field,
            &text_value,
            &custom_value,
            selected_index,
            &choices,
        ) {
            Ok(value) => value,
            Err(message) => {
                self.set_error(message);
                return;
            }
        };
        let Some(mut form) = self.form.take() else {
            return;
        };
        if let Some(value) = value {
            form.answer.insert(field.key.clone(), value);
        }
        let start = form.index + 1;
        if let Some(next) = advance_field(&form.fields, start, &mut form.answer) {
            form.index = next;
            self.form = Some(form);
            self.show_form();
            return;
        }
        let integration = form.integration.clone();
        let method = form.method.clone();
        let answer = form.answer.clone();
        self.form_answer = answer.clone();
        form.index = form.fields.len();
        self.form = Some(form);
        self.start_auth(integration, method, answer);
    }

    fn form_previous(&mut self) {
        self.clear_error();
        self.clear_notice();
        let Some(form) = self.form.as_mut() else {
            self.back_to_method_choice();
            return;
        };
        if let Some(previous) = previous_field(&form.fields, form.index, &form.answer) {
            form.index = previous;
            self.show_form();
            return;
        }
        self.back_to_method_choice();
    }

    fn back_to_method_choice(&mut self) {
        self.form = None;
        if let Some(integration) = self.current_integration.clone()
            && integration.methods.len() > 1
        {
            self.step_help
                .set(format!("Choose how to sign in to {}.", integration.name));
            self.set_page(Page::Method);
            return;
        }
        self.heading.set("Add Model".into());
        self.step_help.set("Choose a provider to connect.".into());
        self.set_page(Page::Provider);
    }

    fn key_next(&mut self) {
        if self.busy {
            return;
        }
        self.clear_error();
        let key = self.key_input.get().trim().to_string();
        if key.is_empty() {
            self.set_error("Enter an API key.");
            return;
        }
        let Some(integration) = self.current_integration.clone() else {
            self.set_error("No provider is selected.");
            return;
        };
        let answer = (!self.form_answer.is_empty())
            .then(|| Value::Object(self.form_answer.clone()));
        let op_id = self.next_op();
        self.busy = true;
        self.pending_op = PendingOp::ConnectKey;
        self.set_notice("Connecting…");
        self.send(WizardCommand::ConnectKey {
            op_id,
            integration: integration.id,
            key,
            answer,
        });
    }

    fn start_auth(
        &mut self,
        integration: IntegrationOption,
        method: Method,
        answer: Map<String, Value>,
    ) {
        self.current_integration = Some(integration.clone());
        self.current_method = Some(method.clone());
        self.form_answer = answer.clone();
        let answer_value = (!answer.is_empty()).then_some(Value::Object(answer));
        let method_id = method.id.clone().unwrap_or_default();
        self.clear_error();
        self.clear_notice();
        self.current_attempt = None;
        self.auth_url.set(String::new());
        self.auth_has_url.set(false);
        self.auth_input.set(String::new());
        self.auth_has_input.set(false);
        self.auth_output.set(String::new());
        self.auth_has_output.set(false);

        match method.kind {
            MethodKind::Key => {
                self.key_help
                    .set(format!("Enter the API key for {}.", integration.name));
                self.key_input.set(String::new());
                self.set_page(Page::Key);
            }
            MethodKind::Env => {
                self.set_error("This provider only accepts environment variables.");
                self.set_page(Page::Auth);
                self.auth_title.set(integration.name);
                self.auth_message
                    .set("Set the provider's environment variable and restart OpenCode.".into());
            }
            MethodKind::Oauth => {
                let op_id = self.next_op();
                self.busy = true;
                self.pending_op = PendingOp::StartAuth;
                self.auth_title
                    .set(format!("Sign in to {}", integration.name));
                self.auth_message.set("Starting sign-in…".into());
                self.set_page(Page::Auth);
                self.send(WizardCommand::StartOAuth {
                    op_id,
                    integration: integration.id,
                    method_id,
                    answer: answer_value,
                });
            }
            MethodKind::Command => {
                let op_id = self.next_op();
                self.busy = true;
                self.pending_op = PendingOp::StartAuth;
                self.auth_title
                    .set(format!("Sign in to {}", integration.name));
                self.auth_message
                    .set("Starting sign-in command…".into());
                self.set_page(Page::Auth);
                self.send(WizardCommand::StartCommand {
                    op_id,
                    integration: integration.id,
                    method_id,
                });
            }
            MethodKind::External => {
                let op_id = self.next_op();
                self.busy = true;
                self.pending_op = PendingOp::StartAuth;
                self.auth_title
                    .set(format!("Connect {}", integration.name));
                self.auth_message.set("Saving sign-in…".into());
                self.set_page(Page::Auth);
                self.send(WizardCommand::ConnectExternal {
                    op_id,
                    integration: integration.id,
                    method_id,
                    answer: answer_value,
                });
            }
        }
    }

    fn auth_next(&mut self) {
        if self.busy || !self.auth_has_input.get() {
            return;
        }
        self.clear_error();
        let value = self.auth_input.get().trim().to_string();
        if value.is_empty() {
            self.set_error("Enter the code or redirect URL.");
            return;
        }
        let Some(attempt) = self.current_attempt.clone() else {
            self.set_error("No sign-in is in progress.");
            return;
        };
        let op_id = self.op_id;
        self.busy = true;
        self.pending_op = PendingOp::CompleteAuth;
        self.set_notice("Completing sign-in…");
        self.send(WizardCommand::CompleteOAuth {
            op_id,
            integration: attempt.integration,
            attempt: attempt.attempt,
            value,
        });
    }

    fn open_auth_url(&mut self) {
        let url = self.auth_url.get().clone();
        open_auth_url(&url);
    }

    fn wizard_next(&mut self) {
        match self.page {
            Page::Provider => self.provider_next(),
            Page::Method => self.method_next(),
            Page::Form => self.form_next(),
            Page::Key => self.key_next(),
            Page::Auth => self.auth_next(),
            Page::Select | Page::Variant => {}
        }
    }

    fn wizard_previous(&mut self) {
        if self.busy {
            return;
        }
        self.clear_error();
        self.clear_notice();
        match self.page {
            Page::Provider => {
                self.current_integration = None;
                self.current_method = None;
                self.form = None;
                self.form_answer = Map::new();
                self.heading.set("Select model".into());
                self.select_help
                    .set("Choose a connected model, or add a new one.".into());
                self.set_page(Page::Select);
            }
            Page::Method => {
                self.current_method = None;
                self.heading.set("Add Model".into());
                self.step_help.set("Choose a provider to connect.".into());
                self.set_page(Page::Provider);
            }
            Page::Form => self.form_previous(),
            Page::Key => self.key_previous(),
            Page::Auth => self.auth_previous(),
            Page::Select | Page::Variant => {}
        }
    }

    fn key_previous(&mut self) {
        let Some(integration) = self.current_integration.clone() else {
            self.back_to_method_choice();
            return;
        };
        let Some(method) = self.current_method.clone() else {
            self.back_to_method_choice();
            return;
        };
        if method.form.is_empty() {
            self.back_to_method_choice();
            return;
        }
        let mut form = FormState {
            integration,
            method: method.clone(),
            fields: method.form.clone(),
            answer: self.form_answer.clone(),
            index: method.form.len(),
        };
        if let Some(previous) = previous_field(&form.fields, form.index, &form.answer) {
            form.index = previous;
            self.form = Some(form);
            self.show_form();
            return;
        }
        self.form = None;
        self.back_to_method_choice();
    }

    fn auth_previous(&mut self) {
        self.cancel_pending_attempt();
        self.auth_url.set(String::new());
        self.auth_has_url.set(false);
        self.auth_input.set(String::new());
        self.auth_has_input.set(false);
        self.auth_output.set(String::new());
        self.auth_has_output.set(false);
        self.busy = false;
        self.clear_notice();
        self.back_to_method_choice();
    }

    fn cancel(&mut self) {
        self.cancel_pending_attempt();
        if rsfusion::ports::try_with_services(|_| ()).is_some() {
            dialog_cancel();
        }
    }

    fn accept(&mut self) {
        if rsfusion::ports::try_with_services(|_| ()).is_some() {
            dialog_accept();
        }
    }

    fn on_wizard_event(&mut self, event: WizardEvent) {
        match event {
            WizardEvent::Catalog {
                op_id,
                models,
                integrations,
                connected,
            } => {
                if op_id != 0 && op_id != self.op_id {
                    return;
                }
                let old_keys: HashSet<(String, String)> = self
                    .models
                    .iter()
                    .map(|model| (model.provider_id.clone(), model.id.clone()))
                    .collect();
                self.models = models;
                self.integrations = integrations;
                self.catalog_loaded = true;
                self.busy = false;
                self.current_attempt = None;
                self.clear_error();
                self.clear_notice();
                self.rebuild_provider_rows();
                let mut selected = None;
                if let Some(connected) = &connected {
                    selected = self
                        .models
                        .iter()
                        .position(|model| {
                            !old_keys.contains(&(model.provider_id.clone(), model.id.clone()))
                        })
                        .or_else(|| {
                            self.models
                                .iter()
                                .position(|model| model.provider_id == *connected)
                        });
                }
                if selected.is_none() {
                    selected = self
                        .models
                        .iter()
                        .position(|model| self.matches_current_model(model));
                }
                if selected.is_none() && !self.models.is_empty() {
                    selected = Some(0);
                }
                self.rebuild_model_rows(selected);
                if let Some(connected) = connected {
                    let provider_name = self
                        .models
                        .iter()
                        .find(|model| model.provider_id == connected)
                        .map(|model| model.provider_name.clone())
                        .or_else(|| {
                            self.integrations
                                .iter()
                                .find(|integration| integration.id == connected)
                                .map(|integration| integration.name.clone())
                        })
                        .unwrap_or_else(|| connected.clone());
                    self.heading.set("Select model".into());
                    self.select_help
                        .set(format!("Connected {provider_name}. Choose a model."));
                    self.variant_model = None;
                    self.set_page(Page::Select);
                } else {
                    self.select_help
                        .set("Choose a connected model, or add a new one.".into());
                    if self.page == Page::Select {
                        self.heading.set("Select model".into());
                    }
                }
            }
            WizardEvent::CatalogFailed { op_id, message } => {
                if op_id != 0 && op_id != self.op_id {
                    return;
                }
                self.busy = false;
                self.clear_notice();
                self.set_error(message);
            }
            WizardEvent::OauthStarted { op_id, auth } => {
                if op_id != self.op_id {
                    return;
                }
                let integration_id = self
                    .current_integration
                    .as_ref()
                    .map(|integration| integration.id.clone())
                    .unwrap_or_default();
                let integration_name = self
                    .current_integration
                    .as_ref()
                    .map(|integration| integration.name.clone())
                    .unwrap_or_else(|| integration_id.clone());
                self.busy = false;
                self.pending_op = PendingOp::StartAuth;
                self.current_attempt = Some(AttemptInfo {
                    integration: integration_id,
                    attempt: auth.attempt.clone(),
                    command: false,
                });
                self.auth_title
                    .set(format!("Sign in to {integration_name}"));
                let mut message = if auth.instructions.trim().is_empty() {
                    "Complete sign-in in your browser, then return here.".to_string()
                } else {
                    auth.instructions.clone()
                };
                if let Some(notice) = auth.notice.as_deref().filter(|n| !n.trim().is_empty()) {
                    message.push('\n');
                    message.push_str(notice);
                }
                self.auth_message.set(message);
                self.auth_url.set(auth.url.clone());
                self.auth_has_url.set(!auth.url.trim().is_empty());
                self.auth_has_input.set(auth.code || auth.paste);
                self.auth_input.set(String::new());
                self.auth_output.set(String::new());
                self.auth_has_output.set(false);
                self.set_page(Page::Auth);
                if !auth.url.trim().is_empty() {
                    open_auth_url(&auth.url);
                }
            }
            WizardEvent::CommandStarted {
                op_id,
                integration,
                attempt,
            } => {
                if op_id != self.op_id {
                    return;
                }
                self.busy = false;
                self.pending_op = PendingOp::StartAuth;
                self.current_attempt = Some(AttemptInfo {
                    integration,
                    attempt,
                    command: true,
                });
                let integration_name = self
                    .current_integration
                    .as_ref()
                    .map(|integration| integration.name.clone())
                    .unwrap_or_else(|| "provider".into());
                self.auth_title
                    .set(format!("Sign in to {integration_name}"));
                self.auth_message
                    .set("Waiting for the sign-in command to finish…".into());
                self.auth_url.set(String::new());
                self.auth_has_url.set(false);
                self.auth_has_input.set(false);
                self.auth_output.set(String::new());
                self.auth_has_output.set(false);
                self.set_page(Page::Auth);
            }
            WizardEvent::AuthProgress { op_id, message } => {
                if op_id != self.op_id {
                    return;
                }
                if !message.trim().is_empty() {
                    self.auth_message.set(message);
                }
            }
            WizardEvent::CommandProgress { op_id, output } => {
                if op_id != self.op_id {
                    return;
                }
                self.auth_output.set(output.clone());
                self.auth_has_output.set(!output.trim().is_empty());
            }
            WizardEvent::AuthFailed { op_id, message } => {
                if op_id != self.op_id {
                    return;
                }
                self.busy = false;
                self.pending_op = PendingOp::None;
                self.current_attempt = None;
                self.clear_notice();
                self.set_error(message);
            }
            WizardEvent::Applied { op_id, model } => {
                if op_id != self.op_id {
                    return;
                }
                self.busy = false;
                self.pending_op = PendingOp::None;
                self.clear_notice();
                self.applied = Some(model);
                self.accept();
            }
            WizardEvent::ApplyFailed { op_id, message } => {
                if op_id != self.op_id {
                    return;
                }
                self.busy = false;
                self.pending_op = PendingOp::None;
                self.clear_notice();
                self.set_error(message);
            }
        }
    }
}

fn open_auth_url(url: &str) {
    let url = url.trim();
    if url.is_empty() {
        return;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return;
    }
    rsfusion::open_url(url);
}

fn variant_choices(variants: &[String]) -> Vec<String> {
    if variants.is_empty() {
        return Vec::new();
    }
    let mut out = vec!["default".to_string()];
    for variant in variants {
        let trimmed = variant.trim();
        if !trimmed.is_empty() && trimmed != "default" && !out.iter().any(|v| v == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn option_label(option: &opencode_kit::integration::FieldOption) -> String {
    let label = if option.label.trim().is_empty() {
        option.value.clone()
    } else {
        option.label.clone()
    };
    match option.description.as_deref().filter(|d| !d.trim().is_empty()) {
        Some(description) => format!("{label} — {description}"),
        None => label,
    }
}

fn value_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .first()
            .map(value_string)
            .unwrap_or_default(),
        other => other.to_string(),
    }
}

fn field_active(field: &Field, answer: &Map<String, Value>) -> bool {
    if matches!(field.kind, FieldKind::External { .. }) {
        return true;
    }
    field.when.iter().all(|when| {
        let Some(value) = answer.get(&when.key) else {
            return false;
        };
        let hit = match value {
            Value::Array(items) => {
                let wanted = value_string(&when.value);
                items.iter().any(|item| item.as_str() == Some(wanted.as_str()))
            }
            value => *value == when.value,
        };
        if when.equal { hit } else { !hit }
    })
}

fn advance_field(
    fields: &[Field],
    start: usize,
    answer: &mut Map<String, Value>,
) -> Option<usize> {
    let mut index = start;
    while index < fields.len() {
        let field = &fields[index];
        if !field_active(field, answer) {
            index += 1;
            continue;
        }
        if !matches!(field.kind, FieldKind::External { .. }) && field.hidden {
            if let Some(default) = &field.default {
                answer.insert(field.key.clone(), default.clone());
            }
            index += 1;
            continue;
        }
        return Some(index);
    }
    None
}

fn previous_field(
    fields: &[Field],
    before: usize,
    answer: &Map<String, Value>,
) -> Option<usize> {
    for index in (0..before.min(fields.len())).rev() {
        let field = &fields[index];
        if matches!(field.kind, FieldKind::External { .. }) {
            return Some(index);
        }
        if !field.hidden && field_active(field, answer) {
            return Some(index);
        }
    }
    None
}

fn parse_form_value(
    field: &Field,
    text_value: &str,
    custom_value: &str,
    selected_index: Option<usize>,
    choices: &[(String, String)],
) -> Result<Option<Value>, String> {
    let selected = || {
        selected_index
            .and_then(|index| choices.get(index))
            .map(|(value, _)| value.clone())
    };
    match &field.kind {
        FieldKind::External { .. } => Ok(Some(Value::Bool(true))),
        FieldKind::Boolean => match selected() {
            Some(value) => Ok(Some(Value::Bool(value == "true"))),
            None if field.required => Err("Select an option.".into()),
            None => Ok(None),
        },
        FieldKind::Multiselect => match selected() {
            Some(value) if value == "__custom__" => {
                let custom = custom_value.trim();
                if custom.is_empty() && field.required {
                    Err("Enter a value.".into())
                } else if custom.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(Value::Array(vec![Value::String(custom.to_string())])))
                }
            }
            Some(value) => {
                if field.min_items.unwrap_or(0) > 1 {
                    return Err("Selecting multiple options is not supported here.".into());
                }
                Ok(Some(Value::Array(vec![Value::String(value)])))
            }
            None if field.required => Err("Select an option.".into()),
            None => Ok(None),
        },
        FieldKind::String if !field.options.is_empty() => match selected() {
            Some(value) if value == "__custom__" => {
                let custom = custom_value.trim();
                if custom.is_empty() && field.required {
                    Err("Enter a value.".into())
                } else if custom.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(Value::String(custom.to_string())))
                }
            }
            Some(value) => Ok(Some(Value::String(value))),
            None if field.required => Err("Select an option.".into()),
            None => Ok(None),
        },
        FieldKind::String => {
            let trimmed = text_value.trim();
            if trimmed.is_empty() {
                if field.required {
                    Err("This field is required.".into())
                } else {
                    Ok(None)
                }
            } else {
                Ok(Some(Value::String(trimmed.to_string())))
            }
        }
        FieldKind::Number | FieldKind::Integer => {
            let trimmed = text_value.trim();
            if trimmed.is_empty() {
                if field.required {
                    return Err("This field is required.".into());
                }
                return Ok(None);
            }
            match trimmed.parse::<f64>() {
                Ok(number)
                    if number.is_finite()
                        && (field.kind != FieldKind::Integer || number.fract() == 0.0) =>
                {
                    if field.kind == FieldKind::Integer {
                        if let Ok(integer) = trimmed.parse::<i64>() {
                            Ok(Some(Value::Number(integer.into())))
                        } else {
                            Err("Enter a valid number.".into())
                        }
                    } else {
                        Ok(serde_json::Number::from_f64(number).map(Value::Number))
                    }
                }
                _ => Err("Enter a valid number.".into()),
            }
        }
    }
}

fn method_label(method: &Method) -> String {
    let title = method.title();
    if !title.trim().is_empty() {
        return title;
    }
    match method.kind {
        MethodKind::Key => "API key".into(),
        MethodKind::Oauth => "Sign in with browser".into(),
        MethodKind::Command => "Sign in with command".into(),
        MethodKind::External => "External login".into(),
        MethodKind::Env => "Environment variable".into(),
    }
}

fn model_sort_key(model: &ModelOption) -> (usize, String, String, String) {
    (
        provider_rank(&model.provider_id),
        model.provider_name.to_lowercase(),
        model.name.to_lowercase(),
        model.id.to_lowercase(),
    )
}

fn integration_sort_key(integration: &IntegrationOption) -> (usize, String, String) {
    (
        provider_rank(&integration.id),
        integration.name.to_lowercase(),
        integration.id.to_lowercase(),
    )
}

fn demo_models(connected: &HashSet<String>) -> Vec<ModelOption> {
    let mut models = Vec::new();
    for integration in connected {
        match integration.as_str() {
            "opencode-go" => {
                models.push(ModelOption {
                    provider_id: "opencode-go".into(),
                    provider_name: "OpenCode Go".into(),
                    id: "kimi-k2.5".into(),
                    name: "Kimi K2.5".into(),
                    variants: vec!["high".into()],
                    free: false,
                });
                models.push(ModelOption {
                    provider_id: "opencode-go".into(),
                    provider_name: "OpenCode Go".into(),
                    id: "glm-5.3".into(),
                    name: "GLM-5.3".into(),
                    variants: Vec::new(),
                    free: false,
                });
            }
            "opencode" => {
                models.push(ModelOption {
                    provider_id: "opencode".into(),
                    provider_name: "OpenCode".into(),
                    id: "claude-sonnet-4-5".into(),
                    name: "Claude Sonnet 4.5".into(),
                    variants: vec!["high".into(), "low".into()],
                    free: false,
                });
                models.push(ModelOption {
                    provider_id: "opencode".into(),
                    provider_name: "OpenCode".into(),
                    id: "gpt-5-mini".into(),
                    name: "GPT-5 Mini".into(),
                    variants: Vec::new(),
                    free: true,
                });
            }
            "openai" => models.push(ModelOption {
                provider_id: "openai".into(),
                provider_name: "OpenAI".into(),
                id: "gpt-5".into(),
                name: "GPT-5".into(),
                variants: Vec::new(),
                free: false,
            }),
            "anthropic" => models.push(ModelOption {
                provider_id: "anthropic".into(),
                provider_name: "Anthropic".into(),
                id: "claude-opus-4-5".into(),
                name: "Claude Opus 4.5".into(),
                variants: Vec::new(),
                free: false,
            }),
            other => models.push(ModelOption {
                provider_id: other.to_string(),
                provider_name: other.to_string(),
                id: "default".into(),
                name: format!("{other} model"),
                variants: Vec::new(),
                free: false,
            }),
        }
    }
    models.sort_by_key(model_sort_key);
    models
}

fn demo_integrations(connected: &HashSet<String>) -> Vec<IntegrationOption> {
    let key_method = |id: &str, label: &str| Method {
        kind: MethodKind::Key,
        id: Some(id.into()),
        label: Some(label.into()),
        form: Vec::new(),
    };
    let mut integrations = vec![
        IntegrationOption {
            id: "opencode-go".into(),
            name: "OpenCode Go".into(),
            methods: vec![key_method("key", "API key")],
            accounts: usize::from(connected.contains("opencode-go")),
        },
        IntegrationOption {
            id: "opencode".into(),
            name: "OpenCode".into(),
            methods: vec![key_method("key", "API key")],
            accounts: usize::from(connected.contains("opencode")),
        },
        IntegrationOption {
            id: "openai".into(),
            name: "OpenAI".into(),
            methods: vec![key_method("key", "API key")],
            accounts: usize::from(connected.contains("openai")),
        },
        IntegrationOption {
            id: "anthropic".into(),
            name: "Anthropic".into(),
            methods: vec![key_method("key", "API key")],
            accounts: usize::from(connected.contains("anthropic")),
        },
    ];
    integrations.sort_by_key(integration_sort_key);
    integrations
}

fn is_free_model(value: &Value, provider: &str) -> bool {
    if provider != "opencode" {
        return false;
    }
    let Some(costs) = value["cost"].as_array() else {
        return true;
    };
    costs
        .iter()
        .find(|cost| cost.get("tier").is_none())
        .or_else(|| costs.first())
        .is_none_or(|cost| cost["input"].as_f64() == Some(0.0))
}

fn parse_catalog(
    providers_value: &Value,
    models_value: &Value,
    integrations: Vec<Integration>,
) -> (Vec<ModelOption>, Vec<IntegrationOption>) {
    let provider_items = providers_value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| providers_value.as_array());
    let mut provider_names: HashMap<String, String> = HashMap::new();
    for provider in provider_items.into_iter().flatten() {
        let Some(id) = provider["id"].as_str() else {
            continue;
        };
        if id.is_empty() {
            continue;
        }
        let name = provider["name"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(id);
        provider_names.insert(id.to_string(), name.to_string());
    }
    let model_items = models_value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| models_value.as_array());
    let mut models = Vec::new();
    for value in model_items.into_iter().flatten() {
        if !value["enabled"].as_bool().unwrap_or(true)
            || value["status"].as_str() == Some("deprecated")
        {
            continue;
        }
        let Some(id) = value["id"].as_str().filter(|id| !id.is_empty()) else {
            continue;
        };
        let Some(provider_id) = value["providerID"]
            .as_str()
            .filter(|provider| !provider.is_empty())
        else {
            continue;
        };
        let raw_name = value["name"].as_str().unwrap_or(id);
        let name = raw_name.replace("(latest)", "");
        let name = name.trim();
        let name = if name.is_empty() { id } else { name };
        let variants = value["variants"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|variant| variant["id"].as_str().or_else(|| variant.as_str()))
            .filter(|variant| !variant.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>();
        models.push(ModelOption {
            provider_id: provider_id.to_string(),
            provider_name: provider_names
                .get(provider_id)
                .cloned()
                .unwrap_or_else(|| provider_id.to_string()),
            id: id.to_string(),
            name: name.to_string(),
            variants,
            free: is_free_model(value, provider_id),
        });
    }
    models.sort_by_key(model_sort_key);

    let mut integration_options = integrations
        .into_iter()
        .filter(|integration| integration.source.as_deref() != Some("mcp"))
        .filter_map(|integration| {
            let methods = integration.connect_methods();
            if methods.is_empty() && integration.id != "opencode-go" {
                return None;
            }
            let accounts = integration.accounts().len();
            Some(IntegrationOption {
                id: integration.id.clone(),
                name: if integration.name.trim().is_empty() {
                    integration.id
                } else {
                    integration.name.clone()
                },
                methods,
                accounts,
            })
        })
        .collect::<Vec<_>>();
    integration_options.sort_by_key(integration_sort_key);
    (models, integration_options)
}

fn wire_error_text(err: opencode_kit::wire_error::WireError) -> String {
    if let Some(message) = err.message() {
        message.to_owned()
    } else {
        err.to_string()
    }
}

fn fetch_catalog(
    server: Option<&Server>,
    directory: Option<&str>,
) -> Result<(Vec<ModelOption>, Vec<IntegrationOption>), String> {
    let Some(server) = server else {
        return Err("Not connected to an OpenCode server.".into());
    };
    let providers_path = with_location_query("/api/provider", directory);
    let providers = server
        .get(&providers_path)
        .map_err(wire_error_text)?;
    let models_path = with_location_query("/api/model", directory);
    let models = server.get(&models_path).map_err(wire_error_text)?;
    let integrations = server.integrations(directory).unwrap_or_default();
    Ok(parse_catalog(&providers, &models, integrations))
}

fn send_event(
    tx: &rsfusion::mpsc::Sender<WizardEvent>,
    cancel: &AtomicBool,
    event: WizardEvent,
) -> bool {
    if cancel.load(Ordering::SeqCst) {
        return false;
    }
    tx.send(event).is_ok()
}

fn emit_catalog(
    server: Option<&Server>,
    directory: Option<&str>,
    demo_connected: &HashSet<String>,
    tx: &rsfusion::mpsc::Sender<WizardEvent>,
    cancel: &AtomicBool,
    op_id: u64,
    connected: Option<String>,
) -> bool {
    if server.is_none() {
        let models = demo_models(demo_connected);
        let integrations = demo_integrations(demo_connected);
        return send_event(
            tx,
            cancel,
            WizardEvent::Catalog {
                op_id,
                models,
                integrations,
                connected,
            },
        );
    }
    match fetch_catalog(server, directory) {
        Ok((models, integrations)) => send_event(
            tx,
            cancel,
            WizardEvent::Catalog {
                op_id,
                models,
                integrations,
                connected,
            },
        ),
        Err(message) => send_event(tx, cancel, WizardEvent::CatalogFailed { op_id, message }),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PollKind {
    OAuth,
    Command,
}

struct PendingPoll {
    op_id: u64,
    integration: String,
    attempt: String,
    kind: PollKind,
    next_at: Instant,
    last_message: Option<String>,
}

fn poll_attempt(
    server: Option<&Server>,
    directory: Option<&str>,
    demo_connected: &HashSet<String>,
    poll: PendingPoll,
    tx: &rsfusion::mpsc::Sender<WizardEvent>,
    cancel: &AtomicBool,
) -> Option<PendingPoll> {
    let Some(server) = server else {
        let _ = send_event(
            tx,
            cancel,
            WizardEvent::AuthFailed {
                op_id: poll.op_id,
                message: "Not connected to an OpenCode server.".into(),
            },
        );
        return None;
    };
    let status = match poll.kind {
        PollKind::OAuth => server.oauth_status(&poll.integration, &poll.attempt, directory),
        PollKind::Command => server.command_status(&poll.integration, &poll.attempt, directory),
    };
    match status {
        Ok(AttemptStatus::Pending(message)) => {
            if message != poll.last_message.clone().unwrap_or_default() {
                let event = match poll.kind {
                    PollKind::OAuth => WizardEvent::AuthProgress {
                        op_id: poll.op_id,
                        message: message.clone(),
                    },
                    PollKind::Command => WizardEvent::CommandProgress {
                        op_id: poll.op_id,
                        output: message.clone(),
                    },
                };
                if !send_event(tx, cancel, event) {
                    return None;
                }
            }
            Some(PendingPoll {
                next_at: Instant::now() + AUTH_POLL_INTERVAL,
                last_message: Some(message),
                ..poll
            })
        }
        Ok(AttemptStatus::Complete) => {
            let _ = emit_catalog(
                Some(server),
                directory,
                demo_connected,
                tx,
                cancel,
                poll.op_id,
                Some(poll.integration),
            );
            None
        }
        Ok(AttemptStatus::Failed(message)) => {
            let message = if message.trim().is_empty() {
                "Sign-in failed.".to_string()
            } else {
                message
            };
            let _ = send_event(
                tx,
                cancel,
                WizardEvent::AuthFailed {
                    op_id: poll.op_id,
                    message,
                },
            );
            None
        }
        Ok(AttemptStatus::Expired) => {
            let _ = send_event(
                tx,
                cancel,
                WizardEvent::AuthFailed {
                    op_id: poll.op_id,
                    message: "Sign-in expired.".into(),
                },
            );
            None
        }
        Err(message) => {
            let _ = send_event(
                tx,
                cancel,
                WizardEvent::AuthFailed {
                    op_id: poll.op_id,
                    message,
                },
            );
            None
        }
    }
}

fn run_worker(
    mode: SourceMode,
    directory: Option<String>,
    cmd_rx: std::sync::mpsc::Receiver<WizardCommand>,
    tx: rsfusion::mpsc::Sender<WizardEvent>,
    cancel: Arc<AtomicBool>,
) {
    let demo = matches!(mode, SourceMode::Demo);
    let server = match mode {
        SourceMode::Demo => None,
        SourceMode::Live { base } | SourceMode::LiveLocal { base } => Some(Server::new(&base)),
    };
    let mut demo_connected: HashSet<String> = HashSet::from(["opencode".to_string()]);
    let mut pending_poll: Option<PendingPoll> = None;

    loop {
        if cancel.load(Ordering::SeqCst) {
            return;
        }
        let now = Instant::now();
        if pending_poll
            .as_ref()
            .is_some_and(|poll| now >= poll.next_at)
        {
            let poll = pending_poll.take().expect("due poll");
            pending_poll = poll_attempt(
                server.as_ref(),
                directory.as_deref(),
                &demo_connected,
                poll,
                &tx,
                &cancel,
            );
        }

        let wait = pending_poll
            .as_ref()
            .map(|poll| {
                poll.next_at
                    .saturating_duration_since(Instant::now())
                    .min(WORKER_IDLE_TICK)
            })
            .unwrap_or(WORKER_IDLE_TICK)
            .max(Duration::from_millis(5));

        let command = match cmd_rx.recv_timeout(wait) {
            Ok(command) => command,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        };
        match command {
            WizardCommand::LoadCatalog { op_id } => {
                let _ = emit_catalog(
                    server.as_ref(),
                    directory.as_deref(),
                    &demo_connected,
                    &tx,
                    &cancel,
                    op_id,
                    None,
                );
            }
            WizardCommand::ConnectKey {
                op_id,
                integration,
                key,
                answer,
            } => {
                if demo {
                    if integration.trim().is_empty() || key.trim().is_empty() {
                        let _ = send_event(
                            &tx,
                            &cancel,
                            WizardEvent::AuthFailed {
                                op_id,
                                message: "Enter an API key.".into(),
                            },
                        );
                    } else {
                        demo_connected.insert(integration.clone());
                        let _ = emit_catalog(
                            None,
                            directory.as_deref(),
                            &demo_connected,
                            &tx,
                            &cancel,
                            op_id,
                            Some(integration),
                        );
                    }
                    continue;
                }
                let result = server
                    .as_ref()
                    .ok_or_else(|| "Not connected to an OpenCode server.".to_string())
                    .and_then(|server| {
                        server.connect_key(&integration, directory.as_deref(), &key, answer.as_ref())
                    });
                match result {
                    Ok(()) => {
                        let _ = emit_catalog(
                            server.as_ref(),
                            directory.as_deref(),
                            &demo_connected,
                            &tx,
                            &cancel,
                            op_id,
                            Some(integration),
                        );
                    }
                    Err(message) => {
                        let _ = send_event(&tx, &cancel, WizardEvent::AuthFailed { op_id, message });
                    }
                }
            }
            WizardCommand::StartOAuth {
                op_id,
                integration,
                method_id,
                answer,
            } => {
                if demo {
                    let _ = send_event(
                        &tx,
                        &cancel,
                        WizardEvent::AuthFailed {
                            op_id,
                            message: "OAuth sign-in is not available in demo mode.".into(),
                        },
                    );
                    continue;
                }
                let Some(srv) = server.as_ref() else {
                    let _ = send_event(
                        &tx,
                        &cancel,
                        WizardEvent::AuthFailed {
                            op_id,
                            message: "Not connected to an OpenCode server.".into(),
                        },
                    );
                    continue;
                };
                match srv.oauth_connect(&integration, directory.as_deref(), &method_id, answer.as_ref()) {
                    Ok(auth) => {
                        let code_or_paste = auth.code || auth.paste;
                        let info = AuthInfo::from(auth);
                        let attempt = info.attempt.clone();
                        let _ = send_event(
                            &tx,
                            &cancel,
                            WizardEvent::OauthStarted {
                                op_id,
                                auth: info,
                            },
                        );
                        if !code_or_paste && !attempt.is_empty() {
                            pending_poll = Some(PendingPoll {
                                op_id,
                                integration,
                                attempt,
                                kind: PollKind::OAuth,
                                next_at: Instant::now(),
                                last_message: None,
                            });
                        }
                    }
                    Err(message) => {
                        let _ = send_event(&tx, &cancel, WizardEvent::AuthFailed { op_id, message });
                    }
                }
            }
            WizardCommand::CompleteOAuth {
                op_id,
                integration,
                attempt,
                value,
            } => {
                if demo {
                    let _ = send_event(
                        &tx,
                        &cancel,
                        WizardEvent::AuthFailed {
                            op_id,
                            message: "OAuth sign-in is not available in demo mode.".into(),
                        },
                    );
                    continue;
                }
                let Some(srv) = server.as_ref() else {
                    let _ = send_event(
                        &tx,
                        &cancel,
                        WizardEvent::AuthFailed {
                            op_id,
                            message: "Not connected to an OpenCode server.".into(),
                        },
                    );
                    continue;
                };
                if pending_poll
                    .as_ref()
                    .is_some_and(|poll| poll.attempt == attempt)
                {
                    pending_poll = None;
                }
                match srv.oauth_complete(&integration, &attempt, directory.as_deref(), &value) {
                    Ok(()) => {
                        let _ = emit_catalog(
                            server.as_ref(),
                            directory.as_deref(),
                            &demo_connected,
                            &tx,
                            &cancel,
                            op_id,
                            Some(integration),
                        );
                    }
                    Err(message) => {
                        let _ = send_event(&tx, &cancel, WizardEvent::AuthFailed { op_id, message });
                    }
                }
            }
            WizardCommand::StartCommand {
                op_id,
                integration,
                method_id,
            } => {
                if demo {
                    let _ = send_event(
                        &tx,
                        &cancel,
                        WizardEvent::AuthFailed {
                            op_id,
                            message: "Command sign-in is not available in demo mode.".into(),
                        },
                    );
                    continue;
                }
                let Some(srv) = server.as_ref() else {
                    let _ = send_event(
                        &tx,
                        &cancel,
                        WizardEvent::AuthFailed {
                            op_id,
                            message: "Not connected to an OpenCode server.".into(),
                        },
                    );
                    continue;
                };
                match srv.command_connect(&integration, directory.as_deref(), &method_id) {
                    Ok(attempt) => {
                        let _ = send_event(
                            &tx,
                            &cancel,
                            WizardEvent::CommandStarted {
                                op_id,
                                integration: integration.clone(),
                                attempt: attempt.clone(),
                            },
                        );
                        pending_poll = Some(PendingPoll {
                            op_id,
                            integration,
                            attempt,
                            kind: PollKind::Command,
                            next_at: Instant::now(),
                            last_message: None,
                        });
                    }
                    Err(message) => {
                        let _ = send_event(&tx, &cancel, WizardEvent::AuthFailed { op_id, message });
                    }
                }
            }
            WizardCommand::ConnectExternal {
                op_id,
                integration,
                method_id,
                answer,
            } => {
                if demo {
                    let _ = send_event(
                        &tx,
                        &cancel,
                        WizardEvent::AuthFailed {
                            op_id,
                            message: "External login is not available in demo mode.".into(),
                        },
                    );
                    continue;
                }
                let Some(srv) = server.as_ref() else {
                    let _ = send_event(
                        &tx,
                        &cancel,
                        WizardEvent::AuthFailed {
                            op_id,
                            message: "Not connected to an OpenCode server.".into(),
                        },
                    );
                    continue;
                };
                match srv.connect_external(
                    &integration,
                    directory.as_deref(),
                    &method_id,
                    answer.as_ref(),
                ) {
                    Ok(()) => {
                        let _ = emit_catalog(
                            server.as_ref(),
                            directory.as_deref(),
                            &demo_connected,
                            &tx,
                            &cancel,
                            op_id,
                            Some(integration),
                        );
                    }
                    Err(message) => {
                        let _ = send_event(&tx, &cancel, WizardEvent::AuthFailed { op_id, message });
                    }
                }
            }
            WizardCommand::CancelAttempt {
                integration,
                attempt,
                command,
            } => {
                if pending_poll
                    .as_ref()
                    .is_some_and(|poll| poll.attempt == attempt)
                {
                    pending_poll = None;
                }
                if let Some(srv) = server.as_ref() {
                    if command {
                        let _ = srv.command_cancel(&integration, &attempt, directory.as_deref());
                    } else {
                        let _ = srv.oauth_cancel(&integration, &attempt, directory.as_deref());
                    }
                }
            }
            WizardCommand::ApplyModel {
                op_id,
                session_id,
                provider,
                id,
                name,
                provider_name,
                variant,
            } => {
                let result = if demo {
                    if session_id.trim().is_empty() {
                        Err("No session is selected.".into())
                    } else {
                        Ok(())
                    }
                } else {
                    match server.as_ref() {
                        None => Err("Not connected to an OpenCode server.".into()),
                        Some(_) if session_id.trim().is_empty() => Err("No session is selected.".into()),
                        Some(srv) => srv
                            .switch_model(
                                &session_id,
                                &ModelRef {
                                    id: id.clone(),
                                    provider: provider.clone(),
                                    variant: variant.clone(),
                                },
                            )
                            .map_err(wire_error_text),
                    }
                };
                match result {
                    Ok(()) => {
                        let display = if name.trim().is_empty() {
                            id.clone()
                        } else {
                            name.clone()
                        };
                        let _ = send_event(
                            &tx,
                            &cancel,
                            WizardEvent::Applied {
                                op_id,
                                model: ModelChoice {
                                    provider,
                                    provider_name,
                                    id,
                                    name,
                                    display,
                                    variant,
                                },
                            },
                        );
                    }
                    Err(message) => {
                        let _ = send_event(
                            &tx,
                            &cancel,
                            WizardEvent::ApplyFailed { op_id, message },
                        );
                    }
                }
            }
            WizardCommand::Shutdown => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct MockServer {
        base: String,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl MockServer {
        fn start(handler: impl Fn(&str) -> (u16, String) + Send + 'static) -> Self {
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
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        match stream.read(&mut chunk) {
                            Ok(0) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&chunk[..n]);
                                if let Some(header_end) =
                                    buf.windows(4).position(|window| window == b"\r\n\r\n")
                                {
                                    let headers =
                                        String::from_utf8_lossy(&buf[..header_end]).to_string();
                                    let content_length = headers
                                        .lines()
                                        .find_map(|line| {
                                            let (name, value) = line.split_once(':')?;
                                            name.eq_ignore_ascii_case("content-length")
                                                .then(|| value.trim().parse::<usize>().ok())?
                                        })
                                        .unwrap_or(0);
                                    if buf.len() >= header_end + 4 + content_length {
                                        break;
                                    }
                                }
                            }
                            Err(err)
                                if matches!(
                                    err.kind(),
                                    std::io::ErrorKind::WouldBlock
                                        | std::io::ErrorKind::TimedOut
                                ) =>
                            {
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    if buf.is_empty() {
                        continue;
                    }
                    let request = String::from_utf8_lossy(&buf).to_string();
                    let (status, body) = handler(&request);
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

    fn first_line(request: &str) -> &str {
        request.lines().next().unwrap_or("")
    }

    fn pump_until(
        dialog: &mut ModelWizardDialog,
        timeout: Duration,
        mut done: impl FnMut(&ModelWizardDialog) -> bool,
    ) {
        let deadline = Instant::now() + timeout;
        loop {
            while let Ok(event) = dialog.inbox.try_recv() {
                dialog.on_wizard_event(event);
            }
            if done(dialog) {
                return;
            }
            if Instant::now() >= deadline {
                panic!("timed out waiting for wizard event");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn catalog_orders_opencode_go_first_and_switches_with_variant() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        let server = MockServer::start(move |request| {
            log.lock().unwrap().push(request.to_string());
            let line = first_line(request);
            if line.starts_with("GET /api/provider") {
                (
                    200,
                    r#"{"data":[{"id":"openai","name":"OpenAI"},{"id":"opencode-go","name":"OpenCode Go"},{"id":"opencode","name":"OpenCode"}]}"#.into(),
                )
            } else if line.starts_with("GET /api/model") {
                (
                    200,
                    r#"{"data":[
                        {"id":"gpt-5","providerID":"openai","name":"GPT-5","enabled":true,"status":"active","variants":[]},
                        {"id":"kimi-k2.5","providerID":"opencode-go","name":"Kimi K2.5","enabled":true,"status":"active","variants":[{"id":"high"}]},
                        {"id":"claude-sonnet","providerID":"opencode","name":"Claude Sonnet","enabled":true,"status":"active","variants":[]}
                    ]}"#.into(),
                )
            } else if line.starts_with("GET /api/integration") {
                (200, r#"{"data":[]}"#.into())
            } else {
                (200, "{}".into())
            }
        });
        let mut dialog = ModelWizardDialog::new(
            SourceMode::Live {
                base: server.base.clone(),
            },
            None,
            "ses_1".into(),
            "Claude Sonnet".into(),
            Color::Inherit,
        );
        pump_until(&mut dialog, Duration::from_secs(2), |dialog| {
            dialog.catalog_loaded
        });
        assert_eq!(dialog.page, Page::Select);
        assert_eq!(dialog.model_rows.get()[0][0], "Kimi K2.5");
        assert_eq!(dialog.model_rows.get()[0][1], "OpenCode Go");
        assert!(dialog.model_rows.get()[1][1].starts_with("OpenCode"));
        assert_eq!(dialog.model_rows.get()[1][0], "✓ Claude Sonnet");
        assert_eq!(dialog.model_selection.get(), &vec![1]);

        dialog.model_selection.set(vec![0]);
        dialog.model_ok();
        assert_eq!(dialog.page, Page::Variant);
        assert_eq!(dialog.variant_rows.get().len(), 2);
        dialog.variant_selection.set(vec![1]);
        dialog.variant_ok();
        pump_until(&mut dialog, Duration::from_secs(2), |dialog| {
            dialog.result().is_some()
        });
        let choice = dialog.result().expect("applied model");
        assert_eq!(choice.provider, "opencode-go");
        assert_eq!(choice.id, "kimi-k2.5");
        assert_eq!(choice.variant, "high");
        assert!(
            requests
                .lock()
                .unwrap()
                .iter()
                .any(|request| first_line(request).starts_with("POST /api/session/ses_1/model"))
        );
    }

    #[test]
    fn add_model_key_connect_refreshes_and_selects_new_model() {
        let connected = Arc::new(AtomicBool::new(false));
        let server_connected = Arc::clone(&connected);
        let server = MockServer::start(move |request| {
            let line = first_line(request);
            if line.starts_with("GET /api/provider") {
                (
                    200,
                    r#"{"data":[{"id":"opencode","name":"OpenCode"},{"id":"opencode-go","name":"OpenCode Go"}]}"#.into(),
                )
            } else if line.starts_with("GET /api/model") {
                if server_connected.load(Ordering::SeqCst) {
                    (
                        200,
                        r#"{"data":[
                            {"id":"claude-sonnet","providerID":"opencode","name":"Claude Sonnet","enabled":true,"status":"active","variants":[]},
                            {"id":"kimi-k2.5","providerID":"opencode-go","name":"Kimi K2.5","enabled":true,"status":"active","variants":[]}
                        ]}"#.into(),
                    )
                } else {
                    (
                        200,
                        r#"{"data":[
                            {"id":"claude-sonnet","providerID":"opencode","name":"Claude Sonnet","enabled":true,"status":"active","variants":[]}
                        ]}"#.into(),
                    )
                }
            } else if line.starts_with("GET /api/integration") {
                (
                    200,
                    r#"{"data":[
                        {"id":"openai","name":"OpenAI","methods":[{"id":"key","type":"key","label":"API key"}],"connections":[]},
                        {"id":"opencode-go","name":"OpenCode Go","methods":[{"id":"key","type":"key","label":"API key"}],"connections":[]}
                    ]}"#.into(),
                )
            } else if line.starts_with("POST /api/integration/opencode-go/connect/key") {
                server_connected.store(true, Ordering::SeqCst);
                (200, "{}".into())
            } else {
                (200, "{}".into())
            }
        });
        let mut dialog = ModelWizardDialog::new(
            SourceMode::Live {
                base: server.base.clone(),
            },
            None,
            "ses_1".into(),
            "Claude Sonnet".into(),
            Color::Inherit,
        );
        pump_until(&mut dialog, Duration::from_secs(2), |dialog| {
            dialog.catalog_loaded
        });
        assert_eq!(dialog.model_rows.get().len(), 1);
        dialog.add_model();
        assert_eq!(dialog.page, Page::Provider);
        assert_eq!(dialog.provider_rows.get()[0][0], "OpenCode Go");
        dialog.provider_selection.set(vec![0]);
        dialog.provider_next();
        assert_eq!(dialog.page, Page::Key);
        dialog.key_input.set("sk-test".into());
        dialog.key_next();
        pump_until(&mut dialog, Duration::from_secs(2), |dialog| {
            connected.load(Ordering::SeqCst) && dialog.catalog_loaded && !dialog.busy && dialog.page == Page::Select
        });
        assert_eq!(dialog.model_rows.get()[0][0], "Kimi K2.5");
        assert_eq!(dialog.model_selection.get(), &vec![0]);
        dialog.model_ok();
        pump_until(&mut dialog, Duration::from_secs(2), |dialog| {
            dialog.result().is_some()
        });
        let choice = dialog.result().expect("applied model");
        assert_eq!(choice.provider, "opencode-go");
        assert_eq!(choice.display, "Kimi K2.5");
    }

    #[test]
    fn add_model_form_and_oauth_poll_complete_to_catalog() {
        let poll_count = Arc::new(Mutex::new(0usize));
        let server_polls = Arc::clone(&poll_count);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        let server = MockServer::start(move |request| {
            log.lock().unwrap().push(request.to_string());
            let line = first_line(request);
            if line.starts_with("GET /api/provider") {
                (
                    200,
                    r#"{"data":[{"id":"opencode","name":"OpenCode"},{"id":"opencode-go","name":"OpenCode Go"}]}"#.into(),
                )
            } else if line.starts_with("GET /api/model") {
                (
                    200,
                    r#"{"data":[
                        {"id":"claude-sonnet","providerID":"opencode","name":"Claude Sonnet","enabled":true,"status":"active","variants":[]},
                        {"id":"glm-5.3","providerID":"opencode-go","name":"GLM-5.3","enabled":true,"status":"active","variants":[]}
                    ]}"#.into(),
                )
            } else if line.starts_with("GET /api/integration/opencode-go/connect/oauth/att1") {
                let mut polls = server_polls.lock().unwrap();
                *polls += 1;
                if *polls == 1 {
                    (200, r#"{"data":{"status":"pending","message":"Waiting"}}"#.into())
                } else {
                    (200, r#"{"data":{"status":"complete"}}"#.into())
                }
            } else if line.starts_with("GET /api/integration") {
                (
                    200,
                    r#"{"data":[
                        {"id":"opencode-go","name":"OpenCode Go","methods":[{
                            "id":"oauth","type":"oauth","label":"Sign in with browser",
                            "form":[{"key":"base_url","title":"Base URL","type":"string","required":true}]
                        }],"connections":[]}
                    ]}"#.into(),
                )
            } else if line.starts_with("POST /api/integration/opencode-go/connect/oauth") {
                (
                    200,
                    r#"{"data":{"attemptID":"att1","url":"","instructions":"Sign in to the test provider"}}"#.into(),
                )
            } else {
                (200, "{}".into())
            }
        });
        let mut dialog = ModelWizardDialog::new(
            SourceMode::Live {
                base: server.base.clone(),
            },
            None,
            "ses_1".into(),
            "Claude Sonnet".into(),
            Color::Inherit,
        );
        pump_until(&mut dialog, Duration::from_secs(2), |dialog| {
            dialog.catalog_loaded
        });
        dialog.add_model();
        assert_eq!(dialog.page, Page::Provider);
        dialog.provider_next();
        assert_eq!(dialog.page, Page::Form);
        assert_eq!(dialog.form_title.get(), "Base URL");
        assert!(dialog.form_is_text.get());
        dialog.form_text.set("https://example.invalid".into());
        dialog.wizard_next();
        pump_until(&mut dialog, Duration::from_secs(2), |dialog| {
            dialog.page == Page::Auth && dialog.current_attempt.is_some()
        });
        assert_eq!(dialog.auth_title.get(), "Sign in to OpenCode Go");
        assert!(requests.lock().unwrap().iter().any(|request| {
            first_line(request).starts_with("POST /api/integration/opencode-go/connect/oauth")
                && request.contains("\"base_url\":\"https://example.invalid\"")
        }));
        pump_until(&mut dialog, Duration::from_secs(4), |dialog| {
            dialog.page == Page::Select
                && !dialog.busy
                && dialog.model_rows.get().first().is_some_and(|row| row[0] == "GLM-5.3")
        });
        assert_eq!(dialog.model_selection.get(), &vec![0]);
    }
}
