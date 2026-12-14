// Tests for the migration to the names of 4.0.0 (migrate.mjs). Run: node test/migrate.mjs (test/test.mjs runs it too).
// Every home here is a folder made for the test: the functions take their folders as arguments, and nothing in
// this file names the real home, the real Claude files or the real temp state folder.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { birth } from "../process-identity.mjs";
import { accountFolders, claudeJsonOf, findMentions, inUse, layout, migrate, migratePermissions, migrateRegistration, moveSettings, renameTools, repath, retireInstall, translateEnv, TOOLS, VARIABLES } from "../migrate.mjs";

const base = mkdtempSync(join(tmpdir(), "workers-migrate-"));
let failed = 0;
async function test(name, fn) {
  try {
    await fn();
    console.log(`ok   ${name}`);
  } catch (e) {
    failed++;
    console.log(`FAIL ${name}\n     ${String(e?.stack || e).split("\n").join("\n     ")}`);
  }
}
const write = (file, value) => {
  mkdirSync(join(file, ".."), { recursive: true });
  writeFileSync(file, typeof value === "string" ? value : JSON.stringify(value, null, 2) + "\n");
};
const read = (file) => JSON.parse(readFileSync(file, "utf8"));
// Every file below a folder with a digest of its content: two of these are equal when nothing was touched.
function tree(dir, out = {}, prefix = "") {
  for (const e of readdirSync(dir, { withFileTypes: true })) {
    const file = join(dir, e.name);
    if (e.isDirectory()) tree(file, out, `${prefix}${e.name}/`);
    else out[prefix + e.name] = createHash("sha1").update(readFileSync(file)).digest("hex");
  }
  return out;
}
const nobody = async () => new Map(); // no process runs from anywhere
const backups = (dir) => readdirSync(dir).filter((f) => f.includes(".bak-"));

