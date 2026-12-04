//! Gateway installation instructions and their selectable command blocks.

mod check;
pub use check::Probe;

use std::net::{IpAddr, Ipv6Addr};
use std::sync::Arc;

use mdshared_ui::controls::button::Kind;
use mdshared_ui::gfx::{Face, Line, Painter, Rect, Wrap};
use mdshared_ui::{platform, seltext};
use model_gateway::panel::Gateway;

use crate::app::{sentence, Act, App, Page};
use crate::conf;
use crate::settings::TestState;
use crate::ui::{self, Level, Ui};
use crate::work::{Job, Reply};

const KEYS_PATH: &str = "~/.config/model-gateway/keys.json";
const LIMITS_PATH: &str = "~/.config/model-gateway/gateway.conf";
const SERVICE: &str = "~/.config/systemd/user/model-gateway.service";
const PORT: u16 = 18090;
const CODE_SIZE: f32 = 12.5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    host: String,
    port: u16,
}

impl Endpoint {
    pub fn parse(url: &str) -> Result<Self, String> {
        let invalid = || "Enter an HTTP inference URL like http://192.168.1.3:18090/v1.".to_string();
        let authority = url.strip_prefix("http://").and_then(|s| s.strip_suffix("/v1")).ok_or_else(invalid)?;
        let (host, port) = if let Some(ipv6) = authority.strip_prefix('[') {
            let (host, suffix) = ipv6.split_once(']').ok_or_else(invalid)?;
            host.parse::<Ipv6Addr>().map_err(|_| invalid())?;
            if suffix.is_empty() {
                (host, None)
            } else {
                (host, Some(suffix.strip_prefix(':').ok_or_else(invalid)?))
            }
        } else {
            let (host, port) = authority.split_once(':').map_or((authority, None), |(h, p)| (h, Some(p)));
            if !valid_host(host) {
                return Err(invalid());
            }
            (host, port)
        };
        let port = port.map_or(Ok(PORT), |p| p.parse::<u16>().ok().filter(|&p| p != 0).ok_or_else(invalid))?;
        Ok(Self { host: host.into(), port })
    }

    fn authority(&self) -> String {
        let Self { host, port } = self;
        if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        }
    }
}

fn valid_host(host: &str) -> bool {
    !host.is_empty() && !host.starts_with('-') && host.bytes().all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
}

