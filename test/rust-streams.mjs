// End-to-end Rust stream regressions. Only temporary homes and preloaded CLI doubles.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { once } from "node:events";
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import { createInterface } from "node:readline";
import { test, after } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";

const mode = process.env.CW_STREAM_CASE;
const lines = input => createInterface({ input });
const out = event => console.log(JSON.stringify(event));

async function fake() {
  const cli = basename(process.execPath).split(".")[0];
  const args = process.argv.slice(1);
  const command = basename(args[0] || "");
  const threadId = randomUUID(), turn = { id: "turn_1", status: "interrupted" };
  if (cli === "agy") {
    if (command === "usage") return out({ command: { data: { groups: [] } } });
    out({ event: "init", conversation_id: randomUUID(), init: { cwd: process.cwd() } });
  }
  if (cli === "opencode") {
    const model = { providerID: "fake", id: "model" };
    if (command === "auth") return out([]);
    if (command === "api") return out({ data: ({
      "agent.list": [{ id: "build", mode: "primary", model, permissions: ["edit","shell"].map(action => ({action, resource:"*", effect:"ask"})) }],
      "model.list": [{ ...model, type:"chat", status:"active", variants:[], cost:[{input:1,output:1}], settings:{} }],
      "model.default": model, "session.active": {}
    })[args[1]] ?? [] });
    if (command !== "run") return;
    for await (const _ of process.stdin) {}
    out({ type: "text", sessionID: "ses_test", part: { text: "PRELIM" } });
    return void process.stdout.write("{");
  }
  let count = 0;
  for await (const line of lines(process.stdin)) {
    count++;
    if (cli === "codex") {
      const { id, method } = JSON.parse(line);
      if (method === "turn/start") {
        out({ id, result:{ turn } });
        out({ method:"turn/started", params:{ threadId, turn:{ ...turn, status:"inProgress" } } });
        writeFileSync("ready","1");
      } else if (method === "turn/interrupt") {
        const rateLimits = { limitId:"codex", planType:"pro", primary:{ usedPercent:99, windowDurationMins:300, resetsAt:4102444800 } };
        process.stdout.write([
          { method:"turn/completed", params:{threadId, turn} },
          { method:"account/rateLimits/updated", params:{rateLimits} },
          { id, result:{} }
        ].map(x => JSON.stringify(x)).join("\n") + "\n");
      } else if (id != null) out({id, result:method.startsWith("thread") ? {thread:{id:threadId}} : {}});
      continue;
    }
    if (cli === "claude") {
      out({type:"system",subtype:"init"});
      out({type:"assistant",message:{content:[{type:"text",text:"PRELIM"}]}});
      if (mode === "quota") {
        out({ type:"rate_limit_event", unrelated:"\ud83d", rate_limit_info:{
          status:"allowed_warning", rateLimitType:"five_hour", utilization:0.99, resetsAt:4102444800 } });
        return out({type:"result",subtype:"success",result:"OK",is_error:false});
      }
      const error = {type:"result",subtype:"error",is_error:true,result:"backend failed"};
      if (mode === "surrogate") return out({...error,result:"fail\ud83d"});
      process.stdout.write(JSON.stringify(error));
    } else if (mode === "auth-error") {
      return out({event:"result",result:{status:"ERROR",error:{message:"Authentication required"}}});
    } else if (mode.startsWith("refusal")) {
      writeFileSync("turns", String(count));
      const denied = count === 1 || mode.startsWith("refusal-repeat");
      const mixed = mode === "refusal-error" && denied;
      out({event:"result",result:{
        status:mixed?"ERROR":denied && mode==="refusal-waiting"?"WAITING":
          denied && mode==="refusal-running"?"RUNNING":"SUCCESS",
        // A refusal repeated with an answer is taken as final, so these repeats carry none.
        response:denied?(mode.startsWith("refusal-repeat")?"":"PRELIM"):mode==="refusal-empty"?"":"continued",
        ...(denied?{denied_actions:[{display_name:"git push"}]}:{}),
        ...(mixed?{error:{message:"model backend failed"}}:{})
      }});
      continue;
    } else {
      process.stdout.write(JSON.stringify({ event:"result", result:{ response:"OK", status:"SUCCESS" } }));
    }
    await delay(130);
    console.error("diagnostic");
    await delay(130);
    return;
  }
}

if (mode) {
  await fake();
  await new Promise(resolve => process.stdout.write("",resolve));
  process.exit(0);
}

