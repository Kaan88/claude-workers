// The one-time move of an installation from before 4.0.0 to the names of 4.0.0, run by install.mjs. Nothing else
// in the bridge knows the old names: the server does not answer to them, read them or fall back to them.
// Every function takes the folders it works on, so the tests run it against a temporary home.
// Safe to run again: what is already moved or renamed is left as it is, and a file is written (after a backup
// beside it) only when its content changes.
import { execFileSync } from "node:child_process";
import { copyFileSync, cpSync, existsSync, mkdirSync, readFileSync, readdirSync, renameSync, rmSync, statSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { commandLines, instanceAlive, matches } from "./process-identity.mjs";

// ---- the names ----
export const SERVER = "workers";
export const OLD_SERVERS = ["opencode", "deepseek-flash"];
export const TOOLS = { opencode_run: "run", opencode_result: "result", opencode_cancel: "cancel", opencode_list: "list" };
// Old variable -> new one. OpenCode's own variables (OPENCODE_EXE, OPENCODE_CONFIG_DIR, OPENCODE_DB, ...) and
// CLAUDE_EXE, CODEX_EXE, CODEX_HOME, CLAUDE_CONFIG_DIR are not here: they keep their names.
export const VARIABLES = {
  OPENCODE_TASKS: "WORKERS_TASKS",
  OPENCODE_WAIT_SECONDS: "WORKERS_WAIT_SECONDS",
  OPENCODE_STATE_DIR: "WORKERS_STATE_DIR",
  OPENCODE_KEEP_DAYS: "WORKERS_KEEP_DAYS",
  OPENCODE_MAX_CONCURRENT: "WORKERS_MAX_CONCURRENT",
  OPENCODE_LOCAL_CONCURRENT: "WORKERS_LOCAL_CONCURRENT",
  OPENCODE_TIMEOUT_MS: "WORKERS_TIMEOUT_MS",
  OPENCODE_IDLE_MS: "WORKERS_IDLE_MS",
  OPENCODE_TOOL_IDLE_SECONDS: "WORKERS_TOOL_IDLE_SECONDS",
  OPENCODE_MAX_REPLY_CHARS: "WORKERS_MAX_REPLY_CHARS",
  OPENCODE_PROGRESS_MS: "WORKERS_PROGRESS_MS",
  OPENCODE_TASK_POLL_MS: "WORKERS_TASK_POLL_MS",
  OPENCODE_LOOK_AGAIN_MS: "WORKERS_LOOK_AGAIN_MS",
  OPENCODE_SHUTDOWN_MS: "WORKERS_SHUTDOWN_MS",
  OPENCODE_ALLOW_ANY: "WORKERS_ALLOW_ANY",
  OPENCODE_ALLOW_NESTED: "WORKERS_ALLOW_NESTED",
  OPENCODE_BRIDGE_WORKER: "WORKERS_INSIDE_WORKER",
  OPENCODE_BRIDGE_NO_MAIN: "WORKERS_NO_MAIN",
  OPENCODE_CLAUDE: "WORKERS_CLAUDE",
  OPENCODE_CODEX: "WORKERS_CODEX",
  BRIDGE_WORKERS_FILE: "WORKERS_FILE",
  CLAUDE_WORKERS_FILE: "WORKERS_CLAUDE_FILE",
  BRIDGE_JOB_HOME: "WORKERS_HOME",
  FLASH_BRIDGE_UPGRADE: "WORKERS_UPGRADE",
  // about OpenCode workers only
  OPENCODE_AGENT: "WORKERS_OPENCODE_AGENT",
  OPENCODE_READONLY_AGENT: "WORKERS_OPENCODE_READONLY_AGENT",
  OPENCODE_MODEL: "WORKERS_OPENCODE_MODEL",
  OPENCODE_MODEL_EXCLUDE: "WORKERS_OPENCODE_MODEL_EXCLUDE",
  OPENCODE_BLOCKLIST: "WORKERS_OPENCODE_BLOCKLIST",
  OPENCODE_INCLUDE_FREE: "WORKERS_OPENCODE_INCLUDE_FREE",
  OPENCODE_KEEP_OLD_MODELS: "WORKERS_OPENCODE_KEEP_OLD_MODELS",
  OPENCODE_PROBE_MS: "WORKERS_OPENCODE_PROBE_MS",
  OPENCODE_RESUMES: "WORKERS_OPENCODE_RESUMES",
  OPENCODE_RESUME_WAIT_MS: "WORKERS_OPENCODE_RESUME_WAIT_MS",
  BRIDGE_JOB_CONFIG_DIR: "WORKERS_OPENCODE_CONFIG_DIR",
  BRIDGE_SERVICE_IDLE_MS: "WORKERS_OPENCODE_SERVICE_IDLE_MS",
  BRIDGE_SERVICE_HUNG_MS: "WORKERS_OPENCODE_SERVICE_HUNG_MS",
  BRIDGE_STANDALONE_CHAIN_MS: "WORKERS_OPENCODE_STANDALONE_CHAIN_MS",
};
// Where an installation keeps its things, before and after: `home` is the user's home folder, `tmp` the temp folder.
export function layout(home, tmp) {
  const uid = typeof process.getuid === "function" ? [`-${process.getuid()}`] : [];
  return {
    oldSettings: join(home, ".config", "opencode-bridge"),
    settings: join(home, ".config", "claude-workers"),
    oldInstall: join(home, ".claude", "mcp-servers", "opencode-agent"),
    install: join(home, ".claude", "mcp-servers", "workers"),
    // where the temp folder is everyone's, a user's own state folder carries the user id (server.mjs)
    oldStates: ["", ...uid].map((tail) => join(tmp, `opencode-agent${tail}`)),
    standard: join(home, ".claude"),
  };
}

// ---- texts ----
const win = process.platform === "win32";
export const samePath = (a, b) => (win ? resolve(a).toLowerCase() === resolve(b).toLowerCase() : resolve(a) === resolve(b));
const literal = (s) => s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
// A folder as files spell it: as it is, with forward slashes, and with its backslashes doubled (inside JSON).
const spellings = (p) => [...new Set([p, p.replaceAll("\\", "/"), p.replaceAll("\\", "\\\\")])];
// `pairs` are [old folder, new folder]: every path in `text` that is the old folder or lies in it is moved.
export function repath(text, pairs) {
  for (const [from, to] of pairs) {
    const news = spellings(to);
    spellings(from).forEach((old, i) => {
      text = text.replace(new RegExp(`${literal(old)}(?![\\w.-])`, win ? "gi" : "g"), () => news[i] ?? news[0]);
    });
  }
  return text;
}
// The old server's tools as Claude named them: mcp__opencode__opencode_run -> mcp__workers__run, and the server
// alone (mcp__opencode, mcp__opencode__*) -> mcp__workers. Another server whose name only begins the same
// (mcp__opencode-x, mcp__opencode_y) is not this one.
const TOOL_NAME = /\bmcp__opencode(?:__opencode_(run|result|cancel|list)\b|(?=__)|(?![\w-]))/g;
export const renameTools = (text) => text.replace(TOOL_NAME, (_, tool) => (tool ? `mcp__${SERVER}__${tool}` : `mcp__${SERVER}`));
const MENTION = /\bopencode_(?:run|result|cancel|list)\b|\bmcp__opencode(?:(?=__)|(?![\w-]))/;
export function translateEnv(env, pairs = []) {
  const out = {};
  for (const [k, v] of Object.entries(env && typeof env === "object" ? env : {})) out[VARIABLES[k] || k] = typeof v === "string" ? repath(v, pairs) : v;
  return out;
}

// ---- files ----
const readJson = (file) => {
  try {
    return JSON.parse(readFileSync(file, "utf8").replace(/^﻿/, ""));
  } catch {
    return null;
  }
};
// A backup beside the file, then the new content in one step where the system allows it (Claude rewrites its own
// files while it runs: a reader must never find half of one).
function replaceFile(file, text, stamp) {
  copyFileSync(file, `${file}.bak-${stamp}`);
  const tmp = `${file}.${process.pid}.tmp`;
  try {
    writeFileSync(tmp, text);
    renameSync(tmp, file);
  } catch {
    rmSync(tmp, { force: true });
    writeFileSync(file, text);
  }
}

// ---- 1. is the old installation in use? ----
// The reasons not to migrate now, each a sentence; none when nothing of the old installation is at work. A live
// worker service and a live user of the worker profile are told as job-service.mjs tells them (a recorded process
// id with its creation time), a live owner of a job as server.mjs does (the id and its instance token), a
// supervisor by its command line. `processes` lists the command lines: async () => Map(pid -> text).
const JOB_FILE = /^job_[a-z0-9]+_\d+(?:-[a-z0-9-]+)?\.json$/;
export async function inUse({ settings = [], states = [], installs = [], processes = commandLines, now = Date.now() } = {}) {
  const reasons = [];
  for (const dir of settings) {
    const root = join(dir, "job-service");
    const gen = readJson(join(root, "generation.json"));
    if (await matches(gen).catch(() => false)) reasons.push(`the worker service of the old installation is running (process ${gen.pid})`);
    else if (gen?.spawning || (gen?.launch && now - gen.requested < 30000)) reasons.push("the worker service of the old installation is being started");
    let leases = [];
    try {
      leases = readdirSync(join(root, "clients")).filter((f) => !f.endsWith(".tmp"));
    } catch {
      // no worker profile there
    }
    for (const f of leases) {
      const rec = readJson(join(root, "clients", f));
      const holder = (await matches(rec).catch(() => false)) ? rec.pid : f.endsWith("-private") && (await matches(rec?.child).catch(() => false)) ? rec.child.pid : 0;
      if (holder) reasons.push(`a job or sign-in of the old installation is using its worker profile (process ${holder})`);
    }
  }
  for (const dir of states) {
    let names = [];
    try {
      names = readdirSync(dir);
    } catch {
      continue;
    }
    for (const f of names) {
      if (!JOB_FILE.test(f)) continue;
      const file = join(dir, f);
      try {
        // a job runs four hours at most: an older file is a record nobody finished, and its owner's id may be anyone's
        if (now - statSync(file).mtimeMs > 24 * 3600 * 1000) continue;
        const raw = readFileSync(file, "utf8");
        if (!/"status":"(running|queued)"/.test(raw)) continue;
        const s = JSON.parse(raw);
        if ((s.status === "running" || s.status === "queued") && instanceAlive(dir, s, 30000, now)) reasons.push(`job ${s.id} is ${s.status} (its server, process ${s.owner}, is alive)`);
      } catch {
        // being rewritten, or gone
      }
    }
  }
  if (installs.length) {
    for (const [pid, command] of await processes()) {
      if (pid !== process.pid && /supervisor\.mjs/.test(command) && installs.some((dir) => mentions(command, dir)))
        reasons.push(`the supervisor of the old installation's worker service is running (process ${pid})`);
    }
  }
  return reasons;
}
const mentions = (command, dir) => spellings(resolve(dir)).some((p) => (win ? command.toLowerCase().includes(p.toLowerCase()) : command.includes(p)));
// The processes started from a folder (a server, a supervisor, a sign-in), by their command lines.
export async function runningFrom(dir, processes = commandLines) {
  const out = [];
  for (const [pid, command] of await processes()) if (pid !== process.pid && /(?:\.mjs|workers-bridge(?:\.exe)?)/i.test(command) && mentions(command, dir)) out.push(pid);
  return out;
}

// ---- 2. the settings folder ----
// Moves the old folder to the new place when there is none yet, and moves the paths written inside its files with
// it. `pairs` are the folders that changed their names. Returns what happened: "moved", "both" (nothing is
// changed), "none" (no old folder) and the files whose paths were rewritten.
export function moveSettings({ from, to, pairs = [[from, to]] }) {
  if (!existsSync(from)) return { state: "none", rewritten: [] };
  if (existsSync(to)) return { state: "both", rewritten: [] };
  mkdirSync(dirname(to), { recursive: true });
  try {
    renameSync(from, to);
  } catch (e) {
    if (e.code !== "EXDEV") throw e;
    // another volume: copy, then remove what was copied
    cpSync(from, to, { recursive: true, errorOnExist: true });
    rmSync(from, { recursive: true, force: true });
  }
  return { state: "moved", rewritten: rewritePaths(to, pairs) };
}
// JSON files only (the contract, the worker list, the service's generated config): the databases keep what they hold.
export function rewritePaths(dir, pairs) {
  const changed = [];
  (function walk(folder, depth) {
    let entries = [];
    try {
      entries = readdirSync(folder, { withFileTypes: true });
    } catch {
      return;
    }
    for (const e of entries) {
      const file = join(folder, e.name);
      if (e.isDirectory()) {
        if (depth < 6 && !/^(node_modules|\.git|data)$/.test(e.name)) walk(file, depth + 1);
      } else if (e.isFile() && /\.jsonc?$/i.test(e.name) && statSync(file).size < 4 * 1024 * 1024) {
        const text = readFileSync(file, "utf8");
        const next = repath(text, pairs);
        if (next !== text) {
          writeFileSync(file, next);
          changed.push(file);
        }
      }
    }
  })(dir, 0);
  return changed;
}

// ---- 4. registrations ----
// One Claude configuration file (an account's .claude.json, or Claude Desktop's config): the entries of the old
// names go, at user scope and in every project's local scope, and "workers" is registered for `server`, with the
// old entry's variables under their new names. A project's choice to switch the server off moves to the new name.
// Returns { missing } or { error }, or { changed, removed: [...], carried: [...], notes: [...] }.
export function migrateRegistration(file, { node, server, command = node, args = [server], env = {}, pairs = [], stamp, desktop = false }) {
  // Claude Desktop is installed but has no config file yet: it gets one
  const fresh = desktop && !existsSync(file) && existsSync(dirname(file));
  if (!fresh && !existsSync(file)) return { missing: true };
  const text = fresh ? "{}\n" : readFileSync(file, "utf8");
  let c;
  try {
    c = JSON.parse(text.replace(/^﻿/, ""));
  } catch (e) {
    return { error: e.message };
  }
  if (!c || typeof c !== "object" || Array.isArray(c)) return { error: "not an object" };
  const before = JSON.stringify(c);
  const removed = [];
  const notes = [];
  const servers = c.mcpServers && typeof c.mcpServers === "object" ? c.mcpServers : (c.mcpServers = {});
  const old = OLD_SERVERS.map((n) => servers[n]).find((s) => s && typeof s === "object");
  for (const n of OLD_SERVERS)
    if (n in servers) {
      removed.push(`"${n}" (user scope)`);
      delete servers[n];
    }
  for (const [dir, p] of Object.entries(c.projects && typeof c.projects === "object" ? c.projects : {})) {
    if (!p || typeof p !== "object") continue;
    for (const n of OLD_SERVERS)
      if (p.mcpServers && typeof p.mcpServers === "object" && n in p.mcpServers) {
        const own = Object.keys(p.mcpServers[n]?.env || {});
        removed.push(`"${n}" (local scope of ${dir})`);
        // the values may be keys: only the names are said
        if (own.length) notes.push(`the entry "${n}" of project ${dir} had its own variables (${own.join(", ")}); they are not carried over: set them on "${SERVER}" if they are still wanted`);
        delete p.mcpServers[n];
      }
    if (Array.isArray(p.disabledMcpServers) && p.disabledMcpServers.some((n) => OLD_SERVERS.includes(n)))
      p.disabledMcpServers = [...new Set(p.disabledMcpServers.map((n) => (OLD_SERVERS.includes(n) ? SERVER : n)))];
  }
  const carried = translateEnv(old?.env, pairs);
  const cur = servers[SERVER] && typeof servers[SERVER] === "object" ? servers[SERVER] : null;
  servers[SERVER] = { ...(desktop ? {} : { type: "stdio" }), ...cur, command, args, env: { ...carried, ...cur?.env, ...env } };
  if (JSON.stringify(c) === before) return { changed: false, removed, carried: [], notes };
  if (fresh) writeFileSync(file, text);
  replaceFile(file, JSON.stringify(c, null, 2) + (text.endsWith("\n") ? "\n" : ""), stamp);
  return { changed: true, removed, carried: Object.keys(carried), notes };
}
// An account's own configuration file: for the standard folder it lies beside it, for any other inside it.
export const claudeJsonOf = (dir, standard) => (samePath(dir, standard) ? join(dirname(resolve(standard)), ".claude.json") : join(dir, ".claude.json"));
// The Claude account folders: the standard one, then those of the worker lists' `claudeAccounts`.
export function accountFolders(standard, ...workersFiles) {
  const out = [standard];
  for (const file of workersFiles) {
    const listed = readJson(file)?.claudeAccounts;
    for (const dir of Array.isArray(listed) ? listed : []) if (typeof dir === "string" && dir && !out.some((d) => samePath(d, dir))) out.push(dir);
  }
  return out;
}

// ---- 5. permission rules and prompts ----
// An account's settings.json and settings.local.json: the old tool names in permission rules, hook matchers and
// any other string become the new ones. The text is changed in place, so nothing else in the file moves.
export function migratePermissions(dir, stamp) {
  const changed = [];
  for (const name of ["settings.json", "settings.local.json"]) {
    const file = join(dir, name);
    let text;
    try {
      text = readFileSync(file, "utf8");
    } catch {
      continue;
    }
    const next = renameTools(text);
    if (next === text) continue;
    replaceFile(file, next, stamp);
    changed.push({ file, rules: text.match(TOOL_NAME).length });
  }
  return changed;
}
// The user's own prose and a project's own files are theirs to edit: the lines that name the old tools are only
// reported. An account's CLAUDE.md, agents, commands, rules and skills; a project's CLAUDE.md, settings and .mcp.json.
export function findMentions(files) {
  const found = [];
  for (const file of files) {
    let text;
    try {
      if (statSync(file).size > 2 * 1024 * 1024) continue;
      text = readFileSync(file, "utf8");
    } catch {
      continue;
    }
    const lines = [];
    text.split(/\r?\n/).forEach((line, i) => {
      if (MENTION.test(line)) lines.push({ line: i + 1, text: line.trim().slice(0, 160) });
    });
    if (/\.mcp\.json$/.test(file) && OLD_SERVERS.some((n) => readJson(file)?.mcpServers?.[n])) lines.push({ line: 0, text: `registers the server under its old name; rename the entry to "${SERVER}"` });
    if (lines.length) found.push({ file, lines });
  }
  return found;
}
const markdownIn = (dir) => {
  try {
    return readdirSync(dir).filter((f) => /\.md$/i.test(f)).map((f) => join(dir, f));
  } catch {
    return [];
  }
};
export function proseOf(account) {
  let skills = [];
  try {
    skills = readdirSync(join(account, "skills")).map((d) => join(account, "skills", d, "SKILL.md"));
  } catch {
    // no skills
  }
  return [join(account, "CLAUDE.md"), ...["agents", "commands", "rules", "output-styles"].flatMap((d) => markdownIn(join(account, d))), ...skills];
}
const projectFiles = (dir) => [join(dir, "CLAUDE.md"), join(dir, ".mcp.json"), join(dir, ".claude", "CLAUDE.md"), join(dir, ".claude", "settings.json"), join(dir, ".claude", "settings.local.json")];

// ---- 3. the old install folder ----
// Removed when nothing runs from it; left when a process still does, when this script itself runs from it, or
// when it is a git clone with changes of the user's own. Returns { state: "none" | "removed" | "left", why }.
export async function retireInstall({ dir, here, processes = commandLines }) {
  if (!existsSync(dir)) return { state: "none" };
  if (samePath(dir, here)) return { state: "left", why: "this setup ran from it" };
  const pids = await runningFrom(dir, processes);
  if (pids.length) return { state: "left", why: `${pids.length === 1 ? "process" : "processes"} ${pids.join(", ")} still run${pids.length === 1 ? "s" : ""} from it` };
  if (existsSync(join(dir, ".git")))
    try {
      if (execFileSync("git", ["-C", dir, "status", "--porcelain"], { encoding: "utf8", timeout: 20000, windowsHide: true, stdio: ["ignore", "pipe", "ignore"] }).trim())
        return { state: "left", why: "it is a git clone with local changes" };
    } catch {
      // no git: nothing says the folder was changed
    }
  try {
    rmSync(dir, { recursive: true, force: true });
  } catch (e) {
    return { state: "left", why: `it could not be removed (${e.code || e.message})` };
  }
  return existsSync(dir) ? { state: "left", why: "it could not be removed" } : { state: "removed" };
}

// ---- the whole migration ----
// home, tmp: the user's home and temp folders. here: the folder install.mjs runs from, which holds the bridge
// that gets registered; run from the old install folder, the bridge is copied to the new one and registered there.
// node: the Node executable. desktop: Claude Desktop's config file. env: variables every registration gets
// (OPENCODE_EXE when OpenCode is not on PATH). force: go on although the old installation is in use.
// Returns { refused: [...reasons] } and has changed nothing, or
// { summary: [...lines], server, registered: [...files], accounts: [...folders] }.
export async function migrate({ home, tmp, here, node = process.execPath, rust = false, desktop = "", env = {}, force = false, processes = commandLines, stamp = new Date().toISOString().replace(/[:.]/g, "-"), now = Date.now() }) {
  const at = layout(home, tmp);
  const fromOld = samePath(here, at.oldInstall);
  const targetDir = fromOld ? at.install : here;
  const server = join(targetDir, "server.mjs");
  const rustBin = join(targetDir, process.platform === "win32" ? "workers-bridge.exe" : "workers-bridge");
  const regCommand = rust ? rustBin : node;
  const regArgs = rust ? [] : [server];
  const regTarget = rust ? rustBin : server;
  const pairs = [
    [at.oldSettings, at.settings],
    [at.oldInstall, at.install],
  ];
  const standardJson = claudeJsonOf(at.standard, at.standard);
  // What the old registrations say about where the old installation lives: its folders, when they were moved.
  const oldEntries = [standardJson, desktop].flatMap((file) => OLD_SERVERS.map((n) => (file ? readJson(file)?.mcpServers?.[n] : null))).filter((s) => s && typeof s === "object");
  const oldDirs = (name, fallback) => [...new Set([...fallback, ...oldEntries.map((s) => s.env?.[name]).filter((v) => typeof v === "string" && v)])];
  const oldInstalls = [at.oldInstall, ...oldEntries.map((s) => (Array.isArray(s.args) ? s.args.find((a) => typeof a === "string" && /server\.mjs$/.test(a)) : "")).filter(Boolean).map((a) => dirname(a))]
    .filter((dir, i, all) => all.findIndex((d) => samePath(d, dir)) === i && (fromOld || !samePath(dir, here)) && !samePath(dir, at.install));
  const reasons = await inUse({ settings: oldDirs("BRIDGE_JOB_HOME", [at.oldSettings]), states: oldDirs("OPENCODE_STATE_DIR", at.oldStates), installs: oldInstalls, processes, now });
  if (reasons.length && !force) return { refused: reasons };

  const moved = [];
  const changed = [];
  const left = [];
  const todo = [];
  if (reasons.length) left.push(`the old installation was in use and WORKERS_MIGRATE_FORCE went on anyway: ${reasons.join("; ")}`);

  if (fromOld && !existsSync(server)) {
    cpSync(here, at.install, { recursive: true });
    moved.push(`${at.oldInstall} copied to ${at.install}`);
  }

  // 2. settings
  const settings = moveSettings({ from: at.oldSettings, to: at.settings, pairs });
  if (settings.state === "moved") {
    moved.push(`${at.oldSettings} -> ${at.settings}`);
    for (const file of settings.rewritten) changed.push(`${file}: paths into the old folders now point into the new ones`);
  } else if (settings.state === "both") {
    left.push(`${at.oldSettings}: ${at.settings} exists too, so nothing was moved and neither folder was changed. The bridge uses the new one; compare the two and delete the old one`);
  }

  // 4. registrations, in every account
  // the worker list of the settings folder, and one that a registration names instead (the variable's old name or new)
  const lists = [standardJson, desktop].flatMap((file) => [...OLD_SERVERS, SERVER].map((n) => (file ? readJson(file)?.mcpServers?.[n]?.env : null)));
  const named = lists.map((e) => e?.WORKERS_FILE || e?.BRIDGE_WORKERS_FILE).filter((v) => typeof v === "string" && v).map((v) => repath(v, pairs));
  const accounts = accountFolders(at.standard, join(at.settings, "workers.json"), ...named);
  const registered = [];
  const projects = new Set();
  for (const [file, isDesktop] of [...accounts.map((dir) => [claudeJsonOf(dir, at.standard), false]), ...(desktop ? [[desktop, true]] : [])]) {
    const r = migrateRegistration(file, { node, server, command: regCommand, args: regArgs, env, pairs, stamp, desktop: isDesktop });
    if (r.missing) continue;
    if (r.error) {
      left.push(`${file} could not be read as JSON (${r.error}): register "${SERVER}" there by hand`);
      continue;
    }
    registered.push(file);
    if (!isDesktop) for (const dir of Object.keys(readJson(file)?.projects || {})) projects.add(dir);
    if (r.changed)
      changed.push(
        `${file}: "${SERVER}" registered for ${regTarget}` +
          (r.removed.length ? `; removed ${r.removed.join(", ")}` : "") +
          (r.carried.length ? `; carried over ${r.carried.join(", ")}` : "") +
          ` (backup .bak-${stamp})`,
      );
    todo.push(...r.notes);
  }

  // 5. permission rules, and the prose that only gets reported
  for (const dir of accounts)
    for (const { file, rules } of migratePermissions(dir, stamp)) changed.push(`${file}: ${rules} mention${rules === 1 ? "" : "s"} of the old tool names renamed (backup .bak-${stamp})`);
  const prose = findMentions([...accounts.flatMap(proseOf), ...[...projects].flatMap(projectFiles)]);
  for (const { file, lines } of prose) {
    left.push(`${file} names the old tools and was not edited:`);
    for (const l of lines) left.push(`    ${l.line ? `line ${l.line}: ` : ""}${l.text}`);
  }
  if (prose.length) todo.push(`edit the files listed above: ${Object.entries(TOOLS).map(([a, b]) => `${a} -> ${b}`).join(", ")} (as Claude names them: mcp__opencode__opencode_run -> mcp__${SERVER}__run, and so on)`);

  // 3. the old install folder
  const retired = await retireInstall({ dir: at.oldInstall, here, processes });
  if (retired.state === "removed") moved.push(`${at.oldInstall} removed (the bridge is in ${dirname(server)})`);
  if (retired.state === "left") {
    left.push(`${at.oldInstall}: ${retired.why}`);
    todo.push(`delete ${at.oldInstall} once nothing runs from it`);
  }
  const still = [];
  for (const dir of oldInstalls) still.push(...(await runningFrom(dir, processes)));
  if (still.length) todo.push(`${still.length} process${still.length === 1 ? "" : "es"} of the old installation still run${still.length === 1 ? "s" : ""} (${[...new Set(still)].join(", ")}): close or restart the Claude sessions they belong to`);

  const did = moved.length || changed.length;
  if (did) todo.unshift(`restart every Claude Code session and fully quit and reopen Claude Desktop: open sessions still hold the old server, and the new tools are mcp__${SERVER}__run, mcp__${SERVER}__result, mcp__${SERVER}__cancel, mcp__${SERVER}__list`);
  const part = (title, lines) => (lines.length ? [title, ...lines.map((l) => (l.startsWith("    ") ? l : `  ${l}`))] : []);
  const summary = did || left.length || todo.length ? [...part("Moved:", moved), ...part("Changed:", changed), ...part("Left as it is:", left), ...part("For you to do:", todo)] : [];
  return { summary, server, registered, accounts };
}
