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

test("setup.ps1 -Rust passes only --rust and -Node passes only --node without variable shadowing", async (t) => {
  if (process.platform !== "win32") {
    t.skip("Windows PowerShell check");
    return;
  }
  const setupPs1 = fileURLToPath(new URL("../setup.ps1", import.meta.url));
  const scriptText = readFileSync(setupPs1, "utf8");
  // Static check: no local assignment shadowing the [switch]$Node or [switch]$Rust parameters.
  assert.doesNotMatch(scriptText, /\$(?:node|rust)\s*=/i, "setup.ps1 must not assign to $node/$rust");

  // Dynamic check in an isolated PowerShell scope using the real setup.ps1 AST for Install-BundledBridge:
  // stub out filesystem/prerequisite calls and capture exact flags passed to install.mjs.
  const bundleDir = mkdtempSync(join(root, "ps-bundle-"));
  const targetDir = mkdtempSync(join(root, "ps-target-"));
  const fakeClaude = join(bundleDir, "fake-claude.cmd");
  const argsLog = join(bundleDir, "install-args.json");
  writeFileSync(join(bundleDir, "server.mjs"), 'const VERSION = "4.5.1";\n');
  for (const f of [
    "bridge-auth.mjs", "install.mjs", "job-service.mjs", "migrate.mjs",
    "process-identity.mjs", "quota.mjs", "supervisor.mjs", "worker-config.mjs",
    "worker-config-edit.mjs", "workers.mjs", "setup.ps1", "setup.sh",
  ]) {
    writeFileSync(join(bundleDir, f), "// stub\n");
  }
  // Stub install.mjs writes its argv JSON to argsLog.
  writeFileSync(
    join(bundleDir, "install.mjs"),
    `import { writeFileSync } from "node:fs"; writeFileSync(${JSON.stringify(argsLog)}, JSON.stringify(process.argv.slice(2)));\n`,
  );
  // Pre-seed targetDir/.git so Install-BundledBridge skips copying over stub files.
  writeFileSync(join(targetDir, "server.mjs"), 'const VERSION = "4.5.1";\n');
  writeFileSync(join(targetDir, ".git"), "stub\n");
  writeFileSync(fakeClaude, "@echo off\r\necho claude 2.0.0\r\n");

  // Run the real Install-BundledBridge function body extracted via PowerShell AST across all three switch modes.
  const extractAndRun = async (switchExpr) => {
    const psQuote = (s) => `'${s.replaceAll("'", "''")}'`;
    const harnessFile = join(bundleDir, "harness.ps1");
    const psCheck = `
$ErrorActionPreference = 'Stop'
$tokens = $null; $errs = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile(${psQuote(setupPs1)}, [ref]$tokens, [ref]$errs)
if ($errs.Count -gt 0) { throw "Parse errors in setup.ps1: $($errs -join '; ')" }
$fn = $ast.Find({ param($n) $n -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq 'Install-BundledBridge' }, $true)
if (-not $fn) { throw 'Install-BundledBridge not found' }
$header = @'
param([switch]$Bundled, [switch]$UpdateBridge, [switch]$RegisterOnly, [switch]$Rust, [switch]$Node)
$Dir = ${psQuote(targetDir)}
$prereqById = @{ node = @{ Id = 'node' }; claude = @{ Id = 'claude' } }
$findRegistered = ''
function Refresh-Path {}
function Say($m) {}
function Bridge-Version($p) { [version]'4.5.1' }
function Read-Prerequisite($p) {
  if ($p.Id -eq 'node') { return [pscustomobject]@{ Ready = $true; Exe = ${psQuote(process.execPath)} } }
  return [pscustomobject]@{ Ready = $true; Exe = ${psQuote(fakeClaude)} }
}
'@
Set-Content -LiteralPath ${psQuote(harnessFile)} -Value ($header + "\`n" + $fn.Extent.Text + "\`n[void](Install-BundledBridge)\`n") -Encoding UTF8
& ${psQuote(harnessFile)} ${switchExpr}
`;
    rmSync(argsLog, { force: true });
    await execute("powershell.exe", ["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", psCheck]);
    return JSON.parse(readFileSync(argsLog, "utf8"));
  };

  const rustFlags = await extractAndRun("-Bundled -RegisterOnly -Rust");
  assert.ok(rustFlags.includes("--rust"), `expected --rust in ${JSON.stringify(rustFlags)}`);
  assert.ok(!rustFlags.includes("--node"), `unexpected --node with -Rust: ${JSON.stringify(rustFlags)}`);

  const nodeFlags = await extractAndRun("-Bundled -RegisterOnly -Node");
  assert.ok(nodeFlags.includes("--node"), `expected --node in ${JSON.stringify(nodeFlags)}`);
  assert.ok(!nodeFlags.includes("--rust"), `unexpected --rust with -Node: ${JSON.stringify(nodeFlags)}`);

  const defaultFlags = await extractAndRun("-Bundled -RegisterOnly");
  assert.ok(!defaultFlags.includes("--rust"), `unexpected --rust by default: ${JSON.stringify(defaultFlags)}`);
  assert.ok(!defaultFlags.includes("--node"), `unexpected --node by default: ${JSON.stringify(defaultFlags)}`);
});
