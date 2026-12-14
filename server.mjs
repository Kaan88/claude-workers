#!/usr/bin/env node
// Minimal stdio MCP server: hands a task to one of the user's workers (an OpenCode agent, by running
// `opencode run --agent <agent>`, Claude Code, Codex or Antigravity). No dependencies.
//
// Jobs are shared between server instances through a state folder (WORKERS_STATE_DIR, default
// <tmp>/claude-workers): every job writes <id>.json (status, session, progress, the capped reply) and
// <id>.jsonl (OpenCode's raw event stream). Any instance can answer, list or cancel any job, and a reply
// never carries the raw log: a timed-out or failed job returns a short summary plus the log's path.
//
// The models, their real effort levels (OpenCode "variants") and the agents are read from OpenCode when the
// server starts (`opencode api model.list` / `agent.list`), cached per project folder, and written compactly
// into the tool description; Claude is told (tools/list_changed) when a refresh changes them.
import { execFile, execFileSync, spawn } from "node:child_process";
import { createHash, randomBytes, randomUUID } from "node:crypto";
import { chmodSync, createWriteStream, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, realpathSync, renameSync, rmSync, statSync, unlinkSync, utimesSync, watchFile, writeFileSync } from "node:fs";
import * as profile from "./job-service.mjs";
import { antigravityQuota, claudeQuota, codexQuota, quotaPlan, quotaStore, quotaText, tightestQuota } from "./quota.mjs";
import { alive, ancestors, birth, instanceAlive, matches, ownsPort, processDescendants } from "./process-identity.mjs";
import { fileURLToPath } from "node:url";
export { withoutMagic, workerOpenCodeConfig, resolveOpenCodeCaps } from "./job-service.mjs";
import { AGY_EFFORTS, CLAUDE_ALIASES, CLAUDE_EFFORTS, CODEX_EFFORTS, CODEX_MODEL, DEFAULT_AGENT, LEGACY_WORKERS_FILE, computeContextCap, effectiveMaxContext, formatTokens, implicitWorkers, parseMaxContextInput, workerSettings } from "./worker-config.mjs";
export { readWorker, computeContextCap, effectiveMaxContext, formatTokens, parseMaxContextInput, workerSettings } from "./worker-config.mjs";
import { createInterface } from "node:readline";
import { freemem, homedir, tmpdir } from "node:os";
import { delimiter, dirname, isAbsolute, join, resolve } from "node:path";

const OPENCODE_EXE = profile.findOpencode();

// Claude Code's own CLI as a second kind of worker: model "claude-code/<alias>" runs `claude -p`.
function findClaude() {
  // the switch comes first: "off" holds whatever else is set
  if (process.env.WORKERS_CLAUDE === "0") return "";
  if (process.env.CLAUDE_EXE) return process.env.CLAUDE_EXE;
  const names = process.platform === "win32" ? ["claude.exe"] : ["claude"];
  const dirs = [...(process.env.PATH || "").split(delimiter), join(homedir(), ".local", "bin"), join(homedir(), ".claude", "local")];
  for (const dir of dirs) for (const n of names) if (dir && existsSync(join(dir, n))) return join(dir, n);
  return "";
}
const CLAUDE_EXE = findClaude();
const CLAUDE_PROVIDER = "claude-code";
const CLAUDE_MODELS = CLAUDE_EXE
  ? CLAUDE_ALIASES.map((id) => ({ ref: `${CLAUDE_PROVIDER}/${id}`, provider: CLAUDE_PROVIDER, id, efforts: CLAUDE_EFFORTS, free: false, local: false }))
  : [];
// Claude and Codex sessions are UUIDs, OpenCode's start with "ses_": a session alone says whether OpenCode or one
// of the two CLIs continues it (which of the two, the job that started it remembers).
const CLAUDE_SESSION = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

// OpenAI's Codex CLI as a third kind of worker: a local app-server on the user's ChatGPT plan or API key.
function findCodex() {
  if (process.env.WORKERS_CODEX === "0") return "";
  if (process.env.CODEX_EXE) return process.env.CODEX_EXE;
  // a .cmd shim (npm on Windows) can't be spawned directly: CODEX_EXE names the real executable then
  const name = process.platform === "win32" ? "codex.exe" : "codex";
  const dirs = [...(process.env.PATH || "").split(delimiter), join(homedir(), ".local", "bin")];
  if (process.env.LOCALAPPDATA) dirs.push(join(process.env.LOCALAPPDATA, "Programs", "OpenAI", "Codex", "bin"));
  for (const dir of dirs) if (dir && existsSync(join(dir, name))) return join(dir, name);
  return "";
}
const CODEX_EXE = findCodex();
const CODEX_PROVIDER = "codex";
const AGY_PROVIDER = "antigravity";
const AGY_MISSING = "the Antigravity CLI (agy) was not found; set AGY_EXE";
const AGY_SIGN_IN = "Antigravity authentication required; run agy once in a terminal to sign in";
function findAgy() {
  const name = process.platform === "win32" ? "agy.exe" : "agy";
  const dirs = (process.env.PATH || "").split(delimiter).filter(Boolean);
  const candidates = process.env.AGY_EXE
    ? [process.env.AGY_EXE, ...dirs.map(dir => join(dir, process.env.AGY_EXE))]
    : dirs.map(dir => join(dir, name));
  if (!process.env.AGY_EXE && process.platform === "win32" && process.env.LOCALAPPDATA)
    candidates.push(join(process.env.LOCALAPPDATA, "agy", "bin", name));
  const file = candidates.find(candidate => {
    try { return statSync(candidate).isFile(); } catch { return false; }
  });
  return file && resolve(file);
}
const AGY_EXE = findAgy();
// Where Codex keeps what it is signed in to, its sessions and the images it generates.
const codexHome = () => process.env.CODEX_HOME || join(homedir(), ".codex");
const IMAGE_FILE = /\.(png|jpe?g|gif|webp)$/i;
let codexCacheMemo = { key: "", windows: new Map() };
function codexModelsCache(home = codexHome()) {
  const file = join(home, "models_cache.json");
  const key = `${file}:${mtimeOf(file)}`;
  if (key === codexCacheMemo.key) return codexCacheMemo.windows;
  const windows = new Map();
  try {
    const raw = JSON.parse(readFileSync(file, "utf8"));
    for (const m of Array.isArray(raw?.models) ? raw.models : []) {
      const slug = typeof m?.slug === "string" ? m.slug.trim() : "";
      const ctx = m?.context_window;
      if (slug && typeof ctx === "number" && Number.isInteger(ctx) && ctx > 0)
        windows.set(slug.toLowerCase(), ctx);
    }
  } catch { /* missing or unreadable models_cache.json */ }
  codexCacheMemo = { key, windows };
  return windows;
}
let codexConfigMemo = { key: "", model: "" };
function codexDefaultModel(home = codexHome()) {
  const file = join(home, "config.toml");
  const key = `${file}:${mtimeOf(file)}`;
  if (key === codexConfigMemo.key) return codexConfigMemo.model;
  let model = "";
  try {
    for (const rawLine of readFileSync(file, "utf8").split(/\r?\n/)) {
      const line = rawLine.replace(/#.*$/, "").trim();
      if (!line) continue;
      if (line.startsWith("[")) break;
      const m = /^model\s*=\s*"([^"]+)"/.exec(line) || /^model\s*=\s*'([^']+)'/.exec(line);
      if (m) { model = m[1].trim(); break; }
    }
  } catch { /* missing or unreadable config.toml */ }
  codexConfigMemo = { key, model };
  return model;
}
export function codexModelWindow(model, home = codexHome()) {
  const id = String(model || "").trim() || codexDefaultModel(home);
  return id ? (codexModelsCache(home).get(id.toLowerCase()) ?? null) : null;
}

// ---- workers: the one list of what a caller may run ----
// A caller (Claude) sees and can run only the workers the user set up, each picked by name with `worker`. A worker
// runs an OpenCode agent, Claude Code itself, or the Codex CLI ({ "runs": "codex", "model": "gpt-6.2-sol" }). The list is ~/.config/claude-workers/workers.json
// (WORKERS_FILE), edited with workers.mjs or on the Claude Workers app's Workers page:
// { "default": "deepseek-flash", "workers": {
//     "deepseek-flash": { "runs": "opencode", "agent": "deepseek-flash", "effort": "high", "description": "…" },
//     "cc-reviewer":    { "runs": "claude", "model": "opus", "effort": "high", "readOnly": true, "instructions": "…" } } }
// An OpenCode worker may also name a `model` (provider/id) to run its agent on. While the file does not exist the
// list is one OpenCode worker for the default agent plus the older Claude workers file (~/.claude/claude-workers.json),
// so an install from before the list keeps working. WORKERS_ALLOW_ANY=1 brings back the older behaviour, where
// any OpenCode agent or model can be asked for with `agent` and `model`.
const ALLOW_ANY = process.env.WORKERS_ALLOW_ANY === "1";
const WORKERS_FILE = profile.workerFile;
const mtimeOf = (file) => {
  try {
    return statSync(file).mtimeMs;
  } catch {
    return 0;
  }
};
let workersCache = { key: "", ...workerSettings({}) };
function workerSet() {
  const mtime = mtimeOf(WORKERS_FILE);
  const legacy = mtime ? 0 : mtimeOf(LEGACY_WORKERS_FILE);
  const key = `${mtime}:${legacy}`;
  if (key === workersCache.key) return workersCache;
  try {
    const raw = mtime ? JSON.parse(readFileSync(WORKERS_FILE, "utf8")) : implicitWorkers();
    workersCache = { key, ...workerSettings(raw) };
  } catch {
    // Keep the last good list while a hand-edited file is invalid.
    workersCache = { ...workersCache, key };
  }
  return workersCache;
}
// The Claude Code workers alone, by name (what `agent` could name before there was one list).
const workers = () => (CLAUDE_EXE ? Object.fromEntries(Object.entries(workerSet().list).filter(([, w]) => w.runs === "claude")) : {});
// `_w` is the worker a call was resolved to; without it (WORKERS_ALLOW_ANY) the arguments say what runs.
const codexWorkers = () => (CODEX_EXE ? Object.fromEntries(Object.entries(workerSet().list).filter(([, w]) => w.runs === "codex")) : {});
const agyWorker = (name) => workerSet().list[name]?.runs === AGY_PROVIDER ? workerSet().list[name] : undefined;
const agyRef = (worker) => AGY_PROVIDER + "/" + (worker?.model || "default");
const agyModel = (ref) => {
  const model = String(ref || "").slice(AGY_PROVIDER.length + 1);
  return model === "default" ? "" : model;
};
const runnerFromModel = (model) => {
  const provider = String(model || "").split("/")[0];
  return provider === AGY_PROVIDER ? AGY_PROVIDER : provider === CODEX_PROVIDER ? "codex" : provider === CLAUDE_PROVIDER ? "claude" : "opencode";
};
// An unrecorded UUID defaults to Claude Code unless the caller specifies a runner.
function kindOf(a) {
  if (a._w) return a._w.runs;
  const runner = runnerFromModel(a.model);
  if (runner !== "opencode") return runner;
  if (a.agent && agyWorker(a.agent)) return AGY_PROVIDER;
  if (a.agent && codexWorkers()[a.agent]) return "codex";
  if (a.agent && workers()[a.agent]) return "claude";
  if (!CLAUDE_SESSION.test(String(a.session || ""))) return "opencode";
  return sessionRunner(a.session) || "claude";
}
const isClaudeJob = (a) => kindOf(a) === "claude";
// The model a Codex worker or call names, without the "codex/" prefix; "" is the one Codex's config names.
const codexModel = (ref) => {
  const id = String(ref || "").replace(/#.*$/, "").slice(CODEX_PROVIDER.length + 1);
  return id === "default" ? "" : id;
};
const codexRef = (w) => `${CODEX_PROVIDER}/${w.model || "default"}`;
// Codex runs each shell command through a wrapper (`"…\pwsh.exe" -Command '…'`, `bash -lc "…"`): the command inside.
export function codexCommand(command) {
  const original = String(command || "");
  const trimmed = original.trim();
  const head = /^(?:"(?:[^"]*[\\/])?(pwsh|powershell|bash|zsh|sh|cmd)(?:\.exe)?"|(?:[^"\s]*[\\/])?(pwsh|powershell|bash|zsh|sh|cmd)(?:\.exe)?)\s+([\s\S]+)$/i.exec(trimmed);
  if (!head) return original;
  const shell = (head[1] || head[2]).toLowerCase();
  const isPs = shell === "pwsh" || shell === "powershell";
  const isCmd = shell === "cmd";
  const flagRe = isPs ? /^(?:-\w+\s+)*-(?:command|c)\s+([\s\S]+)$/i
    : isCmd ? /^(?:\/[a-z]\s+)*\/c\s+([\s\S]+)$/i
      : /^(?:-\S+\s+)*-[a-z]*c\s+([\s\S]+)$/; // one token per flag: no ambiguous split, no backtracking blow-up
  const afterFlag = flagRe.exec(head[3]);
  if (!afterFlag) return original;
  const rest = afterFlag[1];
  if (rest[0] === "'" && !isCmd) {
    let out = "", i = 1;
    while (i < rest.length) {
      if (rest[i] === "'") {
        if (isPs && rest[i + 1] === "'") {
          out += "'";
          i += 2;
          continue;
        }
        return i === rest.length - 1 ? out : rest;
      }
      out += rest[i++];
    }
    return rest;
  }
  if (rest[0] === '"') {
    let out = "", i = 1;
    while (i < rest.length) {
      if (isPs && rest[i] === "`" && i + 1 < rest.length && (rest[i + 1] === '"' || rest[i + 1] === "`" || rest[i + 1] === "$")) {
        out += rest[i + 1];
        i += 2;
        continue;
      }
      if (!isPs && !isCmd && rest[i] === "\\" && i + 1 < rest.length && (rest[i + 1] === '"' || rest[i + 1] === "\\" || rest[i + 1] === "$" || rest[i + 1] === "`")) {
        out += rest[i + 1];
        i += 2;
        continue;
      }
      if (rest[i] === '"') {
        if (isPs && rest[i + 1] === '"') {
          out += '"';
          i += 2;
          continue;
        }
        return i === rest.length - 1 ? out : rest;
      }
      out += rest[i++];
    }
    return rest;
  }
  return rest;
}
// The images a Codex session generated since `since`: Codex saves them under its home, by session.
export function codexImages(session, since = 0, home = codexHome()) {
  if (!CLAUDE_SESSION.test(String(session || ""))) return [];
  const dir = join(home, "generated_images", session);
  try {
    return readdirSync(dir)
      .filter((f) => IMAGE_FILE.test(f))
      .map((f) => join(dir, f))
      .filter((p) => statSync(p).mtimeMs >= since)
      .sort();
  } catch {
    return [];
  }
}
// Codex needs none of the host session's CLAUDE_* variables, the worker service's password, or the keys of other
// providers that the session happens to hold (Anthropic's, the ones the bridge keeps for OpenCode's providers):
// its own sign-in is in its own folder, and OPENAI_API_KEY, which it may use, stays.
function codexEnv(cwd, temp) {
  const env = { ...process.env, PWD: cwd };
  delete env.OPENCODE_PASSWORD;
  delete env.OPENCODE_SERVER_PASSWORD;
  for (const k of Object.keys(env)) if (/^(CLAUDE|ANTHROPIC_|WORKERS_PROVIDER_|OPENCODE_(?:SERVER_)?PASSWORD$)/i.test(k)) delete env[k];
  if (temp) {
    for (const key of Object.keys(env)) if (/^(TEMP|TMP|TMPDIR)$/i.test(key)) delete env[key];
    Object.assign(env, { TEMP: temp, TMP: temp, TMPDIR: temp });
  }
  return env;
}
// gh's token for Codex jobs that may use the network ("" when gh is missing or signed out).
function ghToken() {
  try { return execFileSync("gh", ["auth", "token"], { encoding: "utf8", windowsHide: true, timeout: 10000, stdio: ["ignore", "pipe", "ignore"] }).trim(); } catch { return ""; }
}
// What a read-only job is told. A Codex worker's image tool saves under Codex's own folder, which is not the task's.
const READ_ONLY_NOTE = "READ-ONLY TASK: do not create, modify or delete any files and do not run state-changing commands.";
const AGY_SANDBOX_NOTE = "SANDBOX: if a build needs to write outside the working folder or temp folder, request approval with a one-line justification. Never move or redirect build folders.";
// Agy matches regex rules against the whole command. Exclude shell composition
// from optional arguments so an allowed command cannot carry a second command.
const AGY_INSPECTION_ARGS = String.raw`(?:[ \t]+[^\r\n;&|<>$\x60(){}]*)?`;
const AGY_INSPECTION_COMMANDS = [
  [String.raw`git[ \t]+(?:status|diff|log|show|blame|grep|ls-files|rev-parse)`, true],
  [String.raw`git[ \t]+branch[ \t]+--show-current`, false],
  ["(?:rg|grep|ls|cat|head|tail|wc|Get-Content|Get-ChildItem|Select-String|Get-Location|Test-Path|dir|type)", true],
  ["pwd", false],
  [String.raw`cargo[ \t]+(?:check|test|tree|metadata)`, true],
  [String.raw`(?:npm[ \t]+test|node[ \t]+--test)`, true],
];
const AGY_DENIED_COMMANDS = [
  ".*>.*",
  "(?:rm|del|erase|rmdir|rd|mv|move|cp|copy|mkdir|md|touch|Remove-Item|Move-Item|Copy-Item|New-Item|Rename-Item|Set-Content|Add-Content|Out-File|Clear-Content|ni|sc|ac)(?:\\s.*)?",
  "git\\s+(?:add|commit|push|pull|fetch|checkout|switch|reset|restore|rm|mv|stash|merge|rebase|cherry-pick|revert|tag|clean|apply|am|init|clone|config|worktree|submodule|gc|prune)(?:\\s.*)?",
  "git\\s+branch(?:\\s+.*)?",
  "(?:npm|pnpm|yarn)\\s+(?:install|i|add|remove|uninstall|update|publish|run)(?:\\s.*)?",
  "cargo\\s+(?:build|run|install|uninstall|clean|fix|update|add|remove|publish|new|init|fmt)(?:\\s.*)?",
  ".*\\s--(?:output|pre|target-dir)(?:[=\\s].*)?",
  // git grep -O<cmd> / --open-files-in-pager runs a program. Rules are case-insensitive, so -o goes too.
  "git\\s+grep(?:\\s.*)?\\s(?:-[A-Za-z0-9]*o|--op).*",
];
// RE2 has no lookahead. Cover branch arguments other than the inspection form
// by matching every possible first differing character, or a proper prefix.
const agyBranchOption = "--show-current";
AGY_DENIED_COMMANDS[3] = "git\\s+branch\\s+(?:" + [...agyBranchOption].map((char, index) =>
  agyBranchOption.slice(0, index) + (char === "-" ? "[^-]" : "[^" + char + "]") + ".*").join("|") +
  "|" + [...agyBranchOption].map((_, index) => agyBranchOption.slice(0, index)).join("|") + "|" + agyBranchOption + "\\s+\\S.*)";
const agyRule = (pattern) => "command(regex:(?i)^\\s*(?:" + pattern + ")\\s*$)";
export function agyReadOnlySettings(network) {
  const allow = AGY_INSPECTION_COMMANDS.map(([command, args]) => agyRule(command + (args ? AGY_INSPECTION_ARGS : "")));
  const deny = ["write_file(*)", "execute_url(*)", ...AGY_DENIED_COMMANDS.map(agyRule)];
  (network ? allow : deny).push("read_url(*)");
  return { agentMode: "", toolPermission: "request-review", permissions: { allow, deny } };
}

let agyQuotaUntil = 0, agyQuotaRequest;
function agyExec(args) {
  return new Promise((resolve, reject) => {
    if (!AGY_EXE) return reject(Error(AGY_MISSING));
    execFile(AGY_EXE, args, { env: codexEnv(process.cwd()), windowsHide: true, timeout: 20000 }, (error, stdout) =>
      error ? reject(error) : resolve(stdout));
  });
}
function agyQuota() {
  const now = Date.now();
  if (agyQuotaUntil > now) return;
  if (Object.entries(quotas.read()).some(([plan, reading]) =>
    plan.startsWith("antigravity/") && reading?.readAt <= now && now - reading.readAt < 60000)) return;
  return agyQuotaRequest ??= agyExec(["usage", "--json"])
    .then(stdout => quotas.record(antigravityQuota(JSON.parse(stdout))))
    .catch(() => {})
    .finally(() => {
      agyQuotaUntil = Date.now() + 60000;
      agyQuotaRequest = undefined;
    });
}
const CODEX_READ_ONLY_NOTE =
  "READ-ONLY TASK: do not create, modify or delete any files in the working directory and do not run state-changing commands. " +
  "Generating an image with your built-in image tool is still allowed when the task asks for one: leave it where the tool saved it and give its full path.";
// Told to a Codex worker on an edit job. Its sandbox writes only inside the working folder and the job's temp folder,
// so a build whose output goes elsewhere (Cargo's shared build-dir from ~/.cargo/config.toml, package caches) fails
// with "Access is denied". A worker that asks for escalation gets it from the auto reviewer; one that does not gives up
// (2026-12-12: cargo test in a purge worktree). Adding such folders as writable roots is no fix: the sandbox
// re-grants access on every writable root before each command, which hung on a large Temp the same day.
export const CODEX_SANDBOX_NOTE =
  "SANDBOX: your commands can write only inside the working folder and your temp folder. " +
  "A build or tool that writes elsewhere (for example Cargo's shared build folder set in ~/.cargo/config.toml, or a package cache) fails in the sandbox with \"Access is denied\" or \"Operation not permitted\". " +
  "Run such commands with escalated permissions (outside the sandbox) and a one-line justification; the reviewer approves them. " +
  "Do not move or redirect build folders to get around this.";
// Told to a Claude Code worker on an edit job. Its Bash tool stops a foreground call after 10 minutes and moves it to
// the background, where it is stopped again later (a cold build was lost that way twice in one job, 2026-11-27); a
// command started in the background with its own timeout runs on, and this job stays open while it runs.
export const CLAUDE_LONG_COMMANDS =
  "You run as a headless background job: nobody reads your messages until you give your final report. " +
  "Start a command that may take longer than 10 minutes (a cold build, a full test suite) with run_in_background and a timeout long enough for it, not in the foreground. " +
  "While it runs, go on with other work or end your turn: the job stays open, and you are told when the command ends. " +
  "Do not poll it with sleep or start a second copy. Give the final report only when the work is done.";
