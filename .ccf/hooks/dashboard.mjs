// Opens the dashboard in a headless browser and checks that it renders real
// data, raises no script errors, and shows hostile text as text.
// Usage: node dashboard.mjs <browser.exe> <api-url> <token> <scratch-dir>
import { spawn } from "node:child_process";
import { openSync, readFileSync } from "node:fs";
const [exe, base, token, scratch] = process.argv.slice(2);
const port = 9300 + Math.floor(Math.random() * 500);
const flags = ["--headless=new", `--remote-debugging-port=${port}`, `--user-data-dir=${scratch}/browser-profile`, "--window-size=1100,1400"];
// CI runners do not allow the browser's own sandbox; the page loaded is ours.
if (process.env.CI) flags.push("--no-sandbox", "--disable-gpu", "--disable-dev-shm-usage");
const browserLog = `${scratch}/browser.log`;
const logFd = openSync(browserLog, "a");
const browser = spawn(exe, [...flags, "about:blank"], { stdio: ["ignore", logFd, logFd] });
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const failures = [];
const expect = (ok, what) => { console.log(`  ${ok ? "ok  " : "FAIL"} ${what}`); if (!ok) failures.push(what); };
try {
  let target;
  for (let i = 0; i < 300 && !target; i++) { // up to a minute: the first start on a CI runner is slow
    await sleep(200);
    try { target = (await (await fetch(`http://127.0.0.1:${port}/json`)).json()).find((t) => t.type === "page"); } catch {}
  }
  if (!target) {
    let said = "";
    try { said = readFileSync(browserLog, "utf8").trim().split("\n").slice(-8).join(" | "); } catch {}
    throw new Error(`the browser did not start (${exe}): ${said || "it printed nothing"}`);
  }
  const ws = new WebSocket(target.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => { ws.onopen = resolve; ws.onerror = reject; });
  let id = 0;
  const pending = new Map(), problems = [];
  ws.onmessage = (m) => {
    const d = JSON.parse(m.data);
    if (d.id && pending.has(d.id)) { pending.get(d.id)(d.result || d); pending.delete(d.id); }
    if (d.method === "Runtime.exceptionThrown") problems.push(d.params.exceptionDetails.exception?.description || d.params.exceptionDetails.text);
    if (d.method === "Log.entryAdded" && d.params.entry.level === "error") problems.push(d.params.entry.text);
  };
  const send = (method, params = {}) => new Promise((r) => { pending.set(++id, r); ws.send(JSON.stringify({ id, method, params })); });
  const ev = async (expression) => (await send("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true })).result?.value;
  const text = () => ev("document.querySelector('main').innerText");
  // Wait for the page to show something, instead of sleeping a fixed time.
  const until = async (needle) => { for (let i = 0; i < 50; i++) { if (((await text()) || "").includes(needle)) return true; await sleep(100); } return false; };

  await send("Runtime.enable"); await send("Log.enable"); await send("Page.enable");
  await send("Page.navigate", { url: base + "/" });
  expect(await until("Sign in"), "shows the sign-in form");
  await ev(`document.querySelector('input').value='freeway_wrong';document.querySelector('form').requestSubmit()`);
  expect(await until("not accepted"), "refuses a wrong token with a clear message");
  problems.length = 0; // The 401 above is logged by the browser as a failed request.
  await ev(`document.querySelector('input').value=${JSON.stringify(token)};document.querySelector('form').requestSubmit()`);
  expect(await until("demo"), "lists the project after signing in");
  expect(!(await text()).includes("[object"), "renders elements, not their string form");
  await ev("document.querySelector('.card a').click()");
  expect(await until("Add a service") && (await text()).includes("active"), "project page shows the service as active");
  await ev("document.querySelector('.card a').click()");
  expect(await until("Live at"), "service page streams the deployment log");
  expect((await text()).includes("Roll back") || (await text()).includes("Deployments"), "service page lists deployments");
  await ev(`(()=>{const k=document.querySelector('input[placeholder=KEY]');k.value='XSS';document.querySelector('input[placeholder=value]').value='<img src=x onerror=window.__pwned=1>';k.form.requestSubmit()})()`);
  expect(await until("<img src=x"), "a variable holding markup is shown as text");
  expect(!(await ev("!!window.__pwned")), "that markup did not run");
  expect(problems.length === 0, "no script errors" + (problems.length ? ": " + problems.join("; ") : ""));
  ws.close();
} catch (e) {
  expect(false, "dashboard check ran: " + e.message);
} finally {
  browser.kill();
}
await sleep(300);
process.exit(failures.length ? 1 : 0);
