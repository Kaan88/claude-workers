#!/usr/bin/env node
import { spawn } from "node:child_process";
import { createInterface as linesFrom } from "node:readline";
import { createInterface } from "node:readline/promises";
import { atomicText, unmigrated, workerFile } from "./job-service.mjs";
import { lockWorkers, memberText, patchMembers, renderMembers, workerTarget, workerText } from "./worker-config-edit.mjs";
import { AGY_EFFORTS, DEFAULT_AGENT, CLAUDE_ALIASES, CLAUDE_EFFORTS, CODEX_EFFORTS, LEGACY_WORKERS_FILE, effectiveMaxContext, formatTokens, implicitWorkers, parseMaxContextInput, readWorker, workerSettings } from "./worker-config.mjs";

const HELP = [
  "Usage: node workers.mjs list | add | remove <name> | default <name> | test <name>",
  "",
  "Run add in a terminal for guided setup, or supply a name and --runs:",
  "  node workers.mjs add reviewer --runs opencode --agent deepseek-flash",
  "  node workers.mjs add claude-review --runs claude --model sonnet --read-only",
  "  node workers.mjs add codex-review --runs codex --effort high",
  "  node workers.mjs add agy-review --runs antigravity --read-only",
  "",
  "Add options: --agent, --model, --effort, --description, --instructions,",
  "             --max-context, --read-only, --disabled, --network, --default",
  "Test sends a short, read-only request to the worker and can use model quota.",
].join("\n");
const kinds = ["opencode", "claude", "codex", "antigravity"];
const titled = { opencode: "OpenCode agent", claude: "Claude Code", codex: "Codex", antigravity: "Antigravity CLI" };
const valueFlags = new Set(["runs", "agent", "model", "effort", "description", "instructions", "max-context"]);
const toggleFlags = new Set(["read-only", "disabled", "network", "default", "offer"]);

function addArguments(args) {
  const values = {};
  const positionals = [];
  for (let i = 0; i < args.length; i++) {
    const arg = args[i];
    if (!arg.startsWith("-")) {
      positionals.push(arg);
      continue;
    }
    const match = /^--([a-z-]+)(?:=([\s\S]*))?$/.exec(arg);
    const key = match?.[1];
    if (valueFlags.has(key)) {
      const value = match[2] ?? args[++i];
      if (value === undefined || (match[2] === undefined && value.startsWith("--")))
        throw Error("Supply a value for --" + key + ".");
      values[key] = value;
    } else if (toggleFlags.has(key) && match[2] === undefined) {
      values[key] = true;
    } else {
      throw Error("Unknown add option " + arg + ".");
    }
  }
  return { values, positionals };
}

const isObject = value => value !== null && typeof value === "object" && !Array.isArray(value);

function configuration(path = workerFile) {
  const text = workerText(path);
  if (text === null) return null;
  let raw;
  try { raw = JSON.parse(text); }
  catch (e) { throw Error("Invalid JSON in " + path + ": " + e.message); }
  if (!isObject(raw) || (raw.workers !== undefined && !isObject(raw.workers)))
    throw Error("Expected a JSON object with a workers object in " + path + ".");
  raw.workers ??= {};
  return { raw, text };
}

function initialDocument() {
  const legacyText = workerText(LEGACY_WORKERS_FILE);
  const legacy = legacyText === null ? {} : JSON.parse(legacyText);
  const raw = implicitWorkers(legacy);
  const sources = memberText(memberText(legacyText || "{}").get("workers") || "{}");
  const fields = new Map([[DEFAULT_AGENT, JSON.stringify(raw.workers[DEFAULT_AGENT])]]);
  for (const [name, value] of Object.entries(legacy.workers || {})) {
    let dest = name;
    if (name === DEFAULT_AGENT) {
      for (let n = 1; ; n++) {
        dest = name + "-legacy" + (n === 1 ? "" : "-" + n);
        if (!Object.hasOwn(raw.workers, dest)) break;
      }
      raw.workers[dest] = isObject(value) ? { ...value, runs: "claude" } : value;
    }
    const source = sources.get(name);
    if (!source) continue;
    const entry = isObject(value) ? memberText(source) : null;
    if (entry) entry.set("runs", '"claude"');
    fields.set(dest, entry ? renderMembers(entry, 4) : source);
  }
  return { raw, fields };
}

