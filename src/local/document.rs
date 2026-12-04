use super::{
    check_workers,
    config::{apply_context_mode, entries, magic_plugins, text, MagicPlugin},
    decode_jsonc,
    jsonc::patch_document,
    migrate_workers,
    schema::pointer,
    workers_file, ConfigSchema, LocalPaths, ValidationIssue, WorkerRuns,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

const MISSING_CONFIG: &str = "{\n  \"$schema\": \"https://opencode.ai/config.json\"\n}\n";
const MISSING_WORKERS: &str = "{\n  \"workers\": {}\n}\n";
static SAVING: Mutex<()> = Mutex::new(());
static FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static DRAFT_REVISION: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
pub(super) static SAVE_TEST: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LocalFile {
    OpenCode,
    Workers,
    LegacyWorkers,
}

impl LocalFile {
    fn path(self, paths: &LocalPaths) -> &Path {
        match self {
            Self::OpenCode => &paths.opencode,
            Self::Workers => &paths.workers,
            Self::LegacyWorkers => &paths.legacy_workers,
        }
    }
}

#[derive(Clone)]
pub struct ConfigFile {
    pub path: PathBuf,
    pub raw: String,
    pub revision: String,
    pub exists: bool,
}

/// Reads only the selected Studio file, with Studio's empty document for a missing file.
pub fn config_read(paths: &LocalPaths, file: LocalFile) -> Result<ConfigFile, String> {
    let path = file.path(paths);
    let current = read_bytes(path).map_err(|e| format!("Could not read {}: {e}", path.display()))?;
    let revision = revision(current.as_deref());
    let exists = current.is_some();
    let raw = match current {
        Some(bytes) => String::from_utf8(bytes).map_err(|_| format!("{} is not UTF-8.", path.display()))?,
        None => {
            if file == LocalFile::OpenCode {
                MISSING_CONFIG.into()
            } else {
                MISSING_WORKERS.into()
            }
        }
    };
    Ok(ConfigFile { path: path.into(), raw, revision, exists })
}

fn read_bytes(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn revision(bytes: Option<&[u8]>) -> String {
    bytes.map_or_else(|| "missing".into(), |bytes| format!("{:x}", Sha256::digest(bytes)))
}

#[derive(Clone)]
struct DraftFile {
    snapshot: ConfigFile,
    base: Value,
    value: Value,
}

#[derive(Clone)]
struct PendingWorkerSave {
    opencode_revision: String,
    targets: Vec<(String, String)>,
}

/// Two logical drafts, each retaining its own source text and content revision.
#[derive(Clone)]
pub struct LocalDraft {
    paths: LocalPaths,
    config: DraftFile,
    workers: DraftFile,
    workers_imported: bool,
    save_import: bool,
    opencode_revision: u64,
    last_magic_plugins: Vec<MagicPlugin>,
    pending_worker_save: Option<PendingWorkerSave>,
}

#[derive(Debug)]
pub struct SavedFile {
    pub path: PathBuf,
    pub revision: String,
    pub backup: Option<PathBuf>,
}

#[derive(Debug, Default)]
pub struct SaveReport {
    pub opencode: Option<SavedFile>,
    pub workers: Option<SavedFile>,
    pub restart_required: bool,
}

#[derive(Debug)]
pub enum SaveIssue {
    Busy,
    Conflict,
    Invalid(String),
    Schema(Vec<ValidationIssue>),
    Io(io::Error),
}

impl std::fmt::Display for SaveIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => f.write_str("A save is already in progress."),
            Self::Conflict => f.write_str("The file changed outside this editor. Reload it before saving."),
            Self::Invalid(s) => f.write_str(s),
            Self::Schema(issues) => {
                for (i, issue) in issues.iter().enumerate() {
                    if i != 0 {
                        writeln!(f)?;
                    }
                    write!(f, "config{} {}", issue.path, issue.message)?;
                }
                Ok(())
            }
            Self::Io(e) => e.fmt(f),
        }
    }
}

#[derive(Debug)]
pub struct SaveError {
    pub file: PathBuf,
    pub issue: SaveIssue,
    /// Files already replaced by this attempt. Their baselines have been advanced.
    pub completed: Box<SaveReport>,
}

