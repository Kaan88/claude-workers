use std::io;

/// Resident bytes of this process, not its children or the whole machine.
#[cfg(windows)]
pub fn working_set_bytes() -> Option<u64> {
    use windows_sys::Win32::System::{
        ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
        Threading::GetCurrentProcess,
    };

    let mut counters = PROCESS_MEMORY_COUNTERS::default();
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // SAFETY: the pseudo-handle is for this process, and the output buffer is
    // writable for exactly the size passed. No handle needs closing.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) };
    (ok != 0).then_some(counters.WorkingSetSize as u64)
}

/// Compares two process birth stamps, allowing approximate (`~`) Windows ticks
/// to match exact ticks when they agree to 10-tick (1 microsecond) precision.
pub fn same_birth(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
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

/// Three-valued process identity check against a recorded `(pid, birth)` pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessMatch {
    /// Confirmed alive and its creation time matches the recorded birth stamp.
    Alive,
    /// Confirmed absent (exited) or replaced by a different process instance.
    Dead,
    /// Identity could not be verified (e.g. access denied or transient OS error).
    /// Callers must fail closed and never treat `Unknown` as proof of death.
    Unknown,
}

/// Checks whether a live process matches a recorded birth stamp, distinguishing
/// confirmed-dead from unverifiable (`Unknown`).
pub fn check_match(pid: u32, expected_birth: &str) -> ProcessMatch {
    if pid == 0 || expected_birth.is_empty() {
        return ProcessMatch::Dead;
    }
    match process_birth(pid) {
        Ok(Some(actual)) => {
            if same_birth(&actual, expected_birth) {
                ProcessMatch::Alive
            } else {
                ProcessMatch::Dead
            }
        }
        Ok(None) => ProcessMatch::Dead,
        Err(_) => ProcessMatch::Unknown,
    }
}

/// Checks whether a live process matches a recorded birth stamp.
/// Propagates OS/permission errors rather than treating unreadable processes as dead.
pub fn matches(pid: u32, expected_birth: &str) -> io::Result<bool> {
    if pid == 0 || expected_birth.is_empty() {
        return Ok(false);
    }
    match process_birth(pid) {
        Ok(Some(actual)) => Ok(same_birth(&actual, expected_birth)),
        Ok(None) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Returns whether a process ID currently exists (even if owned by another user).
/// Matches Node's `process.kill(pid, 0)` semantics (`EPERM` / `ACCESS_DENIED` => true).
#[cfg(windows)]
pub fn alive(pid: u32) -> bool {
    use windows_sys::Win32::{
        Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, STILL_ACTIVE, WAIT_OBJECT_0,
            WAIT_TIMEOUT,
        },
        Storage::FileSystem::SYNCHRONIZE,
        System::Threading::{
            GetExitCodeProcess, OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
        },
    };
    if pid == 0 {
        return false;
    }
    // SAFETY: Handles are checked and closed before returning.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            let code = io::Error::last_os_error().raw_os_error();
            if code == Some(ERROR_INVALID_PARAMETER as i32) {
                return false;
            }
            if code == Some(ERROR_ACCESS_DENIED as i32) {
                let q = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
                if !q.is_null() {
                    let mut exit_code: u32 = 0;
                    let ok = GetExitCodeProcess(q, &mut exit_code) != 0;
                    CloseHandle(q);
                    return !ok || exit_code == STILL_ACTIVE as u32;
                }
                return true;
            }
            return false;
        }
        let mut exit_code: u32 = 0;
        let got_exit = GetExitCodeProcess(handle, &mut exit_code) != 0;
        let state = WaitForSingleObject(handle, 0);
        CloseHandle(handle);
        if got_exit && exit_code != STILL_ACTIVE as u32 {
            return false;
        }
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
pub fn ancestors(pid: u32) -> Vec<u32> {
    let Some(table) = ps_table() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut cur = pid;
    while out.len() < 64 {
        let Some(child) = table.iter().find(|e| e.pid == cur) else {
            break;
        };
        let Some(parent) = table.iter().find(|e| e.pid == child.ppid) else {
            break;
        };
        if parent.pid == 0
            || parent.pid == cur
            || out.contains(&parent.pid)
            || parent.start > child.start
        {
            break;
        }
        out.push(parent.pid);
        cur = parent.pid;
    }
    out
}

/// One line of `ps -axo pid=,ppid=,stat=,lstart=` (macOS and the BSDs).
#[cfg(any(test, not(any(windows, target_os = "linux"))))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct PsEntry {
    pid: u32,
    ppid: u32,
    /// Sorts by time: year, month, day, then "HH:MM:SS".
    start: (u32, usize, u32, String),
    /// The `lstart` text itself, as `process_birth` returns it.
    birth: String,
}

