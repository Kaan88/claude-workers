mod auth;
mod catalog;
mod cli;
mod config;
mod install;
mod job;
mod mcp;
mod opencode_mcp;
mod runner;
mod service;
mod state;

use config::{mtime_ms, Config, MIN_MS, SLOT_BEAT_MS};
use job::{finish_job, JobCancel};
use mcp::{handle_message, ServerState};
use serde_json::{json, Value};
use state::now_ms;
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{self, AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::{mpsc, Mutex, Notify},
};

// Setup has no access to a leftover bridge's stdin. Listen for a process-specific
// Windows event so it can request the same orderly shutdown as an MCP disconnect.
async fn installer_shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let (Ok(mut term), Ok(mut hup)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::hangup()),
        ) {
            tokio::select! {
                _ = term.recv() => return,
                _ = hup.recv() => return,
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::{
            Foundation::WAIT_OBJECT_0,
            System::Threading::{CreateEventW, WaitForSingleObject},
        };
        let name: Vec<u16> = format!("Local\\ClaudeWorkersShutdown-{}\0", std::process::id())
            .encode_utf16()
            .collect();
        // SAFETY: name is NUL terminated. The handle is owned until the wait ends.
        let raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, name.as_ptr()) };
        if !raw.is_null() {
            let event = unsafe { OwnedHandle::from_raw_handle(raw) };
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if unsafe { WaitForSingleObject(event.as_raw_handle(), 0) } == WAIT_OBJECT_0 {
                    return;
                }
            }
        }
    }
    std::future::pending().await
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(sub) = args.first().map(String::as_str) {
        match sub {
            "--claude-cli-reader" => {
                println!("{}", claude_cli_compat::MARKER);
                return;
            }
            "supervise" => {
                let launch = args.get(1).map(String::as_str).unwrap_or("");
                let env_port = args.get(2).and_then(|s| s.parse::<u16>().ok());
                let env_token = args.get(3).map(String::as_str);
                if let Err(e) =
                    service::supervisor::run_supervisor(launch, env_port, env_token).await
                {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
                std::process::exit(0);
            }
            "auth" => {
                let code = auth::run_auth_cli(&args[1..]).await;
                std::process::exit(code);
            }
            "cli" => {
                let code = cli::run_cli(&args[1..]).await;
                std::process::exit(code);
            }
            "install" => {
                let code = install::run_install(&args[1..]);
                std::process::exit(code);
            }
            "uninstall" => {
                let code = install::run_uninstall(&args[1..]);
                std::process::exit(code);
            }
            "--version" | "-V" | "version" => {
                println!("workers-bridge {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "--help" | "-h" | "help" => {
                println!(
                    "workers-bridge {} — MCP stdio server and CLI for Claude Workers\n\n\
                     Run without arguments to serve MCP over stdio.\n\n\
                     Subcommands:\n  \
                       cli        Manage workers (list, add, remove, default, test)\n  \
                       auth       Manage worker profile sign-ins (list, login, logout, status, key, prune)\n  \
                       install    Register workers-bridge in Claude Code and Claude Desktop\n  \
                       uninstall  Remove the workers registration from Claude Code and Claude Desktop\n  \
                       --opencode-mcp [default-alias]  Serve namespaced, configured workers\n  \
                       --version  Print the bridge version",
                    env!("CARGO_PKG_VERSION")
                );
                std::process::exit(0);
            }
            _ => {}
        }
    }

    let mut cfg = Config::from_env();
    if args.first().is_some_and(|arg| arg == "--opencode-mcp") {
        cfg.enable_opencode_mcp(args.get(1).cloned());
    }
    let mut watch_paths = vec![cfg.workers_file.clone(), cfg.legacy_workers_file.clone()];
    watch_paths.extend(cfg.host_configs());
    let keep_days = cfg.keep_days;
    let shutdown_ms = cfg.shutdown_ms;
    let state = Arc::new(Mutex::new(ServerState::new(cfg)));
    let shutdown_notify = Arc::new(Notify::new());

    let (tx, mut rx) = mpsc::unbounded_channel::<String>();

    // Single stdout writer task so JSON-RPC frames never interleave.
    let writer_shutdown = shutdown_notify.clone();
    tokio::spawn(async move {
        let mut stdout = io::stdout();
        while let Some(mut line) = rx.recv().await {
            line.push('\n');
            if stdout.write_all(line.as_bytes()).await.is_err() || stdout.flush().await.is_err() {
                writer_shutdown.notify_one();
                break;
            }
        }
    });

    // Instance and held-slot heartbeat every SLOT_BEAT_MS (5s).
    {
        let st = state.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(SLOT_BEAT_MS));
            interval.tick().await;
            loop {
                interval.tick().await;
                let guard = st.lock().await;
                guard.store.beat_instance();
                guard.store.beat_held_slots();
            }
        });
    }

    // Startup lost-job sweep and file prune after 5s.
    {
        let st = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let guard = st.lock().await;
            let now = now_ms();
            guard.store.sweep_lost();
            guard.store.prune_files(keep_days, now);
            guard.store.prune_codex_temps(keep_days, now);
        });
    }

    // Minute timer: lost-job sweep and stale message-relay cleanup.
    {
        let st = state.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(MIN_MS));
            interval.tick().await;
            loop {
                interval.tick().await;
                let guard = st.lock().await;
                guard.store.sweep_lost();
                guard.store.prune_message_requests(now_ms());
            }
        });
    }

    // Watch configuration changes only. Usage readings never change tool descriptions.
    {
        let st = state.clone();
        let tx_watch = tx.clone();
        tokio::spawn(async move {
            let mut mtimes: Vec<_> = watch_paths.iter().map(|p| mtime_ms(p)).collect();
            let mut interval = tokio::time::interval(Duration::from_secs(3));
            interval.tick().await;
            loop {
                interval.tick().await;
                let mut changed = false;
                for (i, p) in watch_paths.iter().enumerate() {
                    let cur = mtime_ms(p);
                    if cur != mtimes[i] {
                        mtimes[i] = cur;
                        changed = true;
                    }
                }
                if changed {
                    let ready = st.lock().await.client_ready;
                    if ready {
                        let _ = tx_watch.send(
                            json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" })
                                .to_string(),
                        );
                    }
                }
            }
        });
    }

    // Stdin reader task.
    let reader_shutdown = shutdown_notify.clone();
    let reader_state = state.clone();
    let reader_tx = tx.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(io::stdin()).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let msg: Value = match workers_core::json_compat::parse_node_json_value(trimmed)
                    {
                        Ok(v) => v,
                        Err(e) => {
                            eprintln!("bad message: {e}");
                            let _ = reader_tx.send(json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}).to_string());
                            continue;
                        }
                    };
                    let st = reader_state.clone();
                    let out = reader_tx.clone();
                    tokio::spawn(async move {
                        handle_message(msg, st, out).await;
                    });
                }
                Ok(None) | Err(_) => {
                    reader_shutdown.notify_one();
                    break;
                }
            }
        }
    });

    // Wait for stdin EOF, stdout error, or Ctrl+C / termination signal.
    tokio::select! {
        _ = shutdown_notify.notified() => {}
        _ = tokio::signal::ctrl_c() => {}
        _ = installer_shutdown() => {}
    }

    // Graceful shutdown: cancel own queued & running jobs within SHUTDOWN_MS.
    let waiters: Vec<(String, Arc<Notify>)> = {
        let mut guard = state.lock().await;
        let ids: Vec<String> = guard.jobs.keys().cloned().collect();
        let mut notifies = Vec::new();
        for id in ids {
            let status = guard
                .jobs
                .get(&id)
                .map(|j| j.state.status.clone())
                .unwrap_or_default();
            if status == "queued" {
                if let Some(j) = guard.jobs.get_mut(&id) {
                    j.cancelled = true;
                    if let Some(ref tx) = j.cancel_tx {
                        let _ = tx.send(JobCancel::Shutdown);
                    }
                }
                finish_job(
                    &mut guard,
                    &id,
                    "cancelled",
                    "its Claude session closed before it started".into(),
                    false,
                );
            } else if status == "running" {
                if let Some(j) = guard.jobs.get_mut(&id) {
                    j.cancelled = true;
                    if let Some(ref tx) = j.cancel_tx {
                        let _ = tx.send(JobCancel::Shutdown);
                    }
                    notifies.push((id.clone(), j.done_notify.clone()));
                }
            }
        }
        notifies
    };
    if !waiters.is_empty() {
        let _ = tokio::time::timeout(Duration::from_millis(shutdown_ms), async {
            for (id, n) in waiters {
                loop {
                    let notified = n.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    let still_running = {
                        let guard = state.lock().await;
                        guard.jobs.get(&id).is_some_and(|j| j.state.is_pending())
                    };
                    if !still_running {
                        break;
                    }
                    notified.await;
                }
            }
        })
        .await;
    }

    // Explicitly flush any pending quota writes within a bounded shutdown window so readings
    // captured right before exit (or briefly blocked by lock contention) are not lost.
    let quota_writer = { state.lock().await.quota_writer.clone() };
    // Cover one full five-second quota lock wait plus atomic replacement.
    let quota_flush_budget = Duration::from_secs(6);
    quota_writer.flush_bounded(quota_flush_budget).await;

    {
        let guard = state.lock().await;
        guard.store.cleanup_on_exit();
    }
    std::process::exit(0);
}
