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
  if (!Array.isArray(groups)) return null;
  const windows = groups.flatMap(group => Array.isArray(group?.buckets) ? group.buckets : []).map(bucket => {
    if (!bucket) return null;
    const name = bucket.window === "weekly" || bucket.id === "gemini-weekly" ? "weekly"
      : bucket.window === "daily" ? "daily" : bucket.window === "hourly" ? "hourly" : "plan";
    return window(name, bucket.remaining_fraction, Date.parse(bucket.reset_time) / 1000);
  }).filter(Boolean);
  return windows.length ? { plan: "antigravity", windows } : null;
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
    record(reading) {
      if (!reading) return writes;
      const { plan, windows } = reading;
      const readAt = Date.now();
      writes = writes.then(() => lockWorkers(file, commit => commit(() => {
        const readings = readQuota(file);
        if (readings[plan]?.readAt > readAt) return;
        readings[plan] = { readAt, windows };
        atomic(file, readings);
      }), "bridge quota")).catch(() => {
        // A transient state-file failure must leave worker execution available.
      });
      return writes;
    },
  };
}

export function tightestQuota(readings, runner, now = Date.now()) {
  if (!Object.hasOwn(names, runner)) return null;
  const latest = Object.entries(readings)
    .filter(([plan, reading]) => (plan === runner || plan.startsWith(runner + "/")) && Number.isFinite(reading?.readAt))
    .sort(([, a], [, b]) => b.readAt - a.readAt)[0];
  const [plan, reading] = latest || [];
  if (!Array.isArray(reading?.windows)) return null;
  const tightest = reading.windows.filter(entry => Number.isFinite(entry?.remaining) &&
    Number.isFinite(entry.resetsAt) && entry.resetsAt * 1000 > now)
    .sort((a, b) => Number(b.rejected) - Number(a.rejected) || a.remaining - b.remaining)[0];
  return tightest && { ...tightest, plan, runner };
}

export function quotaText(entry, showPlan = false) {
  const tier = showPlan && entry.plan.split("/")[1];
  const percent = Number((entry.remaining * 100).toFixed(2));
  return names[entry.runner] + (tier ? " " + tier : "") + " " + entry.name + " limit " + percent + "% left, resets " + entry.resetLabel;
}
