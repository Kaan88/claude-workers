//! `model-gateway migrate`: moves an installation made under the project's earlier name,
//! kweb-bridge, to this one. It is the only place that still knows the old names; the program
//! itself reads nothing under them.
//!
//! What it moves: the config folder (`~/.config/kweb-bridge`, `%APPDATA%\kweb-bridge`), the
//! state folder (`~/.local/state/kweb-bridge`, `%LOCALAPPDATA%\kweb-bridge`) and, where there is
//! one, the systemd user unit `kweb-bridge.service`. Without `--apply` it only prints what it
//! would do. With it: the old service is stopped, the folders are renamed, paths in their files
//! that pointed into them are rewritten, `model-gateway.service` is written from the old unit,
//! enabled and started, and the migration waits until the new service answers on its admin
//! channel. When a step after the stop fails, everything is put back and the old service is
//! started again. Issued keys are not touched: a key stays `kweb_<id>_<secret>`.
//!
//! The work is in [`run`], which takes the folders ([`Places`]) and the service control
//! ([`Service`]) as arguments, so the tests run all of it against temporary folders and a
//! service control of their own. [`command`] is the real one: the user's folders and
//! `systemctl --user`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

/// The names of the installation that is moved.
pub const OLD_NAME: &str = "kweb-bridge";
pub const OLD_UNIT: &str = "kweb-bridge.service";
/// The names it gets.
pub const NEW_NAME: &str = "model-gateway";
pub const NEW_UNIT: &str = "model-gateway.service";
/// The variable a plain key may come from, as it was and as it is.
const OLD_KEY_ENV: &str = "KWEB_BRIDGE_KEY";
const NEW_KEY_ENV: &str = "MODEL_GATEWAY_KEY";
/// The file a running instance holds in its state folder, as it was and as it is.
const OLD_LOCK: &str = "bridge.lock";
const NEW_LOCK: &str = "gateway.lock";

/// The largest file whose text is looked at for paths, and the most files looked at.
const MAX_FILE: u64 = 4 * 1024 * 1024;
const MAX_FILES: usize = 10_000;
const MAX_DEPTH: usize = 6;

/// Where an installation lives.
#[derive(Debug, Clone)]
pub struct Places {
    /// The user's home, which a unit file writes as `%h`.
    pub home: Option<PathBuf>,
    pub old_config: PathBuf,
    pub new_config: PathBuf,
    pub old_state: PathBuf,
    pub new_state: PathBuf,
    /// Where systemd user units are kept; none where there is no systemd (Windows).
    pub unit_dir: Option<PathBuf>,
    /// This program: what the new unit starts.
    pub exe: PathBuf,
}

impl Places {
    /// The user's own folders, from the environment (as `config::default_state_dir` and
    /// `config::default_keys_path` find the new ones).
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>, exe: PathBuf) -> Result<Places, String> {
        let set = |name: &str| env(name).filter(|v| !v.is_empty()).map(PathBuf::from);
        let cannot = "cannot find your config and state folders (HOME, or APPDATA and LOCALAPPDATA on Windows)";
        let (home, config, state, unit_dir) = if cfg!(windows) {
            (set("USERPROFILE"), set("APPDATA").ok_or(cannot)?, set("LOCALAPPDATA").ok_or(cannot)?, None)
        } else {
            let home = set("HOME");
            let config = set("XDG_CONFIG_HOME").or_else(|| home.as_ref().map(|h| h.join(".config"))).ok_or(cannot)?;
            let state = set("XDG_STATE_HOME")
                .or_else(|| home.as_ref().map(|h| h.join(".local").join("state")))
                .ok_or(cannot)?;
            let units = config.join("systemd").join("user");
            (home, config, state, Some(units))
        };
        Ok(Places {
            home,
            old_config: config.join(OLD_NAME),
            new_config: config.join(NEW_NAME),
            old_state: state.join(OLD_NAME),
            new_state: state.join(NEW_NAME),
            unit_dir,
            exe,
        })
    }

    /// Where a path is after the move: one inside an old folder is inside the new one.
    fn after(&self, path: &Path) -> PathBuf {
        for (old, new) in [(&self.old_config, &self.new_config), (&self.old_state, &self.new_state)] {
            if let Ok(rest) = path.strip_prefix(old) {
                return if rest.as_os_str().is_empty() { new.clone() } else { new.join(rest) };
            }
        }
        path.to_path_buf()
    }
}

/// The service manager and the running service, as the migration needs them.
pub trait Service {
    fn is_active(&mut self, unit: &str) -> bool;
    fn is_enabled(&mut self, unit: &str) -> bool;
    fn stop(&mut self, unit: &str) -> Result<(), String>;
    fn start(&mut self, unit: &str) -> Result<(), String>;
    fn enable(&mut self, unit: &str) -> Result<(), String>;
    fn disable(&mut self, unit: &str) -> Result<(), String>;
    /// Has the manager read the unit files again.
    fn reload(&mut self) -> Result<(), String>;
    /// The status of the instance that serves `state_dir`, asked over its admin channel as
    /// `status` asks; none when nothing answers there.
    fn status(&mut self, state_dir: &Path) -> Option<Value>;
}

/// `systemctl --user` and the admin channel.
pub struct Systemd;

fn systemctl(args: &[&str]) -> Result<(), String> {
    let said = format!("systemctl --user {}", args.join(" "));
    let out = std::process::Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|_| format!("{said} could not be run"))?;
    if out.status.success() {
        return Ok(());
    }
    let why = String::from_utf8_lossy(&out.stderr);
    let why = why.lines().next().unwrap_or("").trim();
    Err(if why.is_empty() { format!("{said} failed") } else { format!("{said} failed: {why}") })
}

impl Service for Systemd {
    fn is_active(&mut self, unit: &str) -> bool {
        systemctl(&["is-active", "--quiet", unit]).is_ok()
    }
    fn is_enabled(&mut self, unit: &str) -> bool {
        systemctl(&["is-enabled", "--quiet", unit]).is_ok()
    }
    fn stop(&mut self, unit: &str) -> Result<(), String> {
        systemctl(&["stop", unit])
    }
    fn start(&mut self, unit: &str) -> Result<(), String> {
        systemctl(&["start", unit])
    }
    fn enable(&mut self, unit: &str) -> Result<(), String> {
        systemctl(&["enable", unit])
    }
    fn disable(&mut self, unit: &str) -> Result<(), String> {
        systemctl(&["disable", unit])
    }
    fn reload(&mut self) -> Result<(), String> {
        systemctl(&["daemon-reload"])
    }
    fn status(&mut self, state_dir: &Path) -> Option<Value> {
        crate::admin::Client::new(state_dir).ok()?.call(json!({"cmd": "status"})).ok()
    }
}

/// How long the new service has to answer on its admin channel.
#[derive(Debug, Clone, Copy)]
pub struct Wait {
    pub tries: u32,
    pub pause: Duration,
}

impl Default for Wait {
    fn default() -> Self {
        Wait { tries: 120, pause: Duration::from_millis(250) }
    }
}

/// `model-gateway migrate [--apply] [--force]`.
pub fn command(args: Vec<OsString>) -> Result<String, String> {
    let (mut apply, mut force) = (false, false);
    for arg in &args {
        match arg.to_str() {
            Some("--apply") => apply = true,
            Some("--force") => force = true,
            _ => return Err("migrate takes --apply and --force (see --help)".into()),
        }
    }
    let exe = std::env::current_exe().ok().and_then(|p| std::path::absolute(p).ok());
    let exe = exe.ok_or("cannot find the path of this program")?;
    let places = Places::from_env(&|name| std::env::var(name).ok(), exe)?;
    run(&places, &mut Systemd, apply, force, Wait::default())
}

