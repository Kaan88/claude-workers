// Tests for the bridge. Run: node test/test.mjs
// Part 1 checks the rules that need no process (queue places, idle limits, the result line).
// Part 2 drives the real server over MCP stdio against test/fake-opencode.mjs, so no model is called.
import assert from "node:assert/strict";
import { antigravityQuota, tightestQuota } from "../quota.mjs";
import { commandPermission } from "./fake-agy.mjs";
import { execFile, spawn } from "node:child_process";
import { promisify } from "node:util";
import { ancestors, birth, processDescendants } from "../process-identity.mjs";
import { randomBytes } from "node:crypto";
import { constants, copyFileSync, lstatSync, existsSync, linkSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, realpathSync, renameSync, rmSync, statSync, symlinkSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, delimiter, dirname, join, resolve, sep } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const serverFile = join(here, "..", "server.mjs");
const bridgeBin = process.env.WORKERS_BRIDGE_BIN || "";
const root = realpathSync.native(mkdtempSync(join(tmpdir(), "bridge-test-"))); // macOS: /var is a link
const scratchId = statSync(root, { bigint: true });
function removeScratch() {
  const current = lstatSync(root, { bigint: true, throwIfNoEntry: false });
  if (!current) return;
  if (!current.isDirectory() || current.dev !== scratchId.dev || current.ino !== scratchId.ino || realpathSync.native(root) !== root) {
    throw Error(`Test directory changed; refusing cleanup: ${root}`);
  }
  rmSync(root, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 });
}
// Also cover an exception during setup or a premature exit between tests.
function onExit() {
  try {
    removeScratch();
  } catch (e) {
    console.error(`Bridge test cleanup failed: ${root}`, e);
    process.exitCode ||= 1;
  }
}
process.once("exit", onExit);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let failed = 0;
let passed = 0;
let skipped = 0;
async function test(name, fn) {
  const t = Date.now();
  try {
    await fn();
    passed++;
    console.log(`ok   ${name} (${Date.now() - t} ms)`);
  } catch (e) {
    failed++;
    console.log(`FAIL ${name}\n     ${String(e.stack || e).split("\n").join("\n     ")}`);
  }
}
async function nodeTest(name, fn) {
  if (bridgeBin) {
    skipped++;
    console.log(`skip ${name} — skipped (Node only)`);
    return;
  }
  return test(name, fn);
}
const alive = (pid) => {
  try {
    process.kill(pid, 0);
    return true;
  } catch (e) {
    return e.code === "EPERM";
  }
};
async function until(what, fn, ms = 15000) {
  for (const end = Date.now() + ms; Date.now() < end; await sleep(100)) {
    const v = await fn();
    if (v) return v;
  }
  throw new Error(`timed out waiting for ${what}`);
}

// ---------- part 1: the rules ----------

process.env.WORKERS_NO_MAIN = "1";
process.env.WORKERS_STATE_DIR = join(root, "unit-state");
process.env.WORKERS_CLAUDE = "0";
process.env.OPENCODE_CONFIG_DIR = join(root, "no-oc-config");
process.env.WORKERS_HOME = join(root, "workers");
delete process.env.OPENCODE_DB;
delete process.env.WORKERS_OPENCODE_CONFIG_DIR;
// the tests may themselves run inside a worker's job: their servers are not that worker's
delete process.env.WORKERS_INSIDE_WORKER;
delete process.env.WORKERS_ALLOW_NESTED;
const bridge = bridgeBin ? null : await import(pathToFileURL(serverFile).href);

const permissionCases = JSON.parse(readFileSync(join(here, "agent-permission-fixtures.json"), "utf8"));
await nodeTest("desktop and bridge share agent admission and read-only worker fixtures", () => {
  for (const item of permissionCases) {
    assert.equal(bridge.guardedAgent(item.agent), item.guarded, item.name);
    assert.equal(bridge.workerDeclinesEdits(item.worker, true), item.declinesEditJob, item.name);
    assert.equal(bridge.workerDeclinesEdits(item.worker, false), false, item.name);
  }
});

await nodeTest("a queue place is free when its heartbeat stopped, its server died or its job ended", () => {
  const live = { ageMs: 1000, ownerAlive: true, jobStatus: "running" };
  assert.equal(bridge.slotIsStale(live), false);
  assert.equal(bridge.slotIsStale({ ...live, jobStatus: "queued" }), false);
  assert.equal(bridge.slotIsStale({ ...live, jobStatus: "" }), false, "a job with no state file yet keeps its place");
  assert.equal(bridge.slotIsStale({ ...live, ageMs: 31000 }), true, "no heartbeat for 30 s");
  assert.equal(bridge.slotIsStale({ ...live, ownerAlive: false }), true);
  for (const status of ["done", "failed", "timeout", "cancelled", "lost"]) assert.equal(bridge.slotIsStale({ ...live, jobStatus: status }), true, `${status} never holds a place`);
});

await nodeTest("the idle limit is the longer one only while a tool call is in flight", () => {
  const limits = { idleMs: 1200e3, toolIdleMs: 2700e3 };
  const flight = { label: 'shell "cargo build"', since: 0 };
  assert.deepEqual(bridge.idleVerdict({ ...limits, quietMs: 1199e3, flight: null }), { limitMs: 1200e3, expired: false });
  assert.deepEqual(bridge.idleVerdict({ ...limits, quietMs: 1201e3, flight: null }), { limitMs: 1200e3, expired: true });
  assert.deepEqual(bridge.idleVerdict({ ...limits, quietMs: 1201e3, flight }), { limitMs: 2700e3, expired: false });
  assert.deepEqual(bridge.idleVerdict({ ...limits, quietMs: 2701e3, flight }), { limitMs: 2700e3, expired: true });
  assert.equal(bridge.idleVerdict({ idleMs: 3000e3, toolIdleMs: 2700e3, quietMs: 2800e3, flight }).expired, false, "never shorter than the plain limit");
});

