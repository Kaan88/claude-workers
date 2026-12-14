import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test } from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

const execute = promisify(execFile);
const installer = fileURLToPath(new URL("../install.mjs", import.meta.url));
const root = mkdtempSync(join(tmpdir(), "workers-install-rust-"));
after(() => rmSync(root, { recursive: true, force: true }));

const rustBinName = process.platform === "win32" ? "workers-bridge.exe" : "workers-bridge";

function setupProfile({ withRustBin = true } = {}) {
  const home = mkdtempSync(join(root, "home-"));
  const bridgeDir = mkdtempSync(join(root, "bridge-"));
  writeFileSync(join(bridgeDir, "server.mjs"), "// stub\n");
  if (withRustBin) {
    writeFileSync(join(bridgeDir, rustBinName), "stub");
  }
  const claudeJson = join(home, ".claude.json");
  writeFileSync(
    claudeJson,
    JSON.stringify({
      mcpServers: {
        workers: {
          type: "stdio",
          command: process.execPath,
          args: [join(bridgeDir, "server.mjs")],
          env: { WORKERS_TASKS: "1" },
        },
      },
    }),
  );
  const env = {
    ...process.env,
    HOME: home,
    USERPROFILE: home,
    APPDATA: join(home, "appdata"),
    LOCALAPPDATA: join(home, "localappdata"),
    OPENCODE_EXE: "",
    WORKERS_USE_RUST: "",
  };
  const run = (...extra) =>
    execute(process.execPath, [installer, "--register-only", "--bridge-dir", bridgeDir, ...extra], { env });
  const readWorkers = () => JSON.parse(readFileSync(claudeJson, "utf8")).mcpServers.workers;
  return { home, bridgeDir, claudeJson, env, run, readWorkers };
}

test("install.mjs --rust registers workers-bridge and --node switches back while preserving env", async () => {
  const p = setupProfile();

  // Default stays Node
  await p.run();
  let entry = p.readWorkers();
  assert.equal(entry.command, process.execPath);
  assert.deepEqual(entry.args, [join(p.bridgeDir, "server.mjs")]);
  assert.equal(entry.env.WORKERS_TASKS, "1");

  // --rust switches to workers-bridge with empty args and keeps WORKERS_TASKS=1
  await p.run("--rust");
  entry = p.readWorkers();
  assert.equal(entry.command, join(p.bridgeDir, rustBinName));
  assert.deepEqual(entry.args, []);
  assert.equal(entry.env.WORKERS_TASKS, "1");

  // --node switches back to Node and keeps WORKERS_TASKS=1
  await p.run("--node");
  entry = p.readWorkers();
  assert.equal(entry.command, process.execPath);
  assert.deepEqual(entry.args, [join(p.bridgeDir, "server.mjs")]);
  assert.equal(entry.env.WORKERS_TASKS, "1");
});

test("install.mjs respects WORKERS_USE_RUST=1 and lets --node override it", async () => {
  const p = setupProfile();
  p.env.WORKERS_USE_RUST = "1";

  await p.run();
  assert.equal(p.readWorkers().command, join(p.bridgeDir, rustBinName));
  assert.deepEqual(p.readWorkers().args, []);

  await p.run("--node");
  assert.equal(p.readWorkers().command, process.execPath);
  assert.deepEqual(p.readWorkers().args, [join(p.bridgeDir, "server.mjs")]);
});

test("install.mjs rejects conflicting flags and missing Rust binary", async () => {
  const p = setupProfile({ withRustBin: false });
  const before = readFileSync(p.claudeJson, "utf8");

  await assert.rejects(p.run("--rust", "--node"), { stderr: /not both/ });
  await assert.rejects(p.run("--rust"), { stderr: /Rust bridge binary not found/ });
  assert.equal(readFileSync(p.claudeJson, "utf8"), before);
});
