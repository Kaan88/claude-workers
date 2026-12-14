use std::io;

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

/// Checks whether a live process matches a recorded birth stamp.
pub fn matches(pid: u32, expected_birth: &str) -> io::Result<bool> {
    if pid == 0 || expected_birth.is_empty() {
        return Ok(false);
    }
    match process_birth(pid) {
        Ok(Some(actual)) => Ok(same_birth(&actual, expected_birth)),
        Ok(None) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Ok(false),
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
pub fn ancestors(_pid: u32) -> Vec<u32> {
    Vec::new()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessRecord {
    pub pid: u32,
    pub birth: String,
}

/// Captures verified descendants of `(root_pid, root_birth)` before an interrupt lets its root exit.
/// Returns `None` if the root is missing or its birth stamp does not match; returns `Some(vec![])`
/// when the root is present with no descendants.
/// Matches `process-identity.mjs:processDescendants`.
#[cfg(windows)]
pub fn process_descendants(root_pid: u32, root_birth: &str) -> Option<Vec<ProcessRecord>> {
    use std::collections::{HashMap, HashSet};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
        System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        },
    };
    if root_pid == 0 || root_birth.is_empty() {
        return None;
    }
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut exists = HashSet::new();
    // SAFETY: Snapshot handle is checked and closed; entry.dwSize is initialized.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                exists.insert(entry.th32ProcessID);
                children
                    .entry(entry.th32ParentProcessID)
                    .or_default()
                    .push(entry.th32ProcessID);
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    if !exists.contains(&root_pid) {
        return None;
    }
    let actual_root_birth = process_birth(root_pid).ok()??;
    if !same_birth(&actual_root_birth, root_birth) {
        return None;
    }
    let parse_ticks = |b: &str| -> u64 { b.trim_start_matches('~').parse::<u64>().unwrap_or(0) };
    let root_ticks = parse_ticks(&actual_root_birth);

    let mut queue: Vec<(u32, String, u64)> = vec![(root_pid, actual_root_birth, root_ticks)];
    let mut seen: HashSet<u32> = HashSet::new();
    seen.insert(root_pid);
    let mut idx = 0;
    while idx < queue.len() {
        let (parent_pid, _, parent_ticks) = queue[idx].clone();
        idx += 1;
        if let Some(kids) = children.get(&parent_pid) {
            for &kid in kids {
                if seen.contains(&kid) {
                    continue;
                }
                let Ok(Some(kid_birth)) = process_birth(kid) else {
                    continue;
                };
                let kid_ticks = parse_ticks(&kid_birth);
                if kid_ticks < parent_ticks {
                    continue;
                }
                seen.insert(kid);
                queue.push((kid, kid_birth, kid_ticks));
            }
        }
    }
    Some(
        queue
            .into_iter()
            .skip(1)
            .map(|(pid, birth, _)| ProcessRecord { pid, birth })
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
    let root = entries.iter().find(|e| e.0 == root_pid)?;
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
pub fn process_descendants(_root_pid: u32, _root_birth: &str) -> Option<Vec<ProcessRecord>> {
    None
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
    let max_rows = (buf.len().saturating_sub(header_offset)) / std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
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
    if process_birth(pid).ok().flatten().is_none() {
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
    fn same_birth_matches_approximate_ticks() {
        assert!(same_birth("639313328597334684", "~639313328597334680"));
        assert!(same_birth("~10", "19"));
        assert!(!same_birth("~10", "20"));
        assert!(!same_birth("11", "12"));
        assert!(!same_birth("", ""));
    }

    #[cfg(windows)]
    #[test]
    fn matches_system_pid_returns_false_not_error() {
        assert_eq!(matches(4, "1").unwrap(), false);
    }
}
