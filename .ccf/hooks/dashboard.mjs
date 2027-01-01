// Opens the dashboard in a headless browser and checks that it renders real
// data, raises no script errors, and shows hostile text as text.
// Usage: node dashboard.mjs <browser.exe> <api-url> <token> <scratch-dir>
import { spawn } from "node:child_process";
import { createServer } from "node:http";
import { appendFileSync, existsSync, mkdirSync, openSync, readFileSync, writeFileSync } from "node:fs";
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
  // The log is followed with a request the server holds open: a new line
  // shows without the page asking again and again.
  const asked = () => ev("performance.getEntriesByType('resource').filter((r) => r.name.includes('/logs?')).length");
  const shownId = ((await ev("[...document.querySelectorAll('h2')].map((h) => h.textContent).find((t) => t.startsWith('Log of '))")) || "").slice(7);
  const wrote = Date.now();
  appendFileSync(`${scratch}/data/logs/${shownId}.log`, "a line written while the page is open\n");
  expect(await until("a line written while the page is open"), "a line written later shows without reloading");
  const took = Date.now() - wrote;
  console.log(`       (it showed after ${took} ms)`);
  const before = await asked();
  await sleep(3500);
  const during = (await asked()) - before;
  expect(during <= 1, `a quiet log is not asked for over and over (${during} requests in 3.5 s; polling made 2 or more)`);
  // Each drawing of the page follows the log. One left open by each would use
  // up the few connections a browser makes to a server, and the page would hang.
  // For its first 20 s the browser lets equal requests share one connection,
  // so the hang only shows after that.
  for (let i = 0; i < 12; i++) await ev("route()");
  await sleep(21000);
  const from = Date.now();
  await ev("route()");
  const slowest = Date.now() - from;
  expect(slowest < 3000, `the page is drawn again at once after many times before (it took ${slowest} ms)`);
  expect(await until("a line written while the page is open"), "and still follows the log");
  // Searching the log: only matching lines, in any case, also as new ones come.
  const box = () => ev("document.querySelector('pre').textContent");
  const find = (what) => ev(`(()=>{const i=document.querySelector('input[type=search]');i.value=${JSON.stringify(what)};i.dispatchEvent(new Event('input'))})()`);
  const all = await box();
  await find("WRITTEN while");
  expect((await box()) === "a line written while the page is open", "searching the log shows only the lines containing the text, in any case");
  expect(/\b1 of \d+ lines/.test(await text()), "and says how many of how many");
  appendFileSync(`${scratch}/data/logs/${shownId}.log`, "something else\n<b>also</b> written while searching\n");
  expect(await until("<b>also</b> written while searching") && !(await box()).includes("something else"), "a new line shows during a search only if it matches, markup as text");
  await ev("route()");
  expect(await until("2 of ") && !(await box()).includes("something else"), "the search is kept when the page is drawn again");
  await find("no line says this");
  expect((await box()) === "" && (await text()).includes("0 of "), "a search that finds nothing says so");
  await find("");
  expect((await box()) === all + "something else\n<b>also</b> written while searching\n", "clearing the search brings the whole log back");
  expect((await text()).includes("Roll back") || (await text()).includes("Deployments"), "service page lists deployments");
  await ev(`(()=>{const k=document.querySelector('input[placeholder=KEY]');k.value='XSS';document.querySelector('input[placeholder=value]').value='<img src=x onerror=window.__pwned=1>';k.form.requestSubmit()})()`);
  expect(await until("<img src=x"), "a variable holding markup is shown as text");
  expect(!(await ev("!!window.__pwned")), "that markup did not run");
  // The usage charts, drawn from samples written straight into the database.
  // The app's own, one a minute, are turned away until the charts are checked.
  let sqlite = null;
  try { sqlite = await import("node:sqlite"); } catch {}
  if (!sqlite) {
    console.log("  skip usage charts: this Node has no sqlite module");
  } else {
    const db = new sqlite.DatabaseSync(`${scratch}/data/freeway.db`);
    db.exec("PRAGMA busy_timeout=5000; CREATE TRIGGER only_ours BEFORE INSERT ON usage WHEN NEW.memory_limit <> 1073741824 BEGIN SELECT RAISE(IGNORE); END; DELETE FROM usage");
    await ev("route()");
    // A sample taken before this may have been on the page.
    let stale = true;
    for (let i = 0; i < 50 && stale; i++) { await sleep(100); stale = !(await text()).includes("Log of") || (await text()).includes("Usage, last hour"); }
    expect(!stale, "no usage card while there are no samples");
    const svc = db.prepare("SELECT id FROM services").get().id, env = db.prepare("SELECT id FROM environments").get().id;
    const now = Math.floor(Date.now() / 1000), add = db.prepare("INSERT INTO usage(service_id,environment_id,at,cpu,memory,memory_limit,net_in,net_out) VALUES(?,?,?,?,?,?,?,?)");
    // The first ten are from before traffic was kept. From the eleventh the
    // totals grow by 1 kB in and 3 kB out a minute, and start again at the
    // twenty-first, as a new deployment's would.
    const total = (i, per) => i < 10 ? null : i < 20 ? (i - 10) * per : 500 + (i - 20) * per;
    for (let i = 0; i < 30; i++) add.run(svc, env, now - (29 - i) * 60, i === 12 ? 87.5 : 3 + i / 10, (200 + i * 10) * 1048576, 1024 * 1048576, total(i, 1000), total(i, 3000));
    db.close();
    await ev("route()");
    expect(await until("Usage, last hour"), "the usage card appears once there are samples");
    const page = await text();
    expect(page.includes("490 MiB") && page.includes("Peak 490 MiB of 1.0 GiB allowed"), "memory shows the latest value and the peak against the limit");
    expect(page.includes("5.9% of one core") && page.includes("Peak 87.5% of one core"), "processor shows the latest value and the peak");
    expect((await ev("document.querySelectorAll('#usage polyline').length")) === 3 && (await ev("document.querySelector('#usage polyline').getAttribute('points').split(' ').length")) === 30, "each chart draws a line through all 30 samples");
    await ev(`(()=>{const c=document.querySelectorAll('#usage svg')[1];c.focus();for(let i=0;i<18;i++)c.dispatchEvent(new KeyboardEvent('keydown',{key:'ArrowLeft'}))})()`);
    expect(((await ev("document.querySelectorAll('#usage .at')[1].textContent")) || "").includes("87.5% of one core"), "the arrow keys read a single minute's value");
    expect((await ev("document.querySelectorAll('#usage details tr').length")) === 31, "the same samples are available as a table");
    expect(page.includes("4.0 kB a minute") && page.includes("18.5 kB in, 54.5 kB out"), "network shows the last minute and the hour's totals, counting a restart of the totals once");
    expect((await ev("document.querySelectorAll('#usage polyline')[2].getAttribute('points').split(' ').length")) === 19, "the network line starts where totals were first kept");
    expect(Math.abs(parseFloat(await ev("document.querySelectorAll('#usage polyline')[2].getAttribute('points')")) - 300 * 11 / 29) < 0.2, "and is drawn on the same hour as the other two, not stretched over it");
    await ev(`(()=>{const c=document.querySelectorAll('#usage svg')[2];c.focus();for(let i=0;i<10;i++)c.dispatchEvent(new KeyboardEvent('keydown',{key:'ArrowLeft'}))})()`);
    expect(((await ev("document.querySelectorAll('#usage .at')[2].textContent")) || "").includes("1.0 kB a minute"), "the minute the totals started again reads as the new totals, not a negative");

    // The request charts. Nothing has asked the proxy for anything, so rows
    // are written the same way.
    expect(!(await text()).includes("Requests, last hour"), "no request card while there were no requests");
    const counts = new sqlite.DatabaseSync(`${scratch}/data/freeway.db`);
    const then = Math.floor(Date.now() / 1000), row = counts.prepare("INSERT INTO requests(service_id,environment_id,at,requests,client_errors,server_errors,total_us,slowest_us,times) VALUES(?,?,?,?,?,?,?,?,?)");
    row.run(svc, env, then - 30 * 60 - 5, 10, 2, 1, 50000, 30000, "[[79,9],[102,1]]");
    row.run(svc, env, then - 10 * 60 - 5, 20, 1, 0, 200000, 340000, "[[79,19],[130,1]]");
    row.run(svc, env, then - 5, 5, 0, 0, 20000, 6000, null);
    await ev("route()");
    expect(await until("Requests, last hour"), "the request card appears once there were requests");
    const card = (await ev("document.querySelector('#requests').innerText")) || "";
    expect((await ev("!!(document.querySelector('#requests').compareDocumentPosition(document.querySelector('#usage')) & Node.DOCUMENT_POSITION_FOLLOWING)")), "it comes before the usage card");
    expect(card.includes("5 a minute") && card.includes("35 in the hour, 3 refused (4xx), 1 failed (5xx)"), "requests shows the last minute, and the hour's total and errors");
    expect(card.includes("4.0 ms") && card.includes("Slowest 340 ms") && !card.includes("95% within 31"), "answer time shows the latest mean and the slowest, and no 95% time when some are not known");
    const known = async (times) => { counts.prepare("UPDATE requests SET times=? WHERE requests=5").run(times); await ev("route()"); await sleep(300); await until("Requests, last hour"); };
    await known("[[79,5]]");
    expect(((await ev("document.querySelector('#requests').innerText")) || "").includes("95% within 31 ms, slowest 340 ms"), "and the time 95% stayed within once all are");
    await known(null);
    counts.close();
    const line = (n) => ev(`document.querySelectorAll('#requests polyline')[${n}].getAttribute('points')`);
    expect(((await line(0)) || "").split(" ").length === 60, "the request line has a point for each minute of the hour");
    const times = ((await line(1)) || "").split(" ");
    expect(times.length === 3 && Math.abs(parseFloat(times[0]) - 300 * 29 / 59) < 0.2 && Math.abs(parseFloat(times[2]) - 300) < 0.2, "answer times are only for minutes with requests, each at its place in the hour");
    await ev(`(()=>{const c=document.querySelectorAll('#requests svg')[1];c.focus();for(let i=0;i<2;i++)c.dispatchEvent(new KeyboardEvent('keydown',{key:'ArrowLeft'}))})()`);
    expect(((await ev("document.querySelectorAll('#requests .at')[1].textContent")) || "").includes("10 ms"), "the arrow keys read a single minute's answer time");
    const rows = (await ev("[...document.querySelectorAll('#requests details tr')].map((r) => [...r.cells].slice(1).map((c) => c.textContent).join('|'))")) || [];
    expect(JSON.stringify(rows) === JSON.stringify(["Requests|4xx|5xx|Average|95% within", "10|2|1|5.0 ms|30 ms", "20|1|0|10 ms|4.1 ms", "5|0|0|4.0 ms|"]), "the same minutes are available as a table, with nothing where a time was not kept");
  }
  // And a sample of what the app itself uses, taken by the server.
  if (sqlite) {
    const db = new sqlite.DatabaseSync(`${scratch}/data/freeway.db`);
    db.exec("PRAGMA busy_timeout=5000; DROP TRIGGER only_ours; DELETE FROM usage");
    let real;
    for (let i = 0; i < 150 && !real; i++) { await sleep(500); real = db.prepare("SELECT memory, memory_limit, net_in FROM usage").get(); }
    db.close();
    expect(real && real.memory > 1e6 && real.memory_limit > real.memory && real.net_in === null, `the server samples what a plain process uses (${JSON.stringify(real)})`);
    await ev("route()");
    // The charts drawn before have a third one: wait for the page to be drawn again.
    let charts;
    for (let i = 0; i < 50 && charts !== 2; i++) { await sleep(100); charts = await ev("document.querySelectorAll('#usage polyline').length"); }
    expect(charts === 2 && (await text()).includes("Usage, last hour"), `and the page shows it, without a chart for the network, which is not known (${charts} charts${charts === 2 ? "" : "; the page says: " + (await ev("document.getElementById('error').textContent")) + "; the browser: " + problems.join("; ")})`);
    expect(problems.length === 0, "no script errors so far" + (problems.length ? ": " + problems.join("; ") : ""));
  }
  // Backups. This server runs plain processes and makes none, so they are
  // written into its database and folder.
  if (sqlite) {
    expect(!(await text()).includes("Backups"), "a service without a volume has no backups card");
    const db = new sqlite.DatabaseSync(`${scratch}/data/freeway.db`);
    const svc = db.prepare("SELECT id FROM services").get().id, env = db.prepare("SELECT id FROM environments").get().id;
    db.prepare("UPDATE services SET volume_path='/data'").run();
    const add = db.prepare("INSERT INTO backups(id,service_id,environment_id,created_at,size,kind,state,error) VALUES(?,?,?,?,?,?,?,?)");
    const now = Math.floor(Date.now() / 1000);
    add.run("aaaaaaaaaaaa", svc, env, now - 200, 1234567, "by hand", "ready", null);
    add.run("bbbbbbbbbbbb", svc, env, now - 100, 0, "on schedule", "failed", "<b>disk full</b>");
    add.run("cccccccccccc", svc, env, now, 0, "by hand", "running", null);
    mkdirSync(`${scratch}/data/backups/${svc}`, { recursive: true });
    writeFileSync(`${scratch}/data/backups/${svc}/aaaaaaaaaaaa.tar.gz`, "a backup's data");
    await ev("route()");
    expect(await until("1.2 MB"), "a service with a volume lists its backups");
    const card = () => ev("document.querySelector('#backups')?.innerText || ''");
    expect((await card()).includes("on schedule: <b>disk full</b>"), "with why one failed, markup as text");
    const buttons = () => ev("[...document.querySelectorAll('#backups table button')].map((b) => b.getAttribute('aria-label')).join()");
    expect((await buttons()) === "" && (await ev("document.querySelector('#backups .btn').disabled")), "while one is being made no other can be started");
    db.prepare("UPDATE backups SET state='ready', size=5 WHERE id='cccccccccccc'").run();
    for (let i = 0; i < 40 && !(await buttons()); i++) await sleep(100);
    expect((await buttons()) === "Restore cccccccccccc,Download cccccccccccc,Delete cccccccccccc,Delete bbbbbbbbbbbb,Restore aaaaaaaaaaaa,Download aaaaaaaaaaaa,Delete aaaaaaaaaaaa", "it shows by itself when that is done, and a failed one can only be deleted");
    const press = (label) => ev(`document.querySelector('#backups [aria-label="${label}"]').click()`);
    await ev("window.confirm = (t) => { window.__asked = t; return false; }");
    await press("Delete aaaaaaaaaaaa"); await press("Restore aaaaaaaaaaaa"); await sleep(300);
    expect((await ev("window.__asked")).startsWith("Put back the data") && (await buttons()).includes("Delete aaaaaaaaaaaa"), "deleting and restoring ask first, and no means no");
    await ev("window.__saved = null; URL.createObjectURL = (b) => { b.text().then((t) => window.__saved = t); return 'about:blank#'; }; HTMLAnchorElement.prototype.click = function () { window.__name = this.download; }");
    await press("Download aaaaaaaaaaaa");
    for (let i = 0; i < 30 && !(await ev("window.__saved")); i++) await sleep(100);
    expect((await ev("window.__saved")) === "a backup's data" && (await ev("window.__name")) === "aaaaaaaaaaaa.tar.gz", "a backup is downloaded whole, under its own name");
    await ev("window.confirm = () => true");
    await press("Delete aaaaaaaaaaaa");
    for (let i = 0; i < 30 && (await buttons()).includes("aaaaaaaaaaaa"); i++) await sleep(100);
    expect(!(await buttons()).includes("aaaaaaaaaaaa") && !existsSync(`${scratch}/data/backups/${svc}/aaaaaaaaaaaa.tar.gz`), "a deleted one is gone from the list and the disk");
    problems.length = 0;
    db.prepare("INSERT INTO backups(id,service_id,environment_id,kind,state,size,created_at) VALUES('dddddddddddd',?,?,'by hand','running',0,?)").run(svc, env, now);
    await ev("document.querySelector('#backups .btn').click()");
    let said = "";
    for (let i = 0; i < 30 && !said; i++) { await sleep(100); said = await ev("document.querySelector('#error').textContent"); }
    expect(said.includes("still going on"), "a refusal is shown in the server's words");
    problems.length = 0; // The refusal is logged by the browser as a failed request.
    db.prepare("DELETE FROM backups WHERE id='dddddddddddd'").run();
    const volume = `${scratch}/data/volumes/${svc}-production`;
    mkdirSync(volume, { recursive: true }); writeFileSync(`${volume}/note.txt`, "kept");
    await ev("route()"); await sleep(300);
    await ev("document.querySelector('#backups .btn').click()");
    let made;
    for (let i = 0; i < 100 && made?.state !== "ready"; i++) { await sleep(100); made = db.prepare("SELECT id, state FROM backups WHERE id NOT IN ('bbbbbbbbbbbb','cccccccccccc')").get(); }
    expect(made?.state === "ready" && existsSync(`${scratch}/data/backups/${svc}/${made.id}.tar.gz`), "a backup asked for here is made");
    for (let i = 0; i < 50 && !(await buttons()).includes("Restore " + made?.id); i++) await sleep(100);
    expect((await buttons()).includes("Restore " + made?.id), "and is listed when it is ready, without reloading");
    db.prepare("INSERT INTO backup_schedules(service_id,environment_id,schedule,keep,last_run) VALUES(?,?,?,?,?)").run(svc, env, "0 3 * * *", 7, now);
    db.close();
    await ev("route()");
    expect(await until("On schedule: 0 3 * * * (UTC), keeping 7"), "the schedule is shown");
    await ev("[...document.querySelectorAll('#backups button')].find((b) => b.textContent === 'Turn off').click()");
    for (let i = 0; i < 30 && (await card()).includes("On schedule"); i++) await sleep(100);
    expect(!(await card()).includes("On schedule") && (await ev("!!document.querySelector('[aria-label=\"Backup schedule\"]')")), "and can be turned off, which offers to set one");
  }
  // Deploy on push is only for a service with a repository.
  expect(!(await text()).includes("Deploy on push"), "a service without a repository has no deploy-on-push switch");
  if (sqlite) {
    const db = new sqlite.DatabaseSync(`${scratch}/data/freeway.db`);
    // An address that answers nothing, so nothing is fetched or deployed.
    db.prepare("UPDATE services SET repo='https://127.0.0.1:9/none.git'").run();
    await ev("route()");
    expect(await until("On: new commits"), "one with a repository says pushes are deployed");
    const flip = (label) => ev(`[...document.querySelectorAll('button')].filter((b) => b.textContent === '${label}').pop().click()`);
    await flip("Turn off");
    expect(await until("Off: new commits") && db.prepare("SELECT deploy_on_push AS v FROM services").get().v === 0, "which can be turned off");
    await flip("Turn on");
    expect(await until("On: new commits") && db.prepare("SELECT deploy_on_push AS v FROM services").get().v === null, "and on again");
    db.prepare("UPDATE services SET repo=NULL").run();
    db.close();
  }
  // On a phone: no cell so narrow that its text stands on end, and nothing to scroll sideways for.
  await send("Emulation.setDeviceMetricsOverride", { width: 390, height: 800, deviceScaleFactor: 1, mobile: false });
  await sleep(200);
  const tall = await ev("[...document.querySelectorAll('.lines td')].filter((c) => c.offsetHeight > 60).length");
  const cells = await ev("document.querySelectorAll('.lines td').length");
  expect(cells > 4 && tall === 0, `the lists can be read on a narrow screen (${tall} of ${cells} cells squeezed)`);
  expect(await ev("document.documentElement.scrollWidth <= innerWidth"), "and the page is no wider than the screen");
  // The project's alerts, still on the narrow screen.
  const heard = [];
  const receiver = createServer((q, r) => { let b = ""; q.on("data", (x) => b += x).on("end", () => { heard.push(JSON.parse(b)); r.end(); }); });
  await new Promise((r) => receiver.listen(0, "127.0.0.1", r));
  await ev("document.querySelectorAll('header a, a').forEach((a) => { if (a.getAttribute('href')?.startsWith('#/p/')) location.hash = a.getAttribute('href'); })");
  expect(await until("Save limits"), "the project page has its alerts");
  const shared = () => ev("document.querySelector('#shared').innerText");
  await ev("(() => { const [k, v] = document.querySelectorAll('#shared input'); k.value = 'SHOWN'; v.value = 'one-for-all'; document.querySelector('#shared form').requestSubmit(); })()");
  expect(await until("one-for-all"), "a shared variable can be set");
  expect(await ev("document.documentElement.scrollWidth <= innerWidth"), "and the page still fits the screen");
  await ev("[...document.querySelectorAll('#shared tr')].find((r) => r.innerText.includes('SHOWN')).querySelector('button').click()");
  for (let i = 0; i < 30 && (await shared()).includes("SHOWN"); i++) await sleep(100);
  expect(!(await shared()).includes("SHOWN"), "and removed");
  await until("Save limits");
  const did = await ev("document.querySelector('#activity')?.innerText || ''");
  expect(did.includes("admin changed the shared variables") && !did.includes("SHOWN"), "the project page says who did what, without the variable's name");
  // With a token that may only look, both pages still open, without what it may not see.
  const quiet = problems.length;
  const admin = await ev("(async()=>{const t=token;token=(await api('POST','/tokens',{name:'viewer',role:'read'})).token;await route();return t})()");
  expect(await until("Save limits") && !(await ev("!!document.querySelector('#shared') || !!document.querySelector('#activity')")), "a token that may only look still opens the project page");
  const projectPage = await ev("location.hash");
  await ev("(async()=>{const p=await api('GET','/projects/'+location.hash.split('/')[2]);location.hash='#/s/'+p.services[0].service.id})()");
  expect(await until("This token may not see variables.") && (await text()).includes("Deployments"), "and the service page");
  // The browser reports each refusal by itself: shared variables, activity, variables.
  const refused = problems.splice(quiet);
  expect(refused.length === 3 && refused.every((p) => p.includes("status of 403")), "with those three refusals and no other error" + (refused.length === 3 ? "" : ": " + refused.join("; ")));
  await ev(`token=${JSON.stringify(admin)};location.hash='${projectPage}'`);
  await until("Save limits");
  const alerts = () => ev("document.querySelector('#alerts').innerText");
  const field = (label) => `document.querySelector('#alerts [aria-label="${label}"]')`;
  const values = () => ev("[...document.querySelectorAll('#alerts input[type=number]')].map((i) => i.value).join()");
  const tap = (label) => ev(`[...document.querySelectorAll('#alerts button')].find((b) => b.textContent === '${label}').click()`);
  expect((await values()) === "90,,,", "only memory is watched until more is set");
  await ev(`${field("Alerts address")}.value='http://127.0.0.1:${receiver.address().port}/s3cret'`);
  await tap("Set");
  expect(await until("Sent to 127.0.0.1") && !(await ev("document.documentElement.innerHTML")).includes("s3cret"), "an address can be set, and only its host is shown");
  await tap("Send a test");
  expect(await until("Delivered (200).") && heard.length === 1 && heard[0].status === "test", "a test message arrives");
  await ev(`${field("Memory limit")}.value='';${field("Slow limit")}.value='500'`);
  await tap("Save limits");
  expect(await until("Saved."), "limits can be saved");
  await ev("route()"); await sleep(300); await until("Sent to");
  expect((await values()) === ",,,500", "and are there when the page is opened again, an empty one being off");
  await ev(`${field("Errors limit")}.value='101'`);
  await tap("Save limits"); await sleep(300);
  await ev("route()"); await sleep(300); await until("Sent to");
  expect((await values()) === ",,,500", "one that makes no sense is not saved");
  expect(await ev("document.documentElement.scrollWidth <= innerWidth"), "the page is no wider than the screen");
  await ev("window.confirm = () => false"); await tap("Turn off"); await sleep(300);
  expect((await alerts()).includes("Sent to"), "turning it off asks first");
  await ev("window.confirm = () => true"); await tap("Turn off");
  for (let i = 0; i < 30 && (await alerts()).includes("Sent to"); i++) await sleep(100);
  expect(!(await alerts()).includes("Sent to") && (await ev(`!!${field("Alerts address")}`)), "and then an address can be set again");
  receiver.close();
  // Pictures to look at, when a folder for them is given.
  const shot = async (name) => process.env.QA_SHOTS && writeFileSync(`${process.env.QA_SHOTS}/${name}.png`, Buffer.from((await send("Page.captureScreenshot", { captureBeyondViewport: true })).data, "base64"));
  await shot("alerts-phone");
  await send("Emulation.clearDeviceMetricsOverride"); await sleep(200);
  await shot("alerts");
  // A branch per environment. Nothing is cloned: the service is never deployed.
  const repoSvc = await ev(`(async()=>{const p=(await api("GET","/projects"))[0].id;await api("POST","/projects/"+p+"/environments",{name:"staging"});
    return (await api("POST","/projects/"+p+"/services",{name:"from-repo",repo:"https://repo.invalid/app.git"})).id})()`);
  const branch = (env) => `document.querySelector('[aria-label="Branch in ${env}"]')`;
  await ev(`envName='production';location.hash='#/s/${repoSvc}'`);
  expect(await until("On: new commits are deployed by themselves") && (await ev(branch("production") + ".value")) === "", "production follows the repository's default branch");
  await ev("envName='staging';route()");
  expect(await until("Not in staging until it has a branch of its own"), "another environment does not, and the page says why");
  await ev(`${branch("staging")}.value='develop';${branch("staging")}.form.requestSubmit()`);
  expect(await until("On: new commits are deployed by themselves") && (await ev(branch("staging") + ".value")) === "develop", "given a branch of its own it follows that one");
  await shot("branch");
  await ev(`${branch("staging")}.value='';${branch("staging")}.form.requestSubmit()`);
  expect(await until("Not in staging until it has a branch of its own"), "and emptying the field undoes that");
  // Environments: one made with another's variables, and deleted.
  await ev(`(async()=>{await api("PUT","/services/${repoSvc}/variables?environment=staging",{set:{COPIED:"yes"}});location.hash='#/p/'+(await api("GET","/projects"))[0].id})()`);
  expect(await until("with the variables of staging"), "the project page can add an environment");
  await ev("(() => { const i = document.querySelector('[aria-label=\"New environment name\"]'); i.value = 'trial'; i.form.requestSubmit(); })()");
  expect(await until("with the variables of trial") && (await ev(`api("GET","/services/${repoSvc}/variables?environment=trial").then((v) => v.COPIED)`)) === "yes", "which starts with the other one's variables");
  const press = "[...document.querySelectorAll('button')].find((b) => b.textContent === 'Delete environment')";
  await ev(`window.confirm = () => false; ${press}.click()`); await sleep(300);
  expect(await ev("envName === 'trial'"), "deleting it asks first");
  await ev(`window.confirm = () => true; ${press}.click()`);
  expect(await until("with the variables of production") && !(await ev("[...document.querySelectorAll('select option')].map((o) => o.value).join()")).includes("trial"), "and then it is gone, and production is shown");
  expect(!(await ev(`!!${press}`)), "production itself cannot be deleted there");
  await ev("envName='production'");
  expect(problems.length === 0, "no script errors" + (problems.length ? ": " + problems.join("; ") : ""));
  ws.close();
} catch (e) {
  expect(false, "dashboard check ran: " + e.message);
} finally {
  browser.kill();
}
await sleep(300);
process.exit(failures.length ? 1 : 0);