function list() {
  const raw = configuration()?.raw;
  const { workers } = raw || implicitWorkers();
  const { list: active, def, maxContext: defaultMaxContext } = workerSettings(raw || { workers });
  console.log(workerFile + (raw ? "" : " (built-in and legacy workers)"));
  if (!Object.keys(workers).length) console.log("No workers configured. Run node workers.mjs add.");
  for (const [name, value] of Object.entries(workers)) {
    const w = active[name];
    const cap = w ? effectiveMaxContext(w, defaultMaxContext) : 0;
    const capNote = cap > 0 ? `cap ${formatTokens(cap)}` : w?.maxContext === 0 && defaultMaxContext > 0 ? "no cap" : "";
    const info = w ? [titled[w.runs], w.agent, w.model, w.effort, capNote, w.readOnly && "read-only", w.network && "network in read-only jobs", w.description].filter(Boolean).join(" · ")
      : value?.disabled ? "disabled" : "invalid worker";
    console.log("  " + name + (name === def ? " (default)" : "") + "  " + info);
  }
}

async function edit(action) {
  const migration = unmigrated();
  if (migration) throw Error(migration);
  const target = workerTarget(workerFile);
  await lockWorkers(target, commit => {
    const saved = configuration(target);
    const outer = memberText(saved?.text || "{}");
    const { raw, fields } = saved
      ? { raw: saved.raw, fields: memberText(outer.get("workers") || "{}") }
      : initialDocument();
    const before = { ...raw };
    const beforeWorkers = { ...raw.workers };
    action(raw, !!saved);
    const changed = patchMembers(outer, before, raw);
    changed.set("workers", renderMembers(patchMembers(fields, beforeWorkers, raw.workers), 2));
    return commit(() => atomicText(target, renderMembers(changed) + "\n", () => {
      if (workerTarget(workerFile) !== target || workerText(target) !== (saved?.text ?? null))
        throw Error("The workers file changed on disk. Retry with the current file.");
    }));
  });
}

async function loadServer() {
  process.env.WORKERS_NO_MAIN = "1";
  return import("./server.mjs");
}

// Codex lists the models available to its current profile over its local stdio app-server.
async function codexModels({ exe, env }) {
  if (!exe) throw Error("Codex CLI not found. Install Codex or set CODEX_EXE.");
  const child = spawn(exe, ["app-server"], { env, stdio: ["pipe", "pipe", "ignore"], windowsHide: true });
  const lines = linesFrom({ input: child.stdout, crlfDelay: Infinity });
  let failure;
  const fail = error => { failure = error; lines.close(); };
  child.on("error", fail);
  child.stdin.on("error", fail);
  const timer = setTimeout(() => fail(Error("Codex model discovery timed out.")), 12000);
  const send = msg => child.stdin.write(JSON.stringify(msg) + "\n");
  try {
    send({ method: "initialize", id: 1, params: { clientInfo: { name: "claude-workers", version: "1" } } });
    let id = 1;
    const models = [];
    for await (const line of lines) {
      let response;
      try { response = JSON.parse(line); } catch { continue; }
      if (response?.id !== id) continue;
      if (response.error) throw Error(response.error.message || "Codex model discovery failed.");
      if (id === 1) {
        send({ method: "initialized" });
        send({ method: "model/list", id: ++id, params: {} });
        continue;
      }
      for (const row of response.result?.data || []) {
        if (!row.hidden && typeof row.model === "string")
          models.push({ id: row.model, efforts: (row.supportedReasoningEfforts || []).map(e => e.reasoningEffort) });
      }
      if (!response.result?.nextCursor) return models;
      send({ method: "model/list", id: ++id, params: { cursor: response.result.nextCursor } });
    }
    throw failure || Error("Codex closed before listing its models.");
  } finally {
    clearTimeout(timer);
    lines.close();
    child.stdin.end();
    child.kill();
  }
}

