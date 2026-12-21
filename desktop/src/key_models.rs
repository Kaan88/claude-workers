//! A key stores exact model IDs, not worker names or provider wildcards.
//! Snapshot the catalog while picking so a status refresh cannot move a target.
use crate::app::Act;
use crate::ui::{self, ink, Level, Ui};
use mdshared_ui::controls::button::Kind;
use mdshared_ui::gfx::{Face, Painter, Rect};
use model_gateway::panel::{GatewayConfig, Running};

const ROWS: usize = 8;
const GROUPS: [&str; 4] = ["Claude", "Codex", "Antigravity", "Other saved"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    All(bool),
    Group(usize),
    ToggleGroup,
    Model(String),
    Page(usize),
}

#[derive(Clone, Debug)]
pub struct Picker {
    aliases: std::collections::BTreeMap<String, String>,
    groups: [Vec<String>; 4],
    group: usize,
    page: usize,
    unrestricted: bool,
    selected: Vec<String>,
}

impl Picker {
    pub(crate) fn new(gateway: Option<&Running>, current: &str) -> Self {
        match gateway {
            Some(g) => Self::from_models(&g.models, &g.config, current),
            None => Self::from_models(&[], &GatewayConfig::default(), current),
        }
    }

    fn from_models(models: &[String], config: &GatewayConfig, current: &str) -> Self {
        let mut groups: [Vec<String>; 4] = Default::default();
        for id in models {
            if id == "default" {
                continue;
            }
            let group = if config.codex_models.contains(id) {
                1
            } else if config.agy_models.contains(id) {
                2
            } else {
                0
            };
            groups[group].push(id.clone());
        }
        // Keep pinned collision routes visible alongside the floating aliases.
        groups[0].sort_by_key(|id| !(config.claude_aliases.contains_key(id) || id.starts_with("claude:")));
        let mut selected = Vec::new();
        for id in current.split(',').map(str::trim).filter(|id| !id.is_empty()) {
            let id = id.to_owned();
            if !selected.contains(&id) {
                if id == "default" || !models.contains(&id) {
                    groups[3].push(id.clone());
                }
                selected.push(id);
            }
        }
        let group = groups
            .iter()
            .position(|ids| ids.iter().any(|id| selected.contains(id)))
            .or_else(|| groups.iter().position(|ids| !ids.is_empty()))
            .unwrap_or(0);
        Self {
            aliases: config.claude_aliases.clone(),
            groups,
            group,
            page: 0,
            unrestricted: current.trim().is_empty(),
            selected,
        }
    }

    fn label(&self, id: &str) -> String {
        if self.group == 0 {
            if let Some(resolved) = self.aliases.get(id) {
                return format!("{id} → {resolved}");
            }
        }
        id.to_owned()
    }

