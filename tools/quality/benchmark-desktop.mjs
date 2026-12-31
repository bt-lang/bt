// Measure packaged desktop runtimes under identical WebView2 settings without a debugger.
// Run with Node 20+ and two local builds, e.g. node tools/quality/benchmark-desktop.mjs old/bt-app.exe new/bt-app.exe 8 [--stress]
import assert from "node:assert/strict";
import {spawn, spawnSync} from "node:child_process";
import {mkdtempSync, readFileSync, writeFileSync, existsSync, mkdirSync, rmSync} from "node:fs";
import {rm} from "node:fs/promises";
import {tmpdir} from "node:os";
import {join, resolve} from "node:path";
import {setTimeout as delay} from "node:timers/promises";
import {once} from "node:events";

const args = process.argv.slice(2);
const stress = args.at(-1) === "--stress";
if (stress) args.pop();
const [oldExe, newExe, rounds = "5"] = args;
assert.ok(process.platform === "win32" && args.length <= 3 && oldExe && newExe && Number.isInteger(+rounds) && +rounds > 0,
  "Expected two Windows bt-app.exe paths, an optional positive round count and optional --stress");
const root = mkdtempSync(join(tmpdir(), "bt-app-perf-"));
const env = {...process.env, WEBVIEW2_USER_DATA_FOLDER: join(root, "webview"), TEMP:root, TMP:root};
delete env.WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS;

/** Run inside the test page. Validate observable results before reporting a measurement. */
function probe(stress) {
  const now = () => performance.now();
  const t = {origin:performance.timeOrigin, stress};
  const check = (ok, message) => { if (!ok) throw new Error(message); };
  const wait = ms => new Promise(r => setTimeout(r,ms));
  const hidden = new Promise(resolve => {
    const monitor = new MutationObserver(mutations => {
      for (const mutation of mutations) {
        if ([...mutation.removedNodes].some(n => n.id === "__bt_startup_loading__")) {
          t.off = now();
          monitor.disconnect();
          resolve();
        }
      }
    });
    monitor.observe(document.documentElement,{childList:true});
    addEventListener("load", () => {
      t.load = now();
      if (!document.getElementById("__bt_startup_loading__")) {
        t.off = t.load;
        monitor.disconnect();
        resolve();
      }
    },{once:true});
  });
  addEventListener("load", async () => {
    try {
      const add = i => bt.call("add",i,1);
      check(await add(41) === 42, "first call");
      t.first = now();
      await hidden;
      t.mask = t.off-t.load;
      t.ready = Math.max(t.first,t.off);
      await wait(150);
      const emitted = [];
      const off = bt.events.on_backend(e => emitted.push(e));
      check(await add(1) === 2, "event");
      await bt.call("no_such_function").then(() => check(false,"missing error"), () => {});
      await wait(30);
      off();
      check(emitted.some(e => e.name==="add" && e.ok) && emitted.some(e => e.name==="no_such_function" && !e.ok), "backend events");
      const seq = Array.from({length:100},(_,i)=>i);
      const valid = a => a.length===100 && a.every((v,i)=>v===i+1);
      const test = async (key,n,fn,ok) => {
        const samples=[];
        for(let i=0;i<=n;i++){
          const start=now();
          const out=await fn(i);
          const time=now()-start;
          check(ok(out,i),key);
          if(i) samples.push(time);
        }
        t[key]=samples;
      };
      await test("small",40,add,(v,i)=>v===i+1);
      await test("visible",12,()=>bt.window.is_visible(),Boolean);
      await test("serial100",2,async()=>{
        const out=[];
        for(const i of seq) out.push(await add(i));
        return out;
      },valid);
      const calls=seq.map(i=>({name:"add",args:[i,1]}));
      if(bt.call_batch){
        await test("batch100",6,()=>bt.call_batch(calls),valid);
        check((await bt.call_batch([{name:"missing_value"},{name:"reflect",args:[null]}])).every(x=>x===null),"empty/null");
        await bt.call_batch([{name:"add",args:[1,2]},{name:"not_here"}]).then(
          ()=>check(false,"batch did not reject"),err=>check(String(err).includes("index 1"),"batch error index"));
      }
      const text='Hello "BT" 中文\n'.repeat(14000);
      await test("text",6,()=>bt.call("reflect",text),v=>v===text);
      const rows=Array.from({length:stress?10000:1000},(_,id)=>({id,enabled:id%2===0,title:"Row "+id,amount:id+23.25}));
      await test("rows",stress?8:6,()=>bt.call("reflect",rows),v=>v.length===rows.length && v.every((r,i)=>r.id===i && r.title===rows[i].title && r.amount===rows[i].amount && r.enabled===rows[i].enabled));
      // A data-dependent loop cannot be folded into a constant sum. The row
      // checksum also exercises JSON input without returning the table to JS.
      await test("dynamic",6,()=>bt.call("dynamic_loop",stress?2000000:100000),v=>v===(stress?67999969:3399969));
      await test("aggregate",8,()=>bt.call("sum_enabled",rows),v=>v===(stress?25111250:261125));
      await test("asset",8,async()=> {
        const response=await fetch("payload.txt",{cache:"no-store"});
        return response.text();
      },v=>v.length===524288 && v.startsWith("BT"));
      t.busy=[];
      for(let n=0;n<3;n++){
        const slow=bt.call("slow");
        await wait(25);
        const start=now();
        check(await bt.window.is_visible(),"slow window");
        t.busy.push(now()-start);
        check(await slow===42,"slow result");
      }
      check(await bt.call("increment")===1,"initial counter");
      check((await Promise.all(seq.slice(0,12).map(()=>bt.call("increment")))).every((val,i)=>val===i+2),"VM queue");
      await bt.call("report",JSON.stringify(t));
      for(let i=0;i<600;i++){
        const requests=await bt.app.take_open_requests();
        if(requests.length) {
          check(requests[0][0]==="followup" && await bt.call("increment")===14,"forwarded instance");
          await bt.call("finish","ok");
          return;
        }
        await wait(25);
      }
      throw new Error("no forwarded request");
    } catch(e) {
      await bt.call("finish","FAIL "+String(e)).catch(()=>{});
    } finally {
      await bt.window.close();
    }
  },{once:true});
}

