//! Exercise the session protocol over HTTP, with the real process registry and MCP transport.
mod support;

use model_gateway::keys::{KeyFile, KeyOptions};
use serde_json::{json, Value};
use std::time::Duration;
use support::*;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Api {
    Chat,
    Messages,
    Codex,
    Agy,
}
use Api::*;

const REMINDER: &str = "<system-reminder>remember this</system-reminder>";
const SESSION: &str = "model-gateway-session: one\r\n";
const FENCED: &str = "```json\n{\"a\": 1}\n```";

fn script() -> Value {
    let call = json!({"tools":[{"name":"lookup","input":{"city":"Paris","day":1}}]});
    let pair = json!({"together":true,"tools":[
        {"name":"lookup","input":{"city":"Paris","day":1}},
        {"name":"lookup","input":{"city":"Oslo","day":2}}
    ]});
    json!({"scenarios":[
        {"when":"full context","steps":[{"no_answer":"invalid_request","says":"Prompt is too long"}]},
        {"when":"result only","steps":[{"error":"Prompt is too long"}]},
        {"when":"race message","steps":[{"wait_for_release":true},{"text":"race done"}]},
        {"when":"race tool","steps":[call,{"wait_for_release":true},{"text":"race done"}]},
        {"when":"parallel calls","steps":[{"text":"Looking up "},pair,call,call,{"text":"finished \n"}]},
        {"when":"slow exit","steps":[{"text":"slow answer"},{"slow_exit":true}]},
        {"when":"new question","steps":[{"text":"new answer"}]},
        {"when":"json in a fence","steps":[{"text":FENCED}]},
        {"when":"json and thought","steps":[{"thinking":["Plan it."]},{"text":"```json\n{\"a\":"},
            {"thinking":["One."]},{"text":" 1}\n```"}]},
        {"when":"json after a space","steps":[{"text":" {\"a\": 1}"}]},
        {"when":"tool then flood","steps":[call,{"big_text":90 * 64 * 1024}]},
        {"when":"json and a tool","steps":[{"text":FENCED},call,{"text":FENCED}]},
        {"when":"repeat this question","steps":[call,{"text":"  {\"a\": 1}"}]},
        {"when":"json between tools","steps":[call,{"text":"```jso"},{"text":"n\n{\"a\": 1}\n``"},
            {"text":"`"},call,{"text":"finished"}]},
        {"when":"second summary","steps":[{"text":"second answer"}]},
        {"when":"first summary","steps":[call,{"text":"first answer"}]},
        {"when":"original text","steps":[{"text":"working \n"},call,{"text":"still working \n"},call,
            {"text":"last lookup \n"},call,{"text":"finished \n"}]}
    ]})
}

impl Api {
    fn gateway(self, extra: &[&str]) -> Gateway {
        let mut args = match self {
            Codex => codex_args().to_vec(),
            Agy => agy_args().to_vec(),
            _ => vec![],
        };
        args.extend_from_slice(extra);
        Gateway::start(script(), &args, (!args.contains(&"--keys")).then_some(KEY))
    }

    fn body(self, text: &str) -> Value {
        let schema = json!({"type":"object","properties":{"city":{"type":"string"},"day":{"type":"integer"}}});
        let model = match self {
            Codex => CODEX_MODEL,
            Agy => AGY_MODEL,
            _ => "haiku",
        };
        let tool = if self == Messages {
            json!({"name":"lookup","input_schema":schema})
        } else {
            json!({"type":"function","function":{"name":"lookup","parameters":schema}})
        };
        json!({"model":model,"tools":[tool],"messages":[user(text)],"max_tokens":1000})
    }

    fn two_tools(self, text: &str) -> Value {
        let mut body = self.body(text);
        let mut other = body["tools"][0].clone();
        if self == Messages {
            other["name"] = json!("another");
        } else {
            other["function"]["name"] = json!("another");
        }
        body["tools"].as_array_mut().unwrap().push(other);
        body
    }

    fn post(self, g: &Gateway, body: &Value, headers: &str) -> Resp {
        self.with_key(g, body, headers, KEY)
    }

    fn with_key(self, g: &Gateway, body: &Value, headers: &str, key: &str) -> Resp {
        let path = if self == Messages { "/v1/messages" } else { "/v1/chat/completions" };
        request_with(
            g.addr,
            "POST",
            path,
            &format!("Authorization: Bearer {key}\r\n{headers}"),
            Some(&body.to_string()),
        )
    }

    fn send(self, g: &Gateway, body: &Value) -> Value {
        let response = self.post(g, body, SESSION);
        assert_eq!(response.status, 200, "{self:?}: {}", response.body);
        self.answer(&response)
    }

    fn answer(self, response: &Resp) -> Value {
        let reply = response.json();
        if self == Messages {
            json!({"role":"assistant","content":reply["content"]})
        } else {
            reply["choices"][0]["message"].clone()
        }
    }

    fn result(self, assistant: &Value, text: &str) -> Value {
        if self == Messages {
            let id = &assistant["content"].as_array().unwrap().last().unwrap()["id"];
            assert!(id.as_str().is_some(), "{assistant}");
            json!({"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":text}]})
        } else {
            let id = &assistant["tool_calls"][0]["id"];
            assert!(id.as_str().is_some(), "{assistant}");
            json!({"role":"tool","tool_call_id":id,"content":text})
        }
    }

    fn round(self, body: &mut Value, answer: Value) {
        let result = self.result(&answer, "found");
        body["messages"].as_array_mut().unwrap().extend([answer, result]);
    }

    fn text_mut(self, assistant: &mut Value) -> &mut Value {
        if self == Messages {
            &mut assistant["content"][0]["text"]
        } else {
            &mut assistant["content"]
        }
    }

    fn omit_one(self, assistant: &mut Value) {
        let field = if self == Messages { "content" } else { "tool_calls" };
        let calls = assistant[field].as_array_mut().unwrap();
        assert_eq!(calls.len(), if self == Messages { 3 } else { 2 });
        calls.remove(calls.len() - 2);
    }
}

fn pid(record: &Value) -> u32 {
    record["pid"].as_u64().unwrap().try_into().unwrap()
}

fn admin(g: &Gateway, command: Value) -> Value {
    model_gateway::admin::Client::new(&g.dir.join("state")).unwrap().call(command).unwrap()
}

fn finish(g: &Gateway) {
    admin(g, json!({"cmd":"evict"}));
    g.assert_no_cli_left();
}

fn compact_twice(api: Api, reminder: bool) {
    let g = api.gateway(&["--max-runs", "1"]);
    let mut answer = api.send(&g, &api.body("original text"));
    let mut previous = g.records().pop().unwrap();
    for (n, (old, summary)) in
        [("original text", "first summary"), ("first summary", "second summary")].iter().enumerate()
    {
        let mut body = api.body(summary);
        let result = format!("result number {n}");
        let messages = body["messages"].as_array_mut().unwrap();
        messages.extend([answer.clone(), api.result(&answer, &result)]);
        if reminder {
            messages.push(user(REMINDER));
        }
        answer = api.send(&g, &body);
        let records = g.records();
        assert_eq!(records.len(), n + 2, "{api:?} summary ignored: {answer}");
        let fresh = records.iter().find(|r| r["prompt"].as_str().unwrap().contains(summary)).unwrap();
        let prompt = fresh["prompt"].as_str().unwrap();
        assert!(prompt.contains(&result) && !prompt.contains(old), "{prompt}");
        assert_eq!(prompt.contains("remember this"), reminder);
        assert!(wait_gone(pid(&previous), Duration::from_secs(10)));
        previous = fresh.clone();
    }
    assert!(answer.to_string().contains("second answer"));
    assert!(!g.log().contains("original text"));
    assert_eq!(g.log().matches("run restart: history changed at index 0 (user)").count(), 2);
    finish(&g);
}

fn dropped(api: Api) {
    let g = api.gateway(&["--max-runs", "1"]);
    let answer = api.send(&g, &api.body("original text"));
    api.result(&answer, "unused");
    let old = pid(&g.records()[0]);
    let new = api.send(&g, &api.body("new question"));
    assert!(new.to_string().contains("new answer"));
    assert_eq!(g.records().len(), 2);
    assert!(wait_gone(old, Duration::from_secs(10)));
    finish(&g);
}