const suffix = process.platform === "win32" ? ".exe" : "";
const bridge = process.env.WORKERS_BRIDGE_BIN || fileURLToPath(new URL("../bridge/target/release/workers-bridge"+suffix,import.meta.url));
const root = mkdtempSync(join(tmpdir(),"workers-streams-"));
after(() => rmSync(root,{recursive:true,force:true}));
const tools = {};
for (const name of ["claude","agy","codex","opencode"]) {
  const file = join(root,name+suffix);
  copyFileSync(process.execPath,file);
  tools[name.toUpperCase()+"_EXE"] = file;
}
async function run(scenario, worker) {
  const cwd = mkdtempSync(join(root,"case-"));
  const state = join(cwd,"state");
  mkdirSync(state);
  const env = {
    ...tools, SystemRoot:process.env.SystemRoot, windir:process.env.windir, ComSpec:process.env.ComSpec,
    HOME:cwd, USERPROFILE:cwd, APPDATA:cwd, LOCALAPPDATA:cwd, TEMP:cwd,TMP:cwd,PATH:root,
    CODEX_HOME:cwd, OPENCODE_CONFIG_DIR:join(cwd,"config"), XDG_STATE_HOME:cwd,
    FAKE_CLAUDE_NODE:tools.CLAUDE_EXE, FAKE_AGY_NODE:tools.AGY_EXE,
    WORKERS_STATE_DIR:state, WORKERS_HOME:cwd, WORKERS_FILE:join(cwd,"workers.json"),
    WORKERS_MIN_FREE_MB:"0", WORKERS_SHUTDOWN_MS:"500",
    NODE_OPTIONS:"--import "+import.meta.url, CW_STREAM_CASE:scenario
  };
  writeFileSync(env.WORKERS_FILE, JSON.stringify({magicContextInJobs:true,quotaReserve:10,workers:{
    cc:{runs:"claude",model:"sonnet"}, ag:{runs:"antigravity",model:"gemini-4-neon"},
    cx:{runs:"codex",model:"gpt-6"}, oc:{runs:"opencode",agent:"build",model:"fake/model"}
  }}));
  if (worker==="cx") {
    writeFileSync(join(cwd,"models_cache.json"),JSON.stringify({models:[{slug:"gpt-6",default_reasoning_level:"low"}]}));
    writeFileSync(join(cwd,"config.toml"),'"model_reasoning_effort" = "high"');
  }
  const child = spawn(bridge,[],{env,cwd,windowsHide:true,stdio:["pipe","pipe","inherit"],timeout:20000});
  const closed = once(child,"close");
  const replies = lines(child.stdout)[Symbol.asyncIterator]();
  let id=0;
  async function request(method,params) {
    child.stdin.write(JSON.stringify({jsonrpc:"2.0",id:++id,method,params})+"\n");
    for (;;) {
      const {done,value} = await replies.next();
      assert.ok(!done,"bridge closed before reply");
      const msg=JSON.parse(value);
      if (msg.id===id) return msg.result;
    }
  }
  const call = async (name,args) => (await request("tools/call",{name,arguments:args})).content[0].text;
  try {
    await request("initialize",{protocolVersion:"2025-06-18",capabilities:{},clientInfo:{name:"test",version:"0"}});
    const start = () => call("run",{worker,prompt:"test",
      allow_edits:!["refusal-repeat-ro","refusal-waiting","refusal-running"].includes(scenario)});
    const reply = await start();
    assert.match(reply,/\bjob_\w+/);
    const job = reply.match(/\bjob_\w+/)[0];
    if (worker==="cx") {
      for(let i=0;i<150 && !existsSync(join(cwd,"ready"));i++) await delay(20);
      assert.ok(existsSync(join(cwd,"ready")));
      await delay(100);
      await call("cancel",{job});
    }
    const result=await call("result",{job});
    const saved=JSON.parse(readFileSync(join(state,job+".json")));
    if (worker==="cx" || worker==="ag") {
      assert.equal(saved.effort,"high");
      assert.equal(saved.effortDefault,true);
    }
    if (scenario==="quota" || worker==="cx") {
      const next = await start();
      assert.doesNotMatch(next,/\bjob_\w+/);
      assert.match(next,/1%/);
    }
    if(scenario.startsWith("refusal")) {
      assert.match(result,/Refused commands: git push/);
      assert.equal(Number(readFileSync(join(cwd,"turns"))),scenario.startsWith("refusal-repeat")?4:scenario==="refusal-error"?1:2);
      if (scenario==="refusal-error") assert.match(result,/model backend failed/);
      if (["refusal-ok","refusal-waiting","refusal-running"].includes(scenario)) assert.match(result,/^continued/);
    }
    if (scenario==="auth-error") assert.match(result,/run agy once in a terminal to sign in/);
    return {result,saved};
  } finally {
    child.stdin.end();
    await closed;
  }
}

for (const [scenario,worker,expected] of [
  ["refusal-waiting","ag","done"], ["refusal-running","ag","done"], ["auth-error","ag","failed"],
  ["refusal-error","ag","failed"], ["refusal-ok","ag","done"], ["refusal-empty","ag","failed"],
  ["refusal-repeat","ag","failed"], ["refusal-repeat-ro","ag","failed"],
  ["eof","cc","failed"], ["eof","ag","done"], ["surrogate","cc","failed"],
  ["quota","cc","done"], ["late","cx","cancelled"], ["partial","oc","failed"]
]) test(worker+" "+scenario,async()=>{
  const {result,saved}=await run(scenario,worker);
  assert.equal(saved.status,expected,result);
  if (scenario==="eof") assert.match(result,worker==="cc"?/backend failed/:/OK/);
});
