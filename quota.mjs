// Plan quota data shared by bridge processes and the Windows worker list.
import { readFileSync } from "node:fs";
import { atomic } from "./job-service.mjs";
import { lockWorkers } from "./worker-config-edit.mjs";

const CODEX_PLANS = new Set(["free", "go", "plus", "pro", "team", "business", "enterprise", "edu"]);
const names = { codex: "Codex", claude: "Claude", antigravity: "Antigravity" };
const claudeWindows = new Map([
  ["five_hour", "5-hour"], ["seven_day", "weekly"],
  ["seven_day_overage_included", "weekly with overage"],
  ["seven_day_sonnet", "Sonnet weekly"], ["seven_day_opus", "Opus weekly"],
  ["overage", "overage"],
]);
const agyWindows = new Map([["weekly", "weekly"], ["5h", "5-hour"], ["daily", "daily"], ["hourly", "hourly"]]);
const agyPlanSlugs = new Map([
  ["antigravity/gemini", "antigravity/gemini-models"],
  ["antigravity/3p", "antigravity/claude-and-gpt-models"],
]);
const clamp = number => Math.min(1, Math.max(0, number));

function window(name, remaining, resetsAt, rejected = false) {
  if (!Number.isFinite(resetsAt) || !Number.isFinite(resetsAt * 1000) ||
      Math.abs(resetsAt * 1000) > 8.64e15 || (!rejected && !Number.isFinite(remaining))) return null;
  const reset = new Date(resetsAt * 1000);
  const resetLabel = name === "5-hour" || name === "hourly"
    ? new Intl.DateTimeFormat("en-GB", { hour: "2-digit", minute: "2-digit", hourCycle: "h23" }).format(reset)
    : new Intl.DateTimeFormat("en-US", { month: "short", day: "numeric" }).format(reset);
  return { name, remaining: rejected ? 0 : clamp(remaining), resetsAt, rejected, resetLabel };
}

export function codexQuota(frame) {
  const rateLimits = frame.params?.rateLimits;
  if (!rateLimits || typeof rateLimits !== "object") return null;
  const { planType, primary, secondary } = rateLimits;
  const plan = CODEX_PLANS.has(planType) ? "codex/" + planType : "codex";
  const windows = [primary, secondary].filter(Boolean).map(({ usedPercent, windowDurationMins, resetsAt }) => {
    if (!Number.isFinite(usedPercent) || !Number.isFinite(windowDurationMins) || windowDurationMins <= 0) return null;
    const name = windowDurationMins === 300 ? "5-hour" : windowDurationMins === 10080 ? "weekly" : windowDurationMins + "-minute";
    return window(name, (100 - usedPercent) / 100, resetsAt);
  }).filter(Boolean);
  return { plan, windows };
}

export function claudeQuota(frame) {
  const info = frame.rate_limit_info;
  if (!info || typeof info !== "object") return null;
  const top = typeof info.rateLimitType === "string" ? info.rateLimitType : "";
  const unified = info.unifiedWindows;
  const records = unified && typeof unified === "object" && Object.keys(unified).length
    ? Object.entries(unified) : [[top, info]];
  const windows = records.map(([type, entry]) => {
    if (!entry) return null;
    const rejected = entry.status === "rejected" || (type === top && info.status === "rejected");
    const remaining = Number.isFinite(entry.utilization) ? 1 - entry.utilization : NaN;
    return window(claudeWindows.get(type) || "plan", remaining, entry.resetsAt ?? (type === top ? info.resetsAt : undefined), rejected);
  }).filter(Boolean);
  if (info.status === "rejected" && !records.some(([type]) => type === top)) {
    const rejected = window(claudeWindows.get(top) || "plan", 0, info.resetsAt, true);
    if (rejected) windows.push(rejected);
  }
  return windows.length ? { plan: "claude", windows } : null;
}

export function antigravityQuota(data) {
  const groups = data?.command?.data?.groups;
  if (!Array.isArray(groups)) return [];
  return groups.flatMap(group => {
    if (!Array.isArray(group?.buckets)) return [];
    const name = typeof group.name === "string" ? group.name.trim() : "";
    const prefix = group.buckets.map(bucket => bucket?.id)
      .find(id => typeof id === "string" && /^.+-[^-]+$/.test(id))?.replace(/-[^-]+$/, "");
    const key = prefix || name.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "");
    if (!key) return [];
    const windows = group.buckets.filter(Boolean).map(bucket => {
      const suffix = typeof bucket.id === "string" ? bucket.id.split("-").at(-1) : "";
      const windowName = agyWindows.get(bucket.window ?? suffix) || "plan";
      return window(windowName, bucket.remaining_fraction, Date.parse(bucket.reset_time) / 1000);
    }).filter(Boolean);
    const groupName = name.replace(/\s+models$/i, "") || key;
    return windows.length ? [{ plan: "antigravity/" + key, groupName, windows }] : [];
  });
}

export function quotaPlan(runner, model) {
  if (runner !== "antigravity") return runner;
  return !model || model.startsWith("gemini-") ? "antigravity/gemini" : "antigravity/3p";
}

export function readQuota(file) {
  try {
    const value = JSON.parse(readFileSync(file, "utf8"));
    if (value && typeof value === "object" && !Array.isArray(value)) return value;
  } catch {
    // Older bridges and new profiles have no readings yet.
  }
  return {};
}

export function quotaStore(file) {
  let writes = Promise.resolve();
  return {
    read: () => readQuota(file),
    flushed: () => writes,
    record(value) {
      const entries = Array.isArray(value) ? value : value ? [value] : [];
      if (!entries.length) return writes;
      const readAt = Date.now();
      writes = writes.then(() => lockWorkers(file, commit => commit(() => {
        const readings = readQuota(file);
        let changed = false;
        for (const { plan, ...reading } of entries) {
          if (readings[plan]?.readAt > readAt) continue;
          readings[plan] = { readAt, ...reading };
          changed = true;
        }
        if (changed) atomic(file, readings);
      }), "bridge quota")).catch(() => {
        // A transient state-file failure must leave worker execution available.
      });
      return writes;
    },
  };
}

export function tightestQuota(readings, runner, model, now = Date.now()) {
  if (!Object.hasOwn(names, runner)) return null;
  const exact = quotaPlan(runner, model);
  const matches = runner === "antigravity"
    ? plan => plan === exact || plan === agyPlanSlugs.get(exact)
    : plan => plan === runner || plan.startsWith(runner + "/");
  const [plan, reading] = Object.entries(readings)
    .filter(([plan, reading]) => matches(plan) && Number.isFinite(reading?.readAt))
    .sort(([, a], [, b]) => b.readAt - a.readAt)[0] || [];
  if (!Array.isArray(reading?.windows)) return null;
  const tightest = reading.windows.filter(entry => Number.isFinite(entry?.remaining) &&
    Number.isFinite(entry.resetsAt) && entry.resetsAt * 1000 > now)
    .sort((a, b) => Number(b.rejected) - Number(a.rejected) || a.remaining - b.remaining)[0];
  return tightest && { ...tightest, plan, runner, groupName: reading.groupName };
}

export function quotaText(entry, showPlan = false) {
  const tier = entry.runner === "antigravity" ? entry.groupName : showPlan && entry.plan.split("/")[1];
  const percent = Number((entry.remaining * 100).toFixed(2));
  return names[entry.runner] + (tier ? " " + tier : "") + " " + entry.name + " limit " + percent + "% left, resets " + entry.resetLabel;
}
