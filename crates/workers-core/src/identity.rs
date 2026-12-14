use std::io;

/// Compares two process birth stamps, allowing approximate (`~`) Windows ticks
/// to match exact ticks when they agree to 10-tick (1 microsecond) precision.
pub fn same_birth(a: &str, b: &str) -> bool {
    fn coarse(stamp: &str) -> Option<u64> {
        stamp
            .trim_start_matches('~')
            .parse::<u64>()
            .ok()
            .map(|ticks| ticks / 10)
    }
    a == b
        || ((a.starts_with('~') || b.starts_with('~'))
            && coarse(a).is_some()
            && coarse(a) == coarse(b))
}

/// Checks whether a live process matches a recorded birth stamp.
pub fn matches(pid: u32, expected_birth: &str) -> io::Result<bool> {
    if pid == 0 || expected_birth.is_empty() {
        return Ok(false);
    }
    match process_birth(pid)? {
        Some(actual) => Ok(same_birth(&actual, expected_birth)),
        None => Ok(false),
    }
}

/// Returns whether a process ID currently exists (even if owned by another user).
/// Matches Node's `process.kill(pid, 0)` semantics (`EPERM` / `ACCESS_DENIED` => true).
#[cfg(windows)]
pub fn alive(pid: u32) -> bool {
    use windows_sys::Win32::{
        Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Storage::FileSystem::SYNCHRONIZE,
        System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION},
    };
    if pid == 0 {
        return false;
    }
    // SAFETY: The handle is checked and closed before returning.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            let code = io::Error::last_os_error().raw_os_error();
            return code == Some(ERROR_ACCESS_DENIED as i32)
                && code != Some(ERROR_INVALID_PARAMETER as i32);
        }
        let state = WaitForSingleObject(handle, 0);
        CloseHandle(handle);
        state == WAIT_TIMEOUT || state != WAIT_OBJECT_0
    }
}

#[cfg(not(windows))]
pub fn alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    match process_birth(pid) {
        Ok(Some(_)) => true,
        Ok(None) => false,
        Err(err) => err.kind() == io::ErrorKind::PermissionDenied,
    }
}

/// Returns the ancestor PIDs of `pid`, nearest first (parent, grandparent, ...).
/// Stops if a parent was created after its child (reused PID) or on cycle/missing entry.
#[cfg(windows)]
pub fn ancestors(pid: u32) -> Vec<u32> {
    use std::collections::HashMap;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
        System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        },
    };
    let mut parents: HashMap<u32, u32> = HashMap::new();
    // SAFETY: Snapshot handle is checked and closed; entry.dwSize is initialized.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return Vec::new();
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                parents.insert(entry.th32ProcessID, entry.th32ParentProcessID);
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    let birth_ticks = |p: u32| -> u64 {
        process_birth(p)
            .ok()
            .flatten()
            .and_then(|s| s.trim_start_matches('~').parse::<u64>().ok())
            .unwrap_or(0)
    };
    let mut out = Vec::new();
    let mut cur = pid;
    while out.len() < 64 {
        let Some(&parent) = parents.get(&cur) else {
            break;
        };
        if parent == 0 || parent == cur || out.contains(&parent) || !parents.contains_key(&parent) {
            break;
        }
        let born = birth_ticks(cur);
        let parent_born = birth_ticks(parent);
        if born > 0 && parent_born > 0 && parent_born > born {
            break;
        }
        out.push(parent);
        cur = parent;
    }
    out
}

#[cfg(target_os = "linux")]
pub fn ancestors(pid: u32) -> Vec<u32> {
    use std::collections::HashMap;
    let mut table: HashMap<u32, (u32, u64)> = HashMap::new();
    let mut id = pid;
    for _ in 0..64 {
        if id == 0 || table.contains_key(&id) {
            break;
        }
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{id}/stat")) else {
            break;
        };
        let Some((_, data)) = stat.rsplit_once(')') else {
            break;
        };
        let fields: Vec<&str> = data.split_ascii_whitespace().collect();
        let ppid = fields
            .get(1)
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        let born = fields
            .get(19)
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        table.insert(id, (ppid, born));
        id = ppid;
    }
    let mut out = Vec::new();
    let mut cur = pid;
    while out.len() < 64 {
        let Some(&(parent, born)) = table.get(&cur) else {
            break;
        };
        let Some(&(_, parent_born)) = table.get(&parent) else {
            break;
        };
        if parent == 0
            || parent == cur
            || out.contains(&parent)
            || (born > 0 && parent_born > 0 && parent_born > born)
        {
            break;
        }
        out.push(parent);
        cur = parent;
    }
    out
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn ancestors(_pid: u32) -> Vec<u32> {
    Vec::new()
}

// These stamps match process-identity.mjs: .NET ticks, Linux boot ID and /proc
// start tick, or the C-locale ps start time. Errors leave a lock owner's status unknown.
#[cfg(windows)]
pub fn process_birth(pid: u32) -> io::Result<Option<String>> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, FILETIME, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Storage::FileSystem::SYNCHRONIZE,
        System::Threading::{
            GetProcessTimes, OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
        },
    };
    let ticks =
        |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    // SAFETY: The process handle is checked and closed, and each output points to a valid FILETIME.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
                Ok(None)
            } else {
                Err(error)
            };
        }
        match WaitForSingleObject(handle, 0) {
            WAIT_TIMEOUT => {}
            state => {
                let error = io::Error::last_os_error();
                CloseHandle(handle);
                return if state == WAIT_OBJECT_0 {
                    Ok(None)
                } else {
                    Err(error)
                };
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
pub fn process_birth(pid: u32) -> io::Result<Option<String>> {
    let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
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
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    Ok(Some(format!("{}:{start}", boot.trim())))
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn process_birth(pid: u32) -> io::Result<Option<String>> {
    let output = std::process::Command::new("ps")
        .env("LC_ALL", "C")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()?;
    if output.status.code() == Some(1) {
        return Ok(None);
    }
    let stamp = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() || stamp.trim().is_empty() {
        return Err(io::Error::other("Cannot verify process creation time"));
    }
    Ok(Some(stamp.trim().into()))
}
