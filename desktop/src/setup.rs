//! Gateway installation instructions and their selectable command blocks.

mod activity;
mod check;
mod clipboard;
mod commands;
mod paint;
mod pipes;
mod run;
mod unit;

pub use activity::TextId;
pub use check::Probe;
pub(crate) use clipboard::clear_if_matches;
pub use commands::CommandId;
pub use run::{Outcome, Request, RunEvent, Task};

use activity::Runs;

use std::net::{IpAddr, Ipv6Addr};
use std::sync::Arc;

use mdshared_ui::gfx::{Line, Rect, Wrap};
use mdshared_ui::{platform, seltext};
use model_gateway::panel::Gateway;
use model_gateway::remote::Remote;

use crate::app::{sentence, App};
use crate::conf;
use crate::settings::TestState;
use crate::ui::Level;
use crate::work::{Job, Reply};

const KEYS_PATH: &str = "~/.config/model-gateway/keys.json";
const LIMITS_PATH: &str = "~/.config/model-gateway/gateway.conf";
const SERVICE: &str = "~/.config/systemd/user/model-gateway.service";
const PORT: u16 = 18090;
pub(crate) const SSH_RUN_HINT: &str = "Set the server in Settings to run this here";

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
    remote_state: Option<String>,
    ssh_options: Vec<String>,
    endpoint: Endpoint,
    keys: String,
    limits: String,
    generation: u64,
}

impl Target {
    fn ssh_configured(&self) -> bool {
        !self.server.is_empty() && !self.ssh_key.is_empty()
    }
}

#[derive(Default)]
pub struct SetupPage {
    target: Option<Target>,
    pub(crate) revision: u64,
    results: [Option<TestState>; 4],
    recheck: [bool; 4],
    runs: Runs,
    commands: Vec<TextBlock>,
    pub(crate) selected: Option<TextId>,
    pub(crate) confirm_scroll: f32,
    pub(crate) confirm_max_scroll: f32,
    pub(crate) confirm_view: Rect,
    pub(crate) selecting: bool,
}

pub(crate) struct TextBlock {
    pub text: seltext::SelectableText,
    pub rect: Rect,
    pub lines: Vec<Line>,
}

impl TextBlock {
    fn new(text: &str) -> Self {
        let mut model = seltext::SelectableText::new().with_wrap(Wrap::Anywhere);
        model.set_text(text);
        Self { text: model, rect: Rect::default(), lines: Vec::new() }
    }
}

impl SetupPage {
    pub(crate) fn text_block(&mut self, id: TextId) -> Option<&mut TextBlock> {
        match id {
            TextId::Command(index) => self.commands.get_mut(index),
            TextId::Output(id) => self.runs.panes.get_mut(&id).map(|pane| &mut pane.output),
        }
    }

    fn update(&mut self, target: Target) {
        if self.target.as_ref() != Some(&target) {
            self.target = Some(target);
            self.revision += 1;
            self.results.fill(None);
            self.recheck.fill(false);
            self.commands.clear();
            self.selected = None;
            self.selecting = false;
        }
    }

    pub(crate) fn complete(
        &mut self,
        revision: u64,
        check: Check,
        result: Result<Reply, model_gateway::panel::Error>,
    ) -> bool {
        if revision != self.revision {
            return false;
        }
        self.results[check as usize] = Some(match result {
            Ok(Reply::Setup(message)) => TestState::Passed(message),
            Ok(_) => TestState::Failed("The setup check returned an unexpected answer.".into()),
            Err(e) => TestState::Failed(sentence(&e.message)),
        });
        std::mem::take(&mut self.recheck[check as usize])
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
        let remote = self.setup_remote().ok();
        Target {
            server: values.server,
            ssh_key: values.key_file,
            command: values.remote_command,
            remote_state: remote.as_ref().and_then(|remote| remote.state_dir.clone()),
            ssh_options: remote.and_then(|remote| remote.ssh_args().ok()).unwrap_or_default(),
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
        let remote = self.setup_remote()?;
        if check == Check::Connection {
            return Ok((Gateway::remote(remote), Probe::Connection));
        }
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

    fn setup_remote(&self) -> Result<Remote, String> {
        let values = self.settings.values().trimmed();
        conf::check(&conf::Values {
            server: values.server.clone(),
            key_file: values.key_file.clone(),
            remote_command: values.remote_command.clone(),
            ..conf::Values::default()
        })?;
        let text = self.conf.render(&values, None);
        conf::operator_options(&text, true)?.remote_target()?.ok_or_else(|| SSH_RUN_HINT.into())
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(endpoint: Endpoint) -> Target {
        Target {
            server: "operator@gateway.lan".into(),
            ssh_key: "C:\\SSH keys\\gateway".into(),
            command: "/opt/bin/model-gateway".into(),
            remote_state: Some("~/gateway-state".into()),
            ssh_options: vec![],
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
        assert!(steps[1].commands[0].text.contains("cp -p ~/.local/bin/model-gateway ~/.local/bin/model-gateway.bak"));
        assert!(steps[1].commands[1].text.contains("'operator@gateway.lan:~/.local/bin/model-gateway.scp-new'"));
        assert!(steps[2].commands[0].text.contains("--keys '/srv/gateway config/keys.json'"));
        let unit = steps[3].commands[0].unit.as_ref().unwrap();
        assert_eq!(unit.config.as_deref(), Some("/srv/gateway config/gateway.conf"));
        assert!(unit.generate.contains("cfg='/srv/gateway config/gateway.conf'"));
        assert!(steps[3].commands[0].unit.as_ref().unwrap().generate.contains("lan='192.168.1.3'"));
        assert!(unit.generate.contains("--port 18100"));
        assert!(steps[4].commands[0].text.contains("--state-dir ~/gateway-state"));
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
