//! Read-only systemd previews and a reviewed, revision-checked replacement.

use model_gateway::remote::Remote;

use super::{check::ssh, shell_path, shell_word};

#[derive(Clone, Debug)]
pub struct Unit {
    pub(super) name: &'static str,
    pub(super) path: &'static str,
    pub(super) generate: String,
    pub(super) config: Option<String>,
    pub(super) linger: bool,
}

#[derive(Clone, Debug)]
pub struct UnitReview {
    old: String,
    new: String,
    diff: String,
}

impl UnitReview {
    pub fn summary(&self) -> &'static str {
        if self.old == self.new {
            "Unit is identical. The service will only be enabled and started if needed."
        } else if self.old == "missing" {
            "No installed unit. The service will be installed and started."
        } else {
            "The installed unit differs. It will be backed up before replacement, and the service will restart."
        }
    }

    pub fn diff(&self) -> &str {
        &self.diff
    }

    fn parse(bytes: &str) -> Result<Self, String> {
        let (header, diff) = bytes.split_once('\n').ok_or("SSH returned no systemd preview.")?;
        let (old, new) = header.trim_end().split_once(' ').ok_or("SSH returned an invalid systemd preview.")?;
        let hash = |hash: &str| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit());
        if !(old == "missing" || hash(old))
            || !hash(new)
            || (old != "missing" && old != new && !diff.starts_with("--- "))
        {
            return Err("SSH returned an invalid systemd preview.".into());
        }
        Ok(Self { old: old.into(), new: new.into(), diff: redact_diff(diff) })
    }
}

impl Unit {
    /// Both preview and install derive the same bytes. The preview uses only pipes and reads.
    fn snapshot(&self) -> String {
        format!("set -euo pipefail\nunit={}\n{}\n{}\n", self.path, self.generate, SNAPSHOT)
    }

    pub(super) fn preview(&self, remote: &Remote) -> Result<UnitReview, String> {
        let (code, out) = ssh(remote, &self.preview_command())?;
        if code != 0 {
            return Err(format!(
                "Could not preview {} over SSH (exit {code}). Check the CLI paths and existing unit.",
                self.name
            ));
        }
        UnitReview::parse(&out)
    }

    fn preview_command(&self) -> String {
        bash(&format!("{}\nprintf '%s %s\\n' \"$old_hash\" \"$new_hash\"\n{DIFF}", self.snapshot()))
    }

    pub(super) fn command(&self, review: Option<&UnitReview>) -> String {
        let guard = if let Some(review) = review {
            format!(
                "[ \"$old_hash\" = {} ] && [ \"$new_hash\" = {} ] || \
                 {{ echo 'The installed or proposed unit changed. Review it again.' >&2; exit 4; }}",
                shell_word(&review.old),
                shell_word(&review.new)
            )
        } else {
            format!(
                "{DIFF}\nif [ \"$old_hash\" != \"$new_hash\" ]; then\n\
                 printf 'Install this unit? Type yes to continue: '; read -r answer; [ \"$answer\" = yes ] || exit 1\nfi"
            )
        };
        let config = self.config.as_ref().map_or(String::new(), |path| {
            format!("cfg={}\nmkdir -p -- \"$(dirname -- \"$cfg\")\"\nif [ ! -e \"$cfg\" ]; then (umask 077; set -C; : > \"$cfg\"); fi\n", shell_path(path))
        });
        let linger = if self.linger { "\nloginctl enable-linger \"$USER\"" } else { "" };
        let script = format!(
            "{}\n{guard}\nservice={}\n{APPLY_BEFORE_CONFIG}\n{config}{APPLY_AFTER_CONFIG}{linger}",
            self.snapshot(),
            self.name,
        );
        bash(&script)
    }
}

fn bash(script: &str) -> String {
    format!("bash -c {}", shell_word(script))
}

// The sentinel preserves trailing newlines. The generated text ends in one newline.
const SNAPSHOT: &str = r#"digest() { sha256sum | cut -d ' ' -f 1; }
current() {
    old=''
    old_hash=missing
    if [ -e "$unit" ] || [ -L "$unit" ]; then
        [ -f "$unit" ] && [ "$(wc -c < "$unit")" -le 65536 ] || exit 3
        old=$(cat -- "$unit" && printf .) || exit 3
        old=${old%.}
        old_hash=$(printf '%s' "$old" | digest)
    fi
}
current
proposed=$(generate)
proposed+=$'\n'
new_hash=$(printf '%s' "$proposed" | digest)"#;

const DIFF: &str = r#"if [ "$old_hash" != missing ] && [ "$old_hash" != "$new_hash" ]; then
    diff -u --label installed --label proposed <(printf '%s' "$old") <(printf '%s' "$proposed") || [ "$?" = 1 ]
fi"#;

const APPLY_BEFORE_CONFIG: &str = r#"if [ "$old_hash" = "$new_hash" ]; then
    echo 'Unit is identical.'
    systemctl --user enable --now "$service"
    exit
fi
mkdir -p -- "$(dirname -- "$unit")"
staged=$(mktemp "$unit.new.XXXXXX")
trap 'rm -f -- "$staged"' EXIT
printf '%s' "$proposed" > "$staged"
reviewed_old=$old_hash
current
[ "$old_hash" = "$reviewed_old" ] || { echo 'The installed unit changed. Review it again.' >&2; exit 4; }"#;

