import assert from "node:assert/strict";
import { execFile, execFileSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { after, test } from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

const execute = promisify(execFile);
const repoRoot = fileURLToPath(new URL("..", import.meta.url));
// The bridge writes resolved paths; the temp folder can be a link (macOS) or a short name (Windows runners).
const root = realpathSync.native(mkdtempSync(join(tmpdir(), "workers-install-rust-")));
after(() => rmSync(root, { recursive: true, force: true }));

const rustBinName = process.platform === "win32" ? "workers-bridge.exe" : "workers-bridge";

function resolveBridgeBin() {
  if (process.env.WORKERS_BRIDGE_BIN) return resolve(process.env.WORKERS_BRIDGE_BIN);
  const localCandidates = [
    join(repoRoot, "bridge", "target", "release", rustBinName),
    join(repoRoot, "bridge", "target", "debug", rustBinName),
  ];
  for (const c of localCandidates) if (existsSync(c)) return c;
  try {
    const meta = JSON.parse(
      execFileSync("cargo", ["metadata", "--manifest-path", join(repoRoot, "bridge", "Cargo.toml"), "--format-version", "1", "--no-deps"], {
        encoding: "utf8",
      }),
    );
    for (const profile of ["release", "debug"]) {
      const c = join(meta.target_directory, profile, rustBinName);
      if (existsSync(c)) return c;
    }
  } catch {
    // fall through
  }
  throw new Error("workers-bridge binary not found. Build bridge/ or set WORKERS_BRIDGE_BIN.");
}

const bridgeBin = resolveBridgeBin();

function expectedBridgeVersion() {
  const cargoToml = readFileSync(join(repoRoot, "bridge", "Cargo.toml"), "utf8");
  const match = cargoToml.match(/^version\s*=\s*"([^"]+)"/m);
  assert.ok(match, "bridge/Cargo.toml must have a version");
  return match[1];
}

function setupProfile({ withClaudeJson = true, withDesktopDir = true } = {}) {
  const home = mkdtempSync(join(root, "home-"));
  const appdata = join(home, "appdata");
  const localappdata = join(home, "localappdata");
  const desktopFile =
    process.platform === "win32"
      ? join(appdata, "Claude", "claude_desktop_config.json")
      : process.platform === "darwin"
        ? join(home, "Library", "Application Support", "Claude", "claude_desktop_config.json")
        : join(home, ".config", "Claude", "claude_desktop_config.json");
  if (withDesktopDir) mkdirSync(dirname(desktopFile), { recursive: true });

  const claudeJson = join(home, ".claude.json");
  if (withClaudeJson) {
    writeFileSync(
      claudeJson,
      JSON.stringify({
        mcpServers: {
          keep: { type: "stdio", command: "other-mcp", args: [] },
          workers: {
            type: "stdio",
            command: process.execPath,
            args: [join(home, ".claude", "mcp-servers", "workers", "server.mjs")],
            env: { WORKERS_TASKS: "1", WORKERS_WAIT_SECONDS: "120" },
          },
        },
      }),
    );
  }

  const env = {
    ...process.env,
    HOME: home,
    USERPROFILE: home,
    APPDATA: appdata,
    LOCALAPPDATA: localappdata,
    ProgramFiles: join(home, "programfiles"),
    PATH: "",
    OPENCODE_EXE: "",
    OPENCODE_GUI_CONFIG: join(home, "opencode", "opencode.json"),
    CLAUDE_EXE: "",
    WORKERS_HOME: "",
    WORKERS_FILE: "",
    WORKERS_SETUP_PERSISTENT_PATH: "",
  };

  const run = (...args) => execute(bridgeBin, args, { env });
  return { home, claudeJson, desktopFile, env, run };
}

test("workers-bridge --version prints Cargo.toml version", async () => {
  const { stdout } = await execute(bridgeBin, ["--version"]);
  assert.equal(stdout.trim(), `workers-bridge ${expectedBridgeVersion()}`);
});

