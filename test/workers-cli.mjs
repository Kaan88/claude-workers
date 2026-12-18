import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { copyFileSync, existsSync, linkSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, symlinkSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import { after, test } from "node:test";
import { promisify } from "node:util";
import { birth } from "./birth.mjs";

const bridgeBin = process.env.WORKERS_BRIDGE_BIN;
assert.ok(bridgeBin && existsSync(bridgeBin), "Set WORKERS_BRIDGE_BIN to the Rust bridge executable");
const root = mkdtempSync(join(tmpdir(), "workers-cli-"));
after(() => rmSync(root, { recursive: true, force: true }));
const cliBin = process.env.WORKERS_CLI_BIN || bridgeBin;
const cliPrefix = process.env.WORKERS_CLI_ARGS_PREFIX
  ? process.env.WORKERS_CLI_ARGS_PREFIX.split(/\s+/).filter(Boolean)
  : /^workers-bridge(?:\.exe)?$/i.test(basename(cliBin))
    ? ["cli"]
    : [];
const spawnCli = (args, options) => /\.(cmd|bat)$/i.test(cliBin)
    ? spawn(process.env.ComSpec || "cmd.exe", ["/d", "/c", cliBin, ...cliPrefix, ...args], options)
    : spawn(cliBin, [...cliPrefix, ...args], options);
const execCli = (args, options) => /\.(cmd|bat)$/i.test(cliBin)
    ? execute(process.env.ComSpec || "cmd.exe", ["/d", "/c", cliBin, ...cliPrefix, ...args], options)
    : execute(cliBin, [...cliPrefix, ...args], options);
const fixture = new URL("./fake-opencode.mjs", import.meta.url);
const exe = {};
for (const name of ["opencode", "codex", "agy"]) {
  exe[name] = join(root, name + (process.platform === "win32" ? ".exe" : ""));
  try { linkSync(process.execPath, exe[name]); } catch { copyFileSync(process.execPath, exe[name]); }
}
const execute = promisify(execFile);

test("Switch can identify the pinned CLI reader in the built bridge without launching it", async () => {
  const id = readFileSync(new URL("../bridge/claude-cli-reader.txt", import.meta.url), "utf8").trim();
  assert.match(id, /^[a-f0-9]{64}$/);
  const marker = `workers-cli-v1:${id}:end`;
  const image = readFileSync(bridgeBin);
  const prefix = Buffer.from("workers-cli-v1:");
  let hits = 0;
  for (let i = image.indexOf(prefix); i !== -1; i = image.indexOf(prefix, i + 1)) {
    assert.equal(image.toString("utf8", i, i + marker.length), marker);
    hits++;
  }
  assert.ok(hits > 0);
  assert.equal((await execute(bridgeBin, ["--claude-cli-reader"], {env: profile().env})).stdout.trim(), marker);
});

function profile() {
  const home = mkdtempSync(join(root, "home-"));
  const file = join(home, "workers.json");
  const fake = join(home, "fake");
  mkdirSync(fake);
  const env = {
    ...process.env,
    HOME: home, USERPROFILE: home, APPDATA: home, LOCALAPPDATA: home, CODEX_HOME: join(home, "codex"),
    WORKERS_HOME: join(home, "bridge"), WORKERS_STATE_DIR: join(home, "state"),
    WORKERS_FILE: file, WORKERS_CLAUDE_FILE: join(home, "claude-workers.json"),
    WORKERS_OPENCODE_AGENT: "deepseek-flash",
    WORKERS_ALLOW_ANY: "", WORKERS_INSIDE_WORKER: "", WORKERS_CLAUDE: "0", WORKERS_CODEX: "",
    OPENCODE_EXE: exe.opencode, CODEX_EXE: exe.codex, OPENCODE_CONFIG_DIR: join(home, "opencode"),
    OPENCODE_SERVICE_FILE: join(home, "no-service.json"), WORKERS_ADD_WORKER: "",
    NODE_OPTIONS: "--import " + fixture.href + " --import " + new URL("./fake-agy.mjs", import.meta.url).href, FAKE_DIR: fake,
    AGY_EXE: exe.agy, FAKE_AGY_NODE: exe.agy,
  };
  delete env.OPENCODE_DB;
  delete env.WORKERS_OPENCODE_CONFIG_DIR;
  return {
    file, fake, env,
    cli: (...args) => execCli(args, { cwd: home, env, timeout: 20000 }).then(r => r.stdout),
    write: raw => writeFileSync(file, JSON.stringify(raw)),
    read: () => JSON.parse(readFileSync(file, "utf8")),
  };
}

function guide(p, args, input) {
  const child = spawnCli(args, {
    env: { ...p.env, WORKERS_FORCE_TTY: "1" },
    stdio: ["pipe", "pipe", "pipe"],
  });
  let content = "", rest = "", errors = "", sent = 0;
  child.stdin.on("error", () => {});
  child.stdout.setEncoding("utf8").on("data", text => {
    content += text;
    rest += text;
    const next = input[sent];
    const end = next && rest.indexOf(next[0]);
    if (next && end >= 0) {
      rest = rest.slice(end + next[0].length);
      child.stdin.write(next[1] + "\n");
      sent++;
    }
  });
  child.stderr.setEncoding("utf8").on("data", text => { errors += text; });
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      child.kill();
      reject(Error("Guide stopped before " + input[sent]?.[0] + "\n" + content + "\n" + errors));
    }, 20000);
    child.once("error", error => { clearTimeout(timer); reject(error); });
    child.once("close", code => {
      clearTimeout(timer);
      if (code || sent !== input.length) reject(Error("Guide failed (" + code + ")\n" + content + "\n" + errors));
      else resolve(content);
    });
  });
}

