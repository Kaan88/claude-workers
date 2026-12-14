// Shared workers.json rules for the bridge and terminal configuration.
import { readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

export const DEFAULT_AGENT = process.env.WORKERS_OPENCODE_AGENT || "deepseek-flash";
export const LEGACY_WORKERS_FILE = process.env.WORKERS_CLAUDE_FILE || join(homedir(), ".claude", "claude-workers.json");
export const CLAUDE_ALIASES = ["fable", "opus", "sonnet", "haiku"];
export const CLAUDE_EFFORTS = ["low", "medium", "high", "xhigh", "max"];
export const CODEX_EFFORTS = ["low", "medium", "high", "xhigh", "max", "ultra"];
export const AGY_EFFORTS = ["none", "low", "medium", "high", "xhigh", "max"];
export const CODEX_MODEL = /^[A-Za-z0-9][\w.:-]*$/;
const WORKER_NAME = /^[A-Za-z0-9][\w.-]*$/;

// One entry of a workers file as the bridge uses it, or null when it is switched off or incomplete.
export function readWorker(name, w, legacy = false) {
  if (!WORKER_NAME.test(name) || !w || typeof w !== "object" || w.disabled) return null;
  const runs = legacy ? "claude" : w.runs;
  const base = { name, runs, readOnly: !!w.readOnly, description: String(w.description || "").slice(0, 200) };
  if (runs === "claude")
    return { ...base, model: CLAUDE_ALIASES.includes(w.model) ? w.model : "sonnet", effort: CLAUDE_EFFORTS.includes(w.effort) ? w.effort : "", instructions: String(w.instructions || "") };
  if (runs === "codex")
    return { ...base, model: typeof w.model === "string" && CODEX_MODEL.test(w.model) ? w.model : "", effort: CODEX_EFFORTS.includes(w.effort) ? w.effort : "", instructions: String(w.instructions || ""), network: w.network === true };
  if (runs === "antigravity")
    return { ...base, model: typeof w.model === "string" && CODEX_MODEL.test(w.model) ? w.model : "", effort: AGY_EFFORTS.includes(w.effort) ? w.effort : "", agent: typeof w.agent === "string" && WORKER_NAME.test(w.agent) ? w.agent : "", instructions: String(w.instructions || ""), network: w.network === true };
  if (runs !== "opencode" || typeof w.agent !== "string" || !w.agent) return null;
  return { ...base, agent: w.agent, model: typeof w.model === "string" ? w.model.replace(/#.*$/, "") : "", effort: typeof w.effort === "string" ? w.effort : "" };
}

export function implicitWorkers(legacy) {
  if (legacy === undefined) {
    try { legacy = JSON.parse(readFileSync(LEGACY_WORKERS_FILE, "utf8")); }
    catch (error) { if (error.code === "ENOENT") legacy = {}; else throw error; }
  }
  const workers = Object.assign(Object.create(null), { [DEFAULT_AGENT]: { runs: "opencode", agent: DEFAULT_AGENT } });
  for (const [name, worker] of Object.entries(legacy.workers || {})) {
    if (name !== DEFAULT_AGENT)
      workers[name] = worker && typeof worker === "object" && !Array.isArray(worker) ? { ...worker, runs: "claude" } : worker;
  }
  return { workers };
}

export function workerSettings(raw) {
  const list = Object.create(null);
  for (const [name, worker] of Object.entries(raw.workers || {})) {
    const entry = readWorker(name, worker);
    if (entry) list[name] = entry;
  }
  const def = (typeof raw.default === "string" && list[raw.default]?.name)
    || Object.values(list).find((w) => w.runs === "opencode")?.name || Object.keys(list)[0] || "";
  return {
    list,
    def,
    accounts: Array.isArray(raw.claudeAccounts) ? raw.claudeAccounts.filter((d) => typeof d === "string" && d) : [],
    use: typeof raw.claudeWorkersUse === "string" && raw.claudeWorkersUse ? raw.claudeWorkersUse : "same",
    magic: raw.magicContextInJobs === true,
    quotaReserve: Number.isFinite(raw.quotaReserve) && raw.quotaReserve >= 0 && raw.quotaReserve <= 100 ? raw.quotaReserve : 5,
  };
}
