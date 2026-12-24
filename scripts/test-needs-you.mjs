// MAVERICK_E2E_CHROME=/path/to/browser node scripts/test-needs-you.mjs
// Drive the extension without attaching a debugger, which can prevent discarding.
import { spawn } from "node:child_process";
import { createServer } from "node:http";
import { mkdtempSync, readFileSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { once } from "node:events";

async function exercise(url) {
  const check = (ok, why) => { if (!ok) throw new Error(why); };
  const sleep = () => new Promise(resolve => setTimeout(resolve, 100));
  const first = (await chrome.tabs.query({ active: true }))[0];
  const { id } = await chrome.tabs.create({ url, active: true });
  const current = () => replacements.get(id) ?? id;
  const script = async func => (await chrome.scripting.executeScript({ target: { tabId: current() }, func }))[0].result;
  const tab = () => chrome.tabs.get(current());
  const expire = () => { waiting.get(current()).since = 0; };
  const discard = async () => {
    await unloadIdle(current());
    return (await tab()).discarded;
  };
  const wait = refill => run({ method: "tabs.wait", tabId: id, minutes: 15, refill });
  const leave = async () => { await chrome.tabs.update(first.id, { active: true }); await sleep(); };
  const loaded = async () => { while ((await tab()).discarded || (await tab()).status !== "complete") await sleep(); };
  const listed = async () => {
    const sent = [];
    const held = port;
    port = { postMessage: message => sent.push(message) };
    await sendTabs();
    port = held;
    return sent[0].tabs.find(tab => tab.id === id).unloaded;
  };
  while ((await tab()).status !== "complete") await sleep();
  await script(() => {
    document.querySelector("#name").value = "Ada";
    document.querySelector("#why").value = "Example";
    document.querySelector("#check").checked = true;
  });
  const saved = [];
  port = { postMessage: message => { if (message.kind === "edit") saved.push(message); } };
  check(await run({method: "tabs.track", tabId: id, draftId: 7, edits: []}), "start edit tracking");
  // Everything that used to keep a form loaded: a file, a custom list, a frame, a password.
  await script(() => document.forms[0].insertAdjacentHTML("beforeend",
    '<input type=file><div role=combobox></div><iframe srcdoc="<p>check</p>"></iframe><input type=password value=test><button type=button id=next>Next</button><button type=button id=send>Submit application</button>'));
  await sleep();
  await wait(true);
  expire();
  check(!await discard(), "active tab");
  await leave();
  check(!await discard(), "the time starts when the user leaves");
  expire();
  await run({ method: "tabs.timeout", minutes: 0 });
  check(!await discard(), "disabled timeout");
  await run({ method: "tabs.timeout", minutes: 15 });
  await script(() => document.querySelector("#next").click());
  check(await listed() === null, "a loaded tab is not listed as unloaded");
  check(await discard(), "background form");
  check(await listed() === "visited", "unloaded after a visit");
  check((await chrome.storage.session.get("waiting")).waiting[current()].unloaded, "kept across a worker restart");
  check(!await run({ method: "tabs.has", tabId: id, selector: "form" }), "confirmation check");
  check((await tab()).discarded, "confirmation check woke tab");
  await run({ method: "tabs.activate", tabId: id });
  await loaded();
  await sleep();
  check(await listed() === null, "the app sees the tab come back");
  await leave();
  expire();
  check(!await discard(), "a tab that is back waits for the app");
  // Maverick fills a form again without the user: the debugger loads the page first.
  await run({ method: "tabs.forget", tabId: id });
  await wait(true);
  expire();
  check(await discard(), "untouched form");
  check(await listed() === "untouched", "unloaded without a visit");
  await run({ method: "debugger.attach", tabId: id });
  check(!(await tab()).discarded && !(await tab()).active, "loaded in the background");
  check((await run({ method: "debugger.send", tabId: id, command: "Runtime.evaluate",
    params: { expression: "document.forms.length" } })).result.value === 1, "page is there for the debugger");
  await run({ method: "debugger.detach", tabId: id });
  // A press that may have sent the application keeps the tab.
  await script(() => document.forms[0].insertAdjacentHTML("beforeend", "<button type=button id=send>Submit application</button>"));
  await wait(true);
  await script(() => document.querySelector("#send").click());
  expire();
  check(!await discard(), "possibly sent form");
  await chrome.tabs.reload(current());
  await sleep();
  await loaded();
  expire();
  check(!await discard(), "possibly sent form after a reload");
  // On a page the extension cannot read, edits are lost, so a visit keeps the tab.
  await wait(true);
  waiting.get(current()).readable = false;
  waiting.get(current()).visited = true;
  expire();
  check(!await discard(), "visited page of another site");
  waiting.get(current()).visited = false;
  check(await discard(), "untouched page of another site");
  await run({ method: "tabs.activate", tabId: id });
  await loaded();
  await sleep();
  await script(() => { document.querySelector("#why").value = "Example"; });
  await run({method: "tabs.track", tabId: id, draftId: 7, edits: []});
  // Simulate typing with browser input. JavaScript-generated events must not count.
  await script(() => {
    const field = document.querySelector("#why");
    field.focus();
    field.select();
    field.dispatchEvent(new Event("input", {bubbles:true}));
  });
  check(saved.length === 0, "synthetic input");
  const target = { tabId: current() };
  await chrome.debugger.attach(target, "1.3");
  await chrome.debugger.sendCommand(target, "Input.insertText", {text:"My own answer"});
  await chrome.debugger.detach(target);
  await sleep();
  const last = saved.at(-1);
  check(last?.draftId === 7 && last.edit.value === "My own answer" && last.edit.edited, "trusted edit");
  const replay = edit => run({method:"tabs.track",tabId:id,draftId:7,edits:[edit]});
  await script(() => { document.querySelector("#why").value = "Model answer"; });
  check(!await replay({...last.edit, question:"A different question"}), "changed wording");
  check(await script(() => document.querySelector("#why").value === "Model answer"), "wrong question untouched");
  check(await replay(last.edit), "restore edit");
  check(await script(() => document.querySelector("#why").value === "My own answer"), "edit wins");
  check(await replay({...last.edit,value:""}), "restore clear");
  check(await script(() => !document.querySelector("#why").value), "clear wins");
  // A sign-in page has nothing to fill again, and is unloaded again after a look.
  await wait(false);
  await leave();
  expire();
  check(await discard(), "sign-in page");
  check(await listed() === null, "the app leaves a sign-in page alone");
  check(applicationId(current()) === id, "original ID after more than one discard");
  await run({ method: "tabs.activate", tabId: id });
  await loaded();
  while (waiting.get(current()).paused) await sleep();
  await leave();
  expire();
  check(await discard(), "sign-in page after a look");
}

const browser = process.env.MAVERICK_E2E_CHROME;
if (!browser) throw new Error("Set MAVERICK_E2E_CHROME to the browser executable.");
const folder = mkdtempSync(join(tmpdir(), "needs-you-"));
const result = Promise.withResolvers();
const server = createServer((req, res) => {
  if (req.method === "POST") {
    let body = "";
    req.on("data", chunk => { body += chunk; });
    req.on("end", () => { res.end(); result.resolve(body); });
  } else {
    res.setHeader("Content-Type", "text/html");
    res.end('<form><input id="name"><textarea id="why" aria-label="Why us?"></textarea><input type="checkbox" id="check"></form>');
  }
});
server.listen(0, "127.0.0.1");
await once(server, "listening");
const url = "http://127.0.0.1:" + server.address().port + "/";
const read = file => readFileSync(new URL("../extension/" + file, import.meta.url), "utf8");
const manifest = JSON.parse(read("manifest.json"));
manifest.host_permissions = ["http://127.0.0.1/*"];
writeFileSync(join(folder, "manifest.json"), JSON.stringify(manifest));
writeFileSync(join(folder, "background.js"), read("background.js").replace("function connect() {", "function connect() { return;") +
  `\nsetTimeout(() => (${exercise})("${url}").then(() => "passed", e => e.message + "\\n" + e.stack)
    .then(body => fetch("${url}", {method:"POST", body})), 500);`);
const child = spawn(browser, ["--headless=new", "--no-first-run", "--no-default-browser-check",
  "--user-data-dir=" + join(folder, "profile"), "--load-extension=" + folder, "about:blank"], {stdio:"ignore"});
const timeout = setTimeout(() => result.reject(new Error("Browser timed out")), 20000);
try {
  const message = await result.promise;
  if (message !== "passed") throw new Error(message);
  console.log("Needs You unload passed");
} finally {
  clearTimeout(timeout);
  server.close();
  if (child.kill()) await once(child, "exit");
  rmSync(folder, { recursive: true, force: true, maxRetries: 3 });
}