// An installation as 3.8.1 left it, in a home of its own: settings, install folder, registrations in two
// accounts and in Claude Desktop, permission rules, prose that names the tools, a project with its own files.
function oldInstallation(name) {
  const home = join(base, name, "home");
  const tmp = join(base, name, "tmp");
  const at = layout(home, tmp);
  const work = join(home, ".claude-accounts", "work", "cli");
  const desktop = join(base, name, "appdata", "Claude", "claude_desktop_config.json");
  const project = join(base, name, "project");
  const oldServer = join(at.oldInstall, "server.mjs");
  write(join(at.oldSettings, "workers.json"), { default: "flash", claudeAccounts: [at.standard, work], claudeWorkersUse: "other", workers: { flash: { runs: "opencode", agent: "deepseek-flash" } } });
  write(join(at.oldSettings, "blocked-models.json"), { blocked: ["deepseek/deepseek-v4-pro"] });
  const service = join(at.oldSettings, "job-service");
  write(join(at.oldSettings, "job-service.json"), {
    version: 1,
    env: { OPENCODE_CONFIG_DIR: join(service, "config"), XDG_STATE_HOME: join(service, "state"), XDG_DATA_HOME: join(service, "data"), OPENCODE_DB: join(service, "jobs.db") },
    registration: join(service, "state", "opencode", "service.json"),
    sourceConfig: join(home, ".config", "opencode"),
    workers: join(at.oldSettings, "workers.json"),
    address: null,
  });
  write(join(service, "generation.json"), { hash: "abc", files: ["opencode.json"], pid: null });
  write(join(service, "config", "opencode.json"), { instructions: [`${at.oldSettings.replaceAll("\\", "/")}/notes.md`], plugin: [join(at.oldInstall, "plugin.js")] });
  write(join(service, "jobs.db"), `SQLite format 3 ${at.oldSettings} is a path a database keeps`);
  write(join(service, "data", "opencode", "auth.json"), { where: at.oldSettings });
  write(oldServer, "// the old server\n");
  write(join(at.oldInstall, "install.mjs"), "// the old installer\n");
  write(join(home, ".claude.json"), {
    numStartups: 7,
    oauthAccount: { accountUuid: "uuid-standard" },
    mcpServers: {
      opencode: { type: "stdio", command: "node", args: [oldServer], env: { OPENCODE_TASKS: "1", OPENCODE_WAIT_SECONDS: "1500", OPENCODE_EXE: "C:/tools/opencode.exe", BRIDGE_WORKERS_FILE: join(at.oldSettings, "workers.json"), OPENCODE_MODEL_EXCLUDE: "-flex$" } },
      other: { type: "http", url: "https://example.com/mcp" },
    },
    projects: {
      [project]: { allowedTools: [], mcpServers: { "deepseek-flash": { command: "node", args: [oldServer], env: { OPENCODE_MODEL: "x/y" } }, keep: { command: "keep" } }, disabledMcpServers: ["opencode", "figma"] },
      [join(base, name, "gone")]: { mcpServers: {} },
    },
  });
  write(join(work, ".claude.json"), { oauthAccount: { accountUuid: "uuid-work" }, mcpServers: { opencode: { type: "stdio", command: "node", args: [oldServer], env: { OPENCODE_MAX_CONCURRENT: "4" } } } });
  write(desktop, { mcpServers: { opencode: { command: "node", args: [oldServer], env: { FLASH_BRIDGE_UPGRADE: "1" } }, "deepseek-flash": { command: "node", args: [oldServer] } }, preferences: { theme: "dark" } });
  // written by hand, with its own spacing: only the names may change
  write(
    join(at.standard, "settings.json"),
    '{\n\t"env": { "MCP_TOOL_TIMEOUT": "1800000" },\n\t"permissions": {\n\t\t"allow": ["mcp__opencode__opencode_run", "mcp__opencode__opencode_result",\n\t\t\t"mcp__opencode", "mcp__opencode__*", "mcp__opencode-other__opencode_run", "mcp__opencode_two", "Bash(npm test*)"],\n\t\t"deny":   ["mcp__opencode__opencode_cancel"]\n\t},\n\t"hooks": { "PreToolUse": [{ "matcher": "mcp__opencode__opencode_list|Bash", "hooks": [] }] }\n}\n',
  );
  write(join(at.standard, "settings.local.json"), { permissions: { allow: ["Read", "mcp__opencode__opencode_list"] } });
  write(join(at.standard, "CLAUDE.md"), "# Mine\n\nHand hands-on work to a worker with `opencode_run`.\nNothing here.\nWait with mcp__opencode__opencode_result, once.\n");
  write(join(at.standard, "commands", "delegate.md"), "Run opencode_run for $ARGUMENTS\n");
  write(join(work, "settings.json"), { permissions: { allow: ["mcp__opencode__opencode_run"] } });
  write(join(work, "settings.local.json"), { permissions: { allow: ["Read"] } });
  write(join(project, ".claude", "settings.local.json"), { permissions: { allow: ["mcp__opencode__opencode_run"] } });
  write(join(project, ".mcp.json"), { mcpServers: { opencode: { command: "node", args: [oldServer] } } });
  // the old state folder: one job long finished, one whose server is gone
  write(join(at.oldStates[0], "job_abc_1.json"), JSON.stringify({ id: "job_abc_1", owner: 1, status: "done" }));
  write(join(at.oldStates[0], "job_abc_2.json"), JSON.stringify({ id: "job_abc_2", owner: 2 ** 22 + 12345, status: "running", instance: "feed" }));
  // the new install folder, as the setup script has just made it
  write(join(at.install, "server.mjs"), "// the new server\n");
  return { home, tmp, at, work, desktop, project, oldServer, here: at.install, node: "node-exe", processes: nobody, stamp: "STAMP" };
}
const run = (o, more = {}) => migrate({ home: o.home, tmp: o.tmp, here: o.here, node: o.node, desktop: o.desktop, processes: o.processes, stamp: o.stamp, ...more });

