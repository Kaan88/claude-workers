//! The image tool result in Codex 0.173's private session rollout. Its `exec --json` stream
//! carries the turn outcome and agent messages, but leaves out this tool's result.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::stream::Usage;
use serde_json::Value;

const MAX_SCAN: u64 = 64 * 1024 * 1024;
const MAX_LINE: u64 = 256 * 1024;
const DATE_PARTS: [usize; 3] = [4, 2, 2];
const MAX_ENTRIES: usize = 32;
const MAX_CALLS: usize = 16;

/// Cumulative counters suppress duplicates across both rollout formats. Only a complete
/// line advances the cursor; a writer can still be finishing the last record.
#[derive(Default, Clone, Copy)]
pub(crate) struct Progress {
    offset: u64,
    previous_turns: Usage,
    reported: Usage,
    // A late record after a missed boundary may cover multiple responses.
    missed: bool,
}

impl Progress {
    pub fn resumed(offset: u64, previous_turns: Usage) -> Self {
        Self { offset, previous_turns, reported: previous_turns, ..Self::default() }
    }
    pub fn remaining(&self, total: Usage) -> Usage {
        let prev = self.reported;
        Usage {
            input: total.input.saturating_sub(prev.input),
            cache_read: total.cache_read.saturating_sub(prev.cache_read),
            cache_creation: total.cache_creation.saturating_sub(prev.cache_creation),
            output: total.output.saturating_sub(prev.output),
            thinking: total.thinking.saturating_sub(prev.thinking),
            ..total
        }
    }

    pub fn advance(&mut self, home: &Path, thread: &str) -> Option<Usage> {
        let root = home.join("sessions");
        if !fs::symlink_metadata(&root).ok()?.is_dir() {
            return None;
        }
        let path = find(&root, &DATE_PARTS, &format!("-{thread}.jsonl"))?;
        let mut file = File::open(path).ok()?;
        file.seek(SeekFrom::Start(self.offset)).ok()?;
        let mut reader = BufReader::new(file.take(MAX_SCAN.saturating_sub(self.offset)));
        let mut line = Vec::new();
        let mut total = self.reported;
        let mut early = false;
        loop {
            line.clear();
            let mut n = reader.by_ref().take(MAX_LINE + 1).read_until(b'\n', &mut line).ok()?;
            if n == 0 {
                break;
            }
            if n as u64 > MAX_LINE && !line.ends_with(b"\n") {
                let skipped = reader.skip_until(b'\n').ok()?;
                n += skipped;
                self.offset += n as u64;
                continue;
            }
            if !line.ends_with(b"\n") {
                break;
            }
            self.offset += n as u64;
            if n as u64 > MAX_LINE || !line.windows(6).any(|w| w == b"token_") {
                continue;
            }
            let Ok(row) = serde_json::from_slice::<Value>(&line) else { continue };
            let p = &row["payload"];
            // Codex records provider usage at response completion, before waiting
            // for tools. The legacy notification may arrive only after they return.
            let record = row["type"] == "token_usage_record";
            let v = if record && p["thread_id"] == thread {
                &p["turn_token_usage"]
            } else if row["type"] == "event_msg" && p["type"] == "token_count" {
                &p["info"]["total_token_usage"]
            } else {
                continue;
            };
            let mut next = crate::codex::counts(v);
            let valid_input = v["input_tokens"].as_u64().is_some_and(|n| n >= next.cache_read);
            // Early records restart at each user turn; token_count and stdout
            // include all previous turns of a resumed thread.
            if record {
                next.add(&self.previous_turns)
            }
            if valid_input
                && v["output_tokens"].is_u64()
                && next.thinking <= next.output
                && next.input >= total.input
                && next.cache_read >= total.cache_read
                && next.output >= total.output
                && next.thinking >= total.thinking
                && next.cache_creation >= total.cache_creation
            {
                early = record || (early && next == total);
                total = next;
            }
        }
        let mut delta = self.remaining(total);
        self.reported = total;
        if delta == Usage::default() {
            return None;
        }
        self.missed |= !early;
        delta.provisional = self.missed;
        Some(delta)
    }