/// The whole migration. Without `apply` it changes nothing and returns what it would do. An
/// error says what was refused or what failed, and that everything was put back.
pub fn run(places: &Places, service: &mut dyn Service, apply: bool, force: bool, wait: Wait) -> Result<String, String> {
    let plan = match plan(places, service, force)? {
        Planned::Nothing(said) => return Ok(said),
        Planned::Steps(plan) => plan,
    };
    if !apply {
        let mut text = format!(
            "{NEW_NAME} migrate: a dry run. Nothing was changed; `{NEW_NAME} migrate --apply` does what is listed.\n\n"
        );
        text += &plan.text(places);
        if let Some(refusal) = &plan.refusal {
            text += &format!("\nAs things are now, --apply would refuse: {refusal}\n");
        }
        return Ok(text);
    }
    if let Some(refusal) = &plan.refusal {
        return Err(format!("{refusal}\nNothing was changed."));
    }
    let mut done = Done::default();
    let mut said = Vec::new();
    match carry_out(&plan, service, wait, &mut done, &mut said) {
        Ok(status) => {
            let mut text = said.join("\n") + "\n\n";
            match status {
                Some(status) => {
                    text += &format!("{NEW_UNIT} answers on its admin channel:\n{}", crate::ctl::status_text(&status))
                }
                None => text += &plan.by_hand(places),
            }
            text += &format!("\nThe installation is now {NEW_NAME}. Issued keys are unchanged.\n");
            Ok(text)
        }
        Err(failed) => {
            let back = put_back(&plan, service, &mut done);
            let mut text = format!("the migration failed: {failed}\n");
            if !said.is_empty() {
                text += &format!("Done before that:\n{}\n", said.join("\n"));
            }
            if back.is_empty() {
                text += "Everything was put back as it was";
                if plan.unit.is_some() && plan.was_active {
                    text += &format!(", and {OLD_UNIT} was started again");
                }
                text += ".";
            } else {
                text += &format!("Putting things back did NOT go through:\n{}\nCheck by hand.", back.join("\n"));
            }
            Err(text)
        }
    }
}

enum Planned {
    /// There is nothing to move; the text says why.
    Nothing(String),
    Steps(Box<Plan>),
}

/// The old unit and what becomes of it.
#[derive(Debug)]
struct UnitPlan {
    old: PathBuf,
    new: PathBuf,
    kept: PathBuf,
    old_text: String,
    new_text: String,
}

/// A file whose text changes; `at` is where it is once the folders are moved.
#[derive(Debug)]
struct Rewrite {
    at: PathBuf,
    text: String,
    what: String,
}

#[derive(Debug)]
struct Plan {
    unit: Option<UnitPlan>,
    was_active: bool,
    was_enabled: bool,
    /// What the running service said of itself, in a line.
    answer: String,
    /// Why `--apply` would not go on as things are, if it would not.
    refusal: Option<String>,
    moves: Vec<(PathBuf, PathBuf)>,
    /// Lock files that get their new name, at their place after the move.
    locks: Vec<(PathBuf, PathBuf)>,
    rewrites: Vec<Rewrite>,
    /// The state folder the old service used, before and after.
    old_service_state: PathBuf,
    new_service_state: PathBuf,
    notes: Vec<String>,
}

fn plan(places: &Places, service: &mut dyn Service, force: bool) -> Result<Planned, String> {
    let unit_paths = places
        .unit_dir
        .as_ref()
        .map(|dir| (dir.join(OLD_UNIT), dir.join(NEW_UNIT), dir.join(format!("{OLD_UNIT}.migrated"))));
    let old_unit = unit_paths.as_ref().filter(|(old, ..)| old.is_file());
    let mut folders = vec![(places.old_config.clone(), places.new_config.clone())];
    if places.old_state != places.old_config {
        folders.push((places.old_state.clone(), places.new_state.clone()));
    }
    let moves: Vec<(PathBuf, PathBuf)> = folders.into_iter().filter(|(old, _)| old.exists()).collect();

    if old_unit.is_none() && moves.is_empty() {
        let mut said = format!("Nothing to migrate: there is no {OLD_NAME} installation here. Looked for\n");
        let unit = unit_paths.as_ref().map(|(old, ..)| old);
        for path in [Some(&places.old_config), Some(&places.old_state), unit].into_iter().flatten() {
            said += &format!("  {}\n", path.display());
        }
        let migrated = places.new_config.exists()
            || places.new_state.exists()
            || unit_paths.as_ref().is_some_and(|(_, new, _)| new.exists());
        if migrated {
            said += &format!("This installation is already {NEW_NAME}; nothing was changed.\n");
        } else {
            said += "Nothing was changed.\n";
        }
        return Ok(Planned::Nothing(said));
    }

    // What is in the way stops the migration before anything is touched.
    let in_the_way = |path: &Path| {
        format!(
            "{} already exists, so the old one cannot take its place. Nothing was changed; move one of the two \
             away and run this again.",
            path.display()
        )
    };
    for (_, new) in &moves {
        if new.exists() {
            return Err(in_the_way(new));
        }
    }
    if let Some((_, new, kept)) = old_unit {
        for path in [new, kept] {
            if path.exists() {
                return Err(in_the_way(path));
            }
        }
    }

    let home = places.home.as_deref();
    let mut unit = None;
    let mut old_service_state = places.old_state.clone();
    let mut named: Vec<PathBuf> = Vec::new();
    let mut notes = Vec::new();
    if let Some((old, new, kept)) = old_unit {
        let old_text = read_text(old).ok_or_else(|| format!("{} cannot be read as text", old.display()))?;
        let read = UnitRead::of(&old_text, home);
        if let Some(dir) = &read.state_dir {
            old_service_state = dir.clone();
        }
        named.extend(read.config.iter().cloned());
        named.extend(read.env_files.iter().cloned());
        let new_text = rewrite_unit(&old_text, places)?;
        for line in new_text.lines().filter(|l| !l.trim_start().starts_with(['#', ';'])) {
            if line.contains(OLD_NAME) {
                notes
                    .push(format!("the new unit still names {OLD_NAME} in this line, which was left as it is: {line}"));
            }
        }
        if let Some(program) = &read.program {
            notes.push(format!("the old program, {program}, is left where it is; remove it when you like"));
        }
        unit = Some(UnitPlan { old: old.clone(), new: new.clone(), kept: kept.clone(), old_text, new_text });
    }
    let (was_active, was_enabled) = match &unit {
        Some(_) => (service.is_active(OLD_UNIT), service.is_enabled(OLD_UNIT)),
        None => (false, false),
    };

    // Is it running, and is anything in progress? Asked as `status` asks.
    let status = service.status(&old_service_state);
    let lock_held = {
        let lock = old_service_state.join(OLD_LOCK);
        lock.is_file() && matches!(crate::keys::lock_file(&lock, None), Ok(None))
    };
    let by_hand = format!(
        "a {OLD_NAME} is running with {} and it is not the systemd unit's, so the migration cannot stop it. \
         Stop it and run this again.",
        old_service_state.display()
    );
    let (answer, refusal) = match (&status, was_active) {
        (Some(v), true) => {
            let runs = v["runs"].as_array().map(Vec::len).unwrap_or(0);
            let parked = v["parked"].as_u64().unwrap_or(0).saturating_sub(v["idle"].as_u64().unwrap_or(0));
            let answer = format!("{runs} runs in progress, {parked} of them waiting for tool results");
            let refusal = (runs > 0 && !force).then(|| {
                format!(
                    "{OLD_UNIT} has {answer}. Stopping it would end them. Run this again when it is idle, or with \
                     --force to end them."
                )
            });
            (format!("answers on its admin channel: {answer}"), refusal)
        }
        (Some(_), false) => ("answers on its admin channel".to_string(), Some(by_hand)),
        (None, true) => (
            "does not answer on its admin channel".to_string(),
            (!force).then(|| {
                format!(
                    "{OLD_UNIT} is running but does not answer on its admin channel in {}, so its runs cannot be \
                     counted. Run this again with --force to stop it all the same.",
                    old_service_state.display()
                )
            }),
        ),
        (None, false) if lock_held => ("holds its state folder but does not answer".to_string(), Some(by_hand)),
        (None, false) => ("not running".to_string(), None),
    };

    // The files whose text names the old folders: those in the folders, and those the unit names.
    let mut files = Vec::new();
    for (old, _) in &moves {
        walk(old, 0, &mut files);
    }
    for path in named {
        if !files.contains(&path) && path.is_file() {
            files.push(path);
        }
    }
    let in_files = file_forms(places);
    let mut rewrites = Vec::new();
    for path in &files {
        // The admin file is the running instance's own, made anew at every start and removed at
        // a stop: one left behind is of no use to anybody.
        if path.file_name().is_some_and(|name| name == "admin.json") {
            continue;
        }
        let Some(text) = read_text(path) else { continue };
        let (mut new_text, mut paths) = (text.clone(), 0);
        for (old, new) in &in_files {
            let (replaced, n) = replace_bounded(&new_text, old, new);
            new_text = replaced;
            paths += n;
        }
        // A plain key in an environment file comes under the variable's new name.
        let (renamed, names) = rename_key_variable(&new_text);
        new_text = renamed;
        if new_text != text {
            let mut what = Vec::new();
            if paths > 0 {
                what.push(format!("{paths} path{} into the old folders", if paths == 1 { "" } else { "s" }));
            }
            if names > 0 {
                what.push(format!("{OLD_KEY_ENV} becomes {NEW_KEY_ENV}"));
            }
            rewrites.push(Rewrite { at: places.after(path), text: new_text, what: what.join(", ") });
        }
    }

    let new_service_state = places.after(&old_service_state);
    let mut locks = Vec::new();
    for dir in [&places.old_state, &old_service_state] {
        let (from, to) = (places.after(dir).join(OLD_LOCK), places.after(dir).join(NEW_LOCK));
        if dir.join(OLD_LOCK).is_file() && !dir.join(NEW_LOCK).exists() && !locks.contains(&(from.clone(), to.clone()))
        {
            locks.push((from, to));
        }
    }
    Ok(Planned::Steps(Box::new(Plan {
        unit,
        was_active,
        was_enabled,
        answer,
        refusal,
        moves,
        locks,
        rewrites,
        old_service_state,
        new_service_state,
        notes,
    })))
}