test("workers-bridge install upgrades 0.5.x Node registration across accounts and Claude Desktop while preserving env and workers.json", async () => {
  const p = setupProfile();
  const workAccount = join(p.home, ".claude-accounts", "work");
  mkdirSync(workAccount, { recursive: true });
  const workClaudeJson = join(workAccount, ".claude.json");
  writeFileSync(
    workClaudeJson,
    JSON.stringify({
      mcpServers: {
        workers: {
          type: "stdio",
          command: "node",
          args: [join(p.home, ".claude", "mcp-servers", "workers", "server.mjs")],
          env: { WORKERS_CLAUDE: "0" },
        },
      },
    }),
  );

  const settingsDir = join(p.home, ".config", "claude-workers");
  mkdirSync(settingsDir, { recursive: true });
  const workersFile = join(settingsDir, "workers.json");
  const workersDoc = {
    default: "reviewer",
    claudeAccounts: [join(p.home, ".claude"), workAccount],
    workers: { reviewer: { runs: "claude", model: "sonnet" } },
  };
  writeFileSync(workersFile, JSON.stringify(workersDoc, null, 2));

  await p.run("install", "--register-only");

  const mainDoc = JSON.parse(readFileSync(p.claudeJson, "utf8"));
  assert.equal(mainDoc.mcpServers.keep.command, "other-mcp");
  assert.equal(mainDoc.mcpServers.workers.type, "stdio");
  assert.equal(mainDoc.mcpServers.workers.command.toLowerCase(), bridgeBin.toLowerCase());
  assert.deepEqual(mainDoc.mcpServers.workers.args, []);
  assert.equal(mainDoc.mcpServers.workers.env.WORKERS_TASKS, "1");
  assert.equal(mainDoc.mcpServers.workers.env.WORKERS_WAIT_SECONDS, "120");
  assert.ok(readdirSync(p.home).some((f) => f.startsWith(".claude.json.bak-")), "expected backup file");

  const workDoc = JSON.parse(readFileSync(workClaudeJson, "utf8"));
  assert.equal(workDoc.mcpServers.workers.command.toLowerCase(), bridgeBin.toLowerCase());
  assert.deepEqual(workDoc.mcpServers.workers.args, []);
  assert.equal(workDoc.mcpServers.workers.env.WORKERS_CLAUDE, "0");

  const desktopDoc = JSON.parse(readFileSync(p.desktopFile, "utf8"));
  assert.equal(desktopDoc.mcpServers.workers.type, undefined);
  assert.equal(desktopDoc.mcpServers.workers.command.toLowerCase(), bridgeBin.toLowerCase());
  assert.deepEqual(desktopDoc.mcpServers.workers.args, []);

  // workers.json untouched; --register-only does not create opencode.json or settings.json
  assert.deepEqual(JSON.parse(readFileSync(workersFile, "utf8")), workersDoc);
  assert.ok(!existsSync(join(p.home, ".claude", "settings.json")));
  assert.ok(!existsSync(join(p.home, ".config", "opencode", "opencode.json")));

  // Re-running install is idempotent (no additional backup)
  const backupsBefore = readdirSync(p.home).filter((f) => f.startsWith(".claude.json.bak-"));
  await p.run("install", "--register-only");
  const backupsAfter = readdirSync(p.home).filter((f) => f.startsWith(".claude.json.bak-"));
  assert.deepEqual(backupsAfter, backupsBefore);

  // Uninstall removes workers from every account and Claude Desktop, leaving keep and workers.json intact
  await p.run("uninstall");
  const afterMain = JSON.parse(readFileSync(p.claudeJson, "utf8"));
  assert.equal(afterMain.mcpServers.workers, undefined);
  assert.equal(afterMain.mcpServers.keep.command, "other-mcp");
  assert.equal(JSON.parse(readFileSync(workClaudeJson, "utf8")).mcpServers.workers, undefined);
  assert.equal(JSON.parse(readFileSync(p.desktopFile, "utf8")).mcpServers.workers, undefined);
  assert.deepEqual(JSON.parse(readFileSync(workersFile, "utf8")), workersDoc);
});