impl std::fmt::Display for SaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.file.display(), self.issue)
    }
}
impl std::error::Error for SaveError {}

impl LocalDraft {
    pub fn open(paths: LocalPaths) -> Result<Self, String> {
        let config = config_read(&paths, LocalFile::OpenCode)?;
        let config = DraftFile::new(config, |file| {
            decode_jsonc(&file.raw).map_err(|e| format!("{}: {e}", file.path.display()))
        })?;
        let snapshot = config_read(&paths, LocalFile::Workers)?;
        let workers_imported = !snapshot.exists;
        let workers = DraftFile::new(snapshot, |file| {
            if file.exists {
                parse_workers(file)
            } else {
                let legacy = config_read(&paths, LocalFile::LegacyWorkers)?;
                let legacy = serde_json::from_str(&legacy.raw).unwrap_or_default();
                Ok(migrate_workers(&legacy, &config.value["agents"], &paths.default_worker_agent))
            }
        })?;
        let last_magic_plugins = magic_plugins(&config.value);
        Ok(Self {
            paths,
            config,
            workers,
            workers_imported,
            save_import: false,
            last_magic_plugins,
            opencode_revision: DRAFT_REVISION.fetch_add(1, Ordering::Relaxed),
            pending_worker_save: None,
        })
    }

    pub fn paths(&self) -> &LocalPaths {
        &self.paths
    }
    pub fn opencode(&self) -> &Value {
        &self.config.value
    }
    pub fn opencode_mut(&mut self) -> &mut Value {
        self.opencode_revision = DRAFT_REVISION.fetch_add(1, Ordering::Relaxed);
        &mut self.config.value
    }
    pub fn workers(&self) -> &Value {
        &self.workers.value
    }
    pub fn workers_mut(&mut self) -> &mut Value {
        &mut self.workers.value
    }

    pub fn snapshot(&self, file: LocalFile) -> Option<&ConfigFile> {
        match file {
            LocalFile::OpenCode => Some(&self.config.snapshot),
            LocalFile::Workers => Some(&self.workers.snapshot),
            LocalFile::LegacyWorkers => None,
        }
    }

    pub fn is_changed(&self, file: LocalFile) -> bool {
        match file {
            LocalFile::OpenCode => self.config.changed(),
            LocalFile::Workers => {
                self.workers.changed()
                    || self.save_import
                    || !same_worker_order(&self.workers.base, &self.workers.value)
            }
            LocalFile::LegacyWorkers => false,
        }
    }

    pub fn workers_imported(&self) -> bool {
        self.workers_imported
    }
    pub fn save_imported_workers(&mut self) {
        self.save_import = self.workers_imported;
    }
    pub fn raw_editor(&self) -> RawConfig {
        RawConfig::new(self.opencode(), self.opencode_revision)
    }

    /// Remembers complete plugin entries and their positions during an editing session.
    pub fn select_context(&mut self, mode: super::ContextSelection) {
        let plugins = magic_plugins(self.opencode());
        if !plugins.is_empty() {
            self.last_magic_plugins = plugins;
        }
        self.opencode_revision = DRAFT_REVISION.fetch_add(1, Ordering::Relaxed);
        apply_context_mode(&mut self.config.value, mode, &self.last_magic_plugins, None);
    }

    /// Re-reads both files transactionally in memory, discarding the draft on success.
    pub fn reload(&mut self) -> Result<(), String> {
        *self = Self::open(self.paths.clone())?;
        Ok(())
    }

    pub fn changed_on_disk(&self) -> Result<bool, String> {
        let mut changed = false;
        for snapshot in [&self.config.snapshot, &self.workers.snapshot] {
            match snapshot.checked_bytes() {
                Ok(_) => {}
                Err(SaveIssue::Conflict) => changed = true,
                Err(error) => return Err(format!("{} · {error}", snapshot.path.display())),
            }
        }
        Ok(changed)
    }