impl Plan {
    /// What was found and what would be done, as the dry run prints it.
    fn text(&self, places: &Places) -> String {
        let mut out = String::from("Found\n");
        if let Some(unit) = &self.unit {
            out += &format!(
                "  unit      {} ({}, {})\n",
                unit.old.display(),
                if self.was_active { "running" } else { "not running" },
                if self.was_enabled { "enabled" } else { "not enabled" }
            );
        } else if places.unit_dir.is_some() {
            out += &format!("  unit      none ({OLD_UNIT} is not among your systemd user units)\n");
        } else {
            out += "  unit      none (no systemd here)\n";
        }
        let found = |path: &Path| if path.exists() { path.display().to_string() } else { "none".to_string() };
        out += &format!("  config    {}\n", found(&places.old_config));
        out += &format!("  state     {}\n", found(&places.old_state));
        if self.old_service_state != places.old_state {
            out += &format!("  --state-dir of the unit: {}\n", self.old_service_state.display());
        }
        out += &format!("  service   {}\n", self.answer);

        out += "\nSteps\n";
        let mut n = 0;
        let mut step = |text: String| {
            n += 1;
            format!("  {n}. {text}\n")
        };
        if self.unit.is_some() && self.was_active {
            out +=
                &step(format!("stop {OLD_UNIT} (systemctl --user stop), and see that it let go of its state folder"));
        }
        for (old, new) in &self.moves {
            out += &step(format!("move {} -> {}", old.display(), new.display()));
        }
        for (from, _) in &self.locks {
            out += &step(format!("rename {} -> {NEW_LOCK}", from.display()));
        }
        for rewrite in &self.rewrites {
            out += &step(format!("rewrite {}: {}", rewrite.at.display(), rewrite.what));
        }
        if let Some(unit) = &self.unit {
            out += &step(format!("write {} from the old unit, with these lines changed:", unit.new.display()));
            for (old, new) in changed_lines(&unit.old_text, &unit.new_text) {
                out += &format!("       - {old}\n       + {new}\n");
            }
            let disable = if self.was_enabled { format!("disable {OLD_UNIT} and ") } else { String::new() };
            out += &step(format!("{disable}keep its file as {}", unit.kept.display()));
            out += &step(format!("systemctl --user daemon-reload, enable {NEW_UNIT} and start it"));
            out += &step(format!(
                "wait until it answers on its admin channel in {}, and print its status",
                self.new_service_state.display()
            ));
            out += &format!(
                "\nIf a step after the stop fails, everything is put back: the folders, the files' text, the unit \
                 files, and {OLD_UNIT} {}.\n",
                match (self.was_enabled, self.was_active) {
                    (true, true) => "enabled and started again",
                    (true, false) => "enabled again",
                    (false, true) => "started again",
                    (false, false) => "as it was",
                }
            );
        } else {
            out += "\nIf a step fails, the folders and the files' text are put back.\n";
            out += &self.by_hand(places);
        }
        out += "\nNot touched: issued keys (a key stays kweb_<id>_<secret>), the usage history, the port and every option.\n";
        for note in &self.notes {
            out += &format!("Note: {note}.\n");
        }
        out
    }

    /// What is left to the owner where no unit was moved.
    fn by_hand(&self, places: &Places) -> String {
        if self.unit.is_some() {
            return String::new();
        }
        format!(
            "No systemd unit was moved: start {NEW_NAME} as you started {OLD_NAME}, with {} and {} in place of \
             the old folders wherever your options, scripts or scheduled tasks name them, and {NEW_KEY_ENV} in \
             place of {OLD_KEY_ENV}.\n",
            places.new_config.display(),
            places.new_state.display()
        )
    }
}

/// The lines of the old unit that the new one has differently, in order.
fn changed_lines<'a>(old: &'a str, new: &'a str) -> Vec<(&'a str, &'a str)> {
    old.lines().zip(new.lines()).filter(|(a, b)| a != b).collect()
}

/// What was done so far, for putting it back.
#[derive(Default)]
struct Done {
    stopped_old: bool,
    renamed: Vec<(PathBuf, PathBuf)>,
    /// Files whose text was changed, with what they held.
    rewritten: Vec<(PathBuf, Vec<u8>)>,
    wrote_new_unit: bool,
    disabled_old: bool,
    kept_old_unit: bool,
    enabled_new: bool,
    started_new: bool,
}

fn rename(from: &Path, to: &Path, done: &mut Done) -> Result<(), String> {
    if to.exists() {
        return Err(format!("{} already exists", to.display()));
    }
    std::fs::rename(from, to).map_err(|e| {
        format!(
            "{} cannot be renamed to {} ({e}); if it is a mount of its own, move it by hand",
            from.display(),
            to.display()
        )
    })?;
    done.renamed.push((from.to_path_buf(), to.to_path_buf()));
    Ok(())
}

