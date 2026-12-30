use mdshared_ui::theme::{DARK, LIGHT};
use model_gateway::panel::{Conn, GatewayConfig, KeyCounts, KeyList, MadeKey, Public, Running, Slots, Status};
use model_gateway_desktop::{
    app::{Act, App, Dialog, FieldId, Page},
    local::{
        self, BackendKind, BackendListing, BridgeStatus, CatalogModel, ConfigSchema, LocalDraft, LocalPaths,
        RouteReport, RouteStage, RouteTarget, ServedModel, WorkerAuthStatus, WorkerProviderAuth,
    },
    studio::{Action, ConnectionView, Reply, SchemaScope},
};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs, path::Path, sync::Arc, time::Instant};

const ENDPOINT: &str = "http://192.168.1.3:18090/v1";
const MODELS: [&str; 9] =
    ["default", "haiku", "sonnet", "opus", "fable", "gpt-6.2-sol", "gpt-6.1-terra", "gpt-6.2-astra", "gpt-6-luna"];

pub(super) fn render(dir: &Path, work: &Path, ux_steps: bool) {
    assert!(work.is_absolute(), "Use an absolute directory for the isolated fixture");
    fs::create_dir_all(dir).unwrap();
    fs::create_dir_all(work).unwrap();
    let fixture = tempfile::Builder::new().prefix("pages-fixture-").tempdir_in(work).unwrap();
    let work = fixture.path();
    let home = work.join("home");
    let roaming = work.join("roaming");
    let local_appdata = work.join("local");
    let config = home.join(".config/opencode/opencode.jsonc");
    let worker_home = home.join(".config/claude-workers");
    let worker_file = worker_home.join("workers.json");
    let legacy = work.join("legacy-workers.json");
    let operator = roaming.join("model-gateway/operator.conf");
    for (var, value) in [
        ("HOME", &home),
        ("USERPROFILE", &home),
        ("APPDATA", &roaming),
        ("LOCALAPPDATA", &local_appdata),
        ("OPENCODE_GUI_CONFIG", &config),
        ("WORKERS_HOME", &worker_home),
        ("WORKERS_FILE", &worker_file),
        ("WORKERS_CLAUDE_FILE", &legacy),
    ] {
        std::env::set_var(var, value);
    }
    for parent in [config.parent().unwrap(), &worker_home, &local_appdata, operator.parent().unwrap()] {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&operator, format!("state-dir = {}\n", work.join("fake-gateway").display())).unwrap();
    let mut cfg = json!({"$schema":"https://opencode.ai/config.json",
    "compaction":{"auto":true},"logLevel":"INFO",
            "providers":{"local":local::new_backend("Home gateway",ENDPOINT,None)},
    "agents":{
      "review-sol":{"model":"local/gpt-6.2-sol","mode":"subagent","description":"Reviews code and reports findings",
        "system":"Return specific findings with file and line references."},
      "deepseek-flash":{"model":"deepseek/deepseek-flash","mode":"all"},
      "gpt-6.2-astra":{"model":"openai/gpt-6.2-astra","mode":"all"}
    }});
    for id in ["gpt-6.2-sol", "opus", "sonnet"] {
        let limits = local::gateway_limits(id).unwrap();
        cfg["providers"]["local"]["models"][id] = json!({"name":id,"limit":{"context":limits.context,"output":limits.output},
            "capabilities":{"tools":true,"input":["text"],"output":["text"]}});
    }
    cfg["providers"]["local"]["settings"]["apiKey"] = json!("{file:C:/fixture/ModelGateway/credentials/opencode.key}");
    local::set_edit_policy(&mut cfg["agents"]["review-sol"], local::EditPolicy::Deny);
    local::set_edit_policy(&mut cfg["agents"]["deepseek-flash"], local::EditPolicy::Ask);
    local::set_edit_policy(&mut cfg["agents"]["gpt-6.2-astra"], local::EditPolicy::Ask);
    let workers = json!({"maxContext":400000,"workers":{
      "gateway-reviewer":{"runs":"opencode","agent":"review-sol","readOnly":true,"description":"Reviews code through the review-sol OpenCode agent"},
      "cc-reviewer":{"runs":"claude","model":"opus","effort":"high"},
      "deepseek-flash":{"runs":"opencode","agent":"deepseek-flash"},
      "gpt-6.2-sol":{"runs":"codex","model":"gpt-6.2-sol","effort":"high"},
      "gpt-6.2-astra":{"runs":"codex","model":"gpt-6.2-astra","effort":"high"},
      "agy-reviewer":{"runs":"antigravity","model":"gemini-4-hydrogen-high","effort":"high","agent":"reviewer",
        "readOnly":true,"network":true,"description":"Reviews code on the Antigravity plan.","instructions":"Report findings with file and line numbers."}
    }});
    save_json(&config, &cfg);
    save_json(&worker_file, &workers);
    let mut app = App::new(operator, LIGHT, Instant::now());
    app.use_local_page_fixtures();
    app.status = Some(status());
    app.location.as_mut().expect("fixture admin connection").remote = Some("192.168.1.3".into());
    app.show(Page::Keys);
    app.activate(Act::NewKey);
    app.set_field_text(FieldId::KeyLabel, "test-client");
    app.set_field_text(FieldId::KeyModels, "haiku");
    if let Some(g) = app.status.as_mut().and_then(|s| s.gateway.as_mut()) {
        g.config.agy_models = vec!["gemini-4-neon".into(), "gemini-4-carbon".into()];
        g.models.extend(g.config.agy_models.iter().cloned());
        g.models.extend(["claude-opus-5-5".into(), "claude-sonnet-5-5".into()]);
    }
    app.activate(Act::ChooseModels);
    use model_gateway_desktop::key_models::Choice;
    app.activate(Act::ModelChoice(Choice::Group(1)));
    app.activate(Act::ModelChoice(Choice::ToggleGroup));
    app.activate(Act::ModelChoice(Choice::Group(0)));
    pair(&mut app, dir, "key-model-picker");
    app.activate(Act::DialogYes);
    assert_eq!(
        app.field_text(FieldId::KeyModels),
        MODELS[5..].iter().fold("haiku".to_string(), |s, id| format!("{s},{id}"))
    );
    pair(&mut app, dir, "key-models");
    app.close_dialog();
    app.status = Some(status());
    app.show(Page::Models);
    let _ = app.take_jobs();
    let _ = app.take_local_jobs();
    let paths = LocalPaths::resolve();
    let schema = Arc::new(ConfigSchema::bundled().unwrap());
    app.local_done(Reply::Open(Ok((LocalDraft::open(paths.clone()).unwrap(), schema.clone(), None))));
    app.local_done(Reply::Catalog(Ok(vec![
        CatalogModel {
            provider: "deepseek".into(),
            id: "deepseek-flash".into(),
            name: "DeepSeek Flash".into(),
            variants: vec!["low".into(), "high".into()],
            context: Some(128_000),
            ..Default::default()
        },
        CatalogModel {
            provider: "openai".into(),
            id: "gpt-6.2-astra".into(),
            name: "GPT-6.2 Astra".into(),
            context: Some(272_000),
            ..Default::default()
        },
    ])));
    app.local_done(Reply::CodexCatalog(local::CodexContextCatalog {
        windows: BTreeMap::from([
            ("gpt-6.2-sol".into(), 500_000),
            ("gpt-6.2-astra".into(), 272_000),
            ("gpt-6.3-astra".into(), 272_000),
        ]),
        default_model: Some("gpt-6.2-sol".into()),
        opencode_model_limits: BTreeMap::new(),
    }));
    app.studio.bridge = Some(BridgeStatus {
        dir: home.join(".claude/mcp-servers/workers"),
        installed: true,
        version: Some("4.3.0".into()),
        bundled_version: Some("4.3.0".into()),
        git_checkout: false,
        claude_code: true,
        claude_desktop: true,
        accounts: Ok((1, 1)),
        prerequisites: Ok(local::Prerequisite::ALL.into_iter().map(|item| {
            let version = match item {
                local::Prerequisite::Claude => "2.1.333",
                local::Prerequisite::Git => "2.52.0",
                _ => "",
            };
            local::PrerequisiteStatus {
                item, found: !version.is_empty(), version: version.into(), detail: String::new(), url: String::new(),
            }
        }).collect()),
        unmigrated: None,
    });
    let sign_ins = || WorkerAuthStatus {
        personal: false,
        providers: vec![
            WorkerProviderAuth { id: "local".into(), status: "Configured".into(), key: false, stored: false },
            WorkerProviderAuth { id: "deepseek".into(), status: "Key saved".into(), key: true, stored: true },
        ],
    };
    app.studio.auth = Some(sign_ins());
    if ux_steps {
        render_agent_ux(&mut app, dir);
        write_shot_index(dir);
        return;
    }
    let discovery = || {
        Ok(BackendListing {
            kind: BackendKind::LmStudio,
            models: vec![
                ServedModel {
                    id: "gpt-6.2-sol".into(),
                    name: "GPT-6.2 Sol".into(),
                    context: Some(500_000),
                    loaded: Some(true),
                    ..Default::default()
                },
                ServedModel {
                    id: "sonnet".into(),
                    name: "Sonnet".into(),
                    context: Some(1_000_000),
                    loaded: Some(true),
                    ..Default::default()
                },
                ServedModel {
                    id: "fable".into(),
                    name: "Fable".into(),
                    context: Some(1_000_000),
                    ..Default::default()
                },
            ],
        })
    };

    app.local_done(Reply::Discovery("local".into(), cfg["providers"]["local"].clone(), discovery(), None));
    app.close_dialog();
    pair(&mut app, dir, "models-providers");
    app.pal = DARK;
    pair(&mut app, dir, "models-providers-dark");
    app.pal = LIGHT;
    emit(&mut app, Action::Collapse(String::new()));
    pair(&mut app, dir, "models-provider-table");
    emit(&mut app, Action::Collapse(String::new()));
    app.activate(Act::Find);
    app.find.as_mut().unwrap().set_query("gateway-reviewer");
    pair(&mut app, dir, "local-find");
    app.find = None;
    for (name, action) in [
        ("default-model-picker", Action::DefaultModel),
        ("add-provider", Action::Provider(None)),
        ("provider-actions", Action::ProviderMenu("local".into())),
        ("edit-provider", Action::Provider(Some("local".into()))),
        ("remove-provider", Action::Delete("local".into(), None)),
        ("add-model", Action::Model("local".into(), None)),
        ("edit-model", Action::Model("local".into(), Some("gpt-6.2-sol".into()))),
        ("remove-model", Action::Delete("local".into(), Some("gpt-6.2-sol".into()))),
    ] {
        modal(&mut app, dir, name, action);
    }
    app.local_done(Reply::Discovery("local".into(), cfg["providers"]["local"].clone(), discovery(), None));
    pair(&mut app, dir, "sync-models");
    app.close_dialog();
    for (step, name) in ["connect-target", "connect-models", "connect-access", "connect-review"].into_iter().enumerate()
    {
        app.connect_fixture(
            KeyList {
                file: Some("/home/operator/.config/model-gateway/keys.json".into()),
                from_gateway: true,
                keys: vec![],
            },
            step,
        );
        assert!(app.dialog.is_some());
        pair(&mut app, dir, name);
        app.close_dialog();
        let _ = app.take_local_jobs();
    }
    app.connect_fixture(KeyList { file: None, from_gateway: true, keys: vec![] }, 2);
    emit(&mut app, Action::ReplaceCredential);
    emit(&mut app, Action::Submit);
    pair(&mut app, dir, "connect-review-replacement");
    app.close_dialog();
    let _ = app.take_local_jobs();

    app.connect_fixture(KeyList { file: None, from_gateway: true, keys: vec![] }, 3);
    app.connection_origin_fixture("https://fixture.example.invalid/v1");
    pair(&mut app, dir, "connect-review-origin");
    app.close_dialog();
    let _ = app.take_local_jobs();
    app.connect_fixture(KeyList { file: None, from_gateway: true, keys: vec![] }, 3);
    emit(&mut app, Action::ConnectDiff);
    pair(&mut app, dir, "connect-field-review");
    app.close_dialog();
    let _ = app.take_local_jobs();

    let mut connected = app.studio.draft.clone().unwrap();
    let initial_revision = connected.snapshot(local::LocalFile::OpenCode).unwrap().revision.clone();
    let draft_provider = &mut connected.opencode_mut()["providers"]["local"]["models"];
    draft_provider["haiku"] = json!({"name":"Haiku","limit":{"context":1000000,"output":128000}});
    let report = connected.save(&schema).unwrap();
    let revisions =
        [local::LocalFile::OpenCode, local::LocalFile::Workers].map(|file| &connected.snapshot(file).unwrap().revision);
    let receipt = serde_json::from_value(json!({
        "provider":"local", "key_label":"opencode", "key_id":"4e81aa03",
        "created":true, "connected":true, "restore_provider":true, "endpoint":ENDPOINT,
        "baseline":report.opencode.as_ref().unwrap().backup,
        "baseline_revision":initial_revision, "revisions":revisions
    }))
    .unwrap();
    app.local_done(Reply::Connected(Ok((
        connected,
        local::ConnectOutcome {
            provider: "local".into(),
            key_id: "4e81aa03".into(),
            report,
            reused: false,
            receipt: Box::new(receipt),
        },
    ))));
    pair(&mut app, dir, "connection-saved");
    emit(&mut app, Action::UndoConnect);
    settle_fixture_jobs(&mut app);
    pair(&mut app, dir, "undo-connection");
    app.close_dialog();
    save_json(&config, &cfg);
    let restored = LocalDraft::open(paths.clone()).unwrap();
    app.local_done(Reply::ConnectionUndone(Ok((restored, Some("Administrator connection unavailable.".into())))));
    pair(&mut app, dir, "revocation-pending");
    app.close_dialog();
    app.local_done(Reply::ConnectionUndone(Ok((LocalDraft::open(paths.clone()).unwrap(), None))));
    app.toasts.clear();

    app.show(Page::Agents);
    let _ = app.take_local_jobs();
    pair(&mut app, dir, "agents");
    for (name, action) in [
        ("default-agent-picker", Action::DefaultAgent),
        ("new-agent", Action::Agent(None, None)),
        ("agent-actions", Action::AgentMenu("review-sol".into())),
        ("edit-agent", Action::Agent(Some("review-sol".into()), None)),
        ("import-agents", Action::ImportAgents),
        ("remove-agent", Action::DeleteAgent("review-sol".into())),
        ("create-agent-and-worker", Action::Agent(None, Some("local/gpt-6.2-sol".into()))),
    ] {
        modal(&mut app, dir, name, action);
    }

    app.show(Page::Configuration);
    pair(&mut app, dir, "configuration-context");
    emit(&mut app, Action::ConfigTab(1));
    pair(&mut app, dir, "configuration-all-settings");
    modal(&mut app, dir, "schema-add-field", Action::SchemaAdd(String::new()));
    emit(&mut app, Action::SchemaOpen(SchemaScope::Agent("review-sol".into())));
    emit(&mut app, Action::SchemaNode("/permissions".into()));
    pair(&mut app, dir, "schema-permissions");
    emit(&mut app, Action::SchemaNode("/permissions/0".into()));
    modal(&mut app, dir, "schema-edit-value", Action::SchemaNode("/permissions/0/effect".into()));
    modal(&mut app, dir, "schema-remove-field", Action::SchemaRemove("/permissions/0/effect".into()));
    emit(&mut app, Action::SchemaOpen(SchemaScope::Model("local".into(), "gpt-6.2-sol".into())));
    modal(&mut app, dir, "schema-custom-field", Action::SchemaCustom("/settings".into()));
    emit(&mut app, Action::ConfigTab(2));
    pair(&mut app, dir, "configuration-raw");
    app.studio.areas.insert(2, mdshared_ui::textarea::TextArea::with_text("{\n  \"logLevel\": \"DEBUG\"\n}"));
    app.show(Page::Workers);
    pair(&mut app, dir, "unapplied-raw-navigation");
    app.close_dialog();
    emit(&mut app, Action::ReviewSave);
    pair(&mut app, dir, "unapplied-raw-save");
    emit(&mut app, Action::ResolveRaw(false));
    emit(&mut app, Action::ConfigTab(0));
    app.local_done(Reply::Active(None));
    pair(&mut app, dir, "restart-opencode");
    app.close_dialog();

    app.show(Page::Workers);
    app.studio.auth = Some(sign_ins());
    app.local_done(Reply::AntigravityModels(Ok(Some(["Low", "Medium", "High", "Xhigh"].into_iter()
        .map(|level| (format!("gemini-4-hydrogen-{}", level.to_ascii_lowercase()), format!("Gemini 4 Hydrogen ({level})")))
        .collect()))));
    let quota_file = work.join("quota.json");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    save_json(&quota_file, &json!({
        "codex/pro": {"readAt": now, "windows": [quota_window("weekly", 0.54)]},
        "claude": {"readAt": now, "windows": [quota_window("5-hour", 0.12)]},
        "antigravity/gemini": {"readAt": now, "windows": [quota_window("weekly", 0.836)]},
    }));
    app.local_done(Reply::WorkerQuota(quota_file.clone(), local::WorkerQuotas::read(quota_file)));
    app.show(Page::Home);
    pair(&mut app, dir, "connections");
    for view in [ConnectionView::Workers, ConnectionView::Agents, ConnectionView::Models] {
        assert!(app.hits.iter().any(|(_, act)| act == &Act::Studio(Action::Connections(view))));
    }
    assert!(app.hits.iter().any(|(_, act)| act == &Act::Studio(Action::OpenCodeMcp)));
    assert!(app.hits.iter().any(|(_, act)| act == &Act::Studio(Action::Worker(Some("gateway-reviewer".into())))));
    emit(&mut app, Action::Connections(ConnectionView::Agents));
    pair(&mut app, dir, "connections-agents");
    emit(&mut app, Action::Connections(ConnectionView::Models));
    pair(&mut app, dir, "connections-models");
    emit(&mut app, Action::Connections(ConnectionView::Workers));
    app.show(Page::Workers);
    pair(&mut app, dir, "workers");
    assert!(app.hits.iter().any(|(_, act)| act == &Act::Studio(Action::WorkerDefaults)));
    assert!(!app.hits.iter().any(|(_, act)| act == &Act::Studio(Action::ClaudeMode)));
    emit(&mut app, Action::WorkerDefaults);
    pair(&mut app, dir, "worker-settings");
    for action in [Action::ClaudeMode, Action::OpenCodeMcp] {
        assert!(app.hits.iter().any(|(_, act)| act == &Act::Studio(action.clone())));
    }
    modal(&mut app, dir, "opencode-mcp", Action::OpenCodeMcp);
    modal(&mut app, dir, "claude-mode", Action::ClaudeMode);
    modal(&mut app, dir, "edit-antigravity-worker", Action::Worker(Some("agy-reviewer".into())));
    super::shot_sized(&mut app, dir, "worker-sign-ins", 1240.0, 820.0);
    app.scroll[Page::Workers.index()] = 385.0;
    super::shot_sized(&mut app, dir, "worker-sign-ins-min", 880.0, 560.0);
    app.scroll[Page::Workers.index()] = 0.0;
    for (name, action) in [
        ("default-worker-picker", Action::DefaultWorker),
        ("default-context-cap", Action::DefaultMaxContext),
        ("new-worker", Action::Worker(None)),
        ("worker-actions", Action::WorkerMenu("gateway-reviewer".into())),
        ("edit-worker", Action::Worker(Some("gateway-reviewer".into()))),
        ("edit-codex-worker", Action::Worker(Some("gpt-6.2-sol".into()))),
        ("remove-worker", Action::DeleteWorker("gateway-reviewer".into())),
        ("worker-api-key", Action::AuthKey("deepseek".into())),
        ("worker-sign-in", Action::AuthTerminal("deepseek".into(), false)),
        ("worker-sign-out", Action::AuthTerminal("deepseek".into(), true)),
    ] {
        modal(&mut app, dir, name, action);
    }

    app.show(Page::Bridge);
    pair(&mut app, dir, "bridge");
    modal(&mut app, dir, "bridge-setup", Action::BridgeSetup);

    app.show(Page::Overview);
    for (name, w, h) in [("model-discovery", 1240.0, 820.0), ("model-discovery-min", 880.0, 560.0)] {
        super::shot_sized(&mut app, dir, name, w, h);
        app.scroll[Page::Overview.index()] = 770.0;
        super::shot_sized(&mut app, dir, name, w, h);
        for provider in ["Claude", "Codex", "Antigravity"] {
            assert!(app.hits.iter().any(|(_, a)| matches!(a, Act::Discovery("approve", p, _) if p == provider)));
        }
    }
    app.scroll[Page::Overview.index()] = 0.0;
    let target = RouteTarget::Worker("gateway-reviewer".into());
    modal(&mut app, dir, "test-route", Action::TestRoute(Some(target.clone())));
    app.running_route_fixture(target.clone());
    assert!(!app.request_local_exit());
    pair(&mut app, dir, "test-route-exit");
    app.close_dialog();
    let report = RouteReport {
        stages: [
            ("Bridge list", "14:32:12.042", 42),
            ("Worker started", "14:32:12.186", 186),
            ("OpenCode resolved local/gpt-6.2-sol", "14:32:12.419", 419),
            ("Gateway run 8a21ce04", "14:32:12.581", 581),
            ("Reply “OK”", "14:32:14.304", 2304),
        ]
        .into_iter()
        .map(|(name, observed, elapsed_ms)| RouteStage {
            name: name.into(),
            observed: observed.into(),
            elapsed_ms,
            passed: true,
        })
        .collect(),
        result: Some(Ok(())),
        job: Some("job_fixture_1-route-test".into()),
        run: Some("8a21ce04".into()),
        key: None,
    };
    app.test_route_fixture(target, report);
    pair(&mut app, dir, "test-route-result");
    emit(&mut app, Action::ViewTestJob);
    pair(&mut app, dir, "test-worker-job");
    app.close_dialog();
    app.test_route_fixture(
        RouteTarget::Gateway("local".into(), "sonnet".into()),
        RouteReport {
            stages: vec![RouteStage {
                name: "Inference response".into(),
                observed: "14:32:19.812".into(),
                elapsed_ms: 238,
                passed: false,
            }],
            result: Some(Err("Claude login reached a usage limit. Reset time unavailable.".into())),
            ..Default::default()
        },
    );
    pair(&mut app, dir, "test-route-rate-limited");
    app.close_dialog();

    app.show(Page::Workers);
    let draft = app.studio.draft.as_mut().unwrap();
    draft.opencode_mut()["compaction"]["auto"] = false.into();
    draft.opencode_mut()["agents"]["review-sol"]["permissions"][0]["effect"] = "ask".into();
    draft.workers_mut()["default"] = "gateway-reviewer".into();
    pair(&mut app, dir, "workers-unsaved");
    emit(&mut app, Action::ReviewSave);
    settle_fixture_jobs(&mut app);
    pair(&mut app, dir, "review-save");
    app.close_dialog();
    modal(&mut app, dir, "discard-draft", Action::DiscardDraft);
    assert!(!app.request_local_exit());
    pair(&mut app, dir, "unsaved-close");
    app.close_dialog();
    let mut external = cfg.clone();
    external["compaction"]["auto"] = Value::Null;
    external["agents"]["review-sol"]["permissions"][0]["effect"] = "allow".into();
    save_json(&config, &external);
    app.local_tick();
    settle_fixture_jobs(&mut app);
    modal(&mut app, dir, "external-conflict", Action::CompareDisk);
    app.show(Page::Keys);
    app.dialog = Some(Dialog::Secret {
        made: MadeKey {
            key: "synthetic key never sent to a gateway".into(),
            label: "opencode".into(),
            expires: None,
            note: "The managed credential file was not updated. The new key is available here to copy.".into(),
        },
        copied: None,
        revealed: false,
    });
    pair(&mut app, dir, "rotated-key-masked");
    write_shot_index(dir);
}

