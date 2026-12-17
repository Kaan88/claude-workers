import { execFile, spawn } from "node:child_process";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { promisify } from "node:util";

const win = process.platform === "win32";
const run = promisify(execFile);
const sysEnv = Object.fromEntries(Object.entries(process.env).filter(([k]) => /^(path|systemroot|windir|temp|tmp|home|userprofile|psmodulepath)$/i.test(k)));
// A client may start the bridge with a cut-down environment: without SystemRoot this module would not even load.
const systemRoot = process.env.SystemRoot || process.env.windir || "C:\\Windows";
const ps = win && join(systemRoot, "System32/WindowsPowerShell/v1.0/powershell.exe");
const opts = { env: sysEnv, windowsHide: true, timeout: 8000 };
// A long-lived child that answers one line per line asked. It amortizes its startup across a
// burst of questions and exits on EOF (including abrupt bridge death) or after inactivity.
// Answers are positional, so a helper that fails or stops answering is dropped whole and every
// waiter gets "?".
function lineHelper(file, args, options = {}, timeout = 8000) {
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