// What a read-only Claude job may do: read, search, look things up, and run read-only git commands.
const CLAUDE_READ_TOOLS = ["Read", "Grep", "Glob", "WebFetch", "WebSearch", "Bash(git status*)", "Bash(git diff*)", "Bash(git log*)", "Bash(git show*)"];
// What it may not, whatever else allows it. The allowed list alone is not the whole rule: the user's own settings
// add their allow rules to it (an allowed Write wrote files in a read-only job), and `git diff --output=<file>`
// writes a file through an allowed command. A deny rule wins over every allow rule. Both tried with Claude Code
// 2.1.333 on 2026-12-02; redirecting a command's output to a file is refused by the don't-ask mode itself.
export const CLAUDE_WRITE_TOOLS = ["Edit", "Write", "MultiEdit", "NotebookEdit", "Bash(git diff*--output*)", "Bash(git log*--output*)", "Bash(git show*--output*)"];
// The command line of a Claude Code job (the prompt goes in on stdin): headless, JSON events, no MCP servers (so
// a worker never starts this bridge again); edit jobs in auto mode (Claude's own safety check approves actions),
// read-only jobs in don't-ask mode with the two lists above.
export function claudeArgs({ allow_edits = false, model = "", effort = "", session = "", instructions = "" } = {}) {
  const args = ["-p", "--output-format", "stream-json", "--input-format", "stream-json", "--verbose", "--strict-mcp-config", "--permission-mode", allow_edits ? "auto" : "dontAsk"];
  if (model) args.push("--model", String(model).slice(CLAUDE_PROVIDER.length + 1));
  if (effort) args.push("--effort", effort);
  if (session) args.push("--resume", session);
  const note = [allow_edits ? CLAUDE_LONG_COMMANDS : "", instructions || ""].filter(Boolean).join("\n\n");
  if (note) args.push("--append-system-prompt", note);
  if (!allow_edits) args.push("--disallowedTools", ...CLAUDE_WRITE_TOOLS, "--allowedTools", ...CLAUDE_READ_TOOLS); // variadic: keep them last
  return args;
}
// Which Claude account a Claude Code worker runs on, for someone with several (workers.json: "claudeAccounts", the
// accounts' config folders with the standard one first, and "claudeWorkersUse": "same", "other" or one of the
// folders). The answer is the folder to pass as CLAUDE_CONFIG_DIR; "" means the standard login (~/.claude).
// "same" is the host session's own folder. "other" is the first account that is not the host's: the host is known by
// its account id when the app gave one (a desktop session of any account uses the standard folder, so the folder
// alone would not tell), else by its folder. With nothing to choose from the answer is the host's.
const sameDir = (a, b) => resolve(a).toLowerCase() === resolve(b).toLowerCase();
export function workerConfigDir({ accounts = [], use = "same", hostDir = "", hostUuid = "", uuidOf = () => "", home = homedir() } = {}) {
  const standard = join(home, ".claude");
  const out = (dir) => (!dir || sameDir(dir, standard) ? "" : dir);
  const host = hostDir || standard;
  if (!accounts.length) return out(host);
  const byUuid = hostUuid ? accounts.find((d) => uuidOf(d) === hostUuid) : undefined;
  if (use === "same") return out(byUuid || host);
  if (use !== "other") return accounts.some((d) => sameDir(d, use)) ? out(use) : out(host);
  const mine = byUuid || accounts.find((d) => sameDir(d, host));
  const other = accounts.find((d) => !(mine && sameDir(d, mine)) && !(hostUuid && uuidOf(d) === hostUuid));
  return out(other || host);
}
// The account id a config folder is signed in as: "oauthAccount.accountUuid" of its .claude.json (which for the
// standard folder lies beside it). Only that one value is read; the login itself is never opened.
function accountUuidOf(dir) {
  try {
    const file = sameDir(dir, join(homedir(), ".claude")) ? join(homedir(), ".claude.json") : join(dir, ".claude.json");
    return String(JSON.parse(readFileSync(file, "utf8")).oauthAccount?.accountUuid || "");
  } catch {
    return "";
  }
}
// The host session's CLAUDE_* variables would tie the worker to it (its session id, messaging socket, and in the
// desktop app its login): drop them, then name the account's folder and any bridge-managed context cap env.
function claudeEnv(cwd, extra = {}) {
  const env = { ...process.env, PWD: cwd };
  delete env.OPENCODE_PASSWORD;
  delete env.OPENCODE_SERVER_PASSWORD;
  for (const k of Object.keys(env)) if (/^CLAUDE/i.test(k)) delete env[k];
  const { accounts, use } = workerSet();
  const dir = workerConfigDir({
    accounts,
    use,
    hostDir: process.env.CLAUDE_CONFIG_DIR || "",
    hostUuid: process.env.CLAUDE_CODE_ACCOUNT_UUID || "",
    uuidOf: accountUuidOf,
  });
  if (dir) env.CLAUDE_CONFIG_DIR = dir;
  Object.assign(env, extra);
  return env;
}
// Read-only jobs run without --auto, so an agent whose edits and shell commands are "ask" can't change anything:
// OpenCode rejects every ask when nobody can answer. Such an agent serves both kinds of job. An older install's
// separate read-only twin (<agent>-ro, edits denied) is still used when it exists.
const READONLY_AGENT = process.env.WORKERS_OPENCODE_READONLY_AGENT || `${DEFAULT_AGENT}-ro`;
const MODEL = process.env.WORKERS_OPENCODE_MODEL || "deepseek/deepseek-flash";
const MIN = 60 * 1000;
// A setting that is no number (a typo in the server's registration) falls back to its default. As NaN it would do
// worse than be ignored: no job would ever get a place, or every job would time out the moment it started.
export function envNumber(name, fallback, min = 0, env = process.env) {
  const raw = env[name];
  if (raw === undefined || raw === "") return fallback;
  const n = Number(raw);
  return Number.isFinite(n) && n >= min ? n : fallback;
}
// Wall-clock backstop per job, and the longer a job may go without a single event from OpenCode.
// A full build or test run inside one tool call can be silent for many minutes, so the idle limit is generous.
const TIMEOUT_MS = envNumber("WORKERS_TIMEOUT_MS", 60 * MIN, 1);
const IDLE_MS = envNumber("WORKERS_IDLE_MS", 20 * MIN, 1);
// While a tool call is in flight (a shell running a build), or a background command the worker started is still
// running after its turn ended, silence is expected, so a longer idle limit applies.
const TOOL_IDLE_MS = envNumber("WORKERS_TOOL_IDLE_SECONDS", 45 * 60, 1) * 1000;
// OpenCode's event stream reports a tool call only when it ends: a silent job is asked this often what it is doing.
const PROBE_MS = Math.max(250, envNumber("WORKERS_OPENCODE_PROBE_MS", 30000));
const MAX_TIMEOUT_MS = 4 * 60 * MIN;
const MAX_CONCURRENT = Math.max(1, Math.floor(envNumber("WORKERS_MAX_CONCURRENT", 10, 1)));
const MIN_FREE_MB = Math.floor(envNumber("WORKERS_MIN_FREE_MB", 2048, 0));
// a reply keeps its head, its tail and the footer: below this there is no room for them
const MAX_REPLY = Math.max(2000, envNumber("WORKERS_MAX_REPLY_CHARS", 20000, 1));
const LAST_TEXT = 2000;
const KEEP_MS = 24 * 60 * MIN;
const LOST_KEEP_MS = 24 * 60 * MIN;
// The state folder holds what jobs were asked and what they answered. Where the temp folder is one for all users
// (Linux's /tmp) it is made for this user alone, and a folder of that name that belongs to someone else is not
// used: this user's own, with the user id in its name, is.
function stateDir() {
  const dir = process.env.WORKERS_STATE_DIR || join(tmpdir(), "claude-workers");
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  if (process.platform === "win32" || process.env.WORKERS_STATE_DIR || typeof process.getuid !== "function") return dir;
  try {
    const st = statSync(dir);
    if (st.uid !== process.getuid()) {
      const own = `${dir}-${process.getuid()}`;
      mkdirSync(own, { recursive: true, mode: 0o700 });
      return own;
    }
    if (st.mode & 0o077) chmodSync(dir, 0o700);
  } catch {
    // as it is
  }
  return dir;
}
const STATE_DIR = stateDir();
const QUOTA_FILE = join(STATE_DIR, "quota.json");
const quotas = quotaStore(QUOTA_FILE);
const CODEX_TEMP_DIR = resolve(STATE_DIR, "codex-tmp");
// Other job files use this retention period at startup. Lost state records expire separately.
const KEEP_DAYS = Number(process.env.WORKERS_KEEP_DAYS ?? 3);
function pruneFiles(now = Date.now()) {
  if (!(KEEP_DAYS > 0)) return 0;
  let n = 0;
  try {
    // the record of what each client offered: only the recent ones matter
    const seen = join(STATE_DIR, "clients.jsonl");
    if (existsSync(seen) && statSync(seen).size > 256 * 1024) unlinkSync(seen);
  } catch {
    // next time
  }
  try {
    for (const f of readdirSync(STATE_DIR)) {
      const id = f.replace(/\.(json|jsonl|cancel)$/, "");
      if (id === f || !validId(id)) continue;
      const p = join(STATE_DIR, f);
      try {
        if (now - statSync(p).mtimeMs > KEEP_DAYS * 24 * 60 * MIN) {
          const s = readState(id);
          if (jobs.has(id) && isPending(jobs.get(id).state)) continue;
          if (s && (!ownerGone(s) || isPending(s) || s.status === "lost" || openCodePending(s).length)) continue;
          unlinkSync(p);
          n++;
        }
      } catch {
        // gone, or in use
      }
    }
  } catch {
    // no state folder
  }
  return n;
}

function removeCodexTemp(temp) {
  if (!temp) return;
  try { rmSync(temp, { recursive: true, force: true }); } catch { /* job status is independent of temp cleanup */ }
}

export async function cleanupCodexTemp(temp, tree, closed, turnRequested) {
  if (!temp || tree === null || (!tree && turnRequested)) return;
  for (let attempt = 0; attempt < 30; attempt++) {
    const active = !closed() || (await Promise.all((tree || []).map(record => matches(record).catch(() => true)))).some(Boolean);
    if (!active) return removeCodexTemp(temp);
    await sleep(100);
  }
}

async function pruneCodexTemps(now = Date.now()) {
  if (!(KEEP_DAYS > 0)) return;
  let parent, entries;
  try {
    parent = join(realpathSync(STATE_DIR), "codex-tmp");
    if (realpathSync(CODEX_TEMP_DIR) !== parent) return;
    entries = readdirSync(parent, { withFileTypes: true });
  } catch { return; }
  for (const entry of entries) {
    // mkdtemp adds six random characters after the last dash, even for labelled job IDs.
    const id = /^(.*)-[A-Za-z0-9]{6}$/.exec(entry.name)?.[1];
    if (!entry.isDirectory() || !validId(id)) continue;
    const path = join(parent, entry.name);
    try {
      if (now - statSync(path).mtimeMs <= KEEP_DAYS * 24 * 60 * MIN) continue;
      const s = jobs.get(id)?.state ?? readState(id);
      if (s && (isPending(s) || await matches({ pid: s.childPid, birth: s.childBirth }).catch(() => true))) continue;
      if (dirname(realpathSync(path)) === parent) rmSync(path, { recursive: true, force: true });
    } catch {
      // Another bridge may have cleaned it up, or the directory may still be in use.
    }
  }
}

// ---- how long one result call may wait ----
// A wait is one tool call, and a tool call that is waiting costs the caller nothing, where every repeated call costs
// one model request with the whole conversation read again. So the longer one call may wait, the better, up to what
// the client allows.
const WAIT_ENV = Number(process.env.WORKERS_WAIT_SECONDS);
let clientName = "";
// 50 s unless WORKERS_WAIT_SECONDS says otherwise. A longer default was tried (3.0.0) and withdrawn: the Claude
// desktop app gives up on a tool call after about 60 s and then closes the server, which cancels every job it runs.
// The CLI does wait longer (a 154 s wait worked there), so a long wait is something to switch on, not the default.
export function waitLimit({ env = WAIT_ENV } = {}) {
  return Number.isFinite(env) && env > 0 ? env : 50;
}
const PROGRESS_MS = Math.max(250, envNumber("WORKERS_PROGRESS_MS", 20000));

// ---- job slots, shared by every server instance on this machine ----
// WORKERS_MAX_CONCURRENT jobs run at once machine-wide (all Claude sessions together), and at most
// WORKERS_LOCAL_CONCURRENT at once on any one local model, which a local server mostly runs one request at a time.
// A slot is a file created exclusively in <state>/slots; a slot whose owner process has exited is free again.
const LOCAL_CONCURRENT = Math.max(1, Math.floor(envNumber("WORKERS_LOCAL_CONCURRENT", 6, 1)));
const SLOT_DIR = join(STATE_DIR, "slots");
mkdirSync(SLOT_DIR, { recursive: true });
const held = new Map(); // slot path -> the job it is held for
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function slotInfo(path) {
  try {
    return JSON.parse(readFileSync(path, "utf8"));
  } catch {
    return null; // being written, or just released
  }
}
function slotOwner(path) {
  return slotInfo(path)?.pid ?? null;
}
// A slot is only held while its server keeps touching the file (every SLOT_BEAT_MS). A process id alone proves
// nothing: Windows reuses ids, so a slot left by a dead server could look alive for ever. A slot whose job already
// finished is also stale (a release that never ran).
const SLOT_BEAT_MS = 5000;
const SLOT_STALE_MS = 30000;
// The rule itself, without the file system: `ageMs` since the last heartbeat, `jobStatus` of the job it names
// ("" when unknown). Only a running or queued job holds a place: a finished one never does, fetched or not.
export function slotIsStale({ ageMs, ownerAlive, jobStatus }) {
  if (ageMs > SLOT_STALE_MS) return true;
  if (!ownerAlive) return true;
  return !!jobStatus && jobStatus !== "running" && jobStatus !== "queued";
}
function slotStale(path) {
  const info = slotInfo(path);
  if (!info) return false; // being written, or just released
  let ageMs;
  try {
    ageMs = Date.now() - statSync(path).mtimeMs;
  } catch {
    return false;
  }
  const state = info.job ? jobs.get(info.job)?.state || readState(info.job) : null;
  const ownerStillThere = state ? !ownerGone(state) : alive(info.pid);
  return slotIsStale({ ageMs, ownerAlive: ownerStillThere, jobStatus: state?.status || "" });
}
setInterval(() => {
  const now = new Date();
  for (const p of held.keys()) {
    try {
      utimesSync(p, now, now);
    } catch {
      // released meanwhile
    }
  }
}, SLOT_BEAT_MS).unref();
// the jobs holding the slots of a pool, for the waiting message
function holders(pool) {
  try {
    return readdirSync(SLOT_DIR)
      .filter((f) => f.startsWith(`${pool}.`))
      .map((f) => ({ path: join(SLOT_DIR, f), info: slotInfo(join(SLOT_DIR, f)) }))
      .filter((h) => h.info && !slotStale(h.path))
      .map((h) => {
        const st = h.info.job ? readState(h.info.job) : null;
        const age = st?.started ? ` ${Math.round((Date.now() - st.started) / 1000)}s` : "";
        return `${h.info.job || "unknown job"} (${st?.status || "no state"}${age})`;
      });
  } catch {
    return [];
  }
}
function waitReason(pool) {
  const who = holders(pool);
  if (!who.length) return `waiting for a place on ${poolName(pool)}`;
  const where = pool === "all" ? "jobs already running on this machine" : "job(s) already on this local model";
  return `waiting: ${who.length} ${where}: ${who.join(", ")}. \`cancel\` on one of these ids frees its place`;
}
// Frees the slots a job holds (`cancel` on a holder that cannot release them itself).
function freeSlots(jobId) {
  let n = 0;
  try {
    for (const f of readdirSync(SLOT_DIR)) {
      const p = join(SLOT_DIR, f);
      if (slotInfo(p)?.job === jobId && !held.has(p) && slotStale(p)) {
        try {
          unlinkSync(p);
          n++;
        } catch {
          // gone already
        }
      }
    }
  } catch {
    // no slot folder
  }
  return n;
}
function tryTake(pool, size, jobId) {
  for (let i = 0; i < size; i++) {
    const path = join(SLOT_DIR, `${pool}.${i}`);
    for (let attempt = 0; attempt < 2; attempt++) {
      try {
        writeFileSync(path, JSON.stringify({ pid: process.pid, job: jobId }), { flag: "wx" });
        held.set(path, jobId);
        return path;
      } catch (e) {
        if (e.code === "ENOENT") {
          // the state folder was deleted under a running server (a temp cleaner): without it every job would
          // queue for ever behind places nobody holds
          try {
            mkdirSync(SLOT_DIR, { recursive: true });
            continue;
          } catch {
            break;
          }
        }
        if (e.code !== "EEXIST") break;
        if (!slotStale(path)) break;
        try {
          unlinkSync(path); // left behind by a server that exited, stopped beating, or whose job finished
        } catch {
          break;
        }
      }
    }
  }
  return null;
}
function release(path) {
  if (!path) return;
  held.delete(path);
  try {
    // only its own: a place judged stale in a pause (the machine slept) may be another server's by now
    if (slotOwner(path) === process.pid) unlinkSync(path);
  } catch {
    // already gone
  }
}
// A job that ended gives its places back at once, whatever happens to the code that was waiting on it.
function releaseJob(jobId) {
  for (const [p, j] of held) if (j === jobId) release(p);
}
// slots of a pool currently held by a live server
function inUse(pool) {
  try {
    return readdirSync(SLOT_DIR).filter((f) => f.startsWith(`${pool}.`) && !slotStale(join(SLOT_DIR, f))).length;
  } catch {
    return 0;
  }
}
const localPool = (ref) => `local-${createHash("sha1").update(ref.toLowerCase()).digest("hex").slice(0, 12)}`;

function freeMemoryBytes() {
  const raw = process.env.TEST_FREE_MB;
  if (raw !== undefined && raw !== "") {
    let val = raw;
    if (!Number.isFinite(Number(val))) {
      try {
        val = readFileSync(raw, "utf8").trim();
      } catch {
        return freemem();
      }
    }
    const mb = Number(val);
    if (Number.isFinite(mb) && mb >= 0) return mb * 1024 * 1024;
  }
  return freemem();
}
function formatMem(bytes) {
  const mb = Math.max(0, bytes / (1024 * 1024));
  if (mb < 1024) return `${Math.round(mb)} MB`;
  const gb = mb / 1024;
  const s = gb.toFixed(1);
  return `${s.endsWith(".0") ? s.slice(0, -2) : s} GB`;
}
export function memoryWait({ freeBytes = freeMemoryBytes(), minFreeMb = MIN_FREE_MB, activeJobs = 0 } = {}) {
  if (!(minFreeMb > 0) || activeJobs <= 0) return "";
  const needBytes = minFreeMb * 1024 * 1024;
  if (freeBytes >= needBytes) return "";
  return `waiting for free memory (${formatMem(freeBytes)} free, needs ${formatMem(needBytes)})`;
}

// Waits for a machine-wide slot (and a slot on its local model, if any), and enough free memory when other jobs run, then runs fn.
async function limited(job, local, fn) {
  let all = null, own = null;
  try {
    while (!job.cancelled) {
      // another session's `cancel` reaches a queued job through its cancel file
      if (cancelAsked(job.state.id)) {
        job.cancelled = true;
        finish(job, "cancelled", "cancelled before it started (asked by another session)");
        break;
      }
      own = local ? tryTake(local, LOCAL_CONCURRENT, job.state.id) : null;
      let waitPool = local && !own ? local : "all";
      let waitMemory = "";
      if (!local || own) {
        all = tryTake("all", MAX_CONCURRENT, job.state.id);
        if (all) {
          waitMemory = memoryWait({ activeJobs: inUse("all") - 1 });
          if (!waitMemory) break;
          release(all);
          all = null;
          waitPool = "";
        }
        release(own);
        own = null;
      }
      if (job.state.waitPool !== waitPool || (job.state.waitMemory || "") !== waitMemory) {
        job.state.waitPool = waitPool;
        job.state.waitMemory = waitMemory;
        saveState(job.state);
      }
      await sleep(1000);
    }
    job.state.waitPool = "";
    job.state.waitMemory = "";
    return await fn();
  } finally {
    release(all);
    release(own);
  }
}
process.on("exit", () => {
  for (const p of held.keys()) {
    try {
      if (slotOwner(p) === process.pid) unlinkSync(p);
    } catch {
      // ignore
    }
  }
});

// ---- model and agent catalog, read live from OpenCode ----

const EFFORT_LADDER = ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"];
const FALLBACK_EFFORTS = ["none", "low", "high", "max"];
// OpenCode's own free models (opencode provider, "-free" or zero cost) are left out unless WORKERS_OPENCODE_INCLUDE_FREE=1.
// Zero cost alone is not "free": subscription and local providers report $0 too, and are kept.
const INCLUDE_FREE = process.env.WORKERS_OPENCODE_INCLUDE_FREE === "1";
// Optional regex on "provider/id" to hide more models, e.g. "-(fast|flex|ultrafast)$|^openai/gpt-5".
// It also refuses a job that asks for such a model, by name, by alias or through an agent's own model: hiding a model
// from the description alone does not stop a caller that names it.
const EXCLUDE_RE = process.env.WORKERS_OPENCODE_MODEL_EXCLUDE ? new RegExp(process.env.WORKERS_OPENCODE_MODEL_EXCLUDE, "i") : null;
// The same switch, but changeable while the server runs: a JSON file {"blocked": ["provider/id", ...]} read again whenever
// it changes (checked on every call, no restart). Exact "provider/id" names, any case. A missing or unreadable file blocks nothing.
const BLOCK_FILE = process.env.WORKERS_OPENCODE_BLOCKLIST || join(homedir(), ".config", "claude-workers", "blocked-models.json");
let blockMtime = -1;
let blocked = new Set();
function blockedRefs() {
  let m = 0;
  try {
    m = statSync(BLOCK_FILE).mtimeMs;
  } catch {
    m = 0;
  }
  if (m !== blockMtime) {
    blockMtime = m;
    blocked = new Set();
    if (m) {
      try {
        const list = JSON.parse(readFileSync(BLOCK_FILE, "utf8")).blocked;
        if (Array.isArray(list)) blocked = new Set(list.filter((x) => typeof x === "string").map((x) => x.trim().toLowerCase()));
      } catch {
        // half-written or broken: keep nothing blocked rather than guess
      }
    }
  }
  return blocked;
}
// Why a model is switched off: "WORKERS_OPENCODE_MODEL_EXCLUDE", "the blocklist", or "" when it is not.
function offReason(ref) {
  const r = String(ref || "");
  if (!r) return "";
  if (EXCLUDE_RE?.test(r)) return "WORKERS_OPENCODE_MODEL_EXCLUDE";
  if (blockedRefs().has(r.toLowerCase())) return "the blocklist";
  return "";
}
const catalogFile = (personal) => join(STATE_DIR, `catalog-${createHash("sha1").update(JSON.stringify([process.cwd().toLowerCase(), personal ? "personal" : profile.paths.OPENCODE_DB])).digest("hex").slice(0, 10)}.json`);
const LOCAL_HOST = /^(?:localhost\.?$|127\.|10\.|192\.168\.|172\.(1[6-9]|2\d|3[01])\.|\[?::1\]?$|[^.]+$|.*\.local$)/i;

// OpenCode's background service, asked directly where its address is known. `opencode api` starts a CLI for every
// question, and a CLI that gets no answer within a few seconds restarts the service, which cuts every job running
// on this machine. A direct question that gets no answer only fails.
const SERVICE_FILE = process.env.OPENCODE_SERVICE_FILE || join(process.env.XDG_STATE_HOME || join(homedir(), ".local", "state"), "opencode", "service.json");
const SERVICE_OPS = {
  "session.active": () => ["GET", "/api/session/active"],
  "session.interrupt": (p) => ["POST", `/api/session/${encodeURIComponent(p.sessionID)}/interrupt`],
  "session.message.list": ({ sessionID, ...q }) => ["GET", `/api/session/${encodeURIComponent(sessionID)}/message?${new URLSearchParams(q)}`],
};
// The answer, or null when the service can't be asked this way (then the CLI is). Throws when it does not answer.
async function ownerEndpoint() {
  let svc;
  try {
    svc = JSON.parse(readFileSync(SERVICE_FILE, "utf8"));
  } catch {
    return null;
  }
  if (!svc?.password || !/^http:\/\/127\.0\.0\.1:\d+$/.test(svc.url) ||
      !await ownsPort(svc.pid, Number(new URL(svc.url).port))) return null;
  const stamp=await birth(svc.pid);
  return stamp ? {...svc,birth:stamp} : null;
}
async function ocService(op, params, timeout) {
  const route = SERVICE_OPS[op];
  if (!route) return null;
  const svc=await ownerEndpoint();
  if (!svc) return null;
  const [method, path] = route(Object.fromEntries(params.map((p) => p.split(/=(.*)/s).slice(0, 2))));
  const res = await fetch(svc.url + path, {
    method,
    headers: { authorization: `Basic ${Buffer.from(`opencode:${svc.password}`).toString("base64")}` },
    signal: AbortSignal.timeout(timeout),
  });
  if ([401, 403, 404, 405].includes(res.status)) return null;
  if (!res.ok) throw new Error(`OpenCode's service answered ${res.status}`);
  const j = await res.json();
  return { data: j && typeof j === "object" && "data" in j ? j.data : j };
}

async function ocApi(op, params = [], timeout = 20000, mode = workerSet().magic ? "owner" : "worker") {
  if (mode === "standalone") throw Error("A private fallback run has no shared session API.");
  if (mode === "worker" || typeof mode === "object") {
    const query = async svc => {
    const route = SERVICE_OPS[op];
    if (!svc && op.startsWith("session.")) throw Error("Worker session service is unavailable.");
    if (svc && route) {
      const [method, path] = route(Object.fromEntries(params.map(p => p.split(/=(.*)/s).slice(0, 2))));
      const result = await profile.api(svc, path, { method, timeout });
      return result.data ?? result;
    }
    return ocCli(op, params, timeout, svc);
    };
    return typeof mode === "object" ? query(mode) : profile.using(query);
  }
  const direct = await ocService(op, params, timeout);
  return direct ? direct.data : ocCli(op, params, timeout);
}

function ocCli(op, params = [], timeout = 20000, svc) {
  return new Promise((resolve, reject) => {
    const args = ["api", op, ...params.flatMap((p) => ["--param", p])];
    if (svc !== undefined) args.push(...profile.targetArgs(svc));
    execFile(OPENCODE_EXE, args, { env: svc !== undefined ? profile.environment(svc, process.cwd()) : process.env, windowsHide: true, timeout, maxBuffer: 64 * 1024 * 1024 }, (err, out) => {
      if (err) return reject(err);
      try {
        const j = JSON.parse(out);
        resolve(j && typeof j === "object" && "data" in j ? j.data : j);
      } catch (e) {
        reject(e);
      }
    });
  });
}

const refOf = (m) => `${m.providerID}/${m.id}`;
const isFree = (m) => m.providerID === "opencode" && (/-free$/i.test(m.id) || (m.cost || []).every((c) => !c.input && !c.output));
const baseURL = (m, configured) => m.settings?.baseURL || configured.get(m.providerID);
function isLocal(m, configured) {
  try {
    return LOCAL_HOST.test(new URL(baseURL(m, configured) || "").hostname);
  } catch {
    return false;
  }
}

export function guardedAgent(a) {
  // Both edits and shell commands must need approval for a read-only job (last matching rule wins).
  const rules = a.permissions ?? a.permission;
  const last = (action) => (Array.isArray(rules) ? rules : []).findLast((r) => (r?.action === action || r?.action === "*") && r.resource === "*");
  return [last("edit"), last("shell")].every((r) => r && r.effect !== "allow");
}

export const workerDeclinesEdits = (worker, allowEdits) => worker?.readOnly === true && !!allowEdits;