    pub fn mark_missed(&mut self) {
        self.missed = true;
    }
}

#[derive(Debug, Default)]
pub enum Report {
    #[default]
    Unavailable,
    Available,
    Failed(Failure),
}

#[derive(Debug)]
pub enum Failure {
    Upstream { status: u16, error: Value },
    Tool(String),
}

/// Searches only the run's private dated folders, matching the thread reported on stdout.
/// Large image and input records are skipped without allocating their full lines.
pub fn read(home: &Path, thread: &str) -> Report {
    let root = home.join("sessions");
    if !fs::symlink_metadata(&root).is_ok_and(|meta| meta.is_dir()) {
        return Report::Unavailable;
    }
    let suffix = format!("-{thread}.jsonl");
    let Some(file) = find(&root, &DATE_PARTS, &suffix).and_then(|path| File::open(path).ok()) else {
        return Report::Unavailable;
    };
    scan(BufReader::new(file.take(MAX_SCAN)))
}

pub(crate) fn intact(home: &Path, thread: &str, offset: u64) -> bool {
    let root = home.join("sessions");
    fs::symlink_metadata(&root).is_ok_and(|m| m.is_dir())
        && find(&root, &DATE_PARTS, &format!("-{thread}.jsonl"))
            .and_then(|p| fs::metadata(p).ok())
            .is_some_and(|m| m.len() == offset)
}

pub(crate) fn checkpoint(home: &Path, thread: &str, offset: u64) -> Option<u64> {
    let root = home.join("sessions");
    if !fs::symlink_metadata(&root).ok()?.is_dir() {
        return None;
    }
    let mut file = File::open(find(&root, &DATE_PARTS, &format!("-{thread}.jsonl"))?).ok()?;
    let end = file.metadata().ok()?.len();
    if end <= offset || end > MAX_SCAN {
        return None;
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut reader = BufReader::new(file.take(end - offset));
    let mut line = Vec::new();
    let mut complete = false;
    loop {
        line.clear();
        if reader.by_ref().take(8 * 1024 * 1024).read_until(b'\n', &mut line).ok()? == 0 {
            break;
        }
        if !line.ends_with(b"\n") {
            return None;
        }
        let row: Value = serde_json::from_slice(&line).ok()?;
        if row["type"] == "event_msg" && row["payload"]["type"] == "task_complete" {
            complete = true;
        }
        if row["type"] == "compacted" || row["payload"]["type"] == "context_compacted" {
            return None;
        }
    }
    complete.then_some(end)
}

fn find(dir: &Path, date: &[usize], suffix: &str) -> Option<PathBuf> {
    for entry in fs::read_dir(dir).ok()?.take(MAX_ENTRIES).flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if let Some((&digits, rest)) = date.split_first() {
            if kind.is_dir() && name.len() == digits && name.bytes().all(|b| b.is_ascii_digit()) {
                if let Some(path) = find(&entry.path(), rest, suffix) {
                    return Some(path);
                }
            }
        } else if kind.is_file() && name.starts_with("rollout-") && name.ends_with(suffix) {
            return Some(entry.path());
        }
    }
    None
}

