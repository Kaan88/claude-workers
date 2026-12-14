// The worker OpenCode profile. All callers (including the Claude Workers app's sign-in helper) use the same
// coordinator. Never let automatic CLI discovery start, replace or stop a managed service.
import { execFile, spawn } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, readdirSync, realpathSync, renameSync, rmSync, statSync, writeFileSync } from "node:fs";
import { createConnection, createServer } from "node:net";
import { request } from "node:http";
import { once } from "node:events";
import { homedir } from "node:os";
import { basename, delimiter, dirname, isAbsolute, join, relative, resolve, sep } from "node:path";
import { promisify } from "node:util";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { birth, independentNode, legacyBridge, legacyWorker, matches, memo, ownsPort, systemRoot } from "./process-identity.mjs";
import { effectiveMaxContext, workerSettings } from "./worker-config.mjs";

export function findOpencode() {
  if (process.env.OPENCODE_EXE) return process.env.OPENCODE_EXE;
  const exe = process.platform === "win32" ? "opencode.exe" : "opencode";
  for (const dir of [...(process.env.PATH || "").split(delimiter), join(homedir(), ".local", "bin")].filter(Boolean)) {
    for (const file of [join(dir, "node_modules", "@opencode", "cli", "bin", exe), join(dir, exe)])
      if (existsSync(file)) return file;
  }
  return exe;
}
export const home = resolve(process.env.WORKERS_HOME || join(homedir(), ".config", "claude-workers"));
// Before 4.0.0 the settings folder was ~/.config/opencode-bridge. It is never read here: while it is there and the
// new one is not, nothing may be started (that would make the new folder, and the setup would then leave the
// old one where it is), and the caller is told to run the setup, which moves it.
export function unmigrated() {
  if (process.env.WORKERS_HOME || existsSync(home)) return "";
  const old = join(homedir(), ".config", "opencode-bridge");
  return existsSync(old)
    ? `This installation has not been migrated to 4.0.0: its settings are still in ${old}, which this version does not read (it uses ${home}). Run the setup once (README, "Install or update in one step", or \`node install.mjs\` in the install folder); it moves the settings, the registrations and the permission rules to the new names. Then restart the Claude sessions.`
    : "";
}
const root = join(home, "job-service");
export const paths = {
  OPENCODE_CONFIG_DIR: resolve(process.env.WORKERS_OPENCODE_CONFIG_DIR || join(root, "config")),
  XDG_STATE_HOME: join(root, "state"),
  XDG_DATA_HOME: join(root, "data"), // in particular, never import a legacy auth.json from personal data
  OPENCODE_DB: join(root, "jobs.db"),
};
const src = resolve(process.env.OPENCODE_CONFIG_DIR || join(process.env.XDG_CONFIG_HOME || join(homedir(), ".config"), "opencode"));
const dst = paths.OPENCODE_CONFIG_DIR;
const registration = join(paths.XDG_STATE_HOME, "opencode", "service.json");
const contract = join(home, "job-service.json");
const manifest = join(root, "generation.json");
const modelLimitsFile = join(root, "model-limits.json");
const leases = join(root, "clients");
export const workerFile = resolve(process.env.WORKERS_FILE || join(home, "workers.json"));
const exe = findOpencode();
const json = file => JSON.parse(readFileSync(file, "utf8"));
const optional = file => {
  try { return json(file); } catch (e) { if (e.code === "ENOENT") return null; throw Error(`Invalid worker profile file: ${basename(file)}`); }
};
const pause = ms => Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
// Windows refuses to replace a file for the instant another process has it open to read.
function replace(tmp, file, beforeReplace) {
  for (let n = 0;; n++) {
    beforeReplace?.();
    try { return renameSync(tmp, file); }
    catch (e) {
      if (!["EPERM","EACCES","EBUSY"].includes(e.code) || n >= 80) { rmSync(tmp, { force: true }); throw e; }
      pause(Math.min(2 + n, 25));
    }
  }
}
export const atomicText = (file, text, beforeReplace) => {
  const tmp = `${file}.${randomUUID()}.tmp`;
  try {
    writeFileSync(tmp, text, { mode: 0o600 });
    replace(tmp, file, beforeReplace);
  } finally {
    rmSync(tmp, { force: true });
  }
};
export const atomic = (file, value, space) => atomicText(file, JSON.stringify(value, null, space) + "\n");
const magic = "@cortexkit/opencode-magic-context";
export function withoutMagic(config) {
  const isMagic = e => {
    const name = typeof e === "string" ? e : Array.isArray(e) ? e[0] : e?.name || e?.package;
    return name === magic || name?.startsWith?.(`${magic}@`);
  };
  const keys = ["plugins", "plugin"].filter(k => config[k]?.some?.(isMagic));
  const compactionOff = config?.compaction?.auto === false;
  if (!keys.length && !compactionOff) return null;
  const lean = { ...config, compaction: { ...config.compaction, auto: true } };
  if (keys.length) delete lean.compaction.prune;
  for (const k of keys) {
    lean[k] = config[k].filter(e => !isMagic(e));
    if (!lean[k].length) delete lean[k];
  }
  return lean;
}
function modelRefString(ref) {
  if (typeof ref === "string") return ref.split("#")[0].trim();
  if (ref && typeof ref === "object" && ref.providerID && (ref.id || ref.model))
    return `${ref.providerID}/${ref.id || ref.model}`;
  return "";
}
export function ownerModelContext(cfg, ref) {
  const slash = String(ref || "").indexOf("/");
  if (slash <= 0) return null;
  const provider = ref.slice(0, slash), id = ref.slice(slash + 1);
  for (const key of ["providers", "provider"]) {
    const ctx = cfg?.[key]?.[provider]?.models?.[id]?.limit?.context;
    if (typeof ctx === "number" && Number.isInteger(ctx) && ctx > 0) return ctx;
  }
  return null;
}
export function sourceModelContext(ref) {
  for (const name of ["opencode.json", "opencode.jsonc"]) {
    const file = join(src, name);
    if (!existsSync(file)) continue;
    try {
      const ctx = ownerModelContext(parseConfig(readFileSync(file, "utf8")), ref);
      if (ctx) return ctx;
    } catch { /* unreadable source config */ }
  }
  return null;
}
export function knownModelLimits() {
  try {
    const raw = optional(modelLimitsFile);
    if (!raw || typeof raw !== "object" || Array.isArray(raw)) return {};
    const out = Object.create(null);
    for (const [k, v] of Object.entries(raw))
      if (typeof v === "number" && Number.isInteger(v) && v > 0) out[k.toLowerCase()] = v;
    return out;
  } catch { return {}; }
}
export function activeCappedModels() {
  try {
    const raw = optional(manifest)?.cappedModels;
    return raw && typeof raw === "object" && !Array.isArray(raw) ? raw : {};
  } catch { return {}; }
}
export function recordModelLimits(models) {
  if (!Array.isArray(models) || !models.length) return false;
  const known = knownModelLimits();
  const capped = activeCappedModels();
  let changed = false;
  for (const m of models) {
    if (!m?.providerID || !m?.id) continue;
    const ctx = m.limit?.context;
    if (typeof ctx !== "number" || !Number.isInteger(ctx) || ctx <= 0) continue;
    const key = `${m.providerID}/${m.id}`.toLowerCase();
    if (capped[key] === ctx) continue;
    if (known[key] !== ctx) {
      known[key] = ctx;
      changed = true;
    }
  }
  if (changed) {
    try {
      mkdirSync(root, { recursive: true, mode: 0o700 });
      atomic(modelLimitsFile, known);
    } catch { /* best effort */ }
  }
  return changed;
}
export function needsCapRefresh(ref, cap) {
  if (!(cap > 0) || !ref?.includes("/")) return false;
  const key = ref.toLowerCase();
  const win = sourceModelContext(ref) ?? knownModelLimits()[key] ?? null;
  if (!win || win <= cap) return false;
  const active = activeCappedModels()[key];
  return !(typeof active === "number" && active > 0 && active <= cap);
}
export function resolveOpenCodeCaps(cfg, workersRaw, knownLimits = {}) {
  const settings = workerSettings(workersRaw || {});
  const byLower = new Map();
  for (const w of Object.values(settings.list)) {
    if (w.runs !== "opencode") continue;
    const cap = effectiveMaxContext(w, settings.maxContext);
    if (!(cap > 0)) continue;
    const ref = w.model
      || modelRefString((cfg?.agents || cfg?.agent)?.[w.agent]?.model)
      || modelRefString(cfg?.model);
    if (!ref || !ref.includes("/")) continue;
    const key = ref.toLowerCase();
    const win = ownerModelContext(cfg, ref) ?? knownLimits[key] ?? null;
    if (!win || win <= cap) continue;
    const existing = byLower.get(key);
    if (!existing || cap < existing.cap) byLower.set(key, { ref: existing?.ref || ref, cap });
  }
  const caps = {};
  for (const { ref, cap } of byLower.values()) caps[ref] = cap;
  return caps;
}
export function workerOpenCodeConfig(config, modelCaps = {}) {
  const entries = Object.entries(modelCaps).filter(([ref, cap]) =>
    typeof ref === "string" && ref.indexOf("/") > 0 && typeof cap === "number" && Number.isInteger(cap) && cap > 0);
  const lean = withoutMagic(config);
  if (!lean && !entries.length) return null;
  const doc = lean ? { ...lean } : { ...config, compaction: { ...config?.compaction, auto: true } };
  for (const [ref, cap] of entries) {
    const slash = ref.indexOf("/");
    const provider = ref.slice(0, slash), id = ref.slice(slash + 1);
    const key = doc.provider && Object.hasOwn(doc.provider, provider) && !(doc.providers && Object.hasOwn(doc.providers, provider))
      ? "provider" : "providers";
    const container = doc[key] && typeof doc[key] === "object" ? { ...doc[key] } : {};
    const prov = container[provider] && typeof container[provider] === "object" ? { ...container[provider] } : {};
    const models = prov.models && typeof prov.models === "object" ? { ...prov.models } : {};
    const model = models[id] && typeof models[id] === "object" ? { ...models[id] } : {};
    const limit = model.limit && typeof model.limit === "object" ? { ...model.limit } : {};
    limit.context = cap;
    if (typeof limit.input === "number" && limit.input > cap) limit.input = cap;
    if (typeof limit.output === "number" && limit.output > cap) limit.output = cap;
    model.limit = limit;
    models[id] = model;
    prov.models = models;
    container[provider] = prov;
    doc[key] = container;
  }
  return doc;
}
// Strip comments and trailing commas without changing strings (URLs and instructions often contain both).
function parseConfig(text) {
  const strings = /"(?:\\.|[^"\\])*"|\/\/[^\r\n]*|\/\*[\s\S]*?\*\//g;
  return JSON.parse(text.replace(/^\uFEFF/, "").replace(strings, s => s[0] === '"' ? s : " ")
    .replace(/"(?:\\.|[^"\\])*"|,(?=\s*[}\]])/g, s => s === "," ? "" : s));
}
const skip = /^(auth\.json|service(?:-[\w-]+)?\.json|node_modules|\.git)$|\.(bak|backup)|\.lock(?:$|\.(?:guard|claim)-)|\.(db|sqlite)(-wal|-shm)?$/i;
function canonical(file) {
  if (existsSync(file)) return realpathSync.native(file);
  const parent = dirname(file);
  if (parent === file) throw Error("Worker profile drive is unavailable.");
  return join(canonical(parent), basename(file));
}
const inside = (dir, file) => {
  const p = relative(dir, file);
  return !p || !(p === ".." || p.startsWith(`..${sep}`) || isAbsolute(p));
};
// Keep literal provider keys in the user's original config only. OpenCode
// expands the references in its private server, just like user-written {env:...}.
function providerSecrets(cfg, name) {
  const values={};
  function visit(obj, path) {
    if (!obj || typeof obj!=="object") return;
    for (const [k,v] of Object.entries(obj)) {
      const parts=[...path,k];
      if (typeof v==="string" && /^(apiKey|api[_-]key|x-api-key|authorization|authToken|accessToken|password)$/i.test(k) && v && !/^\{(?:env|file):[^}]+\}$/.test(v)) {
        const key="WORKERS_PROVIDER_"+createHash("sha256").update(JSON.stringify([name,...parts])).digest("hex").slice(0,24);
        values[key]=v; obj[k]=`{env:${key}}`;
      } else visit(v,parts);
    }
  }
  for (const k of ["providers","provider"]) visit(cfg[k],[k]);
  return values;
}
function readWorkersRaw() {
  try {
    const raw = JSON.parse(readFileSync(workerFile, "utf8"));
    return raw && typeof raw === "object" && !Array.isArray(raw) ? raw : {};
  } catch { return {}; }
}
function snapshot() {
  const files = new Map(), digest = createHash("sha256").update(JSON.stringify([src, dst]));
  const workersRaw = readWorkersRaw(), knownLimits = knownModelLimits();
  const cappedModels = Object.create(null);
  let sawConfig = false;
  function walk(dir, prefix, parents = new Set()) {
    const real = canonical(dir);
    if (parents.has(real) || [root,dst].some(p=>inside(canonical(p),real) || (prefix && inside(real,canonical(p))))) return;
    parents = new Set([...parents, real]);
    for (const e of readdirSync(dir, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name))) {
      const name = join(prefix, e.name), file = join(dir, e.name);
      if (skip.test(e.name)) continue;
      const entry = e.isSymbolicLink() ? statSync(file, {throwIfNoEntry:false}) : e;
      if (e.isSymbolicLink() && entry && (skip.test(basename(canonical(file))) ||
          [root,dst].some(dir=>inside(canonical(dir),canonical(file))))) continue;
      if (entry?.isDirectory()) { walk(file, name, parents); continue; }
      if (!entry?.isFile()) continue;
      let bytes = readFileSync(file);
      if (/^opencode\.jsonc?$/.test(name)) {
        sawConfig = true;
        let cfg;
        try { cfg = parseConfig(bytes.toString()); } catch { throw Error(`Could not parse ${name} for workers.`); }
        const caps = resolveOpenCodeCaps(cfg, workersRaw, knownLimits);
        for (const [ref, cap] of Object.entries(caps)) cappedModels[ref.toLowerCase()] = cap;
        const transformed = workerOpenCodeConfig(cfg, caps), doc = transformed || cfg;
        const values=providerSecrets(doc,name);
        digest.update(JSON.stringify(values));
        if (transformed || Object.keys(values).length) bytes = Buffer.from(JSON.stringify(doc, null, 2) + "\n");
      }
      digest.update(JSON.stringify([name, bytes.length])).update(bytes);
      files.set(name, bytes);
    }
  }
  if (existsSync(src)) walk(src, "");
  if (!sawConfig) {
    const caps = resolveOpenCodeCaps({}, workersRaw, knownLimits);
    if (Object.keys(caps).length) {
      for (const [ref, cap] of Object.entries(caps)) cappedModels[ref.toLowerCase()] = cap;
      const bytes = Buffer.from(JSON.stringify(workerOpenCodeConfig({}, caps), null, 2) + "\n");
      digest.update(JSON.stringify(["opencode.json", bytes.length])).update(bytes);
      files.set("opencode.json", bytes);
    }
  }
  return { files, hash: digest.digest("hex"), cappedModels };
}
function install(snap, previous) {
  mkdirSync(dst, { recursive: true, mode: 0o700 });
  for (const name of previous?.files || []) {
    if (!snap.files.has(name) && inside(canonical(dst), canonical(dirname(join(dst, name)))) && !skip.test(name))
      rmSync(join(dst, name), { force: true });
  }
  for (const [name, bytes] of snap.files) {
    const file = join(dst, name);
    if (!inside(canonical(dst), canonical(dirname(file)))) throw Error("Unexpected link in the generated worker config.");
    mkdirSync(dirname(file), { recursive: true, mode: 0o700 });
    const tmp = `${file}.${randomUUID()}.tmp`;
    writeFileSync(tmp, bytes, { mode: 0o600 }); replace(tmp, file);
  }
}

