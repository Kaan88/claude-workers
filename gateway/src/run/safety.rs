//! Claude refusal notices are response metadata, not part of the assistant's text or history.
use std::collections::HashSet;

use serde::Serialize;

use crate::stream::{safety_word, SafetyNotice};

pub const KEY: &str = "gateway_safety_stops";
pub(super) const NOT_RUN: &str = "Not run: the response that made this tool call was stopped by a safety classifier.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SafetyStop {
    pub(crate) id: u64,
    reason: &'static str,
    continued: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    continued_model: Option<String>,
}

impl SafetyStop {
    pub(super) fn log(&self) {
        crate::log::line(format_args!(
            "Anthropic safety check stopped a reply: category={} model={} continued_model={} continued={}",
            self.category.as_deref().unwrap_or("unknown"),
            self.model.as_deref().unwrap_or("unknown"),
            self.continued_model.as_deref().unwrap_or("unknown"),
            self.continued
        ));
    }

    fn with_next_model(&mut self, model: Option<String>) {
        self.continued_model = model.filter(|next| Some(next) != self.model.as_ref());
    }
}

struct Stop {
    info: SafetyStop,
    request_id: Option<String>,
    detailed: bool,
    next_model: Option<String>,
}

#[derive(Default)]
pub(super) struct SafetyStops {
    next_id: u64,
    model: Option<String>,
    request_id: Option<String>,
    stops: Vec<Stop>,
    /// A refused message ended; no new message has started yet.
    pending: bool,
    pub(super) saw_text: bool,
    pub(super) gap: bool,
    /// Retained for the CLI process: MCP callbacks and stdout can arrive in either order.
    pub(super) discarded: HashSet<String>,
}

impl SafetyStops {
    pub(super) fn pending(&self) -> bool {
        self.pending
    }

    pub(super) fn model(&mut self, model: &str) {
        self.model = safety_word(model);
    }

    pub(super) fn request(&mut self, id: String) {
        if let Some(last) = self.stops.last_mut().filter(|_| self.pending) {
            last.request_id.get_or_insert(id);
        } else {
            self.request_id = Some(id);
        }
    }

    pub(super) fn stop(&mut self, category: Option<String>, route: &str) {
        self.gap |= self.saw_text;
        self.saw_text = false;
        self.next_id += 1;
        self.pending = true;
        self.stops.push(Stop {
            info: SafetyStop {
                id: self.next_id,
                reason: "anthropic_safety",
                continued: false,
                category,
                model: self.model.clone().or_else(|| safety_word(route)),
                continued_model: None,
            },
            request_id: self.request_id.take(),
            detailed: false,
            next_model: None,
        });
    }

    pub(super) fn start(&mut self, model: Option<String>) -> Option<SafetyStop> {
        self.request_id = None;
        self.saw_text = false;
        if model.is_some() {
            self.model.clone_from(&model);
        }
        if !std::mem::take(&mut self.pending) {
            return None;
        }
        let last = self.stops.last_mut()?;
        last.info.continued = true;
        last.next_model = last.next_model.take().or(model);
        last.info.with_next_model(last.next_model.clone());
        Some(last.info.clone())
    }

    pub(super) fn details(&mut self, details: SafetyNotice) -> Option<SafetyStop> {
        let exact = details
            .request_id
            .as_ref()
            .and_then(|id| self.stops.iter().position(|stop| stop.request_id.as_ref() == Some(id)));
        // Older producers may not supply ids on both frames. Match an unenriched stop,
        // in order, preferring the named original model.
        let eligible = |stop: &Stop| {
            !stop.detailed
                && (!stop.info.continued || details.continued)
                && (stop.request_id.is_none() || details.request_id.is_none())
        };
        let index = exact.or_else(|| {
            self.stops
                .iter()
                .position(|s| eligible(s) && s.info.model == details.model)
                .or_else(|| self.stops.iter().position(eligible))
        })?;
        let pending = self.pending && index + 1 == self.stops.len();
        let stop = &mut self.stops[index];
        let before = stop.info.clone();
        stop.detailed = true;
        stop.request_id = details.request_id.or(stop.request_id.take());
        stop.info.category = details.category.or(stop.info.category.take());
        stop.info.model = details.model.or(stop.info.model.take());
        stop.next_model = details.fallback_model.or(stop.next_model.take());
        stop.info.continued |= details.continued;
        stop.info.with_next_model(stop.next_model.clone());
        (!pending && before != stop.info).then(|| stop.info.clone())
    }

    /// The CLI result has arrived (or the process is ending). A terminal refusal was not
    /// sent earlier, so the client never has to treat a provisional stop as final.
    pub(super) fn finish(&mut self, stats: &crate::usage::Stats) -> Option<SafetyStop> {
        let terminal = if std::mem::take(&mut self.pending) { self.stops.last().map(|s| s.info.clone()) } else { None };
        if !self.stops.is_empty() {
            stats.claude_safety_stops(self.stops.len() as u64);
            for stop in self.stops.drain(..) {
                stop.info.log();
            }
        }
        self.request_id = None;
        self.gap = false;
        self.saw_text = false;
        terminal
    }
}
