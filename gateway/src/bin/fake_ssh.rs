//! fake-ssh: a stand-in for the OpenSSH client, for model-gateway's integration tests only.
//!
//! It takes the arguments `model-gateway --remote` gives ssh (`-T`, `-o <option>` pairs, `--`,
//! the host, then the far side's command line) and, instead of going anywhere, runs that command
//! on this machine with its own standard input and output, as sshd would on the far one. The
//! host is ignored. A command that cannot be started is answered as a shell answers it:
//! `command not found`, exit code 127.
//!
//! It refuses to run without `-o BatchMode=yes` before every other option, so a test fails when
//! the gateway would let ssh ask a question. What else it does is chosen with made-up options:
//!
//! - `-o FakeMode=denied`: says what ssh says when no key is accepted, exit code 255.
//! - `-o FakeMode=hostkey`: says what ssh says about an unknown host key, exit code 255.
//! - `-o FakeMode=banner`: prints a line of its own first, as a far side that greets does.
//! - `-o FakeDieAfter=<n>`: relays `n` lines of the far side's output, then ends the far side
//!   and itself, as a connection that drops.
//! - `-o FakeRecord=<file>`: appends its arguments to the file, one start per line, tabs between.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, ExitCode, Stdio};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut options: Vec<String> = Vec::new();
    let mut rest: Vec<String> = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-T" => {}
            "-o" => options.extend(it.next().cloned()),
            "--" => {
                rest = it.cloned().collect();
                break;
            }
            other => {
                eprintln!("fake-ssh: unexpected argument {other}");
                return ExitCode::from(2);
            }
        }
    }
    let option = |name: &str| options.iter().find_map(|o| o.strip_prefix(&format!("{name}=")));
    if options.first().map(String::as_str) != Some("BatchMode=yes") {
        eprintln!("fake-ssh: BatchMode=yes must be the first option");
        return ExitCode::from(2);
    }
    if let Some(file) = option("FakeRecord") {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(file) {
            let _ = writeln!(f, "{}", args.join("\t"));
        }
    }
    let Some((host, command)) = rest.split_first() else {
        eprintln!("fake-ssh: no host");
        return ExitCode::from(2);
    };
    match option("FakeMode") {
        Some("denied") => {
            eprintln!("{host}: Permission denied (publickey,password).");
            return ExitCode::from(255);
        }
        Some("hostkey") => {
            eprintln!("No ED25519 host key is known for {host} and you have requested strict checking.");
            eprintln!("Host key verification failed.");
            return ExitCode::from(255);
        }
        Some("banner") => println!("Welcome to the far side."),
        _ => {}
    }
    // sshd hands the words, joined by spaces, to the user's shell; these tests send only plain
    // words, which a shell would split at the same spaces.
    let words: Vec<&str> = command.iter().flat_map(|w| w.split_whitespace()).collect();
    let Some((program, program_args)) = words.split_first() else {
        eprintln!("fake-ssh: no command");
        return ExitCode::from(2);
    };
    let die_after: Option<usize> = option("FakeDieAfter").and_then(|n| n.parse().ok());
    let mut far = Command::new(program);
    far.args(program_args).stdin(Stdio::inherit()).stderr(Stdio::inherit());
    far.stdout(if die_after.is_some() { Stdio::piped() } else { Stdio::inherit() });
    let mut child = match far.spawn() {
        Ok(child) => child,
        Err(_) => {
            eprintln!("bash: line 1: {program}: command not found");
            return ExitCode::from(127);
        }
    };
    if let (Some(lines), Some(out)) = (die_after, child.stdout.take()) {
        let mut stdout = std::io::stdout();
        for line in BufReader::new(out).lines().map_while(Result::ok).take(lines) {
            let _ = writeln!(stdout, "{line}");
            let _ = stdout.flush();
        }
        let _ = child.kill();
        let _ = child.wait();
        eprintln!("client_loop: send disconnect: Broken pipe");
        return ExitCode::from(255);
    }
    match child.wait() {
        Ok(status) => ExitCode::from(status.code().and_then(|c| u8::try_from(c).ok()).unwrap_or(255)),
        Err(_) => ExitCode::from(255),
    }
}