#[cfg(any(test, not(any(windows, target_os = "linux"))))]
fn parse_ps_line(line: &str) -> Option<PsEntry> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mut rest = line.trim();
    let mut next = || {
        let end = rest.find(char::is_whitespace)?;
        let field = &rest[..end];
        rest = rest[end..].trim_start();
        Some(field)
    };
    let pid = next()?.parse().ok()?;
    let ppid = next()?.parse().ok()?;
    if next()?.starts_with('Z') {
        return None;
    }
    let birth = rest;
    let date: Vec<&str> = birth.split_ascii_whitespace().collect();
    let [_, month, day, time, year] = date[..] else {
        return None;
    };
    Some(PsEntry {
        pid,
        ppid,
        start: (
            year.parse().ok()?,
            MONTHS.iter().position(|m| *m == month)?,
            day.parse().ok()?,
            time.into(),
        ),
        birth: birth.into(),
    })
}

#[cfg(not(any(windows, target_os = "linux")))]
fn ps_table() -> Option<Vec<PsEntry>> {
    let output = std::process::Command::new("ps")
        .env("LC_ALL", "C")
        .args(["-axo", "pid=,ppid=,stat=,lstart="])
        .output()
        .ok()?;
    output.status.success().then(|| {
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(parse_ps_line)
            .collect()
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessRecord {
    pub pid: u32,
    pub birth: String,
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy)]
struct ProcessSnapEntry {
    pid: u32,
    ppid: u32,
    /// .NET ticks (FILETIME 100ns ticks + 504_911_232_000_000_000), or 0 if unavailable.
    birth_ticks: u64,
}

/// Captures an atomic kernel snapshot of all processes (PID, PPID, creation time) via
/// `NtQuerySystemInformation(SystemProcessInformation)`.
/// Because parent-child links and creation times are captured together in one snapshot pass,
/// callers can prove that a later `OpenProcess` handle refers to the exact same process
/// incarnation observed in the snapshot.
#[cfg(windows)]
fn snapshot_processes() -> Option<Vec<ProcessSnapEntry>> {
    const SYSTEM_PROCESS_INFORMATION_CLASS: u32 = 5;
    const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004u32 as i32;
    const DOTNET_EPOCH_OFFSET: u64 = 504_911_232_000_000_000;

    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *mut u16,
    }

    #[repr(C)]
    struct SystemProcessInformation {
        next_entry_offset: u32,
        number_of_threads: u32,
        working_set_private_size: i64,
        hard_fault_count: u32,
        number_of_threads_high_watermark: u32,
        cycle_time: u64,
        create_time: i64,
        user_time: i64,
        kernel_time: i64,
        image_name: UnicodeString,
        base_priority: i32,
        unique_process_id: usize,
        inherited_from_unique_process_id: usize,
    }

    #[link(name = "ntdll")]
    extern "system" {
        fn NtQuerySystemInformation(
            system_information_class: u32,
            system_information: *mut std::ffi::c_void,
            system_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
    }

    // Use Vec<u64> to guarantee 8-byte alignment for SYSTEM_PROCESS_INFORMATION.
    let mut words = 32_768usize; // 256 KiB initial buffer
    let mut buf: Vec<u64> = vec![0u64; words];
    let mut ret_len: u32 = 0;

    for _ in 0..8 {
        let byte_len = (buf.len() * std::mem::size_of::<u64>()) as u32;
        // SAFETY: `buf` is valid for `byte_len` bytes and 8-byte aligned; `ret_len` is valid.
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_PROCESS_INFORMATION_CLASS,
                buf.as_mut_ptr().cast(),
                byte_len,
                &mut ret_len,
            )
        };
        if status >= 0 {
            let valid_bytes = if ret_len > 0 && (ret_len as usize) <= byte_len as usize {
                ret_len as usize
            } else {
                byte_len as usize
            };
            let base = buf.as_ptr().cast::<u8>();
            let min_size = std::mem::size_of::<SystemProcessInformation>();
            let mut entries = Vec::new();
            let mut offset = 0usize;
            while offset + min_size <= valid_bytes {
                // SAFETY: `offset + min_size <= valid_bytes`, and `NtQuerySystemInformation`
                // aligns entries within the 8-byte aligned buffer; `read_unaligned` is safe even
                // if an offset is only 4-byte aligned.
                let info = unsafe {
                    base.add(offset)
                        .cast::<SystemProcessInformation>()
                        .read_unaligned()
                };
                let pid = u32::try_from(info.unique_process_id).unwrap_or(0);
                let ppid = u32::try_from(info.inherited_from_unique_process_id).unwrap_or(0);
                let birth_ticks = if info.create_time > 0 {
                    (info.create_time as u64)
                        .checked_add(DOTNET_EPOCH_OFFSET)
                        .unwrap_or(0)
                } else {
                    0
                };
                entries.push(ProcessSnapEntry {
                    pid,
                    ppid,
                    birth_ticks,
                });
                if info.next_entry_offset == 0 {
                    break;
                }
                let Some(next) = offset.checked_add(info.next_entry_offset as usize) else {
                    break;
                };
                offset = next;
            }
            return Some(entries);
        }
        if status != STATUS_INFO_LENGTH_MISMATCH {
            return None;
        }
        let needed_bytes = (ret_len as usize)
            .saturating_add(65_536)
            .max(buf.len() * std::mem::size_of::<u64>() * 2);
        words = needed_bytes.div_ceil(std::mem::size_of::<u64>());
        if words > 8 * 1024 * 1024 {
            return None;
        }
        buf.resize(words, 0);
    }
    None
}