#[test]
fn compact_chat() {
    compact_twice(Chat, false);
}
#[test]
fn compact_messages() {
    compact_twice(Messages, false);
}
#[test]
fn compact_codex() {
    compact_twice(Codex, false);
}
#[test]
fn compact_chat_with_reminder() {
    compact_twice(Chat, true);
}
#[test]
fn compact_messages_with_reminder() {
    compact_twice(Messages, true);
}
#[test]
fn compact_codex_with_reminder() {
    compact_twice(Codex, true);
}
#[test]
fn dropped_chat() {
    dropped(Chat);
}
#[test]
fn dropped_messages() {
    dropped(Messages);
}
#[test]
fn dropped_codex() {
    dropped(Codex);
}
#[test]
fn dropped_agy() {
    dropped(Agy);
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Form {
    Plain,
    Reminder,
    System,
    Trim,
    Arguments,
    Omitted,
    Options,
}

fn three_rounds(api: Api, form: Form) {
    let g = api.gateway(&[]);
    let mut body = api.body(if form == Form::Omitted { "parallel calls" } else { "original text" });
    let mut answer = api.send(&g, &body);
    let first = g.records().pop().unwrap();
    for n in 0..3 {
        if form == Form::Trim {
            let text = api.text_mut(&mut answer);
            let before = text.as_str().unwrap();
            assert_ne!(before.trim_end(), before);
            *text = json!(before.trim_end());
        }
        if form == Form::Arguments && api != Messages {
            answer["tool_calls"][0]["function"]["arguments"] = json!(r#"{ "day": 1, "city": "Paris" }"#);
        }
        if form == Form::Omitted && n == 0 {
            api.omit_one(&mut answer);
        }
        api.round(&mut body, answer);
        match form {
            Form::System => body["messages"].as_array_mut().unwrap().push(json!({"role":"system","content":"note"})),
            Form::Reminder => body["messages"].as_array_mut().unwrap().push(user(REMINDER)),
            Form::Options => body["max_tokens"] = json!(1001 + n),
            _ => {}
        }
        let response = if form == Form::Arguments && api == Messages {
            // Preserve the actual key order on the wire (Value sorts keys by default).
            let raw = body.to_string().replace(r#""city":"Paris","day":1"#, r#""day":1,"city":"Paris""#);
            assert_ne!(raw, body.to_string());
            request_with(g.addr, "POST", "/v1/messages", &format!("x-api-key: {KEY}\r\n{SESSION}"), Some(&raw))
        } else {
            api.post(&g, &body, SESSION)
        };
        assert_eq!(response.status, 200, "{api:?} {form:?}: {}", response.body);
        answer = api.answer(&response);
        let records = g.records();
        assert_eq!(records.len(), 1, "{api:?} {form:?} round {n}: {}", g.log());
        assert_eq!(pid(&records[0]), pid(&first));
    }
    assert!(answer.to_string().contains("finished"), "{api:?} {form:?}: {answer}");
    if form == Form::Options {
        g.assert_no_cli_left();
    }
    if form == Form::Omitted {
        let calls = g.records()[0]["calls"].clone();
        assert!(calls.as_array().unwrap().iter().any(|c| c["is_error"] == true), "{calls}");
    }
    if form == Form::Trim {
        let text = api.text_mut(&mut answer);
        assert_eq!(text, "finished \n");
        *text = json!("finished");
    }
    body["messages"].as_array_mut().unwrap().extend([answer, user("new question")]);
    body["max_tokens"] = json!(1000);
    let reply = api.send(&g, &body);
    let records = g.records();
    if form == Form::Options {
        assert_eq!(records.len(), 2);
        assert!(records.iter().all(|r| r["prompt"].as_str().unwrap().contains("original text")));
        assert!(records.iter().all(|r| r["resumed"] != true));
    } else if api == Codex {
        // Codex exits at a completed turn. The next CLI must resume that very
        // thread with only the new message, never replay its history.
        assert_eq!(records.len(), 2);
        let next = records.iter().find(|r| r["resumed"] == true).expect("resumed invocation");
        assert_eq!(next["thread"], first["thread"], "{form:?}: {}", g.log());
        assert_eq!(next["prompt"], "new question");
    } else {
        assert_eq!(records.len(), 1, "{api:?} {form:?}: {}", g.log());
        assert_eq!(pid(&records[0]), pid(&first));
        assert!(reply.to_string().contains("next turn"));
    }
    finish(&g);
}

#[test]
fn chat_keeps_three_rounds() {
    all_forms(Chat);
}
#[test]
fn messages_keeps_three_rounds() {
    all_forms(Messages);
}
#[test]
fn codex_keeps_three_rounds_and_resumes_the_thread() {
    all_forms(Codex);
}

fn all_forms(api: Api) {
    for form in [Form::Plain, Form::Reminder, Form::System, Form::Trim, Form::Arguments, Form::Omitted, Form::Options] {
        three_rounds(api, form);
    }
}

#[test]
fn omitted_calls_do_not_hide_other_changes() {
    for api in [Chat, Messages, Codex] {
        for change in ["text", "result", "argument"] {
            let g = api.gateway(&[]);
            let mut body = api.body("parallel calls");
            let mut answer = api.send(&g, &body);
            let original = answer.clone();
            api.omit_one(&mut answer);
            if change == "text" {
                *api.text_mut(&mut answer) = json!("edited");
            } else if change == "argument" {
                if api == Messages {
                    answer["content"][1]["input"]["city"] = json!("edited");
                } else {
                    answer["tool_calls"][0]["function"]["arguments"] = json!(r#"{"city":"edited","day":9}"#);
                }
            }
            api.round(&mut body, answer);
            if change == "result" {
                let mut omitted = original;
                if api == Messages {
                    omitted["content"].as_array_mut().unwrap().pop();
                }
                body["messages"].as_array_mut().unwrap().push(api.result(&omitted, "also found"));
            }
            api.send(&g, &body);
            assert_eq!(g.records().len(), 2, "{api:?} {change}");
            assert!(g.log().contains("history changed at index 1 (assistant)"));
            finish(&g);
        }
    }
}

#[test]
fn summary_request_then_replay_of_the_completed_round_logs_the_history_change() {
    for api in [Chat, Messages, Codex] {
        let g = api.gateway(&[]);
        let mut body = api.body("original text");
        let answer = api.send(&g, &body);
        api.round(&mut body, answer);

        // Switch asks a new question to obtain a summary, then sends the
        // summary and the last tool round, whose IDs are no longer live.
        let mut summarize = body.clone();
        summarize["messages"].as_array_mut().unwrap().push(user("new question"));
        assert!(api.send(&g, &summarize).to_string().contains("new answer"));
        body["messages"][0] = user("second summary");
        assert!(api.send(&g, &body).to_string().contains("second answer"));
        finish(&g);
        let log = g.log();
        assert_eq!(log.matches("run restart: new user turn after tool results").count(), 1, "{api:?}: {log}");
        assert_eq!(log.matches("run restart: history changed at index 0 (user)").count(), 1, "{api:?}: {log}");
    }
}

#[test]
fn reordered_tools_keep_mid_turn_words_separate_and_the_session_reusable() {
    let words = "<system-reminder>\nThe user sent this while you were working. Read it before you go on:\n\n\
                 Use metric units.\n</system-reminder>";
    for api in [Chat, Messages, Codex] {
        let g = api.gateway(&[]);
        let mut body = api.two_tools("first summary");
        let answer = api.send(&g, &body);
        api.round(&mut body, answer);
        body["tools"].as_array_mut().unwrap().reverse();
        body["messages"].as_array_mut().unwrap().push(user(words));
        let answer = api.send(&g, &body);
        let records = g.records();
        assert_eq!(records.len(), 1, "{api:?}: {}", g.log());
        assert_eq!(records[0]["tools"], json!(["lookup", "another"]));
        assert_eq!(records[0]["words"][0]["text"], "Use metric units.");
        assert_eq!(records[0]["calls"][0]["text"], "found");

        body["messages"].as_array_mut().unwrap().extend([answer, user("new question")]);
        api.send(&g, &body);
        assert!(api.went_on(&g), "{api:?}: {}", g.log());
        finish(&g);
    }
}

#[test]
fn user_words_after_results_and_changed_models_or_tools_start_fresh() {
    for api in [Chat, Messages, Codex] {
        for change in ["user", "model", "tools"] {
            let extra: &[&str] = if api == Codex { &["--codex-model", "gpt-alternative"] } else { &[] };
            let g = api.gateway(extra);
            let mut body = api.two_tools("original text");
            let answer = api.send(&g, &body);
            api.round(&mut body, answer);
            body["tools"].as_array_mut().unwrap().reverse();
            match change {
                "user" => body["messages"].as_array_mut().unwrap().push(user("new question")),
                "model" => body["model"] = json!(if api == Codex { "gpt-alternative" } else { "sonnet" }),
                _ if api == Messages => body["tools"][0]["description"] = json!("new definition"),
                _ => body["tools"][0]["function"]["description"] = json!("new definition"),
            }
            api.send(&g, &body);
            let records = g.records();
            assert_eq!(records.len(), 2, "{api:?} {change}");
            let fresh = records.iter().find(|r| r["prompt"].as_str().unwrap().contains("found")).unwrap();
            if change == "user" {
                assert!(fresh["prompt"].as_str().unwrap().contains("new question"));
                assert!(g.log().contains("new user turn after tool results"));
            } else {
                let reason = format!("{change} changed");
                assert!(g.log().contains(&format!("run restart: {reason} run=")));
                let status = admin(&g, json!({"cmd":"status"}));
                assert_eq!(status["diagnostics"]["restarts"][&reason], 1);
            }
            finish(&g);
        }
    }
}

const IMAGE_FOLLOWS: &str = "This tool result included an image that is uploaded in the next message.";
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";

fn picture() -> Value {
    json!({"role":"user","content":[{"type":"image_url","image_url":{"url":format!("data:image/png;base64,{PNG}")}}]})
}

/// Chat Completions takes no image in a tool result, so a client announces it there and sends it
/// as a user message after the results. That is no new turn, in this round or a later one.
#[test]
fn an_announced_tool_image_stays_in_the_waiting_run() {
    let g = Chat.gateway(&[]);
    let mut body = Chat.body("original text");
    let mut answer = Chat.send(&g, &body);
    for n in 0..3 {
        let result = Chat.result(&answer, &format!("screen {n} {IMAGE_FOLLOWS}"));
        body["messages"].as_array_mut().unwrap().extend([answer, result, picture()]);
        answer = Chat.send(&g, &body);
        assert_eq!(g.records().len(), 1, "round {n}: {}", g.log());
    }
    assert!(answer.to_string().contains("finished"), "{answer}");
    for (n, call) in g.records()[0]["calls"].as_array().unwrap().iter().enumerate() {
        assert_eq!(call["text"], format!("screen {n}"));
        assert_eq!(call["content_types"], json!(["text", "image"]));
    }
    // The next user turn goes on in the same process too.
    body["messages"].as_array_mut().unwrap().extend([answer, user("new question")]);
    assert!(Chat.send(&g, &body).to_string().contains("next turn"));
    assert_eq!(g.records().len(), 1, "{}", g.log());
    finish(&g);
}

/// A client without a session may send only the current tool round; the image is then its only
/// user message.
#[test]
fn an_announced_tool_image_alone_with_its_round_reaches_the_waiting_run() {
    let g = Chat.gateway(&[]);
    let mut body = Chat.body("original text");
    let answer = Chat.answer(&Chat.post(&g, &body, ""));
    let result = Chat.result(&answer, &format!("screen {IMAGE_FOLLOWS}"));
    body["messages"] = json!([answer, result, picture()]);
    let reply = Chat.post(&g, &body, "");
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(g.records().len(), 1, "{}", g.log());
    assert_eq!(g.records()[0]["calls"][0]["content_types"], json!(["text", "image"]));
}

#[test]
fn the_users_own_image_after_results_is_a_new_turn() {
    for text in ["found".to_string(), format!("found {IMAGE_FOLLOWS}")] {
        let g = Chat.gateway(&[]);
        let mut body = Chat.body("original text");
        let answer = Chat.send(&g, &body);
        let result = Chat.result(&answer, &text);
        let messages = body["messages"].as_array_mut().unwrap();
        messages.extend([answer, result, picture()]);
        if text.contains(IMAGE_FOLLOWS) {
            messages.push(picture());
        }
        Chat.send(&g, &body);
        assert_eq!(g.records().len(), 2, "{text}");
        assert_eq!(g.log().matches("run restart: new user turn after tool results").count(), 1);
        finish(&g);
    }
}

#[test]
fn no_session_keeps_a_waiting_run_even_with_edited_history() {
    for api in [Chat, Messages, Codex] {
        let g = api.gateway(&[]);
        let answer = api.answer(&api.post(&g, &api.body("original text"), ""));
        let mut body = api.body("second summary");
        api.round(&mut body, answer);
        let reply = api.post(&g, &body, "");
        assert_eq!(reply.status, 200);
        assert!(reply.body.contains("still working"), "{}", reply.body);
        assert_eq!(g.records().len(), 1);
        finish(&g);
    }
}

#[test]
fn without_a_session_the_same_key_can_return_chat_results_on_messages() {
    let g = Chat.gateway(&[]);
    let answer = Chat.answer(&Chat.post(&g, &Chat.body("original text"), ""));
    let mut body = Messages.body("original text");
    let id = &answer["tool_calls"][0]["id"];
    body["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":"found"}]}));
    let reply = Messages.post(&g, &body, "");
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert!(reply.body.contains("still working"));
    assert_eq!(g.records().len(), 1);
    finish(&g);
}