fn scan(mut reader: impl BufRead) -> Report {
    let mut calls = HashSet::new();
    let mut recorded = false;
    let mut failed = false;
    let mut output = None;
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.by_ref().take(MAX_LINE + 1).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(n) if n as u64 > MAX_LINE => {
                if !line.ends_with(b"\n") && reader.skip_until(b'\n').is_err() {
                    break;
                }
                continue;
            }
            Ok(_) => {}
        }
        let Ok(record) = serde_json::from_slice::<Value>(&line) else { continue };
        let Some(kind) = record["type"].as_str() else { continue };
        recorded = true;
        let payload = &record["payload"];
        if kind == "event_msg" && payload["type"] == "item_completed" {
            let item = &payload["item"];
            failed |=
                item["type"] == "Extension" && item["kind"] == "image_gen.generation" && item["status"] == "failed";
        }
        if kind != "response_item" {
            continue;
        }
        let Some(id) = payload["call_id"].as_str().filter(|id| !id.is_empty() && id.len() <= 200) else {
            continue;
        };
        match payload["type"].as_str() {
            Some("custom_tool_call") if calls.len() < MAX_CALLS => {
                if payload["input"].as_str().is_some_and(|input| {
                    input.split("tools.image_gen__imagegen").skip(1).any(|rest| rest.trim_start().starts_with('('))
                }) {
                    calls.insert(id.to_owned());
                }
            }
            Some("custom_tool_call_output") if calls.remove(id) => {
                if let Some(message) = failure_text(&payload["output"]) {
                    output = Some(message.to_owned());
                }
            }
            _ => {}
        }
    }
    if let Some(message) = output.filter(|message| failed || message.starts_with("image generation failed:")) {
        return Report::Failed(tool_failure(message));
    }
    if failed {
        return Report::Failed(Failure::Tool("the Codex image tool reported a failure".to_owned()));
    }
    if recorded {
        Report::Available
    } else {
        Report::Unavailable
    }
}

fn failure_text(output: &Value) -> Option<&str> {
    fn script_error(text: &str) -> Option<&str> {
        text.strip_prefix("Script error:\n")
            .or_else(|| text.strip_prefix("Script error:\r\n"))
            .map(str::trim)
            .filter(|message| !message.is_empty())
    }
    if let Some(text) = output.as_str() {
        return script_error(text);
    }
    output.as_array()?.iter().filter_map(|part| part["text"].as_str()).find_map(script_error)
}

fn tool_failure(message: String) -> Failure {
    if let Some((status, error)) = http_error(&message) {
        if (400..500).contains(&status) {
            return Failure::Upstream { status, error };
        }
        if let Some(text) = error["message"].as_str() {
            return Failure::Tool(text.to_owned());
        }
    }
    Failure::Tool(message)
}

fn http_error(message: &str) -> Option<(u16, Value)> {
    let http = message.strip_prefix("image generation failed: http ")?;
    let (heading, body) = http.split_once(": ")?;
    let status = heading.split_whitespace().next()?.parse().ok()?;
    let mut envelope: Value = if let Some(quoted) = body.strip_prefix("Some(").and_then(|body| body.strip_suffix(')')) {
        let json: String = serde_json::from_str(quoted).ok()?;
        serde_json::from_str(&json).ok()?
    } else {
        serde_json::from_str(body).ok()?
    };
    let error = envelope.get_mut("error")?;
    error.is_object().then(|| (status, error.take()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_the_tool_result_after_skipping_an_oversized_input_record() {
        let mut records = Vec::new();
        let input =
            json!({"type":"response_item", "payload":{"type":"message", "content":"x".repeat(MAX_LINE as usize * 2)}});
        let call = json!({"type":"response_item", "payload":{"type":"custom_tool_call", "call_id":"one",
            "input":"await tools.image_gen__imagegen ({prompt: 'example'});"}});
        let output = json!({"type":"response_item", "payload":{"type":"custom_tool_call_output", "call_id":"one",
            "output":[{"type":"input_text", "text": "Script error:\nimage generation failed: http 429 Too Many Requests: {\"error\":{\"message\":\"limit\"}}"}]}});
        for record in [input, call, output] {
            records.extend(format!("{record}\n").bytes());
        }
        match scan(records.as_slice()) {
            Report::Failed(Failure::Upstream { status: 429, error }) => assert_eq!(error, json!({"message":"limit"})),
            report => panic!("unexpected report: {report:?}"),
        }
    }
}
