// The desktop and CLI both hold <resolved workers path>.lock across the read and atomic replace.
import { closeSync, mkdirSync, openSync, readFileSync, realpathSync, rmSync, readlinkSync } from "node:fs";
import { dirname, basename, join, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";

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

export async function lockWorkers(path, action) {
  const lock = path + ".lock";
  const until = Date.now() + 5000;
  for (;;) {
    try {
      const fd = openSync(lock, "wx", 0o600);
      closeSync(fd);
      break;
    } catch (error) {
      if (error.code !== "EEXIST") throw error;
      if (Date.now() >= until) throw Error("Workers file is locked. Retry once the other editor finishes: " + lock);
      await delay(40);
    }
  }
  try { return action(); }
  finally { rmSync(lock, { force: true }); }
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