await test("the name table: tools with and without the server, other servers left alone, variables, paths", () => {
  assert.equal(renameTools('"mcp__opencode__opencode_run", "mcp__opencode__opencode_result"'), '"mcp__workers__run", "mcp__workers__result"');
  assert.equal(renameTools("mcp__opencode__opencode_cancel|mcp__opencode__opencode_list"), "mcp__workers__cancel|mcp__workers__list");
  assert.equal(renameTools('"mcp__opencode" "mcp__opencode__*" mcp__opencode'), '"mcp__workers" "mcp__workers__*" mcp__workers');
  for (const other of ["mcp__opencode-other__opencode_run", "mcp__opencode_two", "mcp__opencodex", "xmcp__opencode", "opencode_run"]) assert.equal(renameTools(other), other);
  assert.deepEqual(Object.values(TOOLS), ["run", "result", "cancel", "list"]);
  for (const [from, to] of Object.entries(VARIABLES)) assert.ok(!from.startsWith("WORKERS_") && to.startsWith("WORKERS_"), `${from} -> ${to}`);
  assert.equal(new Set(Object.values(VARIABLES)).size, Object.keys(VARIABLES).length, "no two old variables share a new name");
  for (const kept of ["OPENCODE_EXE", "OPENCODE_CONFIG_DIR", "OPENCODE_DB", "OPENCODE_PASSWORD", "OPENCODE_SERVER_PASSWORD", "CLAUDE_EXE", "CODEX_EXE", "CODEX_HOME", "CLAUDE_CONFIG_DIR", "STUDIO_WORKER_AUTH_HELPER", "XDG_STATE_HOME"])
    assert.equal(VARIABLES[kept], undefined, `${kept} keeps its name`);
  const pairs = [[join(base, "a", "opencode-bridge"), join(base, "a", "claude-workers")]];
  assert.deepEqual(translateEnv({ OPENCODE_TASKS: "1", BRIDGE_JOB_HOME: pairs[0][0], OPENCODE_EXE: "x", MY_OWN: "y", BRIDGE_WORKERS_FILE: join(pairs[0][0], "workers.json") }, pairs), {
    WORKERS_TASKS: "1",
    WORKERS_HOME: pairs[0][1],
    OPENCODE_EXE: "x",
    MY_OWN: "y",
    WORKERS_FILE: join(pairs[0][1], "workers.json"),
  });
  // a folder is moved in every spelling a file may hold, and a folder whose name only begins like it is not
  const from = pairs[0][0];
  const to = pairs[0][1];
  assert.equal(repath(JSON.stringify({ a: join(from, "x.json"), b: `${from}-backup`, c: from }), pairs), JSON.stringify({ a: join(to, "x.json"), b: `${from}-backup`, c: to }));
  assert.equal(repath(`${from.replaceAll("\\", "/")}/x`, pairs), `${to.replaceAll("\\", "/")}/x`);
});

await test("the server's files hold no old name, and the bridge reference table is the migration's table", () => {
  const root = new URL("../", import.meta.url);
  const text = (name) => readFileSync(new URL(name, root), "utf8");
  const guide = text("docs/bridge.md");
  // Settings added after the migration are documented under their current names.
  const currentOnly = ["WORKERS_CONFIG_DRAIN_WAIT_MS", "WORKERS_MIN_FREE_MB"];
  const old = new RegExp(`\\b(${[...Object.keys(VARIABLES), ...Object.keys(TOOLS)].join("|")})\\b|mcp__opencode|BRIDGE_|opencode-agent|claude-flash-bridge`);
  for (const file of ["server.mjs", "job-service.mjs", "process-identity.mjs", "bridge-auth.mjs", "supervisor.mjs", "worker-config.mjs"]) {
    const lines = text(file).split("\n");
    lines.forEach((line, i) => assert.doesNotMatch(line, old, `${file}:${i + 1}`));
    // the one mention of the old settings folder is the notice in job-service.mjs, which only looks whether it is there
    const folder = lines.filter((l) => l.includes("opencode-bridge")).length;
    assert.equal(folder, file === "job-service.mjs" ? 2 : 0, `${file} names the old settings folder ${folder} times`);
    // every variable of the bridge that these files read has a row in the table
    for (const [name] of text(file).matchAll(/\bWORKERS_[A-Z_]+\b/g))
      assert.ok(Object.values(VARIABLES).includes(name) || currentOnly.includes(name) || name === "WORKERS_PROVIDER_",
        `${file}: ${name} is missing from the migration table or the current settings list`);
  }
  for (const name of currentOnly) assert.ok(guide.includes(`\`${name}\``), `docs/bridge.md: ${name}`);
  for (const [from, to] of Object.entries(VARIABLES)) assert.ok(guide.includes(`| \`${from}\` | \`${to}\` |`), `docs/bridge.md: ${from} -> ${to}`);
  for (const [from, to] of Object.entries(TOOLS)) assert.ok(guide.includes(`\`${from}\``) && guide.includes(`\`mcp__workers__${to}\``), `docs/bridge.md: ${from}`);
});

