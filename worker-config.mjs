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

// Known context window sizes (in tokens) for Claude Code's built-in aliases.
// Standard haiku is 200k; opus, sonnet and fable have 1M variants.
export const CLAUDE_MODEL_WINDOWS = Object.freeze({
  fable: 1_000_000,
  opus: 1_000_000,
  sonnet: 1_000_000,
  haiku: 200_000,
});
export const CLAUDE_MIN_COMPACT_WINDOW = 100_000;

export function validMaxContext(value) {
  return typeof value === "number" && Number.isInteger(value) && value >= 0 && value <= Number.MAX_SAFE_INTEGER;
}

// Parses CLI or form token counts such as "400000", "400k", "1m", or "0". Returns an integer or null.
export function parseMaxContextInput(raw) {
  const s = String(raw ?? "").trim();
  if (!s) return null;
  const m = /^(\d+)(?:([km]))?$/i.exec(s);
  if (!m) return null;
  const n = Number(m[1]);
  const mult = m[2] ? (m[2].toLowerCase() === "m" ? 1_000_000 : 1_000) : 1;
  const tokens = n * mult;
  return validMaxContext(tokens) ? tokens : null;
}

export function effectiveMaxContext(worker, defaultMaxContext = 0) {
  if (worker && Object.hasOwn(worker, "maxContext") && validMaxContext(worker.maxContext)) return worker.maxContext;
  return validMaxContext(defaultMaxContext) ? defaultMaxContext : 0;
}

export function formatTokens(tokens) {
  if (!Number.isFinite(tokens) || tokens <= 0) return "";
  if (tokens >= 1_000_000) {
    if (tokens % 1_000_000 === 0) return `${tokens / 1_000_000}M`;
    if (tokens % 100_000 === 0) return `${(tokens / 1_000_000).toFixed(1)}M`;
  }
  if (tokens >= 1_000) return `${Math.round(tokens / 1_000)}k`;
  return String(Math.round(tokens));
}

// Computes effective context window, cap behavior, runner overrides and compact tool-description text.
export function computeContextCap({ runs, model = "", window = null, cap = 0, personalOpenCode = false } = {}) {
  const win = typeof window === "number" && Number.isInteger(window) && window > 0 ? window : null;
  const limit = validMaxContext(cap) ? cap : 0;
  if (runs === "codex") {
    const applied = limit > 0 && (win === null || win > limit);
    const effectiveCap = applied ? limit : win;
    const fact = applied
      ? (win ? `context ${formatTokens(win)}, compacts at ${formatTokens(limit)}` : `compacts at ${formatTokens(limit)}`)
      : (win ? `context ${formatTokens(win)}` : "");
    return { window: win, cap: limit, effectiveCap, supported: true, applied, codexLimit: applied ? limit : null, openCodeLimit: null, env: {}, fact };
  }
  if (runs === "opencode") {
    if (personalOpenCode) {
      const fact = win ? (limit > 0 && win > limit ? `context ${formatTokens(win)}, not capped in personal mode` : `context ${formatTokens(win)}`) : "";
      return { window: win, cap: limit, effectiveCap: win, supported: false, applied: false, codexLimit: null, openCodeLimit: null, env: {}, fact };
    }
    const applied = limit > 0 && win !== null && win > limit;
    const effectiveCap = applied ? limit : win;
    const fact = applied
      ? `context ${formatTokens(win)}, compacts at ${formatTokens(limit)}`
      : (win ? `context ${formatTokens(win)}` : "");
    return { window: win, cap: limit, effectiveCap, supported: true, applied, codexLimit: null, openCodeLimit: applied ? limit : null, env: {}, fact };
  }
  if (runs === "claude") {
    const resolvedWin = win ?? CLAUDE_MODEL_WINDOWS[String(model || "").toLowerCase()] ?? null;
    const applied = limit > 0 && (resolvedWin === null || resolvedWin > limit);
    const effectiveCap = applied ? limit : resolvedWin;
    const env = {};
    if (applied) {
      if (limit >= CLAUDE_MIN_COMPACT_WINDOW) {
        env.CLAUDE_CODE_AUTO_COMPACT_WINDOW = String(limit);
      } else {
        env.CLAUDE_CODE_AUTO_COMPACT_WINDOW = String(CLAUDE_MIN_COMPACT_WINDOW);
        env.CLAUDE_AUTOCOMPACT_PCT_OVERRIDE = String(Math.max(1, Math.min(100, Math.floor((limit / CLAUDE_MIN_COMPACT_WINDOW) * 100))));
      }
    }
    const fact = applied
      ? (resolvedWin ? `context ${formatTokens(resolvedWin)}, compacts at ${formatTokens(limit)}` : `compacts at ${formatTokens(limit)}`)
      : (resolvedWin ? `context ${formatTokens(resolvedWin)}` : "");
    return { window: resolvedWin, cap: limit, effectiveCap, supported: true, applied, codexLimit: null, openCodeLimit: null, env, fact };
  }
  if (runs === "antigravity") {
    const fact = limit > 0
      ? (win ? `context ${formatTokens(win)}, cap not supported by agy` : "context cap not supported by agy")
      : (win ? `context ${formatTokens(win)}` : "");
    return { window: win, cap: limit, effectiveCap: win, supported: false, applied: false, codexLimit: null, openCodeLimit: null, env: {}, fact };
  }
  return { window: win, cap: limit, effectiveCap: win, supported: false, applied: false, codexLimit: null, openCodeLimit: null, env: {}, fact: "" };
}

// One entry of a workers file as the bridge uses it, or null when it is switched off or incomplete.
export function readWorker(name, w, legacy = false) {
  if (!WORKER_NAME.test(name) || !w || typeof w !== "object" || w.disabled) return null;
  const runs = legacy ? "claude" : w.runs;
  const base = { name, runs, readOnly: !!w.readOnly, description: String(w.description || "").slice(0, 200) };
  if (w.maxContext !== undefined && validMaxContext(w.maxContext)) base.maxContext = w.maxContext;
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
    maxContext: validMaxContext(raw.maxContext) ? raw.maxContext : 0,
  };
}