function installGeneration(snap, previous) {
  install(snap, previous);
  const gen = { hash: snap.hash, files: [...snap.files.keys()], pid: null, cappedModels: snap.cappedModels || {} };
  atomic(manifest, gen);
  return gen;
}
export function environment(svc, cwd, loadKeys=!svc) {
  const env = { ...process.env, ...paths, PWD: cwd };
  // Credentials for this connection only; don't inherit a calling OpenCode client's endpoint.
  for (const key of ["OPENCODE_PASSWORD", "OPENCODE_SERVER_PASSWORD", "OPENCODE_SESSION_ID", "OPENCODE_CONFIG", "OPENCODE_CONFIG_CONTENT"]) delete env[key];
  if (svc || !loadKeys) for (const k of Object.keys(env))
    if (/(_API_KEY|_AUTH_TOKEN|_ACCESS_TOKEN)$|^WORKERS_PROVIDER_/i.test(k)) delete env[k];
  if (svc) env.OPENCODE_PASSWORD = svc.password;
  if (loadKeys) for (const name of ["opencode.json","opencode.jsonc"]) {
    const file=join(src,name);
    if (!existsSync(file)) continue;
    try { Object.assign(env,providerSecrets(parseConfig(readFileSync(file,"utf8")),name)); }
    catch { /* a malformed edit can still use the last installed worker config */ }
  }
  return env;
}
export const targetArgs = svc => svc ? ["--server", svc.url] : ["--standalone"];
export async function api(svc, path, { method = "GET", body, timeout = 8000 } = {}) {
  if (!svc?.password || !/^http:\/\/127\.0\.0\.1:\d+$/.test(svc.url) || !await matches(svc))
    throw Error("Worker service listener could not be verified.");
  const port=Number(new URL(svc.url).port), signal=AbortSignal.timeout(timeout);
  const socket=createConnection({host:"127.0.0.1",port,signal});
  socket.on("error",()=>{}); // may close while the OS ownership check is in flight
  try {
    await once(socket,"connect");
    // Authenticate on this exact connection. Checking a listener then opening
    // a second socket would let a port rebound race inherit its Basic header.
    if (!await ownsPort(svc.pid,port,socket.localPort) || !await matches(svc) || socket.destroyed)
      throw Error("Worker service listener could not be verified.");
    const res=await new Promise((ok,fail)=>{
      const req=request(svc.url+path,{method,signal,createConnection:()=>socket,headers:{
        authorization:`Basic ${Buffer.from(`opencode:${svc.password}`).toString("base64")}`,
        "content-type":"application/json",connection:"close",
      }},ok);
      req.on("error",fail); req.end(body ? JSON.stringify(body) : undefined);
    });
    if (res.statusCode<200 || res.statusCode>=300) throw Error(`Worker OpenCode API returned HTTP ${res.statusCode}.`);
    if (res.statusCode===204) return null;
    const chunks=[];
    for await (const chunk of res) chunks.push(chunk);
    try { return JSON.parse(Buffer.concat(chunks).toString()); } catch { throw Error("Worker OpenCode API returned an invalid response."); }
  } finally { socket.destroy(); }
}
async function listener(address) {
  const server = createServer(socket => socket.destroy());
  await new Promise((ok, fail) => server.once("error", fail).listen({ ...address, exclusive: true }, ok));
  return server;
}
async function locked(action, dir = join(root, "admission")) {
  // Lamport's bakery: per-acquisition, never-reused filenames avoid stealing
  // a successor's lock. Publish choosing (0), then (ticket, unique name).
  const id = randomUUID(), file = join(dir,id);
  mkdirSync(dir,{recursive:true,mode:0o700});
  const self = {pid:process.pid,birth:await selfBirth(), ticket:0};
  const peers = async () => {
    const out = [];
    for (const name of readdirSync(dir)) {
      if (name === id || name.endsWith(".tmp")) continue;
      const path = join(dir,name), rec = optional(path);
      if (!rec) continue;
      if (!await matches(rec)) { rmSync(path,{force:true}); continue; }
      out.push({name,...rec});
    }
    return out;
  };
  atomic(file,self);
  try {
    self.ticket = 1+Math.max(0,...(await peers()).map(x=>x.ticket));
    atomic(file,self);
    // Later contenders necessarily choose a higher ticket.
    for (const until=Date.now()+120000;;) {
      if (!(await peers()).some(x=>!x.ticket || x.ticket<self.ticket || x.ticket===self.ticket && x.name<id)) break;
      if (Date.now()>until) throw Error("Worker profile is blocked by another coordinator.");
      await delay(60);
    }
    return await action();
  } finally { rmSync(file,{force:true}); }
}
const selfBirth = memo(() => birth(process.pid));
async function healthy(svc, timeout=1500) {
  try { return (await api(svc, "/api/info", { timeout })).pid === svc.pid; } catch { return false; }
}
function publish(svc) {
  const value = { version: 1, env: paths, registration, sourceConfig: src, workers: workerFile, address: svc?.url || null };
  let last;
  try { last=optional(contract); } catch { /* repair derived public state */ }
  if (JSON.stringify(last) !== JSON.stringify(value)) atomic(contract, value);
}
function registered() {
  try { return optional(registration); } catch { return null; } // OpenCode writes in place
}
function endpoint(gen) {
  const r = registered();
  return r?.pid === gen?.pid && r?.url === `http://127.0.0.1:${gen.port}` ? {...r,birth:gen.birth} : null;
}
async function readers(svc) {
  const clients = [], held=new Set(), stale=[];
  for (const f of readdirSync(leases)) {
    if (f.endsWith(".tmp")) continue;
    const file = join(leases,f);
    let rec, text;
    // A lease that cannot be read this instant is its owner's to keep: never delete on a failed read.
    try { text = readFileSync(file,"utf8"); }
    catch (error) { if (error.code !== "ENOENT") clients.push(f); continue; }
    try { rec = JSON.parse(text); } catch { /* not one of this version's */ }
    // 3.4.0 wrote empty leases and knows nothing of this coordinator: it would stop, replace or
    // bypass the supervised service. Its lease cannot be honoured, so do not run beside it.
    const pid = Number(f.split("-")[0]);
    if (!text.trim() && await legacyBridge(pid))
      throw Error(`An older bridge (3.4.0, process ${pid}) is still using the worker profile. Close or restart the Claude session that runs it, then retry.`);
    if (await matches(rec) || (f.endsWith("-private") && await matches(rec?.child))) {
      clients.push(f); if (rec.session) held.add(rec.session); continue;
    }
    stale.push({file,rec});
  }
  for (const {file,rec} of stale) {
    if ((rec?.session || rec?.title) && !held.has(rec.session)) {
      if (!svc) continue; // replacement services may recover unfinished sessions from jobs.db
      const active = (await api(svc,"/api/session/active")).data;
      let session=rec.session;
      // The bridge may die before `run` emits its first event. A unique
      // pre-recorded title identifies that run without touching other jobs.
      if (!session) for (const id of Object.keys(active)) {
        if (!held.has(id) && (await api(svc,`/api/session/${encodeURIComponent(id)}`)).data?.title===rec.title) { session=id; break; }
      }
      if (session && Object.hasOwn(active,session)) {
        await interrupt(svc,session);
        // An interrupt is accepted at once and takes effect a moment later.
        for (const end=Date.now()+5000; Object.hasOwn((await api(svc,"/api/session/active")).data,session); await delay(150))
          if (Date.now()>end) throw Error("Worker service is blocked by a previous session still stopping.");
      } else if (await matches(rec.child)) { clients.push(basename(file)); continue; }
    }
    rmSync(file,{force:true});
  }
  return clients;
}
export const interrupt = (svc,id) => api(svc,`/api/session/${encodeURIComponent(id)}/interrupt`,{method:"POST"});
// `gen` is the manifest as just read under admission. While `stopping` is recent nobody is given
// the service; once the process is gone its identity is forgotten, so that a later process with
// the same PID can never be taken for it.
async function stopIdle(svc, gen) {
  if (Object.keys((await api(svc,"/api/session/active")).data).length) return false;
  gen.stopping=Date.now(); atomic(manifest,gen);
  await promisify(execFile)(exe,["service","stop"],{cwd:root,env:environment(null,root,false),timeout:12000,windowsHide:true});
  for (const end=Date.now()+3000; await matches(svc) && Date.now()<end;) await delay(80);
  if (await matches(svc)) return false;
  forget(gen);
  return true;
}
function forget(gen) {
  gen.pid=null; gen.birth=null; delete gen.stopping; atomic(manifest,gen);
}