await nodeTest("the timeout reason names the tool in flight and for how long", () => {
  assert.equal(bridge.idleReason({ limitMs: 1200e3, flight: null }), "no output for 1200s, no tool call in flight");
  assert.equal(
    bridge.idleReason({ limitMs: 2700e3, flight: { label: 'shell "cargo build"', since: 1000 }, now: 2711e3 }),
    'no output for 2700s while tool shell "cargo build" was in flight for 2710s',
  );
  assert.match(bridge.idleReason({ limitMs: 2700e3, flight: { unknown: true, label: "x", since: 0 } }), /open step \(OpenCode could not say which tool/);
});

await nodeTest("background work a turn left running is read from both runtimes' events and keeps its start time", () => {
  const build = "export CARGO_TARGET_DIR=E:/t CARGO_BUILD_JOBS=2\ncargo clippy --workspace --all-targets";
  const oc = bridge.backgroundUpdate({ type: "background_wait", jobs: [{ id: "sh_1", kind: "shell", title: build }, { id: "sh_2", kind: "shell", title: "cargo test" }] }, null, 5000);
  assert.deepEqual(oc, { label: 'background shell "export CARGO_TARGET_DIR=E:/t CARGO_BUILD_JOBS=2 cargo clippy --workspace --all-t" and 1 more', since: 5000, background: true, count: 2 });
  const cc = { type: "system", subtype: "background_tasks_changed", tasks: [{ task_id: "b1", task_type: "local_bash", description: "cargo build" }] };
  assert.deepEqual(bridge.backgroundUpdate(cc, oc, 9000), { label: 'background shell "cargo build"', since: 5000, background: true, count: 1 }, "a change of the list keeps when the work began");
  assert.equal(bridge.backgroundUpdate({ ...cc, tasks: [] }, oc), null, "an empty list: nothing left in the background");
  assert.equal(bridge.backgroundUpdate({ type: "background_wait", jobs: [] }, oc), null);
  assert.equal(bridge.backgroundUpdate({ type: "step_finish" }, oc), undefined, "other events change nothing");
  assert.equal(bridge.backgroundUpdate({ type: "system", subtype: "init" }, oc), undefined);
  assert.equal(bridge.backgroundUpdate({ type: "background_wait", jobs: "x" }, oc), undefined);
  assert.equal(bridge.backgroundUpdate({ type: "background_wait", jobs: [{ kind: "subagent" }] }, null, 1).label, "background subagent");
  // it counts as a flight: the longer limit applies, and the reason says what was still running
  assert.equal(bridge.idleVerdict({ idleMs: 1200e3, toolIdleMs: 2700e3, quietMs: 1300e3, flight: oc }).expired, false);
  assert.equal(
    bridge.idleReason({ limitMs: 2700e3, flight: { label: 'background shell "cargo build"', since: 1000, background: true }, now: 2711e3 }),
    'no output for 2700s while background shell "cargo build" had been running for 2710s',
  );
});

await nodeTest("a Claude Code worker on an edit job is told how to run a long command", () => {
  assert.match(bridge.CLAUDE_LONG_COMMANDS, /run_in_background and a timeout long enough/);
  assert.match(bridge.CLAUDE_LONG_COMMANDS, /Do not poll it with sleep/);
});

await nodeTest("a tool is labelled with its name and the first 80 characters of its command", () => {
  assert.equal(bridge.toolLabel("shell", { command: "cargo   build\n --release" }), 'shell "cargo build --release"');
  assert.equal(bridge.toolLabel("shell", { command: "x".repeat(200) }), `shell "${"x".repeat(80)}"`);
  assert.equal(bridge.toolLabel("read", { path: "a/b.rs" }), 'read "a/b.rs"');
  assert.equal(bridge.toolLabel("ctx_reduce", {}), "ctx_reduce");
  assert.equal(bridge.toolLabel("task", undefined), "task");
});

await nodeTest("a running tool call is found in a session's newest messages", () => {
  const tool = (status, name = "shell") => ({ type: "tool", id: "t", name, state: { status, input: { command: "cargo test" } }, time: { created: 5e12, ran: 6e12 } });
  assert.equal(bridge.findRunningTool([{ type: "assistant", content: [{ type: "text", text: "hi" }, tool("completed")] }]), null);
  assert.equal(bridge.findRunningTool([{ type: "assistant", content: [tool("streaming")] }]), null, "input still being written is the model's turn");
  assert.deepEqual(bridge.findRunningTool([{ type: "assistant", content: [tool("completed", "read"), tool("running")] }]), { label: 'shell "cargo test"', since: 6e12 });
  assert.equal(bridge.findRunningTool([{ content: [{ ...tool("running"), time: {} }] }], 42).since, 42);
  assert.equal(bridge.findRunningTool(null), null);
  assert.equal(bridge.findRunningTool("nonsense"), null);
});

await nodeTest("the result line gives tool calls, total time, peak idle and the last tool", () => {
  assert.equal(bridge.statsLine({ tools: 14, totalMs: 512400, peakIdleMs: 203000, lastTool: "shell" }), "14 tool calls · total 512s · peak idle 203s · last tool shell");
  assert.equal(bridge.statsLine({ tools: 1, totalMs: 900, peakIdleMs: 0, lastTool: "" }), "1 tool call · total 1s · peak idle 0s · last tool (none)");
});

await nodeTest("the resume note says whether the session can be continued", () => {
  assert.match(bridge.resumeNote({ session: "ses_1", interrupted: true, busy: false }), /idle \(its run was interrupted\); it can be continued right away/);
  assert.match(bridge.resumeNote({ session: "ses_1", interrupted: false, busy: true }), /STILL BUSY.*list.*cancel/);
  assert.match(bridge.resumeNote({ session: "ses_1", interrupted: null, busy: null }), /could not be asked.*wait a minute/);
  assert.match(bridge.resumeNote({ claude: true, session: "0b7e0000-0000-4000-8000-000000000000" }), /process tree was killed.*right away/);
  assert.match(bridge.resumeNote({ session: "" }), /no session was created/);
});

await nodeTest("a queued job's line gives its place among those waiting for the same pool", () => {
  const q = (id, started, waitPool) => ({ id, status: "queued", owner: process.pid, model: "fake/model", started, waitPool });
  const queued = [q("job_a_1", 1000, "all"), q("job_b_1", 2000, "local-x"), q("job_a_2", 3000, "all")];
  assert.match(bridge.listLine(queued[2], queued, 13000), /^job_a_2 queued · fake\/model · owner pid \d+ alive · started \d\d:\d\d:\d\d · queued 10s, place 2\/2 waiting for the machine$/);
  const memQ = { id: "job_m_1", status: "queued", owner: process.pid, model: "fake/model", started: 3000, waitPool: "", waitMemory: "waiting for free memory (1.4 GB free, needs 2 GB)" };
  assert.match(bridge.listLine(memQ, [memQ], 13000), /^job_m_1 queued · fake\/model · owner pid \d+ alive · started \d\d:\d\d:\d\d · queued 10s · waiting for free memory \(1\.4 GB free, needs 2 GB\)$/);
  assert.equal(bridge.memoryWait({ freeBytes: 1434 * 1024 * 1024, minFreeMb: 2048, activeJobs: 1 }), "waiting for free memory (1.4 GB free, needs 2 GB)");
  assert.equal(bridge.memoryWait({ freeBytes: 1434 * 1024 * 1024, minFreeMb: 2048, activeJobs: 0 }), "", "single-job exception");
  assert.equal(bridge.memoryWait({ freeBytes: 512 * 1024 * 1024, minFreeMb: 0, activeJobs: 2 }), "", "0 turns the check off");
  assert.equal(bridge.memoryWait({ freeBytes: 2048 * 1024 * 1024, minFreeMb: 2048, activeJobs: 1 }), "", "enough free memory");
  const run = { id: "job_a_3", status: "running", owner: process.pid, model: "m", started: 0, running: 1000, lastEvent: 9000, lastTool: "shell", session: "ses_1", inFlight: { label: 'shell "x"', since: 4000 } };
  assert.match(bridge.listLine(run, [], 13000), /running 12s · last tool shell · last output 4s ago · in flight: shell "x" for 9s · session ses_1$/);
  assert.match(bridge.listLine({ ...run, model: "antigravity/gemini-4-neon", effort: "medium" }, [], 13000), /^job_a_3 running · antigravity\/gemini-4-neon medium · /);
});

await nodeTest("a setting that is no number falls back to its default instead of becoming NaN", () => {
  const env = { A: "abc", B: "", C: "0", D: "7", E: "-3", F: "Infinity" };
  assert.equal(bridge.envNumber("A", 10, 1, env), 10, "a typo would otherwise queue every job for ever");
  assert.equal(bridge.envNumber("B", 10, 1, env), 10);
  assert.equal(bridge.envNumber("missing", 10, 1, env), 10);
  assert.equal(bridge.envNumber("C", 10, 0, env), 0, "0 is a value where 0 is allowed");
  assert.equal(bridge.envNumber("C", 10, 1, env), 10);
  assert.equal(bridge.envNumber("D", 10, 1, env), 7);
  assert.equal(bridge.envNumber("E", 10, 0, env), 10);
  assert.equal(bridge.envNumber("F", 10, 0, env), 10);
});

await nodeTest("a job's server counts as alive only while it keeps its own file fresh, not by its process id alone", async () => {
  // a live process that is no bridge: what a reused process id looks like
  const other = spawn(process.execPath, ["-e", "setTimeout(()=>{},30000)"], { stdio: "ignore", env: { ...process.env, NODE_OPTIONS: "" } });
  try {
    await until("the process to be up", () => alive(other.pid));
    assert.equal(bridge.ownerAlive({ owner: other.pid }), true, "a job of a server from before the tokens is judged by the id, as it was");
    assert.equal(bridge.ownerAlive({ owner: other.pid, instance: "abc" }), false, "alive, but not the server that ran the job");
    const dir = join(process.env.WORKERS_STATE_DIR, "instances");
    mkdirSync(dir, { recursive: true });
    writeFileSync(join(dir, String(other.pid)), "abc");
    assert.equal(bridge.ownerAlive({ owner: other.pid, instance: "abc" }), true);
    assert.equal(bridge.ownerAlive({ owner: other.pid, instance: "abc" }, Date.now() + 31000), false, "its file went stale: the server hangs or is gone");
    assert.equal(bridge.ownerAlive({ owner: other.pid, instance: "another server's" }), false);
    assert.equal(bridge.ownerAlive({ owner: 0, instance: "abc" }), false);
  } finally {
    other.kill();
  }
});

await nodeTest("the line of parent processes is read, nearest first", async () => {
  const line = await ancestors();
  assert.equal(line[0], process.ppid);
  assert.ok(!line.includes(process.pid) && new Set(line).size === line.length, JSON.stringify(line));
  assert.deepEqual(await ancestors(999999999), []);
});

// ---------- part 2: the server over MCP stdio, against the fake opencode ----------

const fakeDir = join(root, "fake");
const binDir = join(root, "bin");
mkdirSync(fakeDir, { recursive: true });
mkdirSync(binDir, { recursive: true });
const fakeExe = join(binDir, process.platform === "win32" ? "opencode.exe" : "opencode");
// The installed Node may be on another drive or deny hard links. Once we have
// one local executable, link the other fake CLIs to it inside this test root.
function fakeCli(path) {
  const source = path === fakeExe ? process.execPath : fakeExe;
  try {
    linkSync(source, path);
  } catch (e) {
    if (!["EXDEV", "EACCES", "EPERM", "ENOTSUP", "EMLINK", "ENOSYS"].includes(e.code)) throw e;
    copyFileSync(source, path, constants.COPYFILE_EXCL);
  }
}
fakeCli(fakeExe);

const serviceHomes = new Set([join(root, "old-home", ".config", "claude-workers")]);
class Server {
  constructor(name, env = {}) {
    this.next = 1;
    this.waiting = new Map();
    this.notes = []; // notifications from the server
    this.env = {
        ...process.env,
        PATH: binDir + delimiter + process.env.PATH,
        OPENCODE_EXE: fakeExe,
        NODE_OPTIONS: `--import ${pathToFileURL(join(here, "fake-opencode.mjs")).href}`,
        FAKE_DIR: fakeDir,
        FAKE_REAL_NODE: process.execPath,
        FAKE_SERVER: bridgeBin || serverFile,
        WORKERS_STATE_DIR: join(root, name),
        WORKERS_NO_MAIN: "",
        WORKERS_TASKS: "",
        WORKERS_CLAUDE: "0",
        WORKERS_CODEX: "0",
        CODEX_EXE: "",
        WORKERS_OPENCODE_PROBE_MS: "500",
        OPENCODE_SERVICE_FILE: join(root, "no-service.json"),
        WORKERS_OPENCODE_RESUME_WAIT_MS: "200",
        WORKERS_ALLOW_ANY: "1",
        WORKERS_FILE: join(root, "no-workers.json"),
        WORKERS_CLAUDE_FILE: join(root, "no-claude-workers.json"),
        OPENCODE_CONFIG_DIR: join(root, "no-oc-config"), // the user's real OpenCode config stays out of the tests
        ...env,
    };
    const home = this.env.WORKERS_HOME;
    if (home && home.startsWith(root + sep) && resolve(home) === home) serviceHomes.add(home);
    this.child = bridgeBin
      ? /\.(cmd|bat)$/i.test(bridgeBin)
        ? spawn(process.env.ComSpec || "cmd.exe", ["/d", "/c", bridgeBin], { stdio: ["pipe", "pipe", "inherit"], env: this.env })
        : spawn(bridgeBin, [], { stdio: ["pipe", "pipe", "inherit"], env: this.env })
      : spawn(process.execPath, [serverFile], { stdio: ["pipe", "pipe", "inherit"], env: this.env });
    let buf = "";
    this.child.stdout.on("data", (d) => {
      buf += d;
      const lines = buf.split("\n");
      buf = lines.pop();
      for (const l of lines) {
        const m = JSON.parse(l);
        if (m.id !== undefined && this.waiting.has(m.id)) this.waiting.get(m.id)(m);
        else if (m.id === undefined) this.notes.push(m);
      }
    });
  }
  rpc(method, params) {
    const id = this.next++;
    return new Promise((resolve) => {
      this.waiting.set(id, resolve);
      this.child.stdin.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
    });
  }
  async start(client = "test") {
    const init = await this.rpc("initialize", { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: client, version: "0" } });
    this.child.stdin.write(JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" }) + "\n");
    return init.result;
  }
  async call(name, args = {}) {
    const r = (await this.rpc("tools/call", { name, arguments: args })).result;
    return { text: r.content[0].text, isError: !!r.isError };
  }
  async run(args) {
    const r = await this.call("run", args);
    assert.equal(r.isError, false, r.text);
    return /started (job_[a-z0-9]+_\d+(?:-[a-z0-9-]+)?)/.exec(r.text)[1];
  }
  // waits as a client must: result until the job is no longer running
  async result(job) {
    for (;;) {
      const r = await this.call("result", { job, wait_seconds: 20 });
      if (!/ still (running|queued)/.test(r.text)) return r;
    }
  }
  stop() {
    this.child.stdin.end();
  }
}
const fakeSession = (text) => /session:? (ses_fake\d+)/.exec(text)?.[1];
const toolPid = (ses) => JSON.parse(readFileSync(join(fakeDir, "active", ses), "utf8")).pid;
const apiLog = () => (existsSync(join(fakeDir, "api.log")) ? readFileSync(join(fakeDir, "api.log"), "utf8") : "");
const strays = [];

async function stopFakeService(home) {
  const file = join(home, "job-service", "state", "opencode", "service.json");
  if (!existsSync(file)) return;
  const svc = JSON.parse(readFileSync(file, "utf8"));
  assert.match(svc.url, /^http:\/\/127\.0\.0\.1:\d+$/);
  const res = await fetch(svc.url+"/test/stop",{redirect:"error",signal:AbortSignal.timeout(5000),headers:{authorization:`Basic ${Buffer.from("opencode:"+svc.password).toString("base64")}`}});
  assert.ok(res.ok, `Fake service shutdown failed (${res.status})`);
}

const one = new Server("state-one");
await test("initialize and tools/list: five tools, each description under Claude Code's 2048-character cut", async () => {
  const init = await one.start();
  assert.equal(init.serverInfo.name, "claude-workers");
  const tools = (await one.rpc("tools/list", {})).result.tools;
  assert.deepEqual(tools.map((t) => t.name), ["run", "result", "message", "cancel", "list"]);
  assert.deepEqual(tools[2].inputSchema.required, ["job", "text"]);
  for (const t of tools) {
    assert.ok(t.description.length < 2048, `${t.name}: ${t.description.length} characters`);
    console.log(`     ${t.name}: description ${t.description.length} characters`);
  }
  assert.ok(tools[0].inputSchema.properties.tool_idle_seconds);
  assert.match(tools[0].inputSchema.properties.model.description, /fake: \[low,high\] model/);
});

await test("message rejects empty input and unknown jobs", async () => {
  const empty = await one.call("message", { job: "job_unknown_1", text: "   " });
  assert.equal(empty.isError, true);
  assert.match(empty.text, /non-empty/);
  const unknown = await one.call("message", { job: "job_unknown_1", text: "follow up" });
  assert.equal(unknown.isError, true);
  assert.match(unknown.text, /Unknown job/);
});

await nodeTest("message relay retries the reply write without resending, skips late requests and dispatches peers independently", async () => {
  const receipts = new Map();
  const request = { deadline: 15000 };
  let sent = 0;
  let result;
  const send = () => { sent++; return ["written"]; };
  await assert.rejects(bridge.relayMessageOnce(receipts, "one", request, send, () => { throw Error("file busy"); }, 8500, () => 1000), /file busy/);
  await bridge.relayMessageOnce(receipts, "one", request, send, (reply) => { result = reply; }, 8500, () => 3000);
  assert.equal(sent, 1);
  assert.deepEqual(result, ["written"]);
  await bridge.relayMessageOnce(receipts, "late", request, send, (reply) => { result = reply; }, 8500, () => 7000);
  assert.equal(sent, 1);
  assert.match(result[0], /not sent.*deadline/);
  let release;
  const blocked = bridge.relayMessageOnce(receipts, "slow", request, () => new Promise((resolve) => { release = resolve; }), () => {}, 8500, () => 1000);
  await bridge.relayMessageOnce(receipts, "fast", request, send, (reply) => { result = reply; }, 8500, () => 1000);
  assert.deepEqual(result, ["written"]);
  release(["written"]);
  await blocked;
});

await test("OpenCode messages are admitted and tracked from either bridge without launching another run", async () => {
  const dir = join(root, "steer-fake");
  const env = { FAKE_DIR: dir, WORKERS_HOME: join(root, "steer-profile") };
  const owner = new Server("steer-state", env);
  const peer = new Server("steer-state", env);
  try {
    const job = await owner.run({ prompt: "FAKE:steer:4500" });
    await until("the job session", () => {
      const file = join(owner.env.WORKERS_STATE_DIR, `${job}.json`);
      return existsSync(file) && JSON.parse(readFileSync(file, "utf8")).session;
    });
    assert.deepEqual(await owner.call("message", { job, text: "ONE" }), { text: "admitted", isError: false });
    assert.deepEqual(await peer.call("message", { job, text: "TWO" }), { text: "admitted", isError: false });
    assert.match((await peer.call("result", { job, wait_seconds: 0 })).text, /messages: 0 delivered, 2 pending/);
    assert.match((await owner.call("list")).text, /messages: 0 delivered, 2 pending/);
    const result = await peer.result(job);
    assert.equal(result.isError, false, result.text);
    assert.match(result.text, /^ONE\nTWO/);
    assert.match(result.text, /messages: 2 delivered, 0 pending/);
    assert.equal(readFileSync(join(dir, "run.log"), "utf8").trim().split("\n").length, 1);
    const ended = await owner.call("message", { job, text: "too late" });
    assert.equal(ended.isError, true);
    assert.match(ended.text, /only running jobs/);
    const late = await owner.run({ prompt: "FAKE:hang:4000" });
    const session = await until("the next OpenCode session", () => {
      const file = join(owner.env.WORKERS_STATE_DIR, `${late}.json`);
      return existsSync(file) && JSON.parse(readFileSync(file, "utf8")).session;
    });
    assert.equal((await owner.call("message", { job: late, text: "END OF TURN" })).text, "admitted");
    const lateResult = await owner.result(late);
    assert.match(lateResult.text, /0 delivered, 0 pending, 1 withdrawn/);
    const cancelled = await owner.run({ session, prompt: "FAKE:hang:15000" });
    await until("the resumed job to reach its turn", async () => {
      const r = await owner.call("message", { job: cancelled, text: "AFTER CANCEL" });
      return r.text === "admitted";
    });
    writeFileSync(join(dir, "withdraw-unavailable"), "");
    await owner.call("cancel", { job: cancelled });
    assert.match((await owner.result(cancelled)).text, /could not verify removal.*pending messages/i);
    const refused = await owner.result(await owner.run({ session, prompt: "FAKE:steer:10" }));
    assert.equal(refused.isError, true);
    assert.match(refused.text, /Could not clear.*undelivered OpenCode messages/);
    rmSync(join(dir, "withdraw-unavailable"));
    const cleanResume = await owner.result(await owner.run({ session, prompt: "FAKE:steer:10" }));
    assert.match(cleanResume.text, /^no steering/);
  } finally {
    owner.stop();
    peer.stop();
  }
});

await test("Claude keeps input open across results, correlates steering UUIDs, and resumes the session", async () => {
  const exe = join(binDir, process.platform === "win32" ? "claude.exe" : "claude");
  fakeCli(exe);
  const dir = join(root, "claude-steer-fake");
  mkdirSync(dir, { recursive: true });
  const file = join(root, "claude-steer-workers.json");
  writeFileSync(file, JSON.stringify({ default: "cc", workers: { cc: { runs: "claude", model: "sonnet", effort: "low" } } }));
  const env = { FAKE_DIR: dir, WORKERS_HOME: join(root, "claude-steer-profile"), WORKERS_ALLOW_ANY: "", WORKERS_FILE: file, WORKERS_CLAUDE: "1", CLAUDE_EXE: exe, FAKE_CLAUDE_NODE: exe };
  const owner = new Server("claude-steer-state", env);
  const peer = new Server("claude-steer-state", env);
  try {
    const job = await owner.run({ prompt: "FAKE:steer" });
    await until("Claude's tool call", async () => /last tool Bash/.test((await owner.call("result", { job, wait_seconds: 0 })).text));
    assert.deepEqual(await peer.call("message", { job, text: "STEERED" }), { text: "written", isError: false });
    assert.deepEqual(await owner.call("message", { job, text: "CONFIRMED" }), { text: "written", isError: false });
    assert.match((await owner.call("result", { job, wait_seconds: 0 })).text, /messages: 0 delivered, 2 pending/);
    const final = await owner.result(job);
    assert.equal(final.isError, false, final.text);
    assert.match(final.text, /^original turn complete\n\n## Follow-up answer\n\nSTEERED\nCONFIRMED/);
    assert.match(final.text, /messages: 2 delivered, 0 pending/);
    const session = /^session: ([\da-f-]{36})\b/m.exec(final.text)[1];
    const resumed = await owner.result(await owner.run({ session, prompt: "Continue" }));
    assert.match(resumed.text, /^CLAUDE PONG/);
    const records = readFileSync(join(dir, "claude.log"), "utf8").trim().split("\n").map((line) => JSON.parse(line));
    assert.equal(new Set(records.map(({ frame }) => frame.uuid)).size, 4);
    for (const { argv, frame } of records) {
      assert.equal(argv[argv.indexOf("--input-format") + 1], "stream-json");
      assert.equal(frame.type, "user");
      assert.equal(frame.message.role, "user");
      assert.equal(frame.parent_tool_use_id, null);
      assert.equal(frame.priority, "next");
      assert.equal(frame.client_composed, true);
    }
    assert.equal(records[3].argv[records[3].argv.indexOf("--resume") + 1], session);
    for (const [marker, hasReply] of [["FAKE:no-uuids", true], ["FAKE:drop-follow-up", false]]) {
      const job = await owner.run({ prompt: `FAKE:steer ${marker}`, idle_seconds: 5 });
      await until("Claude's tool call", async () => /last tool Bash/.test((await owner.call("result", { job, wait_seconds: 0 })).text));
      assert.equal((await owner.call("message", { job, text: "OLDER CLI FOLLOW-UP" })).text, "written");
      const completed = await owner.result(job);
      assert.equal(completed.isError, false, completed.text);
      assert.equal(completed.text.includes("OLDER CLI FOLLOW-UP"), hasReply);
      assert.match(completed.text, /0 delivered, 0 pending, 1 unconfirmed/);
    }
  } finally {
    owner.stop();
    peer.stop();
  }
});

await test("a job runs, and its reply ends with session and one stats line", async () => {
  const job = await one.run({ prompt: "FAKE:quick" });
  const r = await one.result(job);
  assert.equal(r.isError, false, r.text);
  assert.match(r.text, /^PONG\n\n---\nsession: ses_fake\d+ .* · cost \$0\.0010 · reasoning 5 tok\nstats: 1 tool call · total \d+s · peak idle \d+s · last tool shell(?: · queued \d+s first)?$/);
});

await test("a job whose connection OpenCode's service dropped goes on in the same session", async () => {
  const job = await one.run({ prompt: "FAKE:drop:1" });
  const r = await one.result(job);
  assert.equal(r.isError, false, r.text);
  assert.match(r.text, /^PONG\n\n---\nsession: ses_fake\d+ /);
  assert.match(r.text, /\nnote: OpenCode's service dropped this job's connection once; it went on in the same session each time$/);
});

await test("after two such drops the job is given up, with the error and the session", async () => {
  const job = await one.run({ prompt: "FAKE:drop:5" });
  const r = await one.result(job);
  assert.equal(r.isError, true);
  assert.match(r.text, /^status: failed \(opencode exited 1\)/);
  assert.match(r.text, /\nnote: OpenCode's service dropped this job's connection 2 times/);
  assert.match(r.text, /\nerrors: .*Transport: ECONNRESET/);
});

await test("the plain idle limit ends a silent job with no tool in flight", async () => {
  const job = await one.run({ prompt: "FAKE:hang:60000", idle_seconds: 3, tool_idle_seconds: 30 });
  const t = Date.now();
  const r = await one.result(job);
  assert.ok(Date.now() - t < 12000, "ended by the plain limit, not the tool limit");
  assert.equal(r.isError, true);
  assert.match(r.text, /^status: timeout \(no output for 3s, no tool call in flight\)\nstats: 0 tool calls · total \d+s · peak idle [3-6]s · last tool \(none\)\n/);
  assert.match(r.text, /\nresume: OpenCode reports the session idle/);
});

await test("a tool call in flight keeps a silent job alive past the plain idle limit", async () => {
  const [known, unknown] = [await one.run({ prompt: "FAKE:tool:7000", idle_seconds: 3, tool_idle_seconds: 30 }), await one.run({ prompt: "FAKE:unknown:7000", idle_seconds: 3, tool_idle_seconds: 30 })];
  const progress = await until("the tool to show as in flight", async () => {
    const p = await one.call("result", { job: known, wait_seconds: 0 });
    return /in flight: shell "cargo build/.test(p.text) && p.text;
  });
  assert.match(progress, /\(limit 3600s, idle 3s, 30s with a tool in flight\)/);
  assert.match((await one.call("list")).text, new RegExp(`${known} running · .* · in flight: shell "cargo build --release[^"]{0,60}" for \\d+s · session ses_fake`));
  for (const job of [known, unknown]) {
    const r = await one.result(job);
    assert.equal(r.isError, false, r.text);
    assert.match(r.text, /^built\n/);
    assert.match(r.text, /stats: 1 tool call · total \d+s · peak idle [6-9]s · last tool shell(?: · queued \d+s first)?$/);
  }
});

await test("a build the turn left running in the background keeps the job open, and its session finishes it", async () => {
  const job = await one.run({ prompt: "FAKE:background:7000", idle_seconds: 3, tool_idle_seconds: 30 });
  await until("the background build to show", async () => {
    const p = await one.call("result", { job, wait_seconds: 0 });
    return /in flight: background shell "cargo build/.test(p.text);
  });
  assert.match((await one.call("list")).text, new RegExp(`${job} running · .* · in flight: background shell "cargo build --release[^"]{0,60}" for \\d+s`));
  const r = await one.result(job);
  assert.equal(r.isError, false, r.text);
  assert.match(r.text, /^The build runs in the background; I'll go on when it reports\.\n\nbuilt in the background\n/);
  assert.match(r.text, /stats: 1 tool call · total \d+s · peak idle [6-9]s · last tool shell$/);
});

await test("background work that stays silent past the tool idle limit still ends the job, and the reason names it", async () => {
  const job = await one.run({ prompt: "FAKE:background:60000", idle_seconds: 2, tool_idle_seconds: 5 });
  const t = Date.now();
  const r = await one.result(job);
  assert.ok(Date.now() - t < 20000, "the tool idle limit is the cap");
  assert.equal(r.isError, true);
  assert.match(r.text.split("\n")[0], /^status: timeout \(no output for 5s while background shell "cargo build --release[^"]*" had been running for [5-9]s\)$/);
});

await test("the tool idle limit ends it, names the tool, interrupts the session and so stops the tool's process", async () => {
  const job = await one.run({ prompt: "FAKE:daemon", idle_seconds: 2, tool_idle_seconds: 5 });
  const ses = await until("the session", async () => fakeSession((await one.call("list")).text.split("\n").find((l) => l.startsWith(job)) || ""));
  const pid = await until("the tool's process", () => existsSync(join(fakeDir, "active", ses)) && toolPid(ses));
  strays.push(pid);
  assert.ok(alive(pid));
  const r = await one.result(job);
  assert.equal(r.isError, true);
  const first = r.text.split("\n")[0];
  assert.match(first, /^status: timeout \(no output for 5s while tool shell "cargo build --release --manifest-path [^"]*" was in flight for [5-9]s\)$/);
  assert.equal(/shell "([^"]*)"/.exec(first)[1].length, 80);
  assert.match(r.text, /\nresume: OpenCode reports the session idle \(its run was interrupted\); it can be continued right away\n/);
  assert.match(apiLog(), new RegExp(`session\\.interrupt ${ses}`));
  await until("the tool's process to be gone", () => !alive(pid), 5000);
});

await test("when the interrupt does not take, the reply says the session is still busy and list shows it", async () => {
  const job = await one.run({ prompt: "FAKE:stubborn", idle_seconds: 2, tool_idle_seconds: 4 });
  const r = await one.result(job);
  const ses = fakeSession(r.text);
  const pid = toolPid(ses);
  strays.push(pid);
  assert.match(r.text, /\nresume: the session is STILL BUSY in OpenCode after an interrupt request/);
  // what the report described: the `run` process tree was killed, the tool's process was not among it
  assert.ok(alive(pid), "killing the run process does not reach a process of the service");
  const list = (await one.call("list")).text;
  assert.match(list, new RegExp(`Sessions still busy without a job[^\\n]*\\n${ses} · ${job} timeout \\d+s ago`));
  // a continued job is told that its session was busy
  const next = await one.run({ prompt: "FAKE:hang:60000", session: ses, idle_seconds: 30 });
  await until("the busy note", async () => /NOTE: its session was still busy/.test((await one.call("result", { job: next, wait_seconds: 0 })).text));
  assert.match((await one.call("cancel", { job })).text, new RegExp(`already timeout\\nits session ${ses} is in use by ${next}`));
  await one.call("cancel", { job: next });
  // cancelling the ended job asks again; the fake still refuses, so it is still reported busy
  assert.match((await one.call("cancel", { job })).text, /already timeout\nresume: the session is STILL BUSY/);
  process.kill(pid);
  rmSync(join(fakeDir, "active", ses), { force: true });
});

await test("cancel stops a running job, interrupts its session, and the result is a short summary", async () => {
  const job = await one.run({ prompt: "FAKE:daemon" });
  const ses = await until("the session", async () => fakeSession((await one.call("list")).text.split("\n").find((l) => l.startsWith(job)) || ""));
  const pid = await until("the tool's process", () => existsSync(join(fakeDir, "active", ses)) && toolPid(ses));
  strays.push(pid);
  const c = await one.call("cancel", { job });
  assert.match(c.text, new RegExp(`^${job} stopped \\(process tree \\d+ stop requested\\)\\. Edits it made stay on disk; session ${ses}\\.\\nresume: OpenCode reports the session idle \\(its run was interrupted\\)`));
  await until("the tool's process to be gone", () => !alive(pid), 5000);
  const r = await one.result(job);
  assert.match(r.text, /^status: cancelled \(stopped by `cancel`\)\nstats: 0 tool calls · total \d+s · peak idle \d+s · last tool \(none\)\nsession: /);
  assert.equal((await one.call("cancel", { job: "job_zz_1" })).isError, true);
});
one.stop();

// two servers on one state folder, one place on the machine: what two Claude sessions see of each other
const shared = { WORKERS_MAX_CONCURRENT: "1" };
const a = new Server("state-shared", shared);
const b = new Server("state-shared", shared);
await a.start();
await b.start();

await test("a finished job whose reply was never fetched holds no place", async () => {
  const first = await a.run({ prompt: "FAKE:quick" });
  await until("the first job to end, unfetched", async () => /No job is queued or running/.test((await a.call("list")).text));
  assert.match((await b.call("list")).text, /the machine: 0\/1 places held\n/);
  assert.equal(readdirSync(join(root, "state-shared", "slots")).length, 0, "no slot file is left");
  const second = await b.run({ prompt: "FAKE:quick" });
  assert.match((await b.result(second)).text, /^PONG/);
  assert.match((await a.result(first)).text, /^PONG/, "the unfetched reply is still there");
});

await test("list shows every session's jobs, and any of them can be cancelled from any session", async () => {
  const runs = await a.run({ prompt: "FAKE:daemon" });
  const ses = await until("the session", async () => fakeSession((await b.call("list")).text.split("\n").find((l) => l.startsWith(runs)) || ""));
  const pid = await until("the tool's process", () => existsSync(join(fakeDir, "active", ses)) && toolPid(ses));
  strays.push(pid);
  const waits = await b.run({ prompt: "FAKE:quick" });
  const third = await b.run({ prompt: "FAKE:quick" });
  const list = await until("both queued jobs to be listed", async () => {
    const t = (await a.call("list")).text;
    return /place 2\/2/.test(t) && t;
  });
  const owner = (srv) => `owner pid ${srv.child.pid} alive`;
  assert.match(list, new RegExp(`^${runs} running · fake/model · ${owner(a)} · started \\d\\d:\\d\\d:\\d\\d · running \\d+s · last tool \\(none\\) · last output \\d+s ago`, "m"));
  assert.match(list, new RegExp(`^${waits} queued · fake/model · ${owner(b)} · started \\d\\d:\\d\\d:\\d\\d · queued \\d+s, place 1/2 waiting for the machine$`, "m"));
  assert.match(list, new RegExp(`^${third} queued .* place 2/2 waiting for the machine$`, "m"));
  assert.match(list, new RegExp(`^the machine: 1/1 places held by ${runs}$`, "m"));
  // the waiting job names who is in its way
  assert.match((await b.call("result", { job: waits, wait_seconds: 0 })).text, new RegExp(`waiting: 1 jobs already running on this machine: ${runs} \\(running \\d+s\\)\\. \`cancel\` on one of these ids frees its place`));

  // a queued job of the other server
  const c1 = await a.call("cancel", { job: third });
  assert.equal(c1.isError, false, c1.text);
  assert.match(c1.text, new RegExp(`^${third} cancelled by its own server \\(pid ${b.child.pid}\\)`));
  assert.match((await b.result(third)).text, /cancelled before it started \(asked by another session\)/);

  // a running job of the other server: its own server ends it, session interrupt included
  const c2 = await b.call("cancel", { job: runs });
  assert.match(c2.text, new RegExp(`^${runs} cancelled by its own server \\(pid ${a.child.pid}\\)\\. Edits it made stay on disk; session ${ses}\\.\\nresume: OpenCode reports the session idle`));
  await until("the tool's process to be gone", () => !alive(pid), 5000);
  assert.match((await a.result(runs)).text, /^status: cancelled \(stopped by `cancel` from another session\)/);

  // its place is free: the job that waited now runs
  assert.match((await b.result(waits)).text, /^PONG/);
  assert.match((await a.call("list")).text, /^No job is queued or running\.\n\nPlaces:\nthe machine: 0\/1 places held\n\nSessions still busy without a job: none\.\n\nWorkers: any OpenCode agent or model \(WORKERS_ALLOW_ANY\)\n\nThis server: client "test" 0, protocol 2025-06-18, MCP tasks not offered; one `result` call waits up to 50 s\.$/);
});

await test("list persists a lost job and drops its slot when its server exits", async () => {
  const job = await b.run({ prompt: "FAKE:hang:60000" });
  const file = join(a.env.WORKERS_STATE_DIR, `${job}.json`);
  const state = () => JSON.parse(readFileSync(file, "utf8"));
  const childPid = await until("the running child's birth to be recorded", () => existsSync(file) && state().childBirth && state().childPid);
  try {
    b.child.kill("SIGKILL"); // no shutdown code runs: its slot file and its `run` process stay behind
    await until("the server to be gone", () => !alive(b.child.pid));
    const list = (await a.call("list")).text;
    assert.match(list, new RegExp(`^No job is queued or running\\.\\n\\nLost jobs \\(owner exited\\):\\n${job} lost · fake/model · owner pid ${b.child.pid}`));
    assert.match(list, /^the machine: 0\/1 places held/m);
    assert.equal(state().status, "lost");
    assert.match((await a.result(job)).text, /^status: lost/);
    const c = await a.call("cancel", { job });
    assert.match(c.text, new RegExp(`process tree ${childPid} stop requested|no verified process tree to stop`));
    await until("the orphan to exit", async () => !await birth(childPid));
    assert.match((await a.result(await a.run({ prompt: "FAKE:quick" }))).text, /^PONG/);
  } finally {
    if (await birth(childPid) === state().childBirth) process.kill(childPid);
  }
});
a.stop();

await test("memory admission lets the first job start, holds a second while free memory is low, starts it when memory rises, and honours WORKERS_MIN_FREE_MB=0", async () => {
  const memFile = join(root, "free-mem.txt");
  writeFileSync(memFile, "1434");
  const memSrv = new Server("state-mem", { WORKERS_MAX_CONCURRENT: "3", WORKERS_MIN_FREE_MB: "2048", TEST_FREE_MB: memFile });
  try {
    await memSrv.start();
    const first = await memSrv.run({ prompt: "FAKE:hang:60000" });
    await until("first job to start despite low memory", async () => new RegExp(`^${first} running`, "m").test((await memSrv.call("list")).text));

    const second = await memSrv.run({ prompt: "FAKE:quick" });
    const list = await until("second job to wait for free memory", async () => {
      const t = (await memSrv.call("list")).text;
      return new RegExp(`^${second} queued .* waiting for free memory \\(1\\.4 GB free, needs 2 GB\\)$`, "m").test(t) && t;
    });
    assert.match(list, new RegExp(`^the machine: 1/3 places held by ${first}$`, "m"));

    writeFileSync(memFile, "3072");
    assert.match((await memSrv.result(second)).text, /^PONG/);
    await memSrv.call("cancel", { job: first });
    await memSrv.result(first);
  } finally {
    memSrv.stop();
  }

  const offSrv = new Server("state-mem-off", { WORKERS_MAX_CONCURRENT: "3", WORKERS_MIN_FREE_MB: "0", TEST_FREE_MB: "512" });
  try {
    await offSrv.start();
    const first = await offSrv.run({ prompt: "FAKE:hang:60000" });
    await until("first job running with check disabled", async () => new RegExp(`^${first} running`, "m").test((await offSrv.call("list")).text));
    const second = await offSrv.run({ prompt: "FAKE:quick" });
    assert.match((await offSrv.result(second)).text, /^PONG/);
    await offSrv.call("cancel", { job: first });
    await offSrv.result(first);
  } finally {
    offSrv.stop();
  }
});

const lost = new Server("state-lost", { WORKERS_MAX_CONCURRENT: "1", WORKERS_KEEP_DAYS: "1" });
const lostDir = lost.env.WORKERS_STATE_DIR;
const writeJob = (id, attrs) => {
  const file = join(lostDir, `${id}.json`);
  writeFileSync(file, JSON.stringify({ id, owner: lost.child.pid, started: Date.now(), status: "running", ...attrs }, null, 2));
  return file;
};

await test("lost jobs are excluded from queue positions, pool holders and waits even with a reused owner PID", async () => {
  await lost.start();
  const stale = { owner: process.pid, instance: "old-instance", started: Date.now() - 60000 };
  writeJob("job_orphan_1", { ...stale });
  writeJob("job_orphan_2", { ...stale, status: "queued", waitPool: "all" });
  writeJob("job_queue_1", { status: "queued", waitPool: "all", waiting: "job_orphan_1 (running)" });
  writeJob("job_queue_2", { status: "queued", waitPool: "local-test" });
  for (const slot of ["all.0", "local-test.0"]) {
    writeFileSync(join(lostDir, "slots", slot), JSON.stringify({ pid: process.pid, job: "job_orphan_1" }));
  }
  const wait = (await lost.call("result", { job: "job_queue_1", wait_seconds: 0 })).text;
  assert.match(wait, /waiting for a place on the machine/);
  assert.doesNotMatch(wait, /job_orphan_1/);
  const list = (await lost.call("list")).text;
  assert.match(list, /^job_queue_1 queued .*place 1\/1 waiting for the machine/m);
  assert.match(list, /^job_orphan_1 lost .*/m);
  assert.match(list, /^job_orphan_2 lost .*/m);
  assert.match(list, /^the machine: 0\/1 places held/m);
  assert.match(list, /^local model local-test: 0\/\d+ places held/m);
});

await test("the startup sweep prunes old lost records and Codex temps while preserving live jobs", async () => {
  const old = new Date(Date.now() - 25 * 3600e3);
  const veryOld = new Date(Date.now() - 5 * 24 * 3600e3);
  const token = "bridge-paused";
  const marker = join(lostDir, "instances", String(process.pid));
  writeFileSync(marker, token);
  utimesSync(marker, veryOld, veryOld);
  const paused = writeJob("job_paused_1", { owner: process.pid, instance: token });
  const live = writeJob("job_live_1", { owner: lost.child.pid });
  for (const file of [paused, live]) utimesSync(file, veryOld, veryOld);
  const before = [paused, live].map((f) => [readFileSync(f, "utf8"), statSync(f).mtimeMs]);
  const oldPending = writeJob("job_expired_1", { owner: process.pid, instance: "old-instance" });
  utimesSync(oldPending, old, old);
  const oldLost = writeJob("job_expired_2", { owner: process.pid, instance: "old-instance", status: "lost", finished: old.getTime() });
  const temp = (id, stamp) => {
    const dir = join(lostDir, "codex-tmp", id);
    mkdirSync(dir, { recursive: true });
    writeFileSync(join(dir, "scratch"), "temporary data");
    utimesSync(dir, stamp, stamp);
    return dir;
  };
  const endedTemp = temp("job_expired_2-Abc123", veryOld);
  const orphanTemp = temp("job_orphaned_1-labelled-job-aBC123", veryOld);
  const liveTemp = temp("job_live_1-def456", veryOld);
  const recentTemp = temp("job_recent_1-uvw987", new Date());
  const unrelated = temp("unrelated-old-directory-Abc123", veryOld);
  const sweeper = new Server("state-lost", { WORKERS_KEEP_DAYS: "1" });
  try {
    await until("startup pruning without a tool call", () => ![oldPending, oldLost, endedTemp, orphanTemp].some(p => existsSync(p)));
    assert.ok([liveTemp, recentTemp, unrelated].every(p => existsSync(p)));
  } finally {
    sweeper.stop();
  }
  const list = (await lost.call("list")).text;
  assert.match(list, /^job_paused_1 running/m);
  assert.match(list, /^job_live_1 running/m);
  assert.deepEqual([paused, live].map((f) => [readFileSync(f, "utf8"), statSync(f).mtimeMs]), before);
});

await test("cancel stops a lost job's verified child and leaves reused or unrecorded PIDs untouched", async () => {
  const child = spawn(process.execPath, ["-e", "setTimeout(()=>{},30000)"], { stdio: "ignore", env: { ...process.env, NODE_OPTIONS: "" } });
  try {
    const childBirth = await until("the unrelated process birth", () => birth(child.pid));
    for (const [id, stamp] of [["job_reused_1", "different-birth"], ["job_reused_2", undefined]]) {
      const file = writeJob(id, { owner: process.pid, instance: "old-instance", childPid: child.pid, childBirth: stamp });
      const cancelled = await lost.call("cancel", { job: id });
      assert.match(cancelled.text, /no verified process tree to stop/);
      assert.equal(await birth(child.pid), childBirth);
      assert.equal(JSON.parse(readFileSync(file, "utf8")).status, "lost");
    }
    writeJob("job_child_1", { owner: process.pid, instance: "old-instance", childPid: child.pid, childBirth });
    assert.match((await lost.call("cancel", { job: "job_child_1" })).text, new RegExp(`process tree ${child.pid} stop requested`));
    await until("the verified child to exit", async () => !await birth(child.pid));
  } finally {
    child.kill();
  }
});
lost.stop();

const hidden = new Server("state-hidden", { WORKERS_OPENCODE_MODEL_EXCLUDE: "^lan/" });
await test("a model switched off by WORKERS_OPENCODE_MODEL_EXCLUDE is hidden and refused, by name, with or without an effort, and others still run", async () => {
  await hidden.start();
  const tools = (await hidden.rpc("tools/list", {})).result.tools;
  assert.doesNotMatch(tools[0].inputSchema.properties.model.description, /lan/, "not offered in the description");
  for (const model of ["lan/local", "LAN/Local", "lan/local#high"]) {
    const r = await hidden.call("run", { prompt: "FAKE:quick", model });
    assert.equal(r.isError, true, model);
    assert.match(r.text, /model "lan\/local" is switched off on this machine \(WORKERS_OPENCODE_MODEL_EXCLUDE\)\. Use one of: /i, `${model}: ${r.text}`);
  }
  assert.match((await hidden.result(await hidden.run({ prompt: "FAKE:quick" }))).text, /^PONG/, "the default model still runs");
  assert.match((await hidden.result(await hidden.run({ prompt: "FAKE:quick", model: "fake/model" }))).text, /^PONG/);
});
hidden.stop();
const hiddenAgent = new Server("state-hidden-agent", { WORKERS_OPENCODE_MODEL_EXCLUDE: "^fake/model$" });
await test("an agent whose own model is switched off is refused too", async () => {
  await hiddenAgent.start();
  const r = await hiddenAgent.call("run", { prompt: "FAKE:quick" });
  assert.equal(r.isError, true);
  assert.match(r.text, /model "fake\/model" is switched off/);
});
hiddenAgent.stop();

const blockFile = join(root, "blocked-models.json");
const live = new Server("state-blocklist", { WORKERS_OPENCODE_BLOCKLIST: blockFile });
await test("the blocklist file switches a model off and on while the server runs, no restart", async () => {
  await live.start();
  const ask = () => live.run({ prompt: "FAKE:quick", model: "fake/model" });
  const put = async (x) => {
    writeFileSync(blockFile, x);
    await sleep(30);
  };
  // no file: nothing is blocked
  assert.match((await live.result(await live.run({ prompt: "FAKE:quick", model: "fake/model" }))).text, /^PONG/);
  // block it: refused at once, with the reason, by name, another case and an effort; an agent default is refused too
  await put(JSON.stringify({ blocked: ["Fake/Model"] }));
  for (const model of ["fake/model", "FAKE/MODEL", "fake/model#high"]) {
    const r = await live.call("run", { prompt: "FAKE:quick", model });
    assert.equal(r.isError, true, model);
    assert.match(r.text, /model "fake\/model" is switched off on this machine \(the blocklist\)/i, `${model}: ${r.text}`);
  }
  const byDefault = await live.call("run", { prompt: "FAKE:quick" });
  assert.equal(byDefault.isError, true, "the default model is fake/model here: refused too");
  // a broken file blocks nothing, a file without the entry blocks nothing
  await put("{ not json");
  assert.match((await live.result(await ask())).text, /^PONG/, "broken file");
  await put(JSON.stringify({ blocked: ["other/thing"] }));
  assert.match((await live.result(await ask())).text, /^PONG/, "other entry");
  // block again, then clear the list
  await put(JSON.stringify({ blocked: ["fake/model"] }));
  assert.equal((await live.call("run", { prompt: "FAKE:quick", model: "fake/model" })).isError, true);
  await put(JSON.stringify({ blocked: [] }));
  assert.match((await live.result(await ask())).text, /^PONG/, "cleared");
});
live.stop();

// ---- the worker list: the only things a caller can run ----

const workersFile = join(root, "workers.json");
writeFileSync(
  workersFile,
  JSON.stringify({
    default: "flash",
    workers: {
      flash: { runs: "opencode", agent: "deepseek-flash", description: "Cheap worker." },
      ro: { runs: "opencode", agent: "deepseek-flash", readOnly: true },
      ghost: { runs: "opencode", agent: "no-such-agent" },
      off: { runs: "opencode", agent: "deepseek-flash", disabled: true },
      cc: { runs: "claude", model: "sonnet" },
    },
  }),
);
const listed = new Server("state-workers", { WORKERS_ALLOW_ANY: "", WORKERS_FILE: workersFile, WORKERS_PROGRESS_MS: "300", WORKERS_WAIT_SECONDS: "1500" });
const started = (text) => /started (job_[a-z0-9]+_\d+(?:-[a-z0-9-]+)?)/.exec(text)[1];
await test("with a worker list the tool offers the workers and nothing else", async () => {
  await listed.start("claude-code");
  const { tools } = (await listed.rpc("tools/list", {})).result;
  const props = tools[0].inputSchema.properties;
  assert.deepEqual(props.worker.enum, ["flash", "ro", "ghost", "cc"]);
  assert.equal("model" in props || "agent" in props, false, "no model or agent to choose");
  assert.match(props.worker.description, /^flash \(OpenCode agent deepseek-flash on fake\/model, not the Claude plan, efforts low,high, the default\): Cheap worker\.$/m);
  assert.match(props.worker.description, /^cc \(Claude Code sonnet, uses the Claude plan, context 1M\)$/m);
  assert.doesNotMatch(JSON.stringify(tools), /Models \(provider\/id/, "no model catalog");
  for (const t of tools) assert.ok(t.description.length < 2048, `${t.name}: ${t.description.length}`);
  assert.match(tools[1].description, /up to 1500 s/, "WORKERS_WAIT_SECONDS sets the wait");
});
await test("a call runs the default worker, a named one, or is refused: no other agent or model gets through", async () => {
  const first = await listed.call("run", { prompt: "FAKE:quick" });
  assert.match(first.text, /^started job_\w+ on worker flash \(fake\/model\)/);
  assert.match((await listed.result(started(first.text))).text, /^PONG/);
  const old = await listed.call("run", { prompt: "FAKE:quick", agent: "flash" });
  assert.match(old.text, /on worker flash/, "an older call may name a worker with agent");
  await listed.result(started(old.text));
  const refused = async (args, re) => {
    const r = await listed.call("run", { prompt: "FAKE:quick", ...args });
    assert.equal(r.isError, true, JSON.stringify(args));
    assert.match(r.text, re, JSON.stringify(args));
  };
  await refused({ model: "fake/model" }, /^model "fake\/model" is not a worker\..* Workers: flash, ro, ghost, cc$/);
  await refused({ agent: "deepseek-flash" }, /^agent "deepseek-flash" is not a worker\./);
  await refused({ model: "claude-code/opus" }, /is not a worker/);
  await refused({ worker: "nope" }, /^unknown worker "nope"\. Workers: flash, ro, ghost, cc$/);
  await refused({ worker: "off" }, /^unknown worker "off"/);
  await refused({ worker: "flash", model: "fake/model" }, /`model` is not accepted/);
  await refused({ worker: "ro", allow_edits: true }, /^worker "ro" is read-only/);
  await refused({ worker: "ghost" }, /^worker "ghost": unknown agent "no-such-agent"/);
  await refused({ worker: "flash", effort: "max" }, /^worker "flash": fake\/model has effort levels low, high/);
  await refused({ worker: "flash", session: "0f8fad5b-d9cb-469f-a165-70867728950e" }, /is a Claude Code session and worker "flash" runs OpenCode/);
});
await test("a continued session goes back to the worker that started it", async () => {
  const r = await listed.result(await listed.run({ prompt: "FAKE:quick", worker: "ro" }));
  const again = await listed.call("run", { prompt: "FAKE:quick", session: fakeSession(r.text) });
  assert.match(again.text, /on worker ro /, again.text);
  await listed.result(started(again.text));
});
await test("a wait the client gave up on answers nothing and keeps the reply for the next call", async () => {
  const job = await listed.run({ prompt: "FAKE:hang:1500" });
  const other = await listed.run({ prompt: "FAKE:hang:1500" });
  const id = listed.next++;
  let answered = false;
  listed.waiting.set(id, () => (answered = true));
  listed.child.stdin.write(JSON.stringify({ jsonrpc: "2.0", id, method: "tools/call", params: { name: "result", arguments: { jobs: [job, other] }, _meta: { progressToken: "p1" } } }) + "\n");
  await until("a progress message", () => listed.notes.some((n) => n.method === "notifications/progress" && n.params.progressToken === "p1" && n.params.message.includes(job)));
  listed.child.stdin.write(JSON.stringify({ jsonrpc: "2.0", method: "notifications/cancelled", params: { requestId: id } }) + "\n");
  await sleep(3500);
  assert.equal(answered, false, "no answer to a cancelled call");
  const r = await listed.call("result", { jobs: [job, other] });
  assert.match(r.text, new RegExp(`## ${job} · done\\nwoke up`), r.text);
  assert.match(r.text, /All done\.$/);
  const second = (await listed.call("result", { jobs: [job, other] })).text;
  assert.ok(second.includes(`${job}: done, reply already returned (result { job: "${job}" } returns it again)`), second);
});
await test("list names the workers and how long a wait may be", async () => {
  const list = (await listed.call("list")).text;
  assert.match(list, /^Workers:\nflash \(OpenCode agent deepseek-flash/m);
  assert.match(list, /This server: client "claude-code" 0, protocol 2025-06-18, MCP tasks not offered; one `result` call waits up to 1500 s\.$/);
});
await test("list names this session's ended jobs whose reply nobody collected", async () => {
  const started = (await listed.call("run", { prompt: "FAKE:quick" })).text;
  assert.match(started, /Nothing wakes you when a job ends: do not end your turn before you have its reply\. To steer it meanwhile: message \{ job: "job_[a-z0-9_-]+", text \}\.$/);
  const job = /job_[a-z0-9]+_\d+(?:-[a-z0-9-]+)?/.exec(started)[0];
  let list = "";
  await until("the ended job is listed as not collected", async () => {
    list = (await listed.call("list")).text;
    return list.includes("Ended, reply NOT collected yet (yours):");
  });
  assert.ok(list.includes(`${job} done: call result { job: "${job}" } for its reply`), list);
  await listed.call("result", { job });
  assert.ok(!(await listed.call("list")).text.includes("NOT collected"));
});
listed.stop();

// ---- Antigravity stream-json ----

const agyExe = join(binDir, process.platform === "win32" ? "agy.exe" : "agy");
fakeCli(agyExe);

async function withAgy(name, env, run) {
  const dir = join(root, "agy-" + name);
  mkdirSync(dir);
  const file = join(dir, "workers.json");
  writeFileSync(file, JSON.stringify({ default: "agy", workers: {
    agy: { runs: "antigravity", model: "gemini-4-hydrogen-high", effort: "high", agent: "reviewer", instructions: "Report findings first." },
    agyro: { runs: "antigravity", readOnly: true, network: true },
    agy3p: { runs: "antigravity", model: "claude-sonnet-5-5" },
    cc: { runs: "claude" }, cx: { runs: "codex" }, flash: { runs: "opencode", agent: "deepseek-flash" },
  } }));
  const srv = new Server("agy-state-" + name, {
    NODE_OPTIONS: "--import " + pathToFileURL(join(here, "fake-agy.mjs")).href,
    FAKE_DIR: dir, WORKERS_FILE: file, WORKERS_ALLOW_ANY: "", WORKERS_HOME: dir,
    AGY_EXE: agyExe, FAKE_AGY_NODE: agyExe, FAKE_KEEP: "kept",
    CLAUDE_CODE_TEST_SECRET: "fake", ANTHROPIC_API_KEY: "fake", WORKERS_PROVIDER_TEST: "fake",
    OPENCODE_SERVER_PASSWORD: "fake", OPENCODE_PASSWORD: "fake", ...env,
  });
  const calls = () => readFileSync(join(dir, "agy.log"), "utf8").trim().split("\n").map(JSON.parse);
  try {
    await srv.start();
    await run(srv, calls);
  } finally {
    const exited = srv.child.exitCode === null && srv.child.signalCode === null
      ? new Promise(resolve => srv.child.once("exit", resolve)) : null;
    srv.stop();
    await exited;
    await stopFakeService(srv.env.WORKERS_HOME);
  }
}

await nodeTest("Antigravity read-only rules match whole inspection commands and explicitly deny writes", () => {
  const settings = bridge.agyReadOnlySettings(false);
  for (const cmd of ["git log --oneline -5", "git grep -n foo", "rg foo", "Get-Content x", "GIT branch --show-current", "cargo metadata", "node --test", "npm test"])
    assert.equal(commandPermission(settings, cmd), "allow", cmd);
  for (const cmd of ["echo hi > a", "Remove-Item a", "git commit -m x", "git diff --output=x", "cargo build",
    "git branch topic", "git branch --show-current --list", "rg --pre=cmd foo", "cargo test --target-dir x",
    "git grep -Ocalc foo", "git grep -nO calc foo", "git grep --open-files-in-pager=calc foo", "git grep --open calc foo"])
    assert.equal(commandPermission(settings, cmd), "deny", cmd);
  for (const cmd of ["unlisted-tool", "rg foo; rm a", "git status\nrm a", "rg $(whoami)", "rg foo | cat"])
    assert.equal(commandPermission(settings, cmd), "ask", cmd);
});

await test("Antigravity chooses CLI flags, reports usage and edits, cleans display text, and scrubs the environment", () => withAgy("settings", {}, async (srv, calls) => {
  const job = await srv.run({ prompt: "FAKE:write FAKE:noise", worker: "agy", allow_edits: true, files: ["README.md"] });
  const final = await srv.result(job);
  assert.equal(final.isError, false, final.text);
  assert.match(final.text, /^PONG\n/);
  assert.match(final.text, /110 tok · reasoning 5 tok/);
  assert.doesNotMatch(final.text, /InitializeDefaultDrives/);
  const state = JSON.parse(readFileSync(join(srv.env.WORKERS_STATE_DIR, job + ".json"), "utf8"));
  assert.deepEqual(state.files, ["test.txt"]);
  assert.equal(state.lastTool, 'run_command "git status --short"');
  assert.match(readFileSync(state.log, "utf8"), /InitializeDefaultDrives/);
  const ro = await srv.run({ prompt: "FAKE:write", worker: "agyro" });
  assert.match((await srv.result(ro)).text, /^PONG/);
  const [usage, edit, editFrame, read, readFrame] = calls();
  assert.deepEqual(usage.args, ["usage", "--json"]);
  assert.deepEqual(edit.args, ["--input-format", "stream-json", "--output-format", "stream-json", "--mode", "auto",
    "--model", "gemini-4-hydrogen-high", "--effort", "high", "--agent", "reviewer", "--print="]);
  assert.match(editFrame.frame.message.content, /^SANDBOX:.*Never move or redirect build folders\.\n\nReport findings first\.[\s\S]*Files to read first:\n.*README.md$/);
  if (!bridgeBin) assert.deepEqual(JSON.parse(read.args[read.args.indexOf("--settings") + 1]), bridge.agyReadOnlySettings(true));
  else assert.equal(JSON.parse(read.args[read.args.indexOf("--settings") + 1]).toolPermission, "request-review");
  assert.ok(!read.args.includes("--mode"));
  assert.match(readFrame.frame.message.content, /^READ-ONLY TASK/);
  const readState = JSON.parse(readFileSync(join(srv.env.WORKERS_STATE_DIR, ro + ".json"), "utf8"));
  assert.deepEqual(readState.files, []);
  assert.match(readFileSync(readState.log, "utf8"), /"state":"ERROR".*"tool_name":"write_file"/);
  for (const call of [usage, edit, read]) assert.deepEqual(call.env, ["FAKE_KEEP"]);
  const stored = JSON.parse(readFileSync(join(srv.env.WORKERS_STATE_DIR, "quota.json"), "utf8"));
  assert.equal(stored["antigravity/gemini"].windows[0].remaining, 0.836);
  assert.match((await srv.call("list")).text, /Antigravity Gemini weekly limit 83\.6% left, resets/);
  const listed = await srv.rpc("tools/list");
  assert.match(JSON.stringify(listed.result), /weekly limit 83\.6% left/);
}));

await test("Antigravity continues a read-only turn after soft denial up to three times", () => withAgy("deny", {}, async (srv, calls) => {
  const first = await srv.result(await srv.run({ prompt: "FAKE:soft-deny", worker: "agy" }));
  assert.equal(first.isError, false, first.text);
  assert.match(first.text, /^Continued after refusal/);
  const final = await srv.result(await srv.run({ prompt: "FAKE:repeat-deny", worker: "agy" }));
  // The Rust bridge fails a job whose refusals never led to a successful continuation; Node reported it as done.
  assert.equal(final.isError, Boolean(bridgeBin), final.text);
  assert.match(final.text, /stopped on refused commands/);
  const resumes = calls().filter(row => /^The bridge refused "?Bash"?:/.test(row.frame?.message.content ?? ""));
  assert.equal(resumes.length, 4);
  assert.equal(new Set(resumes.map(row => row.session)).size, 2);
}));

await test("Antigravity queues steering and resumes the conversation UUID, rejecting another runner", () => withAgy("steer", {}, async (srv, calls) => {
  const job = await srv.run({ prompt: "FAKE:steer FAKE:answer first", worker: "agy" });
  await until("Antigravity tool call", async () => /run_command/.test((await srv.call("result", { job, wait_seconds: 0 })).text));
  assert.match((await srv.call("message", { job, text: "FAKE:answer second" })).text, /queued; runs after the current turn/);
  assert.match((await srv.call("message", { job, text: "FAKE:answer third" })).text, /queued; runs after the current turn/);
  const final = await srv.result(job);
  assert.match(final.text, /^first\n\n## Follow-up answer\n\nsecond\n\n## Follow-up answer\n\nthird/);
  assert.match(final.text, /330 tok/);
  const session = /session: ([\da-f-]{36})/.exec(final.text)[1];
  const retired = await srv.result(await srv.run({ prompt: "FAKE:answer resumed", session }));
  assert.match(retired.text, /^resumed/);
  assert.match(retired.text, new RegExp(session));
  assert.ok(calls().some(row => row.args?.includes("--conversation") && row.args.includes(session)));
  for (const worker of ["cc", "cx", "flash"]) {
    const refused = await srv.call("run", { prompt: "continue", worker, session });
    assert.equal(refused.isError, true, refused.text);
    assert.match(refused.text, /Antigravity session/);
  }
}));

await test("Antigravity maps reported errors, nonzero exit, authentication, and auto fallback", async () => {
  await withAgy("errors", {}, async srv => {
    for (const [prompt, message] of [["FAKE:error", /unknown model in fake/], ["FAKE:exit", /fake Antigravity CLI error/]]) {
      const result = await srv.result(await srv.run({ prompt }));
      assert.equal(result.isError, true, result.text);
      assert.match(result.text, message);
    }
    for (const [args, message] of [
      [{ worker: "agy", effort: "ultra" }, /Antigravity effort levels/],
      [{ worker: "agy", session: "ses_fake1" }, /OpenCode session/],
      [{ worker: "agyro", allow_edits: true }, /read-only/],
    ]) {
      const result = await srv.call("run", { prompt: "bad", ...args });
      assert.equal(result.isError, true, result.text);
      assert.match(result.text, message);
    }
  });
  await withAgy("auth", { FAKE_AGY_AUTH: "1" }, async srv => {
    const result = await srv.result(await srv.run({ prompt: "sign in" }));
    assert.match(result.text, /run agy once in a terminal to sign in/);
  });
  for (const source of ["stderr", "init"]) await withAgy("auto-" + source, { FAKE_AGY_AUTO: source }, async srv => {
    const result = await srv.result(await srv.run({ prompt: "edit", allow_edits: true }));
    assert.equal(result.isError, true, result.text);
    assert.match(result.text, /Antigravity's auto mode is unavailable on this machine/);
  });
  await withAgy("missing", { AGY_EXE: join(root, "missing-agy") }, async srv => {
    const result = await srv.call("run", { prompt: "missing" });
    assert.match(result.text, /the Antigravity CLI \(agy\) was not found; set AGY_EXE/);
  });
});

await test("Antigravity caches its weekly quota across jobs and refuses below the 5% reserve", () =>
  withAgy("quota", { FAKE_AGY_REMAINING: "0.04" }, async (srv, calls) => {
    for (let n = 0; n < 2; n++) {
      const result = await srv.result(await srv.run({ prompt: "quota" }));
      assert.equal(result.isError, true, result.text);
      assert.match(result.text, /Antigravity Gemini weekly limit 4% left, resets .*below the 5% reserve.*another plan/);
    }
    const peer = new Server("agy-quota-peer", srv.env);
    await peer.start();
    try {
      const result = await peer.result(await peer.run({ prompt: "cached in another bridge" }));
      assert.match(result.text, /Antigravity Gemini weekly limit 4% left/);
      assert.deepEqual(calls().map(row => row.args), [["usage", "--json"]]);
    } finally { peer.stop(); }
  }));

await test("Antigravity applies the reserve and labels to each model group independently", async () => {
  for (const geminiLow of [false, true]) {
    await withAgy(`group-quota-${geminiLow}`, {
      FAKE_AGY_REMAINING: geminiLow ? "0.04" : "0.836",
      FAKE_AGY_3P_REMAINING: geminiLow ? "0.81" : "0.03",
    }, async srv => {
      const file = join(srv.env.WORKERS_STATE_DIR, "quota.json");
      writeFileSync(file, JSON.stringify({ antigravity: { readAt: Date.now(), windows: [
        { name: "weekly", remaining: 0, resetsAt: 4e9, rejected: true, resetLabel: "Dec 20" },
      ] } }));
      assert.doesNotMatch((await srv.call("list")).text, /Antigravity .*limit .*% left/);
      const healthy = geminiLow ? "agy3p" : "agy";
      const low = geminiLow ? "agy" : "agy3p";
      const result = await srv.result(await srv.run({ worker: healthy, prompt: "healthy group" }));
      assert.equal(result.isError, false, result.text);
      assert.match(result.text, /^PONG/);
      const defaultModel = await srv.result(await srv.run({ worker: "agyro", prompt: "default model" }));
      assert.equal(defaultModel.isError, geminiLow, defaultModel.text);
      const refused = await srv.result(await srv.run({ worker: low, prompt: "low group" }));
      assert.equal(refused.isError, true, refused.text);
      assert.match(refused.text, new RegExp(`below the 5% reserve.*another plan: ${healthy}\\b`));

      const stored = JSON.parse(readFileSync(file, "utf8"));
      const gemini = stored["antigravity/gemini"];
      const thirdParty = stored["antigravity/3p"];
      assert.equal(gemini.readAt, thirdParty.readAt);
      assert.deepEqual(gemini.windows.map(w => w.name), ["weekly", "5-hour"]);
      assert.deepEqual(thirdParty.windows.map(w => w.name), ["weekly", "5-hour"]);
      assert.match(thirdParty.windows[1].resetLabel, /^\d{2}:\d{2}$/);
      const listed = (await srv.call("list")).text;
      assert.match(listed, /^agy \(.*Antigravity Gemini weekly limit .*% left, resets [A-Z][a-z]{2} \d{1,2}/m);
      assert.match(listed, /^agyro \(.*Antigravity Gemini weekly limit/m);
      assert.match(listed, /^agy3p \(.*Antigravity Claude and GPT 5-hour limit .*% left, resets \d{2}:\d{2}/m);
    });
  }
});

await nodeTest("Antigravity derives quota keys from bucket prefixes and falls back to group slugs", () => {
  const bucket = { remaining_fraction: 0.5, reset_time: "2099-12-20T22:14:19Z" };
  const groups = [
    { name: "Other Models", buckets: [{ ...bucket, id: "some-group-daily", window: "daily" }] },
    { name: "  Claude and GPT models  ", buckets: [{ ...bucket, window: "hourly" }] },
  ];
  const readings = antigravityQuota({ command: { data: { groups } } });
  assert.deepEqual(readings.map(({ plan, windows }) => [plan, windows[0].name]), [
    ["antigravity/some-group", "daily"], ["antigravity/claude-and-gpt-models", "hourly"],
  ]);
  const stored = Object.fromEntries(readings.map(({ plan, ...reading }) => [plan, { ...reading, readAt: Date.now() }]));
  assert.equal(tightestQuota(stored, "antigravity", "claude-sonnet-5-5").groupName, "Claude and GPT");
  assert.equal(tightestQuota(stored, "antigravity", "gemini-4-neon"), null);
});

await test("Antigravity refuses a worker's conflicting effort before launching agy", () => withAgy("conflicting-effort", {}, async srv => {
  const file = srv.env.WORKERS_FILE;
  const config = JSON.parse(readFileSync(file, "utf8"));
  config.workers.agy.effort = "low";
  writeFileSync(file, JSON.stringify(config));
  for (const args of [{}, { effort: "medium" }]) {
    const refused = await srv.call("run", { worker: "agy", prompt: "conflict", ...args });
    assert.equal(refused.isError, true, refused.text);
    assert.match(refused.text, /gemini-4-hydrogen-high.*conflicts.*bare model family "gemini-4-hydrogen"/);
  }
  assert.equal(existsSync(join(srv.env.FAKE_DIR, "agy.log")), false);
}));

await test("a job records the effort it started with in its saved state", () => withAgy("job-effort", { WORKERS_ALLOW_ANY: "1" }, async (srv) => {
  const id = await srv.run({ prompt: "effort", model: "antigravity/gemini-4-hydrogen", effort: "medium" });
  assert.match((await srv.result(id)).text, /^PONG/);
  const saved = JSON.parse(readFileSync(join(srv.env.WORKERS_STATE_DIR, `${id}.json`), "utf8"));
  assert.equal(saved.effort, "medium");
  if (!bridgeBin) assert.match(bridge.listLine({ ...saved, status: "running", running: saved.started }, []), new RegExp(`^${id} running · antigravity/gemini-4-hydrogen medium · `));
}));

await test("Antigravity accepts a direct model reference in allow-any mode", () => withAgy("model-ref", { WORKERS_ALLOW_ANY: "1" }, async (srv, calls) => {
  const bad = await srv.call("run", { prompt: "bad", model: "antigravity/bad/model" });
  assert.match(bad.text, /is not an Antigravity model name/);
  const result = await srv.result(await srv.run({ prompt: "model", model: "antigravity/gemini-4-hydrogen-high" }));
  assert.match(result.text, /^PONG/);
  assert.ok(calls().some(row => row.args?.includes("gemini-4-hydrogen-high") && !row.args.includes("--effort")));
  const refused = await srv.call("run", { prompt: "conflict", model: "antigravity/gemini-4-hydrogen-high", effort: "low" });
  assert.equal(refused.isError, true, refused.text);
  assert.match(refused.text, /bare model family "gemini-4-hydrogen"/);
  for (const [model, effort] of [["gemini-4-neon", "low"], ["claude-sonnet-5-5", "medium"]]) {
    const bare = await srv.result(await srv.run({ prompt: "bare model", model: `antigravity/${model}`, effort }));
    assert.match(bare.text, /^PONG/);
    assert.ok(calls().some(({ args }) => args && args[args.indexOf("--model") + 1] === model &&
      args[args.indexOf("--effort") + 1] === effort));
  }
  const description = (await srv.rpc("tools/list")).result.tools.find(tool => tool.name === "run").description;
  assert.match(description, /^agy \(.*Antigravity Gemini weekly limit/m);
  assert.match(description, /^agy3p \(.*Antigravity Claude and GPT 5-hour limit/m);
}));

// ---- a worker that runs the Codex CLI, against the fake codex ----

await test("plan readings from concurrent Codex and Claude jobs are private and shared with other bridge instances", async () => {
  const claude = join(binDir, process.platform === "win32" ? "claude.exe" : "claude");
  if (!existsSync(claude)) {
    fakeCli(claude);
  }
  const quotaBin = join(root, "quota-bin");
  mkdirSync(quotaBin);
  const codex = join(quotaBin, process.platform === "win32" ? "codex.exe" : "codex");
  fakeCli(codex);
  await withAgy("shared-quota", {
    WORKERS_CLAUDE: "1", CLAUDE_EXE: claude, FAKE_CLAUDE_NODE: claude,
    WORKERS_CODEX: "1", CODEX_EXE: codex,
    NODE_OPTIONS: "--import " + pathToFileURL(join(here, "fake-opencode.mjs")).href +
      " --import " + pathToFileURL(join(here, "fake-agy.mjs")).href,
  }, async srv => {
    const peer = new Server("quota-peer", srv.env);
    await peer.start();
    try {
      const unknown = await srv.call("list");
      assert.doesNotMatch(unknown.text, /% left, resets/);
      const jobs = await Promise.all([
        srv.run({ worker: "cx", prompt: "FAKE:codex-quota:97" }),
        peer.run({ worker: "cc", prompt: "FAKE:claude-quota" }),
      ]);
      const results = await Promise.all([srv.result(jobs[0]), peer.result(jobs[1])]);
      for (const [index, result] of results.entries()) {
        assert.equal(result.isError, false, result.text);
        const state = JSON.parse(readFileSync(join(srv.env.WORKERS_STATE_DIR, jobs[index] + ".json"), "utf8"));
        assert.doesNotMatch(readFileSync(state.log, "utf8"), /fake-account-id|private@example/);
      }
      const file = join(srv.env.WORKERS_STATE_DIR, "quota.json");
      const raw = readFileSync(file, "utf8");
      assert.doesNotMatch(raw, /fake-account-id|private@example/);
      const stored = JSON.parse(raw);
      assert.deepEqual(Object.keys(stored).sort(), ["claude", "codex/pro"]);
      assert.deepEqual(stored["codex/pro"].windows.map(w => [w.name, w.remaining]), [["weekly", 0.54], ["5-hour", 0.03]]);
      assert.equal(stored.claude.windows.length, 3);
      assert.ok(stored.claude.readAt <= Date.now() && stored.claude.readAt > Date.now() - 60000);
      const listed = await peer.call("list");
      assert.match(listed.text, /Codex 5-hour limit 3% left, resets/);
      assert.match(listed.text, /Claude weekly with overage limit 3% left, resets/);
      assert.match(JSON.stringify((await peer.rpc("tools/list")).result), /Codex 5-hour limit 3% left, resets/);
      for (const worker of ["cx", "cc"]) {
        const refused = await peer.call("run", { worker, prompt: "blocked" });
        assert.equal(refused.isError, true, refused.text);
        assert.match(refused.text, /3% left, resets .*below the 5% reserve.*Try a worker on another plan: agy/);
      }

      // Expire the tight Codex window and all Claude windows. The healthy Codex weekly
      // window still displays, and a missing Claude event leaves its quota unknown.
      stored["codex/pro"].windows[1].resetsAt = 1;
      for (const w of stored.claude.windows) w.resetsAt = 1;
      writeFileSync(file, JSON.stringify(stored));
      const after = await peer.call("list");
      assert.match(after.text, /Codex weekly limit 54% left, resets/);
      assert.doesNotMatch(after.text, /^cc .*limit .*% left/m);
      assert.match((await peer.result(await peer.run({ worker: "cx", prompt: "FAKE:codex-quota:95" }))).text, /^CODEX PONG/);
      assert.match((await peer.result(await peer.run({ worker: "cx", prompt: "exactly at reserve" }))).text, /^CODEX PONG/);
      assert.match((await peer.result(await peer.run({ worker: "cc", prompt: "FAKE:claude-quota rejected top-level" }))).text, /^CLAUDE PONG/);
      const rejected = await peer.call("run", { worker: "cc", prompt: "rejection" });
      assert.equal(rejected.isError, true, rejected.text);
      assert.match(rejected.text, /Claude weekly with overage limit 0% left.*plan limit reached/);

      const workerFile = srv.env.WORKERS_FILE;
      writeFileSync(workerFile, JSON.stringify({ ...JSON.parse(readFileSync(workerFile, "utf8")), quotaReserve: 0 }));
      const bypassed = await peer.result(await peer.run({ worker: "cc", prompt: "reserve disabled" }));
      assert.equal(bypassed.isError, false, bypassed.text);
      assert.match((await peer.call("list")).text, /Claude weekly with overage limit 0% left/);
    } finally {
      peer.stop();
    }
  });
});

await test("Antigravity ignores expired usage and honors a disabled or custom reserve", async () => {
  await withAgy("expired-usage", { FAKE_AGY_REMAINING: "0", FAKE_AGY_RESET: "2000-01-01T00:00:00Z" }, async srv => {
    assert.match((await srv.result(await srv.run({ prompt: "expired" }))).text, /^PONG/);
    assert.doesNotMatch((await srv.call("list")).text, /Antigravity .*limit .*% left/);
  });
  await withAgy("reserve", { FAKE_AGY_REMAINING: "0.12" }, async (srv, calls) => {
    const file = srv.env.WORKERS_FILE;
    const workerConfig = JSON.parse(readFileSync(file, "utf8"));
    writeFileSync(file, JSON.stringify({ ...workerConfig, quotaReserve: 20 }));
    const blocked = await srv.result(await srv.run({ prompt: "custom reserve" }));
    assert.match(blocked.text, /12% left, resets .*below the 20% reserve/);
    writeFileSync(file, JSON.stringify({ ...workerConfig, quotaReserve: 0 }));
    assert.match((await srv.result(await srv.run({ prompt: "no reserve" }))).text, /^PONG/);
    assert.equal(calls().filter(r => r.args?.[0] === "usage").length, 1);
  });
});

await nodeTest("Codex's events are read: the wrapped command, the last message as the reply, a notice is no error", () => {
  assert.equal(bridge.codexCommand('"C:\\\\Users\\\\me\\\\pwsh.exe" -Command \'git status\''), "git status");
  assert.equal(bridge.codexCommand('"C:\\\\Program Files\\\\PowerShell\\\\7\\\\pwsh.exe" -NoProfile -Command "git status"'), "git status");
  assert.equal(bridge.codexCommand('bash -lc "npm test"'), "npm test");
  assert.equal(bridge.codexCommand('bash -lc "ls -la"'), "ls -la");
  assert.equal(bridge.codexCommand("cargo build"), "cargo build");
  assert.equal(bridge.codexCommand("pwsh -Command 'a' ; 'b'"), "'a' ; 'b'");
  assert.equal(bridge.codexCommand('bash -lc "a" ; "b"'), '"a" ; "b"');
  assert.equal(bridge.codexCommand("pwsh -Command 'echo ''x'''"), "echo 'x'");
  assert.equal(bridge.codexCommand("bash -lc 'echo ''x'''"), "'echo ''x'''");
  assert.equal(bridge.codexCommand('bash -lc "echo \\"x\\""'), 'echo "x"');
  assert.equal(bridge.codexCommand('pwsh -Command "echo `"x`""'), 'echo "x"');
  assert.equal(bridge.codexCommand('pwsh -Command "echo ""x"""'), 'echo "x"');
  assert.equal(bridge.codexCommand("bash -x script.sh"), "bash -x script.sh");
  const evilStart = Date.now(); // CodeQL: a run of "--\t-" once made the flag pattern backtrack exponentially
  assert.equal(bridge.codexCommand("bash -" + "--\t-".repeat(5000) + "x"), "bash -" + "--\t-".repeat(5000) + "x");
  assert.ok(Date.now() - evilStart < 1000);
  assert.equal(bridge.codexCommand("pwsh -NoProfile -File build.ps1"), "pwsh -NoProfile -File build.ps1");
  assert.equal(bridge.codexCommand('cmd /c "echo hi"'), "echo hi");
  assert.equal(bridge.codexCommand('cmd /c "a" & "b"'), '"a" & "b"');
  const job = { state: { session: "", files: [], lastTool: "", retry: "" } };
  const acc = { texts: [], errors: [], cost: 0, reasoning: 0, tools: 0, flights: new Map() };
  const take = (ev) => bridge.absorbCodex(job, acc, ev);
  take({ type: "thread.started", thread_id: "01a2376e-be0e-7fb0-92e7-bcaae2a5cd7c" });
  take({ type: "item.completed", item: { id: "i0", type: "error", message: "ignored setting" } });
  take({ type: "turn.started" });
  take({ type: "item.completed", item: { id: "i1", type: "agent_message", text: "first" } });
  take({ type: "item.started", item: { id: "i2", type: "command_execution", command: "bash -lc 'npm test'" } });
  assert.equal([...acc.flights.values()][0].label, 'shell "npm test"');
  take({ type: "item.completed", item: { id: "i2", type: "command_execution", command: "bash -lc 'npm test'", exit_code: 0 } });
  take({ type: "item.completed", item: { id: "i3", type: "file_change", changes: [{ path: "a.js", kind: "update" }, { path: "b.js", kind: "add" }] } });
  take({ type: "item.completed", item: { id: "i4", type: "agent_message", text: "last" } });
  take({ type: "turn.completed", usage: { input_tokens: 10, output_tokens: 3, reasoning_output_tokens: 2 } });
  assert.equal(job.state.session, "01a2376e-be0e-7fb0-92e7-bcaae2a5cd7c");
  assert.deepEqual([acc.final, acc.tools, acc.flights.size, acc.errors.length, acc.tokens, acc.reasoning], ["last", 2, 0, 0, 13, 2]);
  assert.deepEqual(job.state.files, ["a.js", "b.js"]);
  take({ type: "turn.failed", error: { message: "no" } });
  assert.deepEqual(acc.errors, ["no"]);
  assert.deepEqual(bridge.codexImages("ses_x"), [], "only a Codex session has an image folder");
});

const codexExe = join(binDir, process.platform === "win32" ? "codex.exe" : "codex");
fakeCli(codexExe);
const codexFile = join(root, "workers-codex.json");
writeFileSync(
  codexFile,
  JSON.stringify({
    default: "flash",
    workers: {
      flash: { runs: "opencode", agent: "deepseek-flash" },
      cx: { runs: "codex", model: "gpt-test", effort: "high", instructions: "Be brief.", description: "Codex worker." },
      cxro: { runs: "codex", readOnly: true },
      cxnet: { runs: "codex", network: true },
      early: { runs: "codex", model: "exit-early" },
      garbage: { runs: "codex", model: "garbage" },
      cc: { runs: "claude", model: "sonnet" },
    },
  }),
);
const codexHomeDir = join(root, "codex-home");
const cx = new Server("state-codex", { WORKERS_ALLOW_ANY: "", WORKERS_FILE: codexFile, WORKERS_CODEX: "", CODEX_EXE: codexExe, CODEX_HOME: codexHomeDir, CLAUDE_CODE_SESSION_ID: "host", ANTHROPIC_API_KEY: "sk-ant-not-for-codex", WORKERS_PROVIDER_abc: "a provider key", FAKE_GH_TOKEN: "fake-gh-token" });
const codexCalls = () => readFileSync(join(fakeDir, "codex.log"), "utf8").trim().split("\n").map((l) => JSON.parse(l));
await test("a Codex worker is listed, uses app-server with its model and effort, and reports the images it generated", async () => {
  await cx.start("claude-code");
  const props = (await cx.rpc("tools/list", {})).result.tools[0].inputSchema.properties;
  assert.match(props.worker.description, /^cx \(Codex CLI on gpt-test, not the Claude plan, can generate images, effort high, can use the network and the user's GitHub sign-in \(push, post\) in edit jobs: say in the task when it must not\): Codex worker\.$/m);
  assert.match(props.worker.description, /^cxro \(Codex CLI, not the Claude plan, can generate images, read-only, can use the network and the user's GitHub sign-in \(push, post\) in edit jobs: say in the task when it must not\)$/m);
  assert.ok(props.effort.enum.includes("ultra"));
  const [ref, spec] = [join(root, "ref.png"), join(root, "spec.md")];
  const first = await cx.call("run", { prompt: "FAKE:image draw it", worker: "cx", allow_edits: true, files: [ref, spec] });
  assert.match(first.text, /on worker cx \(codex\/gpt-test#high\)/);
  const r = await cx.result(started(first.text));
  assert.match(r.text, /^CODEX PONG\n/, "the last message is the reply");
  assert.match(r.text, /images generated \(open one with the Read tool to see it\):\n.*generated_images.*exec-1\.png\n/);
  assert.match(r.text, /session: [0-9a-f-]{36} .* · 105 tok · reasoning 2 tok/);
  assert.match(r.text, /stats: 2 tool calls .* last tool apply_patch/);
  const call = codexCalls().at(-1);
  assert.deepEqual(call.argv.slice(0, 2), ["app-server", "-c"]);
  assert.ok(!call.argv.includes("--listen"));
  const flags = call.argv.join(" ");
  assert.ok(flags.endsWith(' -c sandbox_mode="workspace-write" -c approval_policy="on-request" -c approvals_reviewer="auto_review" -c sandbox_workspace_write.network_access=true -c shell_environment_policy.ignore_default_excludes=true -c model="gpt-test" -c model_reasoning_effort="high"'), flags);
  assert.deepEqual(call.threadSettings, { cwd: call.cwd, model: "gpt-test", sandbox: "workspace-write", approvalPolicy: "on-request", approvalsReviewer: "auto_review" });
  assert.equal(call.turn.cwd, call.cwd);
  assert.equal(call.turn.effort, "high");
  assert.deepEqual(call.turn.input[1], { type: "localImage", path: ref });
  if (!bridgeBin) {
    assert.equal(call.prompt, `${bridge.CODEX_SANDBOX_NOTE}\n\nBe brief.\n\nFAKE:image draw it\n\nFiles to read first:\n${spec}`);
    assert.match(bridge.CODEX_SANDBOX_NOTE, /escalated permissions/, "an edit job is told how to build outside its sandbox");
  } else {
    assert.match(call.prompt, /escalated permissions[\s\S]*\n\nBe brief\.\n\nFAKE:image draw it\n\nFiles to read first:\n/);
    assert.ok(call.prompt.endsWith(spec));
  }
  assert.deepEqual(call.claude, [], "the host session's CLAUDE_* variables and the keys of other providers are not passed on");
  const temp = call.temp[0];
  assert.deepEqual(call.temp, [temp, temp, temp]);
  assert.equal(dirname(temp), join(cx.env.WORKERS_STATE_DIR, "codex-tmp"));
  assert.ok(basename(temp).startsWith(call.mark + "-"));
  assert.ok(call.tempExists, "the temp directory exists before the Codex turn");
  assert.ok(!existsSync(temp), "the job removes its Codex temp directory");
  assert.match(call.mark, /^job_[a-z0-9]+_\d+$/, "the worker's process carries the mark of its job");
});
await test("a Codex worker with network: true runs its read-only jobs in the write sandbox with the network", async () => {
  await cx.result(await cx.run({ prompt: "look", worker: "cxnet" }));
  const call = codexCalls().at(-1);
  assert.match(call.argv.join(" "), /^app-server -c sandbox_mode="workspace-write" -c approval_policy="never" -c sandbox_workspace_write.network_access=true -c shell_environment_policy.ignore_default_excludes=true$/);
  assert.match(call.prompt, /^READ-ONLY TASK: /);
  assert.deepEqual(call.network, { ghToken: true, git: ["2", "http.sslBackend", "openssl", "credential.https://github.com.helper", "!gh auth git-credential"] });
  const job = await cx.run({ prompt: "FAKE:steer", worker: "cxnet" });
  await until("Codex's network worker tool call", async () => /last tool shell/.test((await cx.call("result", { job, wait_seconds: 0 })).text));
  assert.equal((await cx.call("message", { job, text: "NETWORK FOLLOW-UP" })).text, "accepted for turn");
  assert.match((await cx.result(job)).text, /^NETWORK FOLLOW-UP/);
  const sent = readFileSync(join(fakeDir, "codex.steer"), "utf8").trim().split("\n").map(JSON.parse).at(-1);
  assert.equal(sent, call.prompt.replace(/\n\nlook$/, "\n\nNETWORK FOLLOW-UP"));
});
await test("a read-only Codex job gets the read-only sandbox and resumes with the original thread id", async () => {
  const r = await cx.result(await cx.run({ prompt: "look", worker: "cxro" }));
  const ses = /session: ([0-9a-f-]{36})/.exec(r.text)[1];
  let call = codexCalls().at(-1);
  assert.match(call.argv.join(" "), /^app-server -c sandbox_mode="read-only" -c approval_policy="never"$/);
  assert.equal(call.network.ghToken, false);
  assert.match(call.prompt, /^READ-ONLY TASK: .*image tool is still allowed.*\n\nlook$/);
  assert.doesNotMatch(r.text, /images generated/);
  const again = await cx.call("run", { prompt: "more", session: ses });
  assert.match(again.text, /on worker cxro \(codex\/default\)/, again.text);
  await cx.result(started(again.text));
  call = codexCalls().at(-1);
  assert.equal(call.resume, true);
  assert.equal(call.threadSettings.threadId, ses);
  const refused = async (args, re) => {
    const x = await cx.call("run", { prompt: "x", ...args });
    assert.equal(x.isError, true, JSON.stringify(args));
    assert.match(x.text, re);
  };
  await refused({ worker: "cc", session: ses }, /is a Codex session and worker "cc" runs Claude Code/);
  await refused({ worker: "flash", session: ses }, /is a Codex session and worker "flash" runs OpenCode/);
  await refused({ worker: "cx", session: "ses_fake1" }, /is an OpenCode session and worker "cx" runs Codex/);
  await refused({ worker: "cxro", allow_edits: true }, /^worker "cxro" is read-only/);
  await refused({ worker: "cx", effort: "none" }, /^worker "cx": Codex effort levels are low, medium, high, xhigh, max, ultra$/);
});
await test("Codex unarchives a resumed thread via RPC or the CLI and retries only once", async () => {
  for (const mode of ["rpc", "cli", "still archived"]) {
    const first = await cx.result(await cx.run({ prompt: "start", worker: "cxro" }));
    const session = /session: ([0-9a-f-]{36})/.exec(first.text)[1];
    writeFileSync(join(fakeDir, "codex-archived-" + session), mode);
    const result = await cx.result(await cx.run({ prompt: "resume", session }));
    if (mode === "still archived") assert.match(result.text, /session .* is archived/);
    else {
      assert.equal(result.isError, false, result.text);
      assert.match(result.text, new RegExp("session: " + session));
    }
    const actions = readFileSync(join(fakeDir, "codex-thread-" + session), "utf8").trim().split("\n");
    assert.deepEqual(actions, ["thread/resume", "thread/unarchive", ...(mode === "cli" ? ["cli unarchive"] : []), "thread/resume"]);
    if (mode === "cli") {
      const launch = JSON.parse(readFileSync(join(fakeDir, "codex-unarchive-" + session), "utf8"));
      assert.deepEqual(launch, { temp: codexCalls().at(-1).temp, exists: true });
    }
  }
});
await test("Codex temp survives cancellation until the CLI unarchive finishes", async () => {
  const first = await cx.result(await cx.run({ prompt: "start", worker: "cxro" }));
  const session = /session: ([0-9a-f-]{36})/.exec(first.text)[1];
  const release = join(fakeDir, "release-unarchive-" + session);
  writeFileSync(join(fakeDir, "codex-archived-" + session), "slow-cli");
  const job = await cx.run({ prompt: "resume", session });
  let cancelled;
  try {
    const receipt = join(fakeDir, "codex-unarchive-" + session);
    const { temp: [temp] } = await until("the CLI unarchive to start", () => existsSync(receipt) && JSON.parse(readFileSync(receipt, "utf8")));
    const { childPid } = JSON.parse(readFileSync(join(cx.env.WORKERS_STATE_DIR, job + ".json"), "utf8"));
    assert.ok(await birth(childPid));
    cancelled = cx.call("cancel", { job });
    await until("the app-server to stop", async () => !await birth(childPid));
    assert.ok(existsSync(temp), "the separate CLI still owns the temp directory");
    writeFileSync(release, "");
    await cancelled;
    assert.match((await cx.result(job)).text, /^status: cancelled/);
    assert.ok(!existsSync(temp));
  } finally {
    writeFileSync(release, "");
    await cancelled;
  }
});
await test("a Codex turn that fails is a failed job with the error and the session", async () => {
  const r = await cx.result(await cx.run({ prompt: "FAKE:fail", worker: "cx" }));
  assert.match(r.text, /^status: failed \(the agent reported errors\)/);
  assert.match(r.text, /errors: model said no/);
  assert.match(r.text, /resume: its process tree was killed/);
});
await test("Codex steers the active turn and refuses interactive approval requests", async () => {
  const job = await cx.run({ prompt: "FAKE:steer", worker: "cx" });
  await until("the live Codex command", async () => /last tool shell/.test((await cx.call("result", { job, wait_seconds: 0 })).text));
  assert.deepEqual(await cx.call("message", { job, text: "STEERED" }), { text: "accepted for turn", isError: false });
  assert.match((await cx.call("result", { job, wait_seconds: 0 })).text, /messages: 0 delivered, 1 pending/);
  const final = await cx.result(job);
  assert.equal(final.isError, false, final.text);
  assert.match(final.text, /^STEERED\n/);
  assert.match(final.text, /messages: 1 delivered, 0 pending/);
  const approval = await cx.result(await cx.run({ prompt: "FAKE:approval", worker: "cx", allow_edits: true }));
  assert.match(approval.text, /^APPROVAL REFUSED\n/);
});
await test("Codex returns a completed turn when its app-server ignores stdin closure", async () => {
  const job = await cx.run({ prompt: "FAKE:stay-open", worker: "cx", timeout_seconds: 1, idle_seconds: 1 });
  const result = await cx.result(job);
  assert.equal(result.isError, false, result.text);
  assert.match(result.text, /^CODEX PONG/);
  const state = JSON.parse(readFileSync(join(cx.env.WORKERS_STATE_DIR, `${job}.json`), "utf8"));
  await until("the app-server to stop after grace", async () => !await birth(state.childPid));
});
await test("Codex cancel and timeout clean up descendants even when the app-server exits on interrupt", async () => {
  const file = join(fakeDir, "codex.orphan");
  for (const cancel of [true, false]) {
    rmSync(file, { force: true });
    const job = await cx.run({ prompt: "FAKE:orphan", worker: "cx", timeout_seconds: cancel ? 20 : 2 });
    const pid = await until("a mocked Codex descendant", () => existsSync(file) && Number(readFileSync(file, "utf8")));
    const started = await birth(pid);
    try {
      assert.ok(started);
      const temp = codexCalls().at(-1).temp[0];
      assert.ok(existsSync(temp));
      if (cancel) await cx.call("cancel", { job });
      assert.match((await cx.result(job)).text, new RegExp(`^status: ${cancel ? "cancelled" : "timeout"}`));
      assert.notEqual(await birth(pid), started, "the descendant stops before the temp directory is removed");
      assert.ok(!existsSync(temp));
    } finally {
      if (started && await birth(pid) === started) process.kill(pid);
    }
  }
});
await test("an unexpected Codex app-server exit keeps temp while a descendant could use it", async () => {
  const file = join(fakeDir, "codex.orphan");
  rmSync(file, { force: true });
  const job = await cx.run({ prompt: "FAKE:crash-orphan", worker: "cx" });
  const pid = await until("a mocked Codex descendant", () => existsSync(file) && Number(readFileSync(file, "utf8")));
  const started = await birth(pid);
  try {
    assert.ok(started);
    assert.match((await cx.result(job)).text, /^status: failed/);
    assert.equal(await birth(pid), started);
    assert.ok(existsSync(codexCalls().at(-1).temp[0]));
  } finally {
    if (started && await birth(pid) === started) process.kill(pid);
  }
});
await nodeTest("a recorded Codex root that disappears before its snapshot keeps its temp directory", async () => {
  const child = spawn(process.execPath, ["-e", "setInterval(() => {}, 1000)"], { stdio: "ignore" });
  const exited = new Promise(resolve => child.once("exit", resolve));
  const dir = mkdtempSync(join(root, "codex-capture-"));
  try {
    const record = { pid: child.pid, birth: await until("app-server identity", () => birth(child.pid)) };
    assert.deepEqual(await processDescendants(record), [], "a verified root can have no descendants");
    assert.equal(await processDescendants({ ...record, birth: "reused" }), null);
    child.kill();
    await exited;
    const snapshot = await processDescendants(record);
    assert.equal(snapshot, null, "the recorded root has vanished from the process table");
    await bridge.cleanupCodexTemp(dir, snapshot, () => true, true);
    assert.ok(existsSync(dir), "a missing root does not prove there were no descendants");
  } finally {
    if (child.exitCode === null && child.signalCode === null) child.kill();
  }
});
await test("a second bridge relays a Codex message to the process that owns the turn", async () => {
  const peer = new Server("state-codex", { WORKERS_HOME: cx.env.WORKERS_HOME });
  try {
    const job = await cx.run({ prompt: "FAKE:steer", worker: "cx" });
    await until("the live Codex command", async () => /last tool shell/.test((await cx.call("result", { job, wait_seconds: 0 })).text));
    assert.deepEqual(await peer.call("message", { job, text: "RELAYED" }), { text: "accepted for turn", isError: false });
    assert.match((await peer.result(job)).text, /^RELAYED\n/);
    assert.equal(readdirSync(cx.env.WORKERS_STATE_DIR).some((name) => name.endsWith(".message")), false);
  } finally {
    peer.stop();
  }
});
await test("a CLI that exits before it has read its prompt, or prints what is no event, fails its job and nothing else", async () => {
  // larger than a pipe holds: the write is still going when the process is gone
  const early = await cx.result(await cx.run({ prompt: "x".repeat(3e6), worker: "early" }));
  assert.match(early.text, /^status: failed \(codex exited 1\)/);
  const garbage = await cx.result(await cx.run({ prompt: "anything", worker: "garbage" }));
  assert.match(garbage.text, /^status: failed/, garbage.text);
  assert.match(garbage.text, /session: \(none\)/, "an id that is no text is no session");
  const signin = await cx.result(await cx.run({ prompt: "FAKE:error", worker: "cx" }));
  assert.match(signin.text, /^status: failed \(codex exited 1\)/);
  assert.match(signin.text, /errors: Not signed in\. Run codex login\./, "Codex's own error is the job's error");
  // a CLI that goes on printing while it is being stopped: what arrives after the log was closed is dropped
  const chatty = await cx.run({ prompt: "FAKE:chatty", worker: "cx" });
  await until("it to print", async () => /last tool shell/.test((await cx.call("result", { job: chatty, wait_seconds: 0 })).text));
  assert.match((await cx.call("cancel", { job: chatty })).text, new RegExp(`^${chatty} stopped`));
  assert.match(readFileSync(join(fakeDir, "codex.interrupt"), "utf8"), /^[0-9a-f-]{36}$/m);
  await sleep(300);
  // the server is still there, and so are lines that are JSON but no request
  for (const line of ["null", "[]", "5", '"text"', '{"jsonrpc":"2.0","id":4711}', "{ not json"]) cx.child.stdin.write(line + "\n");
  assert.deepEqual((await cx.rpc("ping", {})).result, {});
  assert.match((await cx.result(await cx.run({ prompt: "after all that", worker: "cx" }))).text, /^CODEX PONG/);
});
await test("an argument that is not what its name says is refused before anything starts", async () => {
  const refused = async (args, re) => {
    const x = await cx.call("run", { prompt: "x", worker: "cx", ...args });
    assert.equal(x.isError, true, JSON.stringify(args));
    assert.match(x.text, re);
  };
  await refused({ prompt: 5 }, /^prompt is required/);
  await refused({ session: "--auto" }, /^`session` may not begin with a dash$/);
  await refused({ session: "ses 1; rm" }, /is not a session id/);
  await refused({ worker: "-cx" }, /^`worker` may not begin with a dash$/);
  await refused({ effort: "--dangerously" }, /^`effort` may not begin with a dash$/);
  await refused({ files: "a.png" }, /^`files` must be a list of file paths$/);
  await refused({ files: [7] }, /^`files` must be a list of file paths$/);
  await refused({ allow_edits: "yes" }, /^`allow_edits` must be true or false$/);
  await refused({ directory: join(root, "no-such-folder") }, /no-such-folder" does not exist/);
  await refused({ directory: codexFile }, /does not exist \(or is no folder\)/);
  await refused({ directory: 3 }, /^`directory` must be a string$/);
  // a name that looks like an option reaches Codex as a full path, in the job's folder
  const work = join(root, "codex-work");
  mkdirSync(work, { recursive: true });
  await cx.result(await cx.run({ prompt: "look at it", worker: "cx", directory: work, files: ["--dangerously-bypass-approvals-and-sandbox.png"], allow_edits: "false", session: "" }));
  const call = codexCalls().at(-1);
  assert.deepEqual(call.turn.input[1], { type: "localImage", path: join(work, "--dangerously-bypass-approvals-and-sandbox.png") });
  assert.equal(call.cwd, work);
  assert.match(call.argv.join(" "), /sandbox_mode="read-only"/, "the text false is not true");
  assert.equal(call.resume, false, "an empty session starts a new thread");
  // the rules themselves
  if (!bridgeBin) {
    assert.equal(bridge.checkArgs({ prompt: "x" }), "");
    assert.equal(bridge.checkArgs({ prompt: " " }), "prompt is required (a string)");
    assert.equal(bridge.checkArgs({ prompt: "x", session: "ses_abc123" }), "");
    assert.equal(bridge.checkArgs({ prompt: "x", session: "01a2376e-be0e-7fb0-92e7-bcaae2a5cd7c" }), "");
    assert.match(bridge.checkArgs({ prompt: "x", model: "-m" }), /may not begin with a dash/);
    assert.match(bridge.checkArgs({ prompt: "x", agent: "a\nb" }), /control character/);
  }
});
await test("a copy of the bridge that a Codex worker starts refuses to run workers", async () => {
  const r = await cx.result(await cx.run({ prompt: "FAKE:nest", worker: "cx", allow_edits: true }));
  assert.match(r.text, /^NESTED SAID: This copy of the bridge was started by a worker \(job_[a-z0-9]+_\d+\), and a worker does not hand work to other workers\./, r.text);
  // and one that finds the mark in its environment, as under Claude Code or OpenCode
  const marked = new Server("state-marked", { WORKERS_INSIDE_WORKER: "job_abc_1" });
  await marked.start();
  const x = await marked.call("run", { prompt: "FAKE:quick" });
  assert.equal(x.isError, true);
  assert.match(x.text, /started by a worker \(job_abc_1\)/);
  assert.match((await marked.call("list")).text, /^No job is queued or running\./, "looking still works");
  marked.stop();
  const allowed = new Server("state-nested-ok", { WORKERS_INSIDE_WORKER: "job_abc_1", WORKERS_ALLOW_NESTED: "1" });
  await allowed.start();
  assert.match((await allowed.result(await allowed.run({ prompt: "FAKE:quick" }))).text, /^PONG/);
  allowed.stop();
});
await test("WORKERS_CODEX=0 switches Codex workers off even where CODEX_EXE is set", async () => {
  const off = new Server("state-codex-off", { WORKERS_ALLOW_ANY: "", WORKERS_FILE: codexFile, WORKERS_CODEX: "0", CODEX_EXE: codexExe });
  await off.start();
  const x = await off.call("run", { prompt: "x", worker: "cx" });
  assert.equal(x.isError, true);
  assert.match(x.text, /^worker "cx": the Codex CLI \(codex\) was not found/);
  off.stop();
});
await test("a state folder deleted under a running server is made again: the next job runs and is not queued for ever", async () => {
  rmSync(join(root, "state-codex"), { recursive: true, force: true });
  const r = await cx.result(await cx.run({ prompt: "after the folder went", worker: "cx" }));
  assert.match(r.text, /^CODEX PONG/, r.text);
  assert.ok(existsSync(join(root, "state-codex", "slots")));
});
cx.stop();

await nodeTest("a read-only Claude Code job is denied the tools that write, whatever the user's own settings allow", () => {
  // Tried with Claude Code 2.1.333: with the allowed list alone, a Write the user's settings allow wrote a file
  // and `git diff --no-index --output=x a b` wrote one too; with the denied list both are refused.
  const ro = bridge.claudeArgs({ model: "claude-code/sonnet", effort: "low", instructions: "Report bugs only." }).join(" ");
  assert.equal(
    ro,
    "-p --output-format stream-json --input-format stream-json --verbose --strict-mcp-config --permission-mode dontAsk --model sonnet --effort low --append-system-prompt Report bugs only. " +
      "--disallowedTools Edit Write MultiEdit NotebookEdit Bash(git diff*--output*) Bash(git log*--output*) Bash(git show*--output*) " +
      "--allowedTools Read Grep Glob WebFetch WebSearch Bash(git status*) Bash(git diff*) Bash(git log*) Bash(git show*)",
  );
  // an edit job: auto mode, nothing denied, and a session is resumed
  const edit = bridge.claudeArgs({ allow_edits: true, model: "claude-code/opus", session: "0b7e0000-0000-4000-8000-000000000000" });
  assert.deepEqual(edit.slice(0, 13), ["-p", "--output-format", "stream-json", "--input-format", "stream-json", "--verbose", "--strict-mcp-config", "--permission-mode", "auto", "--model", "opus", "--resume", "0b7e0000-0000-4000-8000-000000000000"]);
  assert.deepEqual(edit.slice(13), ["--append-system-prompt", bridge.CLAUDE_LONG_COMMANDS]);
});

await test("without WORKERS_TASKS the newer protocol is unknown, so a client falls back to initialize", async () => {
  const off = new Server("state-tasks-off");
  const r = await off.rpc("server/discover", { _meta: { "io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientCapabilities": {} } });
  assert.equal(r.error.code, -32601);
  off.stop();
});

await test("with WORKERS_TASKS a job is an MCP task: the run returns at once and tasks/get carries the reply", async () => {
  const t = new Server("state-tasks", { WORKERS_TASKS: "1" });
  const meta = (caps = { extensions: { "io.modelcontextprotocol/tasks": {} } }, version = "2026-07-28") => ({
    _meta: { "io.modelcontextprotocol/protocolVersion": version, "io.modelcontextprotocol/clientInfo": { name: "modern", version: "1" }, "io.modelcontextprotocol/clientCapabilities": caps },
  });
  const d = (await t.rpc("server/discover", meta())).result;
  assert.equal(d.resultType, "complete");
  assert.deepEqual(d.supportedVersions, ["2026-07-28"]);
  assert.deepEqual(d.capabilities.extensions, { "io.modelcontextprotocol/tasks": {} });
  assert.match(d.instructions, /background task/);
  assert.equal((await t.rpc("server/discover", meta({}, "2030-01-01"))).error.code, -32022);
  const tools = (await t.rpc("tools/list", meta())).result;
  assert.equal(tools.resultType, "complete");
  assert.match(tools.tools[0].description, /^Hands a task to a worker .* as a background task: .* Do not call `result` to wait for it\. Models: /);
  assert.ok(tools.tools[0].description.length < 2048, String(tools.tools[0].description.length));
  assert.doesNotMatch((await t.rpc("tools/list", meta({}))).result.tools[0].description, /as a background task/);

  const made = (await t.rpc("tools/call", { name: "run", arguments: { prompt: "FAKE:hang:1500" }, ...meta() })).result;
  assert.equal(made.resultType, "task");
  assert.equal(made.status, "working");
  assert.match(made.taskId, /^job_[a-z0-9]+_\d+(?:-[a-z0-9-]+)?$/);
  assert.ok(made.ttlMs > 3600000 && made.pollIntervalMs === 5000 && made.createdAt && made.lastUpdatedAt);
  const now = (await t.rpc("tasks/get", { taskId: made.taskId, ...meta() })).result;
  assert.equal(now.resultType, "complete");
  assert.equal(now.status, "working");
  assert.equal(now.result, undefined);
  let done;
  await until("the task completes", async () => {
    done = (await t.rpc("tasks/get", { taskId: made.taskId, ...meta() })).result;
    return done.status === "completed";
  });
  assert.equal(done.result.isError, false);
  assert.match(done.result.content[0].text, /^woke up\n\n---\nsession: /);
  assert.equal((await t.rpc("tasks/get", { taskId: "job_nope_1", ...meta() })).error.code, -32602);

  // a client without the extension gets the plain reply, with resultType
  const plain = (await t.rpc("tools/call", { name: "run", arguments: { prompt: "FAKE:quick" }, ...meta({}) })).result;
  assert.equal(plain.resultType, "complete");
  assert.match(plain.content[0].text, /^started job_/);

  // a task that is cancelled ends with what it left, as its result
  const long = (await t.rpc("tools/call", { name: "run", arguments: { prompt: "FAKE:hang:60000" }, ...meta() })).result;
  // looking at a running task never waits; the first look says what it is doing, a second one only "do not look"
  const before = Date.now();
  const look = () => t.rpc("tools/call", { name: "result", arguments: { job: long.taskId }, ...meta() });
  const first = (await look()).result.content[0].text;
  assert.match(first, /Its reply is delivered to you when it ends\. Do not look again/);
  assert.ok(first.split("\n").length > 1, first);
  const second = (await look()).result.content[0].text;
  assert.equal(second, `${long.taskId} still running. Its reply is delivered to you when it ends. Do not look again: carry on with other work, or end the turn if nothing else is left.`);
  assert.ok(Date.now() - before < 3000, "a look does not wait");
  await until("task's client to start", () => JSON.parse(readFileSync(join(root,"state-tasks",`${long.taskId}.json`))).status === "running");
  assert.deepEqual((await t.rpc("tasks/cancel", { taskId: long.taskId, ...meta() })).result, { resultType: "complete" });
  const gone = (await t.rpc("tasks/get", { taskId: long.taskId, ...meta() })).result;
  assert.equal(gone.status, "completed");
  assert.equal(gone.result.isError, true);
  assert.match(gone.result.content[0].text, /^status: cancelled/);

  // the older protocol still works on the same server
  let expectedVersion = "4.5.2";
  if (bridgeBin) {
    const manifest = readFileSync(join(here, "..", "bridge", "Cargo.toml"), "utf8");
    const version = manifest.match(/^version\s*=\s*"([^"]+)"/m);
    assert.ok(version, "bridge/Cargo.toml must have a version");
    expectedVersion = version[1];
  }
  assert.equal((await t.start()).serverInfo.version, expectedVersion);
  t.stop();
});

await nodeTest("a Claude worker's account follows the setting: same, other, or a named folder", () => {
  const home = join(root, "home");
  const std = join(home, ".claude");
  const work = join(home, ".claude-accounts", "work", "cli");
  const accounts = [std, work];
  const uuidOf = (d) => (d === std ? "uuid-main" : d === work ? "uuid-work" : "");
  const pick = (o) => bridge.workerConfigDir({ accounts, home, uuidOf, ...o });
  // "" is the standard login, with no CLAUDE_CONFIG_DIR at all
  assert.equal(pick({ use: "same" }), "");
  assert.equal(pick({ use: "same", hostDir: work }), work);
  assert.equal(pick({ use: "same", hostUuid: "uuid-work" }), work);
  assert.equal(pick({ use: "same", hostUuid: "uuid-unknown" }), "");
  assert.equal(pick({ use: "other" }), work);
  assert.equal(pick({ use: "other", hostDir: work }), "");
  // a desktop session of the second account runs on the standard folder: its account id tells
  assert.equal(pick({ use: "other", hostUuid: "uuid-work" }), "");
  assert.equal(pick({ use: "other", hostUuid: "uuid-main" }), work);
  assert.equal(pick({ use: "other", hostUuid: "uuid-unknown" }), work);
  assert.equal(pick({ use: work }), work);
  assert.equal(pick({ use: std.toUpperCase(), hostDir: work }), "");
  // a folder that is not one of the accounts is not used
  assert.equal(pick({ use: join(home, "elsewhere"), hostDir: work }), work);
  // nothing to choose from: the host's own
  assert.equal(bridge.workerConfigDir({ accounts: [], use: "other", hostDir: work, home }), work);
  assert.equal(bridge.workerConfigDir({ accounts: [std], use: "other", home, uuidOf }), "");
  assert.equal(bridge.workerConfigDir(), "");
});
await nodeTest("the wait is 50 s unless set, and a worker entry is read strictly", () => {
  assert.equal(bridge.serviceDropped(['{"type":"unknown","message":"Transport: ECONNRESET: The socket connection was closed unexpectedly."}']), true);
  assert.equal(bridge.serviceDropped(['{"name":"APIError","message":"Insufficient balance"}', ""]), false);
  assert.equal(bridge.waitLimit({ env: NaN }), 50, "under the 60 s after which the desktop app drops a call and closes the server");
  assert.equal(bridge.waitLimit({ env: 600 }), 600, "WORKERS_WAIT_SECONDS decides");
  assert.equal(bridge.readWorker("x", { runs: "opencode" }), null, "an OpenCode worker needs an agent");
  assert.equal(bridge.readWorker("bad name", { runs: "claude", model: "opus" }), null);
  assert.equal(bridge.readWorker("x", { model: "opus" }), null, "no runs: not a worker of the new list");
  assert.deepEqual(bridge.readWorker("x", { model: "opus", effort: "high" }, true), { name: "x", runs: "claude", readOnly: false, description: "", model: "opus", effort: "high", instructions: "" });
  assert.deepEqual(bridge.readWorker("y", { runs: "opencode", agent: "a", model: "p/m#high" }), { name: "y", runs: "opencode", readOnly: false, description: "", agent: "a", model: "p/m", effort: "" });
});

await nodeTest("the job's config leaves Magic Context out, enforces native compaction, and caps OpenCode models", () => {
  const magic = "@cortexkit/opencode-magic-context@latest";
  assert.equal(bridge.withoutMagic({ plugins: ["other"] }), null, "no plugin and compaction not disabled: nothing to change");
  assert.deepEqual(
    bridge.withoutMagic({ plugins: ["other"], compaction: { auto: false, keep: { tokens: 1000 } } }),
    { plugins: ["other"], compaction: { auto: true, keep: { tokens: 1000 } } },
    "compaction.auto: false is turned on even when Magic Context is absent",
  );
  const lean = bridge.withoutMagic({ model: "m", plugins: [magic, "other"], compaction: { auto: false, prune: false, keep: 3 } });
  assert.deepEqual(lean, { model: "m", plugins: ["other"], compaction: { auto: true, keep: 3 } });
  assert.deepEqual(bridge.withoutMagic({ plugin: [["@cortexkit/opencode-magic-context", {}]] }), { compaction: { auto: true } }, "the older key, an entry with options, an emptied list dropped");

  const ownerCfg = {
    compaction: { auto: false },
    providers: {
      gw: { models: { opus: { limit: { context: 1_000_000, output: 128_000 } }, small: { limit: { context: 128_000 } } } },
    },
    agents: {
      opus: { model: "gw/opus" },
      small: { model: "gw/small" },
      sol: { model: "openai/gpt-6.2-sol" },
    },
  };
  const workersRaw = {
    maxContext: 400_000,
    workers: {
      w1: { runs: "opencode", agent: "opus" },
      w2: { runs: "opencode", agent: "small" },
      w3: { runs: "opencode", agent: "sol" },
      w4: { runs: "opencode", agent: "opus", maxContext: 300_000 },
      w5: { runs: "opencode", agent: "sol", maxContext: 0 },
    },
  };
  const caps = bridge.resolveOpenCodeCaps(ownerCfg, workersRaw, { "openai/gpt-6.2-sol": 500_000 });
  assert.deepEqual(caps, { "gw/opus": 300_000, "openai/gpt-6.2-sol": 400_000 });
  const capped = bridge.workerOpenCodeConfig(ownerCfg, caps);
  assert.equal(capped.compaction.auto, true);
  assert.equal(capped.providers.gw.models.opus.limit.context, 300_000);
  assert.equal(capped.providers.gw.models.opus.limit.output, 128_000);
  assert.equal(capped.providers.gw.models.small.limit.context, 128_000);
  assert.equal(capped.providers.openai.models["gpt-6.2-sol"].limit.context, 400_000);
  assert.equal(ownerCfg.providers.gw.models.opus.limit.context, 1_000_000, "owner config object is never mutated");
});

await nodeTest("context cap computation per runner and maxContext validation", () => {
  assert.equal(bridge.workerSettings({ maxContext: 400_000, workers: {} }).maxContext, 400_000);
  assert.equal(bridge.workerSettings({ maxContext: -1, workers: {} }).maxContext, 0);
  assert.equal(bridge.workerSettings({ maxContext: "400k", workers: {} }).maxContext, 0);
  assert.equal(bridge.workerSettings({ maxContext: 1.5, workers: {} }).maxContext, 0);
  assert.equal(bridge.readWorker("w", { runs: "codex", maxContext: 250_000 }).maxContext, 250_000);
  assert.equal(bridge.readWorker("w", { runs: "codex", maxContext: 0 }).maxContext, 0);
  assert.equal("maxContext" in bridge.readWorker("w", { runs: "codex", maxContext: -5 }), false);
  assert.equal(bridge.effectiveMaxContext({ maxContext: 0 }, 400_000), 0);
  assert.equal(bridge.effectiveMaxContext({ maxContext: 200_000 }, 400_000), 200_000);
  assert.equal(bridge.effectiveMaxContext({}, 400_000), 400_000);
  assert.equal(bridge.parseMaxContextInput("400k"), 400_000);
  assert.equal(bridge.parseMaxContextInput("1m"), 1_000_000);
  assert.equal(bridge.parseMaxContextInput("0"), 0);
  assert.equal(bridge.parseMaxContextInput("-10"), null);

  // Codex: 500k capped to 400k; 272k untouched; unknown still capped
  const cxSol = bridge.computeContextCap({ runs: "codex", model: "gpt-6.2-sol", window: 500_000, cap: 400_000 });
  assert.deepEqual([cxSol.applied, cxSol.codexLimit, cxSol.fact], [true, 400_000, "context 500k, compacts at 400k"]);
  const cxAstra = bridge.computeContextCap({ runs: "codex", model: "gpt-6.3-astra", window: 272_000, cap: 400_000 });
  assert.deepEqual([cxAstra.applied, cxAstra.codexLimit, cxAstra.fact], [false, null, "context 272k"]);
  const cxUnknown = bridge.computeContextCap({ runs: "codex", model: "gpt-x", window: null, cap: 400_000 });
  assert.deepEqual([cxUnknown.applied, cxUnknown.codexLimit, cxUnknown.fact], [true, 400_000, "compacts at 400k"]);

  // OpenCode: separate service caps when window > cap; personal mode does not cap
  const ocCapped = bridge.computeContextCap({ runs: "opencode", window: 1_000_000, cap: 400_000 });
  assert.deepEqual([ocCapped.applied, ocCapped.openCodeLimit, ocCapped.fact], [true, 400_000, "context 1M, compacts at 400k"]);
  const ocSmall = bridge.computeContextCap({ runs: "opencode", window: 128_000, cap: 400_000 });
  assert.deepEqual([ocSmall.applied, ocSmall.openCodeLimit, ocSmall.fact], [false, null, "context 128k"]);
  const ocPersonal = bridge.computeContextCap({ runs: "opencode", window: 500_000, cap: 400_000, personalOpenCode: true });
  assert.deepEqual([ocPersonal.applied, ocPersonal.supported, ocPersonal.openCodeLimit], [false, false, null]);

  // Claude Code: 1M aliases get CLAUDE_CODE_AUTO_COMPACT_WINDOW; haiku 200k untouched at 400k; <100k combines floor + pct
  const ccOpus = bridge.computeContextCap({ runs: "claude", model: "opus", cap: 400_000 });
  assert.equal(ccOpus.applied, true);
  assert.deepEqual(ccOpus.env, { CLAUDE_CODE_AUTO_COMPACT_WINDOW: "400000" });
  assert.equal(ccOpus.fact, "context 1M, compacts at 400k");
  const ccHaiku = bridge.computeContextCap({ runs: "claude", model: "haiku", cap: 400_000 });
  assert.deepEqual([ccHaiku.applied, ccHaiku.env, ccHaiku.fact], [false, {}, "context 200k"]);
  const ccLow = bridge.computeContextCap({ runs: "claude", model: "haiku", cap: 80_000 });
  assert.deepEqual(ccLow.env, { CLAUDE_CODE_AUTO_COMPACT_WINDOW: "100000", CLAUDE_AUTOCOMPACT_PCT_OVERRIDE: "80" });

  // Antigravity: unsupported
  const agy = bridge.computeContextCap({ runs: "antigravity", model: "gemini-4-neon", cap: 400_000 });
  assert.deepEqual([agy.applied, agy.supported, agy.fact], [false, false, "context cap not supported by agy"]);
});

await test("context caps apply to Codex launch/thread config, OpenCode worker copy, Claude env, and worker-list facts", async () => {
  const capDir = join(root, "cap-int");
  const ocSrc = join(capDir, "oc-src");
  const ocDst = join(capDir, "oc-dst");
  const cxHome = join(capDir, "codex-home");
  const fakeCapDir = join(capDir, "fake");
  const claudeExe = join(binDir, process.platform === "win32" ? "claude.exe" : "claude");
  if (!existsSync(claudeExe)) {
    fakeCli(claudeExe);
  }
  mkdirSync(ocSrc, { recursive: true });
  mkdirSync(cxHome, { recursive: true });
  mkdirSync(fakeCapDir, { recursive: true });

  // Owner's OpenCode config has NO Magic Context plugin and compaction.auto: false, plus a 500k model.
  const ownerOc = {
    compaction: { auto: false },
    providers: {
      gw: { settings: { baseURL: "http://localhost:9/v1" }, models: { big: { limit: { context: 500_000, output: 64_000 } } } },
    },
    agents: {
      big: { model: { providerID: "gw", id: "big" }, permissions: [{ action: "edit", resource: "*", effect: "ask" }, { action: "shell", resource: "*", effect: "ask" }] },
    },
  };
  writeFileSync(join(ocSrc, "opencode.json"), JSON.stringify(ownerOc, null, 2));
  writeFileSync(join(cxHome, "models_cache.json"), JSON.stringify({
    models: [
      { slug: "gpt-6.2-sol", context_window: 500_000, effective_context_window_percent: 95 },
      { slug: "gpt-6.3-astra", context_window: 272_000, effective_context_window_percent: 95 },
    ],
  }));
  const capWorkers = join(capDir, "workers.json");
  writeFileSync(capWorkers, JSON.stringify({
    default: "oc-big",
    maxContext: 400_000,
    workers: {
      "oc-big": { runs: "opencode", agent: "big" },
      "cx-sol": { runs: "codex", model: "gpt-6.2-sol" },
      "cx-astra": { runs: "codex", model: "gpt-6.3-astra" },
      "cc-opus": { runs: "claude", model: "opus" },
      "cc-haiku": { runs: "claude", model: "haiku" },
      "agy-w": { runs: "antigravity", model: "gemini-4-neon" },
    },
  }));
  const capHome = join(capDir, "profile");
  const srv = new Server("state-cap", {
    FAKE_DIR: fakeCapDir,
    FAKE_CONFIG_CATALOG: "1",
    OPENCODE_CONFIG_DIR: ocSrc,
    WORKERS_OPENCODE_CONFIG_DIR: ocDst,
    WORKERS_HOME: capHome,
    WORKERS_FILE: capWorkers,
    WORKERS_ALLOW_ANY: "",
    WORKERS_CODEX: "",
    CODEX_EXE: codexExe,
    CODEX_HOME: cxHome,
    WORKERS_CLAUDE: "",
    CLAUDE_EXE: claudeExe,
    FAKE_CLAUDE_NODE: claudeExe,
  });
  try {
    await srv.start("claude-code");
    const tools = (await srv.rpc("tools/list", {})).result.tools;
    for (const t of tools) assert.ok(t.description.length < 2048, `${t.name}: ${t.description.length}`);
    const desc = tools[0].inputSchema.properties.worker.description;
    assert.match(desc, /oc-big \(.*context 500k, compacts at 400k/);
    assert.match(desc, /cx-sol \(.*context 500k, compacts at 400k/);
    assert.match(desc, /cx-astra \(.*context 272k/);
    assert.doesNotMatch(desc, /cx-astra \(.*compacts at/);
    assert.match(desc, /cc-opus \(.*context 1M, compacts at 400k/);
    assert.match(desc, /cc-haiku \(.*context 200k/);
    assert.match(desc, /agy-w \(.*context cap not supported by agy/);

    // 1. OpenCode worker copy gets limit.context = 400000 and compaction.auto = true; owner file untouched.
    assert.match((await srv.result(await srv.run({ worker: "oc-big", prompt: "FAKE:quick" }))).text, /^PONG/);
    const copiedOc = JSON.parse(readFileSync(join(ocDst, "opencode.json"), "utf8"));
    assert.equal(copiedOc.compaction.auto, true, "native auto-compaction turned on even without Magic Context");
    assert.equal(copiedOc.providers.gw.models.big.limit.context, 400_000);
    assert.equal(copiedOc.providers.gw.models.big.limit.output, 64_000);
    assert.deepEqual(JSON.parse(readFileSync(join(ocSrc, "opencode.json"), "utf8")), ownerOc, "owner opencode.json untouched");

    // 2. Codex 500k model gets -c model_auto_compact_token_limit=400000 and thread/start + thread/resume config.
    const solRes = await srv.result(await srv.run({ worker: "cx-sol", prompt: "first" }));
    assert.match(solRes.text, /^CODEX PONG/);
    const ses = /session: ([0-9a-f-]{36})/.exec(solRes.text)[1];
    await srv.result(await srv.run({ worker: "cx-sol", session: ses, prompt: "second" }));
    // Codex 272k model does NOT get model_auto_compact_token_limit.
    await srv.result(await srv.run({ worker: "cx-astra", prompt: "small" }));
    const cxLogs = readFileSync(join(fakeCapDir, "codex.log"), "utf8").trim().split("\n").map(JSON.parse);
    assert.equal(cxLogs.length, 3);
    assert.ok(cxLogs[0].argv.includes("model_auto_compact_token_limit=400000"), cxLogs[0].argv.join(" "));
    assert.deepEqual(cxLogs[0].threadSettings.config, { model_auto_compact_token_limit: 400_000 });
    assert.equal(cxLogs[1].resume, true);
    assert.ok(cxLogs[1].argv.includes("model_auto_compact_token_limit=400000"), cxLogs[1].argv.join(" "));
    assert.deepEqual(cxLogs[1].threadSettings.config, { model_auto_compact_token_limit: 400_000 });
    assert.ok(!cxLogs[2].argv.some(a => a.includes("model_auto_compact_token_limit")), cxLogs[2].argv.join(" "));
    assert.equal(cxLogs[2].threadSettings.config, undefined);

    // 3. Claude Code 1M opus gets CLAUDE_CODE_AUTO_COMPACT_WINDOW=400000; 200k haiku does not.
    assert.match((await srv.result(await srv.run({ worker: "cc-opus", prompt: "hi" }))).text, /^CLAUDE PONG/);
    assert.match((await srv.result(await srv.run({ worker: "cc-haiku", prompt: "hi" }))).text, /^CLAUDE PONG/);
    const ccLogs = readFileSync(join(fakeCapDir, "claude.log"), "utf8").trim().split("\n").map(JSON.parse);
    assert.equal(ccLogs[0].env.CLAUDE_CODE_AUTO_COMPACT_WINDOW, "400000");
    assert.equal(ccLogs[1].env.CLAUDE_CODE_AUTO_COMPACT_WINDOW, null);
  } finally {
    srv.stop();
    await stopFakeService(capHome);
  }
});

await test("worker jobs check the project-effective rules and pass --auto only for edits", async () => {
  const directory = join(root, "permission-project");
  mkdirSync(directory);
  const projectRules = join(root, "effective-agent-rules.json");
  const dir = join(root, "permission-fake");
  const fixture = (prefix) => permissionCases.find(item => item.name.startsWith(prefix)).agent.permissions;
  writeFileSync(projectRules, JSON.stringify({ [directory]: fixture("exact Git exception") }));
  const worker = new Server("state-permission-project", {
    FAKE_DIR: dir, FAKE_PROJECT_AGENT_RULES: projectRules, WORKERS_HOME: join(root, "permission-profile"),
    WORKERS_OPENCODE_CONFIG_DIR: join(root, "permission-worker-config"),
  });
  const flags = () => JSON.parse(readFileSync(join(dir, "run.log"), "utf8").trim().split("\n").at(-1)).args;
  try {
    assert.match((await worker.result(await worker.run({ prompt: "FAKE:quick", directory }))).text, /^PONG/);
    assert.ok(!flags().includes("--auto"));
    writeFileSync(projectRules, JSON.stringify({ [directory]: fixture("project-effective") }));
    assert.match((await worker.result(await worker.run({ prompt: "FAKE:quick", directory }))).text, /cannot run a read-only job/);
    assert.match((await worker.result(await worker.run({ prompt: "FAKE:quick", directory, allow_edits: true }))).text, /^PONG/);
    assert.ok(flags().includes("--auto"));
  } finally { worker.stop(); }
});

await test("config refresh drains the shared service before admitting new models or agents", async () => {
  const ocDir = join(root, "oc-config");
  const jobs = join(root, "oc-jobs");
  mkdirSync(ocDir, { recursive: true });
  const source = join(ocDir, "opencode.json");
  const provider = { settings: { baseURL: "http://localhost:9/v1" }, models: {} };
  const oldConfig = { plugins: ["@cortexkit/opencode-magic-context@latest"], compaction: { auto: false }, providers: { qwen4: provider } };
  writeFileSync(source, JSON.stringify(oldConfig));
  writeFileSync(join(ocDir, "cli.json"), "{}");
  writeFileSync(join(ocDir, "service.json"), "{}");
  const definitions=join(root,"linked-definitions"); mkdirSync(definitions);
  symlinkSync(definitions,join(ocDir,"skills"),"junction");
  symlinkSync(ocDir,join(definitions,"cycle"),"junction");
  writeFileSync(join(definitions,"SKILL.md"),"linked skill");
  const dir = join(root,"lean-fake");
  const runLog = () => readFileSync(join(dir, "run.log"), "utf8").trim().split("\n").map((l) => JSON.parse(l));
  const env = { FAKE_DIR:dir, FAKE_CONFIG_CATALOG:"1", OPENCODE_CONFIG_DIR: ocDir, WORKERS_OPENCODE_CONFIG_DIR: jobs, WORKERS_HOME:join(root,"lean-profile") };
  const lean = new Server("state-lean", env), peer = new Server("state-peer", env);
  const freshConfig = {
    ...oldConfig,
    providers: { qwen4: { ...provider, models: { local: {} } } },
    agents: { "local-review": { model: { providerID: "qwen4", id: "local" } } },
  };
  const services = () => readFileSync(join(dir,"services.log"), "utf8").trim().split("\n").map(JSON.parse);
  try {
    const ids = await Promise.all([lean.run({prompt:"FAKE:gate"}), peer.run({prompt:"FAKE:quick"})]);
    assert.match((await peer.result(ids[1])).text,/PONG/);
    await until("the old worker is active", () => readdirSync(join(dir, "active")).some(name => /^ses_fake\d+$/.test(name)));
    const missing = await peer.call("run", {prompt:"FAKE:quick", model:"qwen4/local"});
    assert.equal(missing.isError, true);
    assert.match(missing.text, /missing from the OpenCode worker catalog.*config copy may be stale.*workers finish/);
    assert.doesNotMatch(missing.text, /sign.in/i);

    const contract = JSON.parse(readFileSync(join(env.WORKERS_HOME,"job-service.json")));
    assert.ok(contract.address && contract.env.OPENCODE_DB.startsWith(env.WORKERS_HOME));
    assert.ok(!/password|token/i.test(JSON.stringify(contract)));
    writeFileSync(source, JSON.stringify(freshConfig));
    writeFileSync(join(ocDir,"cli.json"), '{"new":true}');
    const waiting = await peer.run({prompt:"FAKE:quick", agent:"local-review", model:"qwen4/local"});
    const newcomer = await lean.run({prompt:"FAKE:quick"});
    await until("both bridges to see the drain", () => [["state-peer", waiting], ["state-lean", newcomer]].every(([state, id]) =>
      /updated config/.test(readFileSync(join(root, state, id + ".json"), "utf8"))));
    assert.equal(services().length, 1);
    assert.equal(runLog().length, 2, "neither new job reached the old generation");
    assert.equal(readFileSync(join(jobs,"cli.json"),"utf8"),"{}");

    writeFileSync(join(dir, "release-worker"), "");
    assert.match((await lean.result(ids[0])).text, /^finished existing work/);
    assert.match((await peer.result(waiting)).text, /^PONG/, "keyless localhost model and new agent are usable");
    assert.match((await lean.result(newcomer)).text, /^PONG/);
    const [before, after] = services();
    assert.equal(services().length, 2);
    assert.equal(before.db, after.db);
    assert.equal(alive(before.pid), false);
    assert.deepEqual(runLog().map(r => r.scope), [before.pid, before.pid, after.pid, after.pid]);
    assert.equal(readFileSync(join(jobs,"cli.json"),"utf8"),'{"new":true}');
  } finally {
    writeFileSync(join(dir, "release-worker"), "");
    lean.stop(); peer.stop();
  }
  const last = runLog().at(-1);
  assert.ok(last.args.includes("--server") && !last.args.includes("--standalone"), last.args.join(" "));
  assert.equal(last.configDir, jobs);
  const { plugins, ...installed } = freshConfig;
  assert.deepEqual(JSON.parse(readFileSync(join(jobs, "opencode.json"), "utf8")), { ...installed, compaction: { auto: true } });
  assert.ok(existsSync(join(jobs, "cli.json")), "the other config files come along");
  assert.ok(!existsSync(join(jobs, "service.json")), "the service's password does not");
  assert.equal(readFileSync(join(jobs,"skills","SKILL.md"),"utf8"),"linked skill");
  assert.ok(!existsSync(join(jobs,"skills","cycle")));
  const keep = join(root, "keep-workers.json");
  writeFileSync(keep, JSON.stringify({ magicContextInJobs: true, workers: { w: { runs: "opencode", agent: "deepseek-flash" } } }));
  const kept = new Server("state-kept", { ...env, WORKERS_ALLOW_ANY: "", WORKERS_FILE: keep });
  await kept.result(await kept.run({ prompt: "FAKE:quick" }));
  kept.stop();
  const plain = runLog().at(-1);
  assert.ok(!plain.args.includes("--standalone"), plain.args.join(" "));
  assert.equal(plain.configDir, ocDir, "the user's own config, as before");
});

await test("a capped config drain admits three compatible jobs, keeps a missing model queued, and refreshes at idle", async () => {
  const source = join(root, "capped-source");
  const dir = join(root, "capped-fake");
  const home = join(root, "capped-profile");
  mkdirSync(source);
  const file = join(source, "opencode.json");
  const copied = join(home, "job-service", "config", "opencode.json");
  const manifest = join(home, "job-service", "generation.json");
  writeFileSync(file, "{}");
  const waitMs = 600;
  const env = { FAKE_DIR: dir, FAKE_CONFIG_CATALOG: "1", OPENCODE_CONFIG_DIR: source, WORKERS_HOME: home,
    WORKERS_CONFIG_DRAIN_WAIT_MS: String(waitMs) };
  const a = new Server("capped-a", env), b = new Server("capped-b", env);
  const state = (client, id) => JSON.parse(readFileSync(join(client.env.WORKERS_STATE_DIR, id + ".json"), "utf8"));
  const previous = /using the previous OpenCode config; the update loads once running OpenCode jobs finish/;
  try {
    const first = await a.run({ prompt: "FAKE:gate" });
    await until("the original worker to start", () => state(a, first).session);
    const oldPid = JSON.parse(readFileSync(manifest)).pid;
    const sourceConfig = { providers: { qwen4: { settings: { baseURL: "http://localhost:9/v1" }, models: { local: {} } } } };
    writeFileSync(file, JSON.stringify(sourceConfig));
    const start = Date.now();
    const usesOld = await b.run({ prompt: "FAKE:gate" });
    const needsNew = await a.run({ prompt: "FAKE:quick", model: "qwen4/local", timeout_seconds: 6 });
    await until("a compatible job to start on the old service", () => state(b, usesOld).session);
    assert.ok(state(b, usesOld).running - start >= waitMs, "it waited through the cap");
    assert.match((await b.call("result", { job: usesOld, wait_seconds: 0 })).text, previous);
    assert.match((await a.call("result", { job: needsNew, wait_seconds: 0 })).text,
      /still queued.*model "qwen4\/local" is defined in the updated source/);
    for (const client of [a, b]) {
      const reply = await client.result(await client.run({ prompt: "FAKE:quick" }));
      assert.match(reply.text, /^PONG/);
      assert.match(reply.text, previous);
    }
    // Another save changes the pending hash without reopening the old-copy quota.
    writeFileSync(file, JSON.stringify(sourceConfig, null, 2));
    const afterLimit = await b.run({ prompt: "FAKE:quick" });
    await until("the fallback quota note", () => /reached its fallback limit/.test(state(b, afterLimit).profileNote));
    assert.equal(state(b, afterLimit).status, "queued");
    await b.call("cancel", { job: afterLimit });
    assert.match((await a.result(needsNew)).text, /Timed out waiting.*model "qwen4\/local"/);
    assert.deepEqual(JSON.parse(readFileSync(copied)), {});

    writeFileSync(join(dir, "release-worker"), "");
    assert.match((await a.result(first)).text, /^finished existing work/);
    assert.match((await b.result(usesOld)).text, previous);
    await until("the new copy to be installed without a waiting job", () =>
      JSON.parse(readFileSync(copied)).providers?.qwen4 && !alive(oldPid));
    const fresh = await a.result(await a.run({ prompt: "FAKE:quick", model: "qwen4/local" }));
    assert.match(fresh.text, /^PONG/);
    assert.doesNotMatch(fresh.text, previous);
    assert.notEqual(JSON.parse(readFileSync(manifest)).pid, oldPid);
  } finally {
    if (existsSync(dir)) writeFileSync(join(dir, "release-worker"), "");
    a.stop(); b.stop();
  }
});

await test("unavailable service falls back to standalone with worker DB; sign-in commands and missing-key errors are scoped", async () => {
  const fallback = new Server("fallback", { WORKERS_HOME:join(root,"fallback-profile"), FAKE_NO_SERVICE:"1" });
  assert.match((await fallback.result(await fallback.run({prompt:"FAKE:quick"}))).text,/^PONG/);
  const last = JSON.parse(readFileSync(join(fakeDir,"run.log"),"utf8").trim().split("\n").at(-1));
  assert.ok(last.args.includes("--standalone") && last.db.startsWith(fallback.env.WORKERS_HOME));
  writeFileSync(`${last.db}.missing`,"fake");
  assert.match((await fallback.result(await fallback.run({prompt:"FAKE:quick"}))).text,bridgeBin ? /provider "fake".*workers-bridge(\.exe)?" auth login fake/ : /provider "fake".*bridge-auth.mjs/);
  fallback.stop();
  const srv = new Server("signin", { WORKERS_HOME:join(root,"signin-profile") });
  await srv.rpc("tools/list",{});
  const db = join(srv.env.WORKERS_HOME, "job-service","jobs.db"), helper = join(here,"..","bridge-auth.mjs");
  const auth = (...args) => promisify(execFile)(process.execPath,[helper,...args],{env:srv.env,timeout:15000});
  writeFileSync(`${db}.missing`,"fake");
  const before = readFileSync(join(fakeDir,"run.log"),"utf8");
  const result = await srv.result(await srv.run({prompt:"FAKE:quick"}));
  assert.match(result.text,bridgeBin ? /provider "fake".*Claude Workers › Workers.*workers-bridge(\.exe)?" auth login fake/ : /provider "fake".*Claude Workers › Workers.*bridge-auth.mjs" login fake/);
  assert.equal(readFileSync(join(fakeDir,"run.log"),"utf8"),before);
  assert.deepEqual(JSON.parse((await auth("status")).stdout).providers,[{id:"fake",status:"Missing",key:true,stored:false}]);
  const key = randomBytes(32);
  const sent = execFile(process.execPath,[helper,"key","fake"],{env:srv.env},()=>{});
  sent.stdin.end(key.toString("hex")); key.fill(0);
  assert.equal(await new Promise(done=>sent.on("exit",done)),0);
  assert.match((await auth("status")).stdout,/Signed in/);
  const overrideFile = join(root, "worker-auth-status.json");
  writeFileSync(overrideFile,JSON.stringify({workers:{
    inherited:{runs:"opencode",agent:"deepseek-flash"}, override:{runs:"opencode",agent:"deepseek-flash",model:"openai/gpt"},
    off:{runs:"opencode",disabled:true,model:"other/model"},claude:{runs:"claude",model:"opus"},
  }}));
  const status = await promisify(execFile)(process.execPath,[helper,"status"],{env:{...srv.env, WORKERS_FILE:overrideFile}});
  assert.deepEqual(JSON.parse(status.stdout).providers.map(p=>p.id),["fake","openai"]);
  for (const a of [["list"],["login","fake"],["logout","fake"]]) await auth(...a);
  const actions = readFileSync(join(fakeDir,"auth.log"),"utf8").trim().split("\n").map(x=>JSON.parse(x));
  assert.deepEqual(actions.map(a=>a.action),["list","login","logout"]); assert.ok(actions.every(a=>a.db===db));
  assert.match((await srv.result(await srv.run({prompt:"FAKE:quick"}))).text,/^PONG/);
  const history = `${db}.sessions`, old = {archived:1,updated:1};
  writeFileSync(history,JSON.stringify([{id:"old",time:old},{id:"parent",time:old},
    {id:"child",parentID:"parent",time:{updated:1}},{id:"recent",time:{archived:1,updated:Date.now()}}]));
  assert.match((await auth("prune","30")).stdout,/Removed 1/);
  assert.deepEqual(JSON.parse(readFileSync(history)).map(s=>s.id),["parent","child","recent"]);
  srv.stop();
});

await test("shutdown interrupts all held sessions even with coordinator admission blocked",async()=>{
  const dir=join(root,"close-fake"), home=join(root,"close-profile");
  const srv=new Server("close-state",{FAKE_DIR:dir,WORKERS_HOME:home,FAKE_BUSY_PROGRESS:"1"});
  const lock=join(home,"job-service","admission","test-holder");
  try {
    const ids=await Promise.all(Array.from({length:5},()=>srv.run({prompt:"FAKE:hang:60000"})));
    const sessions=await until("all sessions recorded",()=>{
      const states=ids.map(id=>JSON.parse(readFileSync(join(root,"close-state",id+".json"))));
      return states.every(s=>s.status==="running" && s.session) && states.map(s=>s.session);
    });
    if (!bridgeBin) assert.ok(ids.some(id => id + ".json" === readFileSync(join(dir,"blocked-progress"),"utf8")));
    writeFileSync(lock,JSON.stringify({pid:process.pid,birth:await birth(process.pid),ticket:1}));
    const exit=new Promise(ok=>srv.child.once("exit",ok));
    srv.stop(); await Promise.race([exit,sleep(10000)]);
    assert.equal(srv.child.exitCode,0);
    for (const id of sessions) assert.ok(!existsSync(join(dir,"active",id)),`session ${id} left running`);
  } finally { rmSync(lock,{force:true}); if (srv.child.exitCode===null) srv.child.kill(); }
});
await test("refuses a duplicate resume and routes pre-upgrade leftovers to personal mode",async()=>{
  const dir=join(root,"resume-fake"), state=join(root,"resume-check-state");
  const srv=new Server("resume-check-state",{FAKE_DIR:dir,WORKERS_HOME:join(root,"resume-profile")});
  try {
    const result=await srv.result(await srv.run({prompt:"FAKE:busy:1"}));
    assert.ok(result.isError); assert.equal(readFileSync(join(dir,"run.log"),"utf8").trim().split("\n").length,1);
    const ses="ses_fake999";
    writeFileSync(join(state,"job_old_1.json"),JSON.stringify({id:"job_old_1",owner:process.pid,started:1,running:1,finished:2,status:"failed",session:ses,magicContext:false}));
    assert.match((await srv.result(await srv.run({prompt:"FAKE:quick",session:ses}))).text,/personal database/);
    const active=join(dir,"active",ses); writeFileSync(active,JSON.stringify({scope:"personal"}));
    await srv.call("cancel",{job:"job_old_1"}); assert.ok(!existsSync(active));
  } finally { srv.stop(); }
});

await test("a label becomes the tail of the job id; the job answers to both forms and an unlabelled id is as before", async () => {
  if (!bridgeBin) {
    assert.equal(bridge.labelSlug("Card fixes"), "card-fixes");
    assert.equal(bridge.labelSlug("  --Öğe düzeltme: #2!  "), "oge-duzeltme-2");
    assert.equal(bridge.labelSlug("x".repeat(40) + " y"), "x".repeat(32));
    assert.equal(bridge.labelSlug("a".repeat(31) + " b c"), "a".repeat(31), "no hyphen left at the cut");
    for (const none of ["", "   ", "!!!", undefined, 7, null]) assert.equal(bridge.labelSlug(none), "");
  }
  const srv = new Server("label-state", { FAKE_DIR: join(root, "label-fake"), WORKERS_HOME: join(root, "label-profile") });
  const peer = new Server("label-state", { FAKE_DIR: join(root, "label-fake"), WORKERS_HOME: join(root, "label-profile") });
  try {
    const text = (await srv.call("run", { prompt: "FAKE:hang:4000", label: "Card fixes" })).text;
    const id = /started ([a-z0-9_-]+)/.exec(text)[1];
    assert.match(id, /^job_[a-z0-9]+_1-card-fixes$/);
    const bare = id.replace(/-.*/, "");
    assert.ok(existsSync(join(root, "label-state", id + ".json")), "the state file carries the full id");
    await until("it to run", async () => new RegExp("^" + id + " running", "m").test((await srv.call("list")).text), 30000);
    assert.match((await srv.call("result", { job: bare, wait_seconds: 0 })).text, new RegExp("^" + id + " "), "the bare id finds it, the answer names it in full");
    assert.match((await peer.call("result", { job: bare, wait_seconds: 0 })).text, new RegExp("^" + id + " "), "from another session too");
    assert.match((await srv.call("cancel", { job: bare })).text, new RegExp(id));
    assert.match((await srv.result(id)).text, /cancelled/);
    const plain = await srv.run({ prompt: "FAKE:quick" });
    assert.match(plain, /^job_[a-z0-9]+_2$/);
    assert.match((await srv.result(plain)).text, /^PONG/);
    assert.match(await srv.run({ prompt: "FAKE:quick", label: "?!" }), /^job_[a-z0-9]+_3$/, "a label with nothing usable is no label");
  } finally {
    srv.stop();
    peer.stop();
  }
});

await test("standalone runs overlap when the service cannot start; past the chain limit a newcomer waits instead of failing", async () => {
  const dir = join(root, "par-fake");
  const env = { FAKE_DIR: dir, WORKERS_HOME: join(root, "par-profile"), FAKE_NO_SERVICE: "1" };
  const runs = () => (existsSync(join(dir, "run.log")) ? readFileSync(join(dir, "run.log"), "utf8").trim().split("\n").length : 0);
  const srv = new Server("par-state", env);
  try {
    const a = await srv.run({ prompt: "FAKE:hang:6000" });
    await until("the first standalone run", () => runs() === 1, 30000);
    const refused = await srv.call("message", { job: a, text: "follow up" });
    assert.equal(refused.isError, true);
    assert.match(refused.text, /standalone OpenCode job/);
    const b = await srv.run({ prompt: "FAKE:hang:2000" });
    await until("both runs at once", () => readdirSync(join(dir, "active")).length === 2, 30000);
    const second = await srv.result(b);
    assert.match(second.text, /^woke up/);
    assert.match(second.text, /worker service: Worker service is unavailable while standalone workers run; using standalone for this job\.$/);
    assert.match((await srv.result(a)).text, /^woke up/);
  } finally {
    srv.stop();
  }
  const late = new Server("par-late", { ...env, WORKERS_OPENCODE_STANDALONE_CHAIN_MS: "1" });
  try {
    const a = await late.run({ prompt: "FAKE:hang:5000" });
    await until("its run", () => runs() === 3, 30000);
    const b = await late.run({ prompt: "FAKE:quick" });
    await until("the wait to be noted", () => {
      try {
        return /^Waiting for standalone workers to finish/.test(JSON.parse(readFileSync(join(root, "par-late", b + ".json"), "utf8")).profileNote);
      } catch {
        return false;
      }
    }, 30000);
    assert.equal(runs(), 3, "the newcomer has not started");
    const c = await late.run({ prompt: "FAKE:quick" });
    await sleep(1500);
    assert.match((await late.call("cancel", { job: c })).text, /cancel/i);
    assert.match((await late.result(c)).text, /cancelled/, "a waiting job can be cancelled");
    assert.match((await late.result(b)).text, /^PONG/);
    assert.match((await late.result(a)).text, /^woke up/);
  } finally {
    late.stop();
  }
});

await test("a session no job here remembers is looked up in the database before it is continued, standalone too", async () => {
  const dir = join(root, "get-fake");
  const env = { FAKE_DIR: dir, WORKERS_HOME: join(root, "get-profile"), FAKE_NO_SERVICE: "1" };
  const first = new Server("get-one", env);
  const ses = fakeSession((await first.result(await first.run({ prompt: "FAKE:quick" }))).text);
  first.stop();
  const next = new Server("get-two", env); // another machine state: nothing remembers the session
  try {
    assert.match((await next.result(await next.run({ prompt: "FAKE:quick", session: ses }))).text, new RegExp("^PONG\\n\\n---\\nsession: " + ses));
    assert.match(readFileSync(join(dir, "api.log"), "utf8"), new RegExp("session\\.get " + ses));
    assert.match((await next.result(await next.run({ prompt: "FAKE:quick", session: "ses_fake1" }))).text, /Could not verify this session/);
  } finally {
    next.stop();
  }
  const dir2 = join(root, "get-fake-service");
  const shared = { FAKE_DIR: dir2, WORKERS_HOME: join(root, "get-profile-service") };
  const one = new Server("get-three", shared);
  const ses2 = fakeSession((await one.result(await one.run({ prompt: "FAKE:quick" }))).text);
  one.stop();
  const two = new Server("get-four", shared);
  try {
    assert.match((await two.result(await two.run({ prompt: "FAKE:quick", session: ses2 }))).text, /^PONG/);
    assert.match((await two.result(await two.run({ prompt: "FAKE:quick", session: "ses_fake1" }))).text, /Could not verify this session/);
  } finally {
    two.stop();
  }
});

await test("closing does not wait for an interrupt that hangs: the session stays on its lease", async () => {
  const dir = join(root, "deadline-fake"), home = join(root, "deadline-profile");
  const srv = new Server("deadline-state", { FAKE_DIR: dir, WORKERS_HOME: home, WORKERS_SHUTDOWN_MS: "1500" });
  try {
    const id = await srv.run({ prompt: "FAKE:hang:60000" });
    await until("its session", () => {
      try {
        return JSON.parse(readFileSync(join(root, "deadline-state", id + ".json"))).session;
      } catch {
        return false;
      }
    });
    writeFileSync(join(dir, "interrupt-hangs"), "");
    const exit = new Promise((ok) => srv.child.once("exit", ok));
    const t = Date.now();
    srv.stop();
    await Promise.race([exit, sleep(7000)]);
    assert.equal(srv.child.exitCode, 0);
    assert.ok(Date.now() - t < 5000, "left after " + (Date.now() - t) + " ms");
    const left = readdirSync(join(home, "job-service", "clients")).filter((f) => !f.endsWith(".tmp")).map((f) => JSON.parse(readFileSync(join(home, "job-service", "clients", f), "utf8")));
    assert.ok(left.length === 1 && left[0].pid === null && /^ses_fake/.test(left[0].session), JSON.stringify(left));
  } finally {
    rmSync(join(dir, "interrupt-hangs"), { force: true });
    if (srv.child.exitCode === null) srv.child.kill();
  }
});

// ---- 4.0.0: the old names are gone, and an installation that was not migrated is told so ----
await test("the tool names and variables of before 4.0.0 are not answered or read", async () => {
  const srv = new Server("state-old-names", { OPENCODE_WAIT_SECONDS: "1500", OPENCODE_STATE_DIR: join(root, "state-old-var"), OPENCODE_MAX_CONCURRENT: "1" });
  try {
    await srv.start();
    for (const name of ["opencode_run", "opencode_result", "opencode_cancel", "opencode_list"]) {
      const r = await srv.rpc("tools/call", { name, arguments: {} });
      assert.match(r.error?.message || "", /^unknown tool opencode_/, name);
    }
    const list = (await srv.call("list")).text;
    assert.match(list, /the machine: 0\/10 places held/);
    assert.match(list, /one `result` call waits up to 50 s\.$/);
    assert.equal(existsSync(join(root, "state-old-var")), false, "the old variable names no folder");
  } finally {
    srv.stop();
  }
});

await test("an installation that was not migrated: list says so, run is refused, and the old folder is not read", async () => {
  const home = join(root, "old-home");
  const old = join(home, ".config", "opencode-bridge");
  mkdirSync(old, { recursive: true });
  // a worker list in the old folder, which must not be offered
  writeFileSync(join(old, "workers.json"), JSON.stringify({ workers: { "only-in-old": { runs: "opencode", agent: "x" } } }));
  const srv = new Server("state-unmigrated", { HOME: home, USERPROFILE: home, WORKERS_HOME: undefined, WORKERS_FILE: undefined, WORKERS_ALLOW_ANY: "" });
  try {
    await srv.start();
    const list = (await srv.call("list")).text;
    assert.match(list, bridgeBin ? /^NOT MIGRATED: Pre-4\.0 settings remain in .*migrate them manually/ : /^NOT MIGRATED: This installation has not been migrated to 4\.0\.0/);
    assert.ok(list.includes(old) && !list.includes("only-in-old"), list);
    const r = await srv.call("run", { prompt: "x" });
    assert.equal(r.isError, true);
    assert.match(r.text, bridgeBin ? /^Pre-4\.0 settings remain in .*migrate them manually/s : /^This installation has not been migrated to 4\.0\.0.*Run the setup once/s);
    await srv.rpc("tools/list", {});
    assert.equal(existsSync(join(home, ".config", "claude-workers")), false, "nothing makes the new folder before the setup has moved the old one");
    // once the folder is there (the setup moved it) nothing more is said
    renameSync(old, join(home, ".config", "claude-workers"));
    assert.doesNotMatch((await srv.call("list")).text, /NOT MIGRATED/);
  } finally {
    srv.stop();
  }
});

await nodeTest("the migration from the names of before 4.0.0 (test/migrate.mjs)", async () => {
  const { stdout } = await promisify(execFile)(process.execPath, [join(here, "migrate.mjs")], { timeout: 120000 });
  assert.match(stdout, /migration tests passed/);
});

await nodeTest("the coordination regressions (test/coordination.mjs)", async () => {
  const env = { ...process.env };
  for (const k of ["WORKERS_NO_MAIN", "WORKERS_STATE_DIR", "WORKERS_CLAUDE", "WORKERS_HOME"]) delete env[k];
  const { stdout } = await promisify(execFile)(process.execPath, [join(here, "coordination.mjs")], { env, timeout: 240000 });
  assert.match(stdout, /coordination regression tests passed/);
});

for (const pid of strays) {
  try {
    process.kill(pid);
  } catch {
    // stopped by the test, as it should be
  }
}
await sleep(500);
// Close every fake service even if a different service has already failed.
await test("stop all registered test services", async () => {
  const results = await Promise.allSettled([...serviceHomes].map(stopFakeService));
  const failures = results.filter(r => r.status === "rejected");
  if (failures.length) throw failures[0].reason;
});
process.off("exit", onExit);
await test("remove the bridge test directory", () => {
  removeScratch();
  assert.ok(!existsSync(root), `Test directory remains: ${root}`);
});
console.log(
  failed
    ? `\n${failed} test(s) FAILED`
    : skipped
      ? `\nall ${passed} black-box tests passed (${skipped} skipped (Node only))`
      : "\nall tests passed",
);
process.exit(failed ? 1 : 0);
