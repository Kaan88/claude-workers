// A stand-in for the `opencode` executable, for the tests: no model is ever called.
//
// The tests copy the Node binary to a file named opencode(.exe) and set NODE_OPTIONS=--import <this file>, so this
// code runs first in that copy and exits before Node looks for a script. In any other Node process it does nothing.
//
// It mimics what the bridge uses: `opencode run --format json` (events on stdout, the prompt on stdin) and
// `opencode api <operation> [--param k=v]`. Like the real thing, a session "runs in a background service": its state
// lives in files under FAKE_DIR, and a tool's process is not a child of the `run` process.
//
// The prompt picks the behaviour with a marker:
//   FAKE:quick          one shell tool call, the text PONG, done
//   FAKE:hang:<ms>      an open step with no tool running, silent for <ms>, then done
//   FAKE:tool:<ms>      a shell tool call that runs silently for <ms>, then done
//   FAKE:unknown:<ms>   the same, but `session.messages` fails, so nobody can say which tool runs
//   FAKE:daemon         a tool whose process belongs to "the service" and never ends; `session.interrupt` stops it
//   FAKE:stubborn       the same, but the interrupt does not stop it and the session stays busy
//   FAKE:background:<ms> the turn ends with a build left running in the background (`background_wait`), the run
//                       waits <ms> in silence, then the build's result starts another turn, which answers and ends
//   FAKE:drop:<n>       the service "restarts" under the run: a transport error and exit 1, for the first <n> runs
//                       in the session; the run after those answers PONG
import childProcess, { execFileSync } from "node:child_process";
import { createServer } from "node:http";
import { randomBytes, randomUUID } from "node:crypto";
import fs, { appendFileSync, existsSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { syncBuiltinESMExports } from "node:module";
import { basename, dirname, join } from "node:path";
import { createInterface } from "node:readline";

if (process.env.FAKE_BUSY_PROGRESS && basename(process.argv[1] || "") === "server.mjs") {
  const rename = fs.renameSync;
  let blocked = false;
  fs.renameSync = (from, to) => {
    if (!blocked && /^job_.*_4\.json$/.test(basename(to)) && JSON.parse(readFileSync(from, "utf8")).session) {
      blocked = true;
      writeFileSync(join(process.env.FAKE_DIR, "blocked-progress"), basename(to));
      throw Object.assign(Error("Simulated Windows sharing violation"), { code: "EPERM" });
    }
    return rename(from, to);
  };
  syncBuiltinESMExports();
}

if (process.env.FAKE_CLAUDE_NODE && !/^claude(\.exe)?$/i.test(basename(process.execPath))) {
  const spawn = childProcess.spawn;
  childProcess.spawn = (file, args, options) => spawn(file, file === process.env.FAKE_CLAUDE_NODE ? ["--", ...args] : args, options);
  syncBuiltinESMExports();
}
if (process.env.FAKE_GH_TOKEN) {
  const execFileSync = childProcess.execFileSync;
  childProcess.execFileSync = (file, args, options) => file === "gh" && args.join(" ") === "auth token"
    ? `${process.env.FAKE_GH_TOKEN}\n` : execFileSync(file, args, options);
  syncBuiltinESMExports();
}

if (/^opencode(\.exe)?$/i.test(basename(process.execPath))) {
  await main();
  await new Promise((r) => process.stdout.write("", r)); // a pipe may still hold the last lines
  process.exit(0);
}

if (/^claude(\.exe)?$/i.test(basename(process.execPath))) {
  const argv = process.argv.slice(1);
  const session = argv.includes("--resume") ? argv[argv.indexOf("--resume") + 1] : randomUUID();
  const out = (event) => process.stdout.write(JSON.stringify({ ...event, session_id: session }) + "\n");
  let initial;
  let firstEnded = false;
  const steering = [];
  const result = (text, uuids) => {
    out({ type: "assistant", message: { content: [{ type: "text", text }] } });
    out({ type: "result", result: text, user_message_uuids: uuids });
  };
  for await (const line of createInterface({ input: process.stdin })) {
    const frame = JSON.parse(line);
    appendFileSync(join(process.env.FAKE_DIR, "claude.log"), JSON.stringify({
      argv, frame,
      env: {
        CLAUDE_CODE_AUTO_COMPACT_WINDOW: process.env.CLAUDE_CODE_AUTO_COMPACT_WINDOW ?? null,
        CLAUDE_AUTOCOMPACT_PCT_OVERRIDE: process.env.CLAUDE_AUTOCOMPACT_PCT_OVERRIDE ?? null,
      },
    }) + "\n");
    if (!initial) {
      initial = frame;
      out({ type: "system", subtype: "init" });
      if (frame.message.content.includes("FAKE:claude-quota")) {
        const resetsAt = Math.floor(Date.now() / 1000) + 3600;
        const rejected = frame.message.content.includes("rejected");
        const top = { status: rejected ? "rejected" : "allowed_warning", resetsAt,
          rateLimitType: "seven_day_overage_included", utilization: 0.97, surpassedThreshold: 0.75 };
        if (!frame.message.content.includes("top-level")) top.unifiedWindows = {
          five_hour: { utilization: 0.4, resetsAt, status: "allowed" },
          seven_day: { utilization: 0.71, resetsAt, status: "allowed" },
          seven_day_overage_included: { utilization: top.utilization, resetsAt, status: top.status },
        };
        out({ type: "rate_limit_event", rate_limit_info: top, accountId: "fake-account-id", email: "private@example.invalid" });
      }
      if (!frame.message.content.includes("FAKE:steer")) result("CLAUDE PONG", [frame.uuid]);
      else out({ type: "assistant", message: { content: [{ type: "tool_use", name: "Bash", id: "sleep", input: { command: "sleep 30" } }] } });
    } else {
      steering.push(frame);
      if (!firstEnded) {
        firstEnded = true;
        setTimeout(() => {
          result("original turn complete", [initial.uuid]);
          if (initial.message.content.includes("FAKE:drop-follow-up")) return;
          const uuids = initial.message.content.includes("FAKE:no-uuids") ? undefined : steering.map((entry) => entry.uuid);
          setTimeout(() => result(steering.map((entry) => entry.message.content).join("\n"), uuids), 900);
        }, 900);
      }
    }
  }
  process.exit(0);
}

// Codex's fake implements the stdio app-server protocol for discovery and jobs.
if (/^codex(\.exe)?$/i.test(basename(process.execPath))) await fakeCodex();

async function fakeCodex() {
  const out = (event) => process.stdout.write(JSON.stringify(event) + "\n");
  const argv = [basename(process.argv[1] || ""), ...process.argv.slice(2)];
  const archive = id => join(process.env.FAKE_DIR, "codex-archived-" + id);
  const recordThread = (id, action) => appendFileSync(join(process.env.FAKE_DIR, "codex-thread-" + id), action + "\n");
  if (argv[0] === "unarchive") {
    recordThread(argv[1], "cli unarchive");
    writeFileSync(join(process.env.FAKE_DIR, "codex-unarchive-" + argv[1]), JSON.stringify({ temp: [process.env.TEMP, process.env.TMP, process.env.TMPDIR], exists: existsSync(process.env.TEMP || "") }));
    if (readFileSync(archive(argv[1]), "utf8") === "slow-cli") {
      const release = join(process.env.FAKE_DIR, "release-unarchive-" + argv[1]);
      while (!existsSync(release)) await new Promise(resolve => setTimeout(resolve, 50));
    }
    rmSync(archive(argv[1]));
    process.exit(0);
  }
  if (argv[0] !== "app-server" || argv.includes('model="exit-early"')) process.exit(1);
  let threadId = randomUUID();
  const turnId = randomUUID();
  let threadSettings;
  let resume = false;
  let waitingForSteer = false;
  let cancelled = false;
  let holdOpen = false;
  let orphan;
  const approvalReplies = new Map();
  const item = (event, item) => out({ method: "item/" + event, params: { threadId, turnId, item } });
  const turn = (event, status, error) => out({ method: "turn/" + event, params: { threadId, turn: { id: turnId, status, error } } });
  const shell = { id: "item_2", type: "commandExecution", command: '"C:\\tools\\pwsh.exe" -Command \'git status\'' };
  const answer = (text) => {
    item("completed", { id: "item_4", type: "agentMessage", text });
    out({ method: "thread/tokenUsage/updated", params: { threadId, turnId, tokenUsage: {
      total: { inputTokens: 100, outputTokens: 5, reasoningOutputTokens: 2 },
      last: { inputTokens: 20, outputTokens: 3, reasoningOutputTokens: 1 },
    } } });
    turn("completed", "completed");
  };
  const nested = async () => {
    const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => /^(PATH|PATHEXT|SYSTEMROOT|WINDIR|TEMP|TMP|TMPDIR|HOME|USERPROFILE|APPDATA|LOCALAPPDATA|WORKERS_STATE_DIR|WORKERS_FILE|WORKERS_HOME|OPENCODE_CONFIG_DIR)$/i.test(key)));
    const server = process.env.FAKE_SERVER;
    const srv = /\.mjs$/i.test(server)
      ? childProcess.spawn(process.env.FAKE_REAL_NODE, [server], { env, stdio: ["pipe", "pipe", "ignore"] })
      : /\.(cmd|bat)$/i.test(server)
        ? childProcess.spawn(process.env.ComSpec || "cmd.exe", ["/d", "/c", server], { env, stdio: ["pipe", "pipe", "ignore"] })
        : childProcess.spawn(server, [], { env, stdio: ["pipe", "pipe", "ignore"] });
    const reader = createInterface({ input: srv.stdout });
    srv.stdin.write(JSON.stringify({ jsonrpc: "2.0", id: 1, method: "initialize", params: { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "codex", version: "0" } } }) + "\n");
    srv.stdin.write(JSON.stringify({ jsonrpc: "2.0", id: 2, method: "tools/call", params: { name: "run", arguments: { prompt: "FAKE:quick" } } }) + "\n");
    try {
      for await (const line of reader) {
        const message = JSON.parse(line);
        if (message.id === 2) return message.result?.content?.[0]?.text || JSON.stringify(message);
      }
      return "the nested server closed";
    } finally { srv.stdin.end(); }
  };
  for await (const line of createInterface({ input: process.stdin })) {
    const { id, method, params, error } = JSON.parse(line);
    if (method === "initialize") {
      if (argv.includes('model="garbage"')) {
        process.stdout.write('{"thread":{"id":{"not":"an id"}}}\n{not json at all\n');
        break;
      }
      out({ id, result: {} });
    }
    if (method === "model/list") {
      out({ id, result: {
        data: [{ model: params.cursor ? "gpt-page-two" : "gpt-test", supportedReasoningEfforts: [{ reasoningEffort: "high" }] }],
        nextCursor: params.cursor ? null : "next",
      } });
    }
    if (method === "thread/start" || method === "thread/resume") {
      threadSettings = params;
      resume = method === "thread/resume";
      if (resume) {
        threadId = params.threadId;
        recordThread(threadId, method);
        if (existsSync(archive(threadId))) {
          out({ id, error: { code: -32600, message: `session ${threadId} is archived. Run \`codex unarchive ${threadId}\`.` } });
          continue;
        }
      }
      out({ id, result: { thread: { id: threadId } } });
    }
    if (method === "thread/unarchive") {
      const marker = archive(params.threadId);
      recordThread(params.threadId, method);
      const mode = readFileSync(marker, "utf8");
      if (mode === "cli" || mode === "slow-cli") out({ id, error: { code: -32601, message: "Method not found" } });
      else {
        if (mode !== "still archived") rmSync(marker);
        out({ id, result: {} });
      }
    }
    if (method === "turn/start") {
      const prompt = params.input[0].text;
      const secrets = Object.keys(process.env).filter((key) => /^(CLAUDE|ANTHROPIC_|WORKERS_PROVIDER_)/i.test(key));
      const network = {
        ghToken: !!process.env.FAKE_GH_TOKEN && process.env.GH_TOKEN === process.env.FAKE_GH_TOKEN,
        git: [process.env.GIT_CONFIG_COUNT, process.env.GIT_CONFIG_KEY_0, process.env.GIT_CONFIG_VALUE_0, process.env.GIT_CONFIG_KEY_1, process.env.GIT_CONFIG_VALUE_1],
      };
      appendFileSync(join(process.env.FAKE_DIR, "codex.log"), JSON.stringify({ argv, prompt: prompt.slice(0, 2000), cwd: process.cwd(), claude: secrets, mark: process.env.WORKERS_INSIDE_WORKER || "", threadSettings, resume, turn: params, network, temp: [process.env.TEMP, process.env.TMP, process.env.TMPDIR], tempExists: existsSync(process.env.TEMP || "") }) + "\n");
      out({ id, result: { turn: { id: turnId } } });
      turn("started", "inProgress");
      const quota = /FAKE:codex-quota:(\d+)/.exec(prompt);
      if (quota) {
        const resetsAt = Math.floor(Date.now() / 1000) + 3600;
        out({ method: "account/rateLimits/updated", params: {
          rateLimits: { limitId: "codex", planType: "pro", rateLimitReachedType: null,
            primary: { usedPercent: 46, windowDurationMins: 10080, resetsAt: resetsAt + 86400 },
            secondary: { usedPercent: Number(quota[1]), windowDurationMins: 300, resetsAt },
            credits: { hasCredits: false, unlimited: false, balance: "0" } },
          accountId: "fake-account-id", email: "private@example.invalid",
        } });
      }
      if (prompt.includes("FAKE:error")) {
        out({ method: "error", params: { threadId, turnId, error: { message: "Not signed in. Run codex login." } } });
        await new Promise((resolve) => process.stdout.write("", resolve));
        process.exit(1);
      }
      if (prompt.includes("FAKE:nest")) { answer("NESTED SAID: " + await nested()); continue; }
      item("completed", { id: "item_1", type: "agentMessage", text: "Looking." });
      item("started", shell);
      if (prompt.includes("FAKE:orphan") || prompt.includes("FAKE:crash-orphan")) {
        orphan = childProcess.spawn(process.env.FAKE_REAL_NODE, ["-e", "setInterval(() => {}, 1000)"],
          { env: { ...process.env, NODE_OPTIONS: "" }, stdio: "ignore", detached: true, windowsHide: true });
        orphan.unref();
        writeFileSync(join(process.env.FAKE_DIR, "codex.orphan"), String(orphan.pid));
        if (prompt.includes("FAKE:crash-orphan")) process.exit(1);
        continue;
      }
      holdOpen = prompt.includes("FAKE:stay-open");
      if (prompt.includes("FAKE:steer") || prompt.includes("FAKE:chatty")) { waitingForSteer = true; continue; }
      item("completed", shell);
      item("completed", { id: "item_3", type: "fileChange", changes: [{ path: "src/a.js", kind: "update" }] });
      if (prompt.includes("FAKE:image")) {
        const dir = join(process.env.CODEX_HOME, "generated_images", threadId);
        mkdirSync(dir, { recursive: true });
        writeFileSync(join(dir, "exec-1.png"), "png");
      }
      if (prompt.includes("FAKE:fail")) { turn("completed", "failed", { message: "model said no" }); continue; }
      if (prompt.includes("FAKE:approval")) {
        out({ id: "approval", method: "item/commandExecution/requestApproval", params: { threadId, turnId } });
        out({ id: "file-approval", method: "item/fileChange/requestApproval", params: { threadId, turnId } });
        continue;
      }
      answer(prompt.includes("Reply with exactly: PONG") ? "PONG" : "CODEX PONG");
    }
    if (method === "turn/steer") {
      if (!waitingForSteer || params.threadId !== threadId || params.expectedTurnId !== turnId) {
        out({ id, error: { message: "wrong turn" } });
        continue;
      }
      appendFileSync(join(process.env.FAKE_DIR, "codex.steer"), JSON.stringify(params.input[0].text) + "\n");
      out({ id, result: { turnId } });
      setTimeout(() => {
        if (cancelled) return;
        item("completed", shell);
        item("completed", { id: randomUUID(), clientId: params.clientUserMessageId, type: "userMessage", content: params.input });
        answer(params.input[0].text.replace(/^READ-ONLY TASK: [^\n]+\n\n/, ""));
      }, 800);
    }
    if (method === "turn/interrupt") {
      if (params.threadId !== threadId || params.turnId !== turnId) throw Error("wrong interrupt target");
      cancelled = true;
      appendFileSync(join(process.env.FAKE_DIR, "codex.interrupt"), turnId + "\n");
      out({ id, result: {} });
      turn("completed", "interrupted");
      if (orphan) {
        await new Promise((resolve) => process.stdout.write("", resolve));
        process.exit(0);
      }
    }
    if (["approval", "file-approval"].includes(id) && !method) {
      approvalReplies.set(id, !!error);
      if (approvalReplies.size === 2) answer([...approvalReplies.values()].every(Boolean) ? "APPROVAL REFUSED" : "APPROVAL GRANTED");
    }
  }
  if (holdOpen) await new Promise((resolve) => setTimeout(resolve, 30000));
  await new Promise((resolve) => process.stdout.write("", resolve));
  process.exit(0);
}