// A job can finish after the last waiter cancelled or took the old copy.
// Refresh on release too, under admission and with the same idle checks.
async function refreshAfterRelease(svc) {
  if (!optional(manifest)?.configDrain) return;
  await locked(async () => {
    const gen = optional(manifest);
    if (!gen?.configDrain || gen.stopping || gen.pid !== svc.pid || gen.birth !== svc.birth ||
        !await matches(svc) || (await readers(svc)).length) return;
    const snap = snapshot();
    if (gen.hash !== snap.hash && await stopIdle(svc, gen)) {
      publish(null);
      installGeneration(snap, gen);
    }
  });
}

function definesInSnapshot(snap, kind, name) {
  if (kind === "agent" && ["agent", "agents"].some(folder => snap.files.has(join(folder, name + ".md"))))
    return true;
  for (const file of ["opencode.json", "opencode.jsonc"]) {
    if (!snap.files.has(file)) continue;
    const config = parseConfig(snap.files.get(file).toString());
    if (kind === "agent" && Object.hasOwn({ ...config.agent, ...config.agents }, name)) return true;
    if (kind === "model") {
      const slash = name.indexOf("/");
      const provider = { ...config.provider, ...config.providers }[name.slice(0, slash)];
      if (slash > 0 && Object.hasOwn(provider?.models ?? {}, name.slice(slash + 1))) return true;
    }
  }
  return false;
}

