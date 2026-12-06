//! The public-access switch, shown to the owner as "Tunnel on/off".
//!
//! A request is public when its peer is one of the `--trusted-proxy` addresses: the tunnel or
//! reverse proxy through which the outside world reaches the gateway (see `auth::is_trusted`).
//! Everything else is direct: the LAN and the gateway's own machine. With the switch off every
//! public request is refused at the door, before its path, its key or its body are looked at;
//! direct requests are not touched. Without a trusted proxy nothing is public and the switch has
//! no effect.
//!
//! The switch only closes the gateway's own door. The tunnel, the proxy and whatever else they
//! serve are not the gateway's to stop and are never touched.
//!
//! Its state is kept in `<state-dir>/public.json` (written atomically, mode 600 on Unix) so that
//! it survives a restart. No file means on: nothing changes for a gateway that never used the
//! switch. A file that cannot be read or understood means off: when it is not known whether the
//! owner closed the door, it stays closed.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

use serde_json::{json, Value};

/// The file in the state directory.
pub const FILE: &str = "public.json";

/// What a public request is told while the switch is off: nothing about the gateway.
pub const OFF_MESSAGE: &str = "public access is switched off";

/// What the status says when no trusted proxy is configured.
pub const NOT_CONFIGURED: &str = "no trusted proxy configured, nothing is public";

/// The file is there and cannot be read, or is not the gateway's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unreadable;

/// The switch as the file says it: on when there is no file, an error when the file cannot be
/// read or is not the gateway's.
pub fn read(path: &Path) -> Result<bool, Unreadable> {
    let text = match crate::keys::read_private(path, "the public-access file", 4096) {
        Ok(Some(text)) => text,
        Ok(None) => return Ok(true),
        Err(_) => return Err(Unreadable),
    };
    let v: Value = serde_json::from_str(&text).map_err(|_| Unreadable)?;
    match (v.get("version").and_then(Value::as_u64), v.get("public").and_then(Value::as_bool)) {
        (Some(1), Some(on)) => Ok(on),
        _ => Err(Unreadable),
    }
}

/// Writes the switch (atomically; mode 600 on Unix).
pub fn write(path: &Path, on: bool) -> std::io::Result<()> {
    crate::keys::write_private(path, format!("{}\n", json!({"version": 1, "public": on})).as_bytes())
}

/// The switch of a running gateway.
#[derive(Debug)]
pub struct Switch {
    on: AtomicBool,
    /// Public requests refused since the switch was last changed (or the gateway started).
    refused: AtomicU64,
    /// Where the state is kept; none: nowhere (tests).
    path: Option<PathBuf>,
    /// Held while the switch is set, so that the file and the switch are changed as one.
    change: Mutex<()>,
}

impl Switch {
    /// A switch that is not kept in a file.
    pub fn unsaved(on: bool) -> Switch {
        Switch { on: AtomicBool::new(on), refused: AtomicU64::new(0), path: None, change: Mutex::new(()) }
    }

    /// The switch as the state directory holds it. True with it: the file was there and could
    /// not be read, so the switch is off (the caller says so in the log).
    pub fn open(state_dir: &Path) -> (Switch, bool) {
        let path = state_dir.join(FILE);
        let (on, broken) = match read(&path) {
            Ok(on) => (on, false),
            Err(Unreadable) => (false, true),
        };
        let switch =
            Switch { on: AtomicBool::new(on), refused: AtomicU64::new(0), path: Some(path), change: Mutex::new(()) };
        (switch, broken)
    }

    pub fn is_on(&self) -> bool {
        self.on.load(Ordering::SeqCst)
    }

    pub fn refused(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }

    /// One more public request refused.
    pub fn count_refusal(&self) {
        self.refused.fetch_add(1, Ordering::Relaxed);
    }

    /// Sets the switch: the file first, so that a switch that could not be kept is not made
    /// (it would come back after a restart). The count of refusals starts anew when it changes.
    /// One setting at a time: of an on and an off at the same moment, the one that wrote the
    /// file last is also the one the running gateway has, so the file never says on while the
    /// door is shut, or off while it is open.
    pub fn set(&self, on: bool) -> Result<(), String> {
        let _one = self.change.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(path) = &self.path {
            write(path, on).map_err(|_| "the public-access file cannot be written".to_string())?;
        }
        if self.on.swap(on, Ordering::SeqCst) != on {
            self.refused.store(0, Ordering::Relaxed);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_on_and_an_off_at_once_leave_the_file_and_the_switch_the_same() {
        let dir = std::env::temp_dir().join(format!("gateway-public-race-{}", crate::secret::random_hex(6).unwrap()));
        let (switch, _) = Switch::open(&dir);
        for round in 0..40 {
            std::thread::scope(|scope| {
                scope.spawn(|| switch.set(true).unwrap());
                scope.spawn(|| switch.set(false).unwrap());
                scope.spawn(|| switch.set(round % 2 == 0).unwrap());
            });
            assert_eq!(read(&dir.join(FILE)), Ok(switch.is_on()), "round {round}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_switch_is_kept_and_fails_safe() {
        let dir = std::env::temp_dir().join(format!("gateway-public-{}", crate::secret::random_hex(6).unwrap()));
        let path = dir.join(FILE);
        // No file: on, and nothing is written by looking.
        assert_eq!(read(&path), Ok(true));
        let (switch, broken) = Switch::open(&dir);
        assert!(switch.is_on() && !broken && !path.exists());
        // Off is kept, and a gateway started later reads it.
        switch.count_refusal();
        switch.set(false).unwrap();
        assert!(!switch.is_on());
        assert_eq!(switch.refused(), 0, "the count starts anew with the switch");
        switch.count_refusal();
        switch.count_refusal();
        switch.set(false).unwrap();
        assert_eq!(switch.refused(), 2, "setting it to what it is changes nothing");
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), r#"{"public":false,"version":1}"#);
        let (again, broken) = Switch::open(&dir);
        assert!(!again.is_on() && !broken);
        again.set(true).unwrap();
        assert_eq!(read(&path), Ok(true));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // A file that is not the gateway's, in any way: off, and said.
        for bad in [
            "",
            "{",
            "[]",
            "true",
            r#"{"public": true}"#,
            r#"{"version": 2, "public": true}"#,
            r#"{"version": 1, "public": "yes"}"#,
            r#"{"version": 1}"#,
        ] {
            std::fs::write(&path, bad).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            }
            assert_eq!(read(&path), Err(Unreadable), "{bad}");
            let (switch, broken) = Switch::open(&dir);
            assert!(!switch.is_on() && broken, "{bad}");
        }
        // Too large to be the gateway's.
        std::fs::write(&path, " ".repeat(5000)).unwrap();
        assert_eq!(read(&path), Err(Unreadable));
        // Switching it writes a good file again.
        let (switch, _) = Switch::open(&dir);
        switch.set(true).unwrap();
        assert!(Switch::open(&dir).0.is_on());
        // A switch without a file is only in memory.
        let loose = Switch::unsaved(true);
        loose.set(false).unwrap();
        assert!(!loose.is_on());
        let _ = std::fs::remove_dir_all(dir);
    }
}