#[test]
fn draining_rejects_compaction_but_accepts_the_original_results() {
    for api in [Chat, Messages, Codex] {
        let g = api.gateway(&[]);
        let mut body = api.body("original text");
        let answer = api.send(&g, &body);
        api.round(&mut body, answer);
        admin(&g, json!({"cmd":"drain","on":true}));
        let mut changed = body.clone();
        changed["messages"][0] = user("second summary");
        for _ in 0..2 {
            assert_eq!(api.post(&g, &changed, SESSION).status, 503);
            changed["messages"].as_array_mut().unwrap().push(user(REMINDER));
        }
        assert!(api.send(&g, &body).to_string().contains("still working"));
        assert_eq!(g.records().len(), 1);
        finish(&g);
    }
}

#[test]
fn only_claude_sessions_disable_compaction_and_surface_full_context() {
    for api in [Chat, Messages] {
        for session in ["", SESSION] {
            let g = api.gateway(&[]);
            for prompt in ["full context", "result only"] {
                let r = api.post(&g, &api.body(prompt), session);
                assert_eq!(r.status, 400, "{}", r.body);
                let head = r.head.to_ascii_lowercase();
                assert!(head.contains("x-should-retry: false") && !head.contains("retry-after:"), "{head}");
                let err = &r.json()["error"];
                assert!(err["message"].as_str().unwrap().starts_with("prompt is too long"));
                if api == Chat {
                    assert_eq!(err["code"], "context_length_exceeded");
                    assert_eq!(err["param"], "messages");
                }
                finish(&g);
            }
            let records = g.records();
            assert_eq!(records.len(), 2);
            for record in records {
                assert_eq!(record["disable_auto_compact"], if session == SESSION { json!("1") } else { Value::Null });
            }
        }
    }
}

fn refusal(r: &Resp, status: u16, code: &str) {
    assert_eq!(r.status, status, "{}", r.body);
    assert_eq!(r.json()["error"]["code"], code, "{}", r.body);
    let head = r.head.to_ascii_lowercase();
    assert!(head.contains(&format!("x-should-retry: {}", status == 429)), "{head}");
    if status == 429 {
        assert!(head.lines().any(|line| line == "retry-after: 1"), "{head}");
        let text = r.json()["error"]["message"].as_str().unwrap().to_ascii_lowercase();
        for word in ["usage limit", "usage_limit", "quota", "credit", "billing"] {
            assert!(!text.contains(word), "{text}");
        }
    } else {
        assert!(!head.contains("retry-after:"));
    }
}