/// Does the plan's steps. Returns the new service's status, when a unit was moved.
fn carry_out(
    plan: &Plan,
    service: &mut dyn Service,
    wait: Wait,
    done: &mut Done,
    said: &mut Vec<String>,
) -> Result<Option<Value>, String> {
    if plan.unit.is_some() && plan.was_active {
        // From here on a failure is put back.
        done.stopped_old = true;
        service.stop(OLD_UNIT)?;
        let lock = plan.old_service_state.join(OLD_LOCK);
        if lock.is_file() && !matches!(crate::keys::lock_file(&lock, None), Ok(Some(_))) {
            return Err(format!("{OLD_UNIT} was stopped but its state folder is still held ({})", lock.display()));
        }
        said.push(format!("stopped {OLD_UNIT}"));
    }
    for (old, new) in &plan.moves {
        rename(old, new, done)?;
        said.push(format!("moved {} -> {}", old.display(), new.display()));
    }
    for (from, to) in &plan.locks {
        if from.is_file() {
            rename(from, to, done)?;
            said.push(format!("renamed {} -> {NEW_LOCK}", from.display()));
        }
    }
    for rewrite in &plan.rewrites {
        if !rewrite.at.exists() {
            // Gone with the stop (a file the service kept only while it ran).
            continue;
        }
        let before = std::fs::read(&rewrite.at).map_err(|_| format!("{} cannot be read", rewrite.at.display()))?;
        replace_file(&rewrite.at, rewrite.text.as_bytes())
            .map_err(|e| format!("{} cannot be rewritten ({e})", rewrite.at.display()))?;
        done.rewritten.push((rewrite.at.clone(), before));
        said.push(format!("rewrote {}: {}", rewrite.at.display(), rewrite.what));
    }
    let Some(unit) = &plan.unit else { return Ok(None) };
    write_new(&unit.new, unit.new_text.as_bytes())
        .map_err(|e| format!("{} cannot be written ({e})", unit.new.display()))?;
    done.wrote_new_unit = true;
    said.push(format!("wrote {}", unit.new.display()));
    if plan.was_enabled {
        // Before its file goes: `disable` takes the unit's links away by its [Install] section.
        done.disabled_old = true;
        service.disable(OLD_UNIT)?;
        said.push(format!("disabled {OLD_UNIT}"));
    }
    std::fs::rename(&unit.old, &unit.kept).map_err(|e| format!("{} cannot be renamed ({e})", unit.old.display()))?;
    done.kept_old_unit = true;
    said.push(format!("kept the old unit as {}", unit.kept.display()));
    service.reload()?;
    done.enabled_new = true;
    service.enable(NEW_UNIT)?;
    done.started_new = true;
    service.start(NEW_UNIT)?;
    said.push(format!("enabled and started {NEW_UNIT}"));
    for attempt in 0..wait.tries.max(1) {
        if let Some(status) = service.status(&plan.new_service_state) {
            return Ok(Some(status));
        }
        if attempt + 1 < wait.tries {
            std::thread::sleep(wait.pause);
        }
    }
    Err(format!(
        "{NEW_UNIT} was started but did not answer on its admin channel in {} within {} s (journalctl --user -u \
         {NEW_NAME} says why)",
        plan.new_service_state.display(),
        (wait.pause * wait.tries).as_secs()
    ))
}

/// Undoes what [`carry_out`] did, last step first. Returns what could not be undone.
fn put_back(plan: &Plan, service: &mut dyn Service, done: &mut Done) -> Vec<String> {
    let mut failed = Vec::new();
    let mut note = |result: Result<(), String>| {
        if let Err(e) = result {
            failed.push(format!("  {e}"));
        }
    };
    if done.started_new {
        note(service.stop(NEW_UNIT));
    }
    if done.enabled_new {
        note(service.disable(NEW_UNIT));
    }
    if let Some(unit) = &plan.unit {
        if done.kept_old_unit {
            note(std::fs::rename(&unit.kept, &unit.old).map_err(|e| format!("{}: {e}", unit.kept.display())));
        }
        if done.wrote_new_unit {
            note(std::fs::remove_file(&unit.new).map_err(|e| format!("{}: {e}", unit.new.display())));
        }
    }
    for (path, before) in done.rewritten.drain(..).rev() {
        note(replace_file(&path, &before).map_err(|e| format!("{}: {e}", path.display())));
    }
    for (from, to) in done.renamed.drain(..).rev() {
        note(std::fs::rename(&to, &from).map_err(|e| format!("{}: {e}", to.display())));
    }
    if done.wrote_new_unit || done.kept_old_unit {
        note(service.reload());
    }
    if done.disabled_old {
        note(service.enable(OLD_UNIT));
    }
    if done.stopped_old {
        note(service.start(OLD_UNIT));
    }
    failed
}

/// Writes a new file; one that is there already is an error.
fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Puts new contents in a file's place in one step (a temporary file beside it, with the
/// file's own permissions, renamed over it).
fn replace_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let permissions = std::fs::metadata(path)?.permissions();
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", crate::secret::random_hex(6).unwrap_or_default()));
    let result = (|| {
        write_new(&tmp, bytes)?;
        std::fs::set_permissions(&tmp, permissions)?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// A file's text, when it is a plain file of a size worth reading that holds text.
fn read_text(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return None;
    }
    String::from_utf8(std::fs::read(path).ok()?).ok()
}

/// The plain files in a folder and the folders in it (lock files left out: they hold nothing).
fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let Ok(kind) = entry.file_type() else { continue };
        let path = entry.path();
        if kind.is_dir() && depth < MAX_DEPTH {
            walk(&path, depth + 1, out);
        } else if kind.is_file() && out.len() < MAX_FILES && path.extension().is_none_or(|e| e != "lock") {
            out.push(path);
        }
    }
}

fn text_of(path: &Path) -> Option<String> {
    path.to_str().map(str::to_string)
}

/// A path with `/` between its parts, whatever the system writes.
fn slashed(path: &Path) -> Option<String> {
    let parts: Option<Vec<&str>> = path.iter().map(|part| part.to_str()).collect();
    Some(parts?.join("/"))
}

/// The ways a file's text may write the old folders, each with the new folder written the
/// same way: as the system writes paths, with `/`, and with `\` doubled (inside JSON).
fn file_forms(places: &Places) -> Vec<(String, String)> {
    let mut forms = Vec::new();
    for (old, new) in [(&places.old_config, &places.new_config), (&places.old_state, &places.new_state)] {
        let (Some(old), Some(new)) = (text_of(old), text_of(new)) else { continue };
        let mut add = |pair: (String, String)| {
            if !forms.contains(&pair) {
                forms.push(pair);
            }
        };
        add((old.replace('\\', "\\\\"), new.replace('\\', "\\\\")));
        add((old.replace('\\', "/"), new.replace('\\', "/")));
        add((old, new));
    }
    forms
}

/// The same for a unit file, which may also write the home folder as `%h` and doubles a `%`.
fn unit_forms(places: &Places) -> Vec<(String, String)> {
    let mut forms = Vec::new();
    for (old, new) in [(&places.old_config, &places.new_config), (&places.old_state, &places.new_state)] {
        if let Some(home) = &places.home {
            let rest = |path: &Path| path.strip_prefix(home).ok().and_then(slashed);
            if let (Some(old), Some(new)) = (rest(old), rest(new)) {
                forms.push((format!("%h/{old}"), format!("%h/{new}")));
            }
        }
    }
    for (old, new) in file_forms(places) {
        let pair = (old.replace('%', "%%"), new.replace('%', "%%"));
        if !forms.contains(&pair) {
            forms.push(pair);
        }
    }
    forms
}

/// Whether a path could go on with this character: then a match beside it is part of a longer
/// name and is left alone.
fn of_a_name(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '-' | '_' | '.')
}

/// Replaces `old` by `new` where `old` stands as a whole path or the beginning of one: not in
/// the middle of a longer path and not as the beginning of a longer name. Returns how many.
fn replace_bounded(text: &str, old: &str, new: &str) -> (String, usize) {
    if old.is_empty() {
        return (text.to_string(), 0);
    }
    let mut out = String::with_capacity(text.len());
    let (mut rest, mut count) = (text, 0);
    let mut before: Option<char> = None;
    while let Some(at) = rest.find(old) {
        let head = &rest[..at];
        let tail = &rest[at + old.len()..];
        let prev = head.chars().next_back().or(before);
        let next = tail.chars().next();
        let inside = prev.is_some_and(|c| c.is_alphanumeric() || matches!(c, '/' | '\\' | '_' | '.' | '%'))
            || next.is_some_and(of_a_name);
        out.push_str(head);
        if inside {
            out.push_str(old);
        } else {
            out.push_str(new);
            count += 1;
        }
        before = old.chars().next_back();
        rest = tail;
    }
    out.push_str(rest);
    (out, count)
}

/// `KWEB_BRIDGE_KEY=...` lines, as an environment file has them, under the new name.
fn rename_key_variable(text: &str) -> (String, usize) {
    let mut count = 0;
    let lines: Vec<String> = text
        .split('\n')
        .map(|line| {
            let indent = line.len() - line.trim_start().len();
            match line[indent..].strip_prefix(OLD_KEY_ENV).filter(|rest| rest.trim_start().starts_with('=')) {
                Some(rest) => {
                    count += 1;
                    format!("{}{NEW_KEY_ENV}{rest}", &line[..indent])
                }
                None => line.to_string(),
            }
        })
        .collect();
    (lines.join("\n"), count)
}