async function configBlocker(svc, snap, { cwd, pickAgent, model, defaultModel }) {
  await warm(svc, cwd);
  const { data: agents } = await api(svc, `/api/agent?directory=${encodeURIComponent(cwd)}`);
  const agent = pickAgent(agents);
  const current = agents.find(entry => entry.id === agent);
  const missing = (kind, name) => `Waiting for the updated config: ${kind} "${name}" ${definesInSnapshot(snap, kind, name)
    ? "is defined in the updated source but is missing from the current OpenCode service"
    : "is missing from the current OpenCode service"}.`;
  if (!current) return missing("agent", agent);
  const ref = model || (current.model?.providerID && current.model?.id && `${current.model.providerID}/${current.model.id}`) ||
    configModel(agent) || defaultModel;
  if (ref?.includes("/") && !(await listedModels(svc, cwd)).some(entry =>
    `${entry.providerID}/${entry.id}`.toLowerCase() === ref.toLowerCase())) return missing("model", ref);
  return "";
}
// True once the child is known not to run (it never started, or its exit was seen).
async function ended(child, tree=false) {
  if (!child?.pid || child.exitCode!==null || child.signalCode!==null) return true;
  const gone=new Promise(ok=>child.once("exit",()=>ok(true)));
  // A hung server may have tool processes below it.
  if (tree && process.platform==="win32")
    spawn(join(systemRoot,"System32","taskkill.exe"),["/PID",String(child.pid),"/T","/F"],
      {windowsHide:true,stdio:"ignore",env:{SystemRoot:systemRoot}}).on("error",()=>child.kill());
  else child.kill("SIGKILL");
  return Promise.race([gone,delay(5000,false)]);
}
// An independent supervisor owns the actual child handle and idle clock even
// after every bridge exits. Admission fences delayed/superseded launch requests.
export async function supervise(token) {
  let child, gen;
  await locked(async()=>{
    gen=optional(manifest);
    if (gen?.launch!==token) { gen=null; return; }
    // If the supervisor itself is hard-killed between spawn and recording
    // the child's creation time, no successor can know jobs.db is free.
    gen.spawning=true; atomic(manifest,gen);
    try {
      // The service runs only workers: a copy of this bridge that an MCP entry of OpenCode's config starts under
      // it sees the mark and refuses to hand work on (see `workerAbove` in server.mjs).
      child=spawn(exe,["serve","--service","--hostname","127.0.0.1","--port",String(gen.port)],
        {cwd:root,env:{...environment(null,root),WORKERS_INSIDE_WORKER:"the worker service"},stdio:"ignore",windowsHide:true});
      child.on("error",()=>{});
      gen.pid=child.pid || null; gen.birth=await birth(gen.pid);
    } catch (e) {
      // This process holds the child: when it never ran or was seen to exit, jobs.db is free
      // and the guard above must not outlive the failure.
      if (!await ended(child)) throw e;
      child=null; gen.pid=null; gen.birth=null;
    }
    gen.launch=null; delete gen.spawning; atomic(manifest,gen);
  });
  if (!child?.pid || !gen?.birth) return;
  const idleMs=Number(process.env.WORKERS_OPENCODE_SERVICE_IDLE_MS)||600000;
  const hungMs=Number(process.env.WORKERS_OPENCODE_SERVICE_HUNG_MS)||90000;
  let idleSince=Date.now(), deaf=null, answered=false;
  const stopped=new AbortController();
  child.once("exit",()=>stopped.abort());
  const mine=()=>{ const cur=optional(manifest); return cur?.pid===gen.pid && cur.birth===gen.birth ? cur : null; };
  while (child.exitCode===null && child.signalCode===null) {
    try { await delay(Math.min(deaf ? 10000 : 30000,idleMs),undefined,{signal:stopped.signal}); }
    catch (e) { if (stopped.signal.aborted) break; throw e; }
    try { await locked(async()=>{
      const cur=mine();
      if (!cur || !await matches(gen)) return;
      const svc=endpoint(gen);
      if (!svc || !await healthy(svc,Math.min(5000,hungMs))) {
        // Alive but silent reserves jobs.db and fails every job. Only this process can end
        // exactly that server; a first start gets longer than a server that has answered before.
        idleSince=null; deaf ??= Date.now();
        if (Date.now()-deaf>=hungMs*(answered ? 1 : 3)) await ended(child,true);
        return;
      }
      deaf=null; answered=true;
      if ((await readers(svc)).length || Object.keys((await api(svc,"/api/session/active")).data).length) idleSince=null;
      else {
        if (cur.configDrain && !cur.stopping) {
          const snap = snapshot();
          if (snap.hash !== cur.hash && await stopIdle(svc, cur)) {
            publish(null);
            installGeneration(snap, cur);
            return;
          }
        }
        idleSince ??= Date.now();
        if (Date.now()-Math.max(idleSince,statSync(leases).mtimeMs)>=idleMs && await stopIdle(svc,cur)) publish(null);
      }
    }); } catch { idleSince=null; }
  }
  await locked(async()=>{
    const cur=mine();
    if (cur) { forget(cur); publish(null); }
  });
}

