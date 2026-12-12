import { execFile, spawn } from "node:child_process";
import { randomBytes, timingSafeEqual } from "node:crypto";
import { readFileSync, readdirSync, readlinkSync, statSync } from "node:fs";
import { createConnection, createServer } from "node:net";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { promisify } from "node:util";

const win = process.platform === "win32";
const run = promisify(execFile);
const sysEnv = Object.fromEntries(Object.entries(process.env).filter(([k]) => /^(path|systemroot|windir|temp|tmp|home|userprofile|psmodulepath)$/i.test(k)));
// A client may start the bridge with a cut-down environment: without SystemRoot this module would not even load.
export const systemRoot = process.env.SystemRoot || process.env.windir || "C:\\Windows";
const ps = win && join(systemRoot, "System32/WindowsPowerShell/v1.0/powershell.exe");
const opts = { env: sysEnv, windowsHide: true, timeout: 8000 };
// Cache a promise, but never its failure: one bad probe must not fail every later caller.
export const memo = fn => { let p; return () => p ||= fn().catch(e => { p = null; throw e; }); };
// A long-lived child that answers one line per line asked. It amortizes its startup across a
// burst of questions and exits on EOF (including abrupt bridge death) or after inactivity.
// Answers are positional, so a helper that fails or stops answering is dropped whole and every
// waiter gets "?".
export function lineHelper(file, args, options = {}, timeout = 8000) {
  let query, idle;
  return line => {
    if (!query) {
      const proc = spawn(file, args, { ...options, stdio:["pipe","pipe","ignore"] });
      const waiting = [];
      const q = query = { proc, waiting, fail() {
        if (query === q) query = null;
        proc.kill();
        while (waiting.length) waiting.shift()("?");
      } };
      proc.on("error", q.fail); proc.stdin.on("error", q.fail); proc.on("close", q.fail);
      createInterface({input:proc.stdout}).on("line", l => waiting.shift()?.(l.trim()));
    }
    clearTimeout(idle);
    const q = query;
    q.proc.ref(); q.proc.stdout.ref(); q.proc.stdin.ref();
    return new Promise(resolve => {
      const timer = setTimeout(q.fail, timeout);
      q.waiting.push(value => { clearTimeout(timer); resolve(value); });
      q.proc.stdin.write(`${line}\n`);
    }).then(value => {
      if (!q.waiting.length && q === query) {
        clearTimeout(idle);
        idle = setTimeout(() => { query = null; q.proc.stdin.end(); }, 3000).unref();
        q.proc.unref(); q.proc.stdout.unref(); q.proc.stdin.unref();
      }
      return value;
    });
  };
}
// The helper sees only PIDs. Process.StartTime needs a handle this user may not get (another
// user's process, or an elevated one); CIM still knows such a process's creation time, to the
// microsecond: "~ticks". "-" is no such process, "x" one whose time nothing can tell.
const askBirth = win && lineHelper(ps, ["-NoProfile","-NonInteractive","-Command",
  `while ($null -ne ($line=[Console]::ReadLine())) { try { $id=[int]$line; $p=[Diagnostics.Process]::GetProcessById($id); try { $t=$p.StartTime.ToUniversalTime().Ticks; [Console]::WriteLine($t) } catch { $c=Get-CimInstance Win32_Process -Filter "ProcessId=$id" -Property CreationDate -ErrorAction Stop; if ($null -eq $c) { [Console]::WriteLine('-') } elseif ($null -eq $c.CreationDate) { [Console]::WriteLine('x') } else { [Console]::WriteLine('~' + $c.CreationDate.ToUniversalTime().Ticks) } } finally { $p.Dispose() } } catch [ArgumentException] { [Console]::WriteLine('-') } catch { [Console]::WriteLine('?') } }`],
  { ...opts, timeout: 0 });
async function windowsBirth(pid) {
  const value = await askBirth(pid);
  // A process nobody can date is not one this bridge started.
  if (value === "-" || value === "x") return null;
  if (!/^~?\d+$/.test(value)) throw Error("Cannot verify worker process creation time.");
  return value;
}
export async function birth(pid) {
  if (!Number.isSafeInteger(pid) || pid < 1) return null;
  try { process.kill(pid, 0); } catch (e) { if (e.code === "ESRCH") return null; }
  if (win) return windowsBirth(pid);
  if (process.platform === "linux") {
    try {
      const stat = readFileSync(`/proc/${pid}/stat`, "utf8");
      const fields=stat.slice(stat.lastIndexOf(")")+2).split(" ");
      if (fields[0]==="Z" || fields[0]==="X") return null;
      return readFileSync("/proc/sys/kernel/random/boot_id","utf8").trim()+":"+fields[19];
    } catch (e) { if (e.code === "ENOENT") return null; throw e; }
  }
  try { return (await run("ps", ["-o","lstart=","-p",String(pid)],opts)).stdout.trim() || null; }
  catch (e) { if (e.code === 1) return null; throw Error("Cannot verify worker process creation time."); }
}
// An approximate ("~", microseconds) time equals an exact one that truncates to it.
const coarse = stamp => stamp.replace(/^~/, "").slice(0, -1);
export const sameBirth = (a, b) => !!a && !!b && (a === b ||
  ((a[0] === "~" || b[0] === "~") && /^~?\d+$/.test(a) && /^~?\d+$/.test(b) && coarse(a) === coarse(b)));