fn shell_word(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Keep a leading home-directory expansion outside quotes.
fn shell_path(path: &str) -> String {
    if model_gateway::remote::plain_word(path) {
        path.to_string()
    } else if let Some(rest) = path.strip_prefix("~/") {
        format!("~/{}", shell_word(rest))
    } else {
        shell_word(path)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Check {
    Binary,
    Keys,
    Service,
    Connection,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
    server: String,
    ssh_key: String,
    command: String,
    endpoint: Endpoint,
    keys: String,
    limits: String,
    generation: u64,
}

struct Step {
    title: &'static str,
    explanation: &'static str,
    commands: Vec<String>,
    check: Option<Check>,
}

impl Target {
    fn steps(&self) -> [Step; 6] {
        let server = if self.server.is_empty() { "user@gateway.lan" } else { &self.server };
        let scp_host = if let Some((user, host)) = server.rsplit_once('@') {
            if host.parse::<Ipv6Addr>().is_ok() {
                format!("{user}@[{host}]")
            } else {
                server.to_string()
            }
        } else if server.parse::<Ipv6Addr>().is_ok() {
            format!("[{server}]")
        } else {
            server.to_string()
        };
        let binary = if self.command.contains('/') {
            self.command.clone()
        } else {
            format!("~/.local/bin/{}", if self.command.is_empty() { "model-gateway" } else { &self.command })
        };
        let dir = binary.rsplit_once('/').map_or("~/.local/bin", |(dir, _)| if dir.is_empty() { "/" } else { dir });
        let bin = shell_path(&binary);
        let keys = shell_path(&self.keys);
        let limits = shell_path(&self.limits);
        let dest = shell_word(&format!("{scp_host}:{binary}"));
        let lan = if self.endpoint.host.parse::<IpAddr>().is_ok() {
            self.endpoint.host.clone()
        } else {
            "GATEWAY_LAN_IP".into()
        };
        let key = if self.ssh_key.is_empty() { String::new() } else { format!("-i {} ", shell_word(&self.ssh_key)) };
        let unit = format!(
            "{bin} systemd-unit --limits-in {limits} \\\n    --host {lan} --port {} --keys {keys} \\\n    --claude ~/.local/bin/claude",
            self.endpoint.port
        );
        let web_listen = Endpoint { host: lan, port: 18091 }.authority();
        let mut service_dirs = vec!["~/.config/systemd/user".to_string()];
        if let Some((dir, _)) = self.limits.rsplit_once('/') {
            service_dirs.push(shell_path(if dir.is_empty() { "/" } else { dir }));
        }
        let service_dirs = service_dirs.join(" ");
        [
            Step {
                title: "Prepare the server",
                explanation: "Sign in as the Linux x86_64 user who will run the gateway. Confirm the Claude CLI path and sign in to Claude. Codex is optional.",
                commands: vec!["uname -sm\ncommand -v claude\nclaude".into(), "codex login".into()],
                check: None,
            },
            Step {
                title: "Build and install the binary",
                explanation: "Create the destination on the server. From a checkout of the gateway source, choose the native Linux build or the static musl build and copy it over.",
                commands: vec![
                    format!("mkdir -p -- {}", shell_path(dir)),
                    format!("cargo build --release -p model-gateway && \\\n    scp -- target/release/model-gateway {dest}"),
                    format!("rustup target add x86_64-unknown-linux-musl\nCARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \\\n    cargo build --release -p model-gateway --target x86_64-unknown-linux-musl && \\\n    scp -- target/x86_64-unknown-linux-musl/release/model-gateway {dest}"),
                ],
                check: Some(Check::Binary),
            },
            Step {
                title: "Create a named key",
                explanation: "Run on the server. Save the opencode key when it appears. The gateway only prints the secret once.",
                commands: vec![format!("{bin} keys new opencode --local --keys {keys}")],
                check: Some(Check::Keys),
            },
            Step {
                title: "Enable the gateway service",
                explanation: "Run on the server. Replace GATEWAY_LAN_IP if shown, and use the Claude CLI path from step 1. The second block regenerates the unit with Codex.",
                commands: vec![
                    format!("mkdir -p -- {service_dirs} && \\\n{unit} \\\n    > {SERVICE} && \\\nsystemctl --user daemon-reload && systemctl --user enable --now model-gateway && \\\nloginctl enable-linger \"$USER\""),
                    format!("{unit} \\\n    --codex \"$(command -v codex)\" --codex-model gpt-6.2-sol \\\n    > {SERVICE} && \\\nsystemctl --user daemon-reload && systemctl --user restart model-gateway"),
                ],
                check: Some(Check::Service),
            },
            Step {
                title: "Connect this app",
                explanation: "Enter Server and SSH key file in Settings. Set Remote command to the installed path if the binary is outside the SSH PATH, then run Test SSH and save.",
                commands: vec![format!("ssh {key}-- {}", shell_word(server))],
                check: Some(Check::Connection),
            },
            Step {
                title: "Optional web panel and public access",
                explanation: "Run on the server to enable the web panel. For a Cloudflare tunnel, configure the zone and hostname in Settings and manage public access on Access.",
                commands: vec![format!(
                    "{bin} web password && \\\n{bin} web systemd-unit --listen {web_listen} \\\n    > ~/.config/systemd/user/model-gateway-web.service && \\\nsystemctl --user daemon-reload && systemctl --user enable --now model-gateway-web"
                )],
                check: None,
            },
        ]
    }
}

#[derive(Default)]
pub struct SetupPage {
    target: Option<Target>,
    pub(crate) revision: u64,
    results: [Option<TestState>; 4],
    pub(crate) commands: Vec<CommandBlock>,
    pub(crate) selected: Option<usize>,
    pub(crate) selecting: bool,
}

pub(crate) struct CommandBlock {
    pub text: seltext::SelectableText,
    pub rect: Rect,
    pub lines: Vec<Line>,
}

impl SetupPage {
    fn update(&mut self, target: Target) {
        if self.target.as_ref() != Some(&target) {
            self.target = Some(target);
            self.revision += 1;
            self.results.fill(None);
            self.commands.clear();
            self.selected = None;
            self.selecting = false;
        }
    }

    pub(crate) fn complete(&mut self, revision: u64, check: Check, result: Result<Reply, model_gateway::panel::Error>) {
        if revision == self.revision {
            self.results[check as usize] = Some(match result {
                Ok(Reply::Setup(message)) => TestState::Passed(message),
                Ok(_) => TestState::Failed("The setup check returned an unexpected answer.".into()),
                Err(e) => TestState::Failed(sentence(&e.message)),
            });
        }
    }
}

impl App {
    fn setup_target(&self) -> Target {
        let values = self.settings.values().trimmed();
        let endpoint = Endpoint::parse(&self.settings.inference_url()).unwrap_or_else(|_| {
            let ssh_host = values.server.rsplit('@').next().unwrap_or("").trim_matches(['[', ']']);
            let observed = (values.server == self.conf.values.server).then(|| self.running()).flatten();
            let host = if valid_host(ssh_host) || ssh_host.parse::<IpAddr>().is_ok() {
                ssh_host.to_string()
            } else {
                "gateway.lan".into()
            };
            let port = observed.and_then(|g| u16::try_from(g.config.port).ok()).filter(|&p| p != 0).unwrap_or(PORT);
            Endpoint { host, port }
        });
        let matching_server = !values.server.is_empty() && values.server == self.conf.values.server;
        let keys = matching_server.then(|| self.running()?.keys.file.clone()).flatten();
        let limits = matching_server.then(|| self.limits.data.as_ref()?.config_file.clone()).flatten();
        Target {
            server: values.server,
            ssh_key: values.key_file,
            command: values.remote_command,
            endpoint,
            keys: keys.unwrap_or_else(|| KEYS_PATH.into()),
            limits: limits.unwrap_or_else(|| LIMITS_PATH.into()),
            generation: self.gen,
        }
    }

    pub(crate) fn check_setup(&mut self, check: Check) {
        let target = self.setup_target();
        self.setup.update(target.clone());
        if self.setup.results[check as usize] == Some(TestState::Running) {
            return;
        }
        let probe = self.setup_probe(check, &target);
        match probe {
            Ok((gateway, probe)) => {
                self.setup.results[check as usize] = Some(TestState::Running);
                self.send_setup(check, Job::Setup(probe), Arc::new(gateway));
            }
            Err(error) => self.setup.results[check as usize] = Some(TestState::Failed(sentence(&error))),
        }
    }

    fn setup_probe(&self, check: Check, target: &Target) -> Result<(Gateway, Probe), String> {
        if check == Check::Connection {
            return Ok((self.settings_gateway()?, Probe::Connection));
        }
        let values = self.settings.values();
        let text = self.conf.render(&values, None);
        let remote =
            conf::operator_options(&text, true)?.remote_target()?.ok_or("Enter the server in Settings first.")?;
        let gateway = Gateway::remote(remote.clone());
        let probe = match check {
            Check::Binary => Probe::Binary(remote),
            Check::Keys => Probe::Keys(remote, target.keys.clone()),
            Check::Service => {
                if !self.settings.inference_url().is_empty() {
                    Endpoint::parse(&self.settings.inference_url())?;
                }
                Probe::Service(remote, target.endpoint.clone())
            }
            Check::Connection => unreachable!(),
        };
        Ok((gateway, probe))
    }

    pub(crate) fn copy_setup_text(&mut self, index: usize) {
        if let Some(block) = self.setup.commands.get(index) {
            let copied = platform::set_clipboard_text(block.text.text());
            self.setup_copy_notice(copied);
        }
    }

    pub(crate) fn setup_copy_notice(&mut self, copied: bool) {
        if copied {
            self.toast("Command copied.", Level::Good);
        } else {
            self.toast("Could not copy the command.", Level::Bad);
        }
    }

    pub(crate) fn paint_setup(&mut self, ui: &mut Ui, p: &mut Painter, area: Rect, focused: bool) -> f32 {
        let target = self.setup_target();
        self.setup.update(target.clone());
        let pal = self.pal;
        let Rect { x, y, w, .. } = area;
        let mut top = ui::page_head(p, &pal, x, y, w, Page::Setup.label(), "Install Model Gateway on a Linux server");
        let settings_w = mdshared_ui::controls::button::width(p, "Open Settings", Kind::Secondary);
        ui.button(p, area.right() - settings_w, y + 2.0, "Open Settings", Kind::Secondary, Some(Act::GoSettings));
        let mut index = 0;
        for (i, step) in target.steps().into_iter().enumerate() {
            let left = x + 16.0;
            let inner_w = w - 32.0;
            let cmd_w = inner_w - 86.0;
            let mut bottom = top + 38.0 + p.paragraph_height(Face::Ui, 13.0, inner_w, step.explanation) + 10.0;
            let starts = index;
            for command in step.commands {
                if self.setup.commands.len() <= index {
                    let mut text = seltext::SelectableText::new().with_wrap(Wrap::Anywhere);
                    text.set_text(&command);
                    self.setup.commands.push(CommandBlock { text, rect: Rect::default(), lines: Vec::new() });
                }
                let block = &mut self.setup.commands[index];
                let h = p.paragraph_height_wrapped(Face::Mono, CODE_SIZE, cmd_w, block.text.text(), Wrap::Anywhere);
                block.rect = Rect::new(left + 10.0, bottom + 7.0, cmd_w, h);
                bottom += (h + 14.0).max(32.0) + 6.0;
                index += 1;
            }
            let result = step.check.and_then(|check| self.setup.results[check as usize].as_ref());
            let status = match result {
                Some(TestState::Running) => Some(("Checking…".to_string(), Level::Plain)),
                Some(TestState::Passed(message)) => Some((format!("Passed · {message}"), Level::Good)),
                Some(TestState::Failed(message)) => Some((format!("Failed · {message}"), Level::Bad)),
                _ => None,
            };
            let status_h =
                status.as_ref().map_or(0.0, |(text, _)| p.paragraph_height(Face::Ui, 13.0, inner_w, text) + 8.0);
            ui::card(p, &pal, Rect::new(x, top, w, bottom - top + status_h + 8.0));
            p.text(
                Face::Semibold,
                14.5,
                left,
                top + 22.0,
                &format!("{}. {}", i + 1, step.title),
                pal.text,
                inner_w - 85.0,
            );
            if let Some(check) = step.check {
                let check_w = Ui::small_button_w(p, "Check");
                ui.small_button(
                    p,
                    area.right() - 16.0 - check_w,
                    top + 22.0,
                    "Check",
                    Kind::Secondary,
                    (result != Some(&TestState::Running)).then_some(Act::SetupCheck(check)),
                );
            }
            ui::para(p, left, top + 38.0, inner_w, step.explanation, 13.0, pal.muted);
            for idx in starts..index {
                let block = &mut self.setup.commands[idx];
                let code = Rect::new(left, block.rect.y - 7.0, inner_w, (block.rect.h + 14.0).max(32.0));
                p.frame(code, 5.0, pal.page, pal.line);
                if ui::intersect(block.rect, ui.clip).is_some() {
                    block.lines = seltext::lines(p, &pal, block.rect.w, Face::Mono, CODE_SIZE, &block.text);
                    if self.setup.selected == Some(idx) {
                        block.text.set_lines(&block.lines);
                    }
                    seltext::draw(
                        p,
                        &pal,
                        block.rect,
                        Face::Mono,
                        CODE_SIZE,
                        &block.text,
                        focused && self.setup.selected == Some(idx),
                    );
                    ui.hit(Rect::new(block.rect.x, block.rect.y, block.rect.w, block.rect.h), Act::SetupCommand(idx));
                }
                let copy_w = Ui::small_button_w(p, "Copy");
                ui.small_button(
                    p,
                    code.right() - copy_w - 3.0,
                    code.y + 16.0,
                    "Copy",
                    Kind::Subtle,
                    Some(Act::CopySetup(idx)),
                );
            }
            if let Some((text, level)) = status {
                ui::para(p, left, bottom, inner_w, &text, 13.0, ui::ink(&pal, level));
            }
            top = bottom + status_h + 30.0;
        }
        top
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(endpoint: Endpoint) -> Target {
        Target {
            server: "operator@gateway.lan".into(),
            ssh_key: "C:\\SSH keys\\gateway".into(),
            command: "/opt/bin/model-gateway".into(),
            endpoint,
            keys: "/srv/gateway config/keys.json".into(),
            limits: "/srv/gateway config/gateway.conf".into(),
            generation: 0,
        }
    }

    #[test]
    fn the_inference_url_only_accepts_a_plain_gateway_endpoint() {
        assert_eq!(Endpoint::parse("http://gateway.lan/v1").unwrap().port, 18090);
        let ipv6 = Endpoint::parse("http://[fd00::1]:18100/v1").unwrap();
        assert_eq!(ipv6.authority(), "[fd00::1]:18100");
        for url in [
            "http://operator:secret@gateway.lan:18100/v1",
            "http://gateway.lan:0/v1",
            "http://gateway.lan:18100/health",
            "http://gateway.lan:18100/v1?token=secret",
        ] {
            assert!(Endpoint::parse(url).is_err(), "{url}");
        }
    }

    #[test]
    fn installation_commands_use_the_target_and_quote_paths() {
        let steps = target(Endpoint::parse("http://192.168.1.3:18100/v1").unwrap()).steps();
        assert!(steps[1].commands[1].contains("'operator@gateway.lan:/opt/bin/model-gateway'"));
        assert!(steps[2].commands[0].contains("--keys '/srv/gateway config/keys.json'"));
        assert!(steps[3].commands[0].contains("--limits-in '/srv/gateway config/gateway.conf'"));
        assert!(steps[3].commands[0].contains("--host 192.168.1.3 --port 18100"));
        assert!(steps[4].commands[0].contains("-i 'C:\\SSH keys\\gateway'"));
    }

    #[test]
    fn a_check_from_a_previous_target_cannot_complete_on_the_new_one() {
        let mut setup = SetupPage::default();
        let mut first = target(Endpoint::parse("http://192.168.1.3:18100/v1").unwrap());
        setup.update(first.clone());
        let revision = setup.revision;
        first.endpoint.port = 18101;
        setup.update(first);
        setup.complete(revision, Check::Service, Ok(Reply::Setup("Passed".into())));
        assert_eq!(setup.results[Check::Service as usize], None);
    }
}
