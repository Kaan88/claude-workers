//! `model-gateway web`: the operator's panel in a browser, on the LAN.
//!
//! It is a process of its own, run as the operator (on the gateway's machine, as a systemd user
//! service beside the gateway), not a part of the serving gateway: the gateway never holds the
//! Cloudflare token and never serves the panel. Everything it does goes through the panel's core
//! (`panel`), as the desktop app's will.
//!
//! What keeps it to the operator:
//! - it listens on one address that is named (`--listen`), loopback or private, never every
//!   address unless `--listen-any` says so, and it answers only requests whose `Host` is that
//!   address (or a name given with `--allow-host`), which stops a DNS name made to point at it;
//! - any request that carries a header Cloudflare adds (`cf-connecting-ip`, `cf-ray`, ...) is
//!   refused: the panel is never to be reached through the tunnel;
//! - a password and sessions (see `auth`);
//! - a request that changes something is a `POST` of JSON with the header
//!   `x-panel-request: 1` and an `Origin` that is the panel's own, from a session cookie that is
//!   `SameSite=Strict`: another site's page can neither send it nor read the answer;
//! - every answer has a content security policy that allows only the panel's own files (no
//!   inline script), may not be framed, and is not stored; bodies are capped.
//!
//! The page is static HTML, CSS and plain JavaScript, built into the program (`assets`), with no
//! build step. It polls the JSON API (`api`) every few seconds.

pub mod api;
pub mod auth;

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::ctl::Opts;
use crate::panel::Gateway;

/// The default port, one above the gateway's.
pub const PORT: u16 = 18091;
/// How long a session lives without use, and in all, unless the options say otherwise.
pub const IDLE: Duration = Duration::from_secs(30 * 60);
pub const MOST: Duration = Duration::from_secs(12 * 3600);

/// What a running panel holds.
pub struct Web {
    pub gateway: Arc<Gateway>,
    pub password: PathBuf,
    pub sessions: auth::Sessions,
    pub guesses: auth::Guesses,
    /// At most this many passwords are hashed at once (each takes 19 MiB for a moment).
    pub hashing: tokio::sync::Semaphore,
    /// The `Host` values the panel answers, lower-case, each with its port.
    pub hosts: Vec<String>,
    /// Listening on every address: any address of this machine, written as an address, with
    /// the panel's port.
    pub any_address: bool,
    pub port: u16,
    pub session_most: Duration,
}

/// `model-gateway web [password | systemd-unit]`.
pub fn run(o: &Opts) -> Result<String, String> {
    let words: Vec<&str> = o.words.iter().map(String::as_str).collect();
    match words.as_slice() {
        [] => serve(o),
        ["password"] => password(o),
        ["systemd-unit"] => unit(o),
        _ => Err("web takes: --listen <address:port> [options], password, or systemd-unit <options>".into()),
    }
}

/// The address to listen on, checked: loopback or private, not every address unless
/// `--listen-any` says so.
pub fn listen_address(o: &Opts) -> Result<SocketAddr, String> {
    let text = o.listen.as_deref().ok_or(
        "give --listen <address:port>: the address of this machine on the LAN, for example --listen \
         192.168.1.3:18091 (or 127.0.0.1:18091 for this machine only)",
    )?;
    let addr: SocketAddr =
        text.parse().map_err(|_| "--listen takes an address and a port, like 192.168.1.3:18091 or [fd00::3]:18091")?;
    let ip = addr.ip();
    if ip.is_unspecified() && !o.listen_any {
        return Err(format!(
            "--listen {addr} would listen on every address of this machine, the tunnel's side included; name the \
             LAN address (like 192.168.1.3:{PORT}), or add --listen-any if that is really meant"
        ));
    }
    if !ip.is_unspecified() && crate::config::address_kind(ip) == crate::config::AddressKind::Public && !o.listen_any {
        return Err(format!(
            "{ip} is not a loopback or private address: the panel is for the LAN. Name a LAN address, or add \
             --listen-any if that is really meant"
        ));
    }
    Ok(addr)
}

