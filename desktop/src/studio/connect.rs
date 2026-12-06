use super::{Action, Edit, Form, Reply, Row};
use crate::app::App;
use crate::local::{self, ConnectFailure, ConnectOutcome, ConnectRequest, LocalDraft};
use crate::ui::Level;
use mdshared_ui::controls::button::Kind;
use model_gateway::panel::KeyList;
use std::collections::BTreeSet;
use zeroize::Zeroizing;

const ENDPOINT: u16 = 70;
const PROVIDER: u16 = 71;
const NAME: u16 = 72;
const RUNS: u16 = 73;
const DAYS: u16 = 74;
const KEY: u16 = 75;
const APPROVE_ORIGIN: u16 = 76;

#[derive(Default)]
pub(super) struct Wizard {
    step: usize,
    models: Vec<String>,
    selected: BTreeSet<usize>,
    keys: Option<Result<KeyList, String>>,
    review: Option<ConnectRequest>,
    failure_id: Option<String>,
    recovery: Option<Zeroizing<String>>,
    show_diff: bool,
    replace_credential: bool,
    modified: bool,
    pub receipt: Option<local::ConnectionReceipt>,
}

impl App {
    pub(super) fn start_connect(&mut self) -> Result<(), String> {
        if self.local_dirty() {
            return Err("Save local changes before connecting a gateway.".into());
        }
        let live = self.running().ok_or("Connect to the gateway over SSH first.")?;
        let models = live.models.clone();
        let location = self.location.as_ref().and_then(|l| l.remote.as_deref());
        let endpoint = local::client_endpoint(&live.listen, location);
        let mut wizard = Wizard { models, ..Default::default() };
        wizard.selected =
            wizard.models.iter().enumerate().filter_map(|(i, id)| local::gateway_limits(id).map(|_| i)).collect();
        wizard.recovery = self.studio.wizard.recovery.take();
        wizard.failure_id = self.studio.wizard.failure_id.take();
        wizard.receipt = self.studio.wizard.receipt.take();
        self.studio.wizard = wizard;
        let gateway = self.gateway.clone().ok_or("Configure the gateway administrator connection first.")?;
        let generation = self.gen;
        self.studio.tasks.push(Box::new(move || Reply::ConnectKeys(generation, gateway.keys().map_err(|e| e.message))));
        self.begin_form();
        self.form_input(ENDPOINT, &endpoint, false);
        self.form_input(PROVIDER, "", false);
        self.form_input(NAME, "Home gateway", false);
        self.form_input(RUNS, "2", false);
        self.form_input(DAYS, "90", false);
        self.form_input(KEY, "", true);
        self.connect_form();
        Ok(())
    }

