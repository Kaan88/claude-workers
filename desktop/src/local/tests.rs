use super::*;
use serde_json::{json, Value};
use std::{fs, sync::LazyLock};

static SCHEMA: LazyLock<ConfigSchema> = LazyLock::new(|| ConfigSchema::bundled().unwrap());

fn check(value: &Value) {
    let errors = SCHEMA.validate(value);
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn agent_offer_is_atomic_and_keeps_other_workers() {
    let folder = tempfile::tempdir().unwrap();
    let home = folder.path();
    let mut draft = LocalDraft::open(LocalPaths::for_home(home, home)).unwrap();
    let mut agent = json!({"model":"local/sol","mode":"subagent"});
    assert!(put_agent(&mut draft, None, "review", agent.clone(), Some(("reviewer", true))).is_err());
    assert!(draft.opencode()["agents"].get("review").is_none());
    set_edit_policy(&mut agent, EditPolicy::Deny);
    put_agent(&mut draft, None, "review", agent.clone(), Some(("reviewer", true))).unwrap();
    put_agent(&mut draft, Some("review"), "renamed", agent, None).unwrap();
    assert_eq!(draft.workers()["workers"]["reviewer"]["agent"], "renamed");
    assert_eq!(effective_default_worker(draft.workers()), Some("deepseek-flash"));
}

#[test]
fn schema_edits_handle_escaped_fields_and_reorder_arrays() {
    let folder = tempfile::tempdir().unwrap();
    let mut draft = LocalDraft::open(LocalPaths::for_home(folder.path(), folder.path())).unwrap();
    let path = field_pointer("", "section/~private");
    draft.set_schema_field(&path, json!([true, false])).unwrap();
    draft.add_schema_item(&path, json!(3)).unwrap();
    let first = field_pointer(&path, "0");
    assert!(draft.move_schema_item(&first, -1).is_err());
    draft.move_schema_item(&first, 1).unwrap();
    draft.remove_schema_field(&first).unwrap();
    assert_eq!(draft.opencode().pointer(&path), Some(&json!([true, 3])));
}

#[test]
fn worker_route_uses_override_before_agent_and_preserves_default_on_rename() {
    let config = json!({
        "providers":{"local":{"settings":{"baseURL":"http://localhost:18090/v1/"}}},
        "agents":{"review":{"model":"local/sonnet#low"}},
    });
    let worker = json!({"runs":"opencode","agent":"review","model":"local/gpt-6.2-sol","effort":"high"});
    let route = resolve_worker_route(&config, &worker, Some("http://localhost:18090/v1"));
    assert_eq!((&*route.model, &*route.effort, &*route.account), ("local/gpt-6.2-sol", "high", "Server Codex"));
    let mut file = json!({"default":"old","workers":{"old":worker}});
    let entry = file["workers"]["old"].clone();
    put_worker(&mut file, Some("old"), "new", entry).unwrap();
    assert_eq!(default_worker(&file), Some("new"));
}

#[test]
fn review_redacts_keys_and_rebase_keeps_disjoint_changes() {
    let folder = tempfile::tempdir().unwrap();
    let paths = LocalPaths::for_home(folder.path(), folder.path());
    std::fs::create_dir_all(paths.opencode.parent().unwrap()).unwrap();
    std::fs::write(
        &paths.opencode,
        r#"{"theme":"light","providers":{"local":{"settings":{"apiKey":"test-original"}}}}"#,
    )
    .unwrap();
    let mut ours = LocalDraft::open(paths.clone()).unwrap();
    ours.opencode_mut()["theme"] = json!("dark");
    ours.opencode_mut()["providers"]["local"]["settings"]["apiKey"] = json!("test-replacement");
    let review = ours.review_changes(LocalFile::OpenCode);
    assert!(review.iter().any(|change| change.proposed == "Protected value"));
    assert!(!review.iter().any(|change| change.proposed.contains("test-replacement")));
    std::fs::write(
        &paths.opencode,
        r#"{"theme":"system","logLevel":"DEBUG","providers":{"local":{"settings":{"apiKey":"test-original"}}}}"#,
    )
    .unwrap();
    assert!(ours.changed_on_disk().unwrap());
    let latest = LocalDraft::open(paths).unwrap();
    let (merged, conflicts) = ours.rebase(latest, &[0].into_iter().collect());
    assert_eq!(conflicts.len(), 1);
    assert_eq!(merged.opencode()["theme"], "dark");
    assert_eq!(merged.opencode()["logLevel"], "DEBUG");
    assert_eq!(merged.opencode()["providers"]["local"]["settings"]["apiKey"], "test-replacement");
}

#[test]
fn gateway_adopts_unique_normalized_endpoint_and_refuses_collisions() {
    let write = |config: &mut Value| {
        write_gateway_provider(
            config,
            GatewayProvider {
                url: "HTTP://Gateway.Example:80/v1/",
                id: None,
                display_name: "Gateway",
                key_reference: "{env:FIXTURE_KEY}",
                model_ids: &["sonnet"],
            },
        )
    };
    let mut config = json!({"providers": {
        "configured": {"settings":{"baseURL":"http://gateway.example/v1"}},
        "home-gateway": {"settings":{"baseURL":"http://another.example/v1"}}
    }});
    let home = config["providers"]["home-gateway"].clone();
    assert_eq!(write(&mut config).unwrap().id, "configured");
    assert_eq!(config["providers"]["home-gateway"], home);
    assert_eq!(config["providers"]["configured"]["settings"]["apiKey"], "{env:FIXTURE_KEY}");

    let mut ambiguous = json!({"providers":{
        "a":{"settings":{"baseURL":"http://gateway.example/v1"}},
        "b":{"settings":{"baseURL":"http://GATEWAY.EXAMPLE:80/v1//"}}
    }});
    let before = ambiguous.clone();
    assert!(write(&mut ambiguous).unwrap_err().contains("Several providers match"));
    assert_eq!(ambiguous, before);

    let mut collision = json!({"providers":{"home-gateway":home}});
    let before = collision.clone();
    assert!(write(&mut collision)
        .unwrap_err()
        .contains("home-gateway provider already points to a different endpoint"));
    assert_eq!(collision, before);
}

#[test]
fn raw_editor_rejects_stale_draft_revisions() {
    let dir = tempfile::tempdir().unwrap();
    let mut draft = LocalDraft::open(LocalPaths::for_home(dir.path(), dir.path())).unwrap();
    *draft.opencode_mut() = json!({"snapshots":false});
    let raw = draft.raw_editor();
    draft.opencode_mut()["model"] = json!("p/m");
    let error = raw.apply(&mut draft, r#"{"snapshots":true}"#).unwrap_err();
    assert_eq!(error, "The configuration changed since you opened Raw JSON; reopen it.");
    assert_eq!(draft.opencode(), &json!({"snapshots":false,"model":"p/m"}));
    draft.raw_editor().apply(&mut draft, r#"{"snapshots":true,"model":"p/m"}"#).unwrap();
    assert_eq!(draft.opencode()["snapshots"], true);
}

#[test]
fn desktop_and_bridge_share_agent_admission_and_read_only_worker_fixtures() {
    let cases: Vec<Value> = serde_json::from_str(include_str!("../../../test/agent-permission-fixtures.json")).unwrap();
    for case in cases {
        let name = &case["name"];
        assert_eq!(bridge_guarded_agent(&case["agent"]), case["guarded"] == true, "{name}");
        assert_eq!(worker_declines_edits(&case["worker"], true), case["declinesEditJob"] == true, "{name}");
        assert!(!worker_declines_edits(&case["worker"], false), "{name}");
    }
}

#[test]
fn permission_preview_updates_scoped_rules_and_distinguishes_the_three_contexts() {
    let mut a = json!({"permissions":[
        {"action":"edit","resource":"*","effect":"ask"},
        {"action":"shell","resource":"*","effect":"ask"}
    ]});
    let before = permission_preview(&json!({}), &a, &json!({}));
    assert!(before[0].1.contains("Edits, Shell — blocked"));
    assert!(before[1].1.contains("Edits, Shell — can run with automatic approval"));
    assert!(before[2].1.contains("Edits, Shell — asks first"));
    a["permissions"]
        .as_array_mut()
        .unwrap()
        .push(json!({"action":"shell","resource":"git status --short","effect":"allow"}));
    let after = permission_preview(&json!({}), &a, &json!({"readOnly": true}));
    assert!(after[0].1.contains("git status --short — runs automatically"));
    assert!(after[0].1.contains("Edits, Shell — blocked"));
    assert!(after[1].1.contains("declines before launch"));
    assert!(after[2].1.contains("git status --short — runs automatically"));
    a["permissions"]
        .as_array_mut()
        .unwrap()
        .push(json!({"action":"shell","resource":"git status --short","effect":"deny"}));
    let latest = permission_preview(&json!({}), &a, &json!({}));
    assert!(latest[0].1.contains("git status --short — blocked"));
    assert!(!latest[0].1.contains("git status --short — runs automatically"));
}

#[test]
fn a_narrower_later_pattern_does_not_hide_a_scoped_allow() {
    let agent = json!({"permissions":[
        {"action":"read","resource":"*","effect":"ask"},
        {"action":"read","resource":"docs/*","effect":"allow"},
        {"action":"read","resource":"docs/?","effect":"deny"}
    ]});
    let preview = permission_preview(&Value::Null, &agent, &Value::Null);
    assert!(preview[2].1.contains("Read docs/* — runs automatically"));
    assert!(preview[2].1.contains("Read docs/? — blocked"));
}

#[test]
fn legacy_permissions_follow_opencode_order_and_admit_guarded_workers() {
    let agent = json!({"permission":{
        "edit":"ask", "bash":{"*":"ask", "git status *":"allow"}, "task":"deny",
        "apply_patch":{"*.lock":"deny"}, "experimental_image_generate":"allow",
        "experimental_video_generate":"ask", "read":{"z*":"allow","2":"deny","1":"ask","a*":"deny"}
    }});
    assert_eq!(
        ordered_permissions(&agent).unwrap().as_ref(),
        json!([
            {"action":"edit","resource":"*","effect":"ask"},
            {"action":"shell","resource":"*","effect":"ask"},
            {"action":"shell","resource":"git status *","effect":"allow"},
            {"action":"subagent","resource":"*","effect":"deny"},
            {"action":"edit","resource":"*.lock","effect":"deny"},
            {"action":"generate_image","resource":"*","effect":"allow"},
            {"action":"generate_video","resource":"*","effect":"ask"},
            {"action":"read","resource":"1","effect":"ask"},
            {"action":"read","resource":"2","effect":"deny"},
            {"action":"read","resource":"z*","effect":"allow"},
            {"action":"read","resource":"a*","effect":"deny"}
        ])
        .as_array()
        .unwrap()
    );
    assert_eq!(
        ordered_permissions(&json!({"tools":{"write":false,"bash":true},"permission":{"edit":"ask","bash":"deny"}}))
            .unwrap()
            .as_ref(),
        json!([
            {"action":"edit","resource":"*","effect":"ask"}, {"action":"shell","resource":"*","effect":"deny"}
        ])
        .as_array()
        .unwrap()
    );
    assert!(permission_preview(&Value::Null, &agent, &Value::Null)[0].1.contains("git status * — runs automatically"));
    let dir = tempfile::tempdir().unwrap();
    let mut draft = LocalDraft::open(LocalPaths::for_home(dir.path(), dir.path())).unwrap();
    put_agent(&mut draft, None, "legacy", agent.clone(), Some(("legacy", true))).unwrap();
    assert_eq!(draft.opencode()["agents"]["legacy"], agent);
    assert!(bridge_guarded_agent(&json!({"permission":"ask"})));
    assert!(put_agent(&mut draft, None, "allow", json!({"permission":"allow"}), Some(("allow", true))).is_err());
    assert!(permission_preview(&Value::Null, &json!({"permission":{"edit":true}}), &Value::Null)[0]
        .1
        .contains(LEGACY_PERMISSIONS_UNAVAILABLE));
}

#[test]
fn first_workers_save_keeps_the_bridge_fallback_with_or_without_override() {
    let _guard = super::document::SAVE_TEST.lock().unwrap();
    for (overridden, expected) in [(None, "deepseek-flash"), (Some("owner-review"), "owner-review")] {
        let dir = tempfile::tempdir().unwrap();
        let paths = LocalPaths::from_env(dir.path().into(), |key| {
            (key == "WORKERS_OPENCODE_AGENT").then(|| overridden.map(Into::into)).flatten()
        });
        fs::create_dir_all(paths.legacy_workers.parent().unwrap()).unwrap();
        fs::write(&paths.legacy_workers, r#"{"workers":{"writer":{"model":"opus"}}}"#).unwrap();
        let mut draft = LocalDraft::open(paths.clone()).unwrap();
        assert!(draft.opencode().get("agents").is_none());
        assert_eq!(effective_default_worker(draft.workers()), Some(expected));
        draft.save_imported_workers();
        draft.save(&SCHEMA).unwrap();
        assert!(paths.workers.is_file());
        draft.reload().unwrap();
        assert_eq!(effective_default_worker(draft.workers()), Some(expected));
        assert_eq!(draft.workers()["workers"][expected]["agent"], expected);
        assert_eq!(draft.workers()["workers"]["writer"]["model"], "opus");
    }
}

#[test]
fn provider_and_model_renames_keep_jsonc_keys_in_place() {
    let input = r#"{
  "providers": {
    "before": {},
    // Annotate the provider
    "old": {
      "models": {
        "first": {},
        // Annotate the model
        "original": {
          // Preserve settings for this model
          "name": "Handwritten"
        },
        "last": {}
      }
    },
    "after": {}
  }
}"#;
    let mut config = decode_jsonc(input).unwrap();
    rename_provider(&mut config, "old", "new").unwrap();
    rename_model(&mut config, "new", "original", "renamed").unwrap();
    let output = patch_jsonc(input, &config).unwrap();
    assert_eq!(decode_jsonc(&output).unwrap(), config);
    for (left, right) in
        [("\"before\"", "\"new\""), ("\"new\"", "\"after\""), ("\"first\"", "\"renamed\""), ("\"renamed\"", "\"last\"")]
    {
        assert!(output.find(left).unwrap() < output.find(right).unwrap());
    }
    assert!(output.contains("// Annotate the provider\n    \"new\""));
    assert!(output.contains("// Annotate the model\n        \"renamed\""));
    assert!(output.contains("// Preserve settings for this model"));
    assert_eq!(config["providers"]["new"]["models"]["renamed"]["modelID"], "original");
}

#[test]
fn raw_editor_masks_tls_and_sensitive_headers_and_restores_paths() {
    let dir = tempfile::tempdir().unwrap();
    let mut draft = LocalDraft::open(LocalPaths::for_home(dir.path(), dir.path())).unwrap();
    let config = json!({"providers":{"p":{
        "settings":{"tls":{"key":"{file:private.pem}","passphrase":"private-phrase","cert":"public-pem"}},
        "headers":{"X-Key":"private-key","X-Custom-AUTH":"private-auth","X-Token":"private-token",
            "X-Secret":"private-secret","X-Password":"private-password","Ocp-Apim-Subscription":"private-subscription",
            "X-Trace":"public-trace"}
    }}});
    *draft.opencode_mut() = config.clone();
    let raw = draft.raw_editor();
    assert!(!raw.text.contains("private-") && !raw.text.contains("private.pem"));
    assert!(raw.text.contains("public-trace") && raw.text.contains("public-pem"));
    assert!(raw.apply(&mut draft, &raw.text.replace("X-Key", "X-Renamed")).unwrap_err().contains("protected value"));
    raw.apply(&mut draft, &raw.text).unwrap();
    assert_eq!(draft.opencode(), &config);

    let field = SCHEMA.fields("", &config, "Configuration").unwrap();
    let find = |path: &str| {
        fn get<'a>(node: &'a SchemaField, path: &str) -> Option<&'a SchemaField> {
            if node.path == path {
                return Some(node);
            }
            node.children.iter().find_map(|child| get(child, path))
        }
        get(&field, path).unwrap().sensitive
    };
    assert!(find("/providers/p/settings/tls/key"));
    assert!(find("/providers/p/headers/Ocp-Apim-Subscription"));
    assert!(!find("/providers/p/headers/X-Trace"));
}

#[test]
fn alternate_probe_blocks_url_credentials_and_diffs_redact_them() {
    for url in [
        "http://192.0.2.1:1234/v1?secret=query",
        "http://192.0.2.1:1234/v1?",
        "http://owner:private@192.0.2.1:1234/v1",
        "http://@192.0.2.1:1234/v1",
    ] {
        assert!(local_twin(url).is_none());
        assert!(find_local_twin(&json!({"settings":{"baseURL":url}})).is_none());
    }
    let mut config = json!({"providers":{"manual":{"settings":{
        "baseURL":"http://owner:private@old.example/v1?token=old-secret"
    }}}});
    let report = write_gateway_provider(
        &mut config,
        GatewayProvider {
            url: "http://new.example/v1?token=new-secret",
            id: Some("manual"),
            display_name: "Gateway",
            key_reference: "{env:FIXTURE_KEY}",
            model_ids: &["sonnet"],
        },
    )
    .unwrap();
    let diff = report.differences.iter().find(|diff| diff.path.ends_with("/baseURL")).unwrap();
    assert_eq!(diff.kept, "http://old.example/v1");
    assert_eq!(diff.proposed, "http://new.example/v1");
    assert_eq!(
        config["providers"]["manual"]["settings"]["baseURL"],
        "http://owner:private@old.example/v1?token=old-secret"
    );
}

#[test]
fn inserting_first_opencode_worker_pins_the_existing_effective_default() {
    let original = json!({"workers":{"disabled":{"runs":"claude","model":"sonnet","disabled":true},
        "writer":{"runs":"claude","model":"sonnet"}}});
    for path in ["gateway", "add", "offer"] {
        let mut workers = original.clone();
        assert_eq!(effective_default_worker(&workers), Some("writer"));
        match path {
            "gateway" => write_agent_worker(&mut workers, "review", "review", true).unwrap(),
            "add" => add_worker(&mut workers, "review", json!({"runs":"opencode","agent":"review"})).unwrap(),
            _ => assert_eq!(offer_agent(&mut workers, "review", &json!({})).unwrap(), "review"),
        };
        assert_eq!(default_worker(&workers), Some("writer"));
        assert_eq!(effective_default_worker(&workers), Some("writer"));
    }

    let mut unchanged = json!({"workers":{"review":{"runs":"opencode","agent":"review"}}});
    write_agent_worker(&mut unchanged, "other", "other", true).unwrap();
    assert_eq!(default_worker(&unchanged), None);
    assert_eq!(effective_default_worker(&unchanged), Some("review"));
    let mut empty = json!({"workers":{}});
    write_agent_worker(&mut empty, "review", "review", true).unwrap();
    assert_eq!(default_worker(&empty), None);
    assert_eq!(effective_default_worker(&empty), Some("review"));
}

#[test]
fn context_toggle_restores_plugin_options_and_positions() {
    let dir = tempfile::tempdir().unwrap();
    let mut draft = LocalDraft::open(LocalPaths::for_home(dir.path(), dir.path())).unwrap();
    let config = json!({
        "plugins":["before",{"package":"@cortexkit/opencode-magic-context@1.0.0",
            "options":{"history":45}},"after","@cortexkit/opencode-magic-context@2.0.0"],
        "plugin":[["@cortexkit/opencode-magic-context@3.0.0",{"enabled":true}]],
        "compaction":{"auto":false,"prune":false,"buffer":"30%"}
    });
    *draft.opencode_mut() = config.clone();
    draft.select_context(ContextSelection::Native);
    assert_eq!(draft.opencode(), &json!({"plugins":["before","after"],"compaction":{"auto":true,"buffer":"30%"}}));
    draft.select_context(ContextSelection::Magic);
    assert_eq!(draft.opencode(), &config);
    draft.select_context(ContextSelection::Magic);
    assert_eq!(draft.opencode(), &config);
}

#[test]
fn gateway_agent_respects_legacy_lists_and_ordered_provider_policies() {
    let config = json!({"providers":{"home-gateway":{"models":{"sonnet":{}}}}});
    let model = ModelRef::parse(&json!("home-gateway/sonnet"));
    let check = |settings: Value| {
        let mut cfg = config.clone();
        cfg.as_object_mut().unwrap().extend(settings.as_object().unwrap().clone());
        check_gateway_agent_target(&cfg, &model)
    };
    assert!(check(json!({"enabled_providers":[]})).is_ok());
    assert!(check(json!({"enabled_providers":["other"]})).is_err());
    assert!(check(json!({"enabled_providers":["home-gateway"],"disabled_providers":["home-gateway"]})).is_err());
    let deny = json!({"action":"provider.use","effect":"deny","resource":"home-gatewa?"});
    let allow = json!({"action":"provider.use","effect":"allow","resource":"home-gateway"});
    assert!(check(json!({"experimental":{"policies":[deny]} })).is_err());
    assert!(check(json!({"experimental":{"policies":[deny]},"policies":[allow]})).is_ok());
    assert!(check(json!({"policies":[allow,deny]})).is_err());
    assert!(check(json!({"policies":[deny,allow]})).is_ok());
    assert!(check(json!({"policies":[{"action":"tool.use","effect":"deny","resource":"*"}]})).is_ok());
}

#[test]
fn unknown_gateway_models_get_text_only_without_tool_or_limit_claims() {
    let mut config = json!({});
    let report = write_gateway_provider(
        &mut config,
        GatewayProvider {
            url: "http://gateway.example/v1",
            id: None,
            display_name: "Gateway",
            key_reference: "{env:FIXTURE_KEY}",
            model_ids: &["unknown", "sonnet", "gpt-6.2-sol"],
        },
    )
    .unwrap();
    let models = &config["providers"]["home-gateway"]["models"];
    assert_eq!(report.context_unknown, ["unknown"]);
    assert_eq!(models["unknown"], json!({"name":"unknown","capabilities":{"input":["text"],"output":["text"]}}));
    for model in ["sonnet", "gpt-6.2-sol"] {
        assert_eq!(models[model]["capabilities"], json!({"tools":true,"input":["text","image"],"output":["text"]}));
        assert!(models[model].get("limit").is_some());
    }
}

// core.test.mjs

#[test]
fn edits_preserve_unrelated_jsonc_comments_and_fields() {
    let raw = "{\n // Keep this comment\n \"model\":\"strata/coder\",\n \"providers\":{\"strata\":{\"models\":{\"coder\":{\"limit\":{\"context\":32768,\"output\":4096}}}}},\n \"snapshots\":false,\n}";
    let mut after = decode_jsonc(raw).unwrap();
    after["providers"]["strata"]["models"]["coder"]["limit"]["context"] = 65536.into();
    let out = patch_jsonc(raw, &after).unwrap();
    assert!(out.contains("Keep this comment"));
    assert_eq!(decode_jsonc(&out).unwrap(), after);
    check(&after);
}

#[test]
fn validates_v2_reasoning_limits_variants_and_rejects_bad_values() {
    let mut value = json!({"model":"local/coder","providers":{"local":{
      "package":"@opencode/ai/providers/openai-compatible","settings":{"baseURL":"http://127.0.0.1:1234/v1"},
      "models":{"coder":{"limit":{"context":32768,"output":4096},
        "capabilities":{"reasoning":{"supported":true,"effort":["low","high"]}},
        "variants":[{"id":"deep","settings":{"reasoningEffort":"high"}}]}}
    }}});
    check(&value);
    value["providers"]["local"]["models"]["coder"]["limit"]["context"] = "bad".into();
    let issues = SCHEMA.validate(&value);
    assert!(!issues.is_empty());
    assert!(issues.iter().any(|e| e.path == "/providers/local/models/coder/limit/context"));
}

#[test]
fn removal_and_additions_retain_unaffected_values() {
    let before = json!({"model":"a/b","providers":{"a":{"name":"A","models":{"b":{"name":"B"},"c":{"name":"C"}}}},"snapshots":true});
    let mut after = before.clone();
    after["providers"]["a"]["models"].as_object_mut().unwrap().shift_remove("b");
    after["providers"]["a"]["models"]["d"] = json!({"limit":{"context":16384}});
    after["model"] = "a/d".into();
    let patched = patch_jsonc(&before.to_string(), &after).unwrap();
    assert_eq!(decode_jsonc(&patched).unwrap(), after);
}

#[test]
fn lm_studio_listing_skips_embeddings_and_reads_native_capabilities() {
    let body = json!({"data":[
      {"id":"qwen/qwen3-coder-30b","type":"llm","state":"loaded","max_context_length":262144,"loaded_context_length":32768,"capabilities":["tool_use"]},
      {"id":"gemma-vision","type":"vlm","state":"not-loaded","max_context_length":131072},
      {"id":"nomic-embed","type":"embeddings","state":"not-loaded","max_context_length":2048}
    ]});
    let rows = normalise_listing(&body, true);
    assert_eq!(rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["qwen/qwen3-coder-30b", "gemma-vision"]);
    assert_eq!(rows[0].context, Some(32768));
    assert_eq!(rows[0].loaded, Some(true));
    assert_eq!(rows[0].tools, Some(true));
    assert_eq!(rows[1].vision, Some(true));
    assert_eq!(
        normalise_listing(&json!({"data":[{"id":"x"}]}), false),
        [ServedModel { id: "x".into(), name: "x".into(), ..Default::default() }]
    );
}

#[test]
fn sync_adds_updates_and_flags_missing_models_with_aliases() {
    let mut configured = json!({"coder":{"modelID":"qwen/qwen3-coder-30b","limit":{"context":8192,"output":16384}},"old":{"name":"gone"}});
    let listing = normalise_listing(
        &json!({"data":[
          {"id":"qwen/qwen3-coder-30b","type":"llm","state":"loaded","loaded_context_length":32768,"capabilities":["tool_use"]},
          {"id":"gemma-vision","type":"vlm","state":"not-loaded","max_context_length":131072}
        ]}),
        true,
    );
    let plan = plan_sync(&configured, &listing);
    assert_eq!(plan.add.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["gemma-vision"]);
    assert_eq!(plan.missing, ["old"]);
    assert_eq!(plan.update[0].context, Some((Some(8192), 32768)));
    apply_sync(
        &mut configured,
        &plan,
        &SyncSelection { add: vec!["gemma-vision".into()], update: vec!["coder".into()], remove: vec!["old".into()] },
    )
    .unwrap();
    assert_eq!(configured["coder"]["limit"]["context"], 32768);
    assert_eq!(configured["coder"]["limit"]["output"], 16384);
    assert_eq!(configured["coder"]["capabilities"]["tools"], true);
    assert_eq!(configured["gemma-vision"]["capabilities"]["input"], json!(["text", "image"]));
    assert_eq!(configured["gemma-vision"]["limit"]["context"], 131072);
    assert!(configured.get("old").is_none());
    check(&json!({"providers":{"lmstudio":{"package":"@opencode/ai/providers/openai-compatible",
      "settings":{"baseURL":"http://127.0.0.1:1234/v1"},"models":configured
    }}}));
}

#[test]
fn import_filters_free_models_keeps_newest_and_local_models_and_uses_unique_names() {
    assert!(is_free_model(&json!({"providerID":"opencode","id":"big-pickle-free","cost":[{"input":1}]})));
    assert!(is_free_model(&json!({"providerID":"opencode","id":"x","cost":[{"input":0,"output":0}]})));
    assert!(!is_free_model(&json!({"providerID":"openai","id":"x","cost":[]})));
    assert!(is_local_url("http://127.0.0.1:1234/v1"));
    assert!(!is_local_url("https://api.openai.com/v1"));
    let models = [
        ("anthropic", "claude-opus-4-5-20251101", false, false),
        ("anthropic", "claude-opus-5-5", false, false),
        ("anthropic", "claude-sonnet-5-5", false, false),
        ("opencode", "big-pickle-free", true, false),
        ("lmstudio", "qwen/qwen3.5-9b", false, true),
        ("lmstudio", "qwen/qwen3-4b", false, true),
        ("other", "claude-sonnet-5-5", false, false),
    ]
    .map(|(p, id, free, local)| CatalogModel {
        provider: p.into(),
        id: id.into(),
        free,
        local,
        ..Default::default()
    });
    let c = import_candidates(&models, &json!({"claude-sonnet-5-5":{"model":"anthropic/claude-sonnet-5-5#high"}}));
    assert_eq!(
        c.iter().map(|m| m.reference.as_str()).collect::<Vec<_>>(),
        [
            "anthropic/claude-opus-5-5",
            "anthropic/claude-sonnet-5-5",
            "lmstudio/qwen/qwen3-4b",
            "lmstudio/qwen/qwen3.5-9b",
            "other/claude-sonnet-5-5"
        ]
    );
    assert_eq!(
        c.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
        ["claude-opus-5-5", "claude-sonnet-5-5-2", "qwen3-4b", "qwen3.5-9b", "claude-sonnet-5-5-3"]
    );
    assert_eq!(c.iter().map(|m| m.exists).collect::<Vec<_>>(), [false, true, false, false, false]);
    let agents: serde_json::Map<_, _> = c
        .into_iter()
        .map(|m| (m.name, json!({"model":m.reference,"mode":"all","description":format!("Runs {}",m.label)})))
        .collect();
    check(&json!({"agents":agents}));
}

#[test]
fn restart_dialog_warns_about_silent_service_or_interrupted_sessions() {
    assert!(restart_warning(None).contains("not answering"));
    assert!(restart_warning(Some(0)).contains("No session is working"));
    assert!(restart_warning(Some(1)).starts_with("1 session is working"));
    assert!(restart_warning(Some(7)).starts_with("7 sessions are working"));
}

// forms.test.mjs

fn wrap_model(model: &Value) -> Value {
    let mut provider = new_backend("P", "http://127.0.0.1:1/v1", None);
    provider["models"]["m"] = model.clone();
    json!({"providers":{"p":provider}})
}

#[test]
fn reasoning_auto_off_and_on_with_levels_and_default() {
    let mut m = json!({"name":"x"});
    assert_eq!(Reasoning::of(&m).mode, ReasoningMode::Auto);
    Reasoning {
        mode: ReasoningMode::On,
        levels: vec!["high".into(), "low".into(), "medium".into()],
        default: "medium".into(),
    }
    .apply(&mut m);
    assert_eq!(m["capabilities"]["reasoning"], json!({"supported":true,"effort":["low","medium","high"]}));
    assert_eq!(m["settings"]["reasoningEffort"], "medium");
    check(&wrap_model(&m));
    Reasoning { mode: ReasoningMode::On, levels: vec!["low".into()], default: "medium".into() }.apply(&mut m);
    assert!(m.get("settings").is_none());
    Reasoning { mode: ReasoningMode::Off, levels: vec![], default: "".into() }.apply(&mut m);
    assert_eq!(m["capabilities"]["reasoning"], json!({"supported":false}));
    check(&wrap_model(&m));
    Reasoning { mode: ReasoningMode::Auto, levels: vec![], default: "".into() }.apply(&mut m);
    assert!(m.get("capabilities").is_none());
}

#[test]
fn vision_nested_paths_and_empty_object_cleanup() {
    let mut m = json!({});
    set_vision(&mut m, true);
    assert!(has_vision(&m));
    set_vision(&mut m, false);
    assert_eq!(m["capabilities"]["input"], json!(["text"]));
    set_path(&mut m, &["limit", "context"], Some(json!(32768)));
    assert_eq!(m["limit"]["context"], 32768);
    set_path(&mut m, &["limit", "context"], None);
    assert!(m.get("limit").is_none());
}

#[test]
fn token_shorthand() {
    assert_eq!(parse_tokens("32k"), Some(32768.0));
    assert_eq!(parse_tokens("1m"), Some(1048576.0));
    assert_eq!(parse_tokens("128,000"), Some(128000.0));
    assert_eq!(parse_tokens(""), None);
    assert!(parse_tokens("lots").unwrap().is_nan());
    assert_eq!(format_tokens(Some(262144)), "262,144");
}

#[test]
fn model_refs_ids_local_twin_and_read_only_agents() {
    assert_eq!(
        ModelRef::parse(&json!("lmstudio/qwen/qwen3-coder#high")),
        ModelRef { provider: "lmstudio".into(), model: "qwen/qwen3-coder".into(), variant: "high".into() }
    );
    let ab = ModelRef { provider: "a".into(), model: "b".into(), variant: "".into() };
    assert_eq!(ModelRef::parse(&json!({"providerID":"a","model":"b"})), ab);
    assert_eq!(ab.format(), "a/b");
    assert_eq!(free_id("lmstudio", json!({"lmstudio":1,"lmstudio-2":1}).as_object().unwrap()), "lmstudio-3");
    assert_eq!(local_twin("http://172.16.0.2:1234/v1").as_deref(), Some("http://127.0.0.1:1234/v1"));
    assert_eq!(local_twin("http://127.0.0.1:1234/v1"), None);
    let mut a = json!({"model":"a/b","permissions":[{"action":"skill","resource":"x","effect":"allow"}]});
    set_read_only(&mut a, true);
    assert!(is_read_only(&a));
    assert_eq!(a["permissions"].as_array().unwrap().len(), 5);
    set_read_only(&mut a, false);
    assert_eq!(a["permissions"], json!([{"action":"skill","resource":"x","effect":"allow"}]));
    let mut ro = json!({"model":"a/b","mode":"subagent"});
    set_read_only(&mut ro, true);
    check(&json!({"agents":{"ro":ro}}));
}

#[test]
fn edit_policy_round_trip_preserves_owner_rules() {
    let mut a = json!({"model":"a/b","permissions":[{"action":"shell","resource":"git status*","effect":"allow"},{"action":"subagent","resource":"*","effect":"deny"}]});
    assert_eq!(edit_policy(&a), EditPolicy::Allow);
    set_edit_policy(&mut a, EditPolicy::Ask);
    assert_eq!(edit_policy(&a), EditPolicy::Ask);
    let rules = a["permissions"].as_array().unwrap();
    assert_eq!(
        rules[..2]
            .iter()
            .map(|r| format!("{}:{}", r["action"].as_str().unwrap(), r["effect"].as_str().unwrap()))
            .collect::<Vec<_>>(),
        ["edit:ask", "shell:ask"]
    );
    assert!(rules.iter().any(|r| r["resource"] == "git status*"));
    assert!(rules.iter().any(|r| r["action"] == "subagent"));
    set_edit_policy(&mut a, EditPolicy::Deny);
    assert!(is_read_only(&a));
    a = serde_json::from_str(&a.to_string()).unwrap();
    set_edit_policy(&mut a, EditPolicy::Ask);
    assert_eq!(a["permissions"].as_array().unwrap().iter().filter(|r| r["action"] == "subagent").count(), 1);
    set_edit_policy(&mut a, EditPolicy::Allow);
    assert_eq!(edit_policy(&a), EditPolicy::Allow);
    assert_eq!(
        a["permissions"],
        json!([
            {"action":"shell","resource":"git status*","effect":"allow"},
            {"action":"subagent","resource":"*","effect":"deny"}
        ])
    );
    let mut owner = json!({"permissions":[{"action":"edit","resource":"*","effect":"deny"},
        {"action":"shell","resource":"*","effect":"deny"},{"action":"subagent","resource":"*","effect":"deny"}]});
    let original = owner.clone();
    set_edit_policy(&mut owner, EditPolicy::Deny);
    set_edit_policy(&mut owner, EditPolicy::Ask);
    set_edit_policy(&mut owner, EditPolicy::Allow);
    assert_eq!(owner, original);
    let mut x = json!({"model":"a/b"});
    set_edit_policy(&mut x, EditPolicy::Ask);
    check(&json!({"agents":{"x":x}}));
}

#[test]
fn worker_names_runners_models_efforts_and_starters_validate() {
    assert!(check_workers(&json!({"workers":starter_workers()})).is_ok());
    assert!(check_workers(&json!({"default":"f","workers":{"f":{"runs":"opencode","agent":"deepseek-flash","model":"deepseek/deepseek-flash","effort":"high"}}})).is_ok());
    for (bad, err) in [
        (json!({"workers":{"bad name":{"runs":"claude","model":"haiku"}}}), "name"),
        (json!({"workers":{"x":{"runs":"claude","model":"gpt"}}}), "model"),
        (json!({"workers":{"x":{"runs":"claude","model":"opus","effort":"ultra"}}}), "effort"),
        (json!({"workers":{"x":{"model":"opus"}}}), "what runs it"),
        (json!({"workers":{"x":{"runs":"opencode"}}}), "agent"),
        (json!({"workers":{"x":{"runs":"opencode","agent":"a","model":"no-slash"}}}), "provider/id"),
        (json!({"default":"gone","workers":{}}), "default worker"),
        (json!({"workers":{"x":null}}), "what runs it"),
        (json!({"workers":{"x":"claude"}}), "what runs it"),
    ] {
        assert!(check_workers(&bad).unwrap_err().contains(err));
    }
}

#[test]
fn malformed_workers_files_report_what_is_wrong() {
    assert_eq!(workers_file(json!({}), "The workers file").unwrap(), json!({"workers":{}}));
    let file = json!({"default":"a","workers":{"a":{"runs":"codex"}}});
    assert_eq!(workers_file(file.clone(), "The workers file").unwrap(), file);
    for v in [json!(null), json!([]), json!("text"), json!(5)] {
        assert!(workers_file(v, "w.json").unwrap_err().contains("w.json does not hold a worker list"));
    }
    for v in [json!([]), json!("x")] {
        assert!(workers_file(json!({"workers":v}), "w.json").unwrap_err().contains("\"workers\" must be an object"));
    }
    assert!(workers_file(json!({"workers":{"a":null}}), "w.json")
        .unwrap_err()
        .contains("worker \"a\" is not an object"));
}

#[test]
fn codex_workers_defaults_efforts_and_switching_kinds() {
    assert!(check_workers(&json!({"workers":{"cx":{"runs":"codex"},"sol":{"runs":"codex","model":"gpt-6.2-sol","effort":"ultra","instructions":"Be brief."}}})).is_ok());
    assert!(check_workers(&json!({"workers":{"x":{"runs":"codex","model":"openai/gpt 6"}}}))
        .unwrap_err()
        .contains("Codex model"));
    assert!(check_workers(&json!({"workers":{"x":{"runs":"codex","effort":"none"}}})).unwrap_err().contains("effort"));
    assert!(WorkerRuns::Codex.efforts().contains(&"ultra") && !WorkerRuns::Claude.efforts().contains(&"ultra"));
    assert!(worker_bill(&json!({"runs":"codex"})).contains("not your Claude plan"));
    assert_eq!(worker_kind(&json!({"runs":"codex"})), "Codex CLI (its own model)");
    assert_eq!(worker_kind(&json!({"runs":"codex","model":"gpt-6.2-sol"})), "Codex CLI gpt-6.2-sol");
    let mut w = json!({"runs":"codex","model":"gpt-6.2-sol","effort":"ultra","instructions":"Be brief.","description":"d","readOnly":true});
    switch_worker_runs(&mut w, WorkerRuns::Claude, "");
    assert_eq!(
        w,
        json!({"runs":"claude","description":"d","readOnly":true,"instructions":"Be brief.","model":"sonnet"})
    );
    switch_worker_runs(&mut w, WorkerRuns::OpenCode, "flash");
    assert_eq!(w, json!({"runs":"opencode","description":"d","readOnly":true,"agent":"flash"}));
    switch_worker_runs(&mut w, WorkerRuns::Codex, "");
    assert_eq!(w, json!({"runs":"codex","description":"d","readOnly":true}));
}

#[test]
fn legacy_workers_migrate_the_default_agent_and_claude_workers() {
    let legacy = json!({"workers":{"cc-sonnet":{"model":"sonnet"},"cc-reviewer":{"model":"opus","readOnly":true}}});
    let made =
        migrate_workers(&legacy, &json!({"deepseek-flash":{"description":"Cheap."},"other":{}}), "deepseek-flash");
    assert_eq!(
        made,
        json!({"default":"deepseek-flash","workers":{
            "deepseek-flash":{"runs":"opencode","agent":"deepseek-flash","description":"Cheap."},
            "cc-sonnet":{"runs":"claude","model":"sonnet"},
            "cc-reviewer":{"runs":"claude","model":"opus","readOnly":true}
        }})
    );
    assert!(check_workers(&made).is_ok());
    assert_eq!(
        migrate_workers(&json!({}), &json!({}), "deepseek-flash"),
        json!({"default":"deepseek-flash","workers":{"deepseek-flash":{"runs":"opencode","agent":"deepseek-flash"}}})
    );
    assert_eq!(migrate_workers(&legacy, &json!({}), "deepseek-flash")["default"], "deepseek-flash");
    assert_eq!(workers_of_agent(&made, "deepseek-flash"), ["deepseek-flash"]);
    assert!(workers_of_agent(&made, "other").is_empty());
}

#[test]
fn context_switch_lists_magic_and_disables_native_compaction_or_the_reverse() {
    let mut cfg = json!({"plugins":["@cortexkit/opencode-magic-context@latest","@el4cteo/opencode-goal"],"compaction":{"auto":false,"prune":false}});
    assert_eq!(
        context_state(&cfg),
        ContextState {
            magic: true,
            spec: "@cortexkit/opencode-magic-context@latest".into(),
            native: false,
            mode: ContextMode::Magic
        }
    );
    set_context_mode(&mut cfg, ContextSelection::Native, None);
    assert_eq!(cfg, json!({"plugins":["@el4cteo/opencode-goal"],"compaction":{"auto":true}}));
    assert_eq!(context_state(&cfg).mode, ContextMode::Native);
    check(&cfg);
    set_context_mode(&mut cfg, ContextSelection::Magic, Some("@cortexkit/opencode-magic-context@0.49.71"));
    assert_eq!(
        cfg,
        json!({"plugins":["@cortexkit/opencode-magic-context@0.49.71","@el4cteo/opencode-goal"],"compaction":{"auto":false,"prune":false}})
    );
    check(&cfg);
    assert_eq!(
        context_state(&json!({"plugins":[{"package":"@cortexkit/opencode-magic-context"}]})).mode,
        ContextMode::Both
    );
    assert_eq!(context_state(&json!({})).mode, ContextMode::Native);
    assert_eq!(context_state(&json!({"compaction":{"auto":false}})).mode, ContextMode::None);
    let mut old = json!({"plugin":["other"]});
    set_context_mode(&mut old, ContextSelection::Magic, None);
    assert_eq!(
        old,
        json!({"plugin":["@cortexkit/opencode-magic-context","other"],"compaction":{"auto":false,"prune":false}})
    );
    let mut boxed = json!({"plugins":[{"package":"@cortexkit/opencode-magic-context@1.0.0"}]});
    set_context_mode(&mut boxed, ContextSelection::Native, None);
    assert_eq!(boxed, json!({"compaction":{"auto":true}}));
    let mut extra = json!({"compaction":{"auto":false,"buffer":"30%"}});
    set_context_mode(&mut extra, ContextSelection::Native, None);
    assert_eq!(extra["compaction"], json!({"auto":true,"buffer":"30%" }));
}

#[test]
fn magic_opt_out_is_added_once_and_removed_from_agent_instructions() {
    let mut agent = json!({"system":"Be brief."});
    assert!(!skips_magic(&agent));
    set_skip_magic(&mut agent, true);
    assert_eq!(agent["system"], format!("Be brief.\n\n{MAGIC_SKIP}"));
    set_skip_magic(&mut agent, true);
    assert_eq!(agent["system"].as_str().unwrap().split(MAGIC_SKIP).count(), 2);
    assert!(skips_magic(&agent));
    set_skip_magic(&mut agent, false);
    assert_eq!(agent, json!({"system":"Be brief."}));
    let mut empty = json!({});
    set_skip_magic(&mut empty, true);
    set_skip_magic(&mut empty, false);
    assert_eq!(empty, json!({}));
}

// worker-signin.test.mjs

#[test]
fn reading_workers_twice_does_not_start_sign_in_status() {
    // Workers presentation is a pure value view. The fixture's help executable
    // and contract are absent, so any attempt to use the helper would fail.
    let dir = tempfile::tempdir().unwrap();
    let paths = LocalPaths::for_home(dir.path(), dir.path());
    let draft = LocalDraft::open(paths).unwrap();
    for _ in 0..2 {
        assert_eq!(workers(draft.workers())[0].agent, Some("deepseek-flash"));
    }
    assert!(!draft.paths().settings_dir.exists());
}

#[test]
fn key_field_clears_before_submission_finishes_including_on_rejection() {
    let hex = model_gateway::secret::random_hex(16).unwrap();
    let generated = format!("{}-{}-4{}-a{}-{}", &hex[..8], &hex[8..12], &hex[13..16], &hex[17..20], &hex[20..]);
    let mut input = generated.clone();
    let (reject, outcome) = std::sync::mpsc::channel::<Result<(), String>>();
    let pending = submit_worker_key(&mut input, "deepseek", |provider, key| {
        assert_eq!(provider, "deepseek");
        assert_eq!(key.as_str(), generated);
        Ok(outcome)
    })
    .unwrap();
    assert!(input.is_empty());
    reject.send(Err("unavailable".into())).unwrap();
    assert_eq!(pending.recv().unwrap(), Err("unavailable".into()));
}

// Native backend integration.

#[test]
fn draft_saves_only_after_preflight_and_leaves_private_backups_and_conflicts() {
    let _guard = super::document::SAVE_TEST.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let paths = LocalPaths::for_home(dir.path(), dir.path());
    let config = "{\r\n  // keep\r\n  \"snapshots\": false,\r\n  \"future\": true,\r\n  \"agents\": {\"deepseek-flash\": {\"mode\":\"all\",\"future\":42}}\r\n}\r\n";
    fs::create_dir_all(paths.opencode.parent().unwrap()).unwrap();
    fs::write(&paths.opencode, config).unwrap();
    let mut draft = LocalDraft::open(paths.clone()).unwrap();
    assert!(draft.workers_imported());
    assert_eq!(draft.workers()["default"], "deepseek-flash");
    draft.opencode_mut()["snapshots"] = true.into();
    draft.workers_mut()["default"] = "unavailable".into();
    assert!(matches!(draft.save(&SCHEMA).unwrap_err().issue, SaveIssue::Invalid(_)));
    assert_eq!(fs::read_to_string(&paths.opencode).unwrap(), config);
    draft.workers_mut()["default"] = "deepseek-flash".into();
    draft.save_imported_workers();
    assert_eq!(draft.preflight(&SCHEMA).unwrap(), [LocalFile::OpenCode, LocalFile::Workers]);
    let saved = draft.save(&SCHEMA).unwrap();
    let backup = saved.opencode.unwrap().backup.unwrap();
    assert_eq!(fs::read_to_string(&backup).unwrap(), config);
    #[cfg(windows)]
    {
        assert_private_acl(&backup);
        assert_private_acl(&paths.opencode);
    }
    assert!(saved.workers.unwrap().backup.is_none());
    assert!(!draft.workers_imported());
    let output = fs::read_to_string(&paths.opencode).unwrap();
    assert!(output.contains("// keep\r\n"));
    assert_eq!(decode_jsonc(&output).unwrap()["snapshots"], true);
    assert!(output.contains("\"future\": true"));
    assert!(output.contains("\"future\":42"));
    draft.opencode_mut()["future"] = false.into();
    assert!(matches!(draft.preflight(&SCHEMA).unwrap_err().issue, SaveIssue::Schema(_)));
    draft.opencode_mut()["future"] = true.into();
    fs::write(&paths.workers, r#"{"workers":{"x":{"runs":"codex"}},"extra":5}"#).unwrap();
    draft.opencode_mut()["snapshots"] = false.into();
    set_worker_service(draft.workers_mut(), WorkerService::Personal);
    assert!(matches!(draft.save(&SCHEMA).unwrap_err().issue, SaveIssue::Conflict));
    assert_eq!(fs::read_to_string(&paths.opencode).unwrap(), output);
    assert!(draft.reload().is_ok());
    set_worker_service(draft.workers_mut(), WorkerService::Personal);
    let workers = draft.save(&SCHEMA).unwrap().workers.unwrap();
    assert!(workers.backup.unwrap().exists());
    assert_eq!(draft.workers()["extra"], 5);
    assert_eq!(worker_service(draft.workers()), WorkerService::Personal);
    *draft.workers_mut() = json!({"workers":{
        "first":{"runs":"opencode","agent":"deepseek-flash"},
        "second":{"runs":"opencode","agent":"deepseek-flash"}
    }});
    draft.save(&SCHEMA).unwrap();
    rename_worker(draft.workers_mut(), "first", "renamed").unwrap();
    draft.save(&SCHEMA).unwrap();
    draft.reload().unwrap();
    assert_eq!(effective_default_worker(draft.workers()), Some("renamed"));
    *draft.workers_mut() = json!({"workers":{
        "second":{"runs":"opencode","agent":"deepseek-flash"},
        "renamed":{"runs":"opencode","agent":"deepseek-flash"}
    }});
    draft.save(&SCHEMA).unwrap();
    draft.reload().unwrap();
    assert_eq!(effective_default_worker(draft.workers()), Some("second"));
}

#[cfg(windows)]
fn assert_private_acl(path: &std::path::Path) {
    use std::{os::windows::ffi::OsStrExt, ptr::null_mut};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT},
            GetSecurityDescriptorControl, DACL_SECURITY_INFORMATION, SE_DACL_PROTECTED,
        },
    };
    let path = path.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let mut descriptor = null_mut();
    let mut acl = null_mut();
    let mut flags = 0;
    let mut revision = 0;
    // SAFETY: The path is NUL-terminated and all out parameters are valid until LocalFree.
    unsafe {
        assert_eq!(
            GetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut acl,
                null_mut(),
                &mut descriptor
            ),
            0
        );
        let ok = GetSecurityDescriptorControl(descriptor, &mut flags, &mut revision);
        let access_entries = acl.as_ref().map(|acl| acl.AceCount);
        LocalFree(descriptor);
        assert_ne!(ok, 0);
        assert_ne!(flags & SE_DACL_PROTECTED, 0);
        assert_eq!(access_entries, Some(1));
    }
}