/// The `Host` values a panel bound to `addr` answers.
fn hosts(addr: SocketAddr, allowed: &[String]) -> Vec<String> {
    let port = addr.port();
    let mut out = vec![match addr.ip() {
        IpAddr::V4(v4) => format!("{v4}:{port}"),
        IpAddr::V6(v6) => format!("[{v6}]:{port}"),
    }];
    if addr.ip().is_loopback() {
        out.push(format!("localhost:{port}"));
    }
    for name in allowed {
        let name = name.to_ascii_lowercase();
        out.push(if name.contains(':') && !name.ends_with(']') { name } else { format!("{name}:{port}") });
    }
    out
}

fn duration(secs: Option<u64>, default: Duration) -> Duration {
    secs.map(Duration::from_secs).unwrap_or(default)
}

fn serve(o: &Opts) -> Result<String, String> {
    let addr = listen_address(o)?;
    if let Some(bad) = o.allow_hosts.iter().find(|h| {
        h.is_empty() || h.len() > 253 || !h.bytes().all(|b| b.is_ascii_alphanumeric() || b"-.:[]".contains(&b))
    }) {
        return Err(format!(
            "--allow-host takes a host name, like gateway.lan, not `{}`",
            crate::cloudflare::clean(bad, 60)
        ));
    }
    let password = auth::password_path(o.operator_dir.as_deref())?;
    if auth::Password::load(&password)?.is_none() {
        return Err(format!(
            "no password is set for the web panel ({} does not exist): set one first with `model-gateway web password`",
            password.display()
        ));
    }
    let env = |name: &str| std::env::var(name).ok();
    let gateway = Gateway::from_opts(o, &env)?;
    if let Some(host) = gateway.location().remote {
        crate::log::line(format_args!("web: connecting to {host} through ssh ..."));
        gateway.connect().map_err(|e| e.message)?;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|_| "cannot start the async runtime".to_string())?;
    runtime.block_on(async move {
        let listener =
            tokio::net::TcpListener::bind(addr).await.map_err(|e| format!("cannot listen on {addr}: {e}"))?;
        let bound = listener.local_addr().map_err(|_| "cannot read the address listened on".to_string())?;
        let web = Arc::new(Web {
            gateway: Arc::new(gateway),
            password,
            sessions: auth::Sessions::new(duration(o.session_idle, IDLE), duration(o.session_most, MOST)),
            guesses: auth::Guesses::default(),
            hashing: tokio::sync::Semaphore::new(2),
            hosts: hosts(bound, &o.allow_hosts),
            any_address: bound.ip().is_unspecified(),
            port: bound.port(),
            session_most: duration(o.session_most, MOST),
        });
        let location = web.gateway.location();
        let gateway = match &location.remote {
            Some(host) => format!("the gateway on {host} (through ssh)"),
            None => format!("this machine's gateway ({})", location.state_dir.unwrap_or_default()),
        };
        crate::log::line(format_args!("web panel listening on http://{bound}/ for {gateway}"));
        crate::log::line(format_args!(
            "web: plain http, for the LAN only; it refuses every request that comes through Cloudflare"
        ));
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let handler = {
            let web = web.clone();
            move |peer: SocketAddr, req| {
                let web = web.clone();
                async move { api::handle(web, peer, req).await }
            }
        };
        // At most 64 connections, 6 from one address (what a browser opens to one host), each
        // with 5 s for its headers.
        let serving = crate::http::Serving { header_timeout: Duration::from_secs(5), exact_address: true };
        let serving = tokio::spawn(crate::http::serve_with(listener, stopped, |_| (64, 6), serving, handler));
        crate::server::wait_for_signal().await;
        crate::log::line(format_args!("web: stopping"));
        let _ = stop.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(3), serving).await;
        web.gateway.close();
        Ok(String::new())
    })
}

