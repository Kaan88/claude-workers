//! The operator's config file, `operator.conf`, as the Settings page reads and writes it.
//!
//! The file is the command line's own (`model-gateway status`, `keys`, `block` ... read it, see
//! `ctl::read_operator_config` in the server's crate): one `name = value` a line, `#` for a
//! comment. The app manages seven of its names: `remote` (the server), the `ssh-option` that is
//! `IdentityFile=...` (the ssh key file), `remote-command`, `cloudflare-account`,
//! `cloudflare-zone`, `cloudflare-host` and `cloudflare-token-file`. Every other line (a comment,
//! `state-dir`, `keys`, another `ssh-option`, `cloudflare-api`, a blank line) is written back
//! exactly as it was and where it was. A managed value is changed in its own line; a value that
//! is new goes at the end; a value emptied takes its line out.
//!
//! The Cloudflare API token never goes into the file: it is written to `cf-token` beside it, a
//! file given to the current user's account alone (inherited permissions removed, full control
//! for the user's own SID, before the token is in it), and the file names it with
//! `cloudflare-token-file`. The app never reads a token back to show it.
//!
//! The same text is what the app builds its `Gateway` from ([`gateway_from_text`]), saved or not,
//! so "Test connection" tests exactly what Save would write.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use model_gateway::cloudflare::TOKEN_ENV;
use model_gateway::panel::Gateway;

/// The `ssh-option` value that names the key file starts with this (as ssh takes it, any case).
const IDENTITY: &str = "IdentityFile=";

/// The names the app writes.
const REMOTE: &str = "remote";
const REMOTE_COMMAND: &str = "remote-command";
const SSH_OPTION: &str = "ssh-option";
const ACCOUNT: &str = "cloudflare-account";
const ZONE: &str = "cloudflare-zone";
const HOST: &str = "cloudflare-host";
const TOKEN_FILE: &str = "cloudflare-token-file";

/// The token file's name, beside `operator.conf`.
pub const TOKEN_NAME: &str = "cf-token";

/// What the Settings page edits: the values as text, empty for "not set".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Values {
    /// `[user@]host` of the gateway's machine; empty: the gateway of this computer.
    pub server: String,
    pub key_file: String,
    pub remote_command: String,
    pub account: String,
    pub zone: String,
    pub host: String,
}

impl Values {
    /// Every value trimmed (a field's stray spaces are no part of a path or an id).
    pub fn trimmed(&self) -> Values {
        Values {
            server: self.server.trim().to_string(),
            key_file: self.key_file.trim().trim_matches('"').to_string(),
            remote_command: self.remote_command.trim().to_string(),
            account: self.account.trim().to_ascii_lowercase(),
            zone: self.zone.trim().to_ascii_lowercase(),
            host: self.host.trim().to_ascii_lowercase(),
        }
    }

    /// Cloudflare is set up at all: one of its values is given.
    pub fn cloudflare(&self) -> bool {
        !(self.account.is_empty() && self.zone.is_empty() && self.host.is_empty())
    }
}

/// The file as it was read, and what the app made of it.
#[derive(Debug, Clone)]
pub struct Conf {
    /// `operator.conf`.
    pub path: PathBuf,
    /// Whether it was there when read.
    pub exists: bool,
    /// Its lines as read, without their line ends.
    lines: Vec<String>,
    /// The file's lines end in CRLF.
    crlf: bool,
    pub values: Values,
    /// The file `cloudflare-token-file` names, if any.
    pub token_file: Option<PathBuf>,
    /// What the command line would refuse in the file, in its own words (the app still shows
    /// and keeps the lines).
    pub problem: Option<String>,
}

/// Splits a line into its name and value, as `ctl::read_operator_config` does; none for a blank
/// line, a comment or a line that is not `name = value`.
fn name_value(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (name, value) = line.split_once('=')?;
    Some((name.trim(), value.trim()))
}