async function fetchCatalog({ waitForConfig = true } = {}) {
  const personal = workerSet().magic;
  const [models, agents, def, configured = new Map()] = personal
    ? await Promise.all([ocApi("model.list"), ocApi("agent.list"), ocApi("model.default").catch(() => null)])
    : await profile.using(async svc => {
      const endpoints = [["model.list","/api/model"],["agent.list","/api/agent"],["model.default","/api/model/default"]];
      if (svc) await profile.warm(svc, process.cwd());
      const ask = ([op, path]) => svc
        ? profile.api(svc, `${path}?directory=${encodeURIComponent(process.cwd())}`, {timeout:20000}).then(r => r.data ?? r)
        : ocCli(op, [`directory=${process.cwd()}`], 20000, null);
      const catalog = await Promise.all(endpoints.map((entry, i) => i === 2 ? ask(entry).catch(() => null) : ask(entry)));
      return [...catalog, profile.providerBaseURLs(process.cwd())];
    }, { waitForConfig });
  profile.recordModelLimits(models);
  const all = new Map();
  for (const m of models) {
    if (m.enabled === false || (m.type && m.type !== "chat") || (m.status && !/^(active|beta)$/.test(m.status))) continue;
    const context = typeof m.limit?.context === "number" && Number.isInteger(m.limit.context) && m.limit.context > 0 ? m.limit.context : 0;
    all.set(refOf(m), { ref: refOf(m), provider: m.providerID, id: m.id, efforts: (m.variants || []).map((v) => v.id), free: isFree(m), local: isLocal(m, configured), ...(context ? { context } : {}) });
  }
  // local servers come and go: probe each one (any HTTP answer = up), in parallel, 1.5 s at most
  const bases = new Map();
  for (const m of models) {
    const base = baseURL(m, configured);
    if (all.get(refOf(m))?.local && base) bases.set(refOf(m), base.replace(/\/+$/, ""));
  }
  const up = new Map();
  await Promise.all(
    [...new Set(bases.values())].map((b) =>
      fetch(`${b}/models`, { signal: AbortSignal.timeout(1500) }).then(
        () => up.set(b, true),
        () => up.set(b, false),
      ),
    ),
  );
  for (const [ref, b] of bases) all.get(ref).offline = !up.get(b);
  // what an agent runs on: its own model and variant, else OpenCode's default model
  const agentModel = (a) => (a.model?.id ? `${a.model.providerID}/${a.model.id}${a.model.variant ? `#${a.model.variant}` : ""}` : def ? `${refOf(def)} (default)` : "default model");
  return {
    at: Date.now(),
    // every enabled model, free ones included, so a job on an agent's own (possibly free) model still validates
    models: [...all.values()],
    // hidden agents too: a worker may run an agent that OpenCode's own picker does not show
    agents: agents
      .map((a) => ({ name: a.id, hidden: !!a.hidden, mode: a.mode, guarded: guardedAgent(a), model: agentModel(a), description: (a.description || "").split(/(?<=\.)\s/)[0].slice(0, 90) })),
    defaultModel: def ? refOf(def) : null,
  };
}

function readCachedCatalog() {
  try {
    const c = JSON.parse(readFileSync(catalogFile(workerSet().magic), "utf8"));
    return Array.isArray(c.models) && Array.isArray(c.agents) ? c : null;
  } catch {
    return null;
  }
}

let catalog = readCachedCatalog();
let catalogError = "";
let refreshing = null;
let catalogMode;
function demandCatalog() {
  const mode = workerSet().magic;
  if (catalogMode !== mode) {
    if (catalogMode !== undefined) catalog = null;
    catalogMode = mode;
    refreshCatalog();
  }
}
let clientReady = false;

// Refreshes the catalog; when it changed after Claude already listed the tools, tells it to list them again.
function refreshCatalog() {
  const personal = workerSet().magic;
  refreshing ??= fetchCatalog({ waitForConfig: false })
    .then((fresh) => {
      if (workerSet().magic !== personal) { catalogMode = undefined; return; }
      catalogError = "";
      const same = catalog && JSON.stringify({ ...catalog, at: 0 }) === JSON.stringify({ ...fresh, at: 0 });
      catalog = fresh;
      try {
        writeFileSync(catalogFile(personal), JSON.stringify(fresh));
      } catch {
        // cache is best effort
      }
      if (!same && clientReady) send({ jsonrpc: "2.0", method: "notifications/tools/list_changed" });
    })
    .catch((e) => {
      catalogError = e.message.split("\n")[0].slice(0, 200);
      return e.code === "WORKER_CONFIG_DRAINING";
    })
    .finally(() => {
      refreshing = null;
    });
  return refreshing;
}

// A model's line and version: "claude-opus-4-5-20251101" -> line "claude-opus", version [4,5], date 20251101;
// "gpt-6.2-sol-fast" -> line "gpt-sol-fast", version [6,2]. Only the newest version of each line is listed.
const KEEP_OLD = process.env.WORKERS_OPENCODE_KEEP_OLD_MODELS === "1";
function lineOf(m) {
  const line = [];
  const version = [];
  let date = 0;
  for (const t of m.id.split("-")) {
    if (/^\d{8}$/.test(t)) date = Number(t);
    else if (/^v?\d+(\.\d+)*$/i.test(t)) version.push(...t.replace(/^v/i, "").split(".").map(Number));
    else line.push(t);
  }
  return { key: `${m.provider}/${line.join("-")}`, version, date };
}
function newer(a, b) {
  for (let i = 0; i < Math.max(a.version.length, b.version.length); i++) {
    const d = (a.version[i] || 0) - (b.version[i] || 0);
    if (d) return d > 0;
  }
  return a.version.length !== b.version.length ? a.version.length > b.version.length : !a.date && !!b.date; // undated alias beats dated
}
function latestOnly(models) {
  const best = new Map();
  for (const m of models) {
    if (m.local) continue; // local models are whatever the user loaded: all listed
    const l = lineOf(m);
    const cur = best.get(l.key);
    if (!cur || newer(l, cur.l)) best.set(l.key, { m, l });
  }
  const keep = new Set([...best.values()].map((b) => b.m));
  return models.filter((m) => m.local || keep.has(m));
}

const allModels = () => [...(catalog?.models || []), ...CLAUDE_MODELS];
const shownModels = () => {
  const list = allModels().filter((m) => (INCLUDE_FREE || !m.free) && !offReason(m.ref));
  return KEEP_OLD ? list : latestOnly(list);
};
const findModel = (ref) => allModels().find((m) => m.ref.toLowerCase() === String(ref).toLowerCase());

// "low-max" for a contiguous run of the ladder, else the levels listed
function effortLabel(levels) {
  if (!levels.length) return "no effort levels";
  // "minimal" is rare: none,low,...,max still reads as none-max
  const ladder = levels.includes("minimal") ? EFFORT_LADDER : EFFORT_LADDER.filter((l) => l !== "minimal");
  const idx = levels.map((l) => ladder.indexOf(l));
  const contiguous = idx.every((v, i) => v >= 0 && (i === 0 || v === idx[i - 1] + 1));
  return contiguous && levels.length > 2 ? `${levels[0]}-${levels.at(-1)}` : levels.join(",");
}

// gpt-6-sol, gpt-6-sol-fast, gpt-6-sol-flex -> gpt-6-sol{,-fast,-flex}
const SPEED_SUFFIX = /-(fast|flex|ultrafast|turbo|mini|nano|lite)$/;
function compactIds(ids) {
  const groups = new Map();
  for (const id of ids) {
    const base = id.replace(SPEED_SUFFIX, "");
    if (!groups.has(base)) groups.set(base, []);
    groups.get(base).push(id.slice(base.length));
  }
  return [...groups].map(([base, sfx]) => (sfx.length === 1 ? base + sfx[0] : `${base}{${sfx.join(",")}}`));
}

// Claude Code shows only the first ~2048 characters of a tool's description, so the description stays short and
// leads with the named workers; the model catalog and the agent list go in the `model` and `agent` parameters.
function modelsText() {
  const models = shownModels();
  if (!models.length) return catalogError ? ` (Model list unavailable: ${catalogError}; pass provider/id anyway.)` : "";
  const byProvider = new Map();
  for (const m of models) {
    if (!byProvider.has(m.provider)) byProvider.set(m.provider, { local: m.local, offline: m.offline, groups: new Map() });
    const p = byProvider.get(m.provider);
    p.local &&= m.local;
    p.offline &&= m.offline;
    const key = effortLabel(m.efforts);
    if (!p.groups.has(key)) p.groups.set(key, []);
    p.groups.get(key).push(m.id);
  }
  const lines = [...byProvider].map(
    ([prov, p]) => `${prov}${p.local ? (p.offline ? " (local, OFFLINE at startup)" : " (local)") : ""}: ` + [...p.groups].map(([lvl, ids]) => `[${lvl}] ${compactIds(ids).join(" ")}`).join("; "),
  );
  return "\nModels (provider/id; {,-fast} = id and id-fast; `effort` must be one of the levels in brackets):\n" + lines.join("\n");
}
function agentsText() {
  const agents = (catalog?.agents || [])
    .filter((a) => !a.hidden)
    .map((a) => `${a.name} (${a.mode}, ${a.model}${a.guarded === false ? ", edit jobs only" : ""})${a.description ? `: ${a.description}` : ""}`);
  return agents.length ? `\nOpenCode agents:\n${agents.join("\n")}` : "";
}

// The agent a job runs: the one asked for, else the default agent (its read-only twin, where one exists, for read-only jobs).
function pickAgent(args, agents) {
  if (args.agent) return args.agent;
  if (args.allow_edits) return DEFAULT_AGENT;
  const readOnly = agents ? agents.some(a => a.id === READONLY_AGENT)
    : !catalog || catalog.agents.some(a => a.name === READONLY_AGENT);
  return readOnly ? READONLY_AGENT : DEFAULT_AGENT;
}

function openCodeModelWindow(ref) {
  if (!ref || !ref.includes("/")) return null;
  const fromSource = profile.sourceModelContext(ref);
  if (fromSource) return fromSource;
  const fromKnown = profile.knownModelLimits()[ref.toLowerCase()];
  if (fromKnown) return fromKnown;
  const fromCatalog = findModel(ref)?.context;
  return typeof fromCatalog === "number" && fromCatalog > 0 ? fromCatalog : null;
}

export function workerContextInfo(w, settings = workerSet()) {
  const cap = effectiveMaxContext(w, settings.maxContext);
  let window = null;
  if (w.runs === "codex") window = codexModelWindow(w.model);
  else if (w.runs === "opencode") window = openCodeModelWindow(workerModel(w));
  return computeContextCap({ runs: w.runs, model: w.model || "", window, cap, personalOpenCode: settings.magic });
}

function workersText() {
  const list = [...Object.entries(workers()), ...Object.entries(codexWorkers())];
  const readings = quotas.read();
  const agy = Object.values(workerSet().list).filter(w => w.runs === AGY_PROVIDER).map(w => workerLine(w, false, readings));

  if (!list.length && !agy.length) return "";
  return (
    "NAMED WORKERS: when the user names one of these, call this tool with its name as `agent` (no `model` needed; `effort` overrides its default). They use the CLI indicated below:\n" +
    [...agy, ...list.map(([n, w]) => {
      const ctx = workerContextInfo(w).fact;
      return `${n} (${w.runs === "codex" ? `Codex ${w.model || "default"}` : w.model}${w.effort ? ` ${w.effort}` : ""}${w.readOnly ? ", read-only" : ""}${w.runs === "codex" ? `, network + GitHub sign-in${w.network ? " in every job" : " in edit jobs"}` : ""}${ctx ? `, ${ctx}` : ""}${workerQuotaFact(readings, w.runs)})${w.description ? `: ${w.description.slice(0, 90)}` : ""}`;
    })].join("\n") +
    "\n\n"
  );
}

// The model a job runs on, for checking `effort`: the explicit `model`, else the agent's own model.
function resolveModel(args) {
  if (args.model) return String(args.model).replace(/#.*$/, "");
  if (args._w?.runs === "codex") return codexRef(args._w);
  if (args._w?.runs === AGY_PROVIDER || agyWorker(args.agent) || (args.session && sessionRunner(args.session) === AGY_PROVIDER))
    return agyRef(args._w || agyWorker(args.agent));
  const cx = args.agent && codexWorkers()[args.agent];
  if (cx) return codexRef(cx);
  const w = args.agent && workers()[args.agent];
  if (w) return `${CLAUDE_PROVIDER}/${w.model}`;
  const name = pickAgent(args);
  const a = catalog?.agents.find((x) => x.name === name);
  if (a) return a.model.replace(/#.*$|\s.*$/, "");
  return name === DEFAULT_AGENT || name === READONLY_AGENT ? MODEL : catalog?.defaultModel || MODEL;
}

// The refusal for a model that WORKERS_OPENCODE_MODEL_EXCLUDE or the blocklist file switches off, with the models of the same provider that are left, or any others when that provider has none.
function switchedOff(ref) {
  const provider = String(ref).split("/")[0];
  const same = shownModels().filter((x) => x.ref.split("/")[0] === provider);
  const left = (same.length ? same : shownModels()).slice(0, 6).map((x) => x.ref);
  return `model "${ref}" is switched off on this machine (${offReason(ref)})${left.length ? `. Use one of: ${left.join(", ")}` : ""}`;
}
// Checks `model`, `effort` and `agent` against the catalog (refreshed once on a miss); returns an error text or "".
async function validate(args) {
  if (args.model && String(args.model).includes("#") && !args.effort) {
    const [m, e] = String(args.model).split("#");
    args.model = m;
    args.effort = e;
  }
  // a model named in the call is checked before anything is read from OpenCode
  if (args.model && offReason(args.model)) return switchedOff(args.model);
  const kind = kindOf(args);
  const recorded = args.session && sessionRunner(args.session);
  if (recorded && recorded !== kind) return `that session belongs to ${recorded}; continue it with the worker that started it`;
  if (kind === AGY_PROVIDER) {
    if (!AGY_EXE) return AGY_MISSING;
    const w = args._w || agyWorker(args.agent);
    if (workerDeclinesEdits(w, args.allow_edits)) return `worker "${w.name}" is read-only; run it without allow_edits, or pick another worker`;
    if (args.model && args.model !== agyRef() && !CODEX_MODEL.test(agyModel(args.model)))
      return `"${args.model}" is not an Antigravity model name; pass antigravity/<model>`;
    const model = agyModel(args.model || agyRef(w));
    const effort = args.effort || w?.effort;
    if (effort && !AGY_EFFORTS.includes(effort)) return `Antigravity effort levels are ${AGY_EFFORTS.join(", ")}`;
    const suffix = model.match(/-(low|medium|high|xhigh)$/);
    if (effort && suffix && effort !== suffix[1])
      return `Antigravity model "${model}" conflicts with effort "${effort}". Use the bare model family "${model.slice(0, suffix.index)}" to set effort separately.`;
    if (args.session && !CLAUDE_SESSION.test(args.session)) return "Antigravity sessions use conversation UUIDs; continue this session with the worker that started it";
    return "";
  }
  if (kind === "codex") {
    if (!CODEX_EXE) return "the Codex CLI (codex) was not found; set CODEX_EXE";
    const w = args._w || (args.agent ? codexWorkers()[args.agent] : null);
    if (workerDeclinesEdits(w, args.allow_edits)) return `worker "${w.name}" is read-only; run it without allow_edits, or pick another worker`;
    if (args.model && codexModel(args.model) && !CODEX_MODEL.test(codexModel(args.model))) return `"${args.model}" is not a Codex model name; pass codex/<model>, e.g. codex/gpt-6.2-sol`;
    if (args.effort && !CODEX_EFFORTS.includes(args.effort)) return `Codex effort levels are ${CODEX_EFFORTS.join(", ")}`;
    if (args.session && !CLAUDE_SESSION.test(args.session)) return "that session is an OpenCode one; continue it with the worker that started it";
    return "";
  }
  if (kind === "claude") {
    if (!CLAUDE_EXE) return "Claude Code's CLI (claude) was not found; set CLAUDE_EXE";
    const w = args.agent ? workers()[args.agent] : null;
    if (args.agent && !w) return `"${args.agent}" is an OpenCode agent; a claude-code/* job runs Claude Code itself. Claude workers: ${Object.keys(workers()).join(", ") || "(none defined)"}`;
    if (workerDeclinesEdits(w, args.allow_edits)) return `worker "${args.agent}" is read-only; run it without allow_edits, or pick another worker`;
    if (args.model && !findModel(args.model)) return `unknown model "${args.model}". Claude Code models: ${CLAUDE_MODELS.map((m) => m.ref).join(", ")}`;
    if (args.effort && !CLAUDE_EFFORTS.includes(args.effort)) return `Claude Code effort levels are ${CLAUDE_EFFORTS.join(", ")}`;
    if (args.session && !CLAUDE_SESSION.test(args.session)) return "that session is an OpenCode one; continue it without a claude-code model";
    return "";
  }
  demandCatalog();
  if (!catalog && refreshing) await Promise.race([refreshing, new Promise((r) => setTimeout(r, 10000))]);
  if (!catalog) return ""; // no catalog: let OpenCode judge
  const check = () => {
    if (args.agent && !catalog.agents.some((a) => a.name === args.agent)) return `unknown agent "${args.agent}". Agents: ${catalog.agents.filter((a) => !a.hidden).map((a) => a.name).join(", ")}`;
    const info = catalog.agents.find((a) => a.name === pickAgent(args));
    if (!args.allow_edits && info?.guarded === false)
      return `agent "${info.name}" can edit files and run commands without asking, so it can't run a read-only job. Pass allow_edits: true, or ${args._w ? "pick another worker" : "leave `agent` out and choose the model with `model` instead"}.`;
    const ref = resolveModel(args);
    const m = findModel(ref);
    // the model that will run, whether named, an alias, or an agent's own: the same switch applies
    if (offReason(m?.ref || ref)) return switchedOff(m?.ref || ref);
    if (args.model && !m) {
      // rank listed models by the name parts they share with the request
      const parts = String(args.model).toLowerCase().split(/[/\-.]/).filter(Boolean);
      const near = shownModels()
        .map((x) => ({ ref: x.ref, n: parts.filter((p) => x.ref.toLowerCase().split(/[/\-.]/).includes(p)).length }))
        .filter((x) => x.n)
        .sort((a, b) => b.n - a.n)
        .slice(0, 5)
        .map((x) => x.ref);
      return `unknown model "${args.model}"${near.length ? `. Close matches: ${near.join(", ")}` : ""}`;
    }
    if (m) args.model &&= m.ref; // exact casing
    if (args.effort && m && !m.efforts.includes(args.effort))
      return m.efforts.length ? `${m.ref} has effort levels ${m.efforts.join(", ")}; "${args.effort}" is not one of them` : `${m.ref} has no effort levels; leave \`effort\` out`;
    return "";
  };
  let err = check();
  if (err && (Date.now() - catalog.at > 10000 || !workerSet().magic)) {
    if (await refreshCatalog()) return ""; // validate against the new generation after admission
    err = check();
  }
  if (err?.startsWith("unknown model") && !workerSet().magic) {
    try {
      const fix = await profile.using(svc => missingSignIn(svc, resolveModel(args), resolve(args.directory || ".")),
        { waitForConfig: false });
      if (fix) return fix;
    } catch (error) {
      if (error.code === "WORKER_CONFIG_DRAINING") return "";
      // Keep the original validation error when the catalog cannot be verified.
    }
  }
  return err;
}

function workerQuotaFact(readings, runner) {
  const quota = tightestQuota(readings, runner);
  return quota ? ", " + quotaText(quota) : "";
}

function quotaProblem(runner, allowEdits, model) {
  const { list, quotaReserve } = workerSet();
  if (!quotaReserve || runner === "opencode") return "";
  const readings = quotas.read();
  const blocked = (kind, model) => {
    const quota = tightestQuota(readings, kind, model);
    return quota && (quota.rejected || quota.remaining < quotaReserve / 100) ? quota : null;
  };
  const quota = blocked(runner, model);
  if (!quota) return "";
  const available = { opencode: OPENCODE_EXE, claude: CLAUDE_EXE, codex: CODEX_EXE, antigravity: AGY_EXE };
  const plan = quotaPlan(runner, model);
  const alternatives = Object.values(list)
    .filter(w => quotaPlan(w.runs, w.model) !== plan && available[w.runs] &&
      !workerDeclinesEdits(w, allowEdits) && !blocked(w.runs, w.model))
    .map(w => w.name);
  const reason = quota.rejected ? "plan limit reached" : "below the " + quotaReserve + "% reserve";
  return quotaText(quota, true) + " (" + reason + "). " +
    (alternatives.length ? "Try a worker on another plan: " + alternatives.join(", ") + "." : "Choose a worker on another plan.");
}

// ---- picking the worker of a call ----

// The model an OpenCode worker runs on: its own `model`, else its agent's.
function workerModel(w) {
  if (w.runs === "claude") return `${CLAUDE_PROVIDER}/${w.model}`;
  if (w.runs === "codex") return codexRef(w);
  if (w.runs === AGY_PROVIDER) return agyRef(w);
  if (w.model) return w.model;
  const a = catalog?.agents.find((x) => x.name === w.agent);
  return a ? a.model.replace(/#.*$|\s.*$/, "") : "";
}
// One line per worker for the caller: what runs it, whose bill it is, its effort levels and what it is for.
function workerLine(w, isDefault, readings) {
  const facts = [];
  if (w.runs === "claude") {
    facts.push(`Claude Code ${w.model}`, "uses the Claude plan");
    if (w.effort) facts.push(`effort ${w.effort}`);
  } else if (w.runs === "codex") {
    facts.push(`Codex CLI${w.model ? ` on ${w.model}` : ""}`, "not the Claude plan", "can generate images");
    if (w.effort) facts.push(`effort ${w.effort}`);
  } else if (w.runs === AGY_PROVIDER) {
    facts.push(`Antigravity CLI${w.model ? ` on ${w.model}` : ""}`, "uses the Antigravity plan");
    if (w.agent) facts.push(`agent ${w.agent}`);
    if (w.effort) facts.push(`effort ${w.effort}`);
    if (w.network) facts.push("read-only URL access");

  } else {
    const ref = workerModel(w);
    const levels = ref ? findModel(ref)?.efforts || [] : [];
    facts.push(`OpenCode agent ${w.agent}${ref ? ` on ${ref}` : ""}`, "not the Claude plan");
    if (levels.length) facts.push(`efforts ${effortLabel(levels)}`);
    if (w.effort) facts.push(`usually ${w.effort}`);
  }
  if (w.readOnly) facts.push("read-only");
  if (w.runs === "codex") facts.push(`can use the network and the user's GitHub sign-in (push, post) in ${w.network ? "every job, read-only ones too (read-only is then only an instruction)" : "edit jobs"}: say in the task when it must not`);
  const ctxFact = workerContextInfo(w).fact;
  if (ctxFact) facts.push(ctxFact);
  const quota = tightestQuota(readings, w.runs, w.model);
  if (quota) facts.push(quotaText(quota));
  if (isDefault) facts.push("the default");
  return `${w.name} (${facts.join(", ")})${w.description ? `: ${w.description}` : ""}`;
}
function workerLines(include = () => true) {
  const { list, def } = workerSet();
  const readings = quotas.read();
  return Object.values(list).filter(include).map(w => workerLine(w, w.name === def, readings));
}
// every effort level any worker's model has, in ladder order
function workerEfforts() {
  const used = new Set();
  for (const w of Object.values(workerSet().list)) for (const e of w.runs === "claude" ? CLAUDE_EFFORTS : w.runs === "codex" ? CODEX_EFFORTS : w.runs === AGY_PROVIDER ? AGY_EFFORTS : findModel(workerModel(w))?.efforts || []) used.add(e);
  const levels = EFFORT_LADDER.filter((l) => used.has(l));
  return levels.length ? levels : FALLBACK_EFFORTS;
}
// ---- what a call may carry ----
// Every argument ends up on a command line, in a path or in a file name, so each is checked before anything
// starts. A value that is not the kind of thing its name says is refused with the reason: a string that begins
// with a dash would be read by a CLI as one of its own options (`--auto` as a session would approve every
// permission prompt of a read-only job), a session id is an id, a working folder exists (a job never falls back to
// this server's own folder without a word), and `files` are full paths.
const SESSION_ID = /^[A-Za-z0-9][\w-]{0,127}$/;
const CONTROL = /[\u0000-\u001f]/;
export function checkArgs(a) {
  if (typeof a.prompt !== "string" || !a.prompt.trim()) return "prompt is required (a string)";
  for (const k of ["worker", "agent", "model", "effort", "session", "directory", "label"]) {
    if (a[k] === undefined) continue;
    // left out, as some clients send it
    if (a[k] === null || a[k] === "") {
      delete a[k];
      continue;
    }
    if (typeof a[k] !== "string") return `\`${k}\` must be a string`;
    if (k !== "label" && CONTROL.test(a[k])) return `\`${k}\` holds a control character`;
    if (k !== "label" && k !== "directory" && /^\s*-/.test(a[k])) return `\`${k}\` may not begin with a dash`;
  }
  if (a.session && !SESSION_ID.test(a.session)) return `"${a.session.slice(0, 60)}" is not a session id; pass the id from a reply's \`session:\` line`;
  if (a.effort && !/^[A-Za-z]{1,16}$/.test(a.effort)) return `"${a.effort.slice(0, 20)}" is not an effort level`;
  for (const k of ["allow_edits"]) {
    if (a[k] === undefined || a[k] === null) continue;
    if (a[k] === "true" || a[k] === "false") a[k] = a[k] === "true"; // a client that sends every value as text
    if (typeof a[k] !== "boolean") return `\`${k}\` must be true or false`;
  }
  if (a.directory) {
    let dir = false;
    try {
      dir = statSync(a.directory).isDirectory();
    } catch {
      // no such path
    }
    if (!dir) return `directory "${a.directory}" does not exist (or is no folder); pass an existing absolute path, or leave it out for ${process.cwd()}`;
    a.directory = resolve(a.directory);
  }
  if (a.files === undefined || a.files === null) delete a.files;
  else {
    if (!Array.isArray(a.files) || a.files.some((f) => typeof f !== "string" || !f.trim() || CONTROL.test(f))) return "`files` must be a list of file paths";
    // a full path can't be taken for an option, whatever its name
    a.files = a.files.map((f) => (isAbsolute(f) ? f : resolve(a.directory || process.cwd(), f)));
  }
  return "";
}

// The worker that ran a session, from the jobs this machine remembers (newest first).
function previousSession(session, exclude) {
  let best = null;
  const see = (s) => {
    if (s?.session === session && s.id !== exclude && s.status !== "queued" && (s.running || s.serviceMode || s.magicContext !== undefined) && (!best || s.started > best.started)) best = s;
  };
  for (const j of jobs.values()) see(j.state);
  let names = [];
  try {
    names = readdirSync(STATE_DIR);
  } catch {
    // no state folder: this instance's own jobs only
  }
  for (const f of names) {
    if (!/^job_[a-z0-9]+_\d+(?:-[a-z0-9-]+)?\.json$/.test(f)) continue;
    // each file by itself: one that can't be read this instant must not hide the session's job in another
    try {
      const raw = readFileSync(join(STATE_DIR, f), "utf8");
      if (raw.includes(JSON.stringify(session))) see(JSON.parse(raw));
    } catch {
      // being rewritten, or deleted meanwhile
    }
  }
  return best;
}
function sessionRunner(session) {
  const previous = previousSession(session);
  return previous?.model ? runnerFromModel(previous.model) : "";
}
// Resolves a call to one worker and rewrites its arguments to what that worker runs. Returns an error text or "".
// `worker` names it; a call written for an older version may name a worker with `agent`; a continued session goes
// back to the worker that ran it; otherwise the default worker. Any other `agent` or `model` is refused: the list
// is the only way in.
function useWorker(a) {
  const { list, def } = workerSet();
  const offer = `Workers: ${Object.keys(list).join(", ") || "(none set up; run node workers.mjs add or use the Claude Workers app)"}`;
  let name = a.worker;
  if (name !== undefined && !list[name]) return `unknown worker "${name}". ${offer}`;
  if (name === undefined && a.agent && list[a.agent]) name = a.agent;
  if (name === undefined && (a.agent || a.model))
    return `${a.model ? `model "${a.model}"` : `agent "${a.agent}"`} is not a worker. This bridge runs only the workers its user set up; pick one with \`worker\`. ${offer}`;
  if (a.worker !== undefined && a.model) return `\`model\` is not accepted: worker "${name}" decides what it runs on. ${offer}`;
  if (name === undefined && a.session) name = previousSession(a.session)?.worker;
  if (name === undefined || !list[name]) name = def;
  const w = list[name];
  if (!w) return `no worker is set up. ${offer}`;
  if (a.session) {
    // A UUID alone cannot distinguish these CLIs. Prefer the recorded runner.
    const kinds = { claude: "Claude Code", codex: "Codex", antigravity: "Antigravity", opencode: "OpenCode" };
    const was = sessionRunner(a.session) || (CLAUDE_SESSION.test(String(a.session))
      ? w.runs === "opencode" ? "claude" : w.runs : "opencode");
    if (was !== w.runs)
      return `session ${a.session} is ${was === "opencode" ? "an" : "a"} ${kinds[was]} session and worker "${name}" runs ${kinds[w.runs]}; pass the worker that started it as \`worker\`. ${offer}`;
  }
  if (workerDeclinesEdits(w, a.allow_edits)) return `worker "${name}" is read-only; run it without allow_edits, or pick another worker. ${offer}`;
  a._w = w;
  a.agent = w.runs === "opencode" ? w.agent : undefined;
  a.model = w.runs === "opencode" ? w.model || undefined : workerModel(w);
  a.effort ||= w.effort || undefined;
  return "";
}

const TOOL_TAIL = () =>
  "A new session starts with NO context: put everything it needs in `prompt` (paths, goal, constraints, output format). Pass `session` to continue an earlier one instead. " +
  "Without `allow_edits` the job is read-only (enforced, not just asked): it can read, search and run read-only commands. " +
  `At most ${MAX_CONCURRENT} jobs run at once on this machine and ${LOCAL_CONCURRENT} per local model; more queue (\`list\` shows them). A job stops after \`timeout_seconds\` (default ${TIMEOUT_MS / 1000}), or \`idle_seconds\` without output (default ${IDLE_MS / 1000}; ${TOOL_IDLE_MS / 1000} while a tool call such as a build is in flight, or a background command the worker started is still running). A worker may move a long build to the background and end its turn: the job stays open while that command runs, and its session goes on by itself when the command ends. Give a job whose builds can be silent for longer than that a larger \`tool_idle_seconds\` and \`timeout_seconds\`.`;
const COMMON_PROPS = () => ({
  prompt: { type: "string", description: "Full, self-contained task description." },
  directory: { type: "string", description: "Working directory for the worker (absolute path). Defaults to this server's cwd." },
  files: { type: "array", items: { type: "string" }, description: "Absolute paths of files to attach to the prompt (a Codex worker sees attached images)." },
  allow_edits: { type: "boolean", description: "Let the worker modify files and run commands (also approves its permission prompts). Default false: a read-only job." },
  session: {
    type: "string",
    description: "Session id returned by an earlier call (the `session:` line). Continues that conversation with all its context: send only the follow-up (review findings, next step), not the whole spec again.",
  },
  timeout_seconds: { type: "number", description: `Wall-clock limit for this job. Default ${TIMEOUT_MS / 1000}, max ${MAX_TIMEOUT_MS / 1000}. Raise it for jobs that run long builds or test suites.` },
  idle_seconds: { type: "number", description: `Stop the job when it prints nothing for this long while no tool call is in flight and no background command it started is running. Default ${IDLE_MS / 1000}, at most the wall-clock limit.` },
  label: { type: "string", description: "A short name for this job, shown in the task list (a few words, e.g. \"card fixes\"). It becomes the tail of the job id: job_k3x_2-card-fixes." },
  tool_idle_seconds: { type: "number", description: `The idle limit while a tool call (a build, a test run) is in flight, or a background command the worker started is still running. Default ${TOOL_IDLE_MS / 1000}, at least idle_seconds, at most the wall-clock limit.` },
});
// What a caller sees: the workers, by name. No model catalog and no agent list: those are not for it to choose from.
const buildWorkerTool = () => {
  const { list, def } = workerSet();
  const { prompt, ...rest } = COMMON_PROPS();
  return {
    name: "run",
    description:
      "Hands a task to a worker (another model working on its own) and returns AT ONCE with a job id. Get the answer, and its session id, with ONE `result` call, which waits until the job ends; to run several, start them all, then pass every id to it as `jobs`. " +
      "The workers are the ones the user set up, listed under `worker`: nothing else can be run, and each line says whether it uses the Claude plan. " +
      TOOL_TAIL(),
    inputSchema: {
      type: "object",
      properties: {
        prompt,
        worker: {
          type: "string",
          enum: Object.keys(list),
          description: `Which worker does the job${def ? ` (default ${def})` : ""}. When the user names one, use it.\n${workerLines().join("\n")}`,
        },
        ...rest,
        effort: {
          type: "string",
          enum: workerEfforts(),
          description: "Reasoning effort, one of the worker's own levels. Omit for the worker's usual one. low: summaries, lookups, mechanical edits. max: hard bugs, a second attempt after a failed fix round.",
        },
      },
      required: ["prompt"],
    },
  };
};

const buildTool = () => (ALLOW_ANY ? buildOpenTool() : buildWorkerTool());
// WORKERS_ALLOW_ANY=1: every OpenCode model and agent is listed and can be asked for.
const buildOpenTool = () => ({
  name: "run",
  description:
    workersText() +
    "Starts a task on another model and returns AT ONCE with a job id. Not a Claude Code background task: no notification comes when it ends; wait for the answer (and its session id) by calling `result` until it is done. To run several, start them all, then pass every id to `result` as `jobs`. " +
    "Models: OpenCode's (default DeepSeek Flash; any other via `model`, listed in its description), or Claude Code itself via `model` claude-code/fable, opus, sonnet or haiku (" +
    "your Claude plan, Claude Code's tools and CLAUDE.md, no MCP servers). " +
    "A new session starts with NO context: put everything it needs in `prompt` (paths, goal, constraints, output format). Pass `session` to continue an earlier one instead. " +
    "Without `allow_edits` the job is read-only (enforced, not just asked): it can read, search and run read-only commands. " +
    `At most ${MAX_CONCURRENT} jobs run at once on this machine and ${LOCAL_CONCURRENT} per local model; more queue (\`list\` shows them). A job stops after \`timeout_seconds\` (default ${TIMEOUT_MS / 1000}), or \`idle_seconds\` without output (default ${IDLE_MS / 1000}; ${TOOL_IDLE_MS / 1000} while a tool call such as a build is in flight, or a background command the worker started is still running). A worker may move a long build to the background and end its turn: the job stays open while that command runs, and its session goes on by itself when the command ends. Give a job whose builds can be silent for longer than that a larger \`tool_idle_seconds\` and \`timeout_seconds\`.`,
  inputSchema: {
    type: "object",
    properties: {
      prompt: { type: "string", description: "Full, self-contained task description." },
      directory: {
        type: "string",
        description: "Working directory for the agent (absolute path). Defaults to this server's cwd.",
      },
      files: {
        type: "array",
        items: { type: "string" },
        description: "Absolute paths of files to attach to the prompt.",
      },
      allow_edits: {
        type: "boolean",
        description: "Let the agent modify files (also auto-approves permission prompts). Default false: runs the read-only agent, which can still read files and run commands such as tests.",
      },
      session: {
        type: "string",
        description:
          "Session id returned by an earlier call (the `session:` line). Continues that conversation with all its context: send only the follow-up (review findings, next step), not the whole spec again.",
      },
      model: {
        type: "string",
        description:
          `provider/id. Default: the agent's own model (${MODEL}#high for ${DEFAULT_AGENT}). claude-code/fable, opus, sonnet or haiku run Claude Code itself (efforts low-max; edit jobs in its auto permission mode).${CODEX_EXE ? " codex/<model> (codex/default: the one Codex is set to) runs the Codex CLI, which can also generate images." : ""}${AGY_EXE ? " antigravity/<model> runs the Antigravity CLI." : ""}` +
          modelsText(),
      },
      effort: {
        type: "string",
        enum: effortEnum(),
        description:
          "Reasoning effort, one of the model's own levels (listed below). Omit for the agent's/model's default. low: summaries, lookups, mechanical edits. max: hard bugs, a second attempt after a failed fix round. none: trivial formatting/extraction.",
      },
      timeout_seconds: {
        type: "number",
        description: `Wall-clock limit for this job. Default ${TIMEOUT_MS / 1000}, max ${MAX_TIMEOUT_MS / 1000}. Raise it for jobs that run long builds or test suites.`,
      },
      idle_seconds: {
        type: "number",
        description: `Stop the job when it prints nothing for this long while no tool call is in flight and no background command it started is running. Default ${IDLE_MS / 1000}, at most the wall-clock limit.`,
      },
      tool_idle_seconds: {
        type: "number",
        description: `The idle limit while a tool call (a build, a test run) is in flight, or a background command the worker started is still running. Default ${TOOL_IDLE_MS / 1000}, at least idle_seconds, at most the wall-clock limit.`,
      },
      label: { type: "string", description: "A short name for this job, shown in the task list (a few words). It becomes the tail of the job id." },
      agent: {
        type: "string",
        description:
          `A named worker (listed in the tool description), or an OpenCode agent for its own instructions and permissions. Default ${DEFAULT_AGENT}. To pick a model, use \`model\`, not an agent.` +
          agentsText(),
      },
    },
    required: ["prompt"],
  },
});

// every level any listed model has, in ladder order
function effortEnum() {
  const used = new Set(shownModels().flatMap((m) => m.efforts));
  const levels = EFFORT_LADDER.filter((l) => used.has(l));
  return levels.length ? levels : FALLBACK_EFFORTS;
}

// ---- a worker does not hand work on ----
// A worker whose own MCP configuration lists this bridge would start it again and could run workers from inside a
// job, each of which could do the same. Claude Code workers load no MCP servers at all. For the others, a copy of
// the bridge that finds itself under a worker refuses `run` (looking at jobs and stopping them still
// works). It knows in two ways: the mark every worker's process gets in its environment, and, because Codex hands
// an MCP server only a few system variables, its own line of parent processes, looked up among the running jobs.
// WORKERS_ALLOW_NESTED=1 in that copy's registration lifts the refusal.
const WORKER_ENV = "WORKERS_INSIDE_WORKER";
const ALLOW_NESTED = process.env.WORKERS_ALLOW_NESTED === "1";
let above; // undefined until asked; then what started this server (a job id), or ""
async function workerAbove() {
  if (ALLOW_NESTED) return "";
  if (above !== undefined) return above;
  if (process.env[WORKER_ENV]) return (above = String(process.env[WORKER_ENV]).slice(0, 80));
  // the job that started this server runs for as long as this server does, so one look settles it
  const running = pendingStates().filter((s) => s.status === "running" && s.childPid && s.owner !== process.pid);
  if (!running.length) return (above = "");
  const line = [process.ppid, ...(await ancestors().catch(() => []))];
  return (above = running.find((s) => line.includes(s.childPid))?.id || "");
}
const NESTED = (by) =>
  `This copy of the bridge was started by a worker (${by}), and a worker does not hand work to other workers. Do the task yourself, and say in your reply what should be given to another worker.`;

const cancelledCalls = new Set(); // ids of tool calls the client gave up on
const resultTool = () => ({
  name: "result",
  description:
    `Waits for jobs started with \`run\` and returns their answers. Pass one \`job\`, or several as \`jobs\`: ONE call waits until any of them ends (up to ${waitLimit()} s), ` +
    "then returns each finished one's reply and session id, and a one-line progress report for each still running. Waiting costs nothing; calling again and again does, so make one call and let it wait. " +
    "With `jobs`, a reply is returned once: call again only while it says jobs are still running; finished ones then show as one line. " +
    "A timed-out, cancelled or failed job returns a short summary (session, files touched, last text, log path), never the raw log.",
  inputSchema: {
    type: "object",
    properties: {
      job: { type: "string", description: "A job id `run` returned (e.g. job_k3x_2)." },
      jobs: { type: "array", items: { type: "string" }, description: "Several job ids: wait for whichever finishes first." },
      wait_seconds: { type: "number", description: `Leave it out to wait as long as allowed (${waitLimit()} s). 0 looks without waiting.` },
    },
  },
});

const CANCEL_TOOL = {
  name: "cancel",
  description:
    "Stop a job from any session (any id `list` shows): kills its verified process tree and interrupts its OpenCode session, builds and tests it started included. " +
    "The reply's `resume:` line says whether the session is idle or still busy. On a job that already timed out or failed it interrupts a session that is still busy. Edits already made stay on disk.",
  inputSchema: {
    type: "object",
    properties: { job: { type: "string", description: "The job id to stop." } },
    required: ["job"],
  },
};

const MESSAGE_TOOL = {
  name: "message",
  description: "Send a follow-up user message to a running job. Returns what the worker transport confirmed. Read the job's progress or final reply with `result`; `list` also shows pending and delivered message counts.",
  inputSchema: {
    type: "object",
    properties: {
      job: { type: "string", description: "The job id returned by `run`." },
      text: { type: "string", description: "The follow-up instruction for the worker." },
    },
    required: ["job", "text"],
  },
};

const LIST_TOOL = {
  name: "list",
  description:
    "Lists queued and running jobs from all sessions: id, owner, model, state, start time, running time, last tool, " +
    "tool call in flight, queue place, pool holders and sessions an ended job left busy in OpenCode. Jobs whose owner exited are listed separately as lost. Any listed id can be passed to `cancel`.",
  inputSchema: { type: "object", properties: {} },
};

// ---- job state, shared through STATE_DIR ----

// Ids carry this instance's pid so two servers never hand out the same one.
const PREFIX = `job_${process.pid.toString(36)}`;
let nextJob = 1;
// A process id comes back (Windows hands one out again within minutes), and with it this prefix: the numbers go on
// after the jobs an earlier server of the same id left in the folder, so no job takes over another's files.
try {
  for (const f of readdirSync(STATE_DIR)) {
    const m = f.startsWith(`${PREFIX}_`) ? /^(\d+)[-.]/.exec(f.slice(PREFIX.length + 1)) : null;
    if (m) nextJob = Math.max(nextJob, Number(m[1]) + 1);
  }
} catch {
  // no state folder yet
}

// ---- which server instance a job belongs to, and whether it is still there ----
// "Its process id is alive" is not enough to call a job's server alive: the id may belong to another program by
// now, and the job would show as running for ever. Each instance keeps a file <state>/instances/<pid> holding a
// token of its own and touches it every few seconds; a job names its instance's token. A job of a server from
// before this (no token) is judged by the process id alone, as it was.
const INSTANCE = randomBytes(8).toString("hex");
const INSTANCE_DIR = join(STATE_DIR, "instances");
const instancePath = (pid) => join(INSTANCE_DIR, String(pid));
function beatInstance() {
  try {
    mkdirSync(INSTANCE_DIR, { recursive: true });
    writeFileSync(instancePath(process.pid), INSTANCE);
  } catch {
    // the state folder is best effort
  }
}
export function ownerAlive(s, now = Date.now()) {
  if (s?.owner === process.pid) return !s.instance || s.instance === INSTANCE;
  return instanceAlive(STATE_DIR, s, SLOT_STALE_MS, now);
}
// Sleep can stale a heartbeat even though its bridge will resume. A live PID with the same
// token still owns the record. An empty token file may be in the middle of a heartbeat write.
function ownerGone(s, now = Date.now()) {
  if (ownerAlive(s, now)) return false;
  if (s.owner === process.pid || !alive(s.owner)) return true;
  try {
    const token = readFileSync(instancePath(s.owner), "utf8");
    return !!token && token !== s.instance;
  } catch (e) {
    return e.code === "ENOENT";
  }
}
// A saved PID can name another program by now. An unreadable or missing birth stamp
// (including legacy jobs) gives no authority to kill a process tree by PID.
async function killJobTree(s, stillRunning = () => true) {
  try {
    if (!await matches({ pid: s.childPid, birth: s.childBirth }) || !stillRunning()) return false;
  } catch {
    return false;
  }
  killPidTree(s.childPid);
  return true;
}
beatInstance();
setInterval(beatInstance, SLOT_BEAT_MS).unref();
process.on("exit", () => {
  try {
    unlinkSync(instancePath(process.pid));
  } catch {
    // never written
  }
});
const jobs = new Map(); // this instance's jobs: id -> { state, promise, child, cancel }
const delivered = new Set(); // jobs whose reply a multi-job result call already returned
const collected = new Set(); // jobs whose reply reached the caller in any way: the list names the others

const statePath = (id) => join(STATE_DIR, `${id}.json`);
const logPath = (id) => join(STATE_DIR, `${id}.jsonl`);
const validId = (id) => typeof id === "string" && /^job_[a-z0-9]+_\d+(?:-[a-z0-9-]+)?$/.test(id);
// A job's label as the tail of its id: lowercase ASCII letters, digits and hyphens, at most 32, none at either end.
export function labelSlug(label) {
  if (typeof label !== "string") return "";
  return label.normalize("NFKD").replace(/[\u0300-\u036f]/g, "").toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+/, "").slice(0, 32).replace(/-+$/, "");
}
// A labelled job also answers to its id without the label, when exactly one job has that id.
export function fullId(id) {
  if (typeof id !== "string" || !/^job_[a-z0-9]+_\d+$/.test(id) || jobs.has(id) || existsSync(statePath(id))) return id;
  const found = new Set([...jobs.keys()].filter((k) => k.startsWith(id + "-")));
  try {
    for (const f of readdirSync(STATE_DIR)) if (f.startsWith(id + "-") && f.endsWith(".json") && validId(f.slice(0, -5))) found.add(f.slice(0, -5));
  } catch {
    // no state folder: this instance's own jobs only
  }
  return found.size === 1 ? [...found][0] : id;
}
// A cancel asked from another server instance: a file the job's owner looks for once a second.
const cancelPath = (id) => join(STATE_DIR, `${id}.cancel`);
const cancelAsked = (id) => existsSync(cancelPath(id));
function askCancel(id) {
  try {
    writeFileSync(cancelPath(id), String(process.pid));
    return true;
  } catch {
    return false;
  }
}
function clearCancel(id) {
  try {
    unlinkSync(cancelPath(id));
  } catch {
    // none was asked
  }
}
const isPending = (s) => s.status === "running" || s.status === "queued";

// True when the state reached the disk. The folder is best effort (this instance still answers from memory), but
// it is made again when something deleted it, and the temporary file never stays behind.
function saveState(state) {
  const tmp = `${statePath(state.id)}.${process.pid}.tmp`;
  for (let attempt = 0; attempt < 2; attempt++) {
    try {
      writeFileSync(tmp, JSON.stringify(state));
      renameSync(tmp, statePath(state.id));
      return true;
    } catch (e) {
      if (e.code === "ENOENT" && attempt === 0) {
        try {
          mkdirSync(STATE_DIR, { recursive: true });
          continue;
        } catch {
          // no folder: memory only
        }
      }
      try {
        unlinkSync(tmp);
      } catch {
        // never written
      }
      return false;
    }
  }
  return false;
}

// A job's state as an object, or null: a file that holds anything else (cut short, or not a job's) is no state.
function readState(id) {
  if (!validId(id)) return null;
  try {
    const s = JSON.parse(readFileSync(statePath(id), "utf8"));
    return s && typeof s === "object" && !Array.isArray(s) && typeof s.status === "string" ? s : null;
  } catch {
    return null;
  }
}


function prune() {
  for (const [k, j] of jobs) if (j.state.status !== "running" && j.state.status !== "queued" && Date.now() - j.state.finished > KEEP_MS) jobs.delete(k);
}

function startJob(args) {
  const slug = labelSlug(args.label);
  const id = `${PREFIX}_${nextJob++}${slug ? `-${slug}` : ""}`;
  const wall = clampMs(args.timeout_seconds, TIMEOUT_MS, MAX_TIMEOUT_MS);
  const idle = Math.min(clampMs(args.idle_seconds, IDLE_MS, MAX_TIMEOUT_MS), wall);
  const toolIdle = Math.min(Math.max(idle, clampMs(args.tool_idle_seconds, TOOL_IDLE_MS, MAX_TIMEOUT_MS)), wall);
  const state = {
    id,
    owner: process.pid,
    instance: INSTANCE,
    status: "queued",
    started: Date.now(),
    directory: args.directory || process.cwd(),
    session: args.session || "",
    timeoutMs: wall,
    idleMs: idle,
    toolIdleMs: toolIdle,
    lastTool: "",
    files: [],
    reply: "",
    ok: false,
    log: logPath(id),
  };
  if (slug) state.label = args.label.trim().slice(0, 80);
  const job = { state, child: null, cancelled: false };
  if (args._w) state.worker = args._w.name; // a continued session goes back to this worker
  const ref = resolveModel(args);
  const local = findModel(ref)?.local ? localPool(ref) : null;
  state.model = ref;
  const effort = args.effort || args._w?.effort; // empty: the CLI's own default
  if (effort) state.effort = String(effort);
  job.promise = limited(job, local, () => (job.cancelled ? finish(job, "cancelled", "cancelled before it started") : runAgent(job, args)));
  jobs.set(id, job);
  clearCancel(id); // a request left for an earlier job of this id is not for this one
  saveState(state);
  prune();
  return id;
}

function clampMs(seconds, fallback, max) {
  const s = Number(seconds);
  return Number.isFinite(s) && s > 0 ? Math.min(s * 1000, max) : fallback;
}

// child.kill() leaves opencode's own children (dotnet, builds) running on Windows: kill the whole tree.
function killPidTree(pid) {
  if (!pid) return;
  if (process.platform === "win32") {
    // a client may start the server without SystemRoot; a taskkill that can't start must not take the server down
    const sys = process.env.SystemRoot || process.env.windir || "C:\\Windows";
    try {
      spawn(join(sys, "System32", "taskkill.exe"), ["/PID", String(pid), "/T", "/F"], { windowsHide: true, stdio: "ignore", env: { SystemRoot: sys } }).on("error", () => {});
    } catch {
      // nothing more to try
    }
  } else {
    try {
      process.kill(-pid, "SIGKILL"); // the child is spawned detached, so it leads its own group
    } catch {
      try {
        process.kill(pid, "SIGKILL");
      } catch {
        // already gone
      }
    }
  }
}

const stripAnsi = (s) => s.replace(/\u001b\[[0-9;?]*[ -/]*[@-~]/g, "");
const clean = (s) => String(s ?? "").replace(/§\d+§ ?/g, "").trim();
// A CLI's events are read as they come, and a field that is not what it should be (another version, a cut line)
// must never reach code that would throw on it: text is a string or nothing.
const str = (v) => (typeof v === "string" ? v : "");

// Keeps the head and the tail of a long text; the full text stays in the job's files.
function cap(text, max, where) {
  if (text.length <= max) return text;
  const half = Math.floor((max - 200) / 2);
  return `${text.slice(0, half)}\n\n[… ${text.length - 2 * half} characters cut; full output in ${where} …]\n\n${text.slice(-half)}`;
}

// ---- idle limits, tool calls in flight, and the one-line statistics (no file or process access: tested directly) ----

// `shell "cargo build --release"`: the tool and the first 80 characters of what it runs or reads.
export function toolLabel(name, input) {
  const i = input && typeof input === "object" ? input : {};
  const what = [i.command, i.cmd, i.description, i.filePath, i.file_path, i.path, i.pattern].find((v) => typeof v === "string" && v.trim());
  return what ? `${name} "${what.replace(/\s+/g, " ").trim().slice(0, 80)}"` : String(name);
}

// Which idle limit applies and whether it has run out. A tool call that started and has not ended (`flight`) is
// activity in itself: a build prints nothing through OpenCode for many minutes, so the longer limit applies then.
export function idleVerdict({ quietMs, idleMs, toolIdleMs, flight }) {
  const limitMs = flight ? Math.max(idleMs, toolIdleMs) : idleMs;
  return { limitMs, expired: quietMs > limitMs };
}

export function idleReason({ limitMs, flight, now = Date.now() }) {
  const base = `no output for ${Math.round(limitMs / 1000)}s`;
  if (!flight) return `${base}, no tool call in flight`;
  if (flight.unknown) return `${base} inside an open step (OpenCode could not say which tool was running)`;
  return `${base} while ${flightPhrase(flight, now)}`;
}
export function flightPhrase(flight, now = Date.now()) {
  const t = Math.round((now - flight.since) / 1000);
  return flight.background ? `${flight.label} had been running for ${t}s` : `tool ${flight.label} was in flight for ${t}s`;
}

// Background work the worker started and its runtime is waiting for, read from the job's own event stream, so it
// counts as activity (the longer idle limit applies) instead of the job being ended as silent:
// - OpenCode's `run` ends a turn with `background_wait` {jobs: [{id, kind, title}]} and then waits; when a job ends,
//   its result reaches the session, which runs again. The event comes again only when the count changes, and the
//   run exits once none are left, so the last list holds until the run ends.
// - Claude Code (`-p`) sends `background_tasks_changed` {tasks: [{task_id, task_type, description}]} on every change
//   and stays up after its result while a task runs; the task's notification starts its next turn.
// Returns undefined for any other event, null when nothing runs in the background, else a flight that keeps the
// time the background work began. The tool idle limit and the wall-clock limit still end a job whose background
// command hangs.
export function backgroundUpdate(ev, prev, now = Date.now()) {
  let list;
  if (ev?.type === "background_wait" && Array.isArray(ev.jobs)) list = ev.jobs;
  else if (ev?.type === "system" && ev.subtype === "background_tasks_changed" && Array.isArray(ev.tasks)) list = ev.tasks;
  else return undefined;
  const jobs = list.filter((j) => j && typeof j === "object");
  if (!jobs.length) return null;
  const j = jobs[0];
  const kind = String(j.kind || (j.task_type === "local_bash" ? "shell" : j.task_type) || "job");
  const what = typeof j.title === "string" ? j.title : typeof j.description === "string" ? j.description : "";
  const more = jobs.length > 1 ? ` and ${jobs.length - 1} more` : "";
  return { label: `background ${toolLabel(kind, { command: what })}${more}`, since: prev?.since ?? now, background: true, count: jobs.length };
}

// Searches the newest messages of an OpenCode session (`session.messages`) for a tool call that is running:
// { type: "tool", name, state: { status: "running", input }, time: { created, ran } }.
export function findRunningTool(data, now = Date.now()) {
  const when = (v) => (typeof v === "number" && v > 1e11 ? v : typeof v === "string" && !Number.isNaN(Date.parse(v)) ? Date.parse(v) : 0);
  let found = null;
  const walk = (v, depth) => {
    if (found || !v || typeof v !== "object" || depth > 8) return;
    if (!Array.isArray(v) && v.type === "tool" && typeof v.name === "string" && v.state?.status === "running") {
      found = { label: toolLabel(v.name, v.state.input), since: when(v.time?.ran) || when(v.time?.created) || now };
      return;
    }
    for (const x of Array.isArray(v) ? v : Object.values(v)) walk(x, depth + 1);
  };
  walk(data, 0);
  return found;
}

const secs = (ms) => `${Math.max(0, Math.round(ms / 1000))}s`;
export function statsLine({ tools, totalMs, peakIdleMs, lastTool }) {
  return `${tools} tool call${tools === 1 ? "" : "s"} · total ${secs(totalMs)} · peak idle ${secs(peakIdleMs)} · last tool ${lastTool || "(none)"}`;
}

// What to tell the caller about continuing the session of a job that was stopped.
export function resumeNote({ claude, session, interrupted, busy }) {
  if (!session) return "resume: no session was created; start a new job";
  if (claude) return "resume: its process tree was killed; the session can be continued right away";
  if (busy === false) return `resume: OpenCode reports the session idle${interrupted ? " (its run was interrupted)" : ""}; it can be continued right away`;
  if (busy === true)
    return (
      "resume: the session is STILL BUSY in OpenCode after an interrupt request: a tool it started (a build) may still be running, and a continued job would wait behind it in silence. " +
      'Before continuing, check `list` ("Sessions still busy") or call `cancel` on this job again'
    );
  return (
    `resume: OpenCode could not be asked whether the session is still busy${interrupted ? " (it accepted the interrupt)" : ""}. ` +
    "If a continued job stays silent, the old run is still going: wait a minute, look at `list`, or call `cancel` on this job again"
  );
}

// ---- stopping a session inside OpenCode's background service ----
// `opencode run` only talks to the service (`opencode serve --service`); the session's loop and the processes its
// tools start live there, not under the `run` process this server spawned and can kill.

const ocSession = (s) => (s.session && !CLAUDE_SESSION.test(s.session) && !String(s.model || "").startsWith(`${CLAUDE_PROVIDER}/`) ? s.session : "");

// The ids of the sessions the service is executing now (`session.active`), or null when it can't be asked.
async function activeSessions(mode) {
  try {
    const act = await ocApi("session.active", [], 8000, mode);
    if (Array.isArray(act)) return act.map((x) => (typeof x === "string" ? x : x?.sessionID || x?.id)).filter(Boolean);
    return act && typeof act === "object" ? Object.keys(act) : null;
  } catch {
    return null;
  }
}
const sessionBusy = async (session, mode) => (await activeSessions(mode))?.includes(session) ?? null;

// The session's newest assistant messages. OpenCode 2.3 names the operation `session.message.list`; older ones
// `session.messages`. The name that answered is kept, so the other is not asked again.
let messagesOp = "session.message.list";
async function sessionMessages(session, mode) {
  const ask = (op) => ocApi(op, [`sessionID=${session}`, "limit=3", "order=desc", "type=assistant"], 8000, mode);
  try {
    return await ask(messagesOp);
  } catch (e) {
    if (!/not found|unknown operation/i.test(String(e?.message))) throw e;
    messagesOp = messagesOp === "session.messages" ? "session.message.list" : "session.messages";
    return ask(messagesOp);
  }
}

// OpenCode's service went away under a job (it restarted, or another OpenCode version took it over): the `run`
// client reports a transport error and exits. The session and what it did are intact, so the job can go on in it.
export const serviceDropped = (errors) => errors.some((e) => /Transport: |ECONNRESET|ECONNREFUSED|socket connection was closed|Background service/i.test(e));
const RESUMES = envNumber("WORKERS_OPENCODE_RESUMES", 2);
const RESUME_WAIT_MS = envNumber("WORKERS_OPENCODE_RESUME_WAIT_MS", 5000);
const RESUME_PROMPT =
  "The connection to OpenCode's service was lost while you were working on this task, and it is back now. " +
  "A command that was running at that moment did not finish: check what it left behind before relying on it. " +
  "Then carry on with the task from where you stopped, and reply as the task asked.";

async function missingSignIn(svc, model, cwd, effort) {
  if (!model.includes("/")) return "";
  const models = await profile.listedModels(svc, cwd);
  profile.recordModelLimits(models);
  const current = models.find(entry => refOf(entry).toLowerCase() === model.toLowerCase());
  if (!current)
    return `Model "${model}" is missing from the OpenCode worker catalog. The worker config copy may be stale. It refreshes for new jobs as soon as the current OpenCode workers finish.`;
  if (current.enabled === false || (current.type && current.type !== "chat") || (current.status && !/^(active|beta)$/.test(current.status)))
    return `Model "${model}" is unavailable for OpenCode workers.`;
  if (effort && svc) {
    const levels = (current.variants || []).map(v => v.id);
    if (!levels.includes(effort))
      return levels.length ? `${model} has effort levels ${levels.join(", ")}; "${effort}" is not one of them` : `${model} has no effort levels; leave \`effort\` out`;
  }
  const provider = current.providerID;
  const free = svc ? isFree(current) : findModel(model)?.free;
  if (isLocal(current, profile.providerBaseURLs(cwd)) || free) return "";
  const rows = await profile.integrations(svc, cwd);
  const available = await profile.availableProviders(svc,cwd,models);
  const status = profile.signInStatus(rows, provider, available);
  // The standalone auth list contains only connected integrations. A remote worker
  // still needs an actionable error when its provider is absent from that list.
  if (status !== "Missing" && status !== "Sign in again" && (svc || available.get(provider) === true || rows.some(r => r.id === provider))) return "";
  const helper = fileURLToPath(new URL("./bridge-auth.mjs", import.meta.url));
  return `Worker provider "${provider}" ${status === "Sign in again" ? "needs a fresh sign-in" : "has no sign-in"}. Sign in for workers in Claude Workers › Workers, or run: node "${helper}" login ${provider}`;
}

// Asks the service to interrupt the session's run (`session.interrupt`), then looks whether it went idle.
async function stopSession(session, mode) {
  let interrupted = null;
  try {
    interrupted = !!(await ocApi("session.interrupt", [`sessionID=${session}`], 8000, mode))?.interrupted;
  } catch {
    // an OpenCode without this call, or no service running
  }
  let busy = null;
  for (let i = 0; i < 4; i++) {
    await sleep(i ? 1500 : 400);
    busy = await sessionBusy(session, mode);
    if (busy !== true) break;
  }
  return { interrupted, busy };
}

// Reads one OpenCode JSON event into the job's running summary.
function absorb(job, acc, ev) {
  const s = job.state;
  if (str(ev.sessionID) && !s.session) s.session = ev.sessionID;
  const part = ev.part && typeof ev.part === "object" ? ev.part : {};
  if (ev.type === "text" && str(part.text)) acc.texts.push(part.text);
  if (ev.type === "step_finish") {
    if (typeof part.cost === "number") acc.cost += part.cost;
    acc.reasoning += Number(part.tokens?.reasoning) || 0;
  }
  // a provider that can't be reached shows up as retries, not errors: keep the latest so it's visible
  if (ev.type === "retry") s.retry = `attempt ${ev.attempt}: ${String(ev.error?.message || "").slice(0, 160)}`;
  else if (ev.type === "step_finish" || ev.type === "text") s.retry = "";
  if (ev.type === "error") acc.errors.push(cap(JSON.stringify(ev.error ?? part ?? ev), 1000, s.log));
  // a step is the model's turn plus the tool calls it made: between its start and its finish a tool may be running
  if (ev.type === "step_start") acc.stepOpen = true;
  if (ev.type === "step_finish") acc.stepOpen = false;
  const bg = backgroundUpdate(ev, acc.background);
  if (bg !== undefined) acc.background = bg;
  const tool = str(part.tool) || (ev.type === "tool_use" ? str(ev.tool) : "");
  if (tool) {
    s.lastTool = tool;
    const input = part.state?.input || part.input || {};
    // OpenCode 2.x reports a tool call once, when it has ended; a version that also reports the start is followed too
    const key = part.id || part.callID || `${tool}#${acc.tools}`;
    if (/^(running|pending)$/.test(part.state?.status || "")) acc.flights.set(key, { label: toolLabel(tool, input), since: Date.now() });
    else {
      acc.flights.delete(key);
      acc.tools++;
    }
    const file = input.filePath || input.file_path || input.path;
    if (typeof file === "string" && /^(edit|write|patch|multiedit|apply_patch)$/i.test(tool) && !s.files.includes(file)) s.files.push(file);
  }
}

// Counts the job's tool calls, total time and longest silent stretch into its state; returns them as one line.
function stats(job, acc) {
  const s = job.state;
  const now = Date.now();
  s.tools = acc.tools;
  s.peakIdleMs = Math.max(acc.peakIdle, now - (s.lastEvent || now));
  const waited = (s.running || now) - s.started;
  return statsLine({ tools: s.tools, totalMs: now - (s.running || s.started), peakIdleMs: s.peakIdleMs, lastTool: s.lastTool }) + (waited >= 1000 ? ` · queued ${secs(waited)} first` : "");
}

function summary(job, acc, status, reason, note = "") {
  const s = job.state;
  const last = clean(acc.texts.join("\n\n"));
  const lines = [
    `status: ${status} (${reason})`,
    `stats: ${stats(job, acc)}`,
    `session: ${s.session || "(none)"}${s.session ? " (pass as `session` to continue or ask what it got done)" : ""}`,
    `files edited: ${s.files.length ? s.files.join(", ") : "(none reported)"}`,
  ];
  if (note) lines.splice(3, 0, note);
  if (s.note) lines.push(`note: ${s.note}`);
  if (acc.errors.length) lines.push(`errors: ${acc.errors.slice(-3).join("\n")}`);
  if (s.retry) lines.push(`provider retrying (${s.retry})`);
  if (acc.stderr.trim()) lines.push(`stderr (tail): ${stripAnsi(acc.stderr).trim().slice(-800)}`);
  lines.push(`last text: ${last ? (last.length > LAST_TEXT ? "…" + last.slice(-LAST_TEXT) : last) : "(none)"}`);
  lines.push(`log: ${s.log}`);
  return lines.join("\n");
}

function finish(job, status, reply, ok = false) {
  const s = job.state;
  if (s.status !== "running" && s.status !== "queued") return s;
  s.status = status;
  s.ok = ok;
  if (s.previousConfig) reply += `\nworker service: ${s.profileNote}`;
  const messages = messageProgress(s);
  s.reply = cap(messages ? `${reply}\n${messages}` : reply, MAX_REPLY, s.log);
  s.finished = Date.now();
  // the end of a job is what other instances wait for: when the file can't be replaced this instant (Windows, while
  // another process reads it), try again shortly instead of leaving it "running" on disk
  if (!saveState(s)) for (const ms of [200, 1000, 5000]) setTimeout(() => saveState(s), ms).unref();
  releaseJob(s.id);
  clearCancel(s.id);
  return s;
}

// Reads one Claude Code stream-json event into the job's running summary.
function absorbClaude(job, acc, ev) {
  const s = job.state;
  if (str(ev.session_id) && !s.session) s.session = ev.session_id;
  if (ev.type === "assistant")
    for (const c of Array.isArray(ev.message?.content) ? ev.message.content : []) {
      if (!c || typeof c !== "object") continue;
      if (c.type === "text" && str(c.text)) {
        acc.texts.push(c.text);
        (acc.claudeTurnTexts ??= []).push(c.text);
      }
      if (c.type === "tool_use") {
        s.lastTool = String(c.name);
        acc.tools++;
        if (c.id) acc.flights.set(c.id, { label: toolLabel(c.name, c.input), since: Date.now() });
        const file = c.input?.file_path || c.input?.notebook_path;
        if (typeof file === "string" && /^(Edit|Write|MultiEdit|NotebookEdit)$/.test(c.name) && !s.files.includes(file)) s.files.push(file);
      }
    }
  // a tool call ends with its result, which comes back as a user message
  if (ev.type === "user" && Array.isArray(ev.message?.content)) for (const c of ev.message.content) if (c?.type === "tool_result") acc.flights.delete(c.tool_use_id);
  if (ev.type === "result") acc.flights.clear();
  const bg = backgroundUpdate(ev, acc.background);
  if (bg !== undefined) acc.background = bg;
  if (ev.type === "system" && ev.subtype === "api_retry") s.retry = `attempt ${ev.attempt}: ${String(ev.error || "").slice(0, 160)}`;
  else if (ev.type === "assistant") s.retry = "";
  if (ev.type === "result") {
    const answer = str(ev.result) || acc.claudeTurnTexts?.join("\n\n");
    if (answer) (acc.claudeAnswers ??= []).push(answer);
    acc.claudeTurnTexts = [];
    acc.cost = Number(ev.total_cost_usd) || 0;
    acc.claudeError = ev.is_error ? String(str(ev.result) || str(ev.subtype) || "error").slice(0, 1000) : "";
  }
}

function claudeInput(child, state, acc, ended) {
  const initial = randomUUID();
  const pending = new Map();
  let hasResult = false;
  let closing = false;
  let settleTimer;
  const closeWhenSettled = () => {
    clearTimeout(settleTimer);
    if (!hasResult || acc.background || acc.flights.size || closing || ended()) return;
    if (!pending.size) {
      closing = true;
      child.stdin.end();
    } else {
      // An older CLI can omit UUIDs, and a hook can drop input without generating a result.
      // Leave time for an already queued turn to start without treating a missing receipt as delivery.
      settleTimer = setTimeout(() => {
        for (const message of pending.values()) message.unconfirmed = true;
        pending.clear();
        saveState(state);
        closeWhenSettled();
      }, Math.min(15000, state.idleMs / 2)).unref();
    }
  };
  const write = async (text, id) => {
    if (closing || ended() || !child.stdin.writable || child.exitCode !== null || child.signalCode !== null)
      throw Error("Claude Code has stopped accepting input for this job.");
    const message = { id, delivered: false };
    pending.set(id, message);
    const frame = {
      type: "user", uuid: id, message: { role: "user", content: text },
      parent_tool_use_id: null, priority: "next", client_composed: true,
    };
    try {
      await new Promise((resolve, reject) => child.stdin.write(JSON.stringify(frame) + "\n", (err) => err ? reject(err) : resolve()));
    } catch (err) {
      pending.delete(id);
      closeWhenSettled();
      throw err;
    }
    if (id !== initial) {
      (state.messages ??= []).push(message);
      saveState(state);
    }
    if (hasResult) closeWhenSettled();
    return "written";
  };
  return {
    start: (text) => write(text, initial),
    send: write,
    onFrame(event) {
      if (event.type === "result") {
        const answered = Array.isArray(event.user_message_uuids) ? event.user_message_uuids : [event.user_message_uuid];
        if (!hasResult) pending.delete(initial);
        hasResult = true;
        for (const id of answered) {
          const message = pending.get(id) ?? state.messages?.find((entry) => entry.id === id);
          if (message) {
            message.delivered = true;
            delete message.unconfirmed;
          }
          pending.delete(id);
        }
        saveState(state);
      }
      if (event.type === "result" || event.type === "assistant" || event.type === "user" || event.type === "stream_event" ||
          (event.type === "system" && ["background_tasks_changed", "api_retry"].includes(event.subtype)))
        setImmediate(closeWhenSettled);
    },
    close: () => clearTimeout(settleTimer),
    unsettled: () => [...pending.keys()].some((id) => id !== initial),
  };
}

function codexAppServer(child, job, acc, options, ended, onCompleted) {
  const state = job.state;
  const requests = new Map();
  const steering = new Map();
  let nextId = 0;
  let threadId;
  let turnId;
  let completed = false;
  let turnRequested = false;
  let unarchive;
  let finishInterrupt;
  const send = (frame) => new Promise((resolve, reject) =>
    child.stdin.write(JSON.stringify(frame) + "\n", (err) => err ? reject(err) : resolve()));
  const request = (method, params, timeout) => new Promise((resolve, reject) => {
    const id = ++nextId;
    const settle = (err, value) => {
      clearTimeout(timer);
      requests.delete(id);
      if (err) reject(err); else resolve(value);
    };
    const timer = timeout && setTimeout(() => settle(Error(`Codex did not confirm ${method}.`)), timeout);
    requests.set(id, settle);
    void send({ id, method, params }).catch(settle);
  });
  const inputText = (text) => ({ type: "text", text, text_elements: [] });
  return {
    async start(text) {
      await request("initialize", { clientInfo: { name: "claude-workers", version: VERSION } });
      if (ended()) return;
      await send({ method: "initialized" });
      const { session, cwd, model, effort, images, sandbox, approvalPolicy, approvalsReviewer, config, temp } = options;
      const settings = { cwd, model: model || undefined, sandbox, approvalPolicy, approvalsReviewer, ...(config ? { config } : {}) };
      const openThread = () => session
        ? request("thread/resume", { ...settings, threadId: session })
        : request("thread/start", settings);
      let opened;
      try { opened = await openThread(); }
      catch (error) {
        const archived = /\bsession\s+[`'"]?([\da-f-]+)[`'"]?\s+is archived\b/i.exec(error.message);
        if (!session || archived?.[1]?.toLowerCase() !== session.toLowerCase() || ended()) throw error;
        try { await request("thread/unarchive", { threadId: session }, 10000); }
        catch (unarchiveError) {
          const unsupported = unarchiveError.code === -32601 ||
            /(?:unknown|unrecognized|unsupported) (?:method|variant).*thread\/unarchive/i.test(unarchiveError.message);
          if (!unsupported || ended()) throw unarchiveError;
          unarchive = new Promise((resolve, reject) => {
            execFile(CODEX_EXE, ["unarchive", session], { cwd, env: codexEnv(cwd, temp), windowsHide: true, timeout: 10000 },
              err => err ? reject(Error(`Codex could not unarchive session ${session} using its CLI.`)) : resolve());
          });
          await unarchive;
        }
        if (ended()) return;
        opened = await openThread();
      }
      const { thread } = opened;
      if (!str(thread?.id)) throw Error("Codex did not return a thread id.");
      threadId = state.session = thread.id;
      saveState(state);
      if (ended()) return;
      turnRequested = true;
      const { turn } = await request("turn/start", {
        threadId, cwd, effort: effort || undefined,
        input: [inputText(text), ...images.map((path) => ({ type: "localImage", path }))],
      });
      if (!str(turn?.id)) throw Error("Codex did not return a turn id.");
      if (!completed) turnId = turn.id;
    },
    async steer(text, id) {
      if (ended() || completed || !turnId) throw Error("Codex has no active turn for this job.");
      const expectedTurnId = turnId;
      const record = { id, delivered: false };
      steering.set(id, record);
      try {
        const response = await request("turn/steer", { threadId, expectedTurnId, clientUserMessageId: id, input: [inputText(text)] }, 8000);
        if (response?.turnId !== expectedTurnId) throw Error("Codex did not confirm the expected turn.");
        (state.messages ??= []).push(record);
        saveState(state);
        return "accepted for turn";
      } catch (err) {
        steering.delete(id);
        throw err;
      }
    },
    async interrupt() {
      if (!turnId || completed || !child.stdin.writable) return;
      const stopped = new Promise((resolve) => { finishInterrupt = resolve; });
      await Promise.race([request("turn/interrupt", { threadId, turnId }, 1500).then(() => stopped).catch(() => {}), sleep(1500)]);
    },
    close() {
      for (const settle of requests.values()) settle(Error("Codex app-server closed the connection."));
      finishInterrupt?.();
    },
    completed: () => completed,
    turnRequested: () => turnRequested,
    waitForUnarchive: () => unarchive?.catch(() => {}),
    onFrame(frame) {
      const { id, method, params, result, error } = frame;
      if (id !== undefined) {
        if (method) {
          // Match exec's headless behavior. Auto-review runs inside Codex before any client approval.
          const response = method === "mcpServer/elicitation/request"
            ? { id, result: { action: "cancel", content: null } }
            : { id, error: { code: -32603, message: `${method} is unavailable in a headless worker.` } };
          void send(response).catch(() => {});
        } else requests.get(id)?.(error ? Object.assign(Error(str(error.message) || "Codex RPC failed."), { code: error.code }) : null, result);
        return;
      }
      if (!params || (params.threadId && params.threadId !== threadId)) return;
      if (method === "turn/started") {
        turnId = str(params.turn?.id) || turnId;
        absorbCodex(job, acc, { type: "turn.started" });
      }
      if (method === "item/started" || method === "item/completed") {
        const item = params.item;
        if (!item || (params.turnId && turnId && params.turnId !== turnId)) return;
        if (method === "item/completed" && item.type === "userMessage") {
          const message = steering.get(item.clientId);
          if (message) { message.delivered = true; saveState(state); }
        }
        const types = { agentMessage: "agent_message", commandExecution: "command_execution", mcpToolCall: "mcp_tool_call", webSearch: "web_search", fileChange: "file_change" };
        absorbCodex(job, acc, { type: method.replace("/", "."), item: { ...item, type: types[item.type] } });
      }
      if (method === "thread/tokenUsage/updated") {
        const usage = params.tokenUsage?.total ?? params.tokenUsage?.last;
        if (usage) {
          acc.tokens = (Number(usage.inputTokens) || 0) + (Number(usage.outputTokens) || 0);
          acc.reasoning = Number(usage.reasoningOutputTokens) || 0;
        }
      }
      if (method === "error") absorbCodex(job, acc, { type: "error", message: params.error?.message });
      if (method === "turn/completed" && !completed && params.turn?.id && (!turnId || turnId === params.turn.id)) {
        completed = true;
        acc.flights.clear();
        if (params.turn.status !== "completed") acc.errors.push(str(params.turn.error?.message) || `Codex turn ${params.turn.status}.`);
        finishInterrupt?.();
        if (!ended()) {
          onCompleted();
        }
      }
    },
  };
}

// Reads one normalized Codex event into the job's running summary:
// thread.started {thread_id}, item.started / item.completed {item: {id, type, …}}, turn.completed {usage},
// turn.failed {error}, error {message}. The last agent_message is the reply. An item of type "error" is a notice
// (a config key Codex ignores), not a failure. Generated images are not in the stream: see codexImages.
export function absorbCodex(job, acc, ev) {
  const s = job.state;
  if (ev.type === "thread.started" && str(ev.thread_id) && !s.session) s.session = ev.thread_id;
  const item = ev.item && typeof ev.item === "object" ? ev.item : null;
  if (item && (ev.type === "item.started" || ev.type === "item.completed")) {
    const ended = ev.type === "item.completed";
    const call =
      item.type === "command_execution" ? ["shell", { command: codexCommand(item.command) }]
      : item.type === "mcp_tool_call" ? [`${str(item.server) || "mcp"}.${str(item.tool) || "tool"}`, {}]
      : item.type === "web_search" ? ["web_search", { description: item.query }]
      : item.type === "file_change" ? ["apply_patch", { path: Array.isArray(item.changes) ? item.changes[0]?.path : undefined }]
      : null;
    if (item.type === "agent_message" && ended && str(item.text)) {
      acc.texts.push(item.text);
      acc.final = item.text;
      s.retry = "";
    }
    if (call) {
      const key = str(item.id) || `${call[0]}#${acc.tools}`;
      s.lastTool = call[0];
      if (ended) {
        acc.flights.delete(key);
        acc.tools++;
      } else acc.flights.set(key, { label: toolLabel(...call), since: Date.now() });
    }
    if (item.type === "file_change" && ended)
      for (const c of Array.isArray(item.changes) ? item.changes : []) if (typeof c?.path === "string" && !s.files.includes(c.path)) s.files.push(c.path);
  }
  if (ev.type === "turn.started") acc.final = undefined;
  if (ev.type === "turn.completed") {
    acc.flights.clear();
    acc.tokens = (acc.tokens || 0) + (Number(ev.usage?.input_tokens) || 0) + (Number(ev.usage?.output_tokens) || 0);
    acc.reasoning += Number(ev.usage?.reasoning_output_tokens) || 0;
  }
  // a stream that dropped is retried by Codex itself and reported as an error event; a turn that failed is final
  if (ev.type === "error") s.retry = String(ev.message || "").slice(0, 160);
  if (ev.type === "turn.failed") acc.errors.push(String(ev.error?.message || "the turn failed").slice(0, 1000));
}

function openCodePending(state) {
  return state.serviceMode && state.serviceMode !== "standalone"
    ? (state.messages || []).filter((message) => !message.delivered && !message.withdrawn) : [];
}

async function withdrawOpenCodeMessages(state, svc) {
  const pending = openCodePending(state);
  if (!pending.length) return true;
  if (!svc || !state.session) return false;
  const path = `/api/session/${encodeURIComponent(state.session)}`;
  await Promise.all(pending.map(async (message) => {
    const id = encodeURIComponent(message.id);
    try {
      await profile.api(svc, `${path}/inbox/${id}`, { method: "DELETE", timeout: 3000 });
      try {
        const { data } = await profile.api(svc, `${path}/message/${id}`, { timeout: 2000 });
        if (data?.type === "user" && data.id === message.id) message.delivered = true;
      } catch (err) {
        if (err.message === "Worker OpenCode API returned HTTP 404.") message.withdrawn = true;
      }
    } catch {
      // Keep the record for a later cleanup before this session resumes.
    }
  }));
  saveState(state);
  return !openCodePending(state).length;
}

function cleanAgy(text) {
  return str(text).replace(/^.*Attempting to perform the InitializeDefaultDrives operation on the 'FileSystem' provider failed\.[^\S\r\n]*(?:\r?\n|$)/gm, "");
}

function agyAutoWarning(text) {
  return cleanAgy(text).split(/\r?\n/).find(line =>
    /\bauto(?:[- ](?:mode|approval)|\b)/i.test(line) &&
    /unavailable|not (?:available|supported|enabled|eligible)|unsupported|fall(?:s|ing)? back|requires|disabled|cannot/i.test(line));
}

function agyInput(child, state, acc, { readOnly, ended, abort }) {
  const pending = [];
  let closing = false;
  let results = 0;
  let resumes = 0;
  let turnText = "";
  const closeWhenSettled = () => {
    if (!closing && results && !pending.length) {
      closing = true;
      child.stdin.end();
    }
  };
  const write = async (text, id) => {
    if (closing || ended() || !child.stdin.writable || child.exitCode !== null || child.signalCode !== null)
      throw Error("Antigravity has stopped accepting input for this job.");
    const message = { id, delivered: false };
    pending.push(message);
    const frame = { event: "user", message: { content: text } };
    try {
      await new Promise((resolve, reject) => child.stdin.write(JSON.stringify(frame) + "\n", error => error ? reject(error) : resolve()));
    } catch (error) {
      const index = pending.indexOf(message);
      if (index !== -1) pending.splice(index, 1);
      closeWhenSettled();
      throw error;
    }
    if (id) {
      (state.messages ??= []).push(message);
      saveState(state);
    }
    return "queued; runs after the current turn";
  };
  const rejectAutoFallback = (warning) => {
    if (readOnly || !warning || ended()) return;
    acc.errors.push("Antigravity's auto mode is unavailable on this machine: " + warning);
    void abort("failed", "Antigravity could not start in auto mode");
  };
  const onStep = (step) => {
    if (step.step_type === "agent_response") {
      turnText += str(step.text_delta);
      acc.texts = [turnText];
    }
    if (step.step_type !== "tool") return;
    const name = str(step.tool_name || step.tool_info?.name) || "tool";
    const params = step.tool_info?.parameters;
    const file = str(params?.Path || params?.FilePath || params?.TargetFile || params?.AbsolutePath || params?.path || params?.file_path);
    const label = name === "run_command"
      ? toolLabel(name, { command: cleanAgy(params?.CommandLine) }) : file ? name + " " + cleanAgy(file) : name;
    state.lastTool = label;
    if (step.state === "ACTIVE") {
      if (!acc.flights.has(step.step_index)) acc.flights.set(step.step_index, { label, since: Date.now() });
    } else {
      acc.flights.delete(step.step_index);
      acc.tools++;
      if (step.state === "DONE" && file && /^(?:write_file|write_to_file|edit_file|replace_file_content|multi_replace_file_content|sed_file|notebook_edit)$/.test(name) && !state.files.includes(file))
        state.files.push(file);
    }
  };
  const onResult = (result) => {
    const denied = Array.isArray(result.denied_actions) ? result.denied_actions : [];
    if (!denied.length && ["WAITING", "RUNNING"].includes(result.status)) return;
    results++;
    const message = pending.shift();
    if (message) message.delivered = true;
    acc.flights.clear();
    const answer = cleanAgy(result.response).trim();
    if (answer) (acc.agyAnswers ??= []).push(answer);
    if (result.usage) {
      // Agy reports cumulative counters for the session, including resumed turns.
      acc.tokens = Number(result.usage.total_tokens) || 0;
      acc.reasoning = Number(result.usage.thinking_tokens) || 0;
    }
    turnText = "";
    if (denied.length && readOnly) {
      if (resumes < 3) {
        resumes++;
        const display = denied.map(item => cleanAgy(item?.display_name || item?.action)).filter(Boolean).join(", ") || "a tool";
        void write("The bridge refused " + display + ": this is a READ-ONLY job; only inspection commands run and files cannot be changed. Do not retry refused actions. Continue the task without it and give your report.")
          .catch(error => {
            if (!ended()) acc.errors.push("Could not continue after a refused command: " + error.message);
          });
      } else {
        (acc.agyAnswers ??= []).push("Antigravity stopped on refused commands.");
      }
    } else if (result.status !== "SUCCESS" || denied.length) {
      const error = cleanAgy(result.error?.message || result.error) || (denied.length ? "Antigravity refused a tool in auto mode." : "Antigravity returned " + result.status);
      acc.errors.push(error);
      if (pending.length) void abort("failed", "Antigravity reported an error");
    }
    saveState(state);
    closeWhenSettled();
  };
  return {
    start: write,
    send: write,
    onFrame(event) {
      if (ended()) return;
      const body = event[event.event] || event;
      const session = body.conversation_id || event.conversation_id;
      if (CLAUDE_SESSION.test(String(session || ""))) state.session = session;
      if (event.event === "init") {
        const warning = [body.warning, body.message, ...(Array.isArray(body.warnings) ? body.warnings : [])].map(str).join("\n");
        rejectAutoFallback(agyAutoWarning(warning));
      }
      if (event.event === "step_update") onStep(body);
      if (event.event === "result") onResult(body);
    },
    onStderr(text) { rejectAutoFallback(agyAutoWarning(text)); },
    close(code) {
      if (/authentication required/i.test([acc.stderr, ...acc.errors].join("\n"))) acc.errors.push(AGY_SIGN_IN);
      if (code !== 0 && !acc.stderr.trim() && acc.errors.length === 0) acc.errors.push("Antigravity exited without an error message.");
      if ((!results || pending.length) && !acc.errors.length)
        acc.errors.push("Antigravity closed before reporting a result for all turns.");
    },
  };
}

async function runAgent(job, args) {
  let lease, selectedAgent;
  try {
    let checkSession=false;
    const kind = kindOf(args);
    const viaOpencode = kind === "opencode";
    if (kind !== "opencode") {
      if (kind === AGY_PROVIDER) await agyQuota();
      await quotas.flushed();
      if (job.cancelled || cancelAsked(job.state.id)) return finish(job, "cancelled", "cancelled before it started");
      const model = kind === AGY_PROVIDER
        ? args._w?.model ?? agyModel(args.model || agyRef(agyWorker(args.agent))) : undefined;
      const blocked = quotaProblem(kind, args.allow_edits, model);
      if (blocked) return finish(job, "failed", blocked);
    }
    if (args.session && viaOpencode) {
      const earlier = previousSession(args.session,job.state.id);
      // Before 3.4 even --standalone used the personal DB.
      if (earlier && ((earlier.serviceMode ?? "owner") === "owner") !== workerSet().magic)
        return finish(job,"failed",`This session belongs to the ${earlier.serviceMode && earlier.serviceMode !== "owner" ? "worker" : "personal"} database. Switch the Workers Context setting back to continue it, or start a new session.`);
      checkSession=!earlier;
    }
    if (viaOpencode && !workerSet().magic) {
      // Waiting for the worker service must not outlive a cancel, and `list` says what is waited for.
      const cwd = args.directory && existsSync(args.directory) ? resolve(args.directory) : process.cwd();
      lease = await profile.acquire({
        cancelled: () => job.cancelled || cancelAsked(job.state.id),
        waiting: (text) => { job.state.profileNote = text; saveState(job.state); },
        configJob: { cwd, pickAgent: agents => pickAgent(args, agents), model: args.model, defaultModel: resolveModel(args),
          deadline: job.state.started + job.state.timeoutMs },
      });
      job.state.profileNote=lease.note;
      job.state.previousConfig=lease.previousConfig;
      let ref = args.model;
      if (lease.svc) {
        // The job's directory can override a global agent's model and permissions.
        await profile.warm(lease.svc, cwd);
        const agents = (await profile.api(lease.svc, `/api/agent?directory=${encodeURIComponent(cwd)}`)).data;
        const name = pickAgent(args, agents);
        const agent = agents.find(a => a.id === name);
        if (!agent) return finish(job, "failed", `Unknown worker agent "${name}" in ${cwd}.`);
        if (!args.allow_edits && !guardedAgent(agent)) return finish(job, "failed", `Agent "${name}" can edit without asking in ${cwd}; it cannot run a read-only job.`);
        selectedAgent = name;
        if (!ref && agent.model?.providerID && agent.model?.id) ref = refOf(agent.model);
      }
      ref ||= profile.configModel(selectedAgent || pickAgent(args)) || resolveModel(args);
      if (offReason(ref)) return finish(job, "failed", switchedOff(ref));
      const missing = await missingSignIn(lease.svc, ref, cwd, args.effort);
      if (missing) return finish(job, "failed", missing);
      const cap = effectiveMaxContext(args._w, workerSet().maxContext);
      if (profile.needsCapRefresh(ref, cap)) {
        lease.release();
        lease = await profile.acquire({
          cancelled: () => job.cancelled || cancelAsked(job.state.id),
          waiting: (text) => { job.state.profileNote = text; saveState(job.state); },
          configJob: { cwd, pickAgent: agents => pickAgent(args, agents), model: args.model, defaultModel: resolveModel(args),
            deadline: job.state.started + job.state.timeoutMs },
        });
        job.state.profileNote = lease.note;
        job.state.previousConfig = lease.previousConfig;
      }
      if (args.effort && !args.model) args.model = ref; // use the same project model that we checked
    }
    if (checkSession) {
      try {
        const entry=lease?.svc ? (await profile.api(lease.svc,`/api/session/${encodeURIComponent(args.session)}`)).data :
          await ocCli("session.get",[`sessionID=${args.session}`],8000,lease?.svc);
        if (entry?.id!==args.session) throw Error();
      } catch { return finish(job,"failed","Could not verify this session in the selected OpenCode database. Check the Workers Context setting or start a new session."); }
    }
    if (viaOpencode && args.session) {
      const previous = [...sharedStates(), ...[...jobs.values()].map((entry) => entry.state)]
        .filter((state) => state.id !== job.state.id && state.session === args.session);
      if (previous.some((state) => state.status === "running"))
        return finish(job, "failed", "Another bridge job is already running this OpenCode session.");
      const uncleared = previous.filter((state) => openCodePending(state).length);
      if (uncleared.length) {
        const svc = lease ? lease.svc : await ownerEndpoint();
        const cleared = await Promise.all(uncleared.map((state) => withdrawOpenCodeMessages(state, svc)));
        if (cleared.some((result) => !result))
          return finish(job, "failed", "Could not clear an earlier job's undelivered OpenCode messages. This session was left idle.");
      }
    }
    if (job.cancelled || cancelAsked(job.state.id)) return finish(job, "cancelled", "cancelled before it started");
    return await runClient(job, args, lease, selectedAgent);
  } catch (e) {
    if (job.cancelled || cancelAsked(job.state.id)) return finish(job, "cancelled", "cancelled before it started");
    if (e.code === "WORKER_CONFIG_TIMEOUT")
      return finish(job, "timeout", `Timed out waiting for the OpenCode config refresh. ${e.message}`);
    return finish(job, "failed", `Could not prepare OpenCode worker: ${e.message.split("\n")[0]}`);
  } finally { lease?.release(); }
}

function runClient(job, { prompt, directory, files = [], allow_edits = false, agent, session, effort, model, _w }, lease, selectedAgent) {
  return new Promise((resolve) => {
    const s = job.state;
    const kind = kindOf({ model, session, agent, _w });
    const codex = kind === "codex";
    const agy = kind === AGY_PROVIDER;
    // `claude` below means a CLI process without an OpenCode service.
    const claude = kind !== "opencode";
    const worker = !claude ? null : _w || (agy ? agyWorker(agent) : agent ? (codex ? codexWorkers() : workers())[agent] : null);
    if (worker) {
      model ||= agy ? agyRef(worker) : codex ? codexRef(worker) : `${CLAUDE_PROVIDER}/${worker.model}`;
      effort ||= worker.effort;
      allow_edits = allow_edits && !worker.readOnly;
    }
    let exe = OPENCODE_EXE;
    let args;
    let netEnv = {};
    let claudeCapEnv = {};
    let ocArgs;
    let codexOptions;
    if (codex) {
      exe = CODEX_EXE;
      // Each job owns its stdio app-server. The app-server loads the same config and does not require a Git repo.
      args = ["app-server"];
      const set = (k, v) => args.push("-c", `${k}=${JSON.stringify(v)}`);
      // Codex's read-only sandbox has no network setting. A worker with "network": true runs its read-only jobs
      // in the write sandbox with network (the READ-ONLY prefix still tells it not to change files), so gh, git fetch and web lookups work.
      const net = allow_edits || worker?.network === true;
      const sandbox = net ? "workspace-write" : "read-only";
      const approvalPolicy = allow_edits ? "on-request" : "never";
      const approvalsReviewer = allow_edits ? "auto_review" : undefined;
      set("sandbox_mode", sandbox);
      set("approval_policy", approvalPolicy);
      if (approvalsReviewer) set("approvals_reviewer", approvalsReviewer);
      if (net) {
        set("sandbox_workspace_write.network_access", true);
        // Codex's Windows sandbox runs commands as its own user, which sees neither the gh sign-in nor Windows'
        // certificate store: hand over gh's token and point git at OpenSSL and gh for credentials. Codex drops
        // variables named *TOKEN* by default, so that filter is turned off for these jobs.
        const token = ghToken();
        if (token) netEnv = { GH_TOKEN: token, GIT_CONFIG_COUNT: "2", GIT_CONFIG_KEY_0: "http.sslBackend", GIT_CONFIG_VALUE_0: "openssl",
          GIT_CONFIG_KEY_1: "credential.https://github.com.helper", GIT_CONFIG_VALUE_1: "!gh auth git-credential" };
        set("shell_environment_policy.ignore_default_excludes", true);
      }
      const selectedModel = codexModel(model);
      if (selectedModel) set("model", selectedModel);
      if (effort) set("model_reasoning_effort", effort);
      const codexCtx = workerContextInfo(worker || { runs: "codex", model: selectedModel });
      let codexConfig;
      if (codexCtx.codexLimit) {
        set("model_auto_compact_token_limit", codexCtx.codexLimit);
        codexConfig = { model_auto_compact_token_limit: codexCtx.codexLimit };
      }
      const images = files.filter((f) => IMAGE_FILE.test(f));
      const others = files.filter((f) => !IMAGE_FILE.test(f));
      if (worker?.instructions && !session) prompt = `${worker.instructions}\n\n${prompt}`;
      if (allow_edits) prompt = `${CODEX_SANDBOX_NOTE}\n\n${prompt}`;
      if (others.length) prompt = `${prompt}\n\nFiles to read first:\n${others.join("\n")}`;
      codexOptions = { session, model: selectedModel, effort, images, sandbox, approvalPolicy, approvalsReviewer, config: codexConfig };
    } else if (agy) {
      exe = AGY_EXE;
      args = ["--input-format", "stream-json", "--output-format", "stream-json"];
      if (allow_edits) args.push("--mode", "auto");
      else args.push("--settings", JSON.stringify(agyReadOnlySettings(worker?.network)));
      const selectedModel = agyModel(model);
      if (selectedModel) args.push("--model", selectedModel);
      if (effort) args.push("--effort", effort);
      if (worker?.agent) args.push("--agent", worker.agent);
      if (session) args.push("--conversation", session);
      args.push("--print=");
      if (worker?.instructions) prompt = worker.instructions + "\n\n" + prompt;
      if (allow_edits) prompt = AGY_SANDBOX_NOTE + "\n\n" + prompt;
      if (files.length) prompt += "\n\nFiles to read first:\n" + files.join("\n");
    } else if (claude) {
      exe = CLAUDE_EXE;
      args = claudeArgs({ allow_edits, model, effort, session, instructions: worker?.instructions });
      const claudeModelId = worker?.model || String(model || "").slice(CLAUDE_PROVIDER.length + 1);
      claudeCapEnv = workerContextInfo(worker || { runs: "claude", model: claudeModelId }).env;
      if (files.length) prompt = `${prompt}\n\nFiles to read first:\n${files.join("\n")}`;
    } else {
      if (isAbsolute(OPENCODE_EXE) && !existsSync(OPENCODE_EXE)) {
        return resolve(finish(job, "failed", `opencode executable not found: ${OPENCODE_EXE} (set OPENCODE_EXE)`));
      }
      const chosen = selectedAgent || pickAgent({ agent, allow_edits });
      // effort alone applies to the agent's own model, not always to WORKERS_OPENCODE_MODEL
      const ref = model || (effort ? resolveModel({ agent, allow_edits }) : "");
      s.serviceMode = lease ? (lease.svc ? "worker" : "standalone") : "owner";
      s.magicContext = !lease;
      const title=lease?.svc ? `claude-delegate ${s.id}` : "claude-delegate";
      lease?.starting(title,session);
      ocArgs = (ses, attach) => {
        const a = ["run", "--format", "json", "--archived", "--agent", chosen];
        if (lease) a.push(...profile.targetArgs(lease.svc));
        if (ses) a.push("--session", ses);
        else a.push("--title", title);
        if (ref) a.push("--model", effort ? `${ref}#${effort}` : ref);
        if (allow_edits) a.push("--auto");
        for (const f of attach) a.push("--file", f);
        return a;
      };
      args = ocArgs(session, files);
    }
    const cli = agy ? "agy" : kind;
    const stdinFor = (text) => (allow_edits ? text : `${codex ? CODEX_READ_ONLY_NOTE : READ_ONLY_NOTE}\n\n${text}`);
    const take = codex ? absorbCodex : claude ? absorbClaude : absorb;

    const acc = { texts: [], errors: [], cost: 0, reasoning: 0, stderr: "", tools: 0, peakIdle: 0, stepOpen: false, flights: new Map(), background: null };
    // the log is a record only: a state folder that is gone or full must not take the server down with it
    try {
      mkdirSync(STATE_DIR, { recursive: true });
    } catch {
      // the job runs without a log
    }
    const log = createWriteStream(s.log);
    log.on("error", () => {});
    let child;
    const cwd = directory && existsSync(directory) ? directory : process.cwd();
    // when the job's process was created, so that another instance asked to stop this job kills that process and
    // never a later one that was given its id
    const rememberBirth = (c) =>
      birth(c.pid).then(
        (born) => {
          if (born && job.child === c && c.exitCode === null && c.signalCode === null) {
            s.childBirth = born;
            saveState(s);
          }
        },
        () => {},
      );
    let personal;
    const rememberOwner=()=>{
      if (!claude && !lease && !personal)
        personal=ownerEndpoint().catch(()=>null).then(svc=>{ if (!svc) personal=null; return svc; });
      return personal;
    };
    let codexTemp;
    const start = (withArgs) =>
      spawn(exe, withArgs, {
        cwd,
        // OpenCode takes its working folder from PWD when set, and an inherited PWD is this server's folder.
        // The mark tells a copy of this bridge started under the worker what it is (see `workerAbove`).
        env: { ...(codex ? { ...codexEnv(cwd, codexTemp), ...netEnv } : agy ? codexEnv(cwd) : claude ? claudeEnv(cwd, claudeCapEnv) : lease ? profile.environment(lease.svc, cwd) : { ...process.env, PWD: cwd }), [WORKER_ENV]: s.id },
        stdio: ["pipe", "pipe", "pipe"],
        windowsHide: true,
        detached: process.platform !== "win32",
      });
    try {
      if (codex) {
        // Windows sandbox setup grants write access to the temp root. Give it a small, fresh tree.
        mkdirSync(CODEX_TEMP_DIR, { recursive: true });
        codexTemp = mkdtempSync(join(CODEX_TEMP_DIR, s.id + "-"));
      }
      child = start(args);
    } catch (e) {
      removeCodexTemp(codexTemp);
      log.end();
      return resolve(finish(job, "failed", `spawn failed: ${e.message}`));
    }
    let codexClosed = false;
    if (codex) child.once("close", () => { codexClosed = true; });
    job.child = child;
    lease?.bindClient(child.pid).catch(()=>child.kill());
    s.status = "running";
    s.childPid = child.pid;
    s.running = Date.now();
    s.lastEvent = Date.now();
    rememberOwner();
    saveState(s);
    let recordingBirth = rememberBirth(child);

    // continuing a session whose earlier run never stopped would wait behind it without a word: say so
    if (!claude && session)
      sessionBusy(session, lease?.svc || s.serviceMode).then((busy) => {
        if (busy && !ended) {
          s.note = "its session was still busy with an earlier run when this job started; `cancel` on the earlier job interrupts that run";
          saveState(s);
        }
      });

    let ended = false;
    let codexExitTimer;
    let forceCodexCompletion;
    let codexTree;
    const captureCodexTree = async () => {
      await recordingBirth;
      return s.childBirth ? processDescendants({ pid: s.childPid, birth: s.childBirth }).catch(() => null) : null;
    };
    let codexCleanup;
    const cleanupTemp = () => codexCleanup ??= (async () => {
      if (!codexTemp) return;
      // The CLI fallback is a sibling of the app-server and shares this directory.
      await codexServer?.waitForUnarchive();
      await cleanupCodexTemp(codexTemp, await codexTree, () => codexClosed, codexServer?.turnRequested());
    })();
    const stopClient = async (interrupt = false) => {
      const childRunning = () => child.exitCode === null && child.signalCode === null;
      if (codex && child.pid && childRunning()) codexTree ??= captureCodexTree();
      if (!childRunning() && !codexTree) return;
      const descendants = (await codexTree) || [];
      await recordingBirth;
      if (interrupt) await codexServer?.interrupt();
      job.treeKillRequested = await killJobTree(s, childRunning);
      if (!job.treeKillRequested && childRunning()) child.kill();
      for (const record of descendants) {
        if (await matches(record).catch(() => false)) {
          killPidTree(record.pid);
          job.treeKillRequested = true;
        }
      }
    };
    const claudeStream = kind === "claude" ? claudeInput(child, s, acc, () => ended) : null;
    if (claudeStream) job.sendMessage = claudeStream.send;
    const codexServer = codex ? codexAppServer(child, job, acc, { ...codexOptions, cwd, temp: codexTemp }, () => ended, () => {
      clearTimeout(wallTimer);
      clearInterval(idleTimer);
      // Capture descendants before normal stdin shutdown can orphan them.
      codexTree ??= captureCodexTree();
      void codexTree.then(() => {
        if (ended || codexClosed) return;
        codexExitTimer = setTimeout(() => { void forceCodexCompletion(); }, 1500);
        if (child.stdin.writable) child.stdin.end();
      });
    }) : null;
    if (codexServer) job.sendMessage = (text, id) => codexServer.steer(stdinFor(text), id);
    const agyStream = agy ? agyInput(child, s, acc, { readOnly: !allow_edits, ended: () => ended, abort: (...args) => end(...args) }) : null;
    if (agyStream) job.sendMessage = (text, id) => agyStream.send(stdinFor(text), id);
    let ocSessionReady = false;
    let checkingMessages;
    const admissions = new Set();
    const openCodeEndpoint = async () => lease?.svc || await rememberOwner();
    const sessionPath = () => `/api/session/${encodeURIComponent(s.session)}`;
    const checkOpenCodeMessages = () => {
      const pending = openCodePending(s);
      if (!ocSessionReady || !pending.length) return;
      checkingMessages ??= (async () => {
        const svc = await openCodeEndpoint();
        if (!svc) return;
        await Promise.all(pending.map(async (message) => {
          try {
            const { data } = await profile.api(svc, `${sessionPath()}/message/${message.id}`, { timeout: 2000 });
            if (data?.type === "user" && data.id === message.id) message.delivered = true;
          } catch {
            // An admitted message is pending until the session transcript contains it.
          }
        }));
        if (pending.some((message) => message.delivered)) saveState(s);
      })().finally(() => { checkingMessages = undefined; });
      return checkingMessages;
    };
    const clearOpenCodeMessages = async (svc) => {
      ocSessionReady = false;
      await Promise.allSettled(admissions);
      await checkingMessages;
      if (!openCodePending(s).length) return true;
      const cleared = await withdrawOpenCodeMessages(s, svc ?? await openCodeEndpoint());
      if (!cleared) s.note = "OpenCode could not verify removal of pending messages; the bridge will retry cleanup before resuming the session.";
      return cleared;
    };
    if (cli === "opencode" && s.serviceMode !== "standalone") {
      const admit = async (text, id) => {
        if (ended || !ocSessionReady || child.exitCode !== null || child.signalCode !== null)
          throw Error("OpenCode has no running session for this job yet or the run just ended.");
        const svc = await openCodeEndpoint();
        if (!svc) throw Error("The job's OpenCode service identity is unavailable.");
        const { data } = await profile.api(svc, "/api/session/active", { timeout: 4000 });
        const active = Array.isArray(data) ? data.some((entry) => (entry?.sessionID || entry?.id || entry) === s.session) : Object.hasOwn(data || {}, s.session);
        if (ended || !ocSessionReady || !active || child.exitCode !== null || child.signalCode !== null)
          throw Error("The job's OpenCode session is no longer active.");
        const messageId = `msg_${id}`;
        (s.messages ??= []).push({ id: messageId, delivered: false });
        if (!saveState(s)) {
          s.messages.pop();
          throw Error("Could not record the OpenCode message for cleanup.");
        }
        const { data: admitted } = await profile.api(svc, `${sessionPath()}/prompt`, {
          method: "POST", timeout: 6000, body: { id: messageId, text, delivery: "steer", resume: false },
        });
        if (admitted?.id !== messageId) throw Error("OpenCode did not confirm admission of the message.");
        return "admitted";
      };
      job.sendMessage = (text, id) => {
        const admission = admit(text, id).finally(() => admissions.delete(admission));
        admissions.add(admission);
        return admission;
      };
    }
    if (job.sendMessage) {
      s.messageRelay = true;
      saveState(s);
    }
    // On close, send exactly one direct interrupt without entering admission.
    const interruptOnClose=async()=>{
      if (claude) return;
      if (!s.session) { lease?.abandon(); return; }
      try {
        if (lease?.svc) await profile.interrupt(lease.svc,s.session);
        else if (!lease) { const target=await rememberOwner(); if (target) await profile.interrupt(target,s.session); }
      } catch { /* preserve the worker session for recovery */ }
      lease?.abandon();
    };
    const end = async (status, reason, fast = false) => {
      if (ended) return fast ? interruptOnClose() : undefined;
      ended = true;
      clearTimeout(wallTimer);
      clearInterval(idleTimer);
      clearTimeout(codexExitTimer);
      claudeStream?.close();
      await stopClient(true);
      await cleanupTemp();
      await quotaWrite;
      log.end();
      s.inFlight = null;
      if (agy) acc.stderr = cleanAgy(acc.stderr);
      const done =(note) => resolve(finish(job, status, summary(job, acc, status, reason, note)));
      // `opencode run` is a client of OpenCode's background service: the session and its tools (a build) run
      // there, so killing the client is not enough. Ask the service to interrupt the session, and report the outcome.
      if (fast) {
        await interruptOnClose();
        if (!claude) await clearOpenCodeMessages();
        return done(resumeNote({session:s.session,interrupted:null,busy:null}));
      }
      if (claude || !s.session) {
        if (lease?.svc) lease.abandon();
        return done(resumeNote({ claude, session: s.session }));
      }
      const stopped = await stopSession(s.session, lease?.svc || s.serviceMode);
      await clearOpenCodeMessages();
      return done(resumeNote({ session: s.session, ...stopped }));
    };
    job.cancel = (fast = false) => end("cancelled", fast ? "its Claude session closed" : "stopped by `cancel`", fast);
    job.abandon = () => lease?.svc && lease.abandon();

    const wallTimer = setTimeout(() => {
      const flight = flightNow();
      end("timeout", `wall-clock limit ${s.timeoutMs / 1000}s${flight && !flight.unknown ? `; ${flightPhrase(flight)}` : ""}`);
    }, s.timeoutMs);

    // What is in flight now: a tool call the event stream showed starting (Claude Code), else what OpenCode's
    // service last said about this session. OpenCode's stream names a tool only when it has ended, so a job that
    // went silent inside a step is asked (`session.messages`) every `probeEvery`; any new event voids the answer.
    const probeEvery = Math.min(PROBE_MS, Math.max(250, s.idleMs / 2));
    const probe = { busy: false, at: 0, flight: null, answered: -1 };
    const askFlight = () => {
      const asked = s.lastEvent;
      probe.busy = true;
      sessionMessages(s.session, lease?.svc || s.serviceMode)
        .then(
          (data) => findRunningTool(data),
          () => ({ unknown: true, label: "a tool call (OpenCode could not say which)", since: asked }),
        )
        .then((flight) => {
          probe.busy = false;
          probe.at = Date.now();
          if (asked !== s.lastEvent) return;
          probe.flight = flight;
          probe.answered = asked;
        });
    };
    // A tool call of the current turn is named first; background work an earlier turn left running comes after it.
    const flightNow = () => acc.flights.values().next().value || probe.flight || acc.background || null;
    const mark = () => {
      const now = Date.now();
      acc.peakIdle = Math.max(acc.peakIdle, now - s.lastEvent);
      s.lastEvent = now;
      probe.flight = null;
    };

    // once a second: write changed progress for other instances, honour a cancel request, check the idle limit
    let quotaWrite;
    let dirty = false;
    const idleTimer = setInterval(() => {
      const now = Date.now();
      const quietMs = now - s.lastEvent;
      if (!claude && s.session && acc.stepOpen && !acc.flights.size && !probe.busy && quietMs >= probeEvery && now - probe.at >= probeEvery) askFlight();
      const flight = flightNow();
      if ((s.inFlight?.label || "") !== (flight?.label || "")) {
        s.inFlight = flight ? { label: flight.label, since: flight.since } : null;
        dirty = true;
      }
      if (dirty) {
        // A reader can briefly block the replacement on Windows. A silent job
        // may never emit another event, so keep its progress pending until saved.
        dirty = !saveState(s);
      }
      if (cancelAsked(s.id)) return end("cancelled", "stopped by `cancel` from another session");
      if (job.sendMessage) void receiveMessageRequests(job);
      if (cli === "opencode") void checkOpenCodeMessages();
      const verdict = idleVerdict({ quietMs, idleMs: s.idleMs, toolIdleMs: s.toolIdleMs, flight });
      // the first answer about this silence is due within seconds: decide with it
      if (verdict.expired && !(probe.busy && probe.answered !== s.lastEvent)) end("timeout", idleReason({ limitMs: verdict.limitMs, flight, now }));
    }, 1000);

    // After the service dropped the job's connection: wait for it to be back, make sure the old run is not still
    // going there, then go on in the same session. The wall-clock limit keeps counting from the first start.
    const resume = async () => {
      ocSessionReady = false;
      s.resumed = (s.resumed || 0) + 1;
      s.note = `OpenCode's service dropped this job's connection ${s.resumed === 1 ? "once" : `${s.resumed} times`}; it went on in the same session each time`;
      if (!log.writableEnded) log.write(`${JSON.stringify({ type: "bridge", note: "connection to the service lost; resuming the session", errors: acc.errors.slice(-2) })}\n`);
      acc.errors.length = 0;
      acc.texts.length = 0;
      acc.flights.clear();
      acc.background = null;
      acc.stepOpen = false;
      acc.final = undefined;
      mark();
      saveState(s);
      await sleep(RESUME_WAIT_MS);
      if (ended) return;
      mark();
      try {
        if (lease?.svc) {
          const replacement = await profile.acquire({ cancelled: () => ended, continuing: true });
          if (!replacement.svc) { replacement.release(); throw Error("No worker session service to verify the earlier run."); }
          lease.release();
          Object.assign(lease, replacement);
          lease.track(s.session);
          if (ended) { lease.release(); return; }
        }
        const target=lease?.svc || s.serviceMode;
        const busy=await sessionBusy(s.session,target);
        if (busy===null || (busy && (await stopSession(s.session,target)).busy!==false))
          throw Error("Previous run could not be confirmed idle.");
        if (ended) return;
        if (!lease) personal = undefined;
        if (!await clearOpenCodeMessages(lease?.svc)) throw Error("Could not clear this run's pending messages before reconnecting.");
        if (ended) return;
        child = start(ocArgs(s.session, []));
        rememberOwner();
      } catch (e) {
        acc.errors.push(`spawn failed: ${e.message}`);
        return end("failed", "could not start opencode again after its service dropped the connection");
      }
      job.child = child;
      s.childPid = child.pid;
      delete s.childBirth;
      saveState(s);
      recordingBirth = rememberBirth(child);
      wire(child, stdinFor(RESUME_PROMPT));
    };

    const wire = (child, text) => {
    let pending = "";
    const filterQuota = codex || kind === "claude";
    const quotaMarker = codex ? "account/rateLimits/updated" : "rate_limit_event";
    const processLine = (line, newline) => {
      let event;
      if (line.trim().startsWith("{")) {
        try { event = JSON.parse(line); } catch { /* kept in the log unless it is a truncated quota event */ }
      }
      if (filterQuota) {
        if (event?.method === quotaMarker || event?.type === quotaMarker) {
          // Record normalized windows only. Rate-limit frames may include account details.
          quotaWrite = quotas.record(codex ? codexQuota(event) : claudeQuota(event));
          return;
        }
        if (!log.writableEnded && (event || !line.includes(quotaMarker))) log.write(line + newline);
      }
      if (!event) return;
      if (codexServer) codexServer.onFrame(event);
      else if (agyStream) agyStream.onFrame(event);
      else take(job, acc, event);
      claudeStream?.onFrame(event);
      if (cli === "opencode" && event.sessionID === s.session && s.session) ocSessionReady = true;
      if (s.session) rememberOwner();
      if (s.session) lease?.track(s.session);
    };
    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (d) => {
      // Preserve the raw stream for OpenCode and Antigravity.
      if (!filterQuota && !log.writableEnded) log.write(d);
      mark();
      pending += d;
      const lines = pending.split("\n");
      pending = lines.pop();
      for (const line of lines) {
        try { processLine(line, "\n"); } catch { /* an unrecognized event must not end the job */ }
      }
      dirty = true;
    });
    child.stderr.on("data", (d) => {
      acc.stderr = (acc.stderr + d).slice(-4000);
      if (agyStream) {
        agyStream.onStderr(acc.stderr);
        dirty = true;
      }
      mark();
    });
    child.on("error", (e) => {
      acc.errors.push(agy && e.code === "ENOENT" ? AGY_MISSING : `spawn failed: ${e.message}`);
      end("failed", `could not start ${cli} (${exe})`);
    });
    child.on("close", async (code) => {
      clearTimeout(codexExitTimer);
      claudeStream?.close();
      codexServer?.close();
      if (ended) return;
      try {
        await closed(code);
      } catch (e) {
        // nothing a CLI printed may end the server: the job fails, with what was read, and the log has the rest
        acc.errors.push(`could not read the reply: ${e.message}`);
        const why = `${cli} exited ${code}; its output could not be read`;
        if (!ended) return void end("failed", why);
        resolve(finish(job, "failed", `status: failed (${why})\nsession: ${s.session || "(none)"}\nlog: ${s.log}`));
      }
    });
    const closed = async (code) => {
      if (pending) {
        try { processLine(pending, ""); } catch { /* an incomplete last line */ }
      }
      await quotaWrite;
      if (ended) return;
      if (agyStream) {
        acc.stderr = cleanAgy(acc.stderr);
        agyStream.close(code);
      }
      const answers = agy ? acc.agyAnswers || [] : acc.claudeAnswers;
      const text = clean(answers?.join("\n\n## Follow-up answer\n\n") ?? acc.final ?? acc.texts.join("\n\n"));
      if (acc.claudeError) acc.errors.push(acc.claudeError);
      if (claudeStream?.unsettled()) acc.errors.push("Claude Code closed before reporting a result for all follow-up messages.");
      if (codexServer && !codexServer.completed() && !acc.errors.length)
        acc.errors.push(s.retry || "Codex app-server closed before completing the turn.");
      // Codex reports what stopped it (no sign-in, an unknown model) as an `error` event and exits
      if (codex && code !== 0 && !acc.errors.length && s.retry) acc.errors.push(s.retry);
      const ok = (codexServer?.completed() || code === 0) && !!text && !acc.errors.length;
      const left = s.timeoutMs - (Date.now() - s.running);
      if (!ok && !claude && s.session && (s.resumed || 0) < RESUMES && left > RESUME_WAIT_MS + 30000 && serviceDropped([...acc.errors, acc.stderr])) return void resume();
      if (!ok) return end("failed", code === 0 ? (text ? "the agent reported errors" : "empty reply") : `${cli} exited ${code}`);
      // Codex's image tool reports nothing in its events: the files it saved for this session during this job
      const images = codex ? codexImages(s.session, s.running - 2000) : [];
      if (images.length) s.images = images;
      ended = true;
      clearTimeout(wallTimer);
      clearTimeout(codexExitTimer);
      clearInterval(idleTimer);
      if (cli === "opencode") await clearOpenCodeMessages();
      await cleanupTemp();
      log.end();
      s.inFlight = null;
      const footer =
        "\n\n---\n" +
        (images.length ? `images generated (open one with the Read tool to see it):\n${images.join("\n")}\n` : "") +
        (s.session
          ? `session: ${s.session} (pass as \`session\` to continue this conversation) · ` +
            (codex || agy ? `${acc.tokens || 0} tok · reasoning ${acc.reasoning} tok\n` : `cost $${acc.cost.toFixed(4)}${claude ? "" : ` · reasoning ${acc.reasoning} tok`}\n`)
          : "") +
        `stats: ${stats(job, acc)}` +
        (s.resumed ? `\nnote: ${s.note}` : "") + (s.profileNote && !s.previousConfig ? `\nworker service: ${s.profileNote}` : "");
      // the cap keeps the footer: cut the body, then append it
      resolve(finish(job, "done", cap(text, MAX_REPLY - footer.length, s.log) + footer, true));
    };
    if (codexServer) forceCodexCompletion = async () => {
      if (ended) return;
      await stopClient();
      await cleanupTemp();
      if (ended) return;
      codexServer.close();
      child.stdout.destroy();
      child.stderr.destroy();
      await closed(child.exitCode);
    };
    // a CLI that exits before it has read its prompt (a bad option, no sign-in) closes the pipe under the write:
    // without a listener that error would end this server and every job it runs. The exit itself is reported.
    child.stdin.on("error", () => {});
    if (codexServer) {
      void codexServer.start(text).catch((e) => {
        if (ended || child.exitCode !== null) return;
        acc.errors.push(`could not start the Codex turn: ${e.message}`);
        void end("failed", "could not start the Codex turn");
      });
      return;
    }
    if (agyStream) {
      void agyStream.start(text).catch(error => {
        // Early exits often close stdin before the useful result and stderr arrive.
        acc.errors.push("Could not send the Antigravity prompt: " + error.message);
      });
      return;
    }
    if (claudeStream) {
      void claudeStream.start(text).catch((e) => {
        acc.errors.push(`could not send the prompt: ${e.message}`);
        void end("failed", "could not send the prompt");
      });
      return;
    }
    try {
      child.stdin.end(text);
    } catch (e) {
      acc.errors.push(`could not send the prompt: ${e.message}`);
      end("failed", "could not send the prompt");
    }
    };
    wire(child, stdinFor(prompt));
  });
}

// ---- lookups across instances ----

function current(id) {
  const mine = jobs.get(id);
  if (mine) return { state: mine.state, job: mine };
  const state = sharedState(id, Date.now());
  return state ? { state, job: null } : null;
}

async function messageJob(id, text) {
  if (!validId(id) || typeof text !== "string" || !text.trim()) return ["Pass a valid `job` id and non-empty `text`.", true];
  const target = current(fullId(id));
  if (!target) return [`Unknown job ${id}.`, true];
  const { state, job } = target;
  if (state.status !== "running") return [`${state.id} is ${state.status}; only running jobs receive messages.`, true];
  if (state.serviceMode === "standalone") return [`${state.id} is a standalone OpenCode job; it has no shared session endpoint.`, true];
  const requestId = randomUUID();
  if (!job) {
    if (state.messageRelay) return relayMessage(state, text, requestId);
    return [`${state.id} is owned by another bridge instance and cannot be messaged from this one.`, true];
  }
  if (!job.sendMessage) return [`${state.id} has no available message transport.`, true];
  try {
    return [await job.sendMessage(text, requestId)];
  } catch (err) {
    return [`${state.id}: ${err.message}`, true];
  }
}

// The owner holds the child's input pipe or the verified OpenCode service identity. Other bridges
// pass the owner a short-lived request through the shared state directory.
const MESSAGE_RELAY_MS = 15000;
const messageFile = (id, request) => join(STATE_DIR, `${id}.${request}.message`);
function readMessageRequest(file) {
  try { return JSON.parse(readFileSync(file, "utf8")); } catch { return null; }
}

async function relayMessage(state, text, requestId) {
  const file = messageFile(state.id, requestId);
  const deadline = Date.now() + MESSAGE_RELAY_MS;
  try {
    profile.atomic(file, { instance: state.instance, deadline, text });
  } catch {
    return [`${state.id}: could not reach its owner through the shared state directory.`, true];
  }
  try {
    while (Date.now() < deadline) {
      const reply = readMessageRequest(file)?.reply;
      if (Array.isArray(reply)) return reply;
      const now = current(state.id)?.state;
      if (!now || now.status !== "running" || now.instance !== state.instance)
        return [`${state.id}: delivery was not confirmed before the job stopped running.`, true];
      await sleep(100);
    }
    return [`${state.id}: its owner did not confirm the message before the deadline.`, true];
  } finally {
    try { unlinkSync(file); } catch { /* already removed */ }
  }
}

// Cache the transport result, including refusals, before publishing to the relay file. A failed
// reply write can be retried without asking the worker transport to send the text again.
export async function relayMessageOnce(receipts, id, request, send, write, minimumTime, now = Date.now) {
  if (request.deadline <= now()) return;
  let receipt = receipts.get(id);
  if (receipt?.writing) return;
  if (!receipt) {
    const reply = request.deadline - now() < minimumTime
      ? Promise.resolve(["The message was not sent because its relay deadline was too close.", true])
      : Promise.resolve().then(send);
    receipt = { deadline: request.deadline, reply };
    receipts.set(id, receipt);
  }
  receipt.writing = true;
  try {
    const reply = await receipt.reply;
    if (request.deadline > now()) write(reply);
  } finally {
    receipt.writing = false;
  }
}

function receiveMessageRequests(job) {
  const { state } = job;
  const receipts = job.messageReceipts ??= new Map();
  for (const [id, receipt] of receipts) if (receipt.deadline <= Date.now()) receipts.delete(id);
  const minimumTime = state.serviceMode ? 10500 : state.model?.startsWith(`${CODEX_PROVIDER}/`) ? 8500 : 1000;
  try {
    for (const name of readdirSync(STATE_DIR)) {
      if (!name.startsWith(`${state.id}.`) || !name.endsWith(".message")) continue;
      const requestId = name.slice(state.id.length + 1, -8);
      if (!/^[0-9a-f-]{36}$/.test(requestId)) continue;
      const file = messageFile(state.id, requestId);
      const request = readMessageRequest(file);
      if (request?.instance !== INSTANCE || request.deadline <= Date.now() || typeof request.text !== "string" || !request.text.trim()) continue;
      void relayMessageOnce(receipts, requestId, request, async () => {
        try {
          if (state.status !== "running" || !existsSync(file)) throw Error("The job or message request has ended.");
          return [await job.sendMessage(request.text, requestId)];
        } catch (err) {
          return [`${state.id}: ${err.message}`, true];
        }
      }, (reply) => {
        if (existsSync(file)) profile.atomic(file, { reply });
      }, minimumTime).catch(() => {});
    }
  } catch {
    // The shared directory is best effort; the caller will see a refusal if its owner cannot reply.
  }
}

function pruneMessageRequests() {
  try {
    for (const name of readdirSync(STATE_DIR)) {
      if (!/^job_[a-z0-9]+_\d+(?:-[a-z0-9-]+)?\.[0-9a-f-]{36}\.message$/.test(name)) continue;
      const file = join(STATE_DIR, name);
      try {
        if (Date.now() - statSync(file).mtimeMs > MESSAGE_RELAY_MS * 2) unlinkSync(file);
      } catch { /* already removed */ }
    }
  } catch { /* no state directory */ }
}

function messageProgress(s) {
  if (!s.messages?.length) return "";
  const delivered = s.messages.filter((message) => message.delivered).length;
  const withdrawn = s.messages.filter((message) => message.withdrawn).length;
  const unconfirmed = s.messages.filter((message) => message.unconfirmed).length;
  return `messages: ${delivered} delivered, ${s.messages.length - delivered - withdrawn - unconfirmed} pending` +
    (withdrawn ? `, ${withdrawn} withdrawn` : "") + (unconfirmed ? `, ${unconfirmed} unconfirmed` : "");
}

function sharedState(id, now) {
  let s = readState(id);
  if (!s || (!isPending(s) && s.status !== "lost") || !ownerGone(s, now)) return s;
  try {
    const { mtimeMs } = statSync(statePath(id));
    // Read again in case the owner finished or another bridge already reconciled the record.
    s = readState(id);
    if (!s || (!isPending(s) && s.status !== "lost") || !ownerGone(s, now)) return s;
    const pending = isPending(s);
    const updated = pending ? mtimeMs : s.finished ?? mtimeMs;
    if (pending) s = {
      ...s,
      id,
      status: "lost",
      ok: false,
      finished: updated,
      reply: [
        "status: lost (the bridge that ran it exited)",
        `session: ${s.session || "(none)"}`,
        `last tool: ${s.lastTool || "(none)"}`,
        `files edited: ${s.files?.length ? s.files.join(", ") : "(none reported)"}`,
        `log: ${s.log}`,
      ].join("\n"),
    };
    if (now - updated >= LOST_KEEP_MS && !openCodePending(s).length) {
      unlinkSync(statePath(id));
      return null;
    }
    if (pending) saveState(s);
  } catch (e) {
    if (e.code === "ENOENT") return null;
    // The folder is best effort. A later sweep can retry a failed cleanup.
  }
  return s;
}

function progress(s) {
  const now = Date.now();
  const since = s.status === "queued" ? `queued${s.waitMemory ? ` (${s.waitMemory})` : s.waitPool ? ` (${waitReason(s.waitPool)})` : ""}` : `running ${Math.round((now - (s.running || s.started)) / 1000)}s`;
  const quiet = s.lastEvent ? `, last output ${Math.round((now - s.lastEvent) / 1000)}s ago` : "";
  const tool = s.lastTool ? `, last tool ${s.lastTool}` : "";
  const flight = s.inFlight ? `, in flight: ${s.inFlight.label} for ${secs(now - s.inFlight.since)}` : "";
  const files = s.files?.length ? `, ${s.files.length} file(s) edited` : "";
  const retry = s.retry ? `, provider retrying (${s.retry})` : "";
  const note = [s.note, s.profileNote].filter(Boolean).map(text => `, NOTE: ${text}`).join("");
  const messages = messageProgress(s);
  return `${s.id} still ${since}${quiet}${tool}${flight}${files}${retry}${note}${messages ? `, ${messages}` : ""} (limit ${s.timeoutMs / 1000}s, idle ${s.idleMs / 1000}s, ${(s.toolIdleMs || s.idleMs) / 1000}s with a tool in flight)`;
}
// The same in a few words, for the progress message of a waiting call.
const progressShort = (s) => {
  const messages = messageProgress(s);
  return `${s.id} ${s.status === "queued" ? `queued${s.waitMemory ? `, ${s.waitMemory}` : ""}` : `running ${secs(Date.now() - (s.running || s.started))}`}${messages ? `, ${messages}` : ""}${s.inFlight ? `, ${s.inFlight.label}` : s.lastTool ? `, last tool ${s.lastTool}` : ""}${s.files?.length ? `, ${s.files.length} file(s) edited` : ""}${s.profileNote ? `, ${s.profileNote}` : ""}`;
};
const NO_NOTICE = "Call `result` again to keep waiting (one call, no status message in between).";
function progressOne(s) {
  return `${progress(s)}. ${NO_NOTICE}`;
}

// ---- list: every queued and running job on this machine, read from the shared state folder ----

const clock = (ms) => new Date(ms).toTimeString().slice(0, 8);

function* sharedStates(now = Date.now()) {
  let names = [];
  try {
    names = readdirSync(STATE_DIR);
  } catch {
    // no state folder: only this instance's jobs
  }
  for (const f of names) {
    const id = f.slice(0, -5);
    if (!f.endsWith(".json") || !validId(id) || jobs.has(id)) continue;
    const s = sharedState(id, now);
    if (s) yield s;
  }
}

function pendingStates(shared = sharedStates()) {
  return [...shared, ...[...jobs.values()].map((j) => j.state)].filter(isPending).sort((a, b) => a.started - b.started);
}

function sweepLost() {
  for (const _ of sharedStates()) { /* reading reconciles lost records */ }
}

const poolName = (pool) => (pool === "all" ? "the machine" : `local model ${allModels().find((m) => m.local && localPool(m.ref) === pool)?.ref || pool}`);
const poolSize = (pool) => (pool === "all" ? MAX_CONCURRENT : LOCAL_CONCURRENT);

// One line per job. `queued` is every queued job, oldest first: a job's place is its rank among those waiting for the same pool.
export function listLine(s, queued, now = Date.now()) {
  const model = `${s.model || "model?"}${s.effort ? ` ${s.effort}` : ""}`;
  if (s.status === "lost") return `${s.id} lost · ${model} · owner pid ${s.owner}`;
  const owner = `owner pid ${s.owner} alive`;
  const head = `${s.id} ${s.status} · ${model} · ${owner} · started ${clock(s.started)}`;
  if (s.status === "queued") {
    if (s.profileNote) return `${head} · queued ${secs(now - s.started)} · ${s.profileNote}`;
    if (s.waitMemory) return `${head} · queued ${secs(now - s.started)} · ${s.waitMemory}`;
    if (!s.waitPool) return `${head} · queued ${secs(now - s.started)}, about to start`;
    const peers = queued.filter((q) => q.waitPool === s.waitPool);
    return `${head} · queued ${secs(now - s.started)}, place ${peers.indexOf(s) + 1}/${peers.length} waiting for ${poolName(s.waitPool)}`;
  }
  const flight = s.inFlight ? ` · in flight: ${s.inFlight.label} for ${secs(now - s.inFlight.since)}` : "";
  const messages = messageProgress(s);
  return (
    `${head} · running ${secs(now - (s.running || s.started))} · last tool ${s.lastTool || "(none)"} · last output ${secs(now - (s.lastEvent || s.started))} ago` +
    `${flight}${s.session ? ` · session ${s.session}` : ""}${s.profileNote ? ` · ${s.profileNote}` : ""}${messages ? ` · ${messages}` : ""}`
  );
}

function poolLines() {
  const pools = new Map([["all", { live: [], stale: 0 }]]);
  let names = [];
  try {
    names = readdirSync(SLOT_DIR);
  } catch {
    // no slot folder
  }
  for (const f of names) {
    const path = join(SLOT_DIR, f);
    const info = slotInfo(path);
    if (!info) continue;
    const pool = f.replace(/\.\d+$/, "");
    if (!pools.has(pool)) pools.set(pool, { live: [], stale: 0 });
    if (slotStale(path)) pools.get(pool).stale++;
    else pools.get(pool).live.push(info.job || "unknown job");
  }
  return [...pools].map(
    ([pool, p]) =>
      `${poolName(pool)}: ${p.live.length}/${poolSize(pool)} places held${p.live.length ? ` by ${p.live.join(", ")}` : ""}${p.stale ? ` (+${p.stale} stale, freed on the next take)` : ""}`,
  );
}

// Sessions OpenCode is still executing although no listed job runs them: what a stopped job may have left behind.
async function busyLines(states, shared) {
  if (!existsSync(OPENCODE_EXE) && isAbsolute(OPENCODE_EXE)) return [];
  const active = await activeSessions();
  if (!active) return ["Sessions still busy: OpenCode could not be asked."];
  const running = new Set(states.map((s) => s.session).filter(Boolean));
  const left = new Set(active.filter((id) => !running.has(id)));
  // which ended job each belongs to (sessions this bridge never ran, such as the user's own, are not listed)
  const owners = new Map();
  for (const s of [...shared, ...[...jobs.values()].map((j) => j.state)]) {
    if (!left.has(s.session) || isPending(s)) continue;
    if (!owners.has(s.session) || s.started > owners.get(s.session).started) owners.set(s.session, s);
  }
  if (!owners.size) return ["Sessions still busy without a job: none."];
  return [
    "Sessions still busy without a job (a tool of the ended job may still run; `cancel` on that job interrupts it):",
    ...[...owners].map(([ses, s]) => `${ses} · ${s.id} ${s.status}${s.finished ? ` ${secs(Date.now() - s.finished)} ago` : ""}`),
  ];
}

async function listText() {
  const shared = [...sharedStates()];
  const states = pendingStates(shared);
  const queued = states.filter((s) => s.status === "queued");
  const lines = states.length ? states.map((s) => listLine(s, queued)) : ["No job is queued or running."];
  const lost = shared.filter((s) => s.status === "lost");
  const who = ALLOW_ANY ? ["Workers: any OpenCode agent or model (WORKERS_ALLOW_ANY)", ...workerLines(w => w.runs !== "opencode")]
    : ["Workers:", ...workerLines()];
  // this session's own jobs that ended while nobody was waiting: without tasks nothing else tells the caller
  const ended = [...jobs.values()].map((j) => j.state).filter((st) => !isPending(st) && !collected.has(st.id));
  const uncollected = ended.length
    ? ["", "Ended, reply NOT collected yet (yours):", ...ended.map((st) => `${st.id} ${st.status}: call result { job: "${st.id}" } for its reply`)]
    : [];
  const old = profile.unmigrated();
  return [
    ...(old ? [`NOT MIGRATED: ${old}`, ""] : []),
    ...lines,
    ...(lost.length ? ["", "Lost jobs (owner exited):", ...lost.map((s) => listLine(s, queued))] : []),
    ...uncollected,
    "",
    "Places:",
    ...poolLines(),
    "",
    ...(await busyLines(states, shared)),
    "",
    ...who,
    "",
    `This server: client "${clientName || "unknown"}"${client.version ? ` ${client.version}` : ""}, protocol ${client.protocol || "?"}, MCP tasks ${client.tasks ? "offered" : "not offered"}; one \`result\` call waits up to ${waitLimit()} s.`,
  ].join("\n");
}

// A stopped job's session may still be running inside OpenCode: interrupt it (again) and say how it stands.
async function stopLeftover(s) {
  const ses = ocSession(s);
  if (!ses) return "";
  const user = pendingStates().find((p) => p.session === ses && p.id !== s.id);
  if (user) return `its session ${ses} is in use by ${user.id}; cancel that job to stop it`;
  return resumeNote({ session: ses, ...(await stopSession(ses, s.serviceMode ?? "owner")) });
}
const resumeLine = (reply) => /^resume: .*$/m.exec(reply || "")?.[0] || "";

// Stops a job from any session. Returns [text, isError].
async function cancelJob(id) {
  const found = current(id);
  if (!found) {
    // not a job this server can find, but it may still hold a place in the queue
    const freed = validId(id) ? freeSlots(id) : 0;
    return freed ? [`${id} has no record; its ${freed} held place(s) in the queue are freed`] : [`unknown job ${id}`, true];
  }
  const s = found.state;
  const session = s.session ? `; session ${s.session}` : "";
  const childUnverified = "no verified process tree to stop";
  const stopLost = async (state) => {
    const killed = await killJobTree(state);
    const left = await stopLeftover(state);
    return [`${id} stopped (its server is gone; ${killed ? `process tree ${state.childPid} stop requested` : childUnverified})${session}.\n${left}`.trim()];
  };
  if (found.job) {
    if (s.status === "queued") {
      found.job.cancelled = true;
      finish(found.job, "cancelled", "cancelled before it started");
      return [`${id} cancelled before it started`];
    }
    if (s.status === "running") {
      found.job.cancel?.();
      await Promise.race([found.job.promise, sleep(25000)]);
      return [`${id} stopped (${found.job.treeKillRequested ? `process tree ${s.childPid} stop requested` : childUnverified}). Edits it made stay on disk${session}.\n${resumeLine(s.reply)}`.trim()];
    }
  } else if (s.status === "lost") {
    return stopLost(s);
  } else if (isPending(s)) {
    // owned by another live instance: ask it, so the job ends the same way as with its own cancel
    askCancel(id);
    let now = s;
    for (const until = Date.now() + (s.status === "running" ? 25000 : 5000); Date.now() < until && isPending(now); ) {
      await sleep(250);
      now = current(id)?.state || now;
    }
    if (now.status === "lost") return stopLost(now);
    if (!isPending(now)) return [`${id} ${now.status} by its own server (pid ${s.owner}). Edits it made stay on disk${session}.\n${resumeLine(now.reply)}`.trim()];
    // no answer: a server from before cancel requests, or one that is stuck
    if (s.status === "running") {
      const killed = await killJobTree(now);
      const left = await stopLeftover(s);
      return [`${id}: its server (pid ${s.owner}) did not answer the cancel request; ${killed ? `process tree ${now.childPid} stop requested directly` : childUnverified}${session}.\n${left}`.trim()];
    }
    return [`${id} is queued in server pid ${s.owner}, which did not answer the cancel request within 5 s (an older version of the server?). The request stays in place and is honoured when that server next looks.`, true];
  }
  // already ended: its session may still be running in OpenCode all the same
  const left = s.status === "done" ? "" : await stopLeftover(s);
  return [`${id} already ${s.status}${left ? `\n${left}` : ""}`];
}

const STEER_HINT = "To change or add to what a running job is doing, send it a follow-up with `message { job, text }` instead of cancelling it; the worker sees it after its current step, and its answer comes back in the job's result.";

// Shown in the client's system prompt even while the tools are deferred. Claude Code's own background tasks
// (run_in_background, background subagents) notify the session when they end; these jobs never do, and a session
// that treats them that way waits for nothing or polls now and then with sleep, Monitor or wakeups.
const SERVER_INSTRUCTIONS =
  "`run` hands a task to one of the user's workers (listed in its `worker` parameter; nothing else can be run) and returns a job id at once. " +
  "Wait with `result`, one call that holds every job id: it waits as long as this client allows and returns when a job ends. " +
  "While it comes back with jobs still running, call it again right away, with no status message in between. Never wait any other way: " +
  "no sleep, Monitor, ScheduleWakeup, cron, background shell loop or subagent, and do not end the turn while a job you need is running. " + STEER_HINT;

// A client that is gone (its pipe closed) must not end the server by an exception: the write fails, and stdin's
// end, or the error on stdout, starts the shutdown that stops the jobs.
const send = (msg) => {
  try {
    process.stdout.write(JSON.stringify(msg) + "\n");
  } catch {
    // the client is gone
  }
};

// What this client offers, kept for `list` and in clients.jsonl: whether a client can take a long job as an
// MCP task (the io.modelcontextprotocol/tasks extension) is known only from what it sends.
const TASKS_EXT = "io.modelcontextprotocol/tasks";
const VERSION = "4.5.1";

// ---- MCP tasks (WORKERS_TASKS=1) ----
// With protocol 2026-07-28 and the tasks extension a client takes a long job as a task: `run` returns at
// once, the client asks tasks/get now and then by itself, and hands the model the job's reply when it has ended.
// No call is held open and the model spends no request on waiting. Claude Code asks for that protocol first
// (server/discover) and falls back to initialize when the server does not know it, so this is behind a switch:
// off, nothing changes. The protocol has no handshake: every request says what the client can do.
const TASKS_ON = process.env.WORKERS_TASKS === "1";
const MODERN = "2026-07-28";
const PV = "io.modelcontextprotocol/protocolVersion";
const TASK_POLL_MS = Math.max(250, envNumber("WORKERS_TASK_POLL_MS", 5000));
const offersTasks = (params) => !!params?._meta?.["io.modelcontextprotocol/clientCapabilities"]?.extensions?.[TASKS_EXT];
const TASK_INSTRUCTIONS =
  "`run` hands a task to one of the user's workers (listed in its `worker` parameter; nothing else can be run). " +
  "It runs as a background task: the call returns at once and the job's reply is delivered to you when the job ends. " +
  "Start every job you need, then carry on with other work or end the turn. Do not wait for a job in any way: no `result` loop, " +
  "sleep, Monitor, ScheduleWakeup or subagent. `result` with `wait_seconds: 0` only looks at what a job is doing. " + STEER_HINT;
// The run tool's opening, which says how to wait, reworded for a client that takes the job as a task.
// What a look at a running task job ends with, and how soon a second look gets only that.
const TASK_WAIT = "Its reply is delivered to you when it ends. Do not look again: carry on with other work, or end the turn if nothing else is left.";
const LOOK_AGAIN_MS = envNumber("WORKERS_LOOK_AGAIN_MS", 60000);
const looked = new Map();
const taskDescription = (d) =>
  d.replace(/^.*? as `jobs`. /s, () => "Hands a task to a worker (another model working on its own) as a background task: the call returns at once, and the job's reply, with its session id, is delivered to you when the job ends. Do not call `result` to wait for it. ");
const iso = (ms) => new Date(ms || Date.now()).toISOString();
// A job as the extension's task. Whatever way it ended, its reply is the tool result ("failed" is for protocol errors).
function taskOf(s) {
  const done = !isPending(s);
  const t = { taskId: s.id, status: done ? "completed" : "working", createdAt: iso(s.started), lastUpdatedAt: iso(done ? s.finished : s.lastEvent || s.started), ttlMs: s.timeoutMs + 60 * MIN, pollIntervalMs: TASK_POLL_MS };
  if (done) t.result = { content: [{ type: "text", text: s.reply || `${s.id} ${s.status}` }], isError: !s.ok };
  else t.statusMessage = progressShort(s).slice(0, 300);
  return t;
}
const client = { protocol: "", version: "", methods: [], tasks: false };
function noteClient(method, params) {
  let changed = false;
  if (method && !client.methods.includes(method) && client.methods.length < 30) {
    client.methods.push(method);
    changed = /^(initialize|server\/|tasks\/)/.test(method);
  }
  const meta = params?._meta || {};
  const caps = [params?.capabilities, meta["io.modelcontextprotocol/clientCapabilities"]];
  const protocol = String(params?.protocolVersion || meta["io.modelcontextprotocol/protocolVersion"] || "");
  if (protocol && protocol !== client.protocol) {
    client.protocol = protocol;
    changed = true;
  }
  if (!client.tasks && caps.some((c) => c?.extensions?.[TASKS_EXT] || c?.tasks)) {
    client.tasks = true;
    changed = true;
  }
  if (params?.clientInfo) {
    client.version = String(params.clientInfo.version || "");
    client.capabilities = params.capabilities;
  }
  if (!changed) return;
  try {
    const line = { at: new Date().toISOString(), pid: process.pid, name: params?.clientInfo?.name || clientName, ...client };
    writeFileSync(join(STATE_DIR, "clients.jsonl"), `${JSON.stringify(line)}\n`, { flag: "a" });
  } catch {
    // a record only
  }
}

// The CLI uses the same backend catalog and command discovery as MCP.
export async function workerChoices(kind) {
  if (kind === "claude") return { models: CLAUDE_MODELS.map((m) => ({ id: m.id, efforts: m.efforts })) };
  if (kind === "codex") return { exe: CODEX_EXE, env: codexEnv(process.cwd()) };
  if (kind === AGY_PROVIDER) {
    const stdout = await agyExec(["models"]);
    return { models: stdout.split(/\r?\n/).map(line => line.split("\t")).filter(([id, label]) => CODEX_MODEL.test(id) && label)
      .map(([id, note]) => ({ id, note, efforts: AGY_EFFORTS })) };
  }
  const migration = profile.unmigrated();
  if (migration) throw Error(migration);
  const { agents, models } = await fetchCatalog();
  return { agents, models: models.filter((m) => !offReason(m.ref)) };
}

async function runProblem(a, named = !ALLOW_ANY) {
  const old = profile.unmigrated();
  if (old) return old;
  const wrong = checkArgs(a);
  if (wrong) return wrong;
  const by = await workerAbove();
  if (by) return NESTED(by);
  if (named) {
    const refused = useWorker(a);
    if (refused) return refused;
  }
  const bad = await validate(a);
  if (bad) return a._w ? `worker "${a._w.name}": ${bad}` : bad;
  const kind = kindOf(a);
  // Agy refreshes after taking a place; the other plans only have streamed readings.
  if (kind === AGY_PROVIDER || kind === "opencode") return "";
  await quotas.flushed();
  return quotaProblem(kind, a.allow_edits);
}

export async function testWorker(name) {
  const a = {
    worker: name, label: "worker test",
    prompt: "Reply with exactly: PONG. Do not use tools or change any files.",
    allow_edits: false, timeout_seconds: 60, idle_seconds: 45,
  };
  const bad = await runProblem(a, true);
  if (bad) throw Error(bad);
  const id = startJob(a);
  const job = jobs.get(id);
  const cancel = () => { void cancelJob(id).catch(() => {}); };
  process.once("SIGINT", cancel);
  try {
    await job.promise;
    return job.state;
  } finally {
    process.off("SIGINT", cancel);
  }
}

async function handle(msg) {
  // a line that is JSON but no request (null, a number, a batch) is not answered: the protocol has none here
  if (!msg || typeof msg !== "object" || Array.isArray(msg)) return;
  const { id, method } = msg;
  const params = msg.params && typeof msg.params === "object" ? msg.params : undefined;
  // a reply of the client to something this server never asked
  if (typeof method !== "string") return;
  noteClient(method, params);
  // a request of the newer protocol says so itself; its results carry resultType
  const modern = TASKS_ON && params?._meta?.[PV] !== undefined;
  const out = (m) => send(modern && m.result && !m.result.resultType ? { ...m, result: { resultType: "complete", ...m.result } } : m);
  if (modern) {
    if (params._meta[PV] !== MODERN)
      return send({ jsonrpc: "2.0", id, error: { code: -32022, message: "Unsupported protocol version", data: { supported: [MODERN], requested: params._meta[PV] } } });
    clientName = String(params._meta["io.modelcontextprotocol/clientInfo"]?.name || clientName);
    if (method === "server/discover")
      return out({
        jsonrpc: "2.0",
        id,
        result: {
          supportedVersions: [MODERN],
          capabilities: { tools: {}, extensions: { [TASKS_EXT]: {} } },
          _meta: { "io.modelcontextprotocol/serverInfo": { name: "claude-workers", version: VERSION } },
          instructions: offersTasks(params) ? TASK_INSTRUCTIONS : SERVER_INSTRUCTIONS,
        },
      });
    if (method === "tasks/get" || method === "tasks/cancel") {
      const f = current(fullId(String(params?.taskId ?? "")));
      if (!f) return send({ jsonrpc: "2.0", id, error: { code: -32602, message: `unknown task ${params?.taskId}` } });
      if (method === "tasks/cancel") {
        if (isPending(f.state) || f.state.status === "lost") await cancelJob(f.state.id);
        return out({ jsonrpc: "2.0", id, result: {} });
      }
      if (!isPending(f.state)) {
        delivered.add(f.state.id);
        collected.add(f.state.id);
      }
      return out({ jsonrpc: "2.0", id, result: taskOf(f.state) });
    }
  }
  if (method === "initialize") {
    clientName = String(params?.clientInfo?.name || "");
    return send({
      jsonrpc: "2.0",
      id,
      result: {
        protocolVersion: params?.protocolVersion || "2025-06-18",
        capabilities: { tools: { listChanged: true } },
        serverInfo: { name: "claude-workers", version: VERSION },
        instructions: SERVER_INSTRUCTIONS,
      },
    });
  }
  if (method === "notifications/initialized") {
    clientReady = true;
    return;
  }
  // the client gave up on a call (the user interrupted, or its own limit ran out): a wait must not answer it,
  // or the reply it carries would count as delivered without anyone having read it
  if (method === "notifications/cancelled") {
    if (params?.requestId !== undefined) cancelledCalls.add(params.requestId);
    return;
  }
  if (method === "tools/list") {
    demandCatalog();
    // first run in this folder: wait (bounded) for the live list; otherwise the cache answers at once
    if (!catalog && refreshing) await Promise.race([refreshing, new Promise((r) => setTimeout(r, 10000))]);
    const run = buildTool();
    return out({ jsonrpc: "2.0", id, result: { tools: [modern && offersTasks(params) ? { ...run, description: taskDescription(run.description) } : run, resultTool(), MESSAGE_TOOL, CANCEL_TOOL, LIST_TOOL] } });
  }
  if (method === "tools/call") {
    const reply = (text, isError = false) => out({ jsonrpc: "2.0", id, result: { content: [{ type: "text", text }], isError } });
    const a = params?.arguments && typeof params.arguments === "object" && !Array.isArray(params.arguments) ? params.arguments : {};
    if (params?.name === "run") {
      const bad = await runProblem(a);
      if (bad) return reply(bad, true);
      const active = inUse("all");
      const memWait = active > 0 ? memoryWait({ activeJobs: active }) : "";
      const waiting = active >= MAX_CONCURRENT
        ? ` (queued: ${MAX_CONCURRENT} jobs already running on this machine)`
        : memWait
          ? ` (queued: ${memWait})`
          : "";
      const job = startJob(a);
      const s = jobs.get(job).state;
      const model = `${a.model || resolveModel(a)}${a.effort ? `#${a.effort}` : ""}`;
      const on = a._w ? ` on worker ${a._w.name} (${model})` : a.model || a.effort ? ` on ${model}` : "";
      if (modern && offersTasks(params))
        return out({ jsonrpc: "2.0", id, result: { resultType: "task", ...taskOf(s), statusMessage: `started ${job}${on}${waiting}; its reply is delivered when it ends` } });
      return reply(`started ${job}${on}${waiting}, limit ${s.timeoutMs / 1000}s, idle ${s.idleMs / 1000}s. Wait for it with one call: result { job: "${job}" } (or several ids at once as \`jobs\`); it returns when the job ends. Nothing wakes you when a job ends: do not end your turn before you have its reply. To steer it meanwhile: message { job: "${job}", text }.`);
    }
    if (params?.name === "result") {
      const ids = [...new Set([...(Array.isArray(a.jobs) ? a.jobs : []), ...(a.job ? [a.job] : [])].map((j) => fullId(String(j))))];
      if (!ids.length) return reply("pass `job` or `jobs`", true);
      const pending = (s) => s.status === "running" || s.status === "queued";
      const look = () => new Map(ids.map((jid) => [jid, current(jid)]));
      let found = look();
      if (ids.every((jid) => !found.get(jid))) return reply(`unknown job${ids.length > 1 ? "s" : ""} ${ids.join(", ")} (no state in ${STATE_DIR}; any edits made are still on disk)`, true);
      // with several jobs, one already returned is not news
      const fresh = (jid) => ids.length === 1 || !delivered.has(jid);
      const ready = () => ids.some((jid) => found.get(jid) && !pending(found.get(jid).state) && fresh(jid));
      const anyPending = () => ids.some((jid) => found.get(jid) && pending(found.get(jid).state));
      // A client that takes jobs as tasks is handed each reply by itself: a call here never waits, and looking at
      // the same running jobs again within a minute gets one line, so a loop of looks has nothing to feed on.
      const asTask = modern && offersTasks(params);
      if (asTask && !ready() && anyPending()) {
        const running = ids.filter((jid) => found.get(jid) && pending(found.get(jid).state));
        const now = Date.now();
        const again = running.every((jid) => now - (looked.get(jid) || 0) < LOOK_AGAIN_MS);
        for (const jid of running) if (!again) looked.set(jid, now);
        if (again) return reply(`${running.join(", ")} still running. ${TASK_WAIT}`);
      }
      const most = asTask ? 0 : waitLimit();
      const asked = Number(a.wait_seconds);
      const until = Date.now() + Math.max(0, Math.min(most, a.wait_seconds === undefined || !Number.isFinite(asked) ? most : asked)) * 1000;
      // a progress message now and then: the caller's user sees what the jobs are doing, and a client that ends a
      // silent call (Claude Code: after 30 minutes) sees that this one is alive
      const token = params?._meta?.progressToken;
      let told = Date.now();
      let beat = 0;
      while (!ready() && anyPending() && Date.now() < until) {
        if (cancelledCalls.delete(id)) return; // the client gave up on this call: no answer, nothing counted as delivered
        if (token !== undefined && Date.now() - told >= PROGRESS_MS) {
          told = Date.now();
          const running = ids.map((jid) => found.get(jid)?.state).filter((s) => s && pending(s));
          send({ jsonrpc: "2.0", method: "notifications/progress", params: { progressToken: token, progress: ++beat, message: running.map(progressShort).join(" | ").slice(0, 300) } });
        }
        // only jobs still pending: a settled promise would end the race at once, every time
        const mine = ids.filter((jid) => found.get(jid) && pending(found.get(jid).state)).map((jid) => found.get(jid).job?.promise).filter(Boolean);
        await Promise.race([...mine, sleep(Math.min(2000, PROGRESS_MS, Math.max(0, until - Date.now())))]);
        found = look();
      }
      if (cancelledCalls.delete(id)) return;
      if (ids.length === 1) {
        const s = found.get(ids[0])?.state;
        if (!s) return reply(`unknown job ${ids[0]} (no state in ${STATE_DIR}; any edits made are still on disk)`, true);
        if (pending(s)) return reply(asTask ? `${progressOne(s)}
${TASK_WAIT}` : progressOne(s));
        collected.add(ids[0]);
        return reply(s.reply || `${ids[0]} ${s.status}`, !s.ok);
      }
      const parts = [];
      const lines = [];
      for (const jid of ids) {
        const f = found.get(jid);
        if (!f) lines.push(`${jid}: unknown`);
        else if (pending(f.state)) lines.push(progress(f.state));
        else if (!fresh(jid)) lines.push(`${jid}: ${f.state.status}, reply already returned (result { job: "${jid}" } returns it again)`);
        else {
          delivered.add(jid);
          collected.add(jid);
          parts.push(`## ${jid} · ${f.state.status}\n${f.state.reply || f.state.status}`);
        }
      }
      const left = ids.filter((jid) => found.get(jid) && pending(found.get(jid).state)).length;
      lines.push(left ? `${left} still running. ${asTask ? TASK_WAIT : NO_NOTICE}` : "All done.");
      return reply([...parts, lines.join("\n")].join("\n\n"));
    }
    if (params?.name === MESSAGE_TOOL.name) return reply(...(await messageJob(a.job, a.text)));
    if (params?.name === CANCEL_TOOL.name) return reply(...(await cancelJob(fullId(a.job))));
    if (params?.name === LIST_TOOL.name) return reply(await listText());
    return send({ jsonrpc: "2.0", id, error: { code: -32602, message: `unknown tool ${params?.name}` } });
  }
  if (method === "ping") return out({ jsonrpc: "2.0", id, result: {} });
  if (id !== undefined) send({ jsonrpc: "2.0", id, error: { code: -32601, message: `method not found: ${method}` } });
}

// Stop this instance's running jobs when the session closes, so no build is left behind.
let closing=false;
const SHUTDOWN_MS = Math.max(500, envNumber("WORKERS_SHUTDOWN_MS", 5000));
async function shutdown() {
  if (closing) return;
  closing=true;
  // The client that closed is not waiting: a probe or an interrupt that hangs must not keep this
  // process. A session not interrupted in time is left on its lease for the next coordinator.
  setTimeout(() => {
    for (const j of jobs.values()) {
      try { j.abandon?.(); } catch { /* leaving anyway */ }
    }
    process.exit(0);
  }, SHUTDOWN_MS);
  await Promise.allSettled([...jobs.values()].map(j=>{
    j.cancelled=true;
    // a job still waiting for its turn ends here, on disk too: other sessions see it cancelled, not queued
    if (j.state.status==="queued") finish(j,"cancelled","its Claude session closed before it started");
    return j.state.status==="running" && j.cancel?.(true);
  }));
  process.exit(0);
}

// WORKERS_NO_MAIN=1 (the tests) loads this file for its functions without serving stdin.
if (process.env.WORKERS_NO_MAIN !== "1") {
  process.stdin.on("end", shutdown);
  // a terminal that closes, Ctrl+C: stop the jobs as when the client closes, instead of leaving their processes behind
  for (const sig of ["SIGTERM", "SIGINT", "SIGHUP"]) process.on(sig, shutdown);
  process.stdout.on("error", shutdown);
  // One job's mishap must not end the server, which would lose every other job it runs: say what happened on
  // stderr (the client's log) and go on.
  for (const what of ["uncaughtException", "unhandledRejection"])
    process.on(what, (e) => {
      try {
        process.stderr.write(`claude-workers: ${what}, still serving: ${e?.stack || e}\n`);
      } catch {
        // nowhere to say it
      }
    });

  setTimeout(() => {
    sweepLost();
    pruneFiles();
    void pruneCodexTemps();
  }, 5000).unref();
  setInterval(() => { sweepLost(); pruneMessageRequests(); }, MIN).unref();
  // the worker list is the tool's description: tell the client when the user changes it
  for (const file of [WORKERS_FILE, LEGACY_WORKERS_FILE, QUOTA_FILE])
    watchFile(file, { interval: 3000, persistent: false }, () => {
      if (clientReady) send({ jsonrpc: "2.0", method: "notifications/tools/list_changed" });
    });

  createInterface({ input: process.stdin }).on("line", (line) => {
    if (!line.trim()) return;
    let msg;
    try {
      msg = JSON.parse(line);
    } catch (e) {
      process.stderr.write(`bad message: ${e.message}\n`);
      return;
    }
    // A request that fails inside the server is answered with an error: a client left without an answer waits
    // out its own time limit, and an unhandled rejection would end the server.
    handle(msg).catch((e) => {
      process.stderr.write(`request failed: ${e?.stack || e}\n`);
      if (msg && typeof msg === "object" && msg.id !== undefined && typeof msg.method === "string")
        send({ jsonrpc: "2.0", id: msg.id, error: { code: -32603, message: `internal error: ${String(e?.message || e).slice(0, 200)}` } });
    });
  });
}