/// Captures verified descendants of `(root_pid, root_birth)` before an interrupt lets its root exit.
/// Returns `None` if the root is missing or its birth stamp does not match; returns `Some(vec![])`
/// when the root is present with no descendants.
/// Matches `process-identity.mjs:processDescendants`.
#[cfg(windows)]
pub fn process_descendants(root_pid: u32, root_birth: &str) -> Option<Vec<ProcessRecord>> {
    use std::collections::{HashMap, HashSet};
    if root_pid == 0 || root_birth.is_empty() {
        return None;
    }
    let entries = snapshot_processes()?;
    let root_ticks = entries.iter().find(|e| e.pid == root_pid)?.birth_ticks;
    if root_ticks == 0 {
        return None;
    }
    let root_actual = root_ticks.to_string();
    if !same_birth(&root_actual, root_birth) {
        return None;
    }
    let mut children: HashMap<u32, Vec<ProcessSnapEntry>> = HashMap::new();
    for entry in entries {
        if entry.pid != 0 {
            children.entry(entry.ppid).or_default().push(entry);
        }
    }

    let mut queue: Vec<(u32, u64)> = vec![(root_pid, root_ticks)];
    let mut seen: HashSet<u32> = HashSet::new();
    seen.insert(root_pid);
    let mut idx = 0;
    while idx < queue.len() {
        let (parent_pid, parent_ticks) = queue[idx];
        idx += 1;
        if let Some(kids) = children.get(&parent_pid) {
            for kid in kids {
                if seen.contains(&kid.pid) || kid.birth_ticks == 0 || kid.birth_ticks < parent_ticks
                {
                    continue;
                }
                seen.insert(kid.pid);
                queue.push((kid.pid, kid.birth_ticks));
            }
        }
    }
    Some(
        queue
            .into_iter()
            .skip(1)
            .map(|(pid, ticks)| ProcessRecord {
                pid,
                birth: ticks.to_string(),
            })
            .collect(),
    )
}

#[cfg(target_os = "linux")]
pub fn process_descendants(root_pid: u32, root_birth: &str) -> Option<Vec<ProcessRecord>> {
    use std::collections::{HashMap, HashSet};
    if root_pid == 0 || root_birth.is_empty() {
        return None;
    }
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()?
        .trim()
        .to_string();
    let mut entries: Vec<(u32, u32, u64, String)> = Vec::new();
    let dir = std::fs::read_dir("/proc").ok()?;
    for entry in dir.flatten() {
        let name = entry.file_name();
        let Some(s) = name.to_str() else { continue };
        let Ok(pid) = s.parse::<u32>() else { continue };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some((_, data)) = stat.rsplit_once(')') else {
            continue;
        };
        let fields: Vec<&str> = data.split_ascii_whitespace().collect();
        if matches!(fields.first().copied(), Some("Z" | "X")) {
            continue;
        }
        let ppid = fields
            .get(1)
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0);
        let start = fields
            .get(19)
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        entries.push((pid, ppid, start, format!("{boot}:{start}")));
    }
    let root = entries.iter().find(|e| e.0 == root_pid)?.clone();
    if !same_birth(&root.3, root_birth) {
        return None;
    }
    let mut by_parent: HashMap<u32, Vec<(u32, u64, String)>> = HashMap::new();
    for (pid, ppid, start, birth) in entries {
        by_parent.entry(ppid).or_default().push((pid, start, birth));
    }
    let mut queue = vec![(root.0, root.2, root.3.clone())];
    let mut seen = HashSet::new();
    seen.insert(root.0);
    let mut idx = 0;
    while idx < queue.len() {
        let (parent_pid, parent_start, _) = queue[idx].clone();
        idx += 1;
        if let Some(kids) = by_parent.get(&parent_pid) {
            for (kid_pid, kid_start, kid_birth) in kids {
                if seen.contains(kid_pid) || *kid_start < parent_start {
                    continue;
                }
                seen.insert(*kid_pid);
                queue.push((*kid_pid, *kid_start, kid_birth.clone()));
            }
        }
    }
    Some(
        queue
            .into_iter()
            .skip(1)
            .map(|(pid, _, birth)| ProcessRecord { pid, birth })
            .collect(),
    )
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn process_descendants(root_pid: u32, root_birth: &str) -> Option<Vec<ProcessRecord>> {
    if root_pid == 0 || root_birth.is_empty() {
        return None;
    }
    let table = ps_table()?;
    let root = table.iter().find(|e| e.pid == root_pid)?;
    if !same_birth(&root.birth, root_birth) {
        return None;
    }
    let mut tree = vec![root];
    let mut idx = 0;
    while idx < tree.len() {
        let parent = tree[idx];
        idx += 1;
        for entry in &table {
            if entry.ppid == parent.pid
                && entry.start >= parent.start
                && !tree.iter().any(|e| e.pid == entry.pid)
            {
                tree.push(entry);
            }
        }
    }
    Some(
        tree.into_iter()
            .skip(1)
            .map(|e| ProcessRecord {
                pid: e.pid,
                birth: e.birth.clone(),
            })
            .collect(),
    )
}