export async function matches(record) {
  return !!record?.birth && sameBirth(await birth(record.pid), record.birth);
}

// Capture the process tree before an interrupt lets its root exit. A missing or replaced root yields null.
// An empty array confirms that the root was present without descendants.
export async function processDescendants(root) {
  if (!root.birth) return null;
  const listOpts = { ...opts, timeout: 3000, maxBuffer: 16 * 1024 * 1024 };
  let entries;
  if (process.platform === "linux") {
    const boot = readFileSync("/proc/sys/kernel/random/boot_id", "utf8").trim();
    entries = readdirSync("/proc").filter((name) => /^\d+$/.test(name)).flatMap((id) => {
      try {
        const stat = readFileSync(`/proc/${id}/stat`, "utf8");
        const fields = stat.slice(stat.lastIndexOf(")") + 2).split(" ");
        if (fields[0] === "Z" || fields[0] === "X") return [];
        return [{ pid: Number(id), parent: Number(fields[1]), date: Number(fields[19]), birth: `${boot}:${fields[19]}` }];
      } catch { return []; }
    });
  } else {
    const { stdout } = win
      ? await run(ps, ["-NoProfile", "-NonInteractive", "-Command",
        "Get-CimInstance Win32_Process -Property ProcessId,ParentProcessId,CreationDate | ForEach-Object { if ($_.CreationDate) { '{0} {1} {2}' -f $_.ProcessId,$_.ParentProcessId,$_.CreationDate.ToUniversalTime().Ticks } }"], listOpts)
      : await run("ps", ["-axo", "pid=,ppid=,lstart="], listOpts);
    entries = stdout.trim().split(/\r?\n/).flatMap((line) => {
      const match = /^(\d+)\s+(\d+)\s+(.+)$/.exec(line.trim());
      return match ? [{ pid: Number(match[1]), parent: Number(match[2]),
        date: win ? BigInt(match[3]) : new Date(match[3]).getTime(), birth: win ? `~${match[3]}` : match[3] }] : [];
    });
  }
  const parent = entries.find((entry) => entry.pid === root.pid);
  if (!parent || !sameBirth(parent.birth, root.birth)) return null;
  const tree = [parent];
  const seen = new Set([parent.pid]);
  for (const node of tree) {
    for (const entry of entries) {
      if (entry.parent !== node.pid || seen.has(entry.pid) || !(entry.date >= node.date)) continue;
      seen.add(entry.pid);
      tree.push(entry);
    }
  }
  return tree.slice(1);
}
async function commandLine(pid) {
  if (win) return (await run(ps,["-NoProfile","-NonInteractive","-Command",
    `(Get-CimInstance Win32_Process -Filter 'ProcessId=${Number(pid)}').CommandLine`],opts)).stdout;
  if (process.platform==="linux") return readFileSync(`/proc/${pid}/cmdline`,"utf8").replaceAll("\0"," ");
  return (await run("ps",["-o","command=","-p",String(pid)],opts)).stdout;
}
// The process ids above `pid`, nearest first: its parent, that one's parent, and so on. One listing of the
// process table answers it. A "parent" created after its child is a reused id, not an ancestor: the walk ends
// there. An empty list when the table can't be read.
export async function ancestors(pid = process.pid) {
  const table = new Map(); // pid -> [parent pid, creation time or 0]
  try {
    if (win) {
      const { stdout } = await run(ps, ["-NoProfile","-NonInteractive","-Command",
        "Get-CimInstance Win32_Process -Property ProcessId,ParentProcessId,CreationDate | ForEach-Object { '{0} {1} {2}' -f $_.ProcessId,$_.ParentProcessId,$(if ($_.CreationDate) { $_.CreationDate.Ticks } else { 0 }) }"],
        { ...opts, timeout: 15000, maxBuffer: 16 * 1024 * 1024 });
      for (const line of stdout.split(/\r?\n/)) {
        const [id, parent, born] = line.trim().split(/\s+/).map(Number);
        if (id) table.set(id, [parent || 0, born || 0]);
      }
    } else if (process.platform === "linux") {
      for (let id = pid, n = 0; id > 0 && n < 64 && !table.has(id); n++) {
        const stat = readFileSync(`/proc/${id}/stat`, "utf8");
        const fields = stat.slice(stat.lastIndexOf(")") + 2).split(" ");
        table.set(id, [Number(fields[1]) || 0, Number(fields[19]) || 0]);
        id = Number(fields[1]) || 0;
      }
    } else {
      const { stdout } = await run("ps", ["-axo", "pid=,ppid="], { ...opts, maxBuffer: 16 * 1024 * 1024 });
      for (const line of stdout.split("\n")) {
        const [id, parent] = line.trim().split(/\s+/).map(Number);
        if (id) table.set(id, [parent || 0, 0]);
      }
    }
  } catch {
    // an unreadable entry ends the walk where it is
  }
  const out = [];
  for (let id = pid; out.length < 64; ) {
    const [parent, born] = table.get(id) || [];
    const above = table.get(parent);
    if (!parent || parent === id || out.includes(parent) || !above || (born && above[1] && above[1] > born)) break;
    out.push(parent);
    id = parent;
  }
  return out;
}
// A process id that answers a signal (EPERM: it is there, and someone else's). It says nothing of whose it is.
export function alive(pid) {
  if (!pid) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch (e) {
    return e.code === "EPERM";
  }
}
// Whether the server a job belongs to is still there. A job names its server's process id (`owner`) and the token
// (`instance`) that server keeps in <state>/instances/<pid> and touches every few seconds: the id alone may be
// another program's by now. A job from before the tokens is judged by the id.
export function instanceAlive(stateDir, s, staleMs, now = Date.now()) {
  if (!alive(s?.owner)) return false;
  if (!s.instance) return true;
  try {
    const p = join(stateDir, "instances", String(s.owner));
    return readFileSync(p, "utf8") === s.instance && now - statSync(p).mtimeMs <= staleMs;
  } catch {
    return false;
  }
}
// The command line of every process, by id: one listing of the process table. Empty when it can't be read.
export async function commandLines() {
  const out = new Map();
  try {
    if (win) {
      const { stdout } = await run(ps, ["-NoProfile","-NonInteractive","-Command",
        "Get-CimInstance Win32_Process -Property ProcessId,CommandLine | ForEach-Object { '{0} {1}' -f $_.ProcessId,$_.CommandLine }"],
        { ...opts, timeout: 20000, maxBuffer: 64 * 1024 * 1024 });
      for (const line of stdout.split(/\r?\n/)) {
        const m = /^(\d+) (.+)$/.exec(line.trim());
        if (m) out.set(Number(m[1]), m[2]);
      }
    } else if (process.platform === "linux") {
      for (const id of readdirSync("/proc")) {
        if (!/^\d+$/.test(id)) continue;
        try { out.set(Number(id), readFileSync("/proc/" + id + "/cmdline", "utf8").replaceAll("\0", " ").trim()); } catch { /* gone, or not ours to read */ }
      }
    } else {
      const { stdout } = await run("ps", ["-axo", "pid=,command="], { ...opts, maxBuffer: 16 * 1024 * 1024 });
      for (const line of stdout.split("\n")) {
        const m = /^(\d+) (.+)$/.exec(line.trim());
        if (m) out.set(Number(m[1]), m[2]);
      }
    }
  } catch {
    // nothing can be said
  }
  return out;
}
// A 3.4.0 bridge left only an empty lease named after its PID. Tell a live one from a reused PID.
export async function legacyBridge(pid) {
  try {
    return !!await birth(pid) && /(^|[\\/\s"'])(server|bridge-auth)\.mjs(["'\s]|$)/.test(await commandLine(pid));
  } catch { return false; }
}
// Only used for unversioned (3.4.0) manifests: distinguish an old server
// that must drain from a reused PID/port. Never adopt it or send its password.
export async function legacyWorker(pid, port) {
  if (!await ownsPort(pid,port)) return false;
  const cmd=await commandLine(pid);
  return new RegExp(`\\sserve\\s+--service\\s+--hostname\\s+127\\.0\\.0\\.1\\s+--port\\s+${port}$`).test(cmd.replaceAll('"',"").trim());
}
export async function ownsPort(pid, port, peerPort) {
  if (!Number.isSafeInteger(pid) || !Number.isInteger(port) || port < 1 || port > 65535) return false;
  if (win) {
    // A busy machine's connection table passes execFile's default 1 MB.
    const {stdout} = await run(join(systemRoot,"System32/netstat.exe"), ["-ano","-p","tcp"],{...opts,maxBuffer:64*1024*1024});
    return stdout.split("\n").some(l => {
      const [proto, local, peer,, owner] = l.trim().split(/\s+/);
      return proto === "TCP" && local === `127.0.0.1:${port}` &&
        peer === (peerPort ? `127.0.0.1:${peerPort}` : "0.0.0.0:0") && Number(owner) === pid;
    });
  }
  if (process.platform === "linux") {
    const addr = p=>"0100007F:"+p.toString(16).padStart(4,"0").toUpperCase();
    const inode = readFileSync("/proc/net/tcp","utf8").split("\n").map(l=>l.trim().split(/\s+/))
      .find(c=>c[1]===addr(port) && (peerPort ? c[3]==="01" && c[2]===addr(peerPort) : c[3]==="0A"))?.[9];
    return !!inode && readdirSync(`/proc/${pid}/fd`).some(f=>{
      try { return readlinkSync(`/proc/${pid}/fd/${f}`) === `socket:[${inode}]`; } catch { return false; }
    });
  }
  try {
    const state=peerPort ? "ESTABLISHED" : "LISTEN";
    const {stdout}=await run("lsof",["-nP","-a","-p",String(pid),`-iTCP@127.0.0.1:${port}`,`-sTCP:${state}`,"-Fn"],opts);
    return stdout.split("\n").includes(`n127.0.0.1:${port}`+(peerPort?`->127.0.0.1:${peerPort}`:""));
  }
  catch { return false; }
}

// Win32_Process.Create runs in WMI's process tree, outside the calling host's kill-on-close job.
// PowerShell is given only the command line, the folder and the system variables, as raw text
// that no cmdlet touches (module logging records what cmdlets are given). The real environment,
// provider keys included, goes from this process straight to the new one over loopback: once,
// and only for a one-time token.
export const launchRequest = (script, args, cwd) => [
  [process.execPath,script,...args].map(s=>`"${s.replace(/(\\*)"/g,'$1$1\\"').replace(/(\\+)$/,'$1$1')}"`).join(" "),
  cwd, ...Object.entries(sysEnv).map(([k,v])=>`${k}=${v}`)].join("\0");
export async function offerEnvironment(env, timeout = 20000) {
  const token = randomBytes(32).toString("hex");
  let served = false, done;
  const taken = new Promise(ok => { done = ok; });
  const server = createServer(socket => {
    let got = "";
    socket.setEncoding("utf8"); socket.on("error",()=>{});
    socket.on("data", chunk => {
      got += chunk;
      if (got.length > token.length + 2) return socket.destroy();
      if (!got.endsWith("\n")) return;
      const sent = Buffer.from(got.trim());
      if (served || sent.length !== token.length || !timingSafeEqual(sent, Buffer.from(token))) return socket.destroy();
      served = true;
      socket.end(JSON.stringify(env), () => done(true));
    });
  });
  await new Promise((ok,fail)=>server.once("error",fail).listen({host:"127.0.0.1",port:0,exclusive:true},ok));
  const timer = setTimeout(() => done(false), timeout);
  return { port: server.address().port, token, taken, close() { clearTimeout(timer); done(false); server.close(); } };
}
export async function takeEnvironment(port, token) {
  const socket = createConnection({host:"127.0.0.1",port:Number(port)});
  socket.setEncoding("utf8");
  let text = "";
  await new Promise((ok,fail)=>{
    socket.on("error",fail).on("data",d=>{text+=d;}).on("end",ok).on("connect",()=>socket.write(token+"\n"));
  });
  const env = JSON.parse(text);
  for (const k of Object.keys(process.env)) delete process.env[k];
  Object.assign(process.env, env);
}
export async function independentNode(script, args, cwd, env) {
  if (!win) {
    const p = spawn(process.execPath,[script,...args],{cwd,env,stdio:"ignore",detached:true});
    await new Promise((ok,fail)=>p.once("spawn",ok).once("error",fail)); p.unref(); return;
  }
  const offer = await offerEnvironment(env);
  try {
    const code = `$ErrorActionPreference='Stop';[Console]::InputEncoding=[Text.UTF8Encoding]::new($false);$p=[Console]::In.ReadToEnd().Split([char]0);$s=([wmiclass]'Win32_ProcessStartup').CreateInstance();$s.ShowWindow=0;$s.EnvironmentVariables=[string[]]($p[2..($p.Length-1)]);$r=([wmiclass]'Win32_Process').Create($p[0],$p[1],$s);if($r.ReturnValue -ne 0){exit 1}`;
    const p = spawn(ps,["-NoProfile","-NonInteractive","-Command",code],{...opts,timeout:20000,stdio:["pipe","ignore","ignore"]});
    const done = new Promise((ok,fail)=>{p.on("error",fail); p.stdin.on("error",fail); p.on("exit",c=>c===0?ok():fail(Error("Cannot launch independent worker service.")));});
    p.stdin.end(launchRequest(script,[...args,String(offer.port),offer.token],cwd));
    await done;
    if (!await offer.taken) throw Error("Cannot launch independent worker service.");
  } finally { offer.close(); }
}
