//! The setup cards' commands and their execution policy.

use std::net::{IpAddr, Ipv6Addr};

use super::{shell_path, shell_word, unit::Unit, Check, Target, SERVICE};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CommandId {
    Requirements,
    Claude,
    Codex,
    Install,
    Musl,
    Key,
    Service,
    CodexService,
    Connection,
    WebPassword,
    WebService,
}

impl CommandId {
    pub fn requires_confirmation(self) -> bool {
        !matches!(self, Self::Requirements | Self::Connection | Self::Musl)
    }

    pub fn interactive(self) -> bool {
        matches!(self, Self::Claude | Self::Codex | Self::WebPassword)
    }

    pub fn copy_only(self) -> bool {
        self == Self::Musl
    }
}

pub(super) struct Block {
    pub id: CommandId,
    pub text: String,
    pub unit: Option<Unit>,
}

impl Block {
    fn new(id: CommandId, text: impl Into<String>) -> Self {
        Self { id, text: text.into(), unit: None }
    }

    fn unit(id: CommandId, unit: Unit) -> Self {
        Self { id, text: unit.command(None), unit: Some(unit) }
    }
}

pub(super) struct Step {
    pub title: &'static str,
    pub explanation: &'static str,
    pub commands: Vec<Block>,
    pub check: Option<Check>,
}

const INSTALL: &str = r#"set -e
export PATH="$HOME/.cargo/bin:$PATH" GIT_TERMINAL_PROMPT=0
src=$HOME/.local/share/model-gateway/claude-workers
repo=https://github.com/Kaan88/claude-workers
mkdir -p "$HOME/.local/share/model-gateway" ~/.local/bin
if [ -e "$src" ] || [ -L "$src" ]; then
    top=$(git -C "$src" rev-parse --show-toplevel 2>/dev/null || :)
    if [ -L "$src" ] || [ -z "$top" ] || [ ! "$top" -ef "$src" ]; then
        echo "$src is not a managed Git checkout." >&2
        exit 1
    fi
    origin=$(git -C "$src" remote get-url origin 2>/dev/null || :)
    if [ "$origin" != "$repo" ] && [ "$origin" != "$repo.git" ]; then
        echo "$src has an unexpected origin. Use the official claude-workers repository." >&2
        exit 1
    fi
    git -C "$src" pull --ff-only origin
else
    git clone --branch main "$repo" "$src"
fi
cd "$src"
cargo build --release --locked --manifest-path gateway/Cargo.toml --target-dir gateway/target --bin model-gateway
install -m 755 gateway/target/release/model-gateway ~/.local/bin/model-gateway.new
if [ -e ~/.local/bin/model-gateway ]; then
    cp -p ~/.local/bin/model-gateway ~/.local/bin/model-gateway.bak
fi
mv -fT -- ~/.local/bin/model-gateway.new ~/.local/bin/model-gateway"#;

fn ps_word(text: &str) -> String {
    let mut word = String::from("'");
    for ch in text.chars() {
        if matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}') {
            word.push(ch);
        }
        word.push(ch);
    }
    word.push('\'');
    word
}

fn ps_args(args: &[String]) -> String {
    args.iter().map(|arg| ps_word(arg)).collect::<Vec<_>>().join(" ")
}

fn transfer(server: &str, destination: &str, ssh_args: &[String]) -> String {
    let mut ssh = ssh_args.iter().skip(1).take_while(|arg| arg.as_str() != "--").cloned().collect::<Vec<_>>();
    if ssh.is_empty() {
        ssh = vec!["-o".into(), "BatchMode=yes".into()];
    }
    let mut scp = Vec::new();
    for option in ssh.as_chunks::<2>().0 {
        if option[0] == "-o" {
            if let Some((name, value)) = option[1].split_once('=') {
                if name.trim().eq_ignore_ascii_case("port") {
                    scp.extend(["-P".into(), value.trim().into()]);
                    continue;
                }
            }
        }
        scp.extend_from_slice(option);
    }
    let ssh = ps_args(&ssh);
    let scp = ps_args(&scp);
    let server = ps_word(server);
    let destination = ps_word(&format!("{destination}:~/.local/bin/model-gateway.scp-new"));
    let install = ps_word("chmod 755 ~/.local/bin/model-gateway.scp-new && mv -fT -- ~/.local/bin/model-gateway.scp-new ~/.local/bin/model-gateway");
    format!(
        "# PowerShell, from the repository checkout\nrustup target add x86_64-unknown-linux-musl\n\
         $env:CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER = 'rust-lld'\n\
         cargo build --release --locked --manifest-path gateway/Cargo.toml --target-dir gateway/target --bin model-gateway --target x86_64-unknown-linux-musl\n\
         if ($LASTEXITCODE -eq 0) {{\n    ssh {ssh} -- {server} 'mkdir -p ~/.local/bin'\n\
         \x20   if ($LASTEXITCODE -eq 0) {{\n        scp {scp} -- gateway/target/x86_64-unknown-linux-musl/release/model-gateway {destination}\n\
         \x20       if ($LASTEXITCODE -eq 0) {{ ssh {ssh} -- {server} {install} }}\n    }}\n}}"
    )
}