    pub fn review_changes(&self, file: LocalFile) -> Vec<FieldDifference> {
        let draft = match file {
            LocalFile::OpenCode => &self.config,
            LocalFile::Workers => &self.workers,
            LocalFile::LegacyWorkers => return vec![],
        };
        let mut changes = vec![];
        collect_changes("", Some(&draft.base), Some(&draft.value), &mut changes);
        changes
    }

    pub fn rebase(
        &self,
        mut latest: Self,
        use_draft: &std::collections::BTreeSet<usize>,
    ) -> (Self, Vec<(LocalFile, FieldDifference)>) {
        let mut conflicts = vec![];
        for (file, draft, target) in [
            (LocalFile::OpenCode, &self.config, &mut latest.config),
            (LocalFile::Workers, &self.workers, &mut latest.workers),
        ] {
            target.value =
                merge_fields("", Some(&draft.base), Some(&draft.value), Some(&target.base), &mut |path, disk, ours| {
                    let index = conflicts.len();
                    conflicts.push((file, preview_change(path, disk, ours)));
                    use_draft.contains(&index)
                })
                .unwrap_or_default();
        }
        latest.save_import = self.save_import && latest.workers_imported;
        (latest, conflicts)
    }

    /// Reverts the saved OpenCode values without writing the unfinished worker draft.
    /// Normal save preflight protects the completed OpenCode revision from newer disk edits.
    pub fn undo_saved_opencode(&self, mut saved: Self) -> Self {
        *saved.opencode_mut() = self.config.base.clone();
        saved.workers.value = saved.workers.base.clone();
        saved.save_import = false;
        saved.pending_worker_save = None;
        saved
    }

    /// Previews and validates pending changes without writing either file.
    pub fn preflight(&self, schema: &ConfigSchema) -> Result<Vec<LocalFile>, SaveError> {
        Ok(self.prepare(schema)?.into_iter().map(|(file, _)| file).collect())
    }

    fn prepare(&self, schema: &ConfigSchema) -> Result<Vec<(LocalFile, String)>, SaveError> {
        let config_changed = self.is_changed(LocalFile::OpenCode);
        let workers_changed = self.is_changed(LocalFile::Workers);
        let error = |file: LocalFile, issue| SaveError {
            file: file.path(&self.paths).into(),
            issue,
            completed: Box::default(),
        };
        if !config_changed && !workers_changed {
            return Ok(vec![]);
        }
        let canonical = |path: &Path| {
            fs::canonicalize(path).unwrap_or_else(|_| {
                fs::canonicalize(parent(path))
                    .ok()
                    .and_then(|dir| path.file_name().map(|name| dir.join(name)))
                    .unwrap_or_else(|| std::path::absolute(path).unwrap_or_else(|_| path.into()))
            })
        };
        if canonical(&self.paths.opencode) == canonical(&self.paths.workers) {
            return Err(error(
                LocalFile::Workers,
                SaveIssue::Invalid("OpenCode and workers need separate files.".into()),
            ));
        }
        if workers_changed && canonical(&self.paths.workers) == canonical(&self.paths.legacy_workers) {
            return Err(error(
                LocalFile::Workers,
                SaveIssue::Invalid("The earlier Claude workers file is only read.".into()),
            ));
        }
        if config_changed && canonical(&self.paths.opencode) == canonical(&self.paths.legacy_workers) {
            return Err(error(
                LocalFile::OpenCode,
                SaveIssue::Invalid("The earlier Claude workers file is only read.".into()),
            ));
        }
        let mut edits = Vec::new();
        if config_changed {
            let validate = |value: &Value| {
                let issues = schema.validate_edit(&self.config.base, value);
                if issues.is_empty() {
                    Ok(())
                } else {
                    Err(error(LocalFile::OpenCode, SaveIssue::Schema(issues)))
                }
            };
            validate(&self.config.value)?;
            let raw = self.config.render(true).map_err(|e| error(LocalFile::OpenCode, SaveIssue::Invalid(e)))?;
            let output = decode_jsonc(&raw).map_err(|e| error(LocalFile::OpenCode, SaveIssue::Invalid(e)))?;
            validate(&output)?;
            edits.push((LocalFile::OpenCode, raw));
        }
        if workers_changed {
            self.paths.check_migrated().map_err(|e| error(LocalFile::Workers, SaveIssue::Invalid(e)))?;
            check_workers(&self.workers.value).map_err(|e| error(LocalFile::Workers, SaveIssue::Invalid(e)))?;
            if config_changed {
                self.validate_pending_targets(&self.config.value).map_err(|issue| error(LocalFile::Workers, issue))?;
            } else {
                self.verify_pending_worker_save().map_err(|issue| error(LocalFile::Workers, issue))?;
            }
            let raw = self.workers.render(false).map_err(|e| error(LocalFile::Workers, SaveIssue::Invalid(e)))?;
            edits.push((LocalFile::Workers, raw));
        }
        for (file, _) in &edits {
            self.snapshot(*file).expect("editable file").checked_bytes().map_err(|e| error(*file, e))?;
        }
        Ok(edits)
    }

