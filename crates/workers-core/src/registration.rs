//! Shared registration inventory for the installer and desktop diagnostics.
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
};
pub fn strip_verbatim(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

pub fn same_path(a: &Path, b: &Path) -> bool {
    let na = strip_verbatim(a).to_string_lossy().replace('\\', "/");
    let nb = strip_verbatim(b).to_string_lossy().replace('\\', "/");
    let na = na.trim_end_matches('/');
    let nb = nb.trim_end_matches('/');
    if cfg!(windows) {
        na.eq_ignore_ascii_case(nb)
    } else {
        na == nb
    }
}

fn claude_json_of(dir: &Path, standard: &Path) -> PathBuf {
    if same_path(dir, standard) {
        standard.parent().unwrap_or(standard).join(".claude.json")
    } else {
        dir.join(".claude.json")
    }
}

pub fn source(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("Cannot read {}: {e}", path.display())),
    }
}

pub fn object(file: &Path, text: Option<&str>) -> Result<Value, String> {
    let doc: Value = serde_json::from_str(text.unwrap_or("{}").trim_start_matches('\u{feff}'))
        .map_err(|e| format!("Invalid JSON in {}: {e}", file.display()))?;
    if !doc.is_object() {
        return Err(format!("Expected an object in {}", file.display()));
    }
    Ok(doc)
}

fn add_path(paths: &mut Vec<PathBuf>, path: PathBuf) -> Result<(), String> {
    if !path.is_absolute() {
        return Err(format!("Expected absolute path: {}", path.display()));
    }
    if !paths.iter().any(|p| same_path(p, &path)) {
        if paths.len() >= 1024 {
            return Err("Too many linked Claude accounts or workers files".into());
        }
        paths.push(path);
    }
    Ok(())
}

pub fn targets(
    home: &Path,
    workers_file: PathBuf,
    desktop: Option<PathBuf>,
) -> Result<Vec<PathBuf>, String> {
    let standard = home.join(".claude");
    let mut targets = vec![claude_json_of(&standard, &standard)];
    if let Some(d) = desktop {
        if d.parent()
            .unwrap()
            .try_exists()
            .map_err(|e| e.to_string())?
        {
            add_path(&mut targets, d)?;
        }
    }
    let mut files = Vec::new();
    add_path(&mut files, workers_file)?;
    let (mut i, mut j) = (0, 0);
    while i < targets.len() || j < files.len() {
        while i < targets.len() {
            let target = &targets[i];
            i += 1;
            let doc = object(target, source(target)?.as_deref())?;
            if let Some(vars) = doc
                .get("mcpServers")
                .and_then(|m| m.get("workers"))
                .and_then(|s| s.get("env"))
            {
                let setting = |key: &str| {
                    vars.get(key)
                        .and_then(Value::as_str)
                        .filter(|v| !v.is_empty())
                        .map(PathBuf::from)
                };
                if let Some(f) = setting("WORKERS_FILE")
                    .or_else(|| setting("WORKERS_HOME").map(|d| d.join("workers.json")))
                {
                    add_path(&mut files, f)?
                }
            }
        }
        while j < files.len() {
            let file = &files[j];
            j += 1;
            let doc = object(file, source(file)?.as_deref())?;
            if let Some(accounts) = doc.get("claudeAccounts") {
                let invalid = || format!("Invalid claudeAccounts in {}", file.display());
                for account in accounts.as_array().ok_or_else(invalid)? {
                    let dir = Path::new(account.as_str().ok_or_else(invalid)?);
                    if !dir.is_absolute() || (!same_path(dir, &standard) && !dir.is_dir()) {
                        return Err(format!(
                            "Invalid Claude account folder in {}: {}",
                            file.display(),
                            dir.display()
                        ));
                    }
                    add_path(&mut targets, claude_json_of(dir, &standard))?;
                }
            }
        }
    }
    Ok(targets)
}