fn write_shot_index(dir: &Path) {
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".png"))
        .collect();
    files.sort();
    let list = files
        .into_iter()
        .map(|file| format!("{}  {file}", if file.ends_with("-min.png") { "880×560" } else { "1240×820" }))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(dir.join("screenshots.txt"), list + "\n").unwrap();
    println!("Rendered isolated local pages and dialogs to {}", dir.display());
}

fn render_agent_ux(app: &mut App, dir: &Path) {
    const DESC: u16 = 34;
    const PRESET: u16 = 44;
    const EXACT_RULES: u16 = 42;
    const APPEARANCE: u16 = 41;
    const WORKER_OVERRIDES: u16 = 70;
    app.show(Page::Agents);
    pair(app, dir, "agents");
    for action in [Action::OfferAgent("gpt-6.2-astra".into()), Action::OpenAgentWorker("gateway-reviewer".into())] {
        assert!(app.hits.iter().any(|(_, hit)| hit == &Act::Studio(action.clone())), "Missing narrow hit {action:?}");
    }
    modal(app, dir, "new-agent", Action::Agent(None, None));
    emit(app, Action::Agent(None, None));
    app.set_field_text(FieldId::Studio(DESC), "Summarize risks in the next release.");
    app.local_field_edited(FieldId::Studio(DESC));
    emit(app, Action::PickField(PRESET));
    emit(app, Action::Pick(1));
    pair(app, dir, "new-agent-preset-confirm");
    for choice in [true, false] {
        assert!(
            app.hits.iter().any(|(_, hit)| *hit == Act::Studio(Action::ResolveAgentPreset(choice))),
            "The preset confirmation must fit at minimum window size"
        );
    }
    app.close_dialog();
    modal(app, dir, "edit-custom-agent", Action::Agent(Some("review-sol".into()), None));
    app.show(Page::Models);
    pair(app, dir, "models-providers");
    modal(app, dir, "create-from-model", Action::Agent(None, Some("local/gpt-6.2-sol".into())));
    app.show(Page::Agents);
    emit(app, Action::Agent(None, Some("local/gpt-6.2-sol".into())));
    emit(app, Action::PickField(PRESET));
    pair(app, dir, "start-from-presets");
    emit(app, Action::Pick(1));
    pair(app, dir, "read-only-reviewer");
    app.scroll_studio_dialog(f32::NEG_INFINITY);
    super::shot_sized(app, dir, "reviewer-worker-settings-min", 880.0, 560.0);
    super::shot_sized(app, dir, "reviewer-worker-settings", 1240.0, 820.0);
    app.scroll_studio_dialog(f32::INFINITY);
    emit(app, Action::Toggle(EXACT_RULES));
    app.scroll_studio_dialog(-320.0);
    pair(app, dir, "exact-permission-rules");
    app.scroll_studio_dialog(-210.0);
    pair(app, dir, "exact-rule-effect");
    app.close_dialog();
    for (index, name) in [(2, "researcher"), (3, "cargo-test-runner")] {
        emit(app, Action::Agent(None, Some("local/gpt-6.2-sol".into())));
        emit(app, Action::PickField(PRESET));
        emit(app, Action::Pick(index));
        pair(app, dir, name);
        app.close_dialog();
    }
    emit(app, Action::Agent(Some("review-sol".into()), None));
    emit(app, Action::Toggle(APPEARANCE));
    pair(app, dir, "edit-agent-appearance-top");
    app.scroll_studio_dialog(f32::NEG_INFINITY);
    super::shot_sized(app, dir, "edit-agent-appearance-min", 880.0, 560.0);
    super::shot_sized(app, dir, "edit-agent-appearance", 1240.0, 820.0);
    app.close_dialog();
    app.show(Page::Workers);
    pair(app, dir, "workers");
    emit(app, Action::Worker(Some("gateway-reviewer".into())));
    emit(app, Action::Toggle(WORKER_OVERRIDES));
    pair(app, dir, "worker-model-and-effort");
    app.close_dialog();
    app.show(Page::Configuration);
    pair(app, dir, "context");
    emit(app, Action::WorkerService(true));
    pair(app, dir, "context-personal-worker-service");
}