#[test]
fn gateway_writer_applies_known_limits_preserves_adopted_fields_and_offers_agent() {
    let mut config = json!({"providers":{"other":{"models":{}},"adopted":{
        "name":"Owner label","settings":{"apiKey":"private-existing-key","baseURL":"http://192.168.1.3:18090/v1", "timeout":1},
        "models":{"sonnet":{"limit":{"context":100,"output":20},"capabilities":{"tools":false}},"old":{"name":"Old"}}
    }},"agents":{"existing":{"mode":"all"}}});
    let endpoint = "http://192.168.1.3:18090/v1";
    let ids = [
        "default",
        "haiku",
        "sonnet",
        "opus",
        "fable",
        "gpt-6.2-sol",
        "gpt-6.1-terra",
        "gpt-6.2-astra",
        "gpt-6-luna",
        "unknown",
        "unknown",
    ];
    let report = write_gateway_provider(
        &mut config,
        GatewayProvider {
            url: endpoint,
            id: Some("adopted"),
            display_name: "Home gateway",
            key_reference: "{env:GATEWAY_KEY}",
            model_ids: &ids,
        },
    )
    .unwrap();
    assert_eq!(report.id, "adopted");
    assert!(report.adopted);
    assert_eq!(report.context_unknown, ["unknown"]);
    assert!(report.differences.iter().any(|d| d.path == "/providers/adopted/models/sonnet/limit/context"));
    assert!(!format!("{report:?}").contains("private-existing-key"));
    assert_eq!(config["providers"]["adopted"]["settings"]["apiKey"], "private-existing-key");
    let models = &config["providers"]["adopted"]["models"];
    assert_eq!(models["sonnet"]["limit"], json!({"context":100,"output":20}));
    assert_eq!(models["sonnet"]["capabilities"]["tools"], false);
    assert!(models.get("old").is_some());
    assert!(models["unknown"].get("limit").is_none());
    assert_eq!(models["unknown"]["capabilities"], json!({"input":["text"],"output":["text"]}));
    for (id, context) in ids.iter().zip([1000000, 1000000, 100, 1000000, 1000000, 500000, 500000, 272000, 272000]) {
        assert_eq!(models[*id]["limit"]["context"], context);
        assert_eq!(models[*id]["limit"]["output"], if *id == "sonnet" { 20 } else { 128000 });
    }
    assert!(config["providers"].get("other").is_some());
    let model = ModelRef::parse(&json!("adopted/gpt-6.2-sol"));
    check_gateway_agent_target(&config, &model).unwrap();
    let mut policy = json!({});
    set_edit_policy(&mut policy, EditPolicy::Deny);
    write_agent(&mut config, "review-sol", &model, AgentMode::All, policy.get("permissions"), None).unwrap();
    assert_eq!(config["agents"]["review-sol"]["model"], "adopted/gpt-6.2-sol");
    assert!(config["agents"].get("existing").is_some());
    let mut file = json!({"default":"cx","workers":{"cx":{"runs":"codex"}},"extra":7});
    write_agent_worker(&mut file, "gateway-reviewer", "review-sol", true).unwrap();
    assert_eq!(file["workers"]["gateway-reviewer"], json!({"runs":"opencode","agent":"review-sol","readOnly":true}));
    assert!(check_workers(&file).is_ok());
    assert_eq!(file["default"], "cx");
    assert_eq!(file["extra"], 7);

    let mut from_scratch = json!({});
    write_gateway_provider(
        &mut from_scratch,
        GatewayProvider {
            url: endpoint,
            id: None,
            display_name: "Home gateway",
            key_reference: "{file:C:/key}",
            model_ids: &ids,
        },
    )
    .unwrap();
    assert_eq!(from_scratch["providers"]["home-gateway"]["package"], COMPATIBLE_PACKAGE);
    assert_eq!(from_scratch["providers"]["home-gateway"]["models"]["sonnet"]["limit"]["context"], 1000000);
    check(&from_scratch);

    let dir = tempfile::tempdir().unwrap();
    let mut draft = LocalDraft::open(LocalPaths::for_home(dir.path(), dir.path())).unwrap();
    *draft.opencode_mut() = from_scratch;
    let model = ModelRef::parse(&json!("home-gateway/gpt-6.2-sol"));
    let settings = |permissions| GatewayAgentWorker {
        agent: "review-sol",
        worker: "gateway-reviewer",
        model: &model,
        mode: AgentMode::All,
        permissions,
        description: Some("Reviews code."),
        read_only: true,
    };
    let no_permissions = json!([]);
    assert!(write_gateway_agent_worker(&mut draft, settings(&no_permissions)).is_err());
    assert!(draft.opencode().get("agents").is_none());
    write_gateway_agent_worker(&mut draft, settings(&policy["permissions"])).unwrap();
    assert!(bridge_guarded_agent(&draft.opencode()["agents"]["review-sol"]));
    assert_eq!(draft.workers()["workers"]["gateway-reviewer"]["agent"], "review-sol");
    assert!(write_gateway_agent_worker(&mut draft, settings(&policy["permissions"])).is_err());
}