    pub(crate) fn choose(&mut self, choice: Choice) {
        let ids = &self.groups[self.group];
        match choice {
            Choice::All(all) => self.unrestricted = all,
            Choice::Group(i) if self.groups.get(i).is_some_and(|g| !g.is_empty()) => {
                self.group = i;
                self.page = 0;
            }
            Choice::Page(i) if i < ids.len().div_ceil(ROWS) => self.page = i,
            Choice::ToggleGroup | Choice::Model(_) => {
                let targets = match &choice {
                    Choice::Model(id) if ids.contains(id) => std::slice::from_ref(id),
                    Choice::ToggleGroup => ids.as_slice(),
                    _ => return,
                };
                if self.unrestricted {
                    self.selected.clear();
                    self.unrestricted = false;
                }
                if targets.iter().all(|id| self.selected.contains(id)) {
                    self.selected.retain(|id| !targets.contains(id));
                } else {
                    for id in targets {
                        if !self.selected.contains(id) {
                            self.selected.push(id.clone());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn problem(&self) -> Option<&'static str> {
        if self.unrestricted {
            None
        } else if self.selected.is_empty() {
            Some("Pick at least one model or choose All models.")
        } else if self.selected.len() > 64 {
            Some("A key can list at most 64 models.")
        } else if self.selected.iter().any(|id| !model_gateway::config::valid_model_name(id)) {
            Some("Remove invalid names before applying.")
        } else {
            None
        }
    }

    pub(crate) fn value(&self) -> Option<String> {
        self.problem().is_none().then(|| if self.unrestricted { String::new() } else { self.selected.join(",") })
    }

    pub(crate) fn paint(&self, ui: &mut Ui, p: &mut Painter, x: f32, y: f32, w: f32) {
        use Act::ModelChoice as pick;
        let pal = ui.pal;
        let bar = ui.selector(p, x, y, &["All models", "Selected only"], usize::from(!self.unrestricted), |i| {
            pick(Choice::All(i == 0))
        });
        let (note, color) = if let Some(error) = self.problem() {
            (error.to_owned(), ink(&pal, Level::Warn))
        } else if self.unrestricted {
            ("Includes future models. Tick a model to restrict access.".into(), pal.muted)
        } else {
            (format!("{} selected across all groups. Only these names will be saved.", self.selected.len()), pal.muted)
        };
        p.text(Face::Ui, 12.5, bar.right() + 14.0, bar.cy(), &note, color, x + w - bar.right() - 14.0);
        let y = y + 46.0;
        let left = 184.0;
        let list = x + left + 20.0;
        let checked = |id: &String| !self.unrestricted && self.selected.contains(id);
        p.text(Face::Semibold, 13.0, x, y + 14.0, "Model groups", pal.text, left);
        let mut top = y + 36.0;
        for (i, group) in self.groups.iter().enumerate().filter(|(_, g)| !g.is_empty()) {
            let r = Rect::new(x, top, left, 36.0);
            let act = pick(Choice::Group(i));
            if self.group == i || ui.hover.as_ref() == Some(&act) {
                p.rbox(r, 6.0, ui::tint(&pal, if self.group == i { Level::Good } else { Level::Plain }));
            }
            let n = group.iter().filter(|id| checked(id)).count();
            let count = if self.unrestricted { group.len().to_string() } else { format!("{n}/{}", group.len()) };
            p.text(Face::Semibold, 13.0, x + 10.0, r.cy(), GROUPS[i], pal.text, left - 70.0);
            p.text(Face::Ui, 12.5, r.right() - 54.0, r.cy(), &count, pal.muted, 50.0);
            ui.hit(r, act);
            top += 40.0;
        }
        p.fill(Rect::new(list - 10.0, y, p.px(), 270.0), pal.line);
        let ids = &self.groups[self.group];
        if ids.is_empty() {
            ui::para(
                p,
                list,
                y,
                w - left - 20.0,
                "No gateway models available. Go back to enter names manually.",
                13.0,
                pal.muted,
            );
            return;
        }
        let label = if self.group == 3 {
            "All other saved names".to_string()
        } else {
            format!("All {} models ({})", GROUPS[self.group], ids.len())
        };
        ui.checkbox(p, list, y, &label, ids.iter().all(checked), Some(pick(Choice::ToggleGroup)));
        p.fill(Rect::new(list, y + 32.0, x + w - list, p.px()), pal.line);
        for (i, id) in ids.iter().skip(self.page * ROWS).take(ROWS).enumerate() {
            let row = Rect::new(list, y + 40.0 + i as f32 * 29.0, x + w - list, 28.0);
            let act = pick(Choice::Model(id.clone()));
            let mark = ui.checkbox(p, list, row.y, "", checked(id), Some(act.clone()));
            let tx = mark.right() + 2.0;
            let label = self.label(id);
            let size = 13.0_f32.min(13.0 * (row.right() - tx) / p.measure(Face::Mono, 13.0, &label));
            p.text(Face::Mono, size, tx, row.cy(), &label, pal.text, row.right() - tx);
            ui.hit(row, act);
        }
        let pages = ids.len().div_ceil(ROWS);
        if pages > 1 {
            let cy = y + 292.0;
            let prev = ui.small_button(
                p,
                list,
                cy,
                "Previous",
                Kind::Secondary,
                self.page.checked_sub(1).map(|i| pick(Choice::Page(i))),
            );
            p.text(Face::Ui, 12.5, prev.right() + 12.0, cy, &format!("{} / {pages}", self.page + 1), pal.muted, 80.0);
            ui.small_button(
                p,
                prev.right() + 92.0,
                cy,
                "Next",
                Kind::Secondary,
                (self.page + 1 < pages).then_some(pick(Choice::Page(self.page + 1))),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_models_are_independent_and_legacy_default_is_only_kept_on_existing_keys() {
        let ids = ["default", "opus", "claude:claude-opus-5-5", "claude-opus-5-5"].map(String::from);
        let config = GatewayConfig {
            agy_models: vec![ids[3].clone()],
            claude_aliases: [("opus".into(), ids[3].clone())].into(),
            ..Default::default()
        };
        let mut p = Picker::from_models(&ids, &config, "");
        assert_eq!(p.label("opus"), "opus → claude-opus-5-5");
        assert_eq!(p.groups[0], ids[1..3]);
        assert_eq!(p.groups[2], ids[3..]);
        p.choose(Choice::Model(ids[2].clone()));
        assert_eq!(p.value().as_deref(), Some("claude:claude-opus-5-5"));
        p.choose(Choice::Group(2));
        p.choose(Choice::ToggleGroup);
        assert_eq!(p.value().as_deref(), Some("claude:claude-opus-5-5,claude-opus-5-5"));
        let old = Picker::from_models(&ids, &config, "default");
        assert_eq!(old.value().as_deref(), Some("default"));
        assert_eq!(old.groups[3], ["default"]);
    }

    #[test]
    fn groups_follow_the_gateway_and_preserve_other_and_retired_names() {
        let ids = ["haiku", "claude-haiku-5-5", "custom", "claude-via-agy"].map(String::from);
        let config = GatewayConfig {
            codex_models: vec![ids[2].clone()],
            agy_models: vec![ids[3].clone()],
            ..Default::default()
        };
        let mut p = Picker::from_models(&ids, &config, "retired, haiku");
        p.choose(Choice::ToggleGroup);
        assert_eq!(p.value().as_deref(), Some("retired,haiku,claude-haiku-5-5"));
        p.choose(Choice::Group(1));
        p.choose(Choice::ToggleGroup);
        p.choose(Choice::Group(0));
        p.choose(Choice::ToggleGroup);
        assert_eq!(p.value().as_deref(), Some("retired,custom"));
        p.choose(Choice::Group(2));
        p.choose(Choice::Model(ids[3].clone()));
        assert_eq!(p.value().as_deref(), Some("retired,custom,claude-via-agy"));
    }

    #[test]
    fn empty_selection_never_grants_access_and_groups_span_pages() {
        let ids: Vec<_> = (0..65).map(|i| format!("model-{i}")).collect();
        let mut p = Picker::from_models(&ids, &GatewayConfig::default(), "");
        p.choose(Choice::ToggleGroup);
        assert!(p.value().is_none());
        p.choose(Choice::Page(8));
        p.choose(Choice::Model(ids[64].clone()));
        assert_eq!(p.value().unwrap(), ids[..64].join(","));
        p.choose(Choice::Model(ids[64].clone()));
        p.choose(Choice::ToggleGroup);
        assert!(p.value().is_none());
        p.choose(Choice::All(true));
        assert_eq!(p.value().as_deref(), Some(""));
        p.choose(Choice::Model(ids[64].clone()));
        assert_eq!(p.value().as_deref(), Some("model-64"));
    }
}
