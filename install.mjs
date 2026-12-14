#!/usr/bin/env node
// Sets up the bridge on this PC: the OpenCode agent, Claude Code (every account), Claude Desktop.
// Run from this folder after copying it to ~/.claude/mcp-servers/workers:  node install.mjs
// An installation from before 4.0.0 is moved to the new names first (migrate.mjs, "Renamed in 4.0.0" in
// docs/bridge.md); while that installation is in use nothing is changed, unless WORKERS_MIGRATE_FORCE=1.
import { execFileSync, execSync } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { delimiter, dirname, isAbsolute, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { claudeJsonOf, migrate, SERVER } from "./migrate.mjs";

const wantRust = process.argv.includes("--rust");
const wantNode = process.argv.includes("--node");
if (wantRust && wantNode) {
  throw new Error("Pass either --rust or --node, not both.");
}
const useRust = wantRust || (!wantNode && process.env.WORKERS_USE_RUST === "1");
const bridgeDirFlag = process.argv.indexOf("--bridge-dir", 2);
const bridgeDir = bridgeDirFlag === -1 ? "" : process.argv[bridgeDirFlag + 1];
if (bridgeDirFlag !== -1 && (!bridgeDir || !isAbsolute(bridgeDir) || !existsSync(join(bridgeDir, "server.mjs")))) {
  throw new Error("--bridge-dir must name an absolute directory containing server.mjs");
}
const here = bridgeDir || dirname(fileURLToPath(import.meta.url));
const rustBinName = process.platform === "win32" ? "workers-bridge.exe" : "workers-bridge";
if (useRust && !existsSync(join(here, rustBinName))) {
  throw new Error(`Rust bridge binary not found at ${join(here, rustBinName)}. Build it with: cargo build --manifest-path bridge/Cargo.toml --release`);
}
const node = process.execPath;
const stamp = new Date().toISOString().replace(/[:.]/g, "-");
const ok = (m) => console.log(`ok    ${m}`);
const warn = (m) => console.log(`WARN  ${m}`);

// Same lookup as server.mjs, plus common install folders when OpenCode is not on PATH.
function opencodeOn(path, extra = []) {
  const exe = process.platform === "win32" ? "opencode.exe" : "opencode";
  const dirs = [...(path || "").split(delimiter), ...extra].filter(Boolean);
  for (const dir of dirs) {
    const real = join(dir, "node_modules", "@opencode", "cli", "bin", exe);
    if (existsSync(real)) return real;
    if (existsSync(join(dir, exe))) return join(dir, exe);
  }
  return null;
}

function findOpencode() {
  if (process.env.OPENCODE_EXE) return process.env.OPENCODE_EXE;
  const fromPath = opencodeOn(process.env.PATH);
  if (fromPath) return fromPath;
  const exe = process.platform === "win32" ? "opencode.exe" : "opencode";
  const extra = [
    join(process.env.LOCALAPPDATA || "", "Programs", "opencode"),
    join(process.env.LOCALAPPDATA || "", "Programs", "OpenCode"),
    join(process.env.LOCALAPPDATA || "", "opencode", "bin"),
    join(homedir(), ".opencode", "bin"),
    join(homedir(), ".local", "bin"),
    join(process.env.APPDATA || "", "npm", "node_modules", "@opencode", "cli", "bin"),
    join(process.env.ProgramFiles || "", "OpenCode"),
  ];
  for (const dir of extra) if (existsSync(join(dir, exe))) return join(dir, exe);
  return null;
}
const opencode = findOpencode();
// setup.ps1 may add private discovery paths. Use the persistent Windows PATH to
// decide whether a future Claude process needs the selected absolute executable.
const persistentPath = process.env.WORKERS_SETUP_PERSISTENT_PATH;
const onPath = !!opencode && !process.env.OPENCODE_EXE && (
  persistentPath === undefined
    ? opencodeOn(process.env.PATH, [join(homedir(), ".local", "bin")]) === opencode
    : opencodeOn(persistentPath)?.toLowerCase() === opencode.toLowerCase()
);
const serverEnv = opencode && !onPath ? { OPENCODE_EXE: resolve(opencode) } : {};
opencode ? ok(`OpenCode: ${opencode}`) : warn("OpenCode executable not found; set OPENCODE_EXE=<full path to opencode.exe> and re-run");

// Accepts JSONC: strips comments and trailing commas (outside strings) before parsing.
function parseJsonc(text) {
  let out = "";
  for (let i = 0; i < text.length; i++) {
    const c = text[i];
    if (c === '"') {
      let j = i + 1;
      while (j < text.length && text[j] !== '"') j += text[j] === "\\" ? 2 : 1;
      out += text.slice(i, j + 1);
      i = j;
    } else if (c === "/" && text[i + 1] === "/") {
      while (i < text.length && text[i] !== "\n") i++;
      out += "\n";
    } else if (c === "/" && text[i + 1] === "*") {
      i = text.indexOf("*/", i + 2);
      if (i < 0) break;
      i++;
    } else out += c;
  }
  return JSON.parse(out.replace(/,(\s*[}\]])/g, "$1"));
}