// Validate an existing config through the gateway. For a fresh install add its final
// name to ExecStart without creating a config during the preview.
const CONFIG_UNIT: &str = r#"cfg=$(realpath -ms -- "$cfg")
[[ "$cfg" != *$'\n'* && "$cfg" != *$'\r'* ]] || exit 3
escaped=${cfg//%/%%}
escaped=${escaped//\$/\$\$}
if [[ "$escaped" == *[!a-zA-Z0-9/._:=,@+-]* ]]; then
    escaped=${escaped//\\/\\\\}
    escaped=${escaped//\"/\\\"}
    escaped="\"$escaped\""
fi
printf '# The limits (none given) are in %s, which the unit reads with --config; a panel saves the limits it\n# changes while the gateway runs into the same file, so they last after a restart.\n' "$cfg"
while IFS= read -r line; do
    if [[ "$line" == ExecStart=* && "${#config_args[@]}" = 0 ]]; then
        line="$line --config $escaped"
    fi
    printf '%s\n' "$line"
done <<< "$generated""#;

impl Target {
    pub(super) fn steps(&self) -> [Step; 6] {
        use CommandId as Id;
        let server = if self.server.is_empty() { "user@gateway.lan" } else { &self.server };
        let (user, host) = server.rsplit_once('@').map_or(("", server), |(u, h)| (u, h));
        let destination = if host.parse::<Ipv6Addr>().is_ok() {
            if user.is_empty() {
                format!("[{host}]")
            } else {
                format!("{user}@[{host}]")
            }
        } else {
            server.to_string()
        };
        let musl = transfer(server, &destination, &self.ssh_options);
        let bin = shell_path(if self.command.is_empty() { "~/.local/bin/model-gateway" } else { &self.command });
        let keys = shell_path(&self.keys);
        let limits = shell_path(&self.limits);
        let state =
            self.remote_state.as_ref().map_or(String::new(), |path| format!(" --state-dir {}", shell_path(path)));
        let lan = if self.endpoint.host.parse::<IpAddr>().is_ok() {
            format!("lan={}", shell_word(&self.endpoint.host))
        } else {
            format!(
                "lan=$(getent ahosts {} | awk 'NR == 1 {{ print $1 }}')\n\
                 [ -n \"$lan\" ] || {{ echo 'Set a LAN inference IP in Settings.' >&2; exit 1; }}",
                shell_word(&self.endpoint.host)
            )
        };
        let service = |codex: bool| {
            let extra = if codex { " \\\n    --codex \"$codex\" --codex-model gpt-6.2-sol" } else { "" };
            let codex_path = if codex { "\ncodex=$(command -v codex)" } else { "" };
            let generate = format!(
                "generate() {{\nexport PATH=\"$HOME/.local/bin:$PATH\"\n{lan}\n\
                 claude=$(command -v claude) || return 1{codex_path}\n\
                 cfg={limits}\nconfig_args=()\nif [ -e \"$cfg\" ] || [ -L \"$cfg\" ]; then config_args=(--config \"$cfg\"); fi\n\
                 generated=$({bin} systemd-unit \\\n    --host \"$lan\" --port {} --keys {keys} \\\n    --claude \"$claude\"{extra} \"${{config_args[@]}}\") || return 1\n\
                 {CONFIG_UNIT}\n}}",
                self.endpoint.port,
            );
            Block::unit(
                if codex { Id::CodexService } else { Id::Service },
                Unit {
                    name: "model-gateway",
                    path: SERVICE,
                    generate,
                    config: Some(self.limits.clone()),
                    linger: !codex,
                },
            )
        };
        [
            Step {
                title: "Prepare the server",
                explanation: "Check the Linux architecture and Claude CLI path. Sign in to Claude in a terminal. Codex is optional.",
                commands: vec![
                    Block::new(Id::Requirements, "uname -sm && PATH=\"$HOME/.local/bin:$PATH\" command -v claude"),
                    Block::new(Id::Claude, "PATH=$HOME/.local/bin:$PATH exec claude"),
                    Block::new(Id::Codex, "PATH=$HOME/.local/bin:$PATH exec codex login"),
                ],
                check: None,
            },
            Step {
                title: "Build and install the binary",
                explanation: "Build on the Linux server using Git and Rust. Set Remote command in Settings to ~/.local/bin/model-gateway to use this build.",
                commands: vec![
                    Block::new(Id::Install, INSTALL),
                    Block::new(Id::Musl, musl),
                ],
                check: Some(Check::Binary),
            },
            Step {
                title: "Create a named key",
                explanation: "Save the opencode key from the one-time key dialog when it opens.",
                commands: vec![Block::new(Id::Key, format!("{bin} keys new opencode --local --keys {keys}"))],
                check: Some(Check::Keys),
            },
            Step {
                title: "Enable the gateway service",
                explanation: "Use the server's LAN IP and detected Claude CLI. The second block enables Codex model support.",
                commands: vec![service(false), service(true)],
                check: Some(Check::Service),
            },
            Step {
                title: "Connect this app",
                explanation: "Read the server's gateway status, then verify the desktop connection using the same test as Settings.",
                commands: vec![Block::new(Id::Connection, format!("{bin} status --local{state}"))],
                check: Some(Check::Connection),
            },
            Step {
                title: "Optional web panel and public access",
                explanation: "Set the web panel password in a terminal before enabling the web service. Manage Cloudflare and public access on Settings and Access.",
                commands: vec![
                    Block::new(Id::WebPassword, format!("{bin} web password")),
                    Block::unit(Id::WebService, Unit {
                        name: "model-gateway-web",
                        path: "~/.config/systemd/user/model-gateway-web.service",
                        generate: format!(
                            "generate() {{\n{lan}\ncase \"$lan\" in *:*) lan=\"[$lan]\" ;; esac\n\
                             {bin} web systemd-unit --listen \"$lan:18091\"\n}}"
                        ),
                        config: None,
                        linger: false,
                    }),
                ],
                check: None,
            },
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::{ps_word, transfer, CommandId::*, INSTALL};

    #[test]
    #[ignore = "runs the install shell commands with fake Git and Cargo"]
    fn managed_build_refuses_foreign_origin_and_replaces_binary_only_after_a_successful_build() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("server");
        let installation = home.join(".local/bin/model-gateway");
        let source = home.join(".local/share/model-gateway/claude-workers");
        let previous_source = home.join(".local/share/model-gateway/src");
        std::fs::create_dir_all(&previous_source).unwrap();
        std::fs::create_dir_all(installation.parent().unwrap()).unwrap();
        std::fs::write(&installation, "installed binary").unwrap();
        let bash = std::env::var_os("MG_SETUP_TEST_BASH").unwrap_or_else(|| "bash".into());
        let run_install = |mode: &str| {
            // Rebase ~/ only for this fixture, without changing the process's home.
            let script = INSTALL.replace("$HOME/", "$fixture/server/").replace("~/", "$fixture/server/");
            let shell = format!(
                r#"fixture=$PWD
mode={mode}
git() {{
    case "$3" in
        rev-parse) test "$mode" != not_git && printf '%s\n' "$2" ;;
        remote) if [ "$mode" = foreign ]; then echo https://elsewhere.example/project; else echo https://github.com/Kaan88/claude-workers.git; fi ;;
        pull) printf 'pulled %s\n' "$*" ;;
        *) test "$*" = "clone --branch main https://github.com/Kaan88/claude-workers $5" && mkdir -p "$5" ;;
    esac
}}
cargo() {{
    [ "$mode" != broken ] || return 88
    [ "$*" = 'build --release --locked --manifest-path gateway/Cargo.toml --target-dir gateway/target --bin model-gateway' ] || return 89
    mkdir -p gateway/target/release
    printf 'built binary' > gateway/target/release/model-gateway
}}
{script}"#
            );
            std::process::Command::new(&bash)
                .args(["--noprofile", "--norc", "-c", &shell])
                .current_dir(dir.path())
                .output()
                .unwrap()
        };
        let out = run_install("fresh");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(source.is_dir());
        assert!(previous_source.is_dir());
        assert_eq!(std::fs::read_to_string(&installation).unwrap(), "built binary");
        std::fs::write(&installation, "installed binary").unwrap();
        for mode in ["not_git", "foreign", "broken"] {
            let out = run_install(mode);
            assert!(!out.status.success(), "{mode}");
            assert_eq!(std::fs::read_to_string(&installation).unwrap(), "installed binary");
        }
        let out = run_install("good");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(std::fs::read_to_string(&installation).unwrap(), "built binary");
        assert_eq!(std::fs::read_to_string(installation.with_extension("bak")).unwrap(), "installed binary");
        assert!(!installation.with_extension("new").exists());
    }

    #[test]
    #[ignore = "runs the generated service command with a fake gateway in Bash"]
    fn gateway_preview_uses_real_config_only_when_present_without_creating_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("gateway config.conf");
        let target = super::Target {
            server: "operator@127.0.0.1".into(),
            ssh_key: "key".into(),
            command: "model-gateway".into(),
            remote_state: None,
            ssh_options: vec![],
            endpoint: super::super::Endpoint::parse("http://127.0.0.1:18090/v1").unwrap(),
            keys: "./keys.json".into(),
            limits: "./gateway config.conf".into(),
            generation: 0,
        };
        let steps = target.steps();
        let unit = steps[3].commands[0].unit.as_ref().unwrap();
        let script = format!(
            r#"set -eu
claude() {{ :; }}
model-gateway() {{
    printf '%s\n' '[Service]'
    printf 'ExecStart=/fake/model-gateway'
    while [ "$#" -gt 0 ]; do
        if [ "$1" = --config ]; then
            [ -f "$2" ] || return 11
            printf ' --config "%s"' "$(realpath -ms -- "$2")"
            shift
        fi
        shift
    done
    printf '\n'
}}
{}
generate"#,
            unit.generate
        );
        let bash = std::env::var_os("MG_SETUP_TEST_BASH").unwrap_or_else(|| "bash".into());
        let preview = || {
            let out = std::process::Command::new(&bash)
                .args(["--noprofile", "--norc", "-c", &script])
                .current_dir(dir.path())
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap()
        };
        let missing = preview();
        assert!(!config.exists());
        assert!(missing.contains("ExecStart=/fake/model-gateway --config \""));
        assert!(missing.contains("/gateway config.conf\""));
        std::fs::write(&config, "# existing config\n").unwrap();
        assert_eq!(preview(), missing);
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "# existing config\n");
    }

    #[test]
    fn powershell_literals_double_all_single_quote_characters_in_paths_and_destinations() {
        let key = "C:\\SSH keys\\O'‘’‚‛key";
        let options =
            ["-T", "-o", "Port=2222", "-i", key, "-o", "ProxyJump=bastion", "--", "user@host"].map(str::to_string);
        let command = transfer("user@host", "user@host'‘’‚‛name", &options);
        assert_eq!(ps_word(key), "'C:\\SSH keys\\O''‘‘’’‚‚‛‛key'");
        assert!(command.contains("'-P' '2222' '-i' 'C:\\SSH keys\\O''‘‘’’‚‚‛‛key' '-o' 'ProxyJump=bastion'"));
        assert!(command.contains("'user@host''‘‘’’‚‚‛‛name:~/.local/bin/model-gateway.scp-new'"));
        assert!(command.contains("mv -fT -- ~/.local/bin/model-gateway.scp-new"));
        assert!(command.contains("--manifest-path gateway/Cargo.toml --target-dir gateway/target"));
        assert!(command.contains("gateway/target/x86_64-unknown-linux-musl/release/model-gateway"));
    }

    #[test]
    fn writes_and_sign_ins_require_confirmation_but_reads_do_not() {
        for id in [Install, Key, Service, CodexService, WebService, Claude, Codex, WebPassword] {
            assert!(id.requires_confirmation(), "{id:?}");
        }
        for id in [Requirements, Connection, Musl] {
            assert!(!id.requires_confirmation(), "{id:?}");
        }
    }

    #[test]
    fn the_three_prompts_open_in_a_terminal() {
        for id in [Claude, Codex, WebPassword] {
            assert!(id.interactive(), "{id:?}");
        }
        for id in [Requirements, Install, Musl, Key, Service, CodexService, Connection, WebService] {
            assert!(!id.interactive(), "{id:?}");
        }
        assert!(Musl.copy_only());
    }
}