// `cancelled()` ends a wait; `waiting(text)` says why a job is held back.
export async function acquire({cancelled, waiting, waitForConfig=true, continuing=false, configJob}={}) {
  let attempted=false, waited=0, stops=0, queued=false;
  let drainStarted, checked, waitingMessage, waitDeadline;
  const configuredWait = Number(process.env.WORKERS_CONFIG_DRAIN_WAIT_MS);
  const drainWait = Number.isFinite(configuredWait) && configuredWait >= 0 ? configuredWait : 120000;
  const fallbackLimit = 3;
  // Longer than the supervisor takes to end a server that stopped answering.
  const deadline=Date.now()+150000;
  const chainMs=Number(process.env.WORKERS_OPENCODE_STANDALONE_CHAIN_MS)||600000;
  // before the admission lock, which makes the folder
  const old=unmigrated();
  if (old) throw Error(old);
  const drainMessage = "Waiting for OpenCode workers to finish so the worker service can load the updated config.";
  const previousConfigNote = "using the previous OpenCode config; the update loads once running OpenCode jobs finish";
  const checkDrainTimeout = () => {
    if (waitDeadline !== undefined && Date.now() >= waitDeadline)
      throw Object.assign(Error(waitingMessage || drainMessage), {code:"WORKER_CONFIG_TIMEOUT"});
  };
  const waitForDrain = (message=drainMessage, canFallBack=false) => {
    if (!waitForConfig) throw Object.assign(Error(message), {code:"WORKER_CONFIG_DRAINING"});
    drainStarted ??= Date.now();
    waitDeadline = canFallBack ? undefined : configJob?.deadline;
    if (waitingMessage !== message) {
      waitingMessage = message;
      waiting?.(message);
    }
    checkDrainTimeout();
    queued=true;
    return null;
  };
  const admit=async () => {
    checkDrainTimeout();
    for (const source of [src, join(homedir(), ".config", "opencode")].map(canonical)) {
      const dest = canonical(dst);
      if (inside(source, dest) || inside(dest, source) || inside(source, canonical(root)))
        throw Error("The worker profile and personal config directories must be separate.");
    }
    mkdirSync(leases, { recursive: true, mode: 0o700 });
    let gen=optional(manifest), svc=null, note="", previousConfig=false;
    if (gen?.spawning) throw Error("Worker launch was interrupted before ownership was recorded. Verify the worker service is stopped before resetting its generation.");
    if (gen?.launch) {
      if (Date.now()-gen.requested<30000) return null;
      gen.launch=null; atomic(manifest,gen); attempted=true;
    }
    if (await matches(gen)) {
      if (gen.stopping) {
        // It was asked to stop: no new work on it while it goes.
        if (Date.now()-gen.stopping<15000) return null;
        delete gen.stopping; atomic(manifest,gen); // the stop did not take
      }
      svc=endpoint(gen);
      if (!svc || !await healthy(svc,waited ? 6000 : 1500)) {
        waited++;
        if (Date.now()<deadline) return null;
        throw Error("Worker service is alive but not responding; jobs.db is reserved. Its supervisor ends a service that stays silent; retry in a few minutes.");
      }
    } else {
      // An active pre-upgrade listener cannot be adopted on PID alone.
      const r=registered();
      if (!gen?.birth && r?.url===`http://127.0.0.1:${gen?.port}` && await legacyWorker(r.pid,gen.port))
        throw Error(`A worker service that this bridge did not start is running unsupervised (process ${r.pid}, port ${gen.port}), most likely left by an older bridge (3.4.0). Close or restart every Claude session that still runs the old bridge, end that process, then retry.`);
      if (gen?.pid || gen?.stopping) forget(gen);
    }
    const clients=await readers(svc);
    let snap;
    try { snap=snapshot(); }
    catch (e) { if (!gen) throw e; note="Worker config could not be refreshed; using its last installed copy."; }
    if (snap && gen?.hash !== snap.hash && !(svc && continuing)) {
      // A second service could recover jobs still owned by this one from jobs.db.
      // Drain leases on a live service. After it has exited, only standalone
      // clients can still be using the database.
      if (svc && !gen.configDrain) {
        gen.configDrain = { fallbacks: 0 };
        atomic(manifest, gen);
      }
      if (svc && !clients.length) {
        if (stops>=2) throw Error("The idle worker service did not stop for a config refresh. Retry once it has stopped.");
        let stopped;
        try { stopped=await stopIdle(svc,gen); }
        catch (error) {
          // The stop may have taken effect despite a failed acknowledgement.
          if (!gen.stopping) throw Error("Could not verify that the OpenCode worker service is idle for a config refresh.", {cause:error});
        }
        if (stopped) svc=null;
        else if (gen.stopping) {
          stops++;
          return waitForDrain();
        }
      }
      if (svc) {
        if (!waitForConfig || !configJob) return waitForDrain();
        drainStarted ??= Date.now();
        if (checked?.pid !== svc.pid || checked.birth !== svc.birth || checked.hash !== snap.hash) {
          try { checked = { pid: svc.pid, birth: svc.birth, hash: snap.hash, message: await configBlocker(svc, snap, configJob) }; }
          catch { return waitForDrain("Waiting for the updated config; the current OpenCode catalog could not be verified."); }
        }
        if (checked.message) return waitForDrain(checked.message);
        if (gen.configDrain.fallbacks >= fallbackLimit)
          return waitForDrain("Waiting for OpenCode workers to finish; the previous config has reached its fallback limit.");
        if (Date.now() - drainStarted < drainWait) return waitForDrain(drainMessage, true);
        previousConfig=true;
        note=previousConfigNote;
      } else if (clients.some(f=>f.endsWith("-private"))) {
        return waitForDrain();
      }
    }
    if (!svc) {
      if (snap && (!gen || gen.hash !== snap.hash)) {
        gen = installGeneration(snap, gen);
      }
      // Standalone runs open jobs.db themselves, as every job did before 3.4.0, and may overlap.
      // A service is never launched beside one, and a standalone run is only granted here, with
      // no live service. So that overlapping runs cannot keep the service away for good, after a
      // while newcomers wait for the runs to drain instead of joining them.
      if (clients.some(f=>f.endsWith("-private"))) {
        if (Date.now()-(gen.privateSince||0)>=chainMs) {
          queued=true; waiting?.("Waiting for standalone workers to finish so that the worker service can start.");
          return null;
        }
        note="Worker service is unavailable while standalone workers run; using standalone for this job.";
      } else if (!attempted) {
        attempted=true;
        const sock=await listener({host:"127.0.0.1",port:0}); gen.port=sock.address().port; await new Promise(ok=>sock.close(ok));
        gen.launch=randomUUID(); gen.requested=Date.now(); atomic(manifest,gen);
        const env={...process.env}; delete env.OPENCODE_PASSWORD; delete env.OPENCODE_SERVER_PASSWORD;
        try { await independentNode(fileURLToPath(new URL("./supervisor.mjs",import.meta.url)),[gen.launch],root,env); return null; }
        catch { gen.launch=null; atomic(manifest,gen); }
      }
      if (!note) note="Worker service failed to start; using standalone for this job.";
      if (!clients.some(f=>f.endsWith("-private"))) { gen.privateSince=Date.now(); atomic(manifest,gen); }
    }
    if (!gen) throw Error("Cannot establish ownership of the worker service profile.");
    publish(svc);
    const file = join(leases, `${process.pid}-${randomUUID()}-${svc ? "service" : "private"}`);
    const rec={pid:process.pid,birth:await selfBirth()};
    if (previousConfig) {
      gen.configDrain.fallbacks++;
      atomic(manifest, gen);
    }
    atomic(file,rec);
    let abandoned=false, released=false;
    return {svc,note,previousConfig, track(session) { if (svc && session!==rec.session) { rec.session=session; atomic(file,rec); } },
      starting(title,session) { if (svc) { Object.assign(rec,{title,session}); atomic(file,rec); } },
      async bindClient(pid) {
        const stamp=await birth(pid); if (!released && !abandoned && stamp) { rec.child={pid,birth:stamp}; atomic(file,rec); }
      },
      abandon() { if (released || abandoned) return; abandoned=true; atomic(file,{...rec,pid:null}); },
      release() {
        if (released) return;
        released=true;
        if (abandoned) return;
        rmSync(file,{force:true});
        if (svc) void refreshAfterRelease(svc).catch(() => {}); // another admission can retry a failed refresh
      }};
  };
  for (;;) {
    if (cancelled?.()) throw Error("Cancelled while waiting for the worker service.");
    const result=await locked(admit);
    if (result) { if (queued) waiting?.(""); return result; }
    const untilFallback = configJob && drainStarted !== undefined ? drainWait - (Date.now() - drainStarted) : 0;
    const untilTimeout = waitDeadline === undefined ? Infinity : Math.max(1, waitDeadline - Date.now());
    await delay(queued ? Math.min(1000, untilFallback > 0 ? untilFallback : Infinity, untilTimeout) : 200);
  }
}
export async function using(fn, options) {
  const lease = await acquire(options);
  try { return await fn(lease.svc,lease); } finally { lease.release(); }
}
// Use the integration list, NOT credential.list/auth export (those can return secret values).
export async function integrations(svc, cwd) {
  if (svc) {
    await warm(svc, cwd);
    return (await api(svc, `/api/integration?directory=${encodeURIComponent(cwd)}`)).data;
  }
  // auth list itself waits for cold provider plugins, unlike `api integration.list`.
  const { stdout } = await promisify(execFile)(exe, ["auth", "list", "--format", "json", "--standalone"],
    { env: environment(null, cwd), cwd, timeout: 15000, windowsHide: true, maxBuffer: 8e6 });
  const result = JSON.parse(stdout); return result.data ?? result;
}
export async function warm(svc, cwd) {
  // Same cold-location barrier as v2.4.1's auth list. Otherwise a fresh service
  // transiently reports zero integrations, even when this DB has saved keys.
  for (const until = Date.now() + 5000; Date.now() < until;) {
    if ((await api(svc, `/api/plugin?directory=${encodeURIComponent(cwd)}`)).data?.length) break;
    await delay(50);
  }
}
const keyName = /^(apiKey|api[_-]key|x-api-key|authorization|authToken|accessToken|password)$/i;
// What a config says about one provider's sign-in: true when it carries a key that resolves or
// names its own endpoint without one, false when its key points at a variable that is not set,
// undefined when it says nothing (a mention with only models or options).
export function configSignIn(entry, env=process.env) {
  const keys=[];
  (function visit(obj) {
    if (!obj || typeof obj!=="object") return;
    for (const [k,v] of Object.entries(obj)) if (typeof v==="string" && keyName.test(k)) keys.push(v); else visit(v);
  })(entry);
  if (keys.length) return keys.every(v => {
    const ref=/^\{env:([^}]+)\}$/.exec(v);
    return ref ? ref[1].startsWith("WORKERS_PROVIDER_") || !!env[ref[1]] : !!v;
  });
  return typeof (entry?.options?.baseURL ?? entry?.api)==="string" ? true : undefined;
}
function* providerConfigs(cwd) {
  for (const dir of [dst,cwd,join(cwd,".opencode")]) for (const name of ["opencode.json","opencode.jsonc"]) {
    let cfg;
    try { cfg=parseConfig(readFileSync(join(dir,name),"utf8")); } catch { continue; }
    yield* Object.entries({...cfg?.providers,...cfg?.provider});
  }
}