function editJson(path, fn) {
  if (!existsSync(path)) return warn(`${path} not found, skipped`);
  let data;
  try {
    data = parseJsonc(readFileSync(path, "utf8"));
  } catch (e) {
    return warn(`${path} could not be parsed (${e.message}); add the entries by hand`);
  }
  const before = JSON.stringify(data);
  fn(data);
  if (JSON.stringify(data) === before) return ok(`${path} is as it should be`);
  copyFileSync(path, `${path}.bak-${stamp}`);
  writeFileSync(path, JSON.stringify(data, null, 2) + "\n");
  ok(`${path} updated (backup .bak-${stamp})`);
}

// 1. The names of before 4.0.0 go, and the server is registered as "workers" in every Claude account's own
// configuration file and in Claude Desktop's, with the variables its old entry had (migrate.mjs).
const desktop =
  process.platform === "win32"
    ? join(process.env.APPDATA || "", "Claude", "claude_desktop_config.json")
    : process.platform === "darwin"
      ? join(homedir(), "Library", "Application Support", "Claude", "claude_desktop_config.json")
      : join(homedir(), ".config", "Claude", "claude_desktop_config.json");
const done = await migrate({ home: homedir(), tmp: tmpdir(), here, node, rust: useRust, desktop, env: serverEnv, force: process.env.WORKERS_MIGRATE_FORCE === "1", stamp });
if (done.refused) {
  console.log("\nNothing was changed: the installation from before 4.0.0 is in use.");
  for (const reason of done.refused) console.log(`  ${reason}`);
  console.log(
    "Let its jobs finish (or cancel them), close the Claude sessions that use it, and wait until its worker service has stopped " +
      "(ten minutes after the last job) or end that process. Then run this setup again. WORKERS_MIGRATE_FORCE=1 migrates anyway; jobs still running are then lost.",
  );
  process.exit(1);
}
const server = done.server;
const target = useRust ? join(dirname(server), rustBinName) : server;
for (const file of done.registered) ok(`"${SERVER}" is registered in ${file}`);
// Claude Code has not made its configuration file yet: its own command makes it. Without a shell where there is
// a choice: a folder name with a quote, a dollar sign or a backtick in it would otherwise be read by the shell.
// On Windows `claude` may be a .cmd, which only a shell starts; a path there can hold no quote.
if (!done.registered.includes(claudeJsonOf(join(homedir(), ".claude"), join(homedir(), ".claude")))) {
  const nativeClaude = process.env.CLAUDE_EXE;
  const claudeCli = (args, stdio) =>
    nativeClaude && (process.platform !== "win32" || /.exe$/i.test(nativeClaude))
      ? execFileSync(nativeClaude, args, { stdio })
      : claudeOnPath(args, stdio);
  const claudeOnPath = (args, stdio) =>
    process.platform === "win32"
      ? execSync(`claude ${args.map((a) => (/^[\w./:=@-]+$/.test(a) ? a : `"${a}"`)).join(" ")}`, { stdio })
      : execFileSync("claude", args, { stdio });
  try {
    const envArgs = Object.entries(serverEnv).flatMap(([k, v]) => ["-e", `${k}=${v}`]);
    const mcpArgs = useRust ? [target] : [node, server];
    claudeCli(["mcp", "add", "--scope", "user", ...envArgs, SERVER, "--", ...mcpArgs], "inherit");
    ok(`Claude Code: ${SERVER} registered (user scope)`);
  } catch {
    warn(`Claude Code CLI not found or failed; run: claude mcp add --scope user ${SERVER} -- ${useRust ? target : `node ${server}`}`);
    if (bridgeDir) process.exit(1);
  }
}