/** Build identical fixtures in separate directories. All writes stay under the temporary root. */
function build(label, runtime) {
  const cwd = join(root,label);
  mkdirSync(cwd);
  const out = file => JSON.stringify(join(cwd,file).replaceAll("\\","/"));
  const config = {app:{name:"BtPerf",id:"org.btlang.perf",title:"BT performance",entry:"index.html",mode:"static",storage:"global",main:"main.bt",single_instance:true},
    window:{width:320,height:120,hide_titlebar:true},dev:{console:false,devtools:false,watch:false},
    resources:["app.json","main.bt","index.html","payload.txt"]};
  writeFileSync(join(cwd,"app.json"),JSON.stringify(config));
  writeFileSync(join(cwd,"payload.txt"),"BT".repeat(262144));
  writeFileSync(join(cwd,"index.html"),'<!doctype html><meta charset=utf-8><body>BT performance check<script>('+probe.toString()+')('+stress+')</script>');
  writeFileSync(join(cwd,"main.bt"), [
    "counter = 0",
    "fn increment() { counter += 1\n return counter }",
    "fn add(a,b) { a+b }",
    "fn dynamic_loop(n) {",
    "  let numbers = [3, 5, 13, 21, 34, 55, 89]",
    "  let total = 0",
    "  for i in n { total += numbers[(total + i) % 7] }",
    "  return total",
    "}",
    "fn sum_enabled(rows) {",
    "  let total = 0",
    "  for item in rows { if item.enabled { total += item.amount } }",
    "  return total",
    "}",
    "fn missing_value() { empty }",
    "fn reflect(x) { x }",
    "fn slow() { sleep(200)\n return 42 }",
    "fn report(value) { fs("+out("report")+").write(value) }",
    "fn finish(value) { fs("+out("finish")+").write(value) }",
    "if BT.env('BT_PERF_DELAY') == 'yes' { sleep(200) }"
  ].join("\n"));
  const built=spawnSync(resolve(runtime),["build"],{cwd,env,windowsHide:true,encoding:"utf8",timeout:120000});
  assert.equal(built.status,0,built.stdout+built.stderr);
  return {label,cwd,exe:join(cwd,"dist","BtPerf.exe")};
}

/** Time an independent process and a second launch. Only terminate the child created here. */
async function measure({label,cwd,exe},heavy) {
  const report=join(cwd,"report"), finish=join(cwd,"finish");
  for(const path of [report,finish]) if(existsSync(path))rmSync(path);
  const opts={cwd,env:{...env,BT_PERF_DELAY:heavy?"yes":"no"},windowsHide:true};
  const start=performance.timeOrigin+performance.now();
  const child=spawn(exe,[],opts);
  const exited=once(child,"exit");
  try {
    for(let i=0;i<1500 && !existsSync(report) && !existsSync(finish) && child.exitCode===null;i++)await delay(30);
    if(existsSync(finish))throw Error(readFileSync(finish,"utf8"));
    assert.ok(existsSync(report),"No report from "+label);
    const second=performance.now();
    const sent=spawnSync(exe,["followup"],{...opts,timeout:12000});
    const repeat=performance.now()-second;
    assert.equal(sent.status,0,"Secondary launch failed");
    for(let i=0;i<400 && child.exitCode===null;i++)await delay(25);
    assert.equal(child.exitCode,0);
    assert.equal(readFileSync(finish,"utf8"),"ok");
    const t=JSON.parse(readFileSync(report,"utf8"));
    for(const key of ["load","off","first","ready"])t[key]+=t.origin-start;
    delete t.origin;
    return {label,heavy,repeat,...t};
  } finally {
    if(child.exitCode===null)child.kill();
    await exited;
    await delay(700);
  }
}

try {
  const fixtures=[build("before",oldExe),build("after",newExe)];
  for(let round=0;round<=Number(rounds);round++){
    for(const app of (round%4<2?[...fixtures].reverse():fixtures)){
      const result=await measure(app,round%2===0 && round!==0);
      console.log(JSON.stringify({round,...result},(_,value)=>typeof value==="number"?+value.toFixed(3):value));
    }
  }
} finally {
  // GPU helpers can retain WebView2 cache files briefly after the window closes.
  await rm(root,{recursive:true,force:true,maxRetries:20,retryDelay:300});
}
