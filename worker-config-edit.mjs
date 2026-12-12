// The desktop and CLI both hold <resolved workers path>.lock across the read and atomic replace.
import { randomUUID } from "node:crypto";
import { closeSync, fstatSync, linkSync, mkdirSync, openSync, readFileSync, realpathSync, rmSync, readlinkSync, writeFileSync } from "node:fs";
import { dirname, basename, join, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { birth, sameBirth } from "./process-identity.mjs";

export function workerTarget(path, links = 0) {
  if (links >= 40) throw Error("Too many symlinks in the workers path.");
  try { return realpathSync(path); }
  catch (error) {
    if (error.code !== "ENOENT") throw error;
    let link;
    try { link = readlinkSync(path); }
    catch (missing) {
      if (missing.code !== "ENOENT") throw missing;
    }
    if (link !== undefined) return workerTarget(resolve(dirname(path), link), links + 1);
    mkdirSync(dirname(path), { recursive: true, mode: 0o700 });
    return join(realpathSync(dirname(path)), basename(path));
  }
}

export function workerText(path) {
  try { return readFileSync(path, "utf8"); }
  catch (error) {
    if (error.code === "ENOENT") return null;
    throw error;
  }
}

const waitMs = 5000;
let ownBirth;

function readLock(path) {
  let fd;
  try { fd = openSync(path, "r"); }
  catch (error) {
    if (error.code === "ENOENT") return null;
    throw error;
  }
  try {
    const raw = readFileSync(fd, "utf8");
    let owner;
    try {
      const record = JSON.parse(raw);
      if (Number.isInteger(record?.pid) && record.pid > 0 && record.pid <= 0x7fffffff &&
          (record.birth === null || typeof record.birth === "string" && record.birth) &&
          Number.isSafeInteger(record.created) && record.created >= 0 &&
          typeof record.writer === "string" && record.writer && typeof record.token === "string" && record.token)
        owner = record;
    } catch { /* legacy or incomplete lock */ }
    return { raw, owner, mtime: fstatSync(fd).mtimeMs };
  } finally { closeSync(fd); }
}

async function ownerGone(owner) {
  if (!owner || owner.pid === process.pid && !owner.birth) return false;
  try { process.kill(owner.pid, 0); }
  catch (error) { return error.code === "ESRCH"; }
  try {
    const actual = await (owner.pid === process.pid ? ownBirth : birth(owner.pid));
    if (actual) return !!owner.birth && !sameBirth(actual, owner.birth);
    // On Windows an elevated process can be alive with an unreadable birth time.
    return process.platform !== "win32";
  } catch { return false; }
}

function locked(lock, owner) {
  const holder = owner ? ` Being saved by ${owner.writer}, pid ${owner.pid}.` : "";
  return Error(`Workers file is locked.${holder} Retry once the other editor finishes: ${lock}`);
}

// Both runtimes serialize changes to the public lock through these short-lived claims.
// Dead claims stay in place and are skipped, so a delayed contender can never remove
// a successor's claim. The hard link publishes a fully written claim in one step.
async function withLockGuard(lock, owner, until, action) {
  const staged = lock + ".claim-" + randomUUID();
  writeFileSync(staged, JSON.stringify(owner), { flag: "wx", mode: 0o600 });
  try {
    for (let generation = 0;;) {
      const guard = lock + ".guard-" + generation;
      try { linkSync(staged, guard); }
      catch (error) {
        if (error.code !== "EEXIST") throw error;
        const held = readLock(guard);
        if (!held) continue;
        if (await ownerGone(held.owner)) {
          if (readLock(guard)?.raw === held.raw) generation++;
          continue;
        }
        if (performance.now() >= until) throw locked(lock, readLock(lock)?.owner);
        await delay(40);
        continue;
      }
      try { return action(); }
      finally { rmSync(guard); }
    }
  } finally { rmSync(staged); }
}

export async function lockWorkers(path, action, writer = "workers.mjs") {
  const lock = path + ".lock";
  ownBirth ??= birth(process.pid).catch(() => null);
  const owner = { pid: process.pid, birth: await ownBirth, created: 0, writer, token: randomUUID() };
  const until = performance.now() + waitMs;
  let raw;
  for (;;) {
    const held = readLock(lock);
    const expired = held && (held.owner ? Date.now() - held.owner.created >= 60_000 : Date.now() - held.mtime >= 3000);
    if (!held || expired || await ownerGone(held.owner)) {
      const acquired = await withLockGuard(lock, owner, until, () => {
        const current = readLock(lock);
        if (current && (!held || current.raw !== held.raw || current.mtime !== held.mtime)) return false;
        if (current) rmSync(lock);
        owner.created = Date.now();
        const record = JSON.stringify(owner);
        try { writeFileSync(lock, record, { flag: "wx", mode: 0o600 }); }
        catch (error) {
          if (error.code === "EEXIST") return false;
          throw error;
        }
        raw = record;
        return true;
      });
      if (acquired) break;
    }
    if (performance.now() >= until) throw locked(lock, readLock(lock)?.owner);
    await delay(40);
  }
  const mutate = fn => withLockGuard(lock, owner, performance.now() + waitMs, () => {
    const current = readLock(lock);
    if (current?.raw !== raw) throw locked(lock, current?.owner);
    return fn();
  });
  try { return await action(mutate); }
  finally {
    await withLockGuard(lock, owner, performance.now() + waitMs, () => {
      if (readLock(lock)?.raw === raw) rmSync(lock);
    });
  }
}

// Input is validated with JSON.parse first. Index only the top-level member
// values so editing one field never re-encodes another field's numeric tokens.
export function memberText(text) {
  const fields = new Map();
  let depth = 0, key, start;
  for (const { 0: token, index } of text.matchAll(/"(?:\\[\s\S]|[^"\\])*"|[{}\[\],:]/g)) {
    if (depth === 1) {
      if (key === undefined && token.startsWith('"')) key = JSON.parse(token);
      else if (token === ":") start = index + 1;
      else if (key !== undefined && (token === "," || token === "}")) {
        fields.set(key, text.slice(start, index).trim());
        key = undefined;
      }
    }
    if (token === "{" || token === "[") depth++;
    else if (token === "}" || token === "]") depth--;
  }
  return fields;
}

export function renderMembers(fields, indent = 0) {
  if (!fields.size) return "{}";
  const prefix = " ".repeat(indent);
  const lines = [...fields].map(([key, raw]) => prefix + "  " + JSON.stringify(key) + ": " + raw);
  return "{\n" + lines.join(",\n") + "\n" + prefix + "}";
}

export function patchMembers(fields, before, after) {
  const next = new Map();
  for (const [key, value] of Object.entries(after))
    next.set(key, fields.has(key) && Object.hasOwn(before, key) && Object.is(before[key], value)
      ? fields.get(key) : JSON.stringify(value));
  return next;
}
