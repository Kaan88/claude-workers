use super::*;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex as StdMutex,
};

use claude_cli_compat::{composer, Parser};
type Screen = Arc<StdMutex<Parser>>;
pub(super) struct Input {
    screen: Screen,
    writer: Arc<StdMutex<Box<dyn Write + Send>>>,
    stopped: Arc<AtomicBool>,
}

impl Drop for Input {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
    }
}

impl Input {
    pub(super) fn start(
        mut reader: Box<dyn Read + Send>,
        writer: Box<dyn Write + Send>,
        size: PtySize,
    ) -> Result<Self, String> {
        let screen = Arc::new(StdMutex::new(Parser::new(size.rows, size.cols, 0)));
        let writer = Arc::new(StdMutex::new(writer));
        let output = screen.clone();
        #[cfg(windows)]
        let startup = writer.clone();
        std::thread::Builder::new()
            .name("claude-terminal".into())
            .spawn(move || {
                #[cfg(windows)]
                {
                    // PSEUDOCONSOLE_INHERIT_CURSOR needs an initial cursor report.
                    let mut query = [0; 4];
                    if reader.read_exact(&mut query).is_ok() {
                        if &query == b"\x1b[6n" {
                            let _ = startup.lock().unwrap().write_all(b"\x1b[1;1R");
                        } else {
                            output.lock().unwrap().process(&query);
                        }
                    }
                }
                let mut buf = [0; 8192];
                while let Ok(n) = reader.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    output.lock().unwrap().process(&buf[..n]);
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            screen,
            writer,
            stopped: Arc::default(),
        })
    }

    fn send(&self, text: String) -> tokio::sync::oneshot::Receiver<Result<(), String>> {
        let (screen, writer, stopped) = (
            self.screen.clone(),
            self.writer.clone(),
            self.stopped.clone(),
        );
        let (tx, rx) = tokio::sync::oneshot::channel();
        let write = move || {
            let mut writer = writer.lock().unwrap();
            let paste = claude_cli_compat::paste(&text)?;
            for (expected, bytes) in [("", paste.as_bytes()), (text.as_str(), &b"\r"[..])] {
                let start = std::time::Instant::now();
                loop {
                    if stopped.load(Ordering::Acquire) {
                        return Err("Job stopped".into());
                    }
                    if composer(screen.lock().unwrap().screen(), expected) {
                        break;
                    }
                    if start.elapsed() > Duration::from_secs(3) {
                        return Err(
                            "Could not verify Claude's input box; follow-up unconfirmed".into()
                        );
                    }
                    std::thread::sleep(Duration::from_millis(30));
                }
                if stopped.load(Ordering::Acquire) {
                    return Err("Job stopped".into());
                }
                writer
                    .write_all(bytes)
                    .and_then(|_| writer.flush())
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        };
        tokio::task::spawn_blocking(move || {
            let _ = tx.send(write());
        });
        rx
    }
}

#[derive(Default)]
pub(super) struct Queue {
    waiting: std::collections::VecDeque<(String, String)>,
    active: Option<(String, String)>,
    writing: Option<tokio::sync::oneshot::Receiver<Result<(), String>>>,
    ended: Option<std::time::Instant>,
}

impl Queue {
    pub(super) fn pending(&self) -> bool {
        self.active.is_some() || !self.waiting.is_empty()
    }

    pub(super) fn push(
        &mut self,
        s: &mut JobState,
        id: String,
        text: &str,
    ) -> Result<String, String> {
        let text = text.trim().replace("\r\n", "\n");
        if text.is_empty()
            || text.len() > 512
            || text.lines().count() > 6
            || text.chars().any(|c| c.is_control() && c != '\n')
        {
            return Err("CLI messages require plain text up to 512 bytes and 6 lines, without control characters".into());
        }
        if self.waiting.len() >= 8 {
            return Err("Claude CLI message queue is full".into());
        }
        self.waiting
            .push_back((id.clone(), format!("Worker follow-up {id}: {text}")));
        s.messages.get_or_insert_default().push(JobMessage {
            id,
            delivered: false,
            withdrawn: None,
            unconfirmed: None,
        });
        Ok("queued".into())
    }

    pub(super) fn tick(
        &mut self,
        input: &Input,
        started: bool,
        done: bool,
    ) -> Result<bool, String> {
        if done {
            self.ended = Some(std::time::Instant::now());
        }
        if let Some(rx) = self.writing.as_mut() {
            use tokio::sync::oneshot::error::TryRecvError;
            match rx.try_recv() {
                Ok(result) => {
                    self.writing = None;
                    result?;
                }
                Err(TryRecvError::Closed) => return Err("Claude terminal writer stopped".into()),
                Err(TryRecvError::Empty) => {}
            }
        }
        if self.active.is_none() && self.writing.is_none() && started {
            if let Some((id, text)) = self.waiting.pop_front() {
                self.writing = Some(input.send(text.clone()));
                self.active = Some((id, text));
            }
        }
        if let Some(end) = self.ended {
            if !self.pending() && self.writing.is_none() {
                return Ok(true);
            }
            if end.elapsed() > Duration::from_secs(10) {
                return Err("Claude CLI follow-up was not confirmed".into());
            }
        }
        Ok(false)
    }

    pub(super) fn completed_before_delivery(&self) -> bool {
        self.ended.is_some() && self.pending()
    }

    pub(super) fn expected(&self) -> Option<&str> {
        self.active.as_ref().map(|(_, text)| text.as_str())
    }

    pub(super) fn receipt(&mut self) -> Option<String> {
        self.ended = None;
        self.active.take().map(|a| a.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_current_composer_and_matching_echo_even_in_fullscreen() {
        let mut parser = Parser::new(40, 120, 0);
        let draw = |text: &str, tail: &str| {
            format!(
            "\x1b[2J\x1b[H────────────\r\n>\u{a0}{text}\r\n────────────\r\n  ⏵⏵ auto mode on{tail}\x1b[2;3H"
        )
        };
        parser.process(b"\x1b[?1049h");
        parser.process(draw("", "").as_bytes());
        assert!(!composer(parser.screen(), ""));
        parser.process(b"\x1b[?2004h");
        assert!(composer(parser.screen(), ""));
        parser.process(draw("Worker follow-up abc: test", "").as_bytes());
        assert!(!composer(parser.screen(), ""));
        assert!(!composer(parser.screen(), "Worker follow-up xyz: test"));
        assert!(composer(parser.screen(), "Worker follow-up abc: test"));
        parser.process(draw("Worker follow-up abc: test", "\r\nApprove?").as_bytes());
        assert!(!composer(parser.screen(), "Worker follow-up abc: test"));
        parser.process(b"\x1b[2J\x1b[HTrust this folder?");
        assert!(!composer(parser.screen(), ""));
    }
}