    /// Validates both drafts first and commits OpenCode before workers. A partial save is retryable.
    pub fn save(&mut self, schema: &ConfigSchema) -> Result<SaveReport, SaveError> {
        self.save_with(schema, |_, draft, raw| draft.commit(raw))
    }

    fn save_with(
        &mut self,
        schema: &ConfigSchema,
        mut commit: impl FnMut(LocalFile, &mut DraftFile, String) -> Result<SavedFile, SaveIssue>,
    ) -> Result<SaveReport, SaveError> {
        let _lock = SAVING.try_lock().map_err(|_| SaveError {
            file: self.paths.opencode.clone(),
            issue: SaveIssue::Busy,
            completed: Box::default(),
        })?;
        let edits = self.prepare(schema)?;
        let saving_workers = edits.iter().any(|(file, _)| *file == LocalFile::Workers);
        let mut report = SaveReport::default();
        let plugins_changed = ["plugins", "plugin"].iter().any(|key| self.config.base[*key] != self.config.value[*key]);
        for (file, raw) in edits {
            if file == LocalFile::Workers {
                if let Err(issue) = self.verify_pending_worker_save() {
                    return Err(SaveError { file: self.paths.workers.clone(), issue, completed: Box::new(report) });
                }
            }
            let draft = if file == LocalFile::OpenCode { &mut self.config } else { &mut self.workers };
            let saved = match commit(file, draft, raw) {
                Ok(saved) => saved,
                Err(issue) => {
                    return Err(SaveError { file: draft.snapshot.path.clone(), issue, completed: Box::new(report) })
                }
            };
            if file == LocalFile::OpenCode {
                report.opencode = Some(saved);
                report.restart_required = plugins_changed;
                if saving_workers {
                    self.pending_worker_save = Some(self.worker_save_dependency());
                }
            } else {
                report.workers = Some(saved);
                self.workers_imported = false;
                self.save_import = false;
                self.pending_worker_save = None;
            }
        }
        Ok(report)
    }

    fn worker_save_dependency(&self) -> PendingWorkerSave {
        let targets = entries(&self.workers.value["workers"])
            .filter_map(|(name, worker)| {
                let agent = worker["agent"].as_str()?;
                let changed = self.workers.base["workers"].get(name) != Some(worker);
                (changed
                    && WorkerRuns::of(worker) == Some(WorkerRuns::OpenCode)
                    && self.config.base["agents"].get(agent).is_some_and(Value::is_object)
                    && !super::BUILTIN_AGENTS.contains(&agent))
                .then(|| (name.clone(), agent.to_owned()))
            })
            .collect();
        PendingWorkerSave { opencode_revision: self.config.snapshot.revision.clone(), targets }
    }

    fn verify_pending_worker_save(&self) -> Result<(), SaveIssue> {
        let Some(pending) = &self.pending_worker_save else { return Ok(()) };
        if pending.targets.is_empty() {
            return Ok(());
        }
        let current = config_read(&self.paths, LocalFile::OpenCode).map_err(SaveIssue::Invalid)?;
        if current.revision == pending.opencode_revision && current.revision == self.config.snapshot.revision {
            return self.validate_pending_targets(&self.config.base);
        }
        let current = decode_jsonc(&current.raw).map_err(|_| {
            SaveIssue::Invalid(
                "The OpenCode configuration changed and could not be verified for the pending workers.".into(),
            )
        })?;
        self.validate_pending_targets(&current)
    }