async function main() {
  const dir = process.env.FAKE_DIR;
  const [cmd, ...rest] = [basename(process.argv[1] || ""), ...process.argv.slice(2)];
  for (const d of ["active", "tool", "drop", "known"]) mkdirSync(join(dir, d), { recursive: true });
  const out = (o) => process.stdout.write(JSON.stringify(o) + "\n");
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const readJson = (p) => JSON.parse(readFileSync(p, "utf8"));

  const state = process.env.XDG_STATE_HOME, db = process.env.OPENCODE_DB;
  const regFile = state && join(state, "opencode", "service.json");
  const missing = db && `${db}.missing`;
  const scope = cmd === "serve" ? process.pid : rest.includes("--server") ? readJson(regFile).pid : rest.includes("--standalone") ? process.pid : "personal";
  const belongs = file => { try { return readJson(file).scope === scope; } catch { return false; } };
  const configFile = join(process.env.OPENCODE_CONFIG_DIR || dir, "opencode.json");
  const config = process.env.FAKE_CONFIG_CATALOG && existsSync(configFile) ? readJson(configFile) : {};
  const guarded = ["edit", "shell"].map(action => ({ action, resource: "*", effect: "ask" }));
  const rows = () => ["fake", "deepseek", "openai"].map(id => ({ id, methods: [{ type: "key" }],
    connections: existsSync(missing) && readFileSync(missing, "utf8") === id ? [] : [{ type: "credential" }] }))
    .concat(Object.keys(config.providers ?? {}).map(id => ({ id, methods: [{ type: "key" }], connections: [] })));
  function operation(op, params, out) {
    appendFileSync(join(dir, "api.log"), `${op} ${params.sessionID || ""}\n`);
    const ses = params.sessionID;
    if (op === "integration.list") return out({data:rows()});
    if (op === "model.list") {
      const extraLimits = process.env.FAKE_MODEL_LIMITS ? JSON.parse(process.env.FAKE_MODEL_LIMITS) : {};
      const withLimit = (providerID, id, entry) => {
        const cfgLimit = config.providers?.[providerID]?.models?.[id]?.limit ?? config.provider?.[providerID]?.models?.[id]?.limit;
        const limit = cfgLimit ?? extraLimits[`${providerID}/${id}`];
        return limit ? { ...entry, limit } : entry;
      };
      return out({
        data: [
          withLimit("fake", "model", { providerID: "fake", id: "model", type: "chat", status: "active", variants: [{ id: "low" }, { id: "high" }], cost: [{ input: 1, output: 1 }], settings: {} }),
          withLimit("lan", "local", { providerID: "lan", id: "local", type: "chat", status: "active", variants: [], cost: [], settings: { baseURL: "http://127.0.0.1:9/v1" } }),
          ...Object.entries(config.providers ?? {}).flatMap(([providerID, provider]) =>
            Object.keys(provider.models ?? {}).map(id => withLimit(providerID, id, { providerID, id, type: "chat", status: "active" }))),
        ],
      });
    }
    if (op === "agent.list")
      return out({ data: [
        { id: "deepseek-flash", mode: "primary", description: "Fake agent.", model: { providerID: "fake", id: "model" }, permissions: (process.env.FAKE_PROJECT_AGENT_RULES ? readJson(process.env.FAKE_PROJECT_AGENT_RULES)[params.directory] : null) ?? guarded },
        ...Object.entries(config.agents ?? {}).map(([id, a]) => ({ id, model: a.model, permissions: guarded })),
      ] });
    if (op === "model.default") return out({ data: { providerID: "fake", id: "model" } });
    if (op === "session.active") return out({ data: Object.fromEntries(readdirSync(join(dir, "active")).filter(s => belongs(join(dir,"active",s))).map((s) => [s, { type: "running" }])) });
    if (op === "session.get") {
      // as v2.4.1: {data:{id,...}}, or an error and exit 1 for a session this database does not hold
      let known = false;
      try { known = readJson(join(dir, "known", ses)).db === (db || ""); } catch { /* never ran here */ }
      if (!known) throw Error("Session not found");
      return out({ data: { id: ses } });
    }
    if (op === "session.interrupt") {
      const file = join(dir, "active", ses);
      if (!belongs(file)) return out({ interrupted: false });
      const info = readJson(file);
      if (info.stubborn) return out({ interrupted: false });
      // accepted now, idle a moment later
      if (info.slow) { setTimeout(() => rmSync(file, { force: true }), info.slow); return out({ interrupted: true }); }
      try {
        if (info.pid) process.kill(info.pid);
      } catch {
        // gone already
      }
      rmSync(file, { force: true });
      rmSync(join(dir, "tool", ses), { force: true });
      return out({ interrupted: true });
    }
    if (op === "session.messages" || op === "session.message.list") {
      const file = join(dir, "tool", ses);
      if (!belongs(join(dir,"active",ses)) || !existsSync(file)) return out({ data: [{ type: "assistant", content: [{ type: "text", text: "thinking" }] }], cursor: {} });
      const tool = readJson(file);
      if (tool.fail) throw Error("tool unavailable");
      return out({
        data: [{ type: "assistant", content: [{ type: "tool", id: "tool_1", name: tool.name, state: { status: "running", input: tool.input, metadata: {} }, time: { created: tool.created, ran: tool.created } }] }],
        cursor: {},
      });
    }
    throw Error(`fake opencode: unknown operation ${op}`);
  }
  if (cmd === "serve") {
    if (process.env.FAKE_NO_SERVICE) process.exit(1);
    const password = randomUUID();
    const http = createServer(async (req, res) => {
      if (req.headers.authorization !== `Basic ${Buffer.from(`opencode:${password}`).toString("base64")}`) {
        res.writeHead(401).end(); return;
      }
      const url = new URL(req.url, "http://localhost"), path = url.pathname;
      const send = o => res.end(JSON.stringify(o));
      try {
        if (path === "/api/info") {
          if (existsSync(join(dir,"slow-probe"))) await sleep(1900);
          if (existsSync(join(dir,"hung"))) return; // alive, listening, and never answering
          return send({pid:process.pid});
        }
        if (path === "/api/plugin") return send({data:[{id:"fake"}]});
        if (path === "/api/integration") return send({data:rows()});
        if (path === "/api/agent") return operation("agent.list", {directory: url.searchParams.get("directory")}, send);
        if (path === "/api/model") return operation("model.list", {}, send);
        if (path === "/api/model/default") return operation("model.default", {}, send);
        if (/^\/api\/integration\/[\w.-]+\/connect\/key$/.test(path)) {
          let body = ""; for await (const chunk of req) body += chunk;
          if (!JSON.parse(body).key) throw Error();
          rmSync(missing, {force:true}); res.writeHead(204).end(); return;
        }
        if (path === "/test/stop") {
          rmSync(regFile, {force:true}); send({}); setImmediate(() => process.exit(0)); return;
        }
        if (path === "/api/session/active") {
          if (existsSync(join(dir,"active-unavailable"))) return res.writeHead(503).end();
          return operation("session.active", {}, send);
        }
        const history = `${db}.sessions`;
        if (path === "/api/session") {
          const all = existsSync(history) ? readJson(history) : [];
          return send({data:all.filter(s => url.searchParams.has("parentID") ? s.parentID === url.searchParams.get("parentID") : s.time.archived)});
        }
        const withdraw = path.match(/^\/api\/session\/(ses_fake\d+)\/inbox\/(msg_[\da-f-]+)$/);
        if (req.method === "DELETE" && withdraw) {
          if (existsSync(join(dir, "withdraw-unavailable"))) return res.writeHead(503).end();
          rmSync(join(dir, "active", `${withdraw[1]}.inbox`, withdraw[2]), { force: true });
          return res.writeHead(204).end();
        }
        if (req.method === "DELETE" && path.startsWith("/api/session/")) {
          writeFileSync(history,JSON.stringify(readJson(history).filter(s => s.id !== path.split("/").at(-1))));
          res.writeHead(204).end(); return;
        }
        const one = path.match(/^\/api\/session\/(ses_fake\d+)$/);
        if (one && req.method === "GET") return operation("session.get", {sessionID:one[1]}, send);
        const prompt = path.match(/^\/api\/session\/(ses_fake\d+)\/prompt$/);
        if (prompt && req.method === "POST") {
          let body = "";
          for await (const chunk of req) body += chunk;
          const data = JSON.parse(body);
          if (data.delivery !== "steer" || data.resume !== false || !/^msg_[\da-f-]{36}$/.test(data.id) ||
              !belongs(join(dir, "active", prompt[1]))) return res.writeHead(400).end();
          const inbox = join(dir, "active", `${prompt[1]}.inbox`);
          mkdirSync(inbox, { recursive: true });
          if (!existsSync(join(inbox, data.id))) writeFileSync(join(inbox, data.id), JSON.stringify(data));
          return send({ data });
        }
        const message = path.match(/^\/api\/session\/(ses_fake\d+)\/message\/(msg_[\da-f-]+)$/);
        if (message && req.method === "GET") {
          const file = join(dir, "known", `${message[1]}.${message[2]}`);
          return existsSync(file) ? send({ data: readJson(file) }) : res.writeHead(404).end();
        }
        if (existsSync(join(dir,"interrupt-hangs")) && path.endsWith("/interrupt")) return;
        const match = path.match(/^\/api\/session\/(ses_fake\d+)\/(interrupt|message)$/);
        if (match) return operation(match[2] === "interrupt" ? "session.interrupt" : "session.message.list", {sessionID:match[1]}, send);
        res.writeHead(404).end();
      } catch { res.writeHead(503).end(); }
    });
    await new Promise(r => http.listen(Number(rest[rest.indexOf("--port")+1]), "127.0.0.1", r));
    mkdirSync(dirname(regFile), {recursive:true});
    writeFileSync(regFile, JSON.stringify({url:`http://127.0.0.1:${http.address().port}`, pid:process.pid, password}));
    appendFileSync(join(dir, "services.log"), `${JSON.stringify({db,pid:process.pid,mark:process.env.FAKE_MARK})}\n`);
    await new Promise(() => {});
  }
  if (cmd === "service" && rest[0] === "stop") {
    if (existsSync(join(dir,"stop-unavailable"))) process.exit(1);
    const s = readJson(regFile);
    await fetch(s.url+"/test/stop",{headers:{authorization:`Basic ${Buffer.from("opencode:"+s.password).toString("base64")}`}});
    return;
  }
  if (db && ["api","auth","run"].includes(cmd) && !rest.includes("--standalone")) {
    const s = readJson(regFile);
    if (!rest.includes("--server") || rest[rest.indexOf("--server")+1] !== s.url || s.password !== process.env.OPENCODE_PASSWORD)
      throw Error("client targeted the wrong service");
  }
  if (cmd === "auth") {
    if (rest.includes("--format")) return out(rows().filter(r => r.connections.length));
    appendFileSync(join(dir,"auth.log"), JSON.stringify({action:rest[0], provider:rest[1], db})+"\n");
    return;
  }
  if (cmd === "models") {
    operation("model.list",{},r=>process.stdout.write(r.data.map(m=>`${m.providerID}/${m.id}`).join("\n")));
    return;
  }
  if (cmd === "api") {
    const params = Object.fromEntries(rest.flatMap((a, i) => (rest[i - 1] === "--param" ? [a.split(/=(.*)/s).slice(0, 2)] : [])));
    return operation(rest[0], params, out);
  }

  if (cmd !== "run") {
    process.stderr.write(`fake opencode: unknown command ${cmd}\n`);
    process.exit(1);
  }
  appendFileSync(join(dir, "run.log"), JSON.stringify({ args: rest, db, scope, configDir: process.env.OPENCODE_CONFIG_DIR || "" }) + "\n");
  let prompt = "";
  for await (const chunk of process.stdin) prompt += chunk;
  const [, kind = "quick", arg = "0"] = /FAKE:([a-z]+)(?::(\d+))?/.exec(prompt) || [];
  const given = rest.indexOf("--session");
  // PIDs can be reused during one suite. A new session must not pick up the
  // old process's saved transport drops, tools, or conversation history.
  const ses = given >= 0 ? rest[given + 1] : `ses_fake${randomBytes(8).readBigUInt64BE()}`;
  const ev = (type, part) => out({ type, timestamp: Date.now(), sessionID: ses, part: { id: `prt_${type}`, sessionID: ses, messageID: "msg_1", ...part } });
  const active = join(dir, "active", ses);
  const toolFile = join(dir, "tool", ses);
  const command = "cargo build --release --manifest-path some/very/long/path/that/goes/on/and/on/and/on/and/on/Cargo.toml --features everything";
  const toolDone = () => ev("tool_use", { type: "tool", tool: "shell", state: { status: "completed", input: { command }, output: "ok", title: "", metadata: {}, time: { start: 1, end: 2 } } });
  const finishStep = (text) => {
    ev("text", { type: "text", text, time: { start: 1, end: 2 } });
    ev("step_finish", { type: "step-finish", reason: "stop", cost: 0.001, tokens: { reasoning: 5 } });
    rmSync(active, { force: true });
    rmSync(toolFile, { force: true });
  };

  const dropFile = join(dir, "drop", ses);
  if (kind === "drop" || kind === "busy") writeFileSync(dropFile, arg);
  writeFileSync(join(dir, "known", ses), JSON.stringify({ db: db || "" }));
  if (!existsSync(active)) writeFileSync(active, JSON.stringify({scope})); // a session an earlier run left busy stays as it is
  ev("step_start", { type: "step-start" });
  const drops = existsSync(dropFile) ? Number(readFileSync(dropFile, "utf8")) : 0;
  if (drops > 0) {
    writeFileSync(dropFile, String(drops - 1));
    if (kind==="busy") writeFileSync(active,JSON.stringify({scope,stubborn:true}));
    else rmSync(active, { force: true }); // the service that ran it is gone
    out({ type: "error", timestamp: Date.now(), sessionID: ses, error: { type: "unknown", message: "Transport: ECONNRESET: The socket connection was closed unexpectedly." } });
    await new Promise((r) => process.stdout.write("", r));
    process.exit(1);
  }
  if (kind === "drop") return finishStep("PONG");
  if (kind === "quick") {
    toolDone();
    return finishStep(prompt.includes("Reply with exactly: PONG") ? process.env.FAKE_TEST_REPLY ?? "PONG" : "PONG");
  }
  if (kind === "gate") {
    const until = Date.now() + 30000;
    while (!existsSync(join(dir, "release-worker")) && Date.now() < until) await sleep(50);
    return finishStep(existsSync(join(dir, "release-worker")) ? "finished existing work" : "worker gate timed out");
  }
  if (kind === "hang") {
    await sleep(Number(arg));
    return finishStep("woke up");
  }
  if (kind === "steer") {
    await sleep(Number(arg));
    const inbox = join(dir, "active", `${ses}.inbox`);
    const messages = existsSync(inbox) ? readdirSync(inbox).map((id) => readJson(join(inbox, id))) : [];
    for (const { id, text } of messages) {
      writeFileSync(join(dir, "known", `${ses}.${id}`), JSON.stringify({ id, text, type: "user" }));
      rmSync(join(inbox, id), { force: true });
    }
    await sleep(1800);
    return finishStep(messages.map(({ text }) => text).sort().join("\n") || "no steering");
  }
  if (kind === "tool" || kind === "unknown") {
    writeFileSync(toolFile, JSON.stringify({ name: "shell", input: { command }, created: Date.now(), fail: kind === "unknown" }));
    await sleep(Number(arg));
    toolDone();
    return finishStep("built");
  }
  if (kind === "background") {
    // as OpenCode 2.4's run does: the turn ends, the session is idle, and the run waits for the job it left
    toolDone();
    ev("text", { type: "text", text: "The build runs in the background; I'll go on when it reports.", time: { start: 1, end: 2 } });
    ev("step_finish", { type: "step-finish", reason: "stop", cost: 0.001, tokens: { reasoning: 5 } });
    rmSync(active, { force: true });
    out({ type: "background_wait", timestamp: Date.now(), sessionID: ses, jobs: [{ id: "sh_1", kind: "shell", title: command }] });
    await sleep(Number(arg));
    writeFileSync(active, JSON.stringify({ scope }));
    ev("step_start", { type: "step-start" });
    return finishStep("built in the background");
  }
  if (kind === "daemon" || kind === "stubborn") {
    // the tool's process: started through a parent that exits at once, so it is no descendant of this `run`
    const script = "const c=require('child_process').spawn(process.execPath,['-e','setTimeout(()=>{},600000)'],{detached:true,stdio:'ignore'});console.log(c.pid);c.unref()";
    const env = { ...process.env };
    delete env.NODE_OPTIONS;
    const pid = Number(execFileSync(process.env.FAKE_REAL_NODE, ["-e", script], { env, encoding: "utf8" }).trim());
    writeFileSync(active, JSON.stringify({ pid, scope, stubborn: kind === "stubborn" }));
    writeFileSync(toolFile, JSON.stringify({ name: "shell", input: { command }, created: Date.now() }));
    await sleep(600000);
  }
}
