use super::{private_create, SaveIssue, StagedFile, FILE_SEQUENCE};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const WAIT: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_millis(40);

#[derive(Deserialize, Serialize)]
struct Owner {
    pid: u32,
    birth: Option<String>,
    created: u64,
    writer: String,
    token: String,
}

impl Owner {
    fn current(writer: &str) -> Self {
        let pid = std::process::id();
        let seq = FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        Self {
            pid,
            birth: process_birth(pid).ok().flatten(),
            created: 0,
            writer: writer.into(),
            token: format!("{pid}-{}-{seq}", since_epoch(SystemTime::now()).as_nanos()),
        }
    }

    fn gone(&self) -> bool {
        match process_birth(self.pid) {
            Ok(None) => true,
            Ok(Some(actual)) => self.birth.as_ref().is_some_and(|expected| !same_birth(&actual, expected)),
            Err(_) => false,
        }
    }
}

#[derive(PartialEq, Eq)]
struct Snapshot {
    raw: Vec<u8>,
    modified: SystemTime,
}

impl Snapshot {
    fn read(path: &Path) -> io::Result<Option<Self>> {
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut raw = Vec::new();
        file.read_to_end(&mut raw)?;
        Ok(Some(Self { raw, modified: file.metadata()?.modified()? }))
    }

    fn owner(&self) -> Option<Owner> {
        let owner: Owner = serde_json::from_slice(&self.raw).ok()?;
        (owner.pid > 0 && owner.pid <= i32::MAX as u32 && owner.created <= 9_007_199_254_740_991 &&
            owner.birth.as_ref().is_none_or(|birth| !birth.is_empty()) &&
            !owner.writer.is_empty() && !owner.token.is_empty()).then_some(owner)
    }

    fn stale(&self, now: SystemTime) -> bool {
        match self.owner() {
            Some(owner) => since_epoch(now).as_millis().saturating_sub(owner.created.into()) >= 60_000 || owner.gone(),
            None => now.duration_since(self.modified).unwrap_or_default() >= Duration::from_secs(3),
        }
    }
}

fn since_epoch(time: SystemTime) -> Duration {
    time.duration_since(UNIX_EPOCH).unwrap_or_default()
}

fn suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

fn busy(lock: &Path) -> Result<SaveIssue, SaveIssue> {
    Ok(match Snapshot::read(lock).map_err(SaveIssue::Io)?.and_then(|held| held.owner()) {
        Some(owner) => SaveIssue::WorkerBusy { writer: owner.writer, pid: owner.pid },
        None => SaveIssue::Busy,
    })
}

// The Node writer uses the same numbered claims to serialize changes to the public
// lock. Publish a complete record in one step. A dead claim stays at its original
// number so a late contender cannot skip a successor's active claim.
struct MutationGuard(PathBuf);

impl MutationGuard {
    fn acquire(lock: &Path, owner: &Owner, until: Instant) -> Result<Self, SaveIssue> {
        let bytes = serde_json::to_vec(owner).expect("serializable lock owner");
        let staged = StagedFile::new(lock, "claim", &bytes).map_err(SaveIssue::Io)?;
        let mut generation = 0;
        loop {
            let path = suffix(lock, &format!(".guard-{generation}"));
            match fs::hard_link(staged.0.as_ref().expect("active claim"), &path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(SaveIssue::Io(error)),
            }
            let Some(held) = Snapshot::read(&path).map_err(SaveIssue::Io)? else { continue };
            if held.owner().is_some_and(|owner| owner.gone()) {
                if Snapshot::read(&path).map_err(SaveIssue::Io)?.as_ref() == Some(&held) {
                    generation += 1;
                }
                continue;
            }
            if Instant::now() >= until {
                return Err(busy(lock)?);
            }
            thread::sleep(RETRY);
        }
    }
}

impl Drop for MutationGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(super) struct WorkerFileLock {
    path: PathBuf,
    owner: Owner,
    raw: Vec<u8>,
}