export function providerBaseURLs(cwd) {
  const bases=new Map();
  for (const [id,entry] of providerConfigs(cwd)) {
    const base=entry?.settings?.baseURL ?? entry?.options?.baseURL ?? entry?.baseURL ?? entry?.api;
    if (typeof base === "string" && base) bases.set(id,base);
  }
  return bases;
}

export async function listedModels(svc,cwd) {
  if (svc) return (await api(svc,`/api/model?directory=${encodeURIComponent(cwd)}`)).data;
  const {stdout}=await promisify(execFile)(exe,["models","--standalone"],{cwd,env:environment(null,cwd),timeout:20000,windowsHide:true,maxBuffer:8e6});
  return stdout.split(/\r?\n/).map(line => /^([^/\s]+)\/(\S+)$/.exec(line.trim())).filter(Boolean)
    .map(([,providerID,id]) => ({providerID,id}));
}

// `auth list` excludes providers supplied solely by config. Count configured sign-in
// only when the provider is also listed by the selected OpenCode runtime.
export async function availableProviders(svc,cwd,models) {
  const listed=new Set((models ?? await listedModels(svc,cwd)).map(m=>m.providerID));
  const found=new Map();
  for (const [id,entry] of providerConfigs(cwd)) {
    const state=configSignIn(entry);
    if (state!==undefined && listed.has(id)) found.set(id,state);
  }
  return found;
}
export function signInStatus(rows, provider, available) {
  const row = rows.find(r => r.id === provider);
  if (row?.connections?.some(c=>c.type==="env")) return "Signed in via environment";
  const selected = row?.connections?.find(c => c.type === "credential");
  if (selected?.status?.status === "needs_auth") return "Sign in again";
  if (selected) return "Signed in";
  if (available?.get(provider)===true) return "No sign-in required";
  if (available?.get(provider)===false) return "Missing";
  if (row?.methods?.length || row?.connections?.length || ["openai", "deepseek", "anthropic"].includes(provider)) return "Missing";
  return "No sign-in required";
}
export function configModel(agent) {
  const files = ["opencode.json", "opencode.jsonc"].map(n => join(dst, n)).filter(existsSync);
  let model, agentModel;
  for (const file of files) {
    const cfg = parseConfig(readFileSync(file, "utf8"));
    model = cfg.model ?? model;
    agentModel = (cfg.agents || cfg.agent)?.[agent]?.model ?? agentModel;
  }
  const ref = agentModel || model;
  return (typeof ref === "string" ? ref : ref?.providerID && (ref.id || ref.model) ? `${ref.providerID}/${ref.id || ref.model}` : "").split("#")[0];
}

// Explicit, bounded retention: only old archived histories, only in our DB, under
// the admission lock so a queued continuation cannot start during a deletion.
export async function pruneArchived(days) {
  if (!Number.isInteger(days) || days < 1) throw Error("Specify a positive number of days.");
  return using(svc => locked(async () => {
    if (!svc || (await readers(svc)).length !== 1 || Object.keys((await api(svc, "/api/session/active")).data).length)
      throw Error("Prune needs an idle worker service.");
    const rows = (await api(svc, "/api/session?archived=true&order=asc&limit=100")).data;
    const cutoff = Date.now() - days * 86400000;
    let n = 0;
    for (const s of rows) {
      if (!s.time?.archived || !(s.time.updated < cutoff && s.time.archived < cutoff)) continue;
      const id = encodeURIComponent(s.id);
      // OpenCode removal cascades. Never delete a younger or unarchived child.
      if ((await api(svc, `/api/session?parentID=${id}&limit=1`)).data.length) continue;
      await api(svc, `/api/session/${id}`, { method: "DELETE" });
      n++;
    }
    return n;
  }));
}