/// Terminates `(root_pid, root_birth)` and its verified descendants.
/// On Windows, captures an atomic `NtQuerySystemInformation(SystemProcessInformation)` snapshot
/// containing both parent-child links and creation times, opens and retains each process handle,
/// and refuses to terminate any descendant whose handle creation time does not match the exact
/// creation time captured in that snapshot pass (preventing snapshot-to-handle PID-reuse races).
/// Checks `TerminateProcess` results and returns `false` if the root cannot be verified or fails
/// to terminate while still alive.
#[cfg(windows)]
pub fn kill_verified_tree(root_pid: u32, root_birth: &str) -> bool {
    use std::collections::{HashMap, HashSet};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, FILETIME, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Storage::FileSystem::SYNCHRONIZE,
        System::Threading::{
            GetProcessTimes, OpenProcess, TerminateProcess, WaitForSingleObject,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
        },
    };

    if root_pid == 0 || root_birth.is_empty() || root_pid == std::process::id() {
        return false;
    }

    struct OwnedHandle(HANDLE);
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Handle was returned by OpenProcess and is owned by this guard.
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    let ticks =
        |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    let open_verified = |pid: u32| -> Option<(OwnedHandle, u64, String)> {
        if pid == 0 || pid == std::process::id() {
            return None;
        }
        // SAFETY: Handle is wrapped in OwnedHandle immediately and closed on every exit path.
        unsafe {
            let h = OpenProcess(
                PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE,
                0,
                pid,
            );
            if h.is_null() {
                return None;
            }
            let guard = OwnedHandle(h);
            if WaitForSingleObject(guard.0, 0) != WAIT_TIMEOUT {
                return None;
            }
            let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
            if GetProcessTimes(guard.0, &mut created, &mut exited, &mut kernel, &mut user) == 0 {
                return None;
            }
            let birth_ticks = ticks(created) + 504_911_232_000_000_000;
            Some((guard, birth_ticks, birth_ticks.to_string()))
        }
    };

    // Open and verify the root first, holding its handle open through termination.
    let Some((root_handle, root_ticks, actual_root_birth)) = open_verified(root_pid) else {
        return false;
    };
    if !same_birth(&actual_root_birth, root_birth) {
        return false;
    }

    // Collect verified descendant handles from a single atomic kernel snapshot containing
    // both parent-child links and creation times. If the snapshot is unavailable or the root
    // does not match in the snapshot, decline all descendants and terminate only the verified root.
    let mut verified: Vec<(u32, u64, OwnedHandle)> = vec![(root_pid, root_ticks, root_handle)];
    if let Some(entries) = snapshot_processes() {
        let root_in_snap = entries
            .iter()
            .any(|e| e.pid == root_pid && e.birth_ticks == root_ticks);
        if root_in_snap {
            let mut children: HashMap<u32, Vec<ProcessSnapEntry>> = HashMap::new();
            for entry in entries {
                if entry.pid != 0 {
                    children.entry(entry.ppid).or_default().push(entry);
                }
            }
            let mut seen: HashSet<u32> = HashSet::new();
            seen.insert(root_pid);
            let mut i = 0;
            while i < verified.len() {
                let parent_pid = verified[i].0;
                let parent_ticks = verified[i].1;
                i += 1;
                if let Some(kids) = children.get(&parent_pid) {
                    for kid in kids {
                        if kid.birth_ticks == 0
                            || kid.birth_ticks < parent_ticks
                            || !seen.insert(kid.pid)
                        {
                            continue;
                        }
                        let Some((kid_handle, handle_ticks, _)) = open_verified(kid.pid) else {
                            continue;
                        };
                        // Prove this handle is the exact process observed in the snapshot,
                        // eliminating the snapshot-to-handle PID reuse race.
                        if handle_ticks != kid.birth_ticks {
                            continue;
                        }
                        verified.push((kid.pid, handle_ticks, kid_handle));
                    }
                }
            }
        }
    }

    // Terminate leaves first, then parents, then root, checking every TerminateProcess result.
    let mut root_killed = false;
    for (idx, (_, _, handle)) in verified.iter().enumerate().rev() {
        // SAFETY: Handle was opened with PROCESS_TERMINATE | SYNCHRONIZE and verified above.
        let terminated = unsafe {
            TerminateProcess(handle.0, 1) != 0 || WaitForSingleObject(handle.0, 0) == WAIT_OBJECT_0
        };
        if idx == 0 {
            root_killed = terminated;
        }
    }
    root_killed
}