    fn validate_pending_targets(&self, config: &Value) -> Result<(), SaveIssue> {
        let Some(pending) = &self.pending_worker_save else { return Ok(()) };
        for (worker, original_agent) in &pending.targets {
            let entry = &self.workers()["workers"][worker];
            let agent = if WorkerRuns::of(entry) == Some(WorkerRuns::OpenCode) {
                text(&entry["agent"])
            } else if !super::workers_of_agent(self.workers(), original_agent).is_empty() {
                original_agent
            } else {
                continue;
            };
            if !super::BUILTIN_AGENTS.contains(&agent) && !config["agents"].get(agent).is_some_and(Value::is_object) {
                return Err(SaveIssue::Invalid(format!(
                    "The OpenCode agent \"{agent}\" is missing from the current configuration. Restore it or update the pending worker before retrying."
                )));
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct FieldDifference {
    pub path: String,
    pub disk: String,
    pub proposed: String,
}

fn preview_change(path: &str, disk: Option<&Value>, proposed: Option<&Value>) -> FieldDifference {
    let leaf = path.rsplit('/').next().unwrap_or("");
    let protected =
        path.split('/').any(super::schema::sensitive_key) || super::schema::sensitive_container_field(leaf, path);
    let preview = |value: Option<&Value>| match value {
        None => "—".into(),
        Some(_) if protected => "Protected value".into(),
        Some(Value::Object(fields)) => format!("{} fields", fields.len()),
        Some(Value::Array(items)) => format!("{} items", items.len()),
        Some(Value::String(value)) if value.contains("kweb_") || value.contains("Bearer ") => "Protected value".into(),
        Some(Value::String(value)) if leaf == "baseURL" => super::display_endpoint(value),
        Some(Value::String(value)) => value.lines().next().unwrap_or("").chars().take(120).collect(),
        Some(value) => value.to_string(),
    };
    FieldDifference { path: path.into(), disk: preview(disk), proposed: preview(proposed) }
}

fn collect_changes(path: &str, disk: Option<&Value>, proposed: Option<&Value>, output: &mut Vec<FieldDifference>) {
    if disk == proposed {
        return;
    }
    match (disk, proposed) {
        (Some(Value::Object(a)), Some(Value::Object(b))) => {
            for key in a.keys().chain(b.keys().filter(|k| !a.contains_key(*k))) {
                collect_changes(&pointer(path, key), a.get(key), b.get(key), output);
            }
        }
        (None, Some(Value::Object(fields))) if !fields.is_empty() => {
            for (key, value) in fields {
                collect_changes(&pointer(path, key), None, Some(value), output);
            }
        }
        _ => output.push(preview_change(path, disk, proposed)),
    }
}

fn merge_fields(
    path: &str,
    base: Option<&Value>,
    ours: Option<&Value>,
    disk: Option<&Value>,
    conflict: &mut impl FnMut(&str, Option<&Value>, Option<&Value>) -> bool,
) -> Option<Value> {
    if base == ours || disk == ours {
        return disk.cloned();
    }
    if disk == base {
        return ours.cloned();
    }
    if let (Some(Value::Object(a)), Some(Value::Object(b))) = (ours, disk) {
        if base.is_none_or(Value::is_object) {
            let object = b
                .keys()
                .chain(a.keys().filter(|k| !b.contains_key(*k)))
                .filter_map(|key| {
                    let value = merge_fields(
                        &pointer(path, key),
                        base.and_then(|v| v.get(key)),
                        a.get(key),
                        b.get(key),
                        conflict,
                    )?;
                    Some((key.clone(), value))
                })
                .collect();
            return Some(Value::Object(object));
        }
    }
    if conflict(path, disk, ours) {
        ours.cloned()
    } else {
        disk.cloned()
    }
}

fn parse_workers(file: &ConfigFile) -> Result<Value, String> {
    let path = file.path.display().to_string();
    let value = serde_json::from_str(&file.raw)
        .map_err(|e| format!("{path} is not valid JSON ({e}). Fix or delete it, then reload."))?;
    workers_file(value, &path)
}

impl ConfigFile {
    fn checked_bytes(&self) -> Result<Option<Vec<u8>>, SaveIssue> {
        let bytes = read_bytes(&self.path).map_err(SaveIssue::Io)?;
        if revision(bytes.as_deref()) != self.revision {
            return Err(SaveIssue::Conflict);
        }
        Ok(bytes)
    }
}

impl DraftFile {
    fn new(snapshot: ConfigFile, parse: impl FnOnce(&ConfigFile) -> Result<Value, String>) -> Result<Self, String> {
        let base = parse(&snapshot)?;
        Ok(Self { snapshot, value: base.clone(), base })
    }

    fn changed(&self) -> bool {
        self.value != self.base
    }

    fn render(&self, jsonc: bool) -> Result<String, String> {
        if self.snapshot.exists {
            let patched = patch_document(&self.snapshot.raw, &self.value, jsonc)?;
            if jsonc {
                return Ok(patched);
            }
            let parsed = serde_json::from_str(&patched).map_err(|e| e.to_string())?;
            if same_worker_order(&parsed, &self.value) {
                return Ok(patched);
            }
        }
        serde_json::to_string_pretty(&self.value).map(|s| s + "\n").map_err(|e| e.to_string())
    }

    fn commit(&mut self, raw: String) -> Result<SavedFile, SaveIssue> {
        let current = self.snapshot.checked_bytes()?;
        let path = &self.snapshot.path;
        fs::create_dir_all(parent(path)).map_err(SaveIssue::Io)?;
        // The worker service skips .bak and .backup files when snapshotting this folder.
        let staged = StagedFile::new(path, "bak-tmp", raw.as_bytes()).map_err(SaveIssue::Io)?;
        let backup = current
            .as_deref()
            .map(|bytes| StagedFile::new(path, "backup", bytes))
            .transpose()
            .map_err(SaveIssue::Io)?;
        self.snapshot.checked_bytes()?;
        // An external editor can still change the destination between this check and replacement.
        staged.replace(path, current.is_some()).map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                SaveIssue::Conflict
            } else {
                SaveIssue::Io(e)
            }
        })?;
        let backup = backup.map(StagedFile::keep);
        self.snapshot.revision = revision(Some(raw.as_bytes()));
        self.snapshot.raw = raw;
        self.snapshot.exists = true;
        self.base = self.value.clone();
        Ok(SavedFile { path: path.clone(), revision: self.snapshot.revision.clone(), backup })
    }
}

fn same_worker_order(before: &Value, after: &Value) -> bool {
    super::config::entries(&before["workers"])
        .map(|(key, _)| key)
        .eq(super::config::entries(&after["workers"]).map(|(key, _)| key))
}

fn parent(path: &Path) -> &Path {
    path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."))
}

struct StagedFile(Option<PathBuf>);
impl StagedFile {
    fn new(target: &Path, purpose: &str, bytes: &[u8]) -> io::Result<Self> {
        let mut name = target.file_name().ok_or(io::ErrorKind::InvalidInput)?.to_os_string();
        let seq = FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        name.push(format!(".{purpose}-{now}-{}-{seq}", std::process::id()));
        let path = target.with_file_name(name);
        let mut file = private_create(&path)?;
        let staged = Self(Some(path));
        let saved = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        saved?;
        Ok(staged)
    }