const full = oldInstallation("full");
await test("a full old layout is migrated: settings moved, registrations and rules renamed in every account, backups written", async () => {
  const { at, home, work, desktop, project } = full;
  const r = await run(full, { env: { OPENCODE_EXE: "D:/oc/opencode.exe" } });
  assert.equal(r.refused, undefined);
  assert.equal(r.server, join(at.install, "server.mjs"));

  // 2. the settings folder, and the paths inside its files
  assert.equal(existsSync(at.oldSettings), false);
  assert.equal(read(join(at.settings, "workers.json")).default, "flash");
  const contract = read(join(at.settings, "job-service.json"));
  assert.equal(contract.workers, join(at.settings, "workers.json"));
  assert.equal(contract.env.OPENCODE_DB, join(at.settings, "job-service", "jobs.db"));
  assert.equal(contract.sourceConfig, join(home, ".config", "opencode"), "a path elsewhere stays");
  const generated = read(join(at.settings, "job-service", "config", "opencode.json"));
  assert.deepEqual(generated, { instructions: [`${at.settings.replaceAll("\\", "/")}/notes.md`], plugin: [join(at.install, "plugin.js")] });
  assert.ok(readFileSync(join(at.settings, "job-service", "jobs.db"), "utf8").includes(at.oldSettings), "a database is not edited");
  assert.equal(read(join(at.settings, "job-service", "data", "opencode", "auth.json")).where, at.oldSettings, "nor is the service's data");

  // 4. the standard account
  const c = read(join(home, ".claude.json"));
  assert.deepEqual(Object.keys(c.mcpServers), ["other", "workers"]);
  assert.deepEqual(c.mcpServers.workers, {
    type: "stdio",
    command: "node-exe",
    args: [join(at.install, "server.mjs")],
    env: { WORKERS_TASKS: "1", WORKERS_WAIT_SECONDS: "1500", OPENCODE_EXE: "D:/oc/opencode.exe", WORKERS_FILE: join(at.settings, "workers.json"), WORKERS_OPENCODE_MODEL_EXCLUDE: "-flex$" },
  });
  assert.deepEqual(c.projects[project], { allowedTools: [], mcpServers: { keep: { command: "keep" } }, disabledMcpServers: ["workers", "figma"] });
  assert.equal(c.numStartups, 7);
  assert.equal(c.oauthAccount.accountUuid, "uuid-standard");
  assert.equal(read(join(home, ".claude.json.bak-STAMP")).mcpServers.opencode.env.OPENCODE_TASKS, "1", "the backup is the file as it was");
  // the account of `claudeAccounts`, which has its own file
  const w = read(join(work, ".claude.json"));
  assert.deepEqual(w.mcpServers, { workers: { type: "stdio", command: "node-exe", args: [join(at.install, "server.mjs")], env: { WORKERS_MAX_CONCURRENT: "4", OPENCODE_EXE: "D:/oc/opencode.exe" } } });
  assert.ok(existsSync(join(work, ".claude.json.bak-STAMP")));
  assert.deepEqual(r.accounts, [at.standard, work]);
  // Claude Desktop
  const d = read(desktop);
  assert.deepEqual(d, { mcpServers: { workers: { command: "node-exe", args: [join(at.install, "server.mjs")], env: { WORKERS_UPGRADE: "1", OPENCODE_EXE: "D:/oc/opencode.exe" } } }, preferences: { theme: "dark" } });
  assert.ok(existsSync(`${desktop}.bak-STAMP`));

  // 5. the rules: the names change and nothing else does
  const text = readFileSync(join(at.standard, "settings.json"), "utf8");
  assert.equal(
    text,
    '{\n\t"env": { "MCP_TOOL_TIMEOUT": "1800000" },\n\t"permissions": {\n\t\t"allow": ["mcp__workers__run", "mcp__workers__result",\n\t\t\t"mcp__workers", "mcp__workers__*", "mcp__opencode-other__opencode_run", "mcp__opencode_two", "Bash(npm test*)"],\n\t\t"deny":   ["mcp__workers__cancel"]\n\t},\n\t"hooks": { "PreToolUse": [{ "matcher": "mcp__workers__list|Bash", "hooks": [] }] }\n}\n',
  );
  assert.ok(readFileSync(join(at.standard, "settings.json.bak-STAMP"), "utf8").includes("mcp__opencode__opencode_run"));
  assert.deepEqual(read(join(at.standard, "settings.local.json")), { permissions: { allow: ["Read", "mcp__workers__list"] } });
  assert.deepEqual(read(join(work, "settings.json")), { permissions: { allow: ["mcp__workers__run"] } });
  assert.deepEqual(backups(work).sort(), [".claude.json.bak-STAMP", "settings.json.bak-STAMP"], "a file with nothing to rename gets no backup");
  // the user's prose and the project's files are reported with their lines, and not edited
  assert.ok(readFileSync(join(at.standard, "CLAUDE.md"), "utf8").includes("`opencode_run`"));
  assert.deepEqual(read(join(project, ".claude", "settings.local.json")), { permissions: { allow: ["mcp__opencode__opencode_run"] } });
  const s = r.summary.join("\n");
  assert.ok(s.includes(`${join(at.standard, "CLAUDE.md")} names the old tools and was not edited:\n    line 3: Hand hands-on work to a worker with \`opencode_run\`.\n    line 5: Wait with mcp__opencode__opencode_result, once.`), s);
  assert.ok(s.includes(join(at.standard, "commands", "delegate.md")) && s.includes(join(project, ".claude", "settings.local.json")), s);
  assert.ok(s.includes(`${join(project, ".mcp.json")} names the old tools and was not edited:\n    registers the server under its old name`), s);

  // 3. the old install folder: nothing runs from it
  assert.equal(existsSync(at.oldInstall), false);
  // 6. the summary
  assert.match(s, /^Moved:\n/);
  assert.ok(s.includes(`${at.oldSettings} -> ${at.settings}`) && s.includes(`${at.oldInstall} removed`), s);
  assert.ok(s.includes('removed "opencode" (user scope), "deepseek-flash" (local scope of ') && s.includes("carried over WORKERS_TASKS, WORKERS_WAIT_SECONDS, OPENCODE_EXE, WORKERS_FILE, WORKERS_OPENCODE_MODEL_EXCLUDE"), s);
  assert.ok(s.includes('had its own variables (OPENCODE_MODEL); they are not carried over') && !s.includes("x/y"), "a project entry's variables are named, never shown");
  assert.match(s, /For you to do:\n  restart every Claude Code session and fully quit and reopen Claude Desktop/);
  // the old state folder is a record: it is neither moved nor needed
  assert.ok(existsSync(join(at.oldStates[0], "job_abc_1.json")));
});