/// The same in a unit's `Environment=` line, where several assignments stand in one line.
fn rename_in_assignments(line: &str) -> String {
    let old = format!("{OLD_KEY_ENV}=");
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.find(&old) {
        let own_name = !rest[..at].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_');
        out.push_str(&rest[..at]);
        out.push_str(if own_name { NEW_KEY_ENV } else { OLD_KEY_ENV });
        out.push('=');
        rest = &rest[at + old.len()..];
    }
    out + rest
}

/// The words of a unit's command line, each with where it stands in the line: split at
/// spaces, with `"..."` and `'...'` kept together and a backslash taking the next character.
fn words(line: &str) -> Vec<(std::ops::Range<usize>, String)> {
    let mut out = Vec::new();
    let mut chars = line.char_indices().peekable();
    while let Some(&(start, c)) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        let (mut word, mut end, mut quote) = (String::new(), start, None);
        while let Some(&(at, c)) = chars.peek() {
            match (quote, c) {
                (None, c) if c.is_whitespace() => break,
                (None, '"' | '\'') => quote = Some(c),
                (Some(q), c) if c == q => quote = None,
                (_, '\\') => {
                    chars.next();
                    if let Some(&(_, escaped)) = chars.peek() {
                        word.push(escaped);
                    }
                }
                (_, c) => word.push(c),
            }
            if let Some((at, c)) = chars.next() {
                end = at + c.len_utf8();
            } else {
                end = at;
            }
        }
        out.push((start..end, word));
    }
    out
}

/// A word of a unit file as a path: `%h` is the home folder and `%%` a percent sign.
fn unit_path(word: &str, home: Option<&Path>) -> Option<PathBuf> {
    let (mut out, mut chars) = (String::new(), word.chars());
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('h') => out.push_str(home?.to_str()?),
            Some('%') | None => out.push('%'),
            Some(other) => {
                out.push('%');
                out.push(other);
            }
        }
    }
    Some(PathBuf::from(out))
}

/// What the migration reads from the old unit.
#[derive(Debug, Default)]
struct UnitRead {
    program: Option<String>,
    state_dir: Option<PathBuf>,
    config: Option<PathBuf>,
    env_files: Vec<PathBuf>,
}

/// The value of a `Name=` line, when the line is one.
fn setting<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    line.trim_start().strip_prefix(name)?.trim_start().strip_prefix('=')
}

/// The characters systemd takes before a command's program (`-`, `@` and the like).
const EXEC_MARKS: [char; 5] = ['@', '-', ':', '+', '!'];

impl UnitRead {
    fn of(text: &str, home: Option<&Path>) -> UnitRead {
        let mut read = UnitRead::default();
        for line in text.lines() {
            if let Some(value) = setting(line, "ExecStart") {
                let all = words(value.trim_start().trim_start_matches(EXEC_MARKS));
                let mut it = all.iter().map(|(_, word)| word.as_str());
                if let Some(program) = it.next() {
                    read.program = Some(program.to_string());
                }
                while let Some(word) = it.next() {
                    let path = |value: Option<&str>| value.and_then(|v| unit_path(v, home));
                    match word {
                        "--state-dir" => read.state_dir = path(it.next()),
                        "--config" => read.config = path(it.next()),
                        _ => {}
                    }
                }
            } else if let Some(value) = setting(line, "EnvironmentFile") {
                for (_, word) in words(value) {
                    read.env_files.extend(unit_path(word.trim_start_matches('-'), home));
                }
            }
        }
        read
    }
}

