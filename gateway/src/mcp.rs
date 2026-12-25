//! The gateway's own MCP endpoint: the only MCP server of each CLI run that has tools.
//!
//! It listens on loopback only, on its own port, at `/mcp/<run id>`, and answers nothing (an
//! empty 401) unless the request carries that run's random secret. It speaks just enough
//! JSON-RPC over plain `application/json` for the CLI: `initialize`, `tools/list` with the client's
//! tools, and `tools/call`, which waits for the client's result. The result is passed to the CLI
//! unchanged as the tool's text content (marked as an error when the client says it is one); the
//! gateway adds nothing to it. Only a result too long for the Antigravity CLI goes in parts, the
//! later ones through a tool of the gateway's own (see `agy::LongResults`).
//!
//! The Claude CLI says which of the model's tool uses a call belongs to
//! (`_meta.claudecode/toolUseId`). The Codex CLI does not, and for its runs the call itself is
//! the model's tool use: its name, its arguments and Codex's own id for it (`_meta.callId`).

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use hyper::header::AUTHORIZATION;
use hyper::{Method, Request, Response};
use serde_json::{json, Value};
use tokio::sync::oneshot;

use crate::http::{self, Body};
use crate::image::Image;
use crate::log;
use crate::openai;
use crate::run::{Asked, Backend, McpCall, RunHandle};
use crate::state::State;

pub async fn handle(state: Arc<State>, _peer: SocketAddr, req: Request<Incoming>) -> Response<Body> {
    let start = Instant::now();
    let method = http::method_name(req.method());
    let resp = dispatch(&state, req).await;
    http::logged(resp, "mcp", method, "/mcp", start, None, None)
}

fn unauthorized() -> Response<Body> {
    http::response(401, None, Body::empty())
}

async fn dispatch(state: &State, req: Request<Incoming>) -> Response<Body> {
    let Some(run_id) = req.uri().path().strip_prefix("/mcp/") else { return unauthorized() };
    let Some(run) = state.registry.run(run_id) else { return unauthorized() };
    let Some(pass) = req.headers().get(AUTHORIZATION).and_then(|h| run.pass_of(h.as_bytes())) else {
        return unauthorized();
    };
    if req.method() != Method::POST {
        return http::response(405, None, Body::empty());
    }
    let limit = state.config.limits.max_body + 64 * 1024;
    let body = match Limited::new(req.into_body(), limit).collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(_) => return http::response(413, None, Body::empty()),
    };
    // Its process may have been replaced while the body came.
    if !run.has_pass(pass) {
        return unauthorized();
    }
    let Ok(message) = serde_json::from_slice::<Value>(&body) else {
        return rpc(Value::Null, Err((-32700, "parse error")));
    };
    let Some(id) = message.get("id").cloned() else {
        // A notification (such as notifications/initialized): accepted, no answer.
        return http::response(202, None, Body::empty());
    };
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    match message.get("method").and_then(Value::as_str) {
        Some("initialize") => {
            let version = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("2025-06-18");
            rpc(
                id,
                Ok(json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "model-gateway", "version": env!("CARGO_PKG_VERSION")},
                })),
            )
        }
        Some("ping") => rpc(id, Ok(json!({}))),
        Some("tools/list") => {
            let mut tools: Vec<Value> = run
                .tools
                .iter()
                // A name too long for the CLI goes by a short alias (see `openai::cli_tool_name`).
                .map(|t| {
                    json!({"name": openai::cli_tool_name(&t.name), "description": t.description,
                        "inputSchema": t.parameters,
                        "_meta": {"anthropic/maxResultSizeChars": MAX_RESULT_CHARS}})
                })
                .collect();
            if let Some(long) = &run.long_results {
                if !run.tools.is_empty() {
                    tools.push(long.definition());
                }
                tools.push(long.viewer());
            }
            if let Some(tx) = &run.terminal_tools {
                let _ = tx.try_send(());
            }
            rpc(id, Ok(json!({ "tools": tools })))
        }
        Some("tools/call") => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            if let Some(long) = run.long_results.as_ref().filter(|long| !run.tools.is_empty() && long.tool == name) {
                let Some(part) = run.with_pass(pass, || long.part(&params["arguments"])) else {
                    return unauthorized();
                };
                return rpc(
                    id,
                    Ok(match part {
                        Ok(text) => json!({"content": [{"type": "text", "text": text}], "isError": false}),
                        Err(why) => tool_error(&why),
                    }),
                );
            }
            if let Some(long) = run.long_results.as_ref().filter(|long| name == long.view) {
                let Some(picture) = run.with_pass(pass, || long.picture(&params["arguments"])) else {
                    return unauthorized();
                };
                return rpc(
                    id,
                    Ok(match picture {
                        Ok(image) => {
                            match crate::image_output::pieces(image, &params["arguments"]["region"], &long.view).await {
                                Ok(view) => json!({"content": view.content, "isError": false}),
                                Err(why) => tool_error(why),
                            }
                        }
                        Err(why) => tool_error(why),
                    }),
                );
            }
            if matches!(Backend::of(&state.routing(), &run.model), Backend::Codex | Backend::Agy) {
                // An id of the gateway's own when Codex gave none: it only tells the calls of a
                // run apart, and never leaves the gateway.
                let given = crate::codex::call_id(&params).map(Ok);
                let Ok(call_id) = given.unwrap_or_else(|| crate::secret::random_hex(16)) else {
                    return rpc(id, Ok(tool_error(crate::run::INTERNAL)));
                };
                let asked = Asked::Call(crate::codex::call_arguments(&params));
                return held(run.as_ref(), id, (call_id, pass), name, asked).await;
            }
            let tool_use_id = params
                .get("_meta")
                .and_then(|m| m.get("claudecode/toolUseId"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let Some(tool_use_id) = tool_use_id else {
                // Without it the call cannot be matched to the model's tool use; the CLI must have
                // changed. Said once in the log, loudly, and with no content.
                if !NO_TOOL_USE_ID.swap(true, Ordering::Relaxed) {
                    log::line(format_args!(
                        "WARNING: a tool call came without the CLI's tool use id (_meta.claudecode/toolUseId); \
                         this CLI version is not supported by the gateway, and no tool call can work"
                    ));
                }
                return rpc(id, Ok(tool_error(NO_ID)));
            };
            held(run.as_ref(), id, (tool_use_id, pass), name, Asked::Result).await
        }
        _ => rpc(id, Err((-32601, "method not found"))),
    }
}

