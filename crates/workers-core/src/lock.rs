use crate::identity::{process_birth, same_birth};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const WAIT: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_millis(40);
static FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub enum LockError {
    Busy,
    WorkerBusy { writer: String, pid: u32 },
    Io(io::Error),
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => f.write_str("A save is already in progress."),
            Self::WorkerBusy { writer, pid } => write!(f, "Being saved by {writer}, pid {pid}."),
            Self::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for LockError {}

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
            Ok(Some(actual)) => self
                .birth
                .as_ref()
                .is_some_and(|expected| !same_birth(&actual, expected)),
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
        Ok(Some(Self {
            raw,
            modified: file.metadata()?.modified()?,
        }))
    }

    fn owner(&self) -> Option<Owner> {
        let owner: Owner = serde_json::from_slice(&self.raw).ok()?;
        (owner.pid > 0
            && owner.pid <= i32::MAX as u32
            && owner.created <= 9_007_199_254_740_991
            && owner.birth.as_ref().is_none_or(|birth| !birth.is_empty())
            && !owner.writer.is_empty()
            && !owner.token.is_empty())
        .then_some(owner)
    }

    fn stale(&self, now: SystemTime) -> bool {
        match self.owner() {
            Some(owner) => {
                since_epoch(now)
                    .as_millis()
                    .saturating_sub(owner.created.into())
                    >= 60_000
                    || owner.gone()
            }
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

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn busy(lock: &Path) -> Result<LockError, LockError> {
    Ok(
        match Snapshot::read(lock)
            .map_err(LockError::Io)?
            .and_then(|held| held.owner())
        {
            Some(owner) => LockError::WorkerBusy {
                writer: owner.writer,
                pid: owner.pid,
            },
            None => LockError::Busy,
        },
    )
}

// The Node writer uses the same numbered claims to serialize changes to the public
// lock. Publish a complete record in one step. A dead claim stays at its original
// number so a late contender cannot skip a successor's active claim.
struct MutationGuard(PathBuf);

impl MutationGuard {
    fn acquire(lock: &Path, owner: &Owner, until: Instant) -> Result<Self, LockError> {
        let bytes = serde_json::to_vec(owner).expect("serializable lock owner");
        let staged = StagedFile::new(lock, "claim", &bytes).map_err(LockError::Io)?;
        let mut generation = 0;
        loop {
            let path = suffix(lock, &format!(".guard-{generation}"));
            match fs::hard_link(staged.0.as_ref().expect("active claim"), &path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(LockError::Io(error)),
            }
            let Some(held) = Snapshot::read(&path).map_err(LockError::Io)? else {
                continue;
            };
            if held.owner().is_some_and(|owner| owner.gone()) {
                if Snapshot::read(&path).map_err(LockError::Io)?.as_ref() == Some(&held) {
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

pub struct WorkerFileLock {
    path: PathBuf,
    owner: Owner,
    raw: Vec<u8>,
}

impl WorkerFileLock {
    pub fn acquire(target: &Path) -> Result<Self, LockError> {
        Self::acquire_as(target, "Claude Workers", WAIT)
    }

    pub fn acquire_as(target: &Path, writer: &str, wait: Duration) -> Result<Self, LockError> {
        let path = suffix(target, ".lock");
        let mut owner = Owner::current(writer);
        let until = Instant::now() + wait;
        loop {
            let held = Snapshot::read(&path).map_err(LockError::Io)?;
            if held
                .as_ref()
                .is_none_or(|held| held.stale(SystemTime::now()))
            {
                let _guard = MutationGuard::acquire(&path, &owner, until)?;
                let current = Snapshot::read(&path).map_err(LockError::Io)?;
                if current.is_none() || current == held {
                    if current.is_some() {
                        fs::remove_file(&path).map_err(LockError::Io)?;
                    }
                    owner.created = since_epoch(SystemTime::now()).as_millis() as u64;
                    let raw = serde_json::to_vec(&owner).expect("serializable lock owner");
                    match private_create(&path) {
                        Ok(mut file) => {
                            if let Err(error) = file.write_all(&raw) {
                                drop(file);
                                let _ = fs::remove_file(&path);
                                return Err(LockError::Io(error));
                            }
                            return Ok(Self { path, owner, raw });
                        }
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(error) => return Err(LockError::Io(error)),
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

    pub fn commit<T, E>(&self, action: impl FnOnce() -> Result<T, E>) -> Result<T, E>
    where
        E: From<LockError>,
    {
        let _guard = MutationGuard::acquire(&self.path, &self.owner, Instant::now() + WAIT)?;
        if !self.still_owned().map_err(LockError::Io)? {
            return Err(busy(&self.path)?.into());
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

/// Resolves symlinks for a worker config target so a symlink and its target
/// share a single lock file. Matches `worker-config-edit.mjs`.
pub fn worker_target(path: &Path) -> io::Result<PathBuf> {
    let mut path = path.to_owned();
    for _ in 0..40 {
        match fs::canonicalize(&path) {
            Ok(target) => return Ok(target),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match fs::symlink_metadata(&path) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        path = parent(&path).join(fs::read_link(&path)?);
                        continue;
                    }
                    Ok(_) => return Err(error),
                    Err(missing) if missing.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
                fs::create_dir_all(parent(&path))?;
                return Ok(fs::canonicalize(parent(&path))?
                    .join(path.file_name().ok_or(io::ErrorKind::InvalidInput)?));
            }
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "Too many symlinks in the workers path.",
    ))
}

pub struct StagedFile(Option<PathBuf>);

impl StagedFile {
    pub fn new(target: &Path, purpose: &str, bytes: &[u8]) -> io::Result<Self> {
        let mut name = target
            .file_name()
            .ok_or(io::ErrorKind::InvalidInput)?
            .to_os_string();
        let seq = FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        name.push(format!(".{purpose}-{now}-{}-{seq}", std::process::id()));
        let path = target.with_file_name(name);
        let mut file = private_create(&path)?;
        let staged = Self(Some(path));
        let saved = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        saved?;
        Ok(staged)
    }

    pub fn keep(mut self) -> PathBuf {
        self.0.take().expect("active staged file")
    }

    pub fn replace(mut self, target: &Path, exists: bool) -> io::Result<()> {
        let source = self.0.as_deref().expect("active staged file");
        if exists {
            fs::rename(source, target)?;
            self.0 = None;
            Ok(())
        } else {
            // A non-cooperating writer that creates a missing target wins the race.
            #[cfg(windows)]
            {
                use std::os::windows::ffi::OsStrExt;
                use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
                let wide = |path: &Path| {
                    path.as_os_str()
                        .encode_wide()
                        .chain([0])
                        .collect::<Vec<_>>()
                };
                let from = wide(&std::path::absolute(source)?);
                let to = wide(&std::path::absolute(target)?);
                // SAFETY: Both arguments are valid, NUL-terminated paths for this call.
                if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                self.0 = None;
                Ok(())
            }
            #[cfg(not(windows))]
            fs::hard_link(source, target)
        }
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    fs::create_dir_all(parent(path))?;
    StagedFile::new(path, "tmp", bytes)?.replace(path, true)
}

/// Atomically writes `bytes` to `path` via a `.tmp` sibling and retries `rename`
/// on transient Windows sharing violations (`EPERM`/`EACCES`/`EBUSY`/ERROR_SHARING_VIOLATION).
/// Matches `job-service.mjs:atomicText`.
pub fn atomic_write_retry(path: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_write_retry_checked(path, bytes, || Ok::<(), io::Error>(()))
}

/// Atomically writes `bytes` to `path` via a `.tmp` sibling, retrying `rename` on transient
/// Windows sharing violations and invoking `before_replace` before EVERY rename attempt.
/// Matches `job-service.mjs:atomicText` + `replace`.
pub fn atomic_write_retry_checked<E, F>(
    path: &Path,
    bytes: &[u8],
    mut before_replace: F,
) -> Result<(), E>
where
    F: FnMut() -> Result<(), E>,
    E: From<io::Error>,
{
    fs::create_dir_all(parent(path))?;
    let seq = FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let now = since_epoch(SystemTime::now()).as_nanos();
    let mut tmp_name = path
        .file_name()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?
        .to_os_string();
    tmp_name.push(format!(".{}-{now}-{seq}.tmp", std::process::id()));
    let tmp = path.with_file_name(tmp_name);

    let write_res = (|| -> io::Result<()> {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }

    for n in 0u64.. {
        if let Err(err) = before_replace() {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        match fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let retryable = e.kind() == io::ErrorKind::PermissionDenied
                    || matches!(e.raw_os_error(), Some(5 | 32 | 33 | 16));
                if !retryable || n >= 80 {
                    let _ = fs::remove_file(&tmp);
                    return Err(e.into());
                }
                thread::sleep(Duration::from_millis((2 + n).min(25)));
            }
        }
    }
    unreachable!()
}

#[cfg(not(windows))]
pub fn private_create(path: &Path) -> io::Result<File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

#[cfg(windows)]
pub fn private_create(path: &Path) -> io::Result<File> {
    use std::{
        ffi::c_void,
        mem::size_of,
        os::windows::{
            ffi::OsStrExt,
            io::{FromRawHandle, OwnedHandle},
        },
        ptr,
    };
    use windows_sys::Win32::{
        Foundation::{LocalFree, GENERIC_WRITE, INVALID_HANDLE_VALUE},
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            },
            GetTokenInformation, TokenUser, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
        },
        Storage::FileSystem::{CreateFileW, CREATE_NEW, FILE_ATTRIBUTE_NORMAL},
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    struct LocalAllocation(*mut c_void);
    impl Drop for LocalAllocation {
        fn drop(&mut self) {
            // SAFETY: Both conversion APIs below allocate with LocalAlloc.
            unsafe {
                LocalFree(self.0);
            }
        }
    }
    let wide = std::path::absolute(path)?
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect::<Vec<_>>();
    // SAFETY: Win32 receives valid output pointers and suitably aligned token storage.
    // Each successful handle/allocation is transferred to its corresponding RAII owner.
    unsafe {
        let mut token = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let _token = OwnedHandle::from_raw_handle(token);
        let mut len = 0;
        GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut len);
        if len < size_of::<TOKEN_USER>() as u32 {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![0usize; (len as usize).div_ceil(size_of::<usize>())];
        if GetTokenInformation(token, TokenUser, buffer.as_mut_ptr().cast(), len, &mut len) == 0 {
            return Err(io::Error::last_os_error());
        }
        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        let mut sid = ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut sid) == 0 {
            return Err(io::Error::last_os_error());
        }
        let _sid = LocalAllocation(sid.cast());
        let mut sddl = "D:P(A;;FA;;;".encode_utf16().collect::<Vec<_>>();
        let mut digit = sid;
        while *digit != 0 {
            sddl.push(*digit);
            digit = digit.add(1);
        }
        sddl.extend([b')' as u16, 0]);
        let mut descriptor = ptr::null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut descriptor,
            ptr::null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let _descriptor = LocalAllocation(descriptor);
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let file = CreateFileW(
            wide.as_ptr(),
            GENERIC_WRITE,
            0,
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        );
        if file == INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            Ok(File::from_raw_handle(file))
        }
    }
}

#[doc(hidden)]
pub fn write_test_owner(path: &Path, writer: &str) {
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
        file.set_modified(SystemTime::now() - Duration::from_secs(10))
            .unwrap();
        drop(file);
        let lock = WorkerFileLock::acquire(&target).unwrap();
        assert_eq!(
            Snapshot::read(&path).unwrap().unwrap().owner().unwrap().pid,
            std::process::id()
        );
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

    #[test]
    fn atomic_write_retry_checked_aborts_when_before_replace_fails() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("workers.json");
        fs::write(&target, "external edit").unwrap();

        #[derive(Debug)]
        struct TestErr;
        impl From<io::Error> for TestErr {
            fn from(_: io::Error) -> Self {
                Self
            }
        }

        let mut checks = 0usize;
        let res = atomic_write_retry_checked(&target, b"stale overwrite", || {
            checks += 1;
            let cur = fs::read_to_string(&target).unwrap_or_default();
            if cur != "original" {
                return Err(TestErr);
            }
            Ok(())
        });
        assert!(res.is_err());
        assert_eq!(checks, 1);
        assert_eq!(fs::read_to_string(&target).unwrap(), "external edit");
        // No leftover .tmp files.
        let left: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(left.is_empty(), "temp file should be cleaned up on abort");
    }
}