test("fresh standard registration is created and verified without a CLI subprocess", async () => {
  const p = setupProfile({ withClaudeJson: false, withDesktopDir: false });
  await p.run("install", "--register-only");
  assert.equal(JSON.parse(readFileSync(p.claudeJson)).mcpServers.workers.command.toLowerCase(), bridgeBin.toLowerCase());
});

test("workers-bridge install pins OPENCODE_EXE only when off persistent PATH", async () => {
  const p = setupProfile({ withDesktopDir: false });
  const ocDir = join(p.home, "oc-bin");
  mkdirSync(ocDir, { recursive: true });
  const ocExe = join(ocDir, process.platform === "win32" ? "opencode.exe" : "opencode");
  writeFileSync(ocExe, "stub");
  p.env.PATH = ocDir;
  p.env.WORKERS_SETUP_PERSISTENT_PATH = "";

  await p.run("install", "--register-only");
  const entry = JSON.parse(readFileSync(p.claudeJson, "utf8")).mcpServers.workers;
  assert.equal(entry.env.OPENCODE_EXE.toLowerCase(), ocExe.toLowerCase());
});

test("workers-bridge uninstall leaves unrelated workers MCP entries untouched", async () => {
  const p = setupProfile({ withDesktopDir: false });
  const unrelated = {
    mcpServers: {
      workers: { type: "stdio", command: "/usr/local/bin/unrelated-tool", args: [] },
    },
  };
  writeFileSync(p.claudeJson, JSON.stringify(unrelated));

  await p.run("uninstall");
  assert.deepEqual(JSON.parse(readFileSync(p.claudeJson, "utf8")), unrelated);
});

test("setup.ps1 drops Node prerequisites and runs workers-bridge.exe install without Node", async (t) => {
  if (process.platform !== "win32") {
    t.skip("Windows PowerShell check");
    return;
  }
  const setupPs1 = join(repoRoot, "setup.ps1");
  const scriptText = readFileSync(setupPs1, "utf8");
  assert.doesNotMatch(scriptText, /InstallNode|OpenJS\.NodeJS|server\.mjs|install\.mjs|workers\.mjs/i);
  assert.doesNotMatch(scriptText, /\[switch\]\$(?:Rust|Node)\b/i);

  const bundleDir = mkdtempSync(join(root, "ps-bundle-"));
  const fakeClaude = join(bundleDir, "fake-claude.cmd");
  const argsLog = join(bundleDir, "bridge-args.txt");
  writeFileSync(fakeClaude, "@echo off\r\necho claude 2.1.0\r\n");
  // Stub workers-bridge.exe check in Install-BundledBridge using a real temp bundle dir
  const fakeBridgeCmd = join(bundleDir, "fake-bridge.cmd");
  writeFileSync(fakeBridgeCmd, `@echo off\r\necho %*>"${argsLog}"\r\nexit /b 0\r\n`);
  writeFileSync(join(bundleDir, "workers-bridge.exe"), "stub");

  const psQuote = (s) => `'${s.replaceAll("'", "''")}'`;
  const runHarness = async (switchExpr) => {
    const harnessFile = join(bundleDir, "harness.ps1");
    const psCheck = `
$ErrorActionPreference = 'Stop'
$tokens = $null; $errs = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile(${psQuote(setupPs1)}, [ref]$tokens, [ref]$errs)
if ($errs.Count -gt 0) { throw "Parse errors in setup.ps1: $($errs -join '; ')" }
$fn = $ast.Find({ param($n) $n -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq 'Install-BundledBridge' }, $true)
if (-not $fn) { throw 'Install-BundledBridge not found' }
$body = $fn.Extent.Text.Replace('workers-bridge.exe', 'fake-bridge.cmd')
$header = @'
param([switch]$Bundled, [switch]$RegisterOnly)
$prereqById = @{ claude = @{ Id = 'claude' } }
function Refresh-Path {}
function Get-Process {}
function Read-Prerequisite($p) { [pscustomobject]@{ Ready = $true; Exe = ${psQuote(fakeClaude)} } }
'@
Set-Content -LiteralPath ${psQuote(harnessFile)} -Value ($header + "\`n" + $body + "\`n[void](Install-BundledBridge)\`n") -Encoding UTF8
& ${psQuote(harnessFile)} ${switchExpr}
`;
    rmSync(argsLog, { force: true });
    await execute("powershell.exe", ["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", psCheck]);
    return readFileSync(argsLog, "utf8").trim();
  };

  const regOnly = await runHarness("-Bundled -RegisterOnly");
  assert.match(regOnly, /^install --register-only$/);

  const full = await runHarness("-Bundled");
  assert.match(full, /^install$/);
});