/// The key file named by an `ssh-option` value, when it is `IdentityFile=...`.
fn identity(value: &str) -> Option<&str> {
    let head = value.get(..IDENTITY.len())?;
    head.eq_ignore_ascii_case(IDENTITY).then(|| value[IDENTITY.len()..].trim())
}

/// Where `operator.conf` is: `%APPDATA%\model-gateway\operator.conf` (on other systems the
/// command line's own place), from the environment given.
pub fn default_path(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    model_gateway::ctl::default_operator_config(env)
}

impl Conf {
    /// An empty file at `path` (nothing set yet).
    pub fn empty(path: PathBuf) -> Conf {
        Conf {
            path,
            exists: false,
            lines: Vec::new(),
            crlf: cfg!(windows),
            values: Values::default(),
            token_file: None,
            problem: None,
        }
    }

    /// Reads the file. A file that is not there is an empty one; one that cannot be read is an
    /// error, in words.
    pub fn load(path: &Path) -> Result<Conf, String> {
        match std::fs::metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Conf::empty(path.to_path_buf())),
            Err(_) => return Err(format!("{} cannot be read", path.display())),
            Ok(m) if !m.is_file() || m.len() > 64 * 1024 => {
                return Err(format!("{} is not a file of at most 64 KiB", path.display()))
            }
            Ok(_) => {}
        }
        let text =
            std::fs::read_to_string(path).map_err(|_| format!("{} cannot be read (is it UTF-8?)", path.display()))?;
        let mut conf = Conf::parse(path.to_path_buf(), &text);
        conf.problem = model_gateway::ctl::read_operator_config(path).err();
        Ok(conf)
    }

    /// The file's text taken apart. Of a name given twice the last counts, as on the command line.
    pub fn parse(path: PathBuf, text: &str) -> Conf {
        let mut conf = Conf::empty(path);
        conf.exists = true;
        conf.crlf = text.contains("\r\n");
        conf.lines = text.lines().map(|l| l.trim_end_matches('\r').to_string()).collect();
        let v = &mut conf.values;
        for line in &conf.lines {
            let Some((name, value)) = name_value(line) else { continue };
            match name {
                REMOTE => v.server = value.to_string(),
                REMOTE_COMMAND => v.remote_command = value.to_string(),
                ACCOUNT => v.account = value.to_string(),
                ZONE => v.zone = value.to_string(),
                HOST => v.host = value.to_string(),
                TOKEN_FILE => conf.token_file = (!value.is_empty()).then(|| PathBuf::from(value)),
                SSH_OPTION => {
                    if let Some(file) = identity(value) {
                        v.key_file = file.to_string();
                    }
                }
                _ => {}
            }
        }
        conf
    }

    /// The folder of the file: where the token file and the Access backups go.
    pub fn dir(&self) -> PathBuf {
        self.path.parent().map(Path::to_path_buf).unwrap_or_default()
    }

    /// Where a new token is written.
    pub fn token_path(&self) -> PathBuf {
        self.dir().join(TOKEN_NAME)
    }

    /// A token is saved: the file names a token file and it is there.
    pub fn token_saved(&self) -> bool {
        self.token_file.as_ref().is_some_and(|f| f.is_file())
    }

    /// The file's text with `values` in it and the token file `token_file` (none: the line goes),
    /// every other line as it was.
    pub fn render(&self, values: &Values, token_file: Option<&Path>) -> String {
        let v = values.trimmed();
        let token = token_file.map(|p| p.display().to_string()).unwrap_or_default();
        // Each managed name and its new value; written once, in the place of its first line.
        let mut wanted: Vec<(&str, String, bool)> = vec![
            (REMOTE, v.server.clone(), false),
            (SSH_OPTION, v.key_file.clone(), false),
            (REMOTE_COMMAND, v.remote_command.clone(), false),
            (ACCOUNT, v.account.clone(), false),
            (ZONE, v.zone.clone(), false),
            (HOST, v.host.clone(), false),
            (TOKEN_FILE, token, false),
        ];
        let line_of = |name: &str, value: &str| {
            if name == SSH_OPTION {
                format!("{SSH_OPTION} = {IDENTITY}{value}")
            } else {
                format!("{name} = {value}")
            }
        };
        let mut out: Vec<String> = Vec::new();
        for line in &self.lines {
            let managed = match name_value(line) {
                Some((SSH_OPTION, value)) if identity(value).is_some() => Some(SSH_OPTION),
                Some((name, _)) if name != SSH_OPTION => wanted.iter().find(|(n, _, _)| *n == name).map(|(n, _, _)| *n),
                _ => None,
            };
            let Some(name) = managed else {
                out.push(line.clone());
                continue;
            };
            if let Some(slot) = wanted.iter_mut().find(|(n, _, _)| *n == name) {
                if !slot.2 && !slot.1.is_empty() {
                    out.push(line_of(name, &slot.1));
                }
                slot.2 = true;
            }
        }
        let fresh: Vec<String> = wanted
            .iter()
            .filter(|(_, value, done)| !done && !value.is_empty())
            .map(|(n, v, _)| line_of(n, v))
            .collect();
        if !fresh.is_empty() {
            if out.is_empty() {
                out.push("# model-gateway's operator settings, read by the command line and the desktop app.".into());
            }
            out.extend(fresh);
        }
        let end = if self.crlf { "\r\n" } else { "\n" };
        let mut text = out.join(end);
        if !text.is_empty() {
            text.push_str(end);
        }
        text
    }

    /// The token file the file should name with `values`: none when Cloudflare is not set up at
    /// all (a token file alone would only make the command line say it is set up in part), else
    /// `new_token`'s file when a token is being saved, else the one it names now.
    pub fn token_file_for(&self, values: &Values, new_token: bool) -> Option<PathBuf> {
        if !values.trimmed().cloudflare() {
            None
        } else if new_token {
            Some(self.token_path())
        } else {
            self.token_file.clone()
        }
    }

    /// Writes `values` (and the token, when one is given) and reads the file back. What was done,
    /// in a sentence; an error says what was not.
    pub fn save(&self, values: &Values, new_token: Option<&str>) -> Result<(Conf, String), String> {
        let v = values.trimmed();
        check(&v)?;
        let new_token = new_token.map(str::trim).filter(|t| !t.is_empty());
        if let Some(token) = new_token {
            check_token(token)?;
        }
        let mut said = Vec::new();
        if let Some(token) = new_token {
            let path = self.token_path();
            model_gateway::keys::write_mine(&path, format!("{token}\n").as_bytes())
                .map_err(|e| format!("the token could not be written to {}: {e}", path.display()))?;
            said.push(format!("the token is in {TOKEN_NAME}, readable by your account alone"));
            #[cfg(windows)]
            if !model_gateway::keys::restrict_to_me(&path, false) {
                said.push("but its permissions could not be set (icacls failed), so it relies on its folder's".into());
            }
        }
        let token_file = self.token_file_for(&v, new_token.is_some());
        let text = self.render(&v, token_file.as_deref());
        model_gateway::keys::write_private(&self.path, text.as_bytes())
            .map_err(|e| format!("{} could not be written: {e}", self.path.display()))?;
        let conf = Conf::load(&self.path)?;
        let mut note = "Saved".to_string();
        if !said.is_empty() {
            note += &format!("; {}", said.join(", "));
        }
        note.push('.');
        Ok((conf, note))
    }
}