fn status() -> Status {
    Status {
        conn: Conn::Up,
        problem: None,
        gateway: Some(Running {
            version: "0.1.0".into(),
            version_note: None,
            pid: 123,
            listen: ENDPOINT.into(),
            uptime_secs: 920,
            draining: false,
            slots: Slots { max: 8, free: 6, in_use: 2, ..Default::default() },
            waiting_for_tools: 1,
            idle: 0,
            requests: 64,
            runs_started: 40,
            busy_429: 0,
            errors: BTreeMap::new(),
            run_ends: BTreeMap::new(),
            diagnostics: None,
            locked_addresses: 0,
            models: MODELS.into_iter().map(str::to_owned).collect(),
            discovery: Some(model_gateway::panel::Discovery {
                enabled: true,
                scanning: false,
                checked: Some(1797768000),
                failed: Vec::new(),
                candidates: BTreeMap::from([
                    ("Antigravity".into(), vec!["gemini-helium".into()]),
                    ("Claude".into(), vec!["claude-haiku-5-5".into()]),
                    ("Codex".into(), vec!["gpt-6.3-astra".into()]),
                ]),
            }),
            keys: KeyCounts { required: true, named_live: 2, ..Default::default() },
            public: Public { configured: true, ..Default::default() },
            runs: vec![],
            limits: BTreeMap::new(),
            live_limits: vec![],
            config: GatewayConfig {
                host: "192.168.1.3".into(),
                port: 18090,
                codex_models: MODELS[5..].iter().map(|s| (*s).into()).collect(),
                ..Default::default()
            },
        }),
    }
}

fn save_json(path: &Path, value: &Value) {
    fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
}
fn quota_window(name: &str, remaining: f64) -> Value {
    json!({"name": name, "remaining": remaining, "resetsAt": 4102444800u64, "rejected": false,
        "resetLabel": if name == "5-hour" { "18:00" } else { "Dec 20" }})
}

fn emit(app: &mut App, a: Action) {
    app.activate(Act::Studio(a));
}
fn pair(app: &mut App, dir: &Path, name: &str) {
    super::shot_sized(app, dir, name, 1240.0, 820.0);
    super::shot_sized(app, dir, &format!("{name}-min"), 880.0, 560.0);
}
fn modal(app: &mut App, dir: &Path, name: &str, a: Action) {
    emit(app, a);
    assert!(app.dialog.is_some(), "{name} opened");
    pair(app, dir, name);
    app.close_dialog();
}
fn settle_fixture_jobs(app: &mut App) {
    for task in app.take_local_jobs() {
        app.local_done(task());
    }
}