#[test]
fn schema_tree_handles_branches_paths_unknown_fields_and_delta() {
    let cfg = json!({"snapshots":true,"compaction":{"auto":false},"unknown":{"a/b":true},"model":"a/b"});
    let fields = SCHEMA.all_settings_fields(&cfg);
    assert_eq!(fields.kind, FieldKind::Object);
    assert!(!fields.allow_custom_fields);
    assert!(!fields.children.iter().any(|f| f.label == "model"));
    assert!(fields.available_fields.iter().any(|f| f.label == "shell"));
    let snapshot = fields.children.iter().find(|f| f.label == "snapshots").unwrap();
    assert_eq!(snapshot.kind, FieldKind::Boolean);
    assert_eq!(snapshot.allowed_values, [json!(true), json!(false)]);
    let unknown = fields.children.iter().find(|f| f.label == "unknown").unwrap();
    assert_eq!(unknown.children[0].path, "/unknown/a~1b");
    let agent =
        SCHEMA.fields("/$defs/Config.AgentEncoded", &json!({"mode":"subagent","model":"a/b"}), "Agent").unwrap();
    let model = agent.children.iter().find(|f| f.label == "model").unwrap();
    assert_eq!(model.kind, FieldKind::String);
    assert!(model.alternatives.len() > 1);
    let original = json!({"a":1,"b":2});
    let after = json!({"a":3});
    let current = json!({"a":1,"b":2,"c":4});
    assert_eq!(apply_schema_delta(Some(&original), Some(&after), Some(&current)), Some(json!({"a":3,"c":4})));
}

#[test]
fn raw_editor_round_trips_protected_values_without_displaying_them() {
    let dir = tempfile::tempdir().unwrap();
    let mut draft = LocalDraft::open(LocalPaths::for_home(dir.path(), dir.path())).unwrap();
    *draft.opencode_mut() = json!({"providers":{"x":{"settings":{"apiKey":"text-key"},"headers":{"Authorization":"Bearer fake"}}},
        "snapshots":false,"other":{"apiKey":"{env:KEY}"}});
    let raw = draft.raw_editor();
    assert!(!raw.text.contains("text-key"));
    assert!(!raw.text.contains("Bearer fake"));
    assert!(raw.text.contains("{env:KEY}"));
    assert!(raw
        .apply(&mut draft, &raw.text.replace("Authorization", "Moved"))
        .unwrap_err()
        .contains("protected value"));
    raw.apply(&mut draft, &raw.text.replace("false", "true")).unwrap();
    assert_eq!(draft.opencode()["providers"]["x"]["settings"]["apiKey"], "text-key");
    assert_eq!(draft.opencode()["snapshots"], true);
}