/// Values that would make a broken line or that the command line takes for something else.
pub fn check(v: &Values) -> Result<(), String> {
    let all = [
        ("Server", &v.server),
        ("SSH key file", &v.key_file),
        ("Remote command", &v.remote_command),
        ("Account id", &v.account),
        ("Zone id", &v.zone),
        ("Public hostname", &v.host),
    ];
    if let Some((what, _)) = all.iter().find(|(_, s)| s.chars().any(char::is_control)) {
        return Err(format!("{what} holds a line break or another control character"));
    }
    if !v.server.is_empty()
        && (v.server.starts_with('-') || !v.server.chars().all(|c| c.is_ascii_alphanumeric() || "._-@:[]%".contains(c)))
    {
        return Err("Server is [user@]host, like admin@gateway.lan".into());
    }
    if v.server.is_empty() && (!v.remote_command.is_empty() || !v.key_file.is_empty()) {
        return Err(
            "The SSH key file and the remote command go with a server; give the server too, or empty them".into()
        );
    }
    let hex = |s: &str| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit());
    if !v.zone.is_empty() && !hex(&v.zone) {
        return Err("Zone id is 32 hex digits (the zone's Overview page in Cloudflare shows it)".into());
    }
    if !v.account.is_empty() && !hex(&v.account) {
        return Err("Account id is 32 hex digits (the dashboard's URL and Overview show it)".into());
    }
    let label = |l: &str| {
        !l.is_empty()
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    if !v.host.is_empty() && (v.host.len() > 253 || !v.host.contains('.') || !v.host.split('.').all(label)) {
        return Err("Public hostname is the gateway's hostname at Cloudflare, like gateway.example.org".into());
    }
    if v.cloudflare() && (v.zone.is_empty() || v.host.is_empty()) {
        return Err("Cloudflare needs the zone id and the public hostname (the account id is for Access)".into());
    }
    Ok(())
}