#[test]
fn refuses_invalid_headers_wrong_scope_and_bad_results_separately() {
    for api in [Chat, Messages, Codex] {
        let g = api.gateway(&[]);
        let mut body = api.body("original text");
        for headers in ["model-gateway-session: bad id\r\n", &SESSION.repeat(2)] {
            refusal(&api.post(&g, &body, headers), 400, "invalid_session");
        }
        let r = request_with(
            g.addr,
            "POST",
            "/v1/responses",
            &format!("Authorization: Bearer {KEY}\r\n{SESSION}"),
            Some("{}"),
        );
        refusal(&r, 400, "invalid_session");
        assert!(g.records().is_empty());
        let first = api.send(&g, &body);
        api.round(&mut body, first);
        for headers in ["model-gateway-session: other\r\n", ""] {
            let r = api.post(&g, &body, headers);
            refusal(&r, 409, "tool_results_scope_mismatch");
            assert!(r.body.contains("different account, route or session"));
        }
        let messages = body["messages"].as_array_mut().unwrap();
        messages.push(messages.last().unwrap().clone());
        let r = api.post(&g, &body, SESSION);
        refusal(&r, 409, "tool_results_mismatch");
        assert!(r.body.contains("the tool results do not match"));
        finish(&g);
    }
}

#[test]
fn user_text_cannot_turn_duplicate_or_mixed_results_into_a_fresh_request() {
    for api in [Chat, Messages, Codex, Agy] {
        for unknown in [false, true] {
            let g = api.gateway(&[]);
            let mut body = api.body("original text");
            let answer = api.send(&g, &body);
            api.round(&mut body, answer);
            let messages = body["messages"].as_array_mut().unwrap();
            let mut extra = messages.last().unwrap().clone();
            if unknown {
                if api == Messages {
                    extra["content"][0]["tool_use_id"] = json!("unknown");
                } else {
                    extra["tool_call_id"] = json!("unknown");
                }
            }
            messages.extend([extra, user("new question")]);
            refusal(&api.post(&g, &body, SESSION), 409, "tool_results_mismatch");
            assert_eq!(g.records().len(), 1);
            finish(&g);
        }
    }
}

// Keep the winning command blocked in the fake until the loser has answered.
// A second active command would time out this test instead of passing by chance.
fn race(api: Api, tools: bool) {
    let g = api.gateway(&[]);
    let other = api.body("race message");
    let mut first = other.clone();
    if tools {
        first = api.body("race tool");
        let answer = api.send(&g, &first);
        api.round(&mut first, answer);
    }
    let barrier = std::sync::Barrier::new(2);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        for body in [&first, &other] {
            let send = &tx;
            let gate = &barrier;
            let gateway = &g;
            scope.spawn(move || {
                gate.wait();
                send.send(api.post(gateway, body, SESSION)).unwrap();
            });
        }
        let loser = rx.recv_timeout(Duration::from_secs(12));
        std::fs::write(g.dir.join("release"), "ok").unwrap();
        refusal(&loser.unwrap(), 429, "session_busy");
        let winner = rx.recv_timeout(Duration::from_secs(12)).unwrap();
        assert_eq!(winner.status, 200, "{}", winner.body);
        assert!(winner.body.contains("race done"));
    });
    let records = g.records();
    let original = records.iter().find(|r| r["prompt"] == "race tool");
    if tools {
        let old = original.unwrap();
        if records.len() == 2 {
            assert!(wait_gone(pid(old), Duration::from_secs(10)));
            // The CLI may have received a disconnect from the MCP endpoint
            // while exiting. It must never have received the losing result.
            assert_ne!(old["calls"][0]["text"], "found");
        } else {
            assert_eq!(records.len(), 1);
            assert_eq!(old["calls"][0]["text"], "found");
        }
    } else {
        assert_eq!(records.len(), 1);
    }
    let status = admin(&g, json!({"cmd":"status"}));
    let expected = usize::from(api != Codex);
    assert_eq!(status["runs"].as_array().unwrap().len(), expected);
    assert_eq!(status["parked"], expected);
    finish(&g);
}

