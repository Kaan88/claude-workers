//! model-gateway: the Claude Code CLI behind the OpenAI (chat completions, Responses, legacy
//! completions) and the Anthropic Messages protocols, for any client or harness.
//!
//! A client sends a request of either protocol; each one becomes (or continues) a run of
//! `claude -p` with every built-in tool switched off. When the request offers tools, the gateway
//! is itself the only MCP server of that run: the CLI's tool calls are handed to the client as
//! the protocol's tool calls, the run is parked, and the client's next request (carrying the tool
//! results) resumes it. Models named with `--codex-model` run OpenAI's Codex CLI instead, locked
//! down by the switches in `codex`, with the same parking of tool calls. See README.md.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod access;
mod account_names;
pub mod admin;
pub mod agy;
pub mod anthropic;
pub mod auth;
mod claude_catalog;
pub mod cli;
pub mod cloudflare;
pub mod codex;
mod codex_rollout;
pub mod completions;
pub mod config;
pub mod ctl;
mod discovery;
mod effort;
pub mod http;
pub mod image;
mod image_output;
mod image_work;
mod images;
pub mod keys;
pub mod limits;
pub mod log;
pub mod mcp;
pub mod migrate;
mod multipart;
pub mod openai;
pub mod panel;
pub mod public;
pub mod recent;
pub mod remote;
pub mod responses;
pub mod run;
pub mod secret;
pub mod server;
pub mod state;
pub mod stream;
mod thinking_display;
pub mod unit;
pub mod usage;
pub mod web;