    fn keep(mut self) -> PathBuf {
        self.0.take().expect("active staged file")
    }

    fn replace(mut self, target: &Path, exists: bool) -> io::Result<()> {
        let source = self.0.as_deref().expect("active staged file");
        if exists {
            fs::rename(source, target)?;
            self.0 = None;
            Ok(())
        } else {
            // A non-cooperating writer that creates a missing target wins the race.
            #[cfg(windows)]
            {
                use std::os::windows::ffi::OsStrExt;
                use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
                let wide = |path: &Path| path.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
                let from = wide(&std::path::absolute(source)?);
                let to = wide(&std::path::absolute(target)?);
                // SAFETY: Both arguments are valid, NUL-terminated paths for this call.
                if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                self.0 = None;
                Ok(())
            }
            #[cfg(not(windows))]
            fs::hard_link(source, target)
        }
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

pub(super) fn write_private_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    fs::create_dir_all(parent(path))?;
    StagedFile::new(path, "tmp", bytes)?.replace(path, true)
}

#[cfg(not(windows))]
fn private_create(path: &Path) -> io::Result<File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

#[cfg(windows)]
fn private_create(path: &Path) -> io::Result<File> {
    use std::{
        ffi::c_void,
        mem::size_of,
        os::windows::{
            ffi::OsStrExt,
            io::{FromRawHandle, OwnedHandle},
        },
        ptr,
    };
    use windows_sys::Win32::{
        Foundation::{LocalFree, GENERIC_WRITE, INVALID_HANDLE_VALUE},
        Security::{
            Authorization::{ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW},
            GetTokenInformation, TokenUser, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
        },
        Storage::FileSystem::{CreateFileW, CREATE_NEW, FILE_ATTRIBUTE_NORMAL},
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    struct LocalAllocation(*mut c_void);
    impl Drop for LocalAllocation {
        fn drop(&mut self) {
            // SAFETY: Both conversion APIs below allocate with LocalAlloc.
            unsafe {
                LocalFree(self.0);
            }
        }
    }
    let wide = std::path::absolute(path)?.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    // SAFETY: Win32 receives valid output pointers and suitably aligned token storage.
    // Each successful handle/allocation is transferred to its corresponding RAII owner.
    unsafe {
        let mut token = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let _token = OwnedHandle::from_raw_handle(token);
        let mut len = 0;
        GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut len);
        if len < size_of::<TOKEN_USER>() as u32 {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![0usize; (len as usize).div_ceil(size_of::<usize>())];
        if GetTokenInformation(token, TokenUser, buffer.as_mut_ptr().cast(), len, &mut len) == 0 {
            return Err(io::Error::last_os_error());
        }
        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        let mut sid = ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut sid) == 0 {
            return Err(io::Error::last_os_error());
        }
        let _sid = LocalAllocation(sid.cast());
        let mut sddl = "D:P(A;;FA;;;".encode_utf16().collect::<Vec<_>>();
        let mut digit = sid;
        while *digit != 0 {
            sddl.push(*digit);
            digit = digit.add(1);
        }
        sddl.extend([b')' as u16, 0]);
        let mut descriptor = ptr::null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1, &mut descriptor, ptr::null_mut()) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let _descriptor = LocalAllocation(descriptor);
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let file = CreateFileW(
            wide.as_ptr(),
            GENERIC_WRITE,
            0,
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        );
        if file == INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            Ok(File::from_raw_handle(file))
        }
    }
}