    pub(super) fn connection_action(&mut self, a: Action) -> Result<(), String> {
        match a {
            Action::Connect => self.start_connect()?,
            Action::ConnectBack => {
                self.remember_connect_marks();
                self.studio.wizard.step = self.studio.wizard.step.saturating_sub(1);
                self.connect_form();
            }
            Action::ConnectAll(on) => {
                if let Some(form) = &mut self.studio.form {
                    form.marked = self
                        .studio
                        .wizard
                        .models
                        .iter()
                        .enumerate()
                        .filter_map(|(i, id)| (on && local::gateway_limits(id).is_some()).then_some(i))
                        .collect();
                }
            }
            Action::ConnectDiff => {
                self.studio.wizard.show_diff = !self.studio.wizard.show_diff;
                self.connect_form();
            }
            Action::ReplaceCredential => {
                self.studio.wizard.modified = true;
                self.studio.wizard.replace_credential = !self.studio.wizard.replace_credential;
                self.connect_form();
            }
            Action::UndoConnect => {
                let receipt = self.studio.wizard.receipt.clone().ok_or("There is no connection to undo.")?;
                self.begin_form();
                let label = if receipt.revocation_pending { "Retry revocation" } else { "Undo connection" };
                let mut form = Form::new(label, Edit::UndoConnect, label, vec![]);
                form.allowed = false;
                self.open_form(form);
                if receipt.revocation_pending {
                    self.connection_undo_preview(Ok(Vec::new()));
                } else {
                    let mut draft = self.studio.draft.clone().ok_or("Load local files first.")?;
                    self.studio.tasks.push(Box::new(move || {
                        Reply::UndoPreview(
                            local::review_connection_undo(&mut draft, &receipt)
                                .map(|()| draft.review_changes(local::LocalFile::OpenCode)),
                        )
                    }));
                }
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    pub(super) fn connection_undo_preview(&mut self, result: Result<Vec<local::FieldDifference>, String>) {
        let Some(form) = self.studio.form.as_mut().filter(|form| matches!(form.edit, Edit::UndoConnect)) else {
            return;
        };
        let Some(receipt) = &self.studio.wizard.receipt else { return };
        match result {
            Ok(changes) => {
                if !changes.is_empty() {
                    form.rows.push(Row::Text(format!(
                        "Restore the earlier OpenCode configuration for {}.",
                        receipt.provider
                    )));
                    form.rows.push(Row::Changes(changes));
                }
                if receipt.created {
                    form.rows.push(Row::Text(format!(
                        "Revoke {} key {}. Its clients will be refused on their next request.",
                        receipt.key_label,
                        receipt.key_id.as_deref().unwrap_or("recorded in the receipt")
                    )));
                }
                form.allowed = true;
            }
            Err(error) => form.error = Some(error),
        }
    }

    fn remember_connect_marks(&mut self) {
        if self.studio.wizard.step == 1 {
            if let Some(form) = &self.studio.form {
                self.studio.wizard.selected = form.marked.clone();
            }
        }
    }

    fn connect_request(&self) -> Result<ConnectRequest, String> {
        let id = self.input(PROVIDER);
        let parse = |field, limit| self.input(field).parse::<u64>().ok().filter(|n| (1..=limit).contains(n));
        let models =
            self.studio.wizard.selected.iter().filter_map(|i| self.studio.wizard.models.get(*i)).cloned().collect();
        Ok(ConnectRequest {
            endpoint: self.input(ENDPOINT),
            provider_id: (!id.is_empty()).then_some(id),
            provider_name: self.input(NAME),
            models,
            runs: parse(RUNS, 1024).ok_or("Runs at once must be 1–1024.")?,
            days: parse(DAYS, 3650).ok_or("Expiry must be 1–3650 days.")?,
            replace_credential: self.studio.wizard.replace_credential,
            approved_origin: None,
        })
    }

    fn shared_key(&self) -> Option<&model_gateway::panel::Key> {
        self.studio
            .wizard
            .keys
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .and_then(|list| list.keys.iter().find(|k| k.live && k.label == local::SHARED_KEY))
    }

    pub(super) fn connect_keys_done(&mut self, generation: u64, result: Result<KeyList, String>) {
        if self.gen != generation {
            return;
        }
        self.studio.wizard.keys = Some(result);
        if self.studio.wizard.step >= 2 && matches!(self.studio.form.as_ref().map(|f| &f.edit), Some(Edit::Connect)) {
            self.connect_form();
        }
    }

    fn connect_form(&mut self) {
        self.studio.wizard.modified |=
            self.studio.form.as_ref().is_some_and(|form| matches!(form.edit, Edit::Connect) && form.modified);
        let step = self.studio.wizard.step;
        let mut rows = vec![Row::Steps(step)];
        let mut yes = "Next";
        let mut allowed = true;
        let mut required_toggle = None;
        match step {
            0 => {
                let gateway = self.location.as_ref().and_then(|l| l.remote.as_deref()).unwrap_or("This PC");
                rows.extend([Row::Text(format!("Gateway · {gateway}")),Row::Input("Client URL",ENDPOINT),
                    Row::Input("Provider ID (optional)",PROVIDER),Row::Input("Display name",NAME),
                    Row::Text("Leave the provider ID blank to adopt the provider with this endpoint, or use home-gateway for a new provider.".into())]);
            }
            1 => {
                rows.push(Row::Text("Choose models to add or update in OpenCode.".into()));
                rows.push(Row::Buttons(vec![
                    ("Select all verified", Action::ConnectAll(true)),
                    ("Clear", Action::ConnectAll(false)),
                ]));
                rows.push(Row::ConnectModels(self.studio.wizard.models.clone()));
                rows.push(Row::SelectionCount("selected · context and output are token counts"));
            }
            2 => {
                let has_current =
                    self.connect_request().ok().zip(self.studio.draft.as_ref()).is_some_and(|(mut request, draft)| {
                        request.replace_credential = false;
                        local::keeps_provider_key(draft, &request)
                    });
                if has_current {
                    rows.push(Row::Buttons(vec![(
                        if self.studio.wizard.replace_credential {
                            "Keep current credential"
                        } else {
                            "Replace current credential"
                        },
                        Action::ReplaceCredential,
                    )]));
                }
                if has_current && !self.studio.wizard.replace_credential {
                    rows.push(Row::Text(
                        "Keep the existing provider credential. Its key and permissions stay in use.".into(),
                    ));
                } else if let Some(key) = self.shared_key() {
                    rows.push(Row::Text(format!("Reuse opencode · key {}", key.id)));
                    rows.push(Row::Input("Existing key (optional)", KEY));
                    rows.push(Row::Text("A matching credential saved on this PC will be reused. If it is missing, enter the existing key.".into()));
                } else {
                    rows.extend([
                        Row::Text("One shared key · opencode · chat".into()),
                        Row::Input("Runs at once", RUNS),
                        Row::Input("Expires in days", DAYS),
                    ]);
                }
                if let Some(Err(message)) = &self.studio.wizard.keys {
                    rows.push(Row::Text(format!("Could not read named keys · {message}")));
                }
                rows.push(Row::Text(
                    "Your OpenCode and the separate worker service can use the same protected credential.".into(),
                ));
            }
            _ => {
                let Some(request) = self.studio.wizard.review.as_ref() else {
                    return;
                };
                let existing = self.shared_key();
                yes = if existing.is_some() || self.studio.wizard.failure_id.is_some() {
                    "Connect using existing key"
                } else {
                    "Create key and connect"
                };
                let Some(draft) = &self.studio.draft else {
                    return;
                };
                let keeps = local::keeps_provider_key(draft, request);
                if keeps {
                    yes = "Connect using current credential";
                }
                let (scope, references) = local::connection_scope(draft, request);
                let mut candidate = draft.clone();
                match local::stage_connection(&mut candidate, request) {
                    Ok(report) => {
                        rows.push(Row::Text(if report.adopted {
                            format!("Update existing provider {}.", report.id)
                        } else {
                            format!("Add provider {}.", report.id)
                        }));
                        rows.push(Row::Text(format!("Inference endpoint · {}", request.endpoint)));
                        if self.needs_origin_approval(&request.endpoint) {
                            rows.push(Row::Text(
                                "Approve this origin to send the credential to the endpoint above.".into(),
                            ));
                            rows.push(Row::Toggle("Approve this origin", APPROVE_ORIGIN));
                            required_toggle = Some(APPROVE_ORIGIN);
                        }
                        if !references.is_empty() {
                            rows.push(Row::Heading("Existing references covered by the replacement".into()));
                            rows.extend(references.into_iter().map(|reference| {
                                Row::Text(format!("{} · {}", reference.owner, reference.target.base()))
                            }));
                        }
                        rows.push(Row::Heading("Files to write".into()));
                        let config = draft.paths().display_path(&draft.paths().opencode);
                        let key_log = self
                            .studio
                            .wizard
                            .keys
                            .as_ref()
                            .and_then(|result| result.as_ref().ok())
                            .and_then(|list| list.file.clone())
                            .or_else(|| self.location.as_ref().and_then(|l| l.keys_file.clone()))
                            .unwrap_or_else(|| "Gateway’s configured keys file".into());
                        let credential = local::credential_path(draft.paths(), &request.endpoint)
                            .map(|p| draft.paths().display_path(&p))
                            .unwrap_or_default();
                        let mut files = vec![("OpenCode config", config)];
                        if !keeps {
                            files.push(("Gateway key record", key_log));
                        }
                        rows.push(Row::Facts(files));
                        rows.push(Row::Heading(if keeps {
                            "Current credential".into()
                        } else if existing.is_some() {
                            "Key to reuse".into()
                        } else {
                            "Key to create".into()
                        }));
                        let grant = existing.map_or_else(
                            || {
                                format!(
                                    "opencode · {} runs · chat · {} models · {} days",
                                    request.runs,
                                    scope.len(),
                                    request.days
                                )
                            },
                            |k| {
                                format!(
                                    "opencode · {} · {}",
                                    k.id,
                                    if k.limits.is_empty() { "Gateway defaults" } else { &k.limits }
                                )
                            },
                        );
                        if keeps {
                            rows.push(Row::Text(
                                "Keep the provider’s current credential and verify it at the endpoint above.".into(),
                            ));
                        } else {
                            rows.push(Row::Facts(vec![("Grant", grant), ("Credential destination", credential)]));
                        }
                        rows.push(Row::Heading("Consumers".into()));
                        rows.push(Row::Facts(vec![
                            ("OpenCode provider", report.id),
                            ("Worker service", "Uses this provider when a worker selects it".into()),
                        ]));
                        rows.push(Row::Buttons(vec![(
                            if self.studio.wizard.show_diff { "Hide field changes" } else { "Show field changes" },
                            Action::ConnectDiff,
                        )]));
                        if self.studio.wizard.show_diff {
                            let changes = candidate.review_changes(local::LocalFile::OpenCode);
                            if !changes.is_empty() {
                                rows.push(Row::Heading("OpenCode fields to change".into()));
                                rows.push(Row::Changes(changes));
                            }
                            let differences = report
                                .differences
                                .into_iter()
                                .filter(|f| !f.path.ends_with("/apiKey"))
                                .map(|f| local::FieldDifference {
                                    path: f.path,
                                    disk: f.kept.to_string(),
                                    proposed: format!("Keep current · suggested {}", f.proposed),
                                })
                                .collect::<Vec<_>>();
                            if !differences.is_empty() {
                                rows.push(Row::Heading("Existing provider fields".into()));
                                rows.push(Row::Changes(differences));
                            }
                        }
                    }
                    Err(error) => {
                        allowed = false;
                        rows.push(Row::Text(error));
                    }
                }
            }
        }
        let mut form = Form::new("Connect to OpenCode", Edit::Connect, yes, rows);
        form.modified = self.studio.wizard.modified;
        form.required_toggle = required_toggle;
        form.allowed = allowed;
        form.marked = self.studio.wizard.selected.clone();
        if step == 0 {
            form.required = vec![ENDPOINT, NAME];
        }
        self.open_form(form);
    }

    pub(super) fn advance_connect(&mut self) -> Result<(), String> {
        match self.studio.wizard.step {
            0 => {
                let request = self.connect_request()?;
                let mut candidate = self.studio.draft.clone().ok_or("Load configuration first.")?;
                if !request.models.is_empty() {
                    local::stage_connection(&mut candidate, &request)?;
                }
            }
            1 => {
                self.remember_connect_marks();
                if self.studio.wizard.selected.is_empty() {
                    return Err("Select at least one model.".into());
                }
            }
            2 => {
                if self.studio.wizard.keys.is_none() {
                    return Err("Waiting for the gateway to report its named keys.".into());
                }
                self.studio.wizard.review = Some(self.connect_request()?);
            }
            _ => return self.commit_connect(),
        }
        self.studio.wizard.step += 1;
        self.connect_form();
        Ok(())
    }

    fn commit_connect(&mut self) -> Result<(), String> {
        if self.local_dirty() {
            return Err("Save the unrelated local changes before connecting.".into());
        }
        let mut request = self.studio.wizard.review.clone().ok_or("Review the connection first.")?;
        if self.needs_origin_approval(&request.endpoint) {
            if !self.studio.form.as_ref().is_some_and(|form| form.flag(APPROVE_ORIGIN)) {
                return Err("Confirm the inference origin before connecting.".into());
            }
            request.approved_origin = Some(request.endpoint.clone());
        }
        let draft = self.studio.draft.clone().ok_or("Load configuration first.")?;
        let schema = self.studio.schema.clone().ok_or("The schema is unavailable.")?;
        let gateway = self.gateway.clone().ok_or("Configure the gateway administrator connection first.")?;
        let mut secret = Zeroizing::new(self.input(KEY));
        self.form_input(KEY, "", true);
        let existing = self.shared_key().map(|key| key.id.clone()).or_else(|| self.studio.wizard.failure_id.clone());
        if secret.is_empty() {
            if let Some(recovery) = self.studio.wizard.recovery.take() {
                secret = recovery;
            }
        }
        self.studio.save_busy = true;
        self.open_form(Form::new(
            "Connect to OpenCode",
            Edit::ProviderMenu,
            "",
            vec![Row::Text("Checking the reviewed endpoint and writing the connection…".into())],
        ));
        self.studio.tasks.push(Box::new(move || {
            if let Some(id) = existing.filter(|_| secret.is_empty()) {
                secret = local::reusable_provider_secret(&draft, &request, &id).unwrap_or_default();
            }
            Reply::Connected(local::provision_connection(draft, &schema, &gateway, &request, secret))
        }));
        Ok(())
    }

    pub(super) fn connected(&mut self, outcome: Result<(LocalDraft, ConnectOutcome), ConnectFailure>) {
        self.studio.save_busy = false;
        match outcome {
            Ok((draft, result)) => {
                let current_credential = result.receipt.key_label != local::SHARED_KEY || result.key_id.is_empty();
                self.studio.wizard = Wizard::default();
                self.studio.wizard.receipt = Some(*result.receipt);
                self.install_draft(draft);
                self.studio.restart_required |= result.report.restart_required;
                self.studio.auth = None;
                let summary = if current_credential {
                    format!("Connected {} using its current provider credential.", result.provider)
                } else {
                    format!(
                        "Connected {} using the {} opencode key {}.",
                        result.provider,
                        if result.reused { "existing" } else { "new" },
                        result.key_id
                    )
                };
                self.begin_form();
                self.open_form(Form::new(
                    "Connection saved",
                    Edit::ProviderMenu,
                    "",
                    vec![Row::Text(summary), Row::Buttons(vec![("Undo connection", Action::UndoConnect)])],
                ));
                self.send(crate::work::Job::Status);
            }
            Err(error) => {
                if let Some(id) = error.key_id {
                    self.studio.wizard.failure_id = Some(id);
                }
                self.studio.wizard.recovery = error.recovery;
                self.connect_form();
                self.load_connection_receipt();
                if let Some(form) = &mut self.studio.form {
                    form.error = Some(error.message);
                }
            }
        }
    }

    pub(super) fn submit_connection_undo(&mut self) -> Result<(), String> {
        if self.local_dirty() {
            return Err("Save the current local draft before undoing the connection.".into());
        }
        let receipt = self.studio.wizard.receipt.clone().ok_or("The connection receipt is unavailable.")?;
        let gateway = self.gateway.clone().ok_or("Connect to the reviewed gateway first.")?;
        let draft = self.studio.draft.clone().ok_or("Load local files first.")?;
        let schema = self.studio.schema.clone().ok_or("The OpenCode schema is unavailable.")?;
        self.studio.save_busy = true;
        self.studio
            .tasks
            .push(Box::new(move || Reply::ConnectionUndone(local::undo_connection(draft, &schema, &gateway, receipt))));
        Ok(())
    }

    pub(super) fn connection_undone(&mut self, result: Result<(LocalDraft, Option<String>), String>) {
        self.studio.save_busy = false;
        self.close_studio_dialog();
        match result {
            Ok((draft, pending)) => {
                self.install_draft(draft);
                if let Some(error) = pending {
                    if let Some(receipt) = &mut self.studio.wizard.receipt {
                        receipt.revocation_pending = true;
                    }
                    self.open_form(Form::new(
                        "Revocation pending",
                        Edit::ProviderMenu,
                        "",
                        vec![
                            Row::Text(format!(
                                "The provider was restored. The gateway key still needs revocation. {error}"
                            )),
                            Row::Buttons(vec![("Retry revocation", Action::UndoConnect)]),
                        ],
                    ));
                } else {
                    self.studio.wizard.receipt = None;
                    self.load_connection_receipt();
                    self.toast("Connection undone.", Level::Good);
                    self.send(crate::work::Job::Status);
                }
            }
            Err(error) => self.toast(error, Level::Bad),
        }
    }

    pub(super) fn connect_enabled(&self) -> bool {
        self.gateway.is_some() && self.running().is_some_and(|g| !g.models.is_empty())
    }

    fn needs_origin_approval(&self, endpoint: &str) -> bool {
        self.running().is_none_or(|gateway| {
            local::requires_origin_approval(
                endpoint,
                &gateway.listen,
                self.location.as_ref().and_then(|location| location.remote.as_deref()),
            )
        })
    }

    pub(crate) fn load_connection_receipt(&mut self) {
        if let Some((draft, location)) = self.studio.draft.as_ref().zip(self.location.as_ref()) {
            let paths = draft.paths().clone();
            let identity = local::gateway_identity(location);
            let generation = self.gen;
            self.studio.tasks.push(Box::new(move || {
                Reply::ConnectionReceipt(generation, local::saved_connection(&paths, &identity))
            }));
        }
    }

    pub(super) fn connect_action_button(&self) -> (&'static str, Kind, Option<Action>) {
        ("Connect to OpenCode", Kind::Primary, self.connect_enabled().then_some(Action::Connect))
    }

    // Headless examples can supply the same panel replies without contacting a gateway.
    #[doc(hidden)]
    pub fn connect_fixture(&mut self, keys: KeyList, step: usize) {
        let _ = self.start_connect();
        self.studio.wizard.keys = Some(Ok(keys));
        self.studio.wizard.step = step;
        if step == 3 {
            self.studio.wizard.review = self.connect_request().ok();
        }
        self.connect_form();
    }

    #[doc(hidden)]
    pub fn connection_origin_fixture(&mut self, endpoint: &str) {
        self.form_input(ENDPOINT, endpoint, false);
        self.studio.wizard.review = self.connect_request().ok();
        self.connect_form();
    }
}
