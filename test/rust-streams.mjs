// End-to-end Rust stream regressions. Only temporary homes and preloaded CLI doubles.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { once } from "node:events";
import { appendFileSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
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
  if (cli === "claude" && mode.startsWith("terminal")) {
    assert.ok(process.stdin.isTTY && process.stdout.isTTY);
    assert.ok(!args.includes("-p") && !args.includes("stream-json"));
    assert.ok(args.includes("--strict-mcp-config"));
    const resume = args.includes("--resume");
    if (resume) {
      assert.ok(!args.includes("--name") && !args.includes("--session-id"));
    } else {
      assert.match(args[args.indexOf("--name")+1],/^Worker job_/);
    }
    assert.equal(args[args.indexOf("--permission-mode")+1], "dontAsk");
    assert.equal(args.at(-2),"--");
    assert.ok(args.at(-1).endsWith("\n\ntest"));
    const sessionId = args[args.indexOf(resume ? "--resume" : "--session-id")+1];
    const dir = join(process.env.HOME,".claude","projects","project");
    mkdirSync(dir,{recursive:true});
    const file = join(dir,sessionId+".jsonl");
    const row = data => JSON.stringify({sessionId,entrypoint:"cli",...data})+"\n";
    const user = content => row({type:"user",message:{content}});
    const answer = text => row({type:"assistant",message:{id:randomUUID(),stop_reason:"end_turn",content:[{type:"text",text}]}});
    const end = row({type:"system",subtype:"turn_duration"});
    if (resume) {
      assert.ok(readFileSync(file,"utf8").includes("FINAL ✓"));
      writeFileSync("resuming","1");
      for(let i=0;i<250 && !existsSync("continue-resume");i++) await delay(20);
      appendFileSync(file,user(args.at(-1))+answer("RESUMED")+end);
      return delay(15000);
    }
    writeFileSync(file,answer("OLD")+end+user(args.at(-1)));
    console.log("FAKE SCREEN ANSWER");
    if (["terminal-steer","terminal-dialog","terminal-completed","terminal-mid"].includes(mode)) {
      process.stdin.setRawMode(true);
      const draw = text => process.stdout.write("\x1b[?2004h\x1b[2J\x1b[H────────────\r\n> "+text+
        "\r\n────────────\r\n  ⏵⏵ don't ask on · esc to interrupt\x1b[2;"+(3+text.length)+"H");
      draw("");
      writeFileSync("ready","1");
      let buf="", pending="",count=0;
      process.stdin.on("data",chunk=>{
        buf+=chunk.toString();
        if (!pending && buf.includes("\x1b[201~")) {
          const paste=buf.match(/\x1b\[200~(.*?)\x1b\[201~/s);
          assert.ok(paste);
          pending=paste[1];
          assert.match(pending,/^Worker follow-up [a-f0-9-]+: check [12]$/);
          buf="";
          if (mode==="terminal-completed") appendFileSync(file,answer("BEGIN"+ "a".repeat(2400)+"END")+end);
          if (mode==="terminal-dialog" || mode==="terminal-completed") process.stdout.write("\x1b[2J\x1b[HApprove command?");
          else draw(pending);
        } else if (pending && buf.includes("\r")) {
          writeFileSync("entered","1");
          const text=pending;
          pending=buf="";
          draw("");
          if (mode==="terminal-mid") {
            appendFileSync(file,row({type:"attachment",attachment:{type:"queued_command",
              commandMode:"prompt",origin:{kind:"human"},humanTurn:true,prompt:text}})+answer("MID")+end);
            return;
          }
          if (!count++) appendFileSync(file,answer("FIRST")+end);
          setTimeout(()=>appendFileSync(file,user(text)+answer("FOLLOW "+count)+end),350);
        }
      });
      return delay(15000);
    }
    if (mode==="terminal-error") return;
    if (mode==="terminal-cancel") {
      writeFileSync("ready","1");
      return delay(15000);
    }
    appendFileSync(file,row({type:"user",toolUseResult:{backgroundTaskId:"b1"}})+answer("WAITING")+end);
    await delay(450);
    appendFileSync(file,user("<task-notification>\n<task-id>b1</task-id>")+answer("FINAL ✓")+end.slice(0,12));
    await delay(450);
    appendFileSync(file,end.slice(12));
    return delay(15000);
  }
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
  mkdirSync(state,{mode:0o700});
  const env = {
    ...tools, SystemRoot:process.env.SystemRoot, windir:process.env.windir, ComSpec:process.env.ComSpec,
    HOME:cwd, USERPROFILE:cwd, APPDATA:cwd, LOCALAPPDATA:cwd, TEMP:cwd,TMP:cwd,PATH:root,
    CODEX_HOME:cwd, OPENCODE_CONFIG_DIR:join(cwd,"config"), XDG_STATE_HOME:cwd,
    FAKE_CLAUDE_NODE:tools.CLAUDE_EXE, FAKE_AGY_NODE:tools.AGY_EXE,
    WORKERS_STATE_DIR:state, WORKERS_HOME:cwd, WORKERS_FILE:join(cwd,"workers.json"),
    WORKERS_MIN_FREE_MB:"0", WORKERS_SHUTDOWN_MS:"500",
    NODE_OPTIONS:"--import "+import.meta.url, CW_STREAM_CASE:scenario
  };
  const claudeMode = scenario.startsWith("terminal") ? "cli" : undefined;
  writeFileSync(env.WORKERS_FILE, JSON.stringify({claudeMode,magicContextInJobs:true,quotaReserve:10,workers:{
    cc:{runs:"claude",model:"sonnet"}, other:{runs:"claude",model:"sonnet"}, ag:{runs:"antigravity",model:"gemini-4-neon"},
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
    if (worker==="cc") {
      const tools = await request("tools/list",{});
      const description = tools.tools.find(t=>t.name==="run").inputSchema.properties.worker.description;
      assert.equal(description.includes("interactive CLI:"),scenario.startsWith("terminal"));
    }
    const start = () => call("run",{worker,prompt:"test",
      allow_edits:!scenario.startsWith("terminal") && !["refusal-repeat-ro","refusal-waiting","refusal-running"].includes(scenario)});
    const reply = await start();
    if (scenario.startsWith("terminal")) assert.match(reply,/message .*queues a follow-up/);
    assert.match(reply,/\bjob_\w+/);
    const job = reply.match(/\bjob_\w+/)[0];
    if (["terminal-steer","terminal-dialog","terminal-completed","terminal-mid"].includes(scenario)) {
      for(let i=0;i<150 && !existsSync(join(cwd,"ready"));i++) await delay(20);
      assert.ok(existsSync(join(cwd,"ready")));
      for (const text of ["bad\x1b[201~","x".repeat(513)]) {
        assert.match(await call("message",{job,text}),/plain text/);
      }
      assert.equal(await call("message",{job,text:"check 1"}),"queued");
      if (scenario==="terminal-steer") assert.equal(await call("message",{job,text:"check 2"}),"queued");
    }
    if (worker==="cx" || scenario==="terminal-cancel") {
      for(let i=0;i<150 && !existsSync(join(cwd,"ready"));i++) await delay(20);
      assert.ok(existsSync(join(cwd,"ready")));
      await delay(100);
      await call("cancel",{job});
    }
    const result=await call("result",{job});
    const saved=JSON.parse(readFileSync(join(state,job+".json")));
    if (scenario==="terminal-mid") {
      assert.match(result,/^MID/);
      assert.equal(saved.messages[0].delivered,true);
    }
    if (scenario==="terminal-completed") {
      assert.match(result,/Follow-up unconfirmed:[\s\S]*BEGINa{2400}END/);
      assert.equal(saved.messages[0].unconfirmed,true);
      assert.equal(existsSync(join(cwd,"entered")),false);
    }
    if (scenario==="terminal-dialog") {
      assert.equal(existsSync(join(cwd,"entered")),false);
      assert.match(result,/input box/);
      assert.equal(saved.messages[0].unconfirmed,true);
    }
    if (scenario==="terminal-steer") {
      assert.match(result,/FIRST\s+FOLLOW 1\s+FOLLOW 2/);
      assert.deepEqual(saved.messages.map(m=>m.delivered),[true,true]);
    }
    if (scenario==="terminal" && saved.status==="done") {
      const next=await call("run",{worker,prompt:"test",session:saved.session});
      for(let i=0;i<150 && !existsSync(join(cwd,"resuming"));i++) await delay(20);
      assert.ok(existsSync(join(cwd,"resuming")));
      const duplicate=await call("run",{worker,prompt:"test",session:saved.session});
      const duplicateId=duplicate.match(/\bjob_\w+/)?.[0];
      assert.match(duplicateId ? await call("result",{job:duplicateId}) : duplicate,/already resuming/);
      writeFileSync(join(cwd,"continue-resume"),"1");
      const resumed=await call("result",{job:next.match(/\bjob_\w+/)[0]});
      assert.match(resumed,/^RESUMED/);
      assert.doesNotMatch(resumed,/OLD|WAITING|FINAL/);
      assert.ok(resumed.includes("session: "+saved.session));
      for (const change of [{worker:"other"}, {allow_edits:true}, {directory:tmpdir()}, {session:"dc100000-0000-4000-8000-000000000000"}]) {
        const denied=await call("run",{worker,prompt:"test",session:saved.session,...change});
        const deniedJob=denied.match(/\bjob_\w+/)?.[0];
        assert.match(deniedJob ? await call("result",{job:deniedJob}) : denied,/Claude resume requires/);
      }
      const cfg = JSON.parse(readFileSync(env.WORKERS_FILE,"utf8"));
      writeFileSync(env.WORKERS_FILE, JSON.stringify({...cfg,claudeMode:"json"}));
      const catalog = await request("tools/list",{});
      assert.ok(!catalog.tools.find(t=>t.name==="run").inputSchema.properties.worker.description.includes("interactive CLI:"));
      for (const session of [saved.session, "cc100000-0000-4000-8000-000000000000"]) {
        const switched = await call("run",{worker,session,prompt:"test"});
        const id = switched.match(/\bjob_\w+/)?.[0];
        assert.match(id ? await call("result",{job:id}) : switched,/Claude resume requires/);
      }
    }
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
  ["terminal","cc","done"], ["terminal-error","cc","failed"], ["terminal-cancel","cc","cancelled"],
  ["terminal-steer","cc","done"], ["terminal-dialog","cc","failed"],
  ["terminal-mid","cc","done"], ["terminal-completed","cc","done"],
  ["refusal-waiting","ag","done"], ["refusal-running","ag","done"], ["auth-error","ag","failed"],
  ["refusal-error","ag","failed"], ["refusal-ok","ag","done"], ["refusal-empty","ag","failed"],
  ["refusal-repeat","ag","failed"], ["refusal-repeat-ro","ag","failed"],
  ["eof","cc","failed"], ["eof","ag","done"], ["surrogate","cc","failed"],
  ["quota","cc","done"], ["late","cx","cancelled"], ["partial","oc","failed"]
]) test(worker+" "+scenario,async()=>{
  const {result,saved}=await run(scenario,worker);
  assert.equal(saved.status,expected,result);
  if (scenario==="terminal") {
    assert.match(result,/^FINAL ✓/);
    assert.doesNotMatch(result,/OLD|WAITING|FAKE SCREEN|cost \$/);
    assert.match(result,/session: [a-f0-9-]{36}/);
  }
  if (scenario==="eof") assert.match(result,worker==="cc"?/backend failed/:/OK/);
});