/// The new unit's text: the old one's, with its description, the program it starts (this one),
/// every path into the old folders, a plain key's variable and, in comments, the name changed.
fn rewrite_unit(text: &str, places: &Places) -> Result<String, String> {
    let exe = places.exe.to_str().ok_or("the path of this program is not valid text")?;
    let quoted = crate::unit::quote(exe)?;
    // Written with `%h` when the old unit wrote its program so and this one is in the home too.
    let in_home = places.home.as_ref().and_then(|home| places.exe.strip_prefix(home).ok()).and_then(slashed);
    let plain = |rest: &str| rest.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+@".contains(c));
    let old_program = UnitRead::of(text, None).program.unwrap_or_default();
    let exe = match in_home.filter(|rest| old_program.starts_with("%h/") && plain(rest)) {
        Some(rest) => format!("%h/{rest}"),
        None => quoted,
    };
    let forms = unit_forms(places);
    let mut out = Vec::new();
    for line in text.split('\n') {
        if line.trim_start().starts_with(['#', ';']) {
            out.push(line.replace(OLD_NAME, NEW_NAME));
            continue;
        }
        if setting(line, "Description").is_some() {
            out.push(format!("Description={}", crate::unit::DESCRIPTION));
            continue;
        }
        let mut new = line.to_string();
        for (old_form, new_form) in &forms {
            new = replace_bounded(&new, old_form, new_form).0;
        }
        if let Some(value) = setting(&new, "ExecStart") {
            // The program is the first word, after systemd's own marks before it.
            let offset = new.len() - value.len();
            let marks = value.len() - value.trim_start().trim_start_matches(EXEC_MARKS).len();
            if let Some((span, _)) = words(&value[marks..]).into_iter().next() {
                let (from, to) = (offset + marks + span.start, offset + marks + span.end);
                new = format!("{}{exe}{}", &new[..from], &new[to..]);
            }
        } else if setting(&new, "Environment").is_some() {
            new = rename_in_assignments(&new);
        }
        out.push(new);
    }
    Ok(out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// The unit of the installation the migration was written for.
    const UNIT: &str = "\
# kweb-bridge as a systemd user service. To install:
#   mkdir -p ~/.config/systemd/user
#   kweb-bridge systemd-unit <options> > ~/.config/systemd/user/kweb-bridge.service
[Unit]
Description=kweb mail Claude bridge
After=network-online.target

[Service]
Type=exec
ExecStart=%h/.local/bin/kweb-bridge --host 192.168.1.3 --port 18090 --claude %h/.local/bin/claude --max-runs 8 --keys %h/.config/kweb-bridge/keys.json --trusted-proxy 172.21.0.2 --trusted-proxy 172.21.0.1 --client-ip-header cf-connecting-ip --max-system 2097152 --followup-timeout 1800 --run-timeout 10800
Restart=on-failure
RestartSec=5
KillMode=control-group
TimeoutStopSec=30
NoNewPrivileges=yes
EnvironmentFile=-%h/.config/kweb-bridge/env

[Install]
WantedBy=default.target
";

    /// A service manager that only keeps book, and a service that answers when it runs.
    #[derive(Default)]
    struct Fake {
        active: Vec<String>,
        enabled: Vec<String>,
        /// Every call that changes something, in order.
        calls: Vec<String>,
        /// The state folder each unit serves when it runs.
        serves: BTreeMap<String, PathBuf>,
        /// What the running service says of its runs: (in progress, waiting).
        runs: (usize, u64),
        /// The new unit: its start fails, or it starts and never answers.
        start_fails: bool,
        never_answers: bool,
        /// The old unit runs and does not answer.
        old_is_mute: bool,
    }

    impl Fake {
        fn running(places: &Places) -> Fake {
            let mut fake = Fake { active: vec![OLD_UNIT.into()], enabled: vec![OLD_UNIT.into()], ..Fake::default() };
            fake.serves.insert(OLD_UNIT.into(), places.old_state.clone());
            fake.serves.insert(NEW_UNIT.into(), places.new_state.clone());
            fake
        }
        fn set(list: &mut Vec<String>, unit: &str, on: bool) {
            list.retain(|u| u != unit);
            if on {
                list.push(unit.to_string());
            }
        }
    }

    impl Service for Fake {
        fn is_active(&mut self, unit: &str) -> bool {
            self.active.iter().any(|u| u == unit)
        }
        fn is_enabled(&mut self, unit: &str) -> bool {
            self.enabled.iter().any(|u| u == unit)
        }
        fn stop(&mut self, unit: &str) -> Result<(), String> {
            self.calls.push(format!("stop {unit}"));
            Fake::set(&mut self.active, unit, false);
            Ok(())
        }
        fn start(&mut self, unit: &str) -> Result<(), String> {
            self.calls.push(format!("start {unit}"));
            if unit == NEW_UNIT && self.start_fails {
                return Err(format!("systemctl --user start {unit} failed: Unit failed to start"));
            }
            Fake::set(&mut self.active, unit, true);
            Ok(())
        }
        fn enable(&mut self, unit: &str) -> Result<(), String> {
            self.calls.push(format!("enable {unit}"));
            Fake::set(&mut self.enabled, unit, true);
            Ok(())
        }
        fn disable(&mut self, unit: &str) -> Result<(), String> {
            self.calls.push(format!("disable {unit}"));
            Fake::set(&mut self.enabled, unit, false);
            Ok(())
        }
        fn reload(&mut self) -> Result<(), String> {
            self.calls.push("daemon-reload".into());
            Ok(())
        }
        fn status(&mut self, state_dir: &Path) -> Option<Value> {
            let unit = self.active.iter().find(|u| self.serves.get(*u).is_some_and(|dir| dir == state_dir))?;
            if (unit == NEW_UNIT && self.never_answers) || (unit == OLD_UNIT && self.old_is_mute) {
                return None;
            }
            let runs: Vec<Value> = (0..self.runs.0).map(|n| json!({"id": format!("run{n}")})).collect();
            Some(json!({"ok": true, "version": "0.1.0", "pid": 4242, "listen": "http://192.168.1.3:18090/v1",
                "runs": runs, "parked": self.runs.1, "slots": {"max": 8, "free": 8 - self.runs.0},
                "stats": {"uptime_secs": 1}, "keys": {"required": true, "unnamed": 0, "named_live": 3}}))
        }
    }

    /// An installation like the one in production, under a temporary home.
    struct Install {
        root: PathBuf,
        places: Places,
    }

    impl Install {
        fn new(with_unit: bool) -> Install {
            let root = std::env::temp_dir().join(format!("gateway-migrate-{}", crate::secret::random_hex(8).unwrap()));
            let home = root.join("home");
            let config = home.join(".config");
            let state = home.join(".local").join("state");
            let units = config.join("systemd").join("user");
            let places = Places {
                home: Some(home.clone()),
                old_config: config.join(OLD_NAME),
                new_config: config.join(NEW_NAME),
                old_state: state.join(OLD_NAME),
                new_state: state.join(NEW_NAME),
                unit_dir: with_unit.then(|| units.clone()),
                exe: home.join(".local").join("bin").join(NEW_NAME),
            };
            for dir in [&places.old_config, &places.old_state, &units, &home.join(".local").join("bin")] {
                std::fs::create_dir_all(dir).unwrap();
            }
            let write = |dir: &Path, name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
            write(&places.old_config, "keys.json", r#"{"keys":[{"id":"8868ca11","label":"phone","hash":"ab"}]}"#);
            write(&places.old_config, "keys.json.lock", "");
            write(&places.old_config, "key.removed-20261125", "0123456789abcdef0123456789abcdef\n");
            let socket = places.old_state.join("admin.sock");
            write(&places.old_state, "admin.json", &json!({"token": "t0ken", "socket": socket}).to_string());
            write(&places.old_state, "admin.sock", "");
            write(&places.old_state, "bridge.lock", "");
            write(&places.old_state, "public.json", r#"{"on":true}"#);
            write(&places.old_state, "usage.json", r#"{"days":{"2026-11-25":{"requests":9}}}"#);
            if with_unit {
                write(&units, OLD_UNIT, UNIT);
            }
            write(&home.join(".local").join("bin"), OLD_NAME, "the old program");
            Install { root, places }
        }

        /// Every file under the home, by its path from there, with what it holds.
        fn files(&self) -> BTreeMap<String, String> {
            fn add(dir: &Path, base: &Path, out: &mut BTreeMap<String, String>) {
                for entry in std::fs::read_dir(dir).unwrap().flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        add(&path, base, out);
                    } else {
                        let name = slashed(path.strip_prefix(base).unwrap()).unwrap();
                        out.insert(name, std::fs::read_to_string(&path).unwrap());
                    }
                }
            }
            let mut out = BTreeMap::new();
            add(&self.root.join("home"), &self.root.join("home"), &mut out);
            out
        }
    }

    impl Drop for Install {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    const QUICK: Wait = Wait { tries: 3, pause: Duration::from_millis(1) };

    #[test]
    fn a_dry_run_says_what_it_would_do_and_changes_nothing() {
        let install = Install::new(true);
        let before = install.files();
        let mut service = Fake::running(&install.places);
        let said = run(&install.places, &mut service, false, false, QUICK).unwrap();
        assert_eq!(install.files(), before, "nothing was changed");
        assert!(service.calls.is_empty(), "{:?}", service.calls);
        assert!(said.contains("a dry run. Nothing was changed"), "{said}");
        assert!(said.contains("(running, enabled)"));
        assert!(said.contains("answers on its admin channel: 0 runs in progress, 0 of them waiting for tool results"));
        for step in [
            "1. stop kweb-bridge.service",
            "2. move ",
            "3. move ",
            "4. rename ",
            "5. write ",
            "6. disable kweb-bridge.service and keep its file as ",
            "7. systemctl --user daemon-reload, enable model-gateway.service and start it",
            "8. wait until it answers on its admin channel in ",
        ] {
            assert!(said.contains(step), "{step}: {said}");
        }
        assert!(said.contains("       - EnvironmentFile=-%h/.config/kweb-bridge/env\n"));
        assert!(said.contains("       + EnvironmentFile=-%h/.config/model-gateway/env\n"));
        assert!(said.contains("a key stays kweb_<id>_<secret>"));
        assert!(!said.contains("would refuse"));
        // With runs in progress the dry run says that --apply would refuse.
        service.runs = (2, 1);
        let said = run(&install.places, &mut service, false, false, QUICK).unwrap();
        assert!(said.contains("--apply would refuse: kweb-bridge.service has 2 runs in progress, 1 of them waiting"));
        assert_eq!(install.files(), before);
    }

    #[test]
    fn the_whole_migration_moves_the_folders_and_the_unit_and_starts_the_new_service() {
        let install = Install::new(true);
        let before = install.files();
        let mut service = Fake::running(&install.places);
        let said = run(&install.places, &mut service, true, false, QUICK).unwrap();
        assert_eq!(
            service.calls,
            [
                "stop kweb-bridge.service",
                "disable kweb-bridge.service",
                "daemon-reload",
                "enable model-gateway.service",
                "start model-gateway.service"
            ]
        );
        assert_eq!(
            (service.active.as_slice(), service.enabled.as_slice()),
            (&[NEW_UNIT.to_string()][..], &[NEW_UNIT.to_string()][..])
        );
        let after = install.files();
        // Every file of the two folders is where it should be, with what it held.
        for name in ["keys.json", "keys.json.lock", "key.removed-20261125"] {
            assert_eq!(after[&format!(".config/model-gateway/{name}")], before[&format!(".config/kweb-bridge/{name}")]);
        }
        for name in ["admin.json", "admin.sock", "public.json", "usage.json"] {
            let moved = &after[&format!(".local/state/model-gateway/{name}")];
            assert_eq!(moved, &before[&format!(".local/state/kweb-bridge/{name}")]);
        }
        assert!(after.contains_key(".local/state/model-gateway/gateway.lock"));
        assert!(!after.keys().any(|name| name.contains("kweb-bridge/") || name.ends_with("bridge.lock")), "{after:?}");
        assert!(!said.contains("rewrote"), "no file of this installation names a folder: {said}");
        // The unit: the old one kept under its new name, the new one with the same options.
        assert_eq!(after[".config/systemd/user/kweb-bridge.service.migrated"], UNIT);
        assert!(!after.contains_key(".config/systemd/user/kweb-bridge.service"));
        let unit = &after[".config/systemd/user/model-gateway.service"];
        let expected = UNIT
            .replace("# kweb-bridge as", "# model-gateway as")
            .replace("#   kweb-bridge systemd-unit", "#   model-gateway systemd-unit")
            .replace("user/kweb-bridge.service", "user/model-gateway.service")
            .replace("Description=kweb mail Claude bridge", &format!("Description={}", crate::unit::DESCRIPTION))
            .replace("ExecStart=%h/.local/bin/kweb-bridge --host", "ExecStart=%h/.local/bin/model-gateway --host")
            .replace("--keys %h/.config/kweb-bridge/keys.json", "--keys %h/.config/model-gateway/keys.json")
            .replace("EnvironmentFile=-%h/.config/kweb-bridge/env", "EnvironmentFile=-%h/.config/model-gateway/env");
        assert_eq!(unit, &expected);
        assert!(!unit.contains("kweb"), "{unit}");
        assert!(unit.contains("--trusted-proxy 172.21.0.2 --trusted-proxy 172.21.0.1 --client-ip-header cf-connecting-ip --max-system 2097152 --followup-timeout 1800 --run-timeout 10800\n"));
        // The old program is not the migration's to remove.
        assert_eq!(after[".local/bin/kweb-bridge"], "the old program");
        assert!(
            said.contains("model-gateway.service answers on its admin channel:\nmodel-gateway 0.1.0 (pid 4242)"),
            "{said}"
        );
        assert!(said.contains("The installation is now model-gateway. Issued keys are unchanged."));

        // A second run finds nothing to do, says so and touches nothing.
        service.calls.clear();
        for apply in [false, true] {
            let again = run(&install.places, &mut service, apply, false, QUICK).unwrap();
            assert!(again.contains("Nothing to migrate") && again.contains("already model-gateway"), "{again}");
            assert_eq!(install.files(), after);
            assert!(service.calls.is_empty());
        }
    }

    #[test]
    fn it_refuses_while_runs_are_in_progress_unless_forced() {
        let install = Install::new(true);
        let before = install.files();
        let mut service = Fake::running(&install.places);
        service.runs = (3, 2);
        let refused = run(&install.places, &mut service, true, false, QUICK).unwrap_err();
        assert!(refused.contains("kweb-bridge.service has 3 runs in progress, 2 of them waiting for tool results"));
        assert!(refused.contains("--force") && refused.ends_with("Nothing was changed."), "{refused}");
        assert_eq!(install.files(), before);
        assert!(service.calls.is_empty() && service.is_active(OLD_UNIT));
        // A service that runs and does not answer cannot be counted: the same.
        service.old_is_mute = true;
        let mute = run(&install.places, &mut service, true, false, QUICK).unwrap_err();
        assert!(mute.contains("does not answer on its admin channel") && mute.contains("--force"), "{mute}");
        assert_eq!(install.files(), before);
        assert!(service.calls.is_empty());
        service.old_is_mute = false;
        // Forced, it stops the service, runs and all, and migrates.
        let said = run(&install.places, &mut service, true, true, QUICK).unwrap();
        assert!(said.contains("stopped kweb-bridge.service"));
        assert!(service.is_active(NEW_UNIT) && !service.is_active(OLD_UNIT));
        assert!(install.places.new_config.join("keys.json").is_file() && !install.places.old_config.exists());
    }

    #[test]
    fn a_new_service_that_does_not_start_or_answer_puts_everything_back() {
        for answers_never in [false, true] {
            let install = Install::new(true);
            let before = install.files();
            let mut service = Fake::running(&install.places);
            service.start_fails = !answers_never;
            service.never_answers = answers_never;
            let failed = run(&install.places, &mut service, true, false, QUICK).unwrap_err();
            let why = if answers_never {
                "model-gateway.service was started but did not answer on its admin channel"
            } else {
                "systemctl --user start model-gateway.service failed: Unit failed to start"
            };
            assert!(failed.starts_with(&format!("the migration failed: {why}")), "{failed}");
            assert!(failed.ends_with("Everything was put back as it was, and kweb-bridge.service was started again."));
            assert!(failed.contains("Done before that:\nstopped kweb-bridge.service\nmoved "), "{failed}");
            // The folders, every file's text and the unit files are as they were.
            assert_eq!(install.files(), before);
            assert_eq!(service.active, [OLD_UNIT]);
            assert_eq!(service.enabled, [OLD_UNIT]);
            let tail: Vec<&str> = service.calls.iter().rev().take(3).rev().map(String::as_str).collect();
            assert_eq!(tail, ["daemon-reload", "enable kweb-bridge.service", "start kweb-bridge.service"]);
            assert!(service.calls.iter().any(|call| call == "disable model-gateway.service"));
            // Stopped in both cases: a unit whose start failed would otherwise be tried again
            // (Restart=on-failure).
            assert!(service.calls.iter().any(|call| call == "stop model-gateway.service"));
            // And the old service answers where it did.
            assert!(service.status(&install.places.old_state).is_some());
        }
    }

    #[test]
    fn a_folder_that_is_already_there_stops_it_before_anything_is_touched() {
        for which in 0..4 {
            let install = Install::new(true);
            let units = install.places.unit_dir.clone().unwrap();
            let in_the_way = match which {
                0 => install.places.new_config.clone(),
                1 => install.places.new_state.clone(),
                2 => units.join(NEW_UNIT),
                _ => units.join("kweb-bridge.service.migrated"),
            };
            if which < 2 {
                std::fs::create_dir_all(&in_the_way).unwrap();
            } else {
                std::fs::write(&in_the_way, "").unwrap();
            }
            let before = install.files();
            let mut service = Fake::running(&install.places);
            for apply in [false, true] {
                let stopped = run(&install.places, &mut service, apply, true, QUICK).unwrap_err();
                assert!(stopped.contains(&format!("{} already exists", in_the_way.display())), "{stopped}");
                assert!(stopped.contains("Nothing was changed"));
            }
            assert_eq!(install.files(), before);
            assert!(service.calls.is_empty() && service.is_active(OLD_UNIT));
        }
    }

    /// Where there is no unit (Windows, or a gateway started by hand), the folders are moved
    /// and nothing is started; an instance that still runs is not the migration's to stop.
    #[test]
    fn without_a_unit_the_folders_are_moved_and_a_running_instance_refuses_it() {
        let install = Install::new(false);
        let before = install.files();
        let mut service = Fake::default();
        // Something answers in the old state folder.
        service.active.push("by hand".into());
        service.serves.insert("by hand".into(), install.places.old_state.clone());
        for force in [false, true] {
            let refused = run(&install.places, &mut service, true, force, QUICK).unwrap_err();
            assert!(refused.contains("is running with") && refused.contains("Stop it and run this again"), "{refused}");
        }
        // Nothing answers, but the folder's lock is held.
        service.active.clear();
        let held = crate::keys::lock_file(&install.places.old_state.join(OLD_LOCK), None).unwrap().unwrap();
        assert!(run(&install.places, &mut service, true, true, QUICK).unwrap_err().contains("Stop it and run"));
        drop(held);
        assert_eq!(install.files(), before);

        let dry = run(&install.places, &mut service, false, false, QUICK).unwrap();
        assert!(dry.contains("unit      none (no systemd here)") && dry.contains("service   not running"), "{dry}");
        assert!(dry.contains("No systemd unit was moved: start model-gateway as you started kweb-bridge"));
        let said = run(&install.places, &mut service, true, false, QUICK).unwrap();
        assert!(said.contains("No systemd unit was moved") && said.contains("MODEL_GATEWAY_KEY in place of"), "{said}");
        assert!(service.calls.is_empty());
        let after = install.files();
        assert_eq!(after[".config/model-gateway/keys.json"], before[".config/kweb-bridge/keys.json"]);
        assert_eq!(after[".local/state/model-gateway/usage.json"], before[".local/state/kweb-bridge/usage.json"]);
        assert!(after.contains_key(".local/state/model-gateway/gateway.lock"));
        assert!(!install.places.old_config.exists() && !install.places.old_state.exists());
        assert!(run(&install.places, &mut service, true, false, QUICK).unwrap().contains("already model-gateway"));
    }

    /// A unit that names its folders in full, has a state folder and a config file of its own
    /// and a plain key in its environment file: each path and the variable's name follow, in
    /// the unit and in the files, and a failure puts their text back.
    #[test]
    fn paths_and_the_key_variable_in_the_unit_and_its_files_follow_the_move() {
        let install = Install::new(true);
        let places = &install.places;
        let abs = |path: &Path| path.to_str().unwrap().replace('\\', "/");
        let elsewhere = install.root.join("home").join("gateway-state");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join(OLD_LOCK), "").unwrap();
        let conf = places.old_config.join("bridge.conf");
        let conf_text = format!(
            "# options\nkeys = {}\nkey-file = {}-other/key\nclaude = /usr/bin/claude\n",
            abs(&places.old_config.join("keys.json")),
            abs(&places.old_config)
        );
        std::fs::write(&conf, &conf_text).unwrap();
        let env_file = install.root.join("home").join("gateway.env");
        std::fs::write(
            &env_file,
            "# the key\nKWEB_BRIDGE_KEY=0123456789abcdef0123456789abcdef\nNOT_KWEB_BRIDGE_KEY=1\n",
        )
        .unwrap();
        let unit = format!(
            "[Service]\nEnvironment=KWEB_BRIDGE_KEY=abc OTHER=1\nEnvironmentFile={}\n\
             ExecStart=-\"{}\" --config \"{}\" --state-dir {} --key-file {}\n",
            abs(&env_file),
            abs(&install.root.join("home").join(".local").join("bin").join(OLD_NAME)),
            abs(&conf),
            abs(&elsewhere),
            abs(&places.old_config.join("key")),
        );
        let unit_file = places.unit_dir.clone().unwrap().join(OLD_UNIT);
        std::fs::write(&unit_file, &unit).unwrap();
        let before = install.files();

        // The service uses the state folder its unit names: that is where it is asked.
        let mut service = Fake::running(places);
        service.serves.insert(OLD_UNIT.into(), elsewhere.clone());
        service.serves.insert(NEW_UNIT.into(), elsewhere.clone());
        service.runs = (1, 0);
        assert!(run(places, &mut service, true, false, QUICK).unwrap_err().contains("1 runs in progress"));
        service.runs = (0, 0);
        // First a start that fails: the files' text is back as it was.
        service.start_fails = true;
        assert!(run(places, &mut service, true, false, QUICK).unwrap_err().contains("Everything was put back"));
        assert_eq!(install.files(), before);
        service.start_fails = false;
        service.calls.clear();

        let said = run(places, &mut service, true, false, QUICK).unwrap();
        assert!(said.contains("KWEB_BRIDGE_KEY becomes MODEL_GATEWAY_KEY"), "{said}");
        let after = install.files();
        let new_conf = places.new_config.join("bridge.conf");
        assert_eq!(
            after[".config/model-gateway/bridge.conf"],
            format!(
                "# options\nkeys = {}\nkey-file = {}-other/key\nclaude = /usr/bin/claude\n",
                abs(&places.new_config.join("keys.json")),
                abs(&places.old_config)
            ),
            "a folder whose name only begins like the old one is another folder"
        );
        assert_eq!(
            after["gateway.env"],
            "# the key\nMODEL_GATEWAY_KEY=0123456789abcdef0123456789abcdef\nNOT_KWEB_BRIDGE_KEY=1\n"
        );
        let exe = crate::unit::quote(places.exe.to_str().unwrap()).unwrap();
        assert_eq!(
            after[".config/systemd/user/model-gateway.service"],
            format!(
                "[Service]\nEnvironment=MODEL_GATEWAY_KEY=abc OTHER=1\nEnvironmentFile={}\n\
                 ExecStart=-{exe} --config \"{}\" --state-dir {} --key-file {}\n",
                abs(&env_file),
                abs(&new_conf),
                abs(&elsewhere),
                abs(&places.new_config.join("key")),
            )
        );
        // The unit's own state folder stays where it is and its lock gets the new name; the
        // default one, which was there too, is moved.
        assert!(elsewhere.join(NEW_LOCK).is_file() && !elsewhere.join(OLD_LOCK).exists());
        assert!(places.new_state.join("usage.json").is_file() && !places.old_state.exists());
    }

    #[test]
    fn reads_and_rewrites_a_units_words() {
        let got: Vec<String> = words(r#"/opt/a  "b c" 'd e' f\ g "h\"i""#).into_iter().map(|(_, w)| w).collect();
        assert_eq!(got, ["/opt/a", "b c", "d e", "f g", "h\"i"]);
        let line = r#"/x "a b" c"#;
        let spans: Vec<&str> = words(line).into_iter().map(|(span, _)| &line[span]).collect();
        assert_eq!(spans, ["/x", "\"a b\"", "c"]);
        let home = Path::new("/home/me");
        assert_eq!(unit_path("%h/.config/x", Some(home)), Some(PathBuf::from("/home/me/.config/x")));
        assert_eq!(unit_path("/a/50%%/b", Some(home)), Some(PathBuf::from("/a/50%/b")));
        assert_eq!(unit_path("%h/x", None), None);
        let read = UnitRead::of(UNIT, Some(home));
        assert_eq!(read.program.as_deref(), Some("%h/.local/bin/kweb-bridge"));
        assert_eq!((read.state_dir, read.config), (None, None));
        assert_eq!(read.env_files, [PathBuf::from("/home/me/.config/kweb-bridge/env")]);

        let (text, n) = replace_bounded("a /h/x/kb/k.json /h/x/kb-old /mnt/h/x/kb /h/x/kb", "/h/x/kb", "/h/x/mg");
        assert_eq!((text.as_str(), n), ("a /h/x/mg/k.json /h/x/kb-old /mnt/h/x/kb /h/x/mg", 2));
        assert_eq!(rename_key_variable("A=1\n  KWEB_BRIDGE_KEY = x\nKWEB_BRIDGE_KEYS=2\n").1, 1);
        assert_eq!(
            rename_in_assignments("Environment=KWEB_BRIDGE_KEY=a MY_KWEB_BRIDGE_KEY=b \"KWEB_BRIDGE_KEY=c\""),
            "Environment=MODEL_GATEWAY_KEY=a MY_KWEB_BRIDGE_KEY=b \"MODEL_GATEWAY_KEY=c\""
        );
    }

    #[test]
    fn finds_the_folders_from_the_environment() {
        let env = |name: &str| match name {
            "HOME" => Some("/home/me".to_string()),
            "USERPROFILE" => Some("C:\\Users\\me".to_string()),
            "APPDATA" => Some("C:\\Users\\me\\AppData\\Roaming".to_string()),
            "LOCALAPPDATA" => Some("C:\\Users\\me\\AppData\\Local".to_string()),
            _ => None,
        };
        let places = Places::from_env(&env, PathBuf::from("/opt/model-gateway")).unwrap();
        if cfg!(windows) {
            assert_eq!(places.old_config, Path::new("C:\\Users\\me\\AppData\\Roaming").join("kweb-bridge"));
            assert_eq!(places.new_state, Path::new("C:\\Users\\me\\AppData\\Local").join("model-gateway"));
            assert!(places.unit_dir.is_none());
        } else {
            assert_eq!(places.old_config, Path::new("/home/me/.config/kweb-bridge"));
            assert_eq!(places.new_config, Path::new("/home/me/.config/model-gateway"));
            assert_eq!(places.old_state, Path::new("/home/me/.local/state/kweb-bridge"));
            assert_eq!(places.new_state, Path::new("/home/me/.local/state/model-gateway"));
            assert_eq!(places.unit_dir.as_deref(), Some(Path::new("/home/me/.config/systemd/user")));
        }
        assert!(Places::from_env(&|_| None, PathBuf::from("x")).is_err());
    }
}