await test("a second run changes nothing", async () => {
  const before = tree(join(base, "full"));
  const r = await run(full, { env: { OPENCODE_EXE: "D:/oc/opencode.exe" }, stamp: "SECOND" });
  assert.deepEqual(tree(join(base, "full")), before);
  assert.equal(r.refused, undefined);
  assert.ok(!r.summary.some((l) => /^(Moved|Changed):/.test(l)), r.summary.join("\n"));
  assert.ok(!r.summary.join("\n").includes("restart every"), "nothing changed, so nothing to restart");
  assert.deepEqual(r.registered, [join(full.home, ".claude.json"), join(full.work, ".claude.json"), full.desktop]);
});

await test("both settings folders exist: neither is changed, and the summary says so", async () => {
  const o = oldInstallation("both");
  write(join(o.at.settings, "workers.json"), { workers: { mine: { runs: "claude" } } });
  const before = [tree(o.at.oldSettings), tree(o.at.settings)];
  const r = await run(o);
  assert.deepEqual([tree(o.at.oldSettings), tree(o.at.settings)], before);
  assert.ok(r.summary.join("\n").includes(`${o.at.oldSettings}: ${o.at.settings} exists too, so nothing was moved and neither folder was changed`), r.summary.join("\n"));
  // the accounts are those of the new folder's worker list: the old one is not read
  assert.deepEqual(r.accounts, [o.at.standard]);
  assert.equal(read(join(o.home, ".claude.json")).mcpServers.workers.env.WORKERS_TASKS, "1", "the registrations are still moved");
  assert.ok(read(join(o.work, ".claude.json")).mcpServers.opencode, "an account the new list does not name is not touched");
  assert.deepEqual(moveSettings({ from: join(base, "nowhere"), to: join(base, "nowhere-new") }), { state: "none", rewritten: [] });
});

