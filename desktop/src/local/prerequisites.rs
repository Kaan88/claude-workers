//! Windows prerequisite checks use the same setup script as Inno Setup.

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Prerequisite {
    Node,
    Claude,
    OpenCode,
    Codex,
    Git,
}

impl Prerequisite {
    pub const ALL: [Self; 5] = [Self::Node, Self::Claude, Self::OpenCode, Self::Codex, Self::Git];

    pub fn name(self) -> &'static str {
        match self {
            Self::Node => "Node.js",
            Self::Claude => "Claude Code",
            Self::OpenCode => "OpenCode",
            Self::Codex => "Codex CLI",
            Self::Git => "Git",
        }
    }

    pub fn purpose(self) -> &'static str {
        match self {
            Self::Node => "Required to run the workers bridge (18 or newer).",
            Self::Claude => "Required to host the bridge and run Claude workers.",
            Self::OpenCode => "Runs workers that use OpenCode agents.",
            Self::Codex => "Runs GPT workers through Codex.",
            Self::Git => "Enables Git updates and Claude Code Bash tools on Windows.",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Node => "node",
            Self::Claude => "claude",
            Self::OpenCode => "opencode",
            Self::Codex => "codex",
            Self::Git => "git",
        }
    }

    fn flag(self) -> &'static str {
        match self {
            Self::Node => "-InstallNode",
            Self::Claude => "-InstallClaude",
            Self::OpenCode => "-InstallOpenCode",
            Self::Codex => "-InstallCodex",
            Self::Git => "-InstallGit",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrerequisiteStatus {
    pub item: Prerequisite,
    pub found: bool,
    pub version: String,
    pub detail: String,
    pub url: String,
}

struct SetupRecord<'a> {
    id: &'a str,
    state: &'a str,
    version: &'a str,
    detail: &'a str,
    url: &'a str,
}

impl<'a> SetupRecord<'a> {
    fn parse(line: &'a str) -> Option<Self> {
        let mut fields = line.strip_prefix("CW|")?.splitn(5, '|');
        Some(Self {
            id: fields.next()?,
            state: fields.next()?,
            version: fields.next()?,
            detail: fields.next()?,
            url: fields.next()?,
        })
    }

    fn prerequisite(&self, item: Prerequisite) -> PrerequisiteStatus {
        PrerequisiteStatus {
            item,
            found: matches!(self.state, "found" | "already" | "installed"),
            version: self.version.into(),
            detail: self.detail.into(),
            url: self.url.into(),
        }
    }
}

fn run_setup(flags: &[&str]) -> Result<std::process::Output, String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::{env, process::Command};
        let app = env::current_exe().map_err(|e| format!("Could not locate the bridge bundle: {e}"))?;
        let script = app.with_file_name("bridge").join("setup.ps1");
        #[cfg(debug_assertions)]
        let script = if script.is_file() { script } else { std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../setup.ps1") };
        if !script.is_file() {
            return Err("Run the Claude Workers installer to get the bundled setup script.".into());
        }
        Command::new("powershell.exe")
            .creation_flags(0x08000000)
            .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(script)
            .args(flags)
            .output()
            .map_err(|e| format!("Could not run Windows setup: {e}. Check that Windows PowerShell is available."))
    }
    #[cfg(not(windows))]
    {
        let _ = flags;
        Err("Run setup.sh from the Claude Workers repository in a terminal.".into())
    }
}

fn setup_error(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    format!(
        "Windows setup did not report a result ({}). {} Run setup.ps1 in PowerShell for details.",
        output.status,
        stderr.lines().find(|line| !line.trim().is_empty() && !line.starts_with("#<")).unwrap_or("").trim()
    )
}

pub(super) fn prerequisite_status() -> Result<Vec<PrerequisiteStatus>, String> {
    let output = run_setup(&["-ProbePrerequisites"])?;
    let text = String::from_utf8_lossy(&output.stdout);
    Prerequisite::ALL
        .into_iter()
        .map(|item| {
            text.lines()
                .filter_map(SetupRecord::parse)
                .find(|report| report.id == item.key())
                .map(|report| report.prerequisite(item))
                .ok_or_else(|| setup_error(&output))
        })
        .collect()
}

pub fn install_prerequisite(item: Prerequisite) -> Result<PrerequisiteStatus, String> {
    let output = run_setup(&["-PrerequisitesOnly", item.flag()])?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(SetupRecord::parse)
        .find(|report| report.id == item.key())
        .map(|report| report.prerequisite(item))
        .ok_or_else(|| setup_error(&output))
}

pub fn bridge_install(update: bool) -> Result<String, String> {
    let mut flags = vec!["-Bundled", "-SelectPrerequisites"];
    if update {
        flags.push("-UpdateBridge");
    }
    let output = run_setup(&flags)?;
    let text = String::from_utf8_lossy(&output.stdout);
    let bridge = text.lines().filter_map(SetupRecord::parse).find(|report| report.id == "bridge");
    match bridge {
        Some(report) if report.state == "installed" && output.status.success() => {
            Ok("Bridge registered. Start a new Claude Code session and add a worker.".into())
        }
        Some(report) => Err(report.detail.into()),
        None => Err(setup_error(&output)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_results_preserve_the_manager_failure_and_vendor_link() {
        let output = "Installing Node.js\r\nCW|node|failed||WinGet exit code 0x8A150019. Administrator permission is needed.|https://nodejs.org/en/download\r\n";
        let raw = output.lines().filter_map(SetupRecord::parse).next().unwrap();
        let row = raw.prerequisite(Prerequisite::Node);
        assert!(!row.found);
        assert!(row.detail.contains("0x8A150019"));
        assert_eq!(row.url, "https://nodejs.org/en/download");
        assert_eq!(Prerequisite::OpenCode.flag(), "-InstallOpenCode");
    }

    #[test]
    fn probe_and_install_use_the_same_readiness_rules() {
        for state in ["found", "already", "installed"] {
            let line = format!("CW|codex|{state}|0.170.0||");
            let row = SetupRecord::parse(&line).unwrap().prerequisite(Prerequisite::Codex);
            assert!(row.found);
            assert_eq!(row.version, "0.170.0");
        }
        assert!(SetupRecord::parse("CW|node|found").is_none());
    }
}