/// Terminates `(root_pid, root_birth)`, the process group it leads, and its verified descendants.
/// Returns `false` if the root cannot be verified or could not be signalled while still alive.
#[cfg(not(windows))]
pub fn kill_verified_tree(root_pid: u32, root_birth: &str) -> bool {
    if root_pid == 0 || root_birth.is_empty() || root_pid == std::process::id() {
        return false;
    }
    let Ok(root) = i32::try_from(root_pid) else {
        return false;
    };
    // Taken before the root dies: its children are re-parented when it does.
    let descendants = process_descendants(root_pid, root_birth).unwrap_or_default();
    if !matches!(matches(root_pid, root_birth), Ok(true)) {
        return false;
    }
    // SAFETY: getpgid and kill take plain integers. A negative pid names the group `root` leads, and
    // the calling process is never in it unless it was started by `root`.
    let root_killed = unsafe {
        let target = if libc::getpgid(root) == root {
            -root
        } else {
            root
        };
        libc::kill(target, libc::SIGKILL) == 0
    };
    for rec in descendants {
        let Ok(pid) = i32::try_from(rec.pid) else {
            continue;
        };
        if rec.pid != std::process::id() && matches!(matches(rec.pid, &rec.birth), Ok(true)) {
            // SAFETY: as above.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }
    root_killed || matches!(matches(root_pid, root_birth), Ok(false))
}

/// Windows Job Object attached to a locally spawned worker child.
/// Gives kernel-enforced, PID-race-free termination of the child and all its descendants.
#[cfg(windows)]
pub struct ChildJob {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

// SAFETY: A Windows Job Object HANDLE may be used from any thread and is closed once on Drop.
#[cfg(windows)]
unsafe impl Send for ChildJob {}
#[cfg(windows)]
unsafe impl Sync for ChildJob {}

#[cfg(windows)]
impl ChildJob {
    /// Creates an anonymous Job Object and assigns the raw process handle to it.
    /// Returns `None` if creation or assignment fails.
    pub fn attach_raw_handle(process_handle: *mut std::ffi::c_void) -> Option<Self> {
        use windows_sys::Win32::{
            Foundation::CloseHandle,
            System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW},
        };
        if process_handle.is_null() {
            return None;
        }
        // SAFETY: Null attributes/name create an anonymous job object; handle is checked and
        // closed on error or Drop.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            if AssignProcessToJobObject(job, process_handle as _) == 0 {
                CloseHandle(job);
                return None;
            }
            Some(Self { handle: job })
        }
    }

    /// Terminates every process in the job object (the child and all its descendants).
    pub fn terminate(&self) -> bool {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        if self.handle.is_null() {
            return false;
        }
        // SAFETY: `self.handle` is a live job object handle owned by `Self`.
        unsafe { TerminateJobObject(self.handle, 1) != 0 }
    }
}

#[cfg(windows)]
impl Drop for ChildJob {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: Handle is owned by `Self` and closed once.
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

#[cfg(not(windows))]
pub struct ChildJob;

#[cfg(not(windows))]
impl ChildJob {
    pub fn terminate(&self) -> bool {
        false
    }
}

// These stamps match process-identity.mjs: .NET ticks, Linux boot ID and /proc
// start tick, or the C-locale ps start time. Errors leave a lock owner's status unknown.
#[cfg(windows)]
pub fn process_birth(pid: u32) -> io::Result<Option<String>> {
    use windows_sys::Win32::{
        Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, FILETIME, WAIT_OBJECT_0,
            WAIT_TIMEOUT,
        },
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
            if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
                return Ok(None);
            }
            // Secondary verification mechanism (analogous to Node's CIM fallback, without spawning
            // PowerShell): for inaccessible non-System PIDs (e.g. elevated or another user's
            // process), read creation time from the kernel process snapshot. Keep PID <= 4 and
            // undatable processes (`birth_ticks == 0`) as `Err` so callers fail closed (`Unknown`).
            if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) && pid > 4 {
                if let Some(entries) = snapshot_processes() {
                    return match entries.iter().find(|e| e.pid == pid) {
                        Some(entry) if entry.birth_ticks > 0 => {
                            Ok(Some(entry.birth_ticks.to_string()))
                        }
                        Some(_) => Err(error),
                        None => Ok(None),
                    };
                }
            }
            return Err(error);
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