await test("refused while a live owner holds a job, changing nothing; a dead or stale owner does not hold it", async () => {
  const o = oldInstallation("job");
  const state = o.at.oldStates[0];
  const job = (more) => write(join(state, "job_live_1.json"), JSON.stringify({ id: "job_live_1", owner: process.pid, status: "running", instance: "token", ...more }));
  job();
  write(join(state, "instances", String(process.pid)), "token");
  const before = tree(join(base, "job"));
  const r = await run(o);
  assert.deepEqual(r.refused, [`job job_live_1 is running (its server, process ${process.pid}, is alive)`]);
  assert.equal(r.summary, undefined);
  assert.deepEqual(tree(join(base, "job")), before, "a refusal changes nothing");
  job({ status: "queued" });
  assert.match((await run(o)).refused[0], /^job job_live_1 is queued/);
  // the same process id under another server's token, a server that stopped touching its token, a finished job
  job({ instance: "another" });
  assert.deepEqual(await inUse({ states: [state] }), []);
  job();
  const long = new Date(Date.now() - 120000);
  utimesSync(join(state, "instances", String(process.pid)), long, long);
  assert.deepEqual(await inUse({ states: [state] }), []);
  write(join(state, "instances", String(process.pid)), "token");
  job({ status: "done" });
  assert.deepEqual(await inUse({ states: [state] }), []);
  // a job of a server from before the tokens is judged by its process id, and only while its file is recent
  job({ instance: undefined });
  assert.equal((await inUse({ states: [state] })).length, 1);
  const old = new Date(Date.now() - 30 * 3600 * 1000);
  utimesSync(join(state, "job_live_1.json"), old, old);
  assert.deepEqual(await inUse({ states: [state] }), []);
  // a state folder named by the old registration (OPENCODE_STATE_DIR) is looked at too
  const custom = join(base, "job", "custom-state");
  write(join(custom, "job_live_2.json"), JSON.stringify({ id: "job_live_2", owner: process.pid, status: "running" }));
  const c = read(join(o.home, ".claude.json"));
  c.mcpServers.opencode.env.OPENCODE_STATE_DIR = custom;
  write(join(o.home, ".claude.json"), c);
  assert.deepEqual((await run(o)).refused, [`job job_live_2 is running (its server, process ${process.pid}, is alive)`]);
});