/// Editable logical JSON with path-bound placeholders for stored secrets.
pub struct RawConfig {
    pub text: String,
    marker: String,
    secrets: std::collections::BTreeMap<String, (String, Value)>,
    revision: u64,
}

impl RawConfig {
    fn new(config: &Value, revision: u64) -> Self {
        let source = Zeroizing::new(config.to_string());
        let mut marker = "«protected value ".to_owned();
        while source.contains(&marker) {
            marker.push('_');
        }
        let mut secrets = std::collections::BTreeMap::new();
        let mut value = config.clone();
        walk(&mut value, "", &mut |key, path, v| {
            let is_ref = ["{env:", "{file:"].iter().any(|prefix| text(v).starts_with(prefix) && text(v).ends_with('}'));
            if super::schema::sensitive_container_field(key, path)
                || super::schema::sensitive_key(key)
                    && !is_ref
                    && (v.is_string() || key.eq_ignore_ascii_case("authorization"))
            {
                let placeholder = format!("{marker}{}»", secrets.len() + 1);
                let secret = std::mem::replace(v, Value::from(placeholder.clone()));
                secrets.insert(path.to_owned(), (placeholder, secret));
            }
            Ok(())
        })
        .expect("infallible redaction");
        Self { text: serde_json::to_string_pretty(&value).expect("JSON value"), marker, secrets, revision }
    }

