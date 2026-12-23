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
  const expire = async () => {
    waiting.get(current()).since = 0;
    await script(() => { globalThis.maverickIdle = 1; });
  };
  const discard = async () => {
    try {
      await unloadIdle(current(), waiting.get(current()));
      return (await tab()).discarded;
    } catch (error) {
      const tabs = (await chrome.tabs.query({})).map(t => [t.id, t.discarded, t.url]);
      throw new Error("Discard " + id + " " + error.message + " " + JSON.stringify(tabs));
    }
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
  await run({ method: "tabs.wait", tabId: id, minutes: 15, signIn: false });
  await expire();
  check(!await discard(), "active tab");
  await chrome.tabs.update(first.id, { active: true });
  await sleep();
  check(!await discard(), "idle timer reset");
  await expire();
  await run({ method: "tabs.timeout", minutes: 0 });
  check(!await discard(), "disabled timeout");
  await run({ method: "tabs.timeout", minutes: 15 });
  check(await discard(), "background form");
  check(!await run({ method: "tabs.has", tabId: id, selector: "form" }), "confirmation check");
  check((await tab()).discarded, "confirmation check woke tab");
  await run({ method: "tabs.activate", tabId: id });
  while (!waiting.has(current())) await sleep();
  check(await script(() => document.querySelector("#name").value === "Ada" &&
    document.querySelector("#why").value === "Example" && document.querySelector("#check").checked), "restore");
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
  await script(() => document.forms[0].insertAdjacentHTML("beforeend", "<input type=file>"));
  await chrome.tabs.update(first.id, { active: true });
  await sleep();
  await expire();
  check(!await discard(), "upload");
  await script(() => {
    document.forms[0].innerHTML = '<input id="login"><input type="password" value="test">';
  });
  await run({ method: "tabs.wait", tabId: id, minutes: 15, signIn: true });
  await expire();
  check(!await discard(), "populated sign-in form");
  await script(() => { document.querySelector("input[type=password]").value = ""; });
  check(await discard(), "blank sign-in form");
  check(applicationId(current()) === id, "original ID after a second discard");
  await run({ method: "tabs.activate", tabId: id });
  while ((await tab()).discarded) await sleep();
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
  console.log("Needs You discard and restore passed");
} finally {
  clearTimeout(timeout);
  server.close();
  if (child.kill()) await once(child, "exit");
  rmSync(folder, { recursive: true, force: true, maxRetries: 3 });
}