/// The longest text result the CLI gives the model whole (the most it accepts here). Above its
/// default of 50,000 characters it saves the result to a file on this machine, which the
/// client's tools cannot read, and the model gets only a note.
const MAX_RESULT_CHARS: u32 = 500_000;

/// Hands a call to its run and waits, with the request open, for the client's result.
async fn held(
    run: &RunHandle,
    id: Value,
    (tool_use_id, pass): (String, u32),
    name: String,
    asked: Asked,
) -> Response<Body> {
    let (reply, answer) = oneshot::channel();
    if !run.call(McpCall { tool_use_id, name, asked, reply, pass }).await {
        return rpc(id, Ok(tool_error("the run has ended")));
    }
    match answer.await {
        Ok(mut reply) => {
            if let Some(long) = &run.long_results {
                long.mark_most_pictures(&mut reply);
                reply.text = long.first(reply.text, reply.is_error, reply.notes);
            }
            let mut content = Vec::new();
            let mut is_error = reply.is_error;
            if let Some(long) = &run.long_results {
                for image in reply.images {
                    match crate::image_output::pieces(image.into(), &Value::Null, &long.view).await {
                        Ok(view) => {
                            if let Some(original) = view.zoom_source {
                                long.add_pictures([Arc::unwrap_or_clone(original)]);
                            }
                            content.extend(view.content);
                        }
                        Err(why) => {
                            if !reply.text.is_empty() {
                                reply.text.push_str("\n\n");
                            }
                            reply.text.push_str(why);
                            is_error = true;
                        }
                    }
                }
            } else {
                content.extend(reply.images.iter().map(Image::mcp_block));
            }
            content.insert(0, json!({"type": "text", "text": reply.text}));
            rpc(id, Ok(json!({"content": content, "isError": is_error})))
        }
        Err(_) => rpc(id, Ok(tool_error("the run has ended"))),
    }
}

/// Set once the missing tool use id was logged.
static NO_TOOL_USE_ID: AtomicBool = AtomicBool::new(false);

/// The tool's error when the CLI sent no tool use id.
pub const NO_ID: &str = "the gateway cannot run this tool call: the Claude CLI did not say which tool use it \
     belongs to (claudecode/toolUseId is missing; the CLI version is not supported)";

fn tool_error(message: &str) -> Value {
    json!({"content": [{"type": "text", "text": message}], "isError": true})
}

fn rpc(id: Value, result: Result<Value, (i64, &'static str)>) -> Response<Body> {
    let body = match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err((code, message)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
    };
    http::json(200, body.to_string())
}