test("list, add, default and remove preserve caller-owned data and serialize concurrent edits", async () => {
  const p = profile();
  p.write({ favorite: { anything: ["kept"] }, default: "old", workers: {
    old: { runs: "claude", model: "haiku", ownField: "kept" },
    disabled: { runs: "codex", disabled: true },
  } });
  assert.match(await p.cli("list"), /old \(default\).*Claude Code.*haiku/);
  assert.match(await p.cli("list"), /disabled\s+disabled/);
  await Promise.all([
    p.cli("add", "model-gateway-review", "--runs", "opencode", "--agent", "deepseek-flash", "--model", "home-gateway/sonnet"),
    p.cli("add", "local-codex", "--runs", "codex", "--model", "gpt-test", "--effort", "high", "--max-context", "400k", "--read-only", "--network"),
  ]);
  assert.equal(p.read().workers["model-gateway-review"].model, "home-gateway/sonnet");
  assert.deepEqual(p.read().workers["local-codex"], { runs: "codex", model: "gpt-test", effort: "high", maxContext: 400000, network: true, readOnly: true });
  assert.deepEqual(p.read().favorite, { anything: ["kept"] });
  assert.equal(p.read().workers.old.ownField, "kept");
  assert.match(readFileSync(p.file, "utf8"), /\n  "workers": \{\n/);
  await assert.rejects(p.cli("default", "disabled"), { stderr: /enabled, valid/ });
  await p.cli("default", "local-codex");
  assert.equal(p.read().default, "local-codex");
  await p.cli("remove", "local-codex");
  assert.ok(!Object.hasOwn(p.read(), "default"));
  assert.match(await p.cli("list"), /model-gateway-review \(default\)/);
});

test("existing and newly added Claude workers share the configured mode", async () => {
  const p = profile();
  const old = { runs: "claude", model: "haiku" };
  p.write({workers:{old}});
  assert.match(await p.cli("list"), /old .*print JSON/);
  p.write({claudeMode:"cli",workers:{old,off:{...old,disabled:true}}});
  await p.cli("add","review","--runs","claude","--model","sonnet","--read-only");
  assert.equal(p.read().claudeMode,"cli");
  assert.deepEqual(p.read().workers.old,old);
  const list = await p.cli("list");
  assert.match(list,/old .*interactive CLI.*haiku/);
  assert.match(list,/review .*interactive CLI.*sonnet.*read-only/);
  assert.match(list,/off\s+disabled/);
});

test("Antigravity add, list and read-only test use the selected worker", async () => {
  const p = profile();
  await p.cli("add", "agy-review", "--runs", "antigravity", "--model", "gemini-4-hydrogen", "--effort", "low",
    "--agent", "reviewer", "--instructions", "Be brief.", "--network", "--read-only");
  assert.deepEqual(p.read().workers["agy-review"], {
    runs: "antigravity", model: "gemini-4-hydrogen", effort: "low", agent: "reviewer",
    instructions: "Be brief.", network: true, readOnly: true,
  });
  assert.match(await p.cli("list"), /agy-review.*Antigravity CLI.*gemini-4-hydrogen/);
  assert.match(await p.cli("test", "agy-review"), /uses Antigravity plan quota\.[\s\S]*answered PONG/);
  await assert.rejects(p.cli("add", "bad", "--runs", "antigravity", "--effort", "ultra"), { stderr: /Invalid effort/ });
  await assert.rejects(p.cli("add", "bad", "--runs", "antigravity", "--agent=--auto"), { stderr: /Invalid agent/ });
});

test("invalid definitions and malformed files leave the saved configuration alone", async () => {
  const p = profile();
  for (const [args, error] of [
    [["m", "--runs", "claude", "--model", "bad-alias"], /Invalid model/],
    [["m", "--runs", "codex", "--effort", "turbo"], /Invalid effort/],
    [["m", "--runs", "opencode"], /require --agent/],
    [["m", "--runs", "opencode", "--agent=-a"], /may not begin with a dash/],
    [["m", "--runs", "claude", "--network"], /Invalid network/],
    [["m", "--runs", "codex", "--max-context", "-10"], /Invalid --max-context/],
    [["m", "--runs", "codex", "--max-context", "abc"], /Invalid --max-context/],
  ]) await assert.rejects(p.cli("add", ...args), { stderr: error });
  assert.ok(!existsSync(p.file));
  writeFileSync(p.file, '{"workers":');
  await assert.rejects(p.cli("add", "m", "--runs", "claude"), { stderr: /Invalid JSON/ });
  assert.equal(readFileSync(p.file, "utf8"), '{"workers":');
});

test("first edit carries forward the implicit default and legacy workers; setup stays quiet on pipes", async () => {
  const p = profile();
  writeFileSync(p.env.WORKERS_CLAUDE_FILE, JSON.stringify({ workers: { legacy: { model: "opus", ownField: 42 } } }));
  p.env.WORKERS_ADD_WORKER = "1";
  assert.equal(await p.cli("add", "--offer"), "");
  assert.ok(!existsSync(p.file));
  assert.match(await p.cli("list"), /deepseek-flash \(default\)/);
  await p.cli("add", "cc", "--runs", "claude", "--model", "haiku");
  assert.equal(p.read().workers["deepseek-flash"].agent, "deepseek-flash");
  assert.deepEqual(p.read().workers.legacy, { model: "opus", ownField: 42, runs: "claude" });
  await assert.rejects(p.cli("add", "cc", "--runs", "codex"), { stderr: /already exists/ });
});

test("terminal setup can be skipped and discovers OpenCode agents and models", async () => {
  const p = profile();
  await guide(p, ["add", "--offer"], [["Add a Claude Workers worker now?", "n"]]);
  assert.ok(!existsSync(p.file));
  p.write({ magicContextInJobs: true, workers: {} });
  const output = await guide(p, ["add", "--offer"], [
    ["Add a Claude Workers worker now?", "y"], ["Backend (number or name):", "1"],
    ["Worker name:", "review"], ["OpenCode agent", "deepseek-flash"],
    ["Model override", "fake/model"], ["Effort (Enter", "high"],
    ["Description for Claude", "Code review"], ["Allow only read-only jobs?", "y"],
    ["Make it the default worker?", "y"],
  ]);
  assert.match(output, /\d+\. deepseek-flash/);
  assert.match(output, /\d+\. fake\/model/);
  assert.equal(p.read().default, "review");
  assert.match(await p.cli("test", "review"), /review answered PONG/);
  assert.match(readFileSync(join(p.fake, "run.log"), "utf8"), /"--agent","deepseek-flash"/);
  await guide(p, ["add", "--offer"], []);
  p.env.WORKERS_ADD_WORKER = "1";
  await guide(p, ["add", "--offer"], [["Add a Claude Workers worker now?", "n"]]);
});

test("the Codex picker follows model pages, and the test uses the named runtime", async () => {
  const p = profile();
  const output = await guide(p, ["add", "cx"], [
    ["Backend (number or name):", "codex"], ["Model (Enter", "gpt-page-two"],
    ["Effort (Enter", "high"], ["Description for Claude", ""], ["Allow only read-only jobs?", "y"],
    ["Enable network and GitHub sign-in", "n"], ["Make it the default worker?", "n"],
  ]);
  assert.match(output, /\d+\. gpt-test/);
  assert.match(output, /\d+\. gpt-page-two/);
  assert.match(await p.cli("test", "cx"), /cx answered PONG/);
  const entry = JSON.parse(readFileSync(join(p.fake, "codex.log"), "utf8").trim());
  assert.match(entry.argv.join(" "), /sandbox_mode="read-only"/);
  assert.equal(entry.threadSettings.model, "gpt-page-two");
  assert.match(entry.prompt, /Reply with exactly: PONG/);
  await p.cli("add", "broken", "--runs", "codex", "--model", "exit-early");
  await assert.rejects(p.cli("test", "broken"), { stderr: /codex exited 1/i });
  await assert.rejects(p.cli("test", "missing"), { stderr: /unknown worker "missing"/ });
});

test("the worker smoke test accepts punctuation and case around PONG but rejects extra words", async () => {
  const p = profile();
  p.write({ magicContextInJobs: true, workers: { review: { runs: "opencode", agent: "deepseek-flash" } } });
  for (const reply of ["PONG.", "  «pOnG!»  "]) {
    p.env.FAKE_TEST_REPLY = reply;
    assert.match(await p.cli("test", "review"), /review answered PONG/);
  }
  p.env.FAKE_TEST_REPLY = "PONG and done.";
  await assert.rejects(p.cli("test", "review"), { stderr: /did not return PONG/ });
});

test("the Claude picker offers the bridge's aliases", async () => {
  const p = profile();
  p.env.WORKERS_CLAUDE = "";
  p.env.CLAUDE_EXE = process.execPath;
  const output = await guide(p, ["add", "cc"], [
    ["Backend (number or name):", "claude"], ["Claude model", "3"],
    ["Effort (Enter", "medium"], ["Description for Claude", ""], ["Allow only read-only jobs?", "n"],
    ["Make it the default worker?", "y"],
  ]);
  for (const alias of ["fable", "opus", "sonnet", "haiku"]) assert.ok(output.includes(". " + alias), output);
  assert.deepEqual(p.read().workers.cc, { runs: "claude", model: "sonnet", effort: "medium" });
  assert.equal(p.read().default, "cc");
});

test("first edit keeps disabled legacy entries and their unknown numeric tokens", async () => {
  const p = profile();
  const exact = "123456789012345678901234567890";
  writeFileSync(p.env.WORKERS_CLAUDE_FILE,
    '{"workers":{"archived":{"model":"opus","disabled":true,"meta":{"id":' + exact +
    '}},"deepseek-flash":{"model":"haiku","disabled":true},"deepseek-flash-legacy":{"model":"sonnet"}}}');
  await p.cli("add", "review", "--runs", "claude");
  const result = readFileSync(p.file, "utf8");
  assert.match(result, new RegExp('"id":' + exact));
  assert.equal(p.read().workers.archived.disabled, true);
  assert.equal(p.read().workers.archived.runs, "claude");
  assert.equal(p.read().workers["deepseek-flash-legacy-2"].disabled, true);
  assert.equal(p.read().workers.review.model, "sonnet");
});

test("edits preserve an implicit default and untouched JSON numbers", async () => {
  const p = profile();
  const exact = "184467440737095516160001";
  writeFileSync(p.file, '{"custom":{"n":' + exact + '},"workers":{"existing":{"runs":"codex","tag":' + exact + '}}}');
  await p.cli("add", "opencode-review", "--runs", "opencode", "--agent", "deepseek-flash");
  await p.cli("add", "other", "--runs", "claude");
  await p.cli("remove", "other");
  assert.equal(p.read().default, "existing");
  assert.equal(readFileSync(p.file, "utf8").split(exact).length, 3);
});

test("CLI honors the desktop lock and sees edits made before it acquires the lock", async () => {
  const p = profile();
  p.write({ workers: {} });
  const owner = { pid: process.pid, birth: await birth(process.pid), created: Date.now(), writer: "Claude Workers", token: "desktop" };
  writeFileSync(p.file + ".lock", JSON.stringify(owner));
  await assert.rejects(p.cli("add", "cli", "--runs", "claude"), {
    stderr: new RegExp(`Workers file is locked\\. Being saved by Claude Workers, pid ${process.pid}`),
  });
  p.write({ workers: { desktop: { runs: "codex" } } });
  rmSync(p.file + ".lock");
  await p.cli("add", "cli", "--runs", "claude");
  assert.deepEqual(Object.keys(p.read().workers), ["desktop", "cli"]);
  assert.ok(!existsSync(p.file + ".lock"));
});

test("CLI reclaims an old empty lock with two simultaneous takers", async () => {
  const p = profile();
  p.write({ workers: {} });
  const lock = p.file + ".lock";
  writeFileSync(lock, "");
  const old = new Date(Date.now() - 10_000);
  utimesSync(lock, old, old);
  await Promise.all([
    p.cli("add", "first", "--runs", "claude"),
    p.cli("add", "second", "--runs", "codex"),
  ]);
  assert.deepEqual(Object.keys(p.read().workers).sort(), ["first", "second"]);
  assert.ok(!existsSync(lock));
});

test("CLI replaces dead and reused owners and a live owner's expired lease", async () => {
  const p = profile();
  p.write({ workers: {} });
  const child = spawn(process.execPath, ["-e", ""]);
  await new Promise((resolve, reject) => child.once("close", resolve).once("error", reject));
  const live = await birth(process.pid);
  const records = [
    { pid: child.pid, birth: live, created: Date.now() },
    { pid: process.pid, birth: "reused", created: Date.now() },
    { pid: process.pid, birth: live, created: Date.now() - 60_001 },
  ];
  for (const [index, record] of records.entries()) {
    writeFileSync(p.file + ".lock", JSON.stringify({ ...record, writer: "Claude Workers", token: "desktop" }));
    await p.cli("add", "worker-" + index, "--runs", "claude");
  }
  assert.equal(Object.keys(p.read().workers).length, 3);
  assert.ok(!existsSync(p.file + ".lock"));
});

test("editing a symlinked list writes the target and retains the link", async t => {
  const p = profile();
  const target = p.file + ".target";
  writeFileSync(target, '{"workers":{}}');
  try { symlinkSync(target, p.file, "file"); }
  catch (error) {
    if (error.code === "EPERM" || error.code === "EACCES") { t.skip("File symlinks are disabled on this host"); return; }
    throw error;
  }
  await p.cli("add", "review", "--runs", "claude");
  assert.ok(lstatSync(p.file).isSymbolicLink());
  assert.equal(JSON.parse(readFileSync(target, "utf8")).workers.review.model, "sonnet");
  rmSync(target);
  await p.cli("add", "new-target", "--runs", "claude");
  assert.ok(lstatSync(p.file).isSymbolicLink());
  assert.equal(JSON.parse(readFileSync(target, "utf8")).workers["new-target"].model, "sonnet");
});

test("registration pins an OpenCode executable found only on setup's temporary PATH", async () => {
  const p = profile();
  const { dirname } = await import("node:path");
  const config = join(p.env.HOME, ".claude.json");
  const profiles = join(p.env.HOME, ".config", "opencode", "opencode.json");
  mkdirSync(dirname(profiles), { recursive: true });
  const original = '{"agents":{"kept":{"model":"original"}}}';
  writeFileSync(profiles, original);
  writeFileSync(config, '{"mcpServers":{}}');
  const env = {
    ...p.env, OPENCODE_EXE: "", WORKERS_SETUP_PERSISTENT_PATH: "",
    PATH: dirname(exe.opencode) + (process.platform === "win32" ? ";" : ":") + p.env.PATH,
  };
  await execute(bridgeBin, ["install", "--register-only"], { env });
  // The installer canonicalizes PATH entries, including Windows 8.3 aliases like RUNNER~1.
  const pinned = JSON.parse(readFileSync(config, "utf8")).mcpServers.workers.env.OPENCODE_EXE;
  assert.equal(pinned, realpathSync.native(exe.opencode));
  assert.equal(readFileSync(profiles, "utf8"), original);
});