/// Checks whether `pid` owns the loopback TCP socket on `127.0.0.1:port`.
/// When `peer_port` is `None`, checks for a LISTEN socket (`0.0.0.0:0` remote).
/// When `peer_port` is `Some(pp)`, checks for an ESTABLISHED connection to `127.0.0.1:pp`.
/// Matches `process-identity.mjs:ownsPort`.
#[cfg(windows)]
pub fn owns_port(pid: u32, port: u16, peer_port: Option<u16>) -> bool {
    use windows_sys::Win32::{
        Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR},
        NetworkManagement::IpHelper::{
            GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID,
            TCP_TABLE_OWNER_PID_ALL,
        },
        Networking::WinSock::AF_INET,
    };
    if pid == 0 || port == 0 {
        return false;
    }
    let loopback = u32::from_ne_bytes([127, 0, 0, 1]);
    let mut size: u32 = 0;
    // SAFETY: Querying required buffer size with null pointer.
    let first = unsafe {
        GetExtendedTcpTable(
            std::ptr::null_mut(),
            &mut size,
            0,
            u32::from(AF_INET),
            TCP_TABLE_OWNER_PID_ALL,
            0,
        )
    };
    if first != ERROR_INSUFFICIENT_BUFFER && first != NO_ERROR {
        return false;
    }
    // Add headroom in case the table grows between calls.
    let mut buf = vec![0u8; (size as usize).saturating_add(4096)];
    let mut buf_size = buf.len() as u32;
    // SAFETY: `buf` is at least `buf_size` bytes long; retry once if table grew.
    let mut rc = unsafe {
        GetExtendedTcpTable(
            buf.as_mut_ptr().cast(),
            &mut buf_size,
            0,
            u32::from(AF_INET),
            TCP_TABLE_OWNER_PID_ALL,
            0,
        )
    };
    if rc == ERROR_INSUFFICIENT_BUFFER {
        buf.resize((buf_size as usize).saturating_add(4096), 0);
        buf_size = buf.len() as u32;
        rc = unsafe {
            GetExtendedTcpTable(
                buf.as_mut_ptr().cast(),
                &mut buf_size,
                0,
                u32::from(AF_INET),
                TCP_TABLE_OWNER_PID_ALL,
                0,
            )
        };
    }
    if rc != NO_ERROR || buf.len() < std::mem::size_of::<MIB_TCPTABLE_OWNER_PID>() {
        return false;
    }
    // SAFETY: `GetExtendedTcpTable` wrote a valid `MIB_TCPTABLE_OWNER_PID` header followed by `dwNumEntries` rows.
    let table_ptr = buf.as_ptr().cast::<MIB_TCPTABLE_OWNER_PID>();
    let count = unsafe { (*table_ptr).dwNumEntries as usize };
    let header_offset = std::mem::offset_of!(MIB_TCPTABLE_OWNER_PID, table);
    let max_rows =
        (buf.len().saturating_sub(header_offset)) / std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
    let n = count.min(max_rows);
    let rows_ptr = unsafe { std::ptr::addr_of!((*table_ptr).table).cast::<MIB_TCPROW_OWNER_PID>() };
    let rows = unsafe { std::slice::from_raw_parts(rows_ptr, n) };

    for row in rows {
        if row.dwOwningPid != pid {
            continue;
        }
        if row.dwLocalAddr != loopback {
            continue;
        }
        let local_port = u16::from_be(row.dwLocalPort as u16);
        if local_port != port {
            continue;
        }
        let remote_port = u16::from_be(row.dwRemotePort as u16);
        match peer_port {
            Some(pp) => {
                if row.dwRemoteAddr == loopback && remote_port == pp {
                    return true;
                }
            }
            None => {
                if row.dwRemoteAddr == 0 && remote_port == 0 {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(target_os = "linux")]
pub fn owns_port(pid: u32, port: u16, peer_port: Option<u16>) -> bool {
    if pid == 0 || port == 0 {
        return false;
    }
    let addr = |p: u16| format!("0100007F:{p:04X}");
    let target_local = addr(port);
    let target_peer = peer_port.map(addr);
    let Ok(tcp) = std::fs::read_to_string("/proc/net/tcp") else {
        return false;
    };
    let inode = tcp.lines().find_map(|line| {
        let cols: Vec<&str> = line.split_ascii_whitespace().collect();
        if cols.len() < 10 || cols[1] != target_local {
            return None;
        }
        let ok = match &target_peer {
            Some(tp) => cols[3] == "01" && cols[2] == tp,
            None => cols[3] == "0A",
        };
        ok.then_some(cols[9])
    });
    let Some(inode) = inode else {
        return false;
    };
    let needle = format!("socket:[{inode}]");
    let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return false;
    };
    entries.flatten().any(|e| {
        std::fs::read_link(e.path())
            .ok()
            .is_some_and(|t| t.to_string_lossy() == needle)
    })
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn owns_port(pid: u32, port: u16, peer_port: Option<u16>) -> bool {
    if pid == 0 || port == 0 {
        return false;
    }
    let state = if peer_port.is_some() {
        "ESTABLISHED"
    } else {
        "LISTEN"
    };
    let Ok(output) = std::process::Command::new("lsof")
        .args([
            "-nP",
            "-a",
            "-p",
            &pid.to_string(),
            &format!("-iTCP@127.0.0.1:{port}"),
            &format!("-sTCP:{state}"),
            "-Fn",
        ])
        .output()
    else {
        return false;
    };
    let needle = match peer_port {
        Some(pp) => format!("n127.0.0.1:{port}->127.0.0.1:{pp}"),
        None => format!("n127.0.0.1:{port}"),
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|l| l == needle)
}

/// Returns the command line of `pid`, or `None` if unreadable.
/// Only used for rare legacy 3.4.0 bridge/service checks.
#[cfg(windows)]
pub fn command_line(pid: u32) -> Option<String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    if pid == 0 {
        return None;
    }
    let sys_root = std::env::var("SystemRoot")
        .or_else(|_| std::env::var("windir"))
        .unwrap_or_else(|_| r"C:\Windows".into());
    let ps = std::path::PathBuf::from(sys_root)
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    let output = std::process::Command::new(ps)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &format!("(Get-CimInstance Win32_Process -Filter 'ProcessId={pid}').CommandLine"),
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(target_os = "linux")]
pub fn command_line(pid: u32) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/cmdline"))
        .ok()
        .map(|s| s.replace('\0', " "))
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn command_line(pid: u32) -> Option<String> {
    let output = std::process::Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Checks whether `pid` is a live 3.4.0 Node bridge (`server.mjs` or `bridge-auth.mjs`).
/// Matches `process-identity.mjs:legacyBridge`.
pub fn legacy_bridge(pid: u32) -> bool {
    if !alive(pid) {
        return false;
    }
    let Some(cmd) = command_line(pid) else {
        return false;
    };
    for name in ["server.mjs", "bridge-auth.mjs"] {
        let mut start = 0;
        while let Some(idx) = cmd[start..].find(name) {
            let pos = start + idx;
            let before_ok = pos == 0
                || matches!(
                    cmd.as_bytes()[pos - 1],
                    b'\\' | b'/' | b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\''
                );
            let after = pos + name.len();
            let after_ok = after == cmd.len()
                || matches!(
                    cmd.as_bytes()[after],
                    b'"' | b'\'' | b' ' | b'\t' | b'\r' | b'\n'
                );
            if before_ok && after_ok {
                return true;
            }
            start = pos + 1;
        }
    }
    false
}

/// Checks whether `pid` is an unsupervised 3.4.0 `opencode serve --service` listener on `port`.
/// Matches `process-identity.mjs:legacyWorker`.
pub fn legacy_worker(pid: u32, port: u16) -> bool {
    if !owns_port(pid, port, None) {
        return false;
    }
    let Some(cmd) = command_line(pid) else {
        return false;
    };
    let clean = cmd.replace('"', "");
    let tokens: Vec<&str> = clean.split_whitespace().collect();
    if tokens.len() < 7 {
        return false;
    }
    let tail = &tokens[tokens.len() - 6..];
    tail[0] == "serve"
        && tail[1] == "--service"
        && tail[2] == "--hostname"
        && tail[3] == "127.0.0.1"
        && tail[4] == "--port"
        && tail[5] == port.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    #[test]
    fn owns_port_detects_listener_and_established_peer() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let me = std::process::id();
        assert!(owns_port(me, port, None));
        assert!(!owns_port(me.wrapping_add(999_999), port, None));

        let client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let (_accepted, _) = listener.accept().unwrap();
        let client_port = client.local_addr().unwrap().port();
        assert!(owns_port(me, port, Some(client_port)));
        assert!(!owns_port(me, port, Some(client_port.wrapping_add(1))));
    }

    #[test]
    fn ps_lines_parse_and_sort_by_start_time() {
        let early = parse_ps_line("  501     1 Ss   Mon Dec  7 09:05:01 2026    ").unwrap();
        let late = parse_ps_line("  777   501 S+   Tue Dec 15 08:00:00 2026").unwrap();
        assert_eq!((early.pid, early.ppid), (501, 1));
        assert_eq!(early.birth, "Mon Dec  7 09:05:01 2026");
        assert_eq!(late.ppid, 501);
        assert!(early.start < late.start);
        assert_eq!(parse_ps_line("778 501 Z+ Tue Dec 15 08:00:00 2026"), None);
        assert_eq!(parse_ps_line("not a process line"), None);
    }

    #[cfg(unix)]
    #[test]
    fn ancestors_start_with_the_parent() {
        assert_eq!(
            ancestors(std::process::id()).first(),
            Some(&std::os::unix::process::parent_id())
        );
    }

    #[cfg(unix)]
    #[test]
    fn kill_verified_tree_refuses_wrong_birth_and_kills_descendants() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};
        // Once inside the test's own process group, once leading its own.
        for leader in [false, true] {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "sleep 60 & echo $!; wait"])
                .stdout(Stdio::piped());
            if leader {
                cmd.process_group(0);
            }
            let mut root = cmd.spawn().unwrap();
            let mut line = String::new();
            BufReader::new(root.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            let kid: u32 = line.trim().parse().unwrap();
            let birth = process_birth(root.id()).unwrap().unwrap();
            let kid_birth = process_birth(kid).unwrap().unwrap();
            assert_eq!(
                process_descendants(root.id(), &birth),
                Some(vec![ProcessRecord {
                    pid: kid,
                    birth: kid_birth.clone()
                }])
            );
            assert!(!kill_verified_tree(root.id(), "different-birth"));
            assert!(root.try_wait().unwrap().is_none());
            assert!(kill_verified_tree(root.id(), &birth));
            root.wait().unwrap();
            let end = Instant::now() + Duration::from_secs(5);
            while matches(kid, &kid_birth).unwrap_or(true) {
                assert!(
                    Instant::now() < end,
                    "descendant survived, leader: {leader}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    #[test]
    fn same_birth_matches_approximate_ticks() {
        assert!(same_birth("639313328597334684", "~639313328597334680"));
        assert!(same_birth("~10", "19"));
        assert!(!same_birth("~10", "20"));
        assert!(!same_birth("11", "12"));
        assert!(!same_birth("", ""));
    }

    #[cfg(windows)]
    #[test]
    fn check_match_system_pid_is_unknown_and_matches_errors() {
        if process_birth(4).is_ok() {
            return; // an elevated account, as on CI runners, can read the System process
        }
        assert_eq!(check_match(4, "1"), ProcessMatch::Unknown);
        assert!(matches(4, "1").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn kill_verified_tree_refuses_wrong_birth_and_kills_verified_descendants() {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        // Unrelated sibling process we own: must never be touched.
        let mut sibling = Command::new("node")
            .args(["-e", "setTimeout(() => {}, 30000)"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sibling node");

        // Parent that spawns a harmless grandchild and prints grandchild PID.
        let mut parent = Command::new("node")
            .args([
                "-e",
                "const {spawn}=require('child_process');\
                 const c=spawn(process.execPath,['-e','setTimeout(()=>{},30000)'],{stdio:'ignore'});\
                 console.log(c.pid);\
                 setTimeout(()=>{},30000);",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn parent node");

        let mut line = String::new();
        BufReader::new(parent.stdout.take().unwrap())
            .read_line(&mut line)
            .expect("read grandchild pid");
        let grandchild_pid: u32 = line.trim().parse().expect("parse grandchild pid");
        let parent_pid = parent.id();
        let parent_birth = process_birth(parent_pid)
            .expect("parent birth io")
            .expect("parent birth some");

        assert!(alive(parent_pid));
        assert!(alive(grandchild_pid));
        assert!(alive(sibling.id()));

        // Wrong birth stamp must be refused and leave both parent and grandchild alive.
        assert!(!kill_verified_tree(parent_pid, "1"));
        assert!(alive(parent_pid));
        assert!(alive(grandchild_pid));

        // Verified birth stamp must terminate both parent and grandchild, sparing sibling.
        assert!(kill_verified_tree(parent_pid, &parent_birth));
        let _ = parent.wait();
        let deadline = Instant::now() + Duration::from_secs(3);
        while (alive(parent_pid) || alive(grandchild_pid)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(!alive(parent_pid), "parent should be terminated");
        assert!(!alive(grandchild_pid), "grandchild should be terminated");
        assert!(alive(sibling.id()), "unrelated sibling must remain alive");

        let _ = sibling.kill();
        let _ = sibling.wait();
    }

    #[cfg(windows)]
    #[test]
    fn snapshot_processes_matches_own_pid_and_birth_ticks() {
        let me = std::process::id();
        let birth = process_birth(me)
            .expect("own birth io")
            .expect("own birth some");
        let entries = snapshot_processes().expect("atomic process snapshot");
        let entry = entries
            .iter()
            .find(|e| e.pid == me)
            .expect("snapshot contains current process");
        assert_eq!(entry.birth_ticks.to_string(), birth);
    }

    #[cfg(windows)]
    #[test]
    fn child_job_terminates_tree_and_spares_sibling() {
        use std::io::{BufRead, BufReader};
        use std::os::windows::io::AsRawHandle;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let mut sibling = Command::new("node")
            .args(["-e", "setTimeout(() => {}, 30000)"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sibling node");

        let mut parent = Command::new("node")
            .args([
                "-e",
                "setTimeout(() => {\
                   const {spawn}=require('child_process');\
                   const c=spawn(process.execPath,['-e','setTimeout(()=>{},30000)'],{stdio:'ignore'});\
                   console.log(c.pid);\
                 }, 50);\
                 setTimeout(()=>{},30000);",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn parent node");

        let job = ChildJob::attach_raw_handle(parent.as_raw_handle()).expect("attach job object");

        let mut line = String::new();
        BufReader::new(parent.stdout.take().unwrap())
            .read_line(&mut line)
            .expect("read grandchild pid");
        let grandchild_pid: u32 = line.trim().parse().expect("parse grandchild pid");
        let parent_pid = parent.id();

        assert!(alive(parent_pid));
        assert!(alive(grandchild_pid));
        assert!(job.terminate());
        let _ = parent.wait();
        let deadline = Instant::now() + Duration::from_secs(3);
        while (alive(parent_pid) || alive(grandchild_pid)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(!alive(parent_pid), "parent in job should be terminated");
        assert!(
            !alive(grandchild_pid),
            "grandchild in job should be terminated"
        );
        assert!(alive(sibling.id()), "unrelated sibling must remain alive");

        let _ = sibling.kill();
        let _ = sibling.wait();
    }
}