/// Reads a line from the terminal without showing it (Unix: `stty -echo` around it).
fn read_hidden(prompt: &str) -> Result<String, String> {
    use std::io::Write;
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    #[cfg(unix)]
    let hidden = std::process::Command::new("stty")
        .arg("-echo")
        .stdin(std::process::Stdio::inherit())
        .status()
        .is_ok_and(|s| s.success());
    let mut line = String::new();
    let read = std::io::stdin().read_line(&mut line);
    #[cfg(unix)]
    if hidden {
        let _ = std::process::Command::new("stty").arg("echo").stdin(std::process::Stdio::inherit()).status();
        eprintln!();
    }
    read.map_err(|_| "the password cannot be read".to_string())?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

/// `model-gateway web password`: sets the panel's password, read from the terminal (twice, not
/// shown where the terminal allows it) or as one line from standard input; never from the
/// command line.
fn password(o: &Opts) -> Result<String, String> {
    use std::io::IsTerminal;
    let path = auth::password_path(o.operator_dir.as_deref())?;
    let password = if std::io::stdin().is_terminal() {
        if cfg!(not(unix)) {
            eprintln!("(this terminal shows the password as it is typed; to avoid that, pipe it in)");
        }
        let first = read_hidden("New password for the web panel: ")?;
        auth::check_new(&first)?;
        let second = read_hidden("The same again: ")?;
        if first != second {
            return Err("the two passwords are not the same; nothing was changed".into());
        }
        first
    } else {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).map_err(|_| "the password cannot be read".to_string())?;
        line.trim_end_matches(['\r', '\n']).to_string()
    };
    let hashed = auth::Password::new(&password)?;
    hashed.save(&path)?;
    Ok(format!(
        "The web panel's password is set. Only its hash is kept, in {}.\nA running panel takes it at the next login; \
         restart the panel to end the sessions that are open.\n",
        path.display()
    ))
}

/// `model-gateway web systemd-unit <options>`: a systemd user unit that runs the panel with them.
fn unit(o: &Opts) -> Result<String, String> {
    listen_address(o)?;
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| std::path::absolute(p).ok())
        .ok_or("cannot find the path of this program")?;
    let exe = exe.to_str().ok_or("the path of model-gateway is not valid text")?;
    let path = auth::password_path(o.operator_dir.as_deref())?;
    if !path.exists() {
        eprintln!(
            "model-gateway: no password is set yet; set one with `model-gateway web password` before starting it"
        );
    }
    let mut exec = vec![crate::unit::quote(exe)?, "web".to_string()];
    let mut it = o.given.iter();
    while let Some(arg) = it.next() {
        if arg == "systemd-unit" {
            continue;
        }
        exec.push(crate::unit::quote(arg)?);
        if matches!(arg.as_str(), "--state-dir" | "--keys" | "--config" | "--cloudflare-token-file" | "--ssh-program") {
            let value = it.next().ok_or("an option has no value")?;
            let absolute = std::path::absolute(value).map_err(|_| "a path cannot be made absolute".to_string())?;
            exec.push(crate::unit::quote(absolute.to_str().ok_or("a path is not valid text")?)?);
        }
    }
    Ok(format!(
        "\
# model-gateway's web panel as a systemd user service, beside model-gateway.service. To install:
#   model-gateway web password                       # once
#   model-gateway web systemd-unit <options> > ~/.config/systemd/user/model-gateway-web.service
#   systemctl --user daemon-reload && systemctl --user enable --now model-gateway-web
# It is plain http for the LAN: never put it behind the tunnel (it refuses such requests).
[Unit]
Description=model-gateway: the operator's web panel
After=network-online.target model-gateway.service

[Service]
Type=exec
ExecStart={}
Restart=on-failure
RestartSec=5
NoNewPrivileges=yes

[Install]
WantedBy=default.target
",
        exec.join(" ")
    ))
}