test("preflight rejects unrelated and malformed targets before changing anything", async () => {
  const p = setupProfile();
  const before = readFileSync(p.claudeJson, "utf8");
  for (const bad of [
    "{", '{"mcpServers":[]}',
    ...[
      { command: "other", args: ["--config", join(p.home,"server.mjs")] },
      { command: "node", args: [join(p.home,"Other","server.mjs")] },
      { command: "node", args: [join(p.home,"Other","bridge","server.mjs")] },
      { command: join(p.home,"Other",rustBinName), args: [] },
    ].map(workers => JSON.stringify({mcpServers:{workers}}))
  ]) {
    writeFileSync(p.desktopFile,bad);
    await assert.rejects(p.run("install","--register-only"));
    await p.run("uninstall");
    assert.equal(readFileSync(p.desktopFile,"utf8"),bad);
    assert.equal(readFileSync(p.claudeJson,"utf8"),before);
  }
});

test("receipt survives account list changes and protects modified registrations", async () => {
  const p=setupProfile();
  const work=join(p.home,"work"), settings=join(p.home,"settings");
  for(const d of [work,settings]) mkdirSync(d);
  const main=JSON.parse(readFileSync(p.claudeJson));
  const exe=join(p.home,"app","bridge",rustBinName);
  mkdirSync(dirname(exe),{recursive:true});
  writeFileSync(exe,"stub");
  main.mcpServers.workers.args=[join(dirname(exe),"server.mjs")];
  Object.assign(main.mcpServers.workers.env,{WORKERS_HOME:settings,OPENCODE_EXE:"pinned"});
  writeFileSync(p.claudeJson, JSON.stringify(main));
  const wf=join(settings,"workers.json");
  writeFileSync(wf,JSON.stringify({claudeAccounts:[work]}));
  const account=join(work,".claude.json");
  writeFileSync(account,"{");
  await assert.rejects(p.run("install","--register-only","--exe",exe));
  assert.deepEqual(JSON.parse(readFileSync(p.claudeJson)),main);
  writeFileSync(account,"{}");
  await p.run("install","--register-only","--exe",exe);
  assert.equal(JSON.parse(readFileSync(account)).mcpServers.workers.command,exe);
  const changed=JSON.parse(readFileSync(p.claudeJson));
  assert.equal(changed.mcpServers.workers.env.OPENCODE_EXE,"pinned");
  changed.mcpServers.workers.env.WORKERS_TASKS="0";
  writeFileSync(p.claudeJson,JSON.stringify(changed));
  writeFileSync(wf,"{}");
  await p.run("uninstall");
  assert.deepEqual(JSON.parse(readFileSync(p.claudeJson)),changed);
  assert.equal(JSON.parse(readFileSync(account)).mcpServers.workers,undefined);
});

test("legacy settings cannot be hidden by creation of a receipt", async () => {
  const p = setupProfile();
  mkdirSync(join(p.home,".config","opencode-bridge"),{recursive:true});
  await assert.rejects(p.run("install","--register-only"), /Pre-4.0 settings/);
  assert.equal(existsSync(join(p.home,".config","claude-workers")),false);
});
test("removed compatibility flags are diagnosed",async()=>{
  const p=setupProfile();
  for (const flag of ["--signin","--skip-smoke"]) {
    await assert.rejects(p.run("install",flag), /Unknown install option/);
  }
});