    /// Applies valid raw JSON to the same draft revision the editor opened on.
    pub fn apply(&self, draft: &mut LocalDraft, input: &str) -> Result<(), String> {
        let value = self.decode(draft, input)?;
        *draft.opencode_mut() = value;
        Ok(())
    }

    pub fn apply_checked(&self, draft: &mut LocalDraft, schema: &ConfigSchema, input: &str) -> Result<(), String> {
        let value = self.decode(draft, input)?;
        let issues = schema.validate_edit(&draft.config.base, &value);
        if !issues.is_empty() {
            return Err(SaveIssue::Schema(issues).to_string());
        }
        *draft.opencode_mut() = value;
        Ok(())
    }

    fn decode(&self, draft: &LocalDraft, input: &str) -> Result<Value, String> {
        if draft.opencode_revision != self.revision {
            return Err("The configuration changed since you opened Raw JSON; reopen it.".into());
        }
        let mut value: Value = serde_json::from_str(input)
            .map_err(|e| format!("Invalid raw JSON at line {}, column {}.", e.line(), e.column()))?;
        if !value.is_object() {
            return Err("The raw JSON must be an object.".into());
        }
        walk(&mut value, "", &mut |_, path, v| {
            if text(v).starts_with(&self.marker) {
                let (_, original) = self
                    .secrets
                    .get(path)
                    .filter(|(placeholder, _)| text(v) == placeholder)
                    .ok_or("A protected value was moved or edited.")?;
                *v = original.clone();
            }
            Ok(())
        })?;
        Ok(value)
    }
}

fn walk(
    value: &mut Value,
    path: &str,
    visit: &mut impl FnMut(&str, &str, &mut Value) -> Result<(), String>,
) -> Result<(), String> {
    if let Some(map) = value.as_object_mut() {
        for (name, value) in map {
            let path = pointer(path, name);
            visit(name, &path, value)?;
            walk(value, &path, visit)?;
        }
    } else if let Some(list) = value.as_array_mut() {
        for (i, value) in list.iter_mut().enumerate() {
            let key = i.to_string();
            let path = pointer(path, &key);
            visit(&key, &path, value)?;
            walk(value, &path, visit)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn partial_save_retry_rechecks_worker_agent_on_disk() {
        let _guard = SAVE_TEST.lock().unwrap();
        let root = tempfile::tempdir().unwrap();
        let paths = LocalPaths::for_home(root.path(), root.path());
        let mut draft = LocalDraft::open(paths.clone()).unwrap();
        let schema = ConfigSchema::bundled().unwrap();
        draft.opencode_mut()["agents"] = json!({"review":{"mode":"all"}});
        super::super::write_agent_worker(draft.workers_mut(), "review", "review", true).unwrap();
        let error = draft
            .save_with(&schema, |file, draft, raw| {
                if file == LocalFile::Workers {
                    return Err(SaveIssue::Io(io::ErrorKind::PermissionDenied.into()));
                }
                draft.commit(raw)
            })
            .unwrap_err();
        assert!(error.completed.opencode.is_some());
        assert!(!paths.workers.exists());

        draft.workers_mut()["workers"]["review"]["agent"] = "missing".into();
        assert!(draft.save(&schema).unwrap_err().to_string().contains("OpenCode agent \"missing\" is missing"));
        draft.workers_mut()["workers"]["review"]["agent"] = "review".into();

        fs::write(&paths.opencode, "{}").unwrap();
        let error = draft.save(&schema).unwrap_err();
        assert!(error.to_string().contains("OpenCode agent \"review\" is missing"));
        assert!(!paths.workers.exists());

        // An external edit that still defines the agent is compatible with the pending worker.
        let edited = r#"{"agents":{"review":{"mode":"all","description":"edited separately"}}}"#;
        fs::write(&paths.opencode, edited).unwrap();
        let saved = draft.save(&schema).unwrap();
        assert!(saved.opencode.is_none() && saved.workers.is_some());
        assert_eq!(fs::read_to_string(&paths.opencode).unwrap(), edited);
        assert_eq!(
            parse_workers(&config_read(&paths, LocalFile::Workers).unwrap()).unwrap()["workers"]["review"]["agent"],
            "review"
        );
    }
}