/// A session whose answer is complete is idle, not waiting for tool results; one with an open call
/// waits, and is idle once its results brought the answer.
#[test]
fn the_status_tells_a_finished_session_from_one_that_waits_for_results() {
    for api in [Chat, Messages, Codex] {
        let g = api.gateway(&[]);
        let state = |parked: usize, idle: usize| {
            // The answer can reach the client a moment before the run is put aside.
            let start = std::time::Instant::now();
            loop {
                let status = admin(&g, json!({"cmd":"status"}));
                if status["parked"] == parked && status["idle"] == idle {
                    let runs = status["runs"].as_array().unwrap();
                    assert_eq!(runs.iter().filter(|r| r["idle"] == true).count(), idle, "{status}");
                    assert!(runs.iter().all(|r| r["idle"] != true || !r["parked_secs"].is_null()), "{status}");
                    break;
                }
                assert!(start.elapsed() < Duration::from_secs(10), "{api:?}, not {parked} and {idle}: {status}");
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        let mut body = api.body("first summary");
        let call = api.send(&g, &body);
        state(1, 0);
        api.round(&mut body, call);
        api.send(&g, &body);
        // Codex keeps no process once it has answered.
        let kept = usize::from(api != Codex);
        state(kept, kept);
        finish(&g);
    }
}

#[test]
fn simultaneous_starts_and_tool_followups_have_one_winner() {
    for api in [Chat, Messages, Codex] {
        race(api, false);
        race(api, true);
    }
}

#[test]
fn already_generating_session_is_retryable() {
    let g = Chat.gateway(&[]);
    std::thread::scope(|scope| {
        let running = scope.spawn(|| Chat.send(&g, &Chat.body("race message")));
        assert_eq!(g.wait_records(1).len(), 1);
        let r = Chat.post(&g, &Chat.body("new question"), SESSION);
        std::fs::write(g.dir.join("release"), "ok").unwrap();
        refusal(&r, 429, "session_busy");
        running.join().unwrap();
    });
    finish(&g);
}

/// Codex has printed its whole turn and is closing, and its thread is not kept yet: the answer is
/// not out, so the session is busy and no second run starts in it.
#[test]
fn a_session_whose_thread_is_being_kept_is_still_answering() {
    let g = Codex.gateway(&[]);
    std::thread::scope(|scope| {
        let running = scope.spawn(|| Codex.send(&g, &Codex.body("slow exit")));
        let start = std::time::Instant::now();
        while !g.dir.join("turn-over").exists() {
            assert!(start.elapsed() < Duration::from_secs(20), "{}", g.log());
            std::thread::sleep(Duration::from_millis(5));
        }
        // The gateway gives the process two seconds more.
        refusal(&Codex.post(&g, &Codex.body("new question"), SESSION), 429, "session_busy");
        assert!(running.join().unwrap().to_string().contains("slow answer"));
    });
    finish(&g);
}

#[test]
fn replacement_recovers_the_named_keys_only_place() {
    for api in [Chat, Messages, Codex] {
        let dir = unique_dir();
        let path = dir.join("keys.json");
        let mut keys = KeyFile::default();
        let (key, _) = keys.generate("capped", KeyOptions { max_runs: Some(1), ..Default::default() }).unwrap();
        keys.save(&path).unwrap();
        let g = api.gateway(&["--keys", path.to_str().unwrap(), "--max-runs", "3"]);
        let send = |body: &Value| {
            let r = api.with_key(&g, body, SESSION, key.expose());
            assert_eq!(r.status, 200, "{}", r.body);
            api.answer(&r)
        };
        let first = send(&api.body("original text"));
        let mut changed = api.body("first summary");
        api.round(&mut changed, first);
        let second = send(&changed);
        api.result(&second, "dropped");
        assert!(send(&api.body("new question")).to_string().contains("new answer"));
        assert_eq!(g.records().len(), 3);
        finish(&g);
        drop(g);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// One session changes between Antigravity and Claude while a tool call waits: the waiting run
/// is ended and the conversation goes on in the other CLI, as from haiku to sonnet.
#[test]
fn a_change_to_or_from_antigravity_replaces_the_waiting_run() {
    for route in [Chat, Messages] {
        for (from, to) in [("haiku", AGY_MODEL), (AGY_MODEL, "haiku")] {
            for case in ["results", "results and new words", "interrupted", "a new question"] {
                let g = Agy.gateway(&["--max-runs", "1"]);
                let mut body = route.body("original text");
                body["model"] = json!(from);
                let answer = route.send(&g, &body);
                let old = pid(&g.records()[0]);
                match case {
                    "a new question" => body["messages"] = json!([user("new question")]),
                    _ => route.round(&mut body, answer),
                }
                let messages = body["messages"].as_array_mut().unwrap();
                match case {
                    "results and new words" => messages.push(user("new question")),
                    "interrupted" => {
                        messages.extend([json!({"role":"assistant","content":"stopped"}), user("new question")])
                    }
                    _ => {}
                }
                body["model"] = json!(to);
                let r = route.post(&g, &body, SESSION);
                assert_eq!(r.status, 200, "{route:?} {from} to {to}, {case}: {}", r.body);
                assert!(wait_gone(old, Duration::from_secs(10)));
                let records = g.records();
                assert_eq!(records.len(), 2, "{case}");
                let fresh = records.iter().find(|r| pid(r) != old).unwrap();
                assert_eq!(fresh["cli"] == "agy", to == AGY_MODEL);
                assert_eq!(fresh["prompt"].as_str().unwrap().contains("found"), case != "a new question");
                let why = match case {
                    "results" => "model changed",
                    "results and new words" => "new user turn after tool results",
                    _ => "new request without pending results",
                };
                assert!(g.wait_log(&format!("run restart: {why}")), "{case}: {}", g.log());
                finish(&g);
            }
        }
    }
}

/// Without a session a waiting run is known by its calls alone: a model of another CLI does not fit
/// them, whichever way the change goes.
#[test]
fn a_change_to_or_from_antigravity_without_a_session_is_refused_both_ways() {
    for (from, to) in [("haiku", AGY_MODEL), (AGY_MODEL, "haiku")] {
        for change in ["nothing", "other tools", "new words"] {
            let g = Agy.gateway(&[]);
            let mut body = Chat.body("original text");
            body["model"] = json!(from);
            let answer = Chat.answer(&Chat.post(&g, &body, ""));
            Chat.round(&mut body, answer);
            match change {
                "other tools" => body["tools"][0]["function"]["description"] = json!("new definition"),
                "new words" => body["messages"].as_array_mut().unwrap().push(user("new question")),
                _ => {}
            }
            body["model"] = json!(to);
            let refused = Chat.post(&g, &body, "");
            assert_eq!(refused.status, 409, "{from} to {to}, {change}: {}", refused.body);
            refusal(&refused, 409, "tool_results_mismatch");
            assert_eq!(g.records().len(), 1, "{from} to {to}, {change}");
            finish(&g);
        }
    }
}

/// Antigravity's own copy of a conversation is given up when its session goes on in another CLI:
/// it takes the place of one that can still be used.
#[test]
fn a_kept_antigravity_conversation_goes_with_the_change_to_another_cli() {
    for to in ["haiku", CODEX_MODEL] {
        let g = Agy.gateway(&codex_args());
        let mut body = Chat.body("new question");
        body["model"] = json!(AGY_MODEL);
        let answer = Chat.answer(&Chat.post(&g, &body, SESSION));
        let kept = std::path::PathBuf::from(g.records()[0]["db"].as_str().unwrap());
        assert!(kept.exists());
        body["messages"].as_array_mut().unwrap().extend([answer, user("second summary")]);
        body["model"] = json!(to);
        assert_eq!(Chat.post(&g, &body, SESSION).status, 200);
        let start = std::time::Instant::now();
        while kept.exists() {
            assert!(start.elapsed() < Duration::from_secs(15), "{to}: the conversation was left behind");
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

/// A new process of Antigravity's own that cannot go on in what is kept gives it up too: here the
/// request ends with a tool result that no run waits for, and the answer that would take the kept
/// one's place never comes.
#[test]
fn a_kept_antigravity_conversation_goes_when_its_session_starts_without_it() {
    let g = Agy.gateway(&[]);
    let mut body = Agy.body("new question");
    let mut answer = Agy.answer(&Agy.post(&g, &body, SESSION));
    let kept = std::path::PathBuf::from(g.records()[0]["db"].as_str().unwrap());
    assert!(kept.exists());
    let function = json!({"name":"lookup","arguments":"{}"});
    answer["tool_calls"] = json!([{"id":"call_of_a_run_that_is_gone","type":"function","function":function}]);
    let result = json!({"role":"tool","tool_call_id":"call_of_a_run_that_is_gone","content":"result only"});
    body["messages"].as_array_mut().unwrap().extend([answer, result]);
    let refused = Agy.post(&g, &body, SESSION);
    // Its process started, and ended with an error.
    assert_eq!((refused.status, g.records().len()), (400, 2), "{}", refused.body);
    let start = std::time::Instant::now();
    while kept.exists() {
        assert!(start.elapsed() < Duration::from_secs(15), "the conversation was left behind");
        std::thread::sleep(Duration::from_millis(30));
    }
    finish(&g);
}

/// The change to another CLI, or to another model of Antigravity's, does not come to a run: the
/// conversation is still there for the session's next turn.
#[test]
fn a_kept_antigravity_conversation_outlives_a_change_that_fails() {
    let g = Agy.gateway(&codex_args());
    let mut body = Chat.body("new question");
    body["model"] = json!(AGY_MODEL);
    let answer = Chat.answer(&Chat.post(&g, &body, SESSION));
    let kept = std::path::PathBuf::from(g.records()[0]["db"].as_str().unwrap());
    body["messages"].as_array_mut().unwrap().extend([answer, user("second summary")]);
    // Codex is asked for its models between the slot and the process.
    std::fs::write(g.dir.join("catalog-hold"), "").unwrap();
    let asked = || std::fs::read_to_string(g.dir.join("catalogs.log")).unwrap_or_default().lines().count();
    let before = asked();
    let mut other = body.clone();
    other["model"] = json!(CODEX_MODEL);
    let refused = std::thread::scope(|scope| {
        let changed = scope.spawn(|| Chat.post(&g, &other, SESSION));
        let start = std::time::Instant::now();
        while asked() == before {
            assert!(start.elapsed() < Duration::from_secs(15), "{}", g.log());
            std::thread::sleep(Duration::from_millis(10));
        }
        admin(&g, json!({"cmd":"drain","on":true}));
        std::fs::remove_file(g.dir.join("catalog-hold")).unwrap();
        changed.join().unwrap()
    });
    assert_eq!((refused.status, &refused.json()["error"]["code"]), (503, &json!("draining")), "{}", refused.body);
    admin(&g, json!({"cmd":"drain","on":false}));
    assert!(kept.exists());
    assert_eq!(Chat.post(&g, &body, SESSION).status, 200);
    assert!(Agy.went_on(&g), "{}", g.log());
    finish(&g);
}

/// The same change under another session, route, account or key leaves the waiting run alone.
#[test]
fn a_change_to_or_from_antigravity_keeps_sessions_routes_accounts_and_keys_apart() {
    let dir = unique_dir();
    let path = dir.join("keys.json");
    let mut keys = KeyFile::default();
    let (key, record) = keys.generate("owner", Default::default()).unwrap();
    let (other, _) = keys.generate("another", Default::default()).unwrap();
    keys.save(&path).unwrap();
    std::fs::write(dir.join("script.json"), script().to_string()).unwrap();
    let account = format!("work:{}={}", record.id, dir.display());
    for (from, to) in [("haiku", AGY_MODEL), (AGY_MODEL, "haiku")] {
        let g = Agy.gateway(&["--keys", path.to_str().unwrap(), "--claude-account", &account]);
        let own = |api: Api, body: &Value, headers: &str| api.with_key(&g, body, headers, key.expose());
        let mut body = Chat.body("original text");
        body["model"] = json!(from);
        let answer = Chat.answer(&own(Chat, &body, SESSION));
        let run = admin(&g, json!({"cmd":"status"}))["runs"][0]["id"].clone();
        Chat.round(&mut body, answer);
        let mut changed = body.clone();
        changed["model"] = json!(to);
        for headers in ["model-gateway-session: other\r\n", ""] {
            refusal(&own(Chat, &changed, headers), 409, "tool_results_scope_mismatch");
        }
        if to == "haiku" {
            let headers = format!("{SESSION}model-gateway-account: work\r\n");
            refusal(&own(Chat, &changed, &headers), 409, "tool_results_scope_mismatch");
        }
        let mut messages = Messages.body("original text");
        messages["model"] = json!(to);
        let id = &body["messages"][2]["tool_call_id"];
        messages["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":"found"}]}));
        refusal(&own(Messages, &messages, SESSION), 409, "tool_results_scope_mismatch");
        // To another key the id is one that never was.
        assert_eq!(Chat.with_key(&g, &changed, SESSION, other.expose()).status, 200);
        let runs = admin(&g, json!({"cmd":"status"}))["runs"].clone();
        assert!(runs.as_array().unwrap().iter().any(|r| r["id"] == run && !r["parked_secs"].is_null()), "{runs}");
        let r = own(Chat, &body, SESSION);
        assert!(r.body.contains("still working"), "{}", r.body);
        assert_eq!(g.records().len(), 2, "one run for each key");
        finish(&g);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// A live result belongs to its account and route, even with a new user turn after it.
#[test]
fn pending_id_in_history_still_binds_the_original_account() {
    let dir = unique_dir();
    let path = dir.join("keys.json");
    let mut keys = KeyFile::default();
    let (key, record) = keys.generate("owner", Default::default()).unwrap();
    let (other, _) = keys.generate("another", Default::default()).unwrap();
    keys.save(&path).unwrap();
    let account = format!("work:{}={}", record.id, dir.display());
    std::fs::write(dir.join("script.json"), script().to_string()).unwrap();
    let g = Agy.gateway(&["--keys", path.to_str().unwrap(), "--claude-account", &account]);
    let own = |body: &Value, headers: &str| Chat.with_key(&g, body, &format!("{SESSION}{headers}"), key.expose());
    let mut body = Chat.body("original text");
    let answer = Chat.answer(&own(&body, ""));
    let mut other_route = Messages.body("original text");
    let id = &answer["tool_calls"][0]["id"];
    other_route["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":"found"}]}));
    refusal(&Messages.with_key(&g, &other_route, SESSION, key.expose()), 409, "tool_results_scope_mismatch");
    Chat.round(&mut body, answer);
    body["messages"].as_array_mut().unwrap().push(user("new question"));
    let work = "model-gateway-account: work\r\n";
    refusal(&own(&body, work), 409, "tool_results_scope_mismatch");
    let mut earlier = body.clone();
    earlier["messages"].as_array_mut().unwrap().insert(3, json!({"role":"assistant","content":"interrupted"}));
    refusal(&own(&earlier, work), 409, "tool_results_scope_mismatch");
    let mut no_ids = body.clone();
    // Keep even the original assistant call ID, only remove the tool
    // result. Scope is checked on results, not on assistant references.
    no_ids["messages"].as_array_mut().unwrap().remove(2);
    assert_eq!(own(&no_ids, work).status, 200);
    // Another key sees the same thing for the real ID and for an unknown ID.
    for id in [body["messages"][2]["tool_call_id"].clone(), json!("unknown")] {
        let mut copy = body.clone();
        copy["messages"][1]["tool_calls"][0]["id"] = id.clone();
        copy["messages"][2]["tool_call_id"] = id;
        let r = Chat.with_key(&g, &copy, SESSION, other.expose());
        assert_eq!(r.status, 200, "{}", r.body);
        assert!(r.body.contains("new answer"));
    }
    body["messages"].as_array_mut().unwrap().pop();
    assert!(own(&body, "").body.contains("still working"));
    // As soon as the original owner has claimed the round, the very same
    // result is historical data in both cases.
    body["messages"].as_array_mut().unwrap().push(user("new question"));
    for (model, headers) in [("haiku", work), (AGY_MODEL, "")] {
        body["model"] = json!(model);
        assert_eq!(own(&body, headers).status, 200);
    }
    finish(&g);
    drop(g);
    std::fs::remove_dir_all(dir).unwrap();
}

impl Api {
    fn json_body(self, text: &str) -> Value {
        let mut body = self.body(text);
        let format =
            json!({"type":"json_schema","schema":{"type":"object"},"json_schema":{"schema":{"type":"object"}}});
        if self == Messages {
            body["output_config"] = json!({"format":format});
        } else {
            body["response_format"] = format;
        }
        body
    }

    /// The assistant message a client keeps, from a whole or a streamed answer.
    fn kept(self, g: &Gateway, body: &mut Value, stream: bool) -> Value {
        body["stream"] = json!(stream);
        let response = self.post(g, body, SESSION);
        self.kept_answer(&response, stream)
    }

    fn kept_answer(self, response: &Resp, stream: bool) -> Value {
        assert_eq!(response.status, 200, "{self:?}: {}", response.body);
        if !stream {
            return self.answer(response);
        }
        if self == Messages {
            let s = read_anthropic_sse(&response.body).0;
            let mut content = vec![json!({"type":"text","text":s.text})];
            content.extend(s.calls.iter().map(|(id, name, input)| {
                json!({"type":"tool_use","id":id,"name":name,"input":serde_json::from_str::<Value>(input).unwrap()})
            }));
            return json!({"role":"assistant","content":content});
        }
        let s = read_sse(&response.body);
        let mut answer = json!({"role":"assistant","content":s.text});
        if !s.calls.is_empty() {
            answer["tool_calls"] = s
                .calls
                .iter()
                .map(|(id, name, args)| json!({"id":id,"type":"function","function":{"name":name,"arguments":args}}))
                .collect();
        }
        answer
    }

    /// Whether the last turn went on in the kept conversation: the same process for Claude, the
    /// same thread in a second process for the others.
    fn went_on(self, g: &Gateway) -> bool {
        let records = g.records();
        if matches!(self, Chat | Messages) {
            return records.len() == 1;
        }
        let resumed =
            |r: &Value| r["resumed"] == true || r["args"].as_array().unwrap().iter().any(|a| a == "--conversation");
        records.len() == 2 && records.iter().any(resumed)
    }
}

#[test]
fn a_json_answer_sent_back_as_the_client_got_it_keeps_the_conversation() {
    let mut lost = vec![];
    for api in [Chat, Messages, Codex, Agy] {
        for (text, stream) in [
            ("json in a fence", false),
            ("json in a fence", true),
            ("json after a space", false),
            ("json after a space", true),
        ] {
            let g = api.gateway(&[]);
            let mut body = api.json_body(text);
            let mut answer = api.kept(&g, &mut body, stream);
            if text == "json in a fence" {
                assert_eq!(*api.text_mut(&mut answer), "{\"a\": 1}");
            }
            body["messages"].as_array_mut().unwrap().extend([answer, user("new question")]);
            api.kept(&g, &mut body, stream);
            if !api.went_on(&g) {
                lost.push(format!("{api:?} {text} stream={stream}"));
            }
            finish(&g);
        }
    }
    assert!(lost.is_empty(), "{lost:#?}");
}

/// Thinking between two pieces of the text changes nothing of what the session compares, whether or
/// not the client gets to see it.
#[test]
fn a_json_answer_with_thinking_inside_keeps_the_conversation() {
    for (api, shown) in [(Chat, true), (Messages, false), (Messages, true)] {
        for stream in [false, true] {
            let g = api.gateway(&[]);
            let mut body = api.json_body("json and thought");
            if shown && api == Messages {
                body["thinking"] = json!({"type":"adaptive"});
            }
            let answer = api.kept(&g, &mut body, stream);
            let text = match answer["content"].as_array() {
                Some(blocks) => blocks.iter().filter_map(|b| b["text"].as_str()).collect(),
                None => answer["content"].as_str().unwrap().to_owned(),
            };
            assert_eq!(text, "{\"a\": 1}", "{api:?} shown={shown} stream={stream}");
            assert_eq!(answer.to_string().contains("Plan it."), shown && !stream, "{answer}");
            body["messages"].as_array_mut().unwrap().extend([answer, user("new question")]);
            api.kept(&g, &mut body, stream);
            assert!(api.went_on(&g), "{api:?} shown={shown} stream={stream}: {}", g.log());
            finish(&g);
        }
    }
}

/// Both transports strip the same fence before a call.
#[test]
fn json_text_beside_a_tool_call_keeps_the_waiting_run_and_the_conversation() {
    for api in [Chat, Messages, Codex, Agy] {
        for stream in [false, true] {
            let g = api.gateway(&[]);
            let mut body = api.json_body("json and a tool");
            let mut first = api.kept(&g, &mut body, stream);
            assert_eq!(*api.text_mut(&mut first), "{\"a\": 1}");
            api.round(&mut body, first);
            let mut last = api.kept(&g, &mut body, !stream);
            assert_eq!(g.records().len(), 1, "{api:?} stream={stream}: {}", g.log());
            assert_eq!(*api.text_mut(&mut last), "{\"a\": 1}");
            body["messages"].as_array_mut().unwrap().extend([last, user("new question")]);
            api.kept(&g, &mut body, stream);
            assert!(api.went_on(&g), "{api:?} stream={stream}: {}", g.log());
            finish(&g);
        }
    }
}

#[test]
fn replay_with_stream_flipped_keeps_the_waiting_run() {
    for api in [Chat, Messages] {
        for stream in [false, true] {
            let g = api.gateway(&[]);
            let mut body = api.json_body("json between tools");
            let first = api.kept(&g, &mut body, false);
            api.round(&mut body, first);

            let mut original = api.kept(&g, &mut body, stream);
            let mut replay = api.kept(&g, &mut body, !stream);
            assert_eq!(*api.text_mut(&mut original), "{\"a\": 1}");
            assert_eq!(*api.text_mut(&mut replay), *api.text_mut(&mut original));
            assert_eq!(api.result(&replay, "found"), api.result(&original, "found"));

            api.round(&mut body, replay);
            let mut last = api.kept(&g, &mut body, stream);
            assert_eq!(*api.text_mut(&mut last), "finished");
            assert_eq!(g.records().len(), 1, "{api:?} stream={stream}: {}", g.log());
            finish(&g);
        }
    }
}

#[test]
fn without_a_session_new_tools_or_user_words_do_not_hide_results_that_do_not_match() {
    for api in [Chat, Messages, Codex] {
        for fault in ["duplicate", "unknown", "another run"] {
            for change in ["user", "tools"] {
                let g = api.gateway(&[]);
                let mut body = api.body("original text");
                let answer = api.answer(&api.post(&g, &body, ""));
                api.round(&mut body, answer);
                let messages = body["messages"].as_array_mut().unwrap();
                let mut extra = messages.last().unwrap().clone();
                if fault == "unknown" {
                    if api == Messages {
                        extra["content"][0]["tool_use_id"] = json!("unknown");
                    } else {
                        extra["tool_call_id"] = json!("unknown");
                    }
                } else if fault == "another run" {
                    extra = api.result(&api.answer(&api.post(&g, &api.body("original text"), "")), "found");
                }
                messages.push(extra);
                let runs = g.records().len();
                if change == "user" {
                    messages.push(user("new question"));
                } else if api == Messages {
                    body["tools"][0]["description"] = json!("new definition");
                } else {
                    body["tools"][0]["function"]["description"] = json!("new definition");
                }
                let r = api.post(&g, &body, "");
                assert_eq!(r.status, 409, "{api:?} {fault} {change}: {}", r.body);
                refusal(&r, 409, "tool_results_mismatch");
                assert_eq!(g.records().len(), runs);
                g.assert_no_cli_left();
            }
        }
    }
}

#[test]
fn only_limits_of_the_conversation_end_a_kept_session() {
    for api in [Chat, Codex] {
        for (name, value, keeps) in [
            ("heartbeat", "20", true),
            ("max-messages", "2000", true),
            ("run-timeout", "7200", true),
            ("output-tokens", "64000", false),
            ("ignore-max-tokens-from", "16000", false),
            ("client-note", "off", false),
            ("thinking", "always", false),
        ] {
            let g = api.gateway(&[]);
            let mut body = api.body("json after a space");
            let answer = api.send(&g, &body);
            admin(&g, json!({"cmd":"set","name":name,"value":value}));
            body["messages"].as_array_mut().unwrap().extend([answer, user("new question")]);
            api.send(&g, &body);
            assert_eq!(api.went_on(&g), keeps, "{api:?} {name}: {}", g.log());
            finish(&g);
        }
    }
}

#[test]
fn review_stateless_tool_response_replays_on_the_same_key_only() {
    let dir = unique_dir();
    let keys_path = dir.join("keys.json");
    let mut keys = KeyFile::default();
    let (a, _) = keys.generate("a", KeyOptions::default()).unwrap();
    let (b, _) = keys.generate("b", KeyOptions::default()).unwrap();
    keys.save(&keys_path).unwrap();
    for backend in [Chat, Codex, Agy] {
        for path in ["/v1/chat/completions", "/v1/messages", "/v1/responses"] {
            let g = backend.gateway(&["--keys", keys_path.to_str().unwrap()]);
            let context = format!("{backend:?} {path}");
            let with_key = |body: &Value, key: &str| g.request("POST", path, Some(key), Some(&body.to_string()));
            let post = |body: &Value| with_key(body, a.expose());
            let mut body = backend.body("original text");
            let wire = if path == "/v1/messages" { Messages } else { Chat };
            if path == "/v1/responses" {
                body["input"] = body.as_object_mut().unwrap().remove("messages").unwrap();
                body["tools"][0] = body["tools"][0]["function"].clone();
                body["tools"][0]["type"] = json!("function");
                body["max_output_tokens"] = body.as_object_mut().unwrap().remove("max_tokens").unwrap();
            } else if wire == Messages {
                body["tools"] = Messages.body("original text")["tools"].clone();
            } else {
                body["stream_options"] = json!({"include_usage": true});
            }

            let first = post(&body);
            assert_eq!(first.status, 200, "{context}: {}", first.body);
            let call_id = |answer: &Resp| {
                let id = if path == "/v1/responses" {
                    answer.json()["output"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|item| item["type"] == "function_call")
                        .unwrap()["call_id"]
                        .clone()
                } else {
                    let result = wire.result(&wire.answer(answer), "");
                    if wire == Messages {
                        result["content"][0]["tool_use_id"].clone()
                    } else {
                        result["tool_call_id"].clone()
                    }
                };
                id.as_str().unwrap().to_owned()
            };
            if path == "/v1/responses" {
                let input = body["input"].as_array_mut().unwrap();
                input.extend(first.json()["output"].as_array().unwrap().iter().cloned());
                input.push(json!({"type":"function_call_output","call_id":call_id(&first),"output":"found"}));
            } else {
                wire.round(&mut body, wire.answer(&first));
            }
            let original = post(&body);
            assert_eq!(original.status, 200, "{context}: {}", original.body);
            let usage = || admin(&g, json!({"cmd":"usage","days":1}))["usage"]["total"].clone();
            let before = usage();

            let other = with_key(&body, b.expose());
            assert_eq!(other.status, 409, "{context}: {}", other.body);
            assert_eq!(other.json()["error"]["code"], "tool_results_scope_mismatch");
            let repeat = post(&body);
            assert_eq!(repeat.status, 200, "{context}: {}", repeat.body);
            assert_eq!(repeat.json(), original.json());
            body["stream"] = json!(true);
            let stream = post(&body);
            assert_eq!(stream.status, 200, "{context}: {}", stream.body);
            assert!(stream.body.contains(&call_id(&original)), "{context}: {}", stream.body);

            let after = usage();
            for field in ["runs", "input", "output", "cache_read", "cache_creation"] {
                assert_eq!(before[field], after[field], "{context} {field}");
            }
            assert_eq!(g.records().len(), 1, "{context}: {}", g.log());
            finish(&g);
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn idle_claude_replays_the_final_tool_answer_until_the_next_user_turn() {
    for api in [Chat, Messages] {
        for stream in [false, true] {
            let g = api.gateway(&[]);
            let prompt = "repeat this question";
            let mut body = api.json_body(prompt);
            let first = api.kept(&g, &mut body, false);
            api.round(&mut body, first);

            let mut original = api.kept(&g, &mut body, stream);
            let usage = || admin(&g, json!({"cmd":"usage","days":1}))["usage"]["total"].clone();
            let before = usage();
            assert_eq!(*api.text_mut(&mut original), "  {\"a\": 1}");
            for mode in [stream, !stream] {
                let mut replay = api.kept(&g, &mut body, mode);
                assert_eq!(*api.text_mut(&mut replay), *api.text_mut(&mut original));
            }
            let after = usage();
            for field in ["runs", "input", "output", "cache_read", "cache_creation"] {
                assert_eq!(before[field], after[field], "{api:?} stream={stream}: {field}");
            }

            let old = body.clone();
            body["messages"].as_array_mut().unwrap().extend([original, user(prompt)]);
            let mut next = api.kept(&g, &mut body, false);
            assert_eq!(*api.text_mut(&mut next), "next turn");
            assert_eq!(g.records().len(), 1, "{api:?} stream={stream}: {}", g.log());
            refusal(&api.post(&g, &old, SESSION), 409, "tool_response_unavailable");
            finish(&g);
        }
    }
}

#[test]
fn safety_stop_without_a_tool_call_keeps_the_next_session_turn_in_the_same_process() {
    let script = json!({"scenarios":[{"when":"safety then text","steps":[
        {"text":"First"},{"refuse":{}},{"message_start":"claude-sonnet-5-6"},{"text":"Second"}
    ]}]});
    let g = Gateway::start(script, &[], Some(KEY));
    let mut body = Chat.body("safety then text");
    let answer = Chat.post(&g, &body, SESSION);
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert_eq!(answer.json()["gateway_safety_stops"][0]["continued"], true);
    let mut assistant = Chat.answer(&answer);
    assert_eq!(*Chat.text_mut(&mut assistant), "First\n\nSecond");
    let first_pid = pid(&g.records()[0]);

    body["messages"].as_array_mut().unwrap().extend([assistant, user("just the new turn")]);
    assert_eq!(*Chat.text_mut(&mut Chat.kept(&g, &mut body, true)), "next turn");
    let records = g.records();
    assert_eq!(records.len(), 1, "the gateway restarted the kept session: {}", g.log());
    assert_eq!(pid(&records[0]), first_pid);
    let inputs = records[0]["stdin_json"].as_array().unwrap();
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[1]["message"]["content"], json!([{"type":"text","text":"just the new turn"}]));
    finish(&g);
}

#[test]
fn safety_stop_survives_tool_calls_retries_and_the_next_turn_without_restarting_claude() {
    const STOPS: &str = "gateway_safety_stops";
    let lookup = json!({"name":"lookup","input":{"city":"Paris","day":1}});
    let script = json!({"scenarios":[{"when":"safety tool round","steps":[
        {"tools":[lookup]},
        {"text":"First"}, {"refuse":{"request_id":"req_stop"}},
        {"message_start":"claude-sonnet-5-6"}, {"thinking":["Recovered plan."]}, {"text":"Second"},
        {"tools":[lookup],"parked_notice":{"type":"system","subtype":"model_refusal_fallback",
            "request_id":"req_stop","original_model":"claude-opus-5-6","fallback_model":"claude-sonnet-5-6",
            "api_refusal_category":"future_category"}},
        {"echo":true}
    ]}]});
    let notices = |resp: &Resp, stream: bool| -> Vec<Value> {
        if !stream {
            return resp.json()[STOPS].as_array().unwrap().clone();
        }
        resp.body
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .filter_map(|v| v[STOPS].as_array().cloned())
            .flatten()
            .collect()
    };
    let visible = |answer: &Value| -> String {
        match answer["content"].as_array() {
            Some(blocks) => blocks.iter().filter_map(|b| b["text"].as_str()).collect(),
            None => answer["content"].as_str().unwrap().to_owned(),
        }
    };
    for (api, stream) in [(Chat, true), (Messages, false)] {
        let g = Gateway::start(script.clone(), &[], Some(KEY));
        let mut body = api.body("safety tool round");
        if api == Messages {
            body["thinking"] = json!({"type":"adaptive"});
        }
        let first_tool = api.kept(&g, &mut body, false);
        let first_pid = pid(&g.records()[0]);
        api.round(&mut body, first_tool);

        body["stream"] = json!(stream);
        let second = api.post(&g, &body, SESSION);
        let second_tool = api.kept_answer(&second, stream);
        assert_eq!(visible(&second_tool), "First\n\nSecond");
        // Chat streams already omit thinking between text deltas; Messages can show it.
        assert_eq!(second.body.contains("Recovered plan."), api == Messages, "{api:?}: {}", second.body);
        let first = notices(&second, stream);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0]["id"], 1);
        assert_eq!(first[0]["continued"], true);
        assert_eq!(first[0]["continued_model"], "claude-sonnet-5-6");
        assert!(first[0]["category"].is_null(), "CLI notice is after the tool boundary");
        let run = first[0]["run"].as_str().unwrap();

        // The prior tool result is submitted again in the other wire mode. It must replay
        // the parked answer (including its stop and call id), not run the tool twice.
        body["stream"] = json!(!stream);
        let replay = api.post(&g, &body, SESSION);
        let replayed_tool = api.kept_answer(&replay, !stream);
        assert_eq!(notices(&replay, !stream), first);
        assert_eq!(api.result(&replayed_tool, "found"), api.result(&second_tool, "found"));
        assert_eq!(visible(&replayed_tool), "First\n\nSecond");

        api.round(&mut body, second_tool);
        let done = api.post(&g, &body, SESSION);
        let assistant = api.kept_answer(&done, !stream);
        assert_eq!(visible(&assistant), "lookup=found;");
        let update = notices(&done, !stream);
        assert_eq!(update.len(), 1);
        assert_eq!(update[0]["run"], run);
        assert_eq!(update[0]["id"], 1);
        assert_eq!(update[0]["category"], "future_category");

        body["messages"].as_array_mut().unwrap().extend([assistant, user("new words only")]);
        let next = api.kept(&g, &mut body, stream);
        assert_eq!(visible(&next), "next turn");
        let records = g.records();
        assert_eq!(records.len(), 1, "the gateway restarted the kept session: {}", g.log());
        assert_eq!(pid(&records[0]), first_pid);
        assert_eq!(records[0]["calls"].as_array().unwrap().len(), 2);
        let inputs = records[0]["stdin_json"].as_array().unwrap();
        assert_eq!(inputs.len(), 2);
        assert_eq!(inputs[1]["message"]["content"], json!([{"type":"text","text":"new words only"}]));
        assert!(!records[0]["stdin_json"].to_string().contains(STOPS));
        finish(&g);
    }
}

#[test]
fn review_oversized_parked_response_is_a_non_retryable_conflict() {
    let scripted = json!({"scenarios":[{"when":"original text","steps":[
        {"tools":[{"name":"lookup","input":{"city":"Paris"}}]},
        {"big_text":400_000},
        {"tools":[{"name":"lookup","input":{"city":"Oslo"}}]},
        {"text":"finished"}
    ]}]});
    let g = Gateway::start(scripted, &[], Some(KEY));
    let mut body = Chat.body("original text");
    body["max_tokens"] = json!(128000);
    let first = Chat.post(&g, &body, "");
    Chat.round(&mut body, Chat.answer(&first));
    let original = Chat.post(&g, &body, "");
    assert_eq!(original.status, 200, "{}", g.log());
    assert!(original.body.len() > 400_000);
    let again = Chat.post(&g, &body, "");
    assert_eq!(again.status, 409, "{}", again.status);
    assert_eq!(again.json()["error"]["code"], "tool_response_unavailable");
    assert_eq!(again.header("x-should-retry"), Some("false"));
    assert!(again.header("retry-after").is_none());
    Chat.round(&mut body, Chat.answer(&original));
    assert!(Chat.post(&g, &body, "").body.contains("finished"));
    assert_eq!(g.records().len(), 1);
}

/// A run started on Chat and continued on Messages: what the Messages answer used is counted
/// there, also when its client leaves before it has read the end.
#[test]
fn unread_tokens_count_on_the_route_that_was_answering() {
    let g = Chat.gateway(&[]);
    let tokens = || {
        let usage = admin(&g, json!({"cmd":"usage","days":1}))["usage"]["by_route"].clone();
        ["chat", "messages"].map(|route| {
            let row = usage.as_array().unwrap().iter().find(|r| r["name"] == route).cloned().unwrap_or_default();
            ["input", "output", "cache_read", "cache_creation"].map(|k| row[k].as_u64().unwrap_or_default())
        })
    };
    let follow = || {
        let mut first = Chat.body("tool then flood");
        first["max_tokens"] = json!(64000);
        let answer = Chat.answer(&Chat.post(&g, &first, ""));
        let mut body = Messages.body("tool then flood");
        body["max_tokens"] = json!(64000);
        let id = &answer["tool_calls"][0]["id"];
        assert!(id.is_string(), "{answer}");
        let result = json!({"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":"found"}]});
        body["messages"].as_array_mut().unwrap().push(result);
        body
    };
    assert_eq!(Messages.post(&g, &follow(), "").status, 200);
    g.assert_no_cli_left();
    let one = tokens();
    assert!(one[0][1] > 0 && one[1][1] > 0, "{one:?}");
    let mut body = follow();
    body["stream"] = json!(true);
    let unread = send(g.addr, "POST", "/v1/messages", Some(KEY), Some(&body.to_string()), false);
    g.assert_no_cli_left();
    drop(unread);
    let twice = one.map(|row| row.map(|n| 2 * n));
    let start = std::time::Instant::now();
    while tokens() != twice && start.elapsed().as_secs() < 5 {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(tokens(), twice);
    assert_eq!(g.records().len(), 2);
}