await test("refused while the old worker service, a user of its profile or its supervisor is alive; WORKERS_MIGRATE_FORCE goes on", async () => {
  const o = oldInstallation("service");
  const service = join(o.at.oldSettings, "job-service");
  const me = { pid: process.pid, birth: await birth(process.pid) };
  write(join(service, "generation.json"), { hash: "abc", files: [], ...me, port: 1 });
  assert.deepEqual((await run(o)).refused, [`the worker service of the old installation is running (process ${process.pid})`]);
  // the same process id with another creation time is another process
  write(join(service, "generation.json"), { hash: "abc", files: [], pid: process.pid, birth: "1" });
  assert.deepEqual(await inUse({ settings: [o.at.oldSettings] }), []);
  write(join(service, "generation.json"), { hash: "abc", files: [], pid: null, launch: "tok", requested: Date.now() });
  assert.deepEqual(await inUse({ settings: [o.at.oldSettings] }), ["the worker service of the old installation is being started"]);
  write(join(service, "generation.json"), { hash: "abc", files: [], pid: null });
  write(join(service, "clients", `${process.pid}-x-service`), JSON.stringify(me));
  write(join(service, "clients", "77-y-private"), JSON.stringify({ pid: null, child: me }));
  write(join(service, "clients", "78-z-service"), JSON.stringify({ pid: process.pid, birth: "1" }));
  assert.equal((await inUse({ settings: [o.at.oldSettings] })).length, 2);
  rmSync(join(service, "clients"), { recursive: true });
  // a supervisor is known by its command line: the old install folder, or the folder the old registration names
  const supervisor = async () => new Map([[4242, `node "${join(o.at.oldInstall, "supervisor.mjs")}" tok`], [4243, `node "${join(o.at.install, "supervisor.mjs")}" tok`], [4244, `node "${join(o.at.oldInstall, "server.mjs")}"`]]);
  const before = tree(join(base, "service"));
  const r = await run({ ...o, processes: supervisor });
  assert.deepEqual(r.refused, ["the supervisor of the old installation's worker service is running (process 4242)"]);
  assert.deepEqual(tree(join(base, "service")), before);
  const forced = await run({ ...o, processes: supervisor }, { force: true });
  assert.equal(forced.refused, undefined);
  assert.ok(existsSync(o.at.settings) && !existsSync(o.at.oldSettings));
  const s = forced.summary.join("\n");
  assert.ok(s.includes("the old installation was in use and WORKERS_MIGRATE_FORCE went on anyway: the supervisor"), s);
  // 3. the old install folder is left while something runs from it, and the summary says which processes
  assert.ok(existsSync(o.at.oldInstall));
  assert.ok(s.includes(`${o.at.oldInstall}: processes 4242, 4244 still run from it`), s);
  assert.ok(s.includes("2 processes of the old installation still run (4242, 4244): close or restart the Claude sessions they belong to"), s);
  // nothing runs from it any more: the next run removes it
  const again = await run(o);
  assert.equal(existsSync(o.at.oldInstall), false);
  assert.ok(again.summary.join("\n").includes(`${o.at.oldInstall} removed`));
});

await test("run from the old install folder: the bridge is copied to the new one and registered there", async () => {
  const o = oldInstallation("from-old");
  rmSync(o.at.install, { recursive: true });
  const r = await run({ ...o, here: o.at.oldInstall });
  assert.equal(r.server, join(o.at.install, "server.mjs"));
  assert.equal(readFileSync(r.server, "utf8"), "// the old server\n");
  assert.deepEqual(read(join(o.home, ".claude.json")).mcpServers.workers.args, [r.server]);
  assert.ok(existsSync(o.at.oldInstall));
  assert.ok(r.summary.join("\n").includes(`${o.at.oldInstall}: this setup ran from it`), r.summary.join("\n"));
  assert.deepEqual(await retireInstall({ dir: join(base, "no-such-folder"), here: o.at.install, processes: nobody }), { state: "none" });
});

await test("a bridge registered elsewhere (a clone of one's own) is registered where it is, and its folder is never removed", async () => {
  const o = oldInstallation("custom");
  const clone = join(base, "custom", "clone");
  write(join(clone, "server.mjs"), "// a clone\n");
  const c = read(join(o.home, ".claude.json"));
  c.mcpServers.opencode.args = [join(clone, "server.mjs")];
  write(join(o.home, ".claude.json"), c);
  const r = await run({ ...o, here: clone });
  assert.equal(r.server, join(clone, "server.mjs"));
  assert.deepEqual(read(join(o.home, ".claude.json")).mcpServers.workers.args, [join(clone, "server.mjs")]);
  assert.ok(existsSync(clone));
});