impl WorkerFileLock {
    pub(super) fn acquire(target: &Path) -> Result<Self, SaveIssue> {
        Self::acquire_for(target, WAIT)
    }

    fn acquire_for(target: &Path, wait: Duration) -> Result<Self, SaveIssue> {
        let path = suffix(target, ".lock");
        let mut owner = Owner::current("Claude Workers");
        let until = Instant::now() + wait;
        loop {
            let held = Snapshot::read(&path).map_err(SaveIssue::Io)?;
            if held.as_ref().is_none_or(|held| held.stale(SystemTime::now())) {
                let _guard = MutationGuard::acquire(&path, &owner, until)?;
                let current = Snapshot::read(&path).map_err(SaveIssue::Io)?;
                if current.is_none() || current == held {
                    if current.is_some() {
                        fs::remove_file(&path).map_err(SaveIssue::Io)?;
                    }
                    owner.created = since_epoch(SystemTime::now()).as_millis() as u64;
                    let raw = serde_json::to_vec(&owner).expect("serializable lock owner");
                    match private_create(&path) {
                        Ok(mut file) => {
                            if let Err(error) = file.write_all(&raw) {
                                drop(file);
                                let _ = fs::remove_file(&path);
                                return Err(SaveIssue::Io(error));
                            }
                            return Ok(Self { path, owner, raw });
                        }
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(error) => return Err(SaveIssue::Io(error)),
                    }
                }
            }
            if Instant::now() >= until {
                return Err(busy(&path)?);
            }
            thread::sleep(RETRY);
        }
    }

    fn still_owned(&self) -> io::Result<bool> {
        Ok(Snapshot::read(&self.path)?.is_some_and(|current| current.raw == self.raw))
    }

    pub(super) fn commit<T>(&self, action: impl FnOnce() -> Result<T, SaveIssue>) -> Result<T, SaveIssue> {
        let _guard = MutationGuard::acquire(&self.path, &self.owner, Instant::now() + WAIT)?;
        if !self.still_owned().map_err(SaveIssue::Io)? {
            return Err(busy(&self.path)?);
        }
        action()
    }
}

impl Drop for WorkerFileLock {
    fn drop(&mut self) {
        if let Ok(_guard) = MutationGuard::acquire(&self.path, &self.owner, Instant::now() + WAIT) {
            if self.still_owned().unwrap_or(false) {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

fn same_birth(a: &str, b: &str) -> bool {
    fn coarse(stamp: &str) -> Option<u64> {
        stamp.trim_start_matches('~').parse::<u64>().ok().map(|ticks| ticks / 10)
    }
    a == b || ((a.starts_with('~') || b.starts_with('~')) && coarse(a).is_some() && coarse(a) == coarse(b))
}

// These stamps match process-identity.mjs: .NET ticks, Linux boot ID and /proc
// start tick, or the C-locale ps start time. Errors leave a lock owner's status unknown.
#[cfg(windows)]
fn process_birth(pid: u32) -> io::Result<Option<String>> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, FILETIME, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Storage::FileSystem::SYNCHRONIZE,
        System::Threading::{GetProcessTimes, OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION},
    };
    let ticks = |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    // SAFETY: The process handle is checked and closed, and each output points to a valid FILETIME.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) { Ok(None) } else { Err(error) };
        }
        match WaitForSingleObject(handle, 0) {
            WAIT_TIMEOUT => {}
            state => {
                let error = io::Error::last_os_error();
                CloseHandle(handle);
                return if state == WAIT_OBJECT_0 { Ok(None) } else { Err(error) };
            }
        }
        let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
        let status = GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user);
        let error = (status == 0).then(io::Error::last_os_error);
        CloseHandle(handle);
        if let Some(error) = error {
            return Err(error);
        }
        Ok(Some((ticks(created) + 504_911_232_000_000_000).to_string()))
    }
}