/// What a Cloudflare token is made of, as the server's crate checks it.
pub fn check_token(token: &str) -> Result<(), String> {
    if !(20..=400).contains(&token.len()) || !token.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)) {
        return Err("That is not a Cloudflare API token (letters, digits, _ - . ; one line)".into());
    }
    Ok(())
}

/// The command line's arguments of a config text, as `ctl::read_operator_config` makes them of
/// the file, without the file. `skip_token_file`: leave out `cloudflare-token-file` (a token
/// typed but not saved yet is used instead).
fn args_of(text: &str, skip_token_file: bool) -> Vec<OsString> {
    let mut args = Vec::new();
    for line in text.lines() {
        let Some((name, value)) = name_value(line) else { continue };
        if value.is_empty() || ["no-color", "ascii", "no-mouse"].contains(&name) {
            continue;
        }
        if skip_token_file && name == TOKEN_FILE {
            continue;
        }
        args.push(OsString::from(format!("--{name}")));
        args.push(OsString::from(value));
    }
    args
}

pub(crate) fn operator_options(text: &str, skip_token_file: bool) -> Result<model_gateway::ctl::Opts, String> {
    model_gateway::ctl::parse_opts(args_of(text, skip_token_file))
}

/// The `Gateway` a config text names, as the command line would make it from that file in
/// `dir`: through ssh to the server, or this computer's. `typed_token`: a token typed but not
/// saved, used instead of the token file. The error says what is wrong with the settings.
pub fn gateway_from_text(text: &str, dir: &Path, typed_token: Option<&str>) -> Result<Gateway, String> {
    let token = typed_token.map(str::trim).filter(|t| !t.is_empty()).map(str::to_string);
    let opts = operator_options(text, token.is_some())?;
    let opts = model_gateway::ctl::Opts { operator_dir: Some(dir.to_path_buf()), ..opts };
    let env = move |name: &str| {
        if name == TOKEN_ENV {
            token.clone()
        } else {
            std::env::var(name).ok()
        }
    };
    Gateway::from_opts(&opts, &env)
}