await test("the pieces by themselves: a fresh home, a broken file, a Desktop without a config file, an account listed twice", async () => {
  const dir = join(base, "pieces");
  // nothing of Claude's is there: nothing is made, nothing fails
  const empty = await migrate({ home: join(dir, "empty-home"), tmp: join(dir, "empty-tmp"), here: join(dir, "bridge"), desktop: join(dir, "no-claude", "claude_desktop_config.json"), processes: nobody, stamp: "S" });
  assert.deepEqual(empty, { summary: [], server: join(dir, "bridge", "server.mjs"), registered: [], accounts: [join(dir, "empty-home", ".claude")] });
  assert.equal(existsSync(join(dir, "empty-home")), false);
  // a file that is no JSON is left alone and named
  write(join(dir, "broken.json"), "{ not json");
  assert.ok(migrateRegistration(join(dir, "broken.json"), { node: "n", server: "s", stamp: "S" }).error);
  assert.equal(readFileSync(join(dir, "broken.json"), "utf8"), "{ not json");
  // Claude Desktop is installed (its folder is there) and has no config file yet
  mkdirSync(join(dir, "Claude"), { recursive: true });
  const fresh = migrateRegistration(join(dir, "Claude", "claude_desktop_config.json"), { node: "n", server: "s", stamp: "S", desktop: true });
  assert.equal(fresh.changed, true);
  assert.deepEqual(read(join(dir, "Claude", "claude_desktop_config.json")), { mcpServers: { workers: { command: "n", args: ["s"], env: {} } } });
  // variables set on "workers" since win over what an old entry carried
  write(join(dir, "mixed.json"), { mcpServers: { opencode: { env: { OPENCODE_TASKS: "1", OPENCODE_KEEP_DAYS: "9" } }, workers: { type: "stdio", command: "old", args: ["old"], env: { WORKERS_TASKS: "0" } } } });
  migrateRegistration(join(dir, "mixed.json"), { node: "n", server: "s", stamp: "S" });
  assert.deepEqual(read(join(dir, "mixed.json")).mcpServers, { workers: { type: "stdio", command: "n", args: ["s"], env: { WORKERS_KEEP_DAYS: "9", WORKERS_TASKS: "0" } } });
  // the standard folder's file lies beside it, any other folder's inside it; a folder is taken once
  const standard = join(dir, "home", ".claude");
  assert.equal(claudeJsonOf(standard, standard), join(dir, "home", ".claude.json"));
  assert.equal(claudeJsonOf(join(dir, "acc"), standard), join(dir, "acc", ".claude.json"));
  write(join(dir, "workers.json"), { claudeAccounts: [standard, join(dir, "acc"), join(dir, "acc"), 7, ""] });
  assert.deepEqual(accountFolders(standard, join(dir, "workers.json")), [standard, join(dir, "acc")]);
  assert.deepEqual(accountFolders(standard, join(dir, "no-workers.json")), [standard]);
  // a worker list that a registration names (under the variable's old name) is asked for its accounts too
  const acc = join(dir, "named", "account");
  write(join(dir, "named", "list.json"), { claudeAccounts: [acc] });
  write(join(acc, ".claude.json"), { mcpServers: { opencode: { command: "node", args: ["x/server.mjs"] } } });
  write(join(dir, "named", "home", ".claude.json"), { mcpServers: { opencode: { command: "node", args: ["x/server.mjs"], env: { BRIDGE_WORKERS_FILE: join(dir, "named", "list.json") } } } });
  const named = await migrate({ home: join(dir, "named", "home"), tmp: join(dir, "named", "tmp"), here: join(dir, "bridge"), node: "n", processes: nobody, stamp: "S" });
  assert.deepEqual(named.accounts, [join(dir, "named", "home", ".claude"), acc]);
  assert.deepEqual(Object.keys(read(join(acc, ".claude.json")).mcpServers), ["workers"]);
  assert.equal(read(join(dir, "named", "home", ".claude.json")).mcpServers.workers.env.WORKERS_FILE, join(dir, "named", "list.json"));
  assert.deepEqual(migratePermissions(join(dir, "acc"), "S"), []);
  assert.deepEqual(findMentions([join(dir, "nothing.md")]), []);
});

try {
  rmSync(base, { recursive: true, force: true });
} catch {
  // the temp folder is cleaned by the system
}
console.log(failed ? `\n${failed} migration test(s) FAILED` : "\nmigration tests passed");
process.exit(failed ? 1 : 0);