async function choose(rl, label, choices, fallback = "") {
  for (const [i, { id, note }] of choices.entries())
    console.log("  " + (i + 1) + ". " + id + (note ? " · " + note : ""));
  const answer = (await rl.question(label)).trim();
  return (/^[1-9]\d*$/.test(answer) ? choices[Number(answer) - 1]?.id : undefined) ?? (answer || fallback);
}

const yes = async (rl, text) => /^y(es)?$/i.test((await rl.question(text + " [y/N] ")).trim());

async function guided(rl, name) {
  const runs = await choose(rl, "Backend (number or name): ", kinds.map(id => ({ id, note: titled[id] })));
  if (!kinds.includes(runs)) throw Error("Choose opencode, claude, codex, or antigravity.");
  name ||= (await rl.question("Worker name: ")).trim();
  const worker = { runs };
  let choices = {};
  try {
    choices = await (await loadServer()).workerChoices(runs);
    if (runs === "codex") choices.models = await codexModels(choices);
  } catch (e) {
    console.log("Discovery unavailable. Enter the values you use with this backend. " + e.message);
  }
  if (runs === "claude" && !choices.models?.length) {
    console.log("Claude Code CLI was not found. Available bridge aliases:");
    choices.models = CLAUDE_ALIASES.map(id => ({ id, efforts: CLAUDE_EFFORTS }));
  }
  const agents = choices.agents || [];
  const models = choices.models || [];
  if (runs === "opencode") {
    worker.agent = await choose(rl, "OpenCode agent (number or ID): ", agents.map(a => ({
      id: a.name, note: a.model + (a.guarded ? "" : " · edit jobs only"),
    })));
  }
  if (runs === "antigravity") {
    const agent = (await rl.question("Antigravity agent name (optional): ")).trim();
    if (agent) worker.agent = agent;
  }
  const model = await choose(rl,
    runs === "claude" ? "Claude model (Enter for sonnet): "
      : runs === "opencode" ? "Model override (Enter to use the agent's model): " : `Model (Enter to use ${titled[runs]} default): `,
    models.map(m => ({ id: m.ref || m.id, note: m.note })));
  if (model) worker.model = model;
  const chosenModel = model || (runs === "claude" ? "sonnet" : agents.find(a => a.name === worker.agent)?.model.split(/[# ]/)[0]);
  const efforts = models.find(m => (m.ref || m.id) === chosenModel)?.efforts
    || (runs === "codex" ? CODEX_EFFORTS : runs === "antigravity" ? AGY_EFFORTS : []);
  const effort = await choose(rl, "Effort (Enter to use the backend's default): ", efforts.map(id => ({ id })));
  if (effort) worker.effort = effort;
  const description = (await rl.question("Description for Claude (optional): ")).trim();
  if (description) worker.description = description;
  if (await yes(rl, "Allow only read-only jobs?")) worker.readOnly = true;
  if (runs === "codex" && await yes(rl, "Enable network and GitHub sign-in for read-only jobs? Codex will use its write sandbox."))
    worker.network = true;
  if (runs === "antigravity" && await yes(rl, "Allow URL reads in read-only jobs?")) worker.network = true;
  return { name, worker };
}

async function add(args) {
  const { values, positionals } = addArguments(args);
  if (positionals.length > 1) throw Error("Pass one worker name.");
  let [name] = positionals;
  const tty = process.stdin.isTTY && process.stdout.isTTY;
  if (values.offer) {
    if (!tty || process.env.WORKERS_ADD_WORKER === "0") return;
    const raw = configuration()?.raw;
    if (process.env.WORKERS_ADD_WORKER !== "1" && Object.keys(workerSettings(raw || {}).list).length) return;
  }

  const { "read-only": readOnly, "max-context": maxContextRaw, default: setDefault, offer, ...flags } = values;
  let makeDefault = setDefault;
  let worker = { ...flags, ...(readOnly && { readOnly }) };
  if (maxContextRaw !== undefined) {
    const parsedCap = parseMaxContextInput(maxContextRaw);
    if (parsedCap === null) throw Error("Invalid --max-context value. Enter a non-negative integer token count (e.g. 400000, 400k, or 0).");
    worker.maxContext = parsedCap;
  }
  if (!values.runs) {
    if (!tty || Object.keys(worker).length) throw Error("Supply a worker name and --runs opencode, claude, codex, or antigravity for non-interactive add.");
    const rl = createInterface({ input: process.stdin, output: process.stdout });
    try {
      if (offer && !await yes(rl, "Add a Claude Workers worker now?")) return;
      ({ name, worker } = await guided(rl, name));
      makeDefault ||= await yes(rl, "Make it the default worker?");
    } finally { rl.close(); }
  }

  if (!name || !kinds.includes(worker.runs)) throw Error("Supply a worker name and --runs opencode, claude, codex, or antigravity.");
  if (worker.runs === "opencode" && !worker.agent) throw Error("OpenCode workers require --agent.");
  const parsed = readWorker(name, { ...worker, disabled: false });
  if (!parsed) throw Error("Start the worker name with a letter or digit and use only letters, digits, _, . or -.");
  // Report values the loader would silently replace or ignore so a typo never adds a different worker.
  for (const key of ["agent", "model", "effort", "instructions", "network", "maxContext"])
    if (worker[key] !== undefined && worker[key] !== parsed[key])
      throw Error("Invalid " + key + " for " + titled[worker.runs] + ". See docs/configuration.md.");
  const invalid = (await loadServer()).checkArgs({ prompt: "Validate worker", worker: name, agent: parsed.agent, model: parsed.model, effort: parsed.effort });
  if (invalid) throw Error(invalid);
  if (worker.runs === "claude" && worker.model === undefined) worker.model = parsed.model;
  if (makeDefault && worker.disabled) throw Error("A disabled worker cannot be the default.");

  await edit((raw, saved) => {
    if (Object.hasOwn(raw.workers, name) && (saved || name !== DEFAULT_AGENT)) throw Error("Worker " + name + " already exists.");
    const previous = workerSettings(raw).def;
    raw.workers[name] = worker;
    if (makeDefault) raw.default = name;
    else if (!Object.hasOwn(raw, "default") && previous && workerSettings(raw).def !== previous)
      raw.default = previous;
  });
  console.log("Added " + name + " to " + workerFile + ".");
}

async function main([command, ...args]) {
  if (command === "--help" || command === "-h" || command === "help") return console.log(HELP);
  if (command === "add") return add(args);
  if (command === "list" && !args.length) return list();
  if (!["remove", "default", "test"].includes(command) || args.length !== 1)
    throw Error(HELP);
  const [name] = args;
  if (command === "test") {
    const raw = configuration()?.raw; // Report malformed JSON instead of falling back to a stale list.
    const quota = raw?.workers[name]?.runs === "antigravity" ? " This uses Antigravity plan quota." : "";
    console.log("Testing " + name + " with a short read-only request…" + quota);
    const state = await (await loadServer()).testWorker(name);
    if (!state.ok) throw Error(state.reply || state.status);
    const answer = state.reply.split("\n\n---\n", 1)[0].trim();
    if (!/^[\s\p{P}]*pong[\s\p{P}]*$/iu.test(answer))
      throw Error(name + " answered, but did not return PONG: " + answer.slice(0, 200) + "\nLog: " + state.log);
    return console.log(name + " answered PONG.");
  }
  await edit(raw => {
    if (!Object.hasOwn(raw.workers, name)) throw Error("Unknown worker " + name + ".");
    if (command === "default") {
      if (!readWorker(name, raw.workers[name])) throw Error("Choose an enabled, valid worker as the default.");
      raw.default = name;
    } else {
      delete raw.workers[name];
      if (raw.default === name) delete raw.default;
    }
  });
  console.log(command === "default" ? "Default worker: " + name : "Removed " + name + ".");
}

try {
  await main(process.argv.slice(2));
} catch (e) {
  console.error(e.message);
  process.exitCode = 1;
}