const APPLY_AFTER_CONFIG: &str = r#"if [ "$old_hash" != missing ]; then
    backup=$(mktemp "$unit.bak.$(date -u +%Y%m%dT%H%M%SZ).XXXXXX")
    cat -- "$unit" > "$backup"
    [ "$(digest < "$backup")" = "$reviewed_old" ] && [ "$(digest < "$unit")" = "$reviewed_old" ] || {
        echo 'The installed unit changed. Review it again.' >&2
        exit 4
    }
    printf 'Previous unit backed up to %s\n' "$backup"
fi
mv -fT -- "$staged" "$unit"
systemctl --user daemon-reload
systemctl --user enable "$service"
systemctl --user restart "$service""#;

fn redact_diff(diff: &str) -> String {
    diff.lines()
        .map(|line| {
            let body = line.get(1..).unwrap_or(line).trim_start();
            let lower = body.to_ascii_lowercase();
            if lower.starts_with("environment=")
                || lower.starts_with("setcredential")
                || ["kweb_", "api_key", "api-key", "token=", "secret=", "password=", "authorization:", "bearer "]
                    .iter()
                    .any(|word| lower.contains(word))
            {
                format!("{}[redacted]", line.chars().next().unwrap_or(' '))
            } else {
                line.chars().filter(|c| !c.is_control() || *c == '\t').collect()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_previews_distinguish_identical_changed_and_missing_units_and_redact_credentials() {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let same = UnitReview::parse(&format!("{a} {a}\n")).unwrap();
        assert!(same.summary().contains("identical"));
        let missing = UnitReview::parse(&format!("missing {a}\n")).unwrap();
        assert!(missing.summary().contains("No installed unit"));
        let changed = UnitReview::parse(&format!(
            "{a} {b}\n--- installed\n+++ proposed\n@@ -1 +1 @@\n-Environment=API_KEY=private\n+Restart=on-failure\n"
        ))
        .unwrap();
        assert!(changed.summary().contains("backed up"));
        assert!(changed.diff().contains("-[redacted]"));
        assert!(changed.diff().contains("+Restart=on-failure"));
        assert!(!changed.diff().contains("private"));
        assert!(UnitReview::parse(&format!("{a} {b}\n")).is_err());
    }

    #[test]
    #[ignore = "runs generated Linux shell commands with a local Bash and a fake systemctl"]
    fn linux_unit_commands_preview_replace_restart_and_refuse_stale_review() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("gateway.service");
        let original = "[Service]\nRestartSec=17\n\n";
        std::fs::write(&file, original).unwrap();
        let command = |code: &str| {
            let bash = std::env::var_os("MG_SETUP_TEST_BASH").unwrap_or_else(|| "bash".into());
            std::process::Command::new(bash)
                .args(["--noprofile", "--norc", "-c"])
                .arg(format!("systemctl() {{ printf '%s\\n' \"$*\" >> calls; }}\nexport -f systemctl\n{code}"))
                .current_dir(dir.path())
                .output()
                .unwrap()
        };
        let unit = Unit {
            name: "gateway",
            path: "./gateway.service",
            generate: "generate() { printf '%s\\n' '[Service]' 'RestartSec=5'; }".into(),
            config: None,
            linger: false,
        };
        let preview = || {
            let out = command(&unit.preview_command());
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            UnitReview::parse(&String::from_utf8(out.stdout).unwrap()).unwrap()
        };
        let changed = preview();
        assert!(changed.diff().contains("-RestartSec=17"), "{}", changed.diff());
        assert!(changed.diff().contains("+RestartSec=5"), "{}", changed.diff());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
        assert!(!dir.path().join("calls").exists());

        let out = command(&unit.command(Some(&changed)));
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "[Service]\nRestartSec=5\n");
        let backup = std::fs::read_dir(dir.path())
            .unwrap()
            .map(Result::unwrap)
            .find(|file| file.file_name().to_string_lossy().starts_with("gateway.service.bak."))
            .unwrap();
        assert_eq!(std::fs::read_to_string(backup.path()).unwrap(), original);
        let calls = dir.path().join("calls");
        assert_eq!(
            std::fs::read_to_string(&calls).unwrap(),
            "--user daemon-reload\n--user enable gateway\n--user restart gateway\n"
        );

        let same = preview();
        assert!(same.summary().contains("identical"));
        assert!(command(&unit.command(Some(&same))).status.success());
        assert!(std::fs::read_to_string(&calls).unwrap().ends_with("--user enable --now gateway\n"));
        std::fs::write(&file, "[Service]\nRestartSec=42\n").unwrap();
        assert_eq!(command(&unit.command(Some(&same))).status.code(), Some(4));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "[Service]\nRestartSec=42\n");
    }

    #[test]
    fn reviewed_install_checks_both_digests_and_restarts_only_after_a_replacement() {
        let review = UnitReview { old: "a".repeat(64), new: "b".repeat(64), diff: String::new() };
        let unit = Unit {
            name: "gateway",
            path: "~/gateway.service",
            generate: "generate() { echo unit; }".into(),
            config: None,
            linger: false,
        };
        let command = unit.command(Some(&review));
        assert!(command.contains(&review.old) && command.contains(&review.new));
        assert!(command.find("Review it again").unwrap() < command.find("mv -fT").unwrap());
        assert!(command.find("mv -fT").unwrap() < command.find("restart \"$service\"").unwrap());
        assert!(command.contains(".bak.$(date -u"));
    }
}