#[cfg(target_os = "linux")]
fn process_birth(pid: u32) -> io::Result<Option<String>> {
    let stat = match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let (_, data) = stat.rsplit_once(')').ok_or(io::ErrorKind::InvalidData)?;
    let mut fields = data.split_ascii_whitespace();
    if matches!(fields.next(), Some("Z" | "X")) {
        return Ok(None);
    }
    let start = fields.nth(18).ok_or(io::ErrorKind::InvalidData)?;
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    Ok(Some(format!("{}:{start}", boot.trim())))
}

#[cfg(not(any(windows, target_os = "linux")))]
fn process_birth(pid: u32) -> io::Result<Option<String>> {
    let output = std::process::Command::new("ps")
        .env("LC_ALL", "C").args(["-o", "lstart=", "-p", &pid.to_string()]).output()?;
    if output.status.code() == Some(1) {
        return Ok(None);
    }
    let stamp = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() || stamp.trim().is_empty() {
        return Err(io::Error::other("Cannot verify process creation time"));
    }
    Ok(Some(stamp.trim().into()))
}

#[cfg(test)]
pub(super) fn write_test_owner(path: &Path, writer: &str) {
    let mut owner = Owner::current(writer);
    owner.created = since_epoch(SystemTime::now()).as_millis() as u64;
    fs::write(path, serde_json::to_vec(&owner).unwrap()).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::AtomicUsize, Barrier};

    fn paths(dir: &tempfile::TempDir) -> (PathBuf, PathBuf) {
        let target = dir.path().join("workers.json");
        let lock = suffix(&target, ".lock");
        (target, lock)
    }

    #[test]
    fn replaces_an_old_empty_lock() {
        let dir = tempfile::tempdir().unwrap();
        let (target, path) = paths(&dir);
        let file = File::create(&path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(10)).unwrap();
        drop(file);
        let lock = WorkerFileLock::acquire(&target).unwrap();
        assert_eq!(Snapshot::read(&path).unwrap().unwrap().owner().unwrap().pid, std::process::id());
        drop(lock);
        assert!(!path.exists());
    }

    #[test]
    fn replaces_dead_and_reused_pids_and_expired_live_owners() {
        let dir = tempfile::tempdir().unwrap();
        let (target, path) = paths(&dir);
        #[cfg(windows)]
        let (exe, args) = ("cmd", ["/C", "exit"]);
        #[cfg(not(windows))]
        let (exe, args) = ("sh", ["-c", "exit"]);
        let mut dead = std::process::Command::new(exe).args(args).spawn().unwrap();
        let mut stale = Owner::current("workers.mjs");
        let now = since_epoch(SystemTime::now()).as_millis() as u64;
        stale.created = now;
        stale.pid = dead.id();
        dead.wait().unwrap();
        fs::write(&path, serde_json::to_vec(&stale).unwrap()).unwrap();
        drop(WorkerFileLock::acquire(&target).unwrap());

        stale.pid = std::process::id();
        stale.birth = Some("different process".into());
        fs::write(&path, serde_json::to_vec(&stale).unwrap()).unwrap();
        drop(WorkerFileLock::acquire(&target).unwrap());

        let mut stale = Owner::current("workers.mjs");
        stale.created = now - 60_001;
        fs::write(&path, serde_json::to_vec(&stale).unwrap()).unwrap();
        drop(WorkerFileLock::acquire(&target).unwrap());
    }

    #[test]
    fn two_takers_serialize_after_the_same_stale_lock() {
        let dir = tempfile::tempdir().unwrap();
        let (target, path) = paths(&dir);
        let mut stale = Owner::current("workers.mjs");
        stale.created = 0;
        fs::write(&path, serde_json::to_vec(&stale).unwrap()).unwrap();
        let start = Barrier::new(2);
        let inside = AtomicUsize::new(0);
        thread::scope(|scope| {
            let take = || {
                start.wait();
                let _lock = WorkerFileLock::acquire(&target).unwrap();
                assert_eq!(inside.fetch_add(1, Ordering::SeqCst), 0);
                thread::sleep(Duration::from_millis(100));
                assert_eq!(inside.fetch_sub(1, Ordering::SeqCst), 1);
            };
            scope.spawn(take);
            scope.spawn(take);
        });
        assert!(!path.exists());
    }
}