/// The gateway of the saved file.
pub fn gateway_of(conf: &Conf) -> Result<Arc<Gateway>, String> {
    if let Some(problem) = &conf.problem {
        return Err(problem.clone());
    }
    let text = conf.render(&conf.values, conf.token_file.as_deref());
    gateway_from_text(&text, &conf.dir(), None).map(Arc::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL: &str = "remote = kaan@gateway.lan\n\
                        remote-command = /home/kaan/.cargo/bin/model-gateway\n\
                        ssh-option = IdentityFile=C:\\Users\\kaan\\.ssh\\id_ed25519\n\
                        cloudflare-zone = 0123456789abcdef0123456789abcdef\n\
                        cloudflare-host = gateway.example.org\n\
                        cloudflare-token-file = C:\\Users\\kaan\\AppData\\Roaming\\model-gateway\\cf-token\n";

    fn conf(text: &str) -> Conf {
        Conf::parse(PathBuf::from("C:/x/model-gateway/operator.conf"), text)
    }

    #[test]
    fn the_operators_file_is_read_with_its_key_file_from_the_ssh_option() {
        let c = conf(REAL);
        assert_eq!(c.values.server, "kaan@gateway.lan");
        assert_eq!(c.values.remote_command, "/home/kaan/.cargo/bin/model-gateway");
        assert_eq!(c.values.key_file, "C:\\Users\\kaan\\.ssh\\id_ed25519");
        assert_eq!(c.values.zone, "0123456789abcdef0123456789abcdef");
        assert_eq!(c.values.host, "gateway.example.org");
        assert_eq!(c.values.account, "");
        assert_eq!(
            c.token_file.as_deref(),
            Some(Path::new("C:\\Users\\kaan\\AppData\\Roaming\\model-gateway\\cf-token"))
        );
    }

    #[test]
    fn writing_the_same_values_back_gives_the_same_file() {
        let c = conf(REAL);
        assert_eq!(c.render(&c.values, c.token_file.as_deref()), REAL);
    }

    #[test]
    fn lines_the_app_does_not_manage_stay_where_they_were() {
        let text = "# mine\nstate-dir = D:\\state\nremote = a@b\nssh-option = Port=2222\n\nkeys = D:\\keys.json\n";
        let c = conf(text);
        let mut v = c.values.clone();
        v.server = "admin@gw".into();
        v.key_file = "C:\\k".into();
        let out = c.render(&v, None);
        assert_eq!(
            out,
            "# mine\nstate-dir = D:\\state\nremote = admin@gw\nssh-option = Port=2222\n\nkeys = D:\\keys.json\nssh-option = IdentityFile=C:\\k\n"
        );
    }

    #[test]
    fn an_emptied_value_takes_its_line_out_and_a_repeated_name_is_written_once() {
        let c = conf("remote = a@b\nremote = c@d\nremote-command = mg\nssh-option = identityfile=k\n");
        assert_eq!(c.values.server, "c@d");
        assert_eq!(c.values.key_file, "k");
        let v = Values { server: "e@f".into(), ..Values::default() };
        assert_eq!(c.render(&v, None), "remote = e@f\n");
    }

    #[test]
    fn a_new_file_gets_a_comment_and_the_values() {
        let c = Conf::empty(PathBuf::from("op.conf"));
        let v = Values {
            zone: "0123456789ABCDEF0123456789abcdef".into(),
            host: " Gateway.Example.org ".into(),
            ..Values::default()
        };
        let out = c.render(&v, Some(Path::new("C:\\t")));
        let end = if cfg!(windows) { "\r\n" } else { "\n" };
        let lines: Vec<&str> = out.split(end).collect();
        assert!(lines[0].starts_with('#'), "{out}");
        assert_eq!(lines[1], "cloudflare-zone = 0123456789abcdef0123456789abcdef");
        assert_eq!(lines[2], "cloudflare-host = gateway.example.org");
        assert_eq!(lines[3], "cloudflare-token-file = C:\\t");
    }

    #[test]
    fn crlf_files_keep_crlf() {
        let c = conf("remote = a@b\r\nkeys = k\r\n");
        let v = Values { server: "x@y".into(), ..Values::default() };
        assert_eq!(c.render(&v, None), "remote = x@y\r\nkeys = k\r\n");
    }

    #[test]
    fn the_token_file_goes_when_cloudflare_is_emptied() {
        let c = conf(REAL);
        let v = Values { server: "a@b".into(), ..Values::default() };
        assert_eq!(c.token_file_for(&v, false), None);
        assert_eq!(c.token_file_for(&c.values, false), c.token_file);
        assert_eq!(c.token_file_for(&c.values, true), Some(c.token_path()));
    }

    #[test]
    fn values_are_checked_before_anything_is_written() {
        let ok = conf(REAL).values;
        assert!(check(&ok.trimmed()).is_ok());
        for (bad, said) in [
            (Values { server: "-oProxyCommand=x".into(), ..ok.clone() }, "Server"),
            (Values { server: "a b".into(), ..ok.clone() }, "Server"),
            (Values { zone: "123".into(), ..ok.clone() }, "Zone id"),
            (Values { account: "xyz".into(), ..ok.clone() }, "Account id"),
            (Values { host: "nodot".into(), ..ok.clone() }, "Public hostname"),
            (Values { host: String::new(), ..ok.clone() }, "zone id and the public hostname"),
            (Values { key_file: "a\nb".into(), ..ok.clone() }, "line break"),
            (Values { server: String::new(), ..ok.clone() }, "go with a server"),
        ] {
            let e = check(&bad.trimmed()).unwrap_err();
            assert!(e.contains(said), "{e}");
        }
        assert!(check_token("short").is_err());
        assert!(check_token("has space in it 0123456789").is_err());
        assert!(check_token("test-token-AbCdEf0123456789_not-real-0000").is_ok());
    }

    #[test]
    fn the_arguments_are_the_command_lines() {
        let args = args_of(REAL, false);
        assert_eq!(args.len(), 12);
        assert_eq!(args[0], "--remote");
        assert_eq!(args[5], "IdentityFile=C:\\Users\\kaan\\.ssh\\id_ed25519");
        assert!(!args_of(REAL, true).iter().any(|a| a == "--cloudflare-token-file"));
    }

    #[test]
    fn saving_writes_the_file_and_a_private_token_and_keeps_other_lines() {
        let dir = std::env::temp_dir().join(format!("mg-desktop-conf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("operator.conf");
        std::fs::write(&path, "# keep me\nstate-dir = D:\\s\n").unwrap();
        let c = Conf::load(&path).unwrap();
        let v = Values {
            zone: "0123456789abcdef0123456789abcdef".into(),
            host: "gateway.example.org".into(),
            ..Values::default()
        };
        let (saved, note) = c.save(&v, Some("test-token-AbCdEf0123456789_not-real-0000")).unwrap();
        assert!(note.contains("Saved"), "{note}");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# keep me\nstate-dir = D:\\s\n"), "{text}");
        assert!(text.contains("cloudflare-token-file = "), "{text}");
        assert!(!text.contains("test-token"), "the token is never in the file: {text}");
        assert!(saved.token_saved());
        assert_eq!(saved.problem, None, "the command line reads it");
        let token = std::fs::read_to_string(dir.join(TOKEN_NAME)).unwrap();
        assert_eq!(token.trim(), "test-token-AbCdEf0123456789_not-real-0000");
        #[cfg(windows)]
        {
            // One entry, the user's own, and nothing inherited from the folder.
            let out = std::process::Command::new("icacls").arg(dir.join(TOKEN_NAME)).output().unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            let aces: Vec<&str> = text.lines().filter(|l| l.contains(":(")).collect();
            assert_eq!(aces.len(), 1, "{text}");
            assert!(!text.contains("(I)"), "{text}");
            let user = std::env::var("USERNAME").unwrap_or_default().to_lowercase();
            assert!(aces[0].to_lowercase().contains(&user), "{text}");
        }
        // A bad token writes nothing.
        assert!(saved.save(&v, Some("no")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
