// Node copied as agy(.exe), preloaded with --import, like the OpenCode fixture.
import childProcess from "node:child_process";
import { randomUUID } from "node:crypto";
import { appendFileSync } from "node:fs";
import { syncBuiltinESMExports } from "node:module";
import { basename, join } from "node:path";
import { createInterface } from "node:readline";

const isAgy = /^agy(?:\.exe)?$/i.test(basename(process.execPath));
if (!isAgy && process.env.FAKE_AGY_NODE) {
  const spawn = childProcess.spawn;
  childProcess.spawn = (file, args, options) => spawn(file, file === process.env.FAKE_AGY_NODE ? ["--", ...args] : args, options);
  syncBuiltinESMExports();
}

export function commandPermission(settings, command) {
  const matches = rule => rule.startsWith("command(regex:(?i)") &&
    new RegExp(rule.slice("command(regex:(?i)".length, -1), "i").test(command);
  return settings.permissions.deny.some(matches) ? "deny" : settings.permissions.allow.some(matches) ? "allow" : "ask";
}

if (isAgy) {
  const args = process.argv.slice(1);
  // Node resolves its apparent script name for the non-streaming subcommands.
  if (["models", "usage"].includes(basename(args[0] || ""))) args[0] = basename(args[0]);
  await main(args);
  await new Promise(resolve => process.stdout.write("", resolve));
  process.exit(process.exitCode || 0);
}

async function main(args) {
  const out = (frame) => process.stdout.write(JSON.stringify(frame) + "\n");
  const log = (event) => appendFileSync(join(process.env.FAKE_DIR, "agy.log"), JSON.stringify(event) + "\n");
  const env = Object.keys(process.env).filter(key =>
    /^(CLAUDE|ANTHROPIC_|WORKERS_PROVIDER_|OPENCODE_(?:SERVER_)?PASSWORD$|FAKE_KEEP)/i.test(key));
  log({ args, env });
  if (args[0] === "usage") {
    const bucket = (group, window, remaining) => ({ id: `${group}-${window}`, window,
      remaining_fraction: Number(remaining), reset_time: process.env.FAKE_AGY_RESET || "2099-12-20T22:14:19Z" });
    const groups = [
      { name: "Gemini Models", buckets: [bucket("gemini", "weekly", process.env.FAKE_AGY_REMAINING ?? 0.836), bucket("gemini", "5h", 0.96)] },
      { name: "Claude and GPT models", buckets: [bucket("3p", "weekly", 0.94), bucket("3p", "5h", process.env.FAKE_AGY_3P_REMAINING ?? 0.81)] },
    ];
    return out({ command: { data: { groups } } });
  }
  if (args[0] === "models") {
    console.log("gemini-4-hydrogen-high\tGemini 4 Hydrogen (High)");
    return;
  }
  const option = flag => args.includes(flag) ? args[args.indexOf(flag) + 1] : undefined;
  const session = option("--conversation") || randomUUID();
  const mode = option("--mode");
  const settings = option("--settings") && JSON.parse(option("--settings"));
  const emit = (event, data) => out({ event, [event]: { ...(event === "init" ? {} : { conversation_id: session }), ...data },
    ...(event === "init" ? { conversation_id: session } : {}) });
  let turn = option("--conversation") ? 10 : 0;
  let index = turn;
  let repeatDeny = false;

  const step = (step_type, state, extra = {}) => emit("step_update", { step_index: index, step_type, state, ...extra });
  const tool = (name, parameters, state, error) => step("tool", state, {
    tool_name: name, tool_info: { name, parameters, ...(error ? { error: { type: "TOOL_ERROR", message: error } } : {}) },
  });
  const result = (response, extra = {}) => emit("result", {
    status: "SUCCESS", response, duration_seconds: 1, num_turns: turn,
    usage: { input_tokens: turn * 100, output_tokens: turn * 10, thinking_tokens: turn * 5, cache_read_tokens: 0, total_tokens: turn * 110 },
    ...extra,
  });
  if (option("--input-format") !== "stream-json" || option("--output-format") !== "stream-json" || args.at(-1) !== "--print=") {
    process.exitCode = 2;
    return;
  }
  if (process.env.FAKE_AGY_AUTH) {
    console.error("jetski: authentication required");
    process.exitCode = 1;
    return;
  }
  if (mode === "auto" && process.env.FAKE_AGY_AUTO === "stderr")
    console.error("Warning: auto mode is not available on this machine; falling back to default mode.");
  emit("init", { cwd: process.cwd(), tools: ["read_file", "write_to_file", "run_command"],
    agent: option("--agent"), model: option("--model"), permission_mode: "request-review",
    warning: process.env.FAKE_AGY_AUTO === "init" ? "Auto mode requires an available terminal sandbox." : undefined });

  // Readline queues input arriving while the current turn is still running.
  for await (const line of createInterface({ input: process.stdin })) {
    const frame = JSON.parse(line);
    const text = frame.message?.content;
    log({ frame, session });
    if (frame.event !== "user" || typeof text !== "string") {
      process.exitCode = 2;
      return;
    }
    turn++;
    index++;
    step("user_input", "DONE");
    if (text.includes("FAKE:error")) {
      result("", { status: "ERROR", error: "unknown model in fake Antigravity" });
      continue;
    }
    if (text.includes("FAKE:exit")) {
      console.error("fake Antigravity CLI error");
      process.exitCode = 2;
      return;
    }
    if (text.includes("FAKE:repeat-deny")) repeatDeny = true;
    const shell = /FAKE:command (.*)/.exec(text)?.[1] ||
      (repeatDeny || text.includes("FAKE:soft-deny") ? "unlisted-tool" : "git status --short");
    if (text.includes("FAKE:write")) {
      index++;
      const params = { TargetFile: "test.txt" };
      tool("write_file", params, "ACTIVE");
      const denied = settings?.permissions.deny.includes("write_file(*)");
      tool("write_file", params, denied ? "ERROR" : "DONE", denied ? "Permission denied" : undefined);
    }
    index++;
    const params = { CommandLine: shell };
    const effect = settings ? commandPermission(settings, shell) : "allow";
    tool("run_command", params, "ACTIVE");
    if (text.includes("FAKE:steer")) await new Promise(resolve => setTimeout(resolve, 3000));
    if (effect === "ask") {
      tool("run_command", params, "ERROR", "headless mode cannot prompt");
      console.error('jetski: no output produced — a tool required the "command" permission that headless mode cannot prompt for, so it was auto-denied.');
      result("", { denied_actions: [{ action: "command", display_name: "Bash" }] });
      continue;
    }
    tool("run_command", params, effect === "deny" ? "ERROR" : "DONE", effect === "deny" ? "Permission denied" : undefined);
    const noise = text.includes("FAKE:noise")
      ? "Attempting to perform the InitializeDefaultDrives operation on the 'FileSystem' provider failed.\r\n" : "";
    const answer = /FAKE:answer (.*)/.exec(text)?.[1] || (text.startsWith("The bridge refused") ? "Continued after refusal" : "PONG");
    index++;
    step("agent_response", "ACTIVE", { text_delta: noise + answer });
    step("agent_response", "DONE", { text_delta: "\n" });
    result(noise + answer);
  }
}