if (!process.argv.includes("--register-only")) {
  // 2. OpenCode agents
  const shell = (r) => ({ action: "shell", resource: r, effect: "allow" });
  const model = "deepseek/deepseek-flash#high";
  const ocDir = join(homedir(), ".config", "opencode");
  const ocConfig =
    ["opencode.json", "opencode.jsonc"].map((f) => join(ocDir, f)).find(existsSync) ||
    (mkdirSync(ocDir, { recursive: true }), writeFileSync(join(ocDir, "opencode.json"), '{ "$schema": "https://opencode.ai/config.json" }\n'), join(ocDir, "opencode.json"));
  // One agent for every job. Its edits and shell commands are "ask": a read-only job runs without --auto, so
  // OpenCode rejects them; an edit job runs with --auto, which approves them. Read-only commands are always allowed.
  editJson(ocConfig, (c) => {
    c.agents ??= {};
    const { permissions: _old, ...kept } = c.agents["deepseek-flash"] || {};
    c.agents["deepseek-flash"] = {
      ...kept,
      description: "Delegates work to DeepSeek Flash with high reasoning effort. Asks before edits and shell commands.",
      mode: kept.mode || "subagent",
      model: kept.model || model,
      permissions: [
        { action: "subagent", resource: "*", effect: "deny" },
        { action: "edit", resource: "*", effect: "ask" },
        { action: "shell", resource: "*", effect: "ask" },
        // `cargo clippy --fix` rewrites files, so clippy is not on the list of commands a read-only job may run
        ...["git status*", "git diff*", "git log*", "git show*", "cargo check*", "cargo test*"].map(shell),
        // the last matching rule wins: a worker never pushes, whatever an edit job approves
        { action: "shell", resource: "git push*", effect: "deny" },
      ],
    };
    delete c.agents["deepseek-flash-ro"]; // the old read-only twin, no longer needed
  });

  // 3. Claude Code's own wait on a tool call; jobs return at once now, so this is only a safety net.
  const settings = join(homedir(), ".claude", "settings.json");
  if (!existsSync(settings)) (mkdirSync(dirname(settings), { recursive: true }), writeFileSync(settings, "{}\n"));
  editJson(settings, (c) => {
    c.env ??= {};
    c.env.MCP_TOOL_TIMEOUT ??= "1800000";
  });

  // 4. Sign-in and smoke test in the same profile that actually runs workers.
  if (!process.argv.includes("--skip-smoke")) {
    try {
      if (!opencode) throw new Error("OpenCode executable not found");
      process.env.OPENCODE_EXE = opencode;
      const profile = await import("./job-service.mjs");
      const personal = existsSync(profile.workerFile) && JSON.parse(readFileSync(profile.workerFile, "utf8")).magicContextInJobs === true;
      const smoke = async svc => {
        const target = personal ? [] : profile.targetArgs(svc);
        const cwd = personal ? homedir() : dirname(profile.paths.OPENCODE_DB);
        const opts = { env: personal ? process.env : profile.environment(svc, cwd), cwd };
        const signed = () => JSON.parse(execFileSync(opencode, ["auth","list","--format","json",...target], { ...opts, timeout:20000, encoding:"utf8" }))
          .some(row => row.id === "deepseek" && row.connections?.length) ||
          execFileSync(opencode, ["models",...target], { ...opts, timeout:20000, encoding:"utf8" }).split(/\r?\n/).includes("deepseek/deepseek-flash");
        if (!signed() && process.argv.includes("--signin"))
          execFileSync(opencode, ["auth","login","deepseek",...target], { ...opts, stdio:"inherit" });
        if (!signed()) return warn(personal ? "Sign in with opencode auth login deepseek." : "Sign in for DeepSeek in Claude Workers › Workers, or run node bridge-auth.mjs login deepseek.");
        const out = execFileSync(opencode, ["run","--agent","deepseek-flash","--archived",...target,"Reply with exactly: PONG"],
          { ...opts, input:"", encoding:"utf8", timeout:120000 });
        out.includes("PONG") ? ok("OpenCode + DeepSeek reply: PONG") : warn("OpenCode did not reply PONG.");
      };
      if (personal) await smoke(null); else await profile.using(smoke);
    } catch {
      warn("OpenCode smoke test failed. Check the worker's DeepSeek sign-in.");
    }
  }
}
if (done.summary.length) console.log(`\n${done.summary.join("\n")}`);
console.log("\nDone. Fully quit Claude Desktop (tray icon too) and reopen; start a new Claude Code session.");
