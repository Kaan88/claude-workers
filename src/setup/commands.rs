//! The setup cards' commands and their execution policy.

use std::net::{IpAddr, Ipv6Addr};

use super::{shell_path, shell_word, Check, Target, SERVICE};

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
}

impl Block {
    fn new(id: CommandId, text: impl Into<String>) -> Self {
        Self { id, text: text.into() }
    }
}

pub(super) struct Step {
    pub title: &'static str,
    pub explanation: &'static str,
    pub commands: Vec<Block>,
    pub check: Option<Check>,
}

const INSTALL: &str = r#"set -e
export PATH="$HOME/.cargo/bin:$PATH"
export GIT_TERMINAL_PROMPT=0
mkdir -p ~/src ~/.local/bin
if [ -e ~/src/model-gateway ]; then
    git -C ~/src/model-gateway pull --ff-only
else
    git clone https://github.com/Kaan88/model-gateway ~/src/model-gateway
fi
cd ~/src/model-gateway
cargo build --release --locked -p model-gateway
if [ -e ~/.local/bin/model-gateway ]; then
    cp -p ~/.local/bin/model-gateway ~/.local/bin/model-gateway.bak
fi
install -m 755 target/release/model-gateway ~/.local/bin/model-gateway"#;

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
        // This copy-only alternative is pasted into a PowerShell on the Windows PC.
        let ps_word = |text: &str| format!("'{}'", text.replace('\'', "''"));
        let destination = ps_word(&format!("{destination}:~/.local/bin/model-gateway"));
        let identity = if self.ssh_key.is_empty() { String::new() } else { format!("-i {} ", ps_word(&self.ssh_key)) };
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
        let service_dirs = self
            .limits
            .rsplit_once('/')
            .map_or(String::new(), |(dir, _)| format!(" {}", shell_path(if dir.is_empty() { "/" } else { dir })));
        let service = |codex: bool| {
            let extra = if codex { " \\\n    --codex \"$codex\" --codex-model gpt-6.2-sol" } else { "" };
            let codex_path = if codex { "\ncodex=$(command -v codex)" } else { "" };
            let start = if codex { "restart" } else { "enable --now" };
            let linger = if codex { "" } else { "\nloginctl enable-linger \"$USER\"" };
            format!(
                "set -e\nexport PATH=\"$HOME/.local/bin:$PATH\"\n{lan}\nclaude=$(command -v claude){codex_path}\n\
                 mkdir -p -- ~/.config/systemd/user{service_dirs}\n\
                 unit=$(mktemp {SERVICE}.XXXXXX)\ntrap 'rm -f -- \"$unit\"' EXIT\n\
                 {bin} systemd-unit --limits-in {limits} \\\n    --host \"$lan\" --port {} --keys {keys} \\\n    --claude \"$claude\"{extra} \\\n    > \"$unit\"\nmv -f -- \"$unit\" {SERVICE}\n\
                 systemctl --user daemon-reload\nsystemctl --user {start} model-gateway{linger}",
                self.endpoint.port,
            )
        };
        [
            Step {
                title: "Prepare the server",
                explanation: "Check the Linux architecture and Claude CLI path. Sign in to Claude in a terminal. Codex is optional.",
                commands: vec![
                    Block::new(Id::Requirements, "uname -sm && PATH=\"$HOME/.local/bin:$PATH\" command -v claude"),
                    Block::new(Id::Claude, "env PATH=\"$HOME/.local/bin:$PATH\" claude"),
                    Block::new(Id::Codex, "env PATH=\"$HOME/.local/bin:$PATH\" codex login"),
                ],
                check: None,
            },
            Step {
                title: "Build and install the binary",
                explanation: "Build on the Linux server using Git and Rust. Set Remote command in Settings to ~/.local/bin/model-gateway to use this build.",
                commands: vec![
                    Block::new(Id::Install, INSTALL),
                    Block::new(Id::Musl, format!(
                        "# PowerShell, from the repository checkout\nrustup target add x86_64-unknown-linux-musl\n$env:CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER = 'rust-lld'\ncargo build --release --locked -p model-gateway --target x86_64-unknown-linux-musl\nif ($LASTEXITCODE -eq 0) {{\n    scp {identity}-- target/x86_64-unknown-linux-musl/release/model-gateway {destination}\n}}"
                    )),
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
                commands: vec![Block::new(Id::Service, service(false)), Block::new(Id::CodexService, service(true))],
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
                    Block::new(Id::WebService, format!(
                        "set -e\n{lan}\ncase \"$lan\" in *:*) lan=\"[$lan]\" ;; esac\n\
                         mkdir -p ~/.config/systemd/user\n\
                         unit=$(mktemp ~/.config/systemd/user/model-gateway-web.service.XXXXXX)\ntrap 'rm -f -- \"$unit\"' EXIT\n\
                         {bin} web systemd-unit --listen \"$lan:18091\" > \"$unit\"\n\
                         mv -f -- \"$unit\" ~/.config/systemd/user/model-gateway-web.service\n\
                         systemctl --user daemon-reload\nsystemctl --user enable --now model-gateway-web"
                    )),
                ],
                check: None,
            },
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::CommandId::*;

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
