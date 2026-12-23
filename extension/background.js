// Chrome's end of the link to the Maverick app. The app's end is core/src/bridge.rs.

const HOST = "dev.maverick.bridge";
const RETRY_GAP_MS = 3000;
const TABS_DEBOUNCE_MS = 50;
const DEVTOOLS_PROTOCOL = "1.3";

let port = null;
let lastAttempt = 0;
let tabsTimer = null;
// The title of each tab as the app last got it, without the spinner.
let sentTitles = new Map();
// Applications can open concurrently. Finish setting up the group before the next tab joins it.
let grouping = Promise.resolve();
// Tabs this extension holds a debugger on. Chrome shows its debugging bar while any are held.
const debugged = new Set();

// While Maverick drives a tab, its title starts with a spinner, the way Claude Code marks a
// terminal tab it is working in. The worker turns it, because a page in a background tab runs
// its own timers too rarely for an animation.
const SPINNER = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SPINNER_GAP_MS = 120;
let spinnerFrame = 0;
let spinnerTimer = null;

// Sets the page's title to `mark` and the title without any spinner. An empty mark takes it off.
function titleScript(mark) {
  const frames = JSON.stringify(SPINNER.join(""));
  return `(() => {
    const bare = document.title.replace(new RegExp("^[" + ${frames} + "] "), "");
    const wanted = ${JSON.stringify(mark)} ? ${JSON.stringify(mark)} + " " + bare : bare;
    if (document.title !== wanted) document.title = wanted;
  })()`;
}

function withoutSpinner(title) {
  return SPINNER.some((frame) => title.startsWith(`${frame} `)) ? title.slice(2) : title;
}

function markTitle(tabId, mark) {
  return chrome.debugger
    .sendCommand({ tabId }, "Runtime.evaluate", { expression: titleScript(mark), silent: true })
    .catch(() => {});
}

function turnSpinner() {
  if (debugged.size === 0) {
    clearInterval(spinnerTimer);
    spinnerTimer = null;
    return;
  }
  spinnerFrame = (spinnerFrame + 1) % SPINNER.length;
  // A page that sets its own title, or a new page in the tab, gets the spinner back next turn.
  for (const tabId of debugged) void markTitle(tabId, SPINNER[spinnerFrame]);
}

function startSpinner() {
  spinnerTimer ??= setInterval(turnSpinner, SPINNER_GAP_MS);
}

// Takes the spinner off a tab whose debugger is about to go, so the title does not keep a
// frozen frame.
async function stopDriving(tabId) {
  if (!debugged.delete(tabId)) return false;
  await markTitle(tabId, "");
  return true;
}

// Chrome already took the debugger, so the title can be fixed only on sites the extension may read.
function clearTitleWithoutDebugger(tabId) {
  chrome.scripting
    .executeScript({
      target: { tabId },
      func: (frames) => {
        document.title = document.title.replace(new RegExp(`^[${frames}] `), "");
      },
      args: [SPINNER.join("")],
    })
    .catch(() => {});
}

// Chrome takes the debugger off a tab the moment a frame in it starts to load another
// extension's page, such as the menu a password manager shows next to a field. This runs in
// that extension's scripts of the tab, and from then on their frames cannot load such a page.
const NO_EXTENSION_FRAMES = `(() => {
  const ofAnExtension = (url) => String(url).trim().toLowerCase().startsWith("chrome-extension://");
  const src = Object.getOwnPropertyDescriptor(HTMLIFrameElement.prototype, "src");
  Object.defineProperty(HTMLIFrameElement.prototype, "src", {
    ...src,
    set(url) {
      if (!ofAnExtension(url)) src.set.call(this, url);
    },
  });
  const setAttribute = Element.prototype.setAttribute;
  Element.prototype.setAttribute = function (name, value) {
    if (this instanceof HTMLIFrameElement && String(name).toLowerCase() === "src" && ofAnExtension(value)) return;
    return setAttribute.call(this, name, value);
  };
})()`;

// Helium can reload tabs opened while its built-in blocker initializes. The
// browser exposes no ready event for it. Hold the first tab report back once
// per session so startup reloads cannot interrupt the first application.
const STARTUP_GRACE_MS = 4000;
const browserReady = (async () => {
  const key = "startupGraceComplete";
  if ((await chrome.storage.session.get(key).catch(() => ({})))[key]) return;
  await new Promise((resolve) => setTimeout(resolve, STARTUP_GRACE_MS));
  await chrome.storage.session.set({ [key]: true }).catch(() => {});
})();

async function connect() {
  if (port) return;
  await browserReady;
  if (port || Date.now() - lastAttempt < RETRY_GAP_MS) return;
  lastAttempt = Date.now();
  const opened = chrome.runtime.connectNative(HOST);
  port = opened;
  opened.onMessage.addListener((request) => void answer(opened, request));
  opened.onDisconnect.addListener(() => {
    // Reading lastError stops Chrome from logging an error each time the app is closed.
    void chrome.runtime.lastError;
    if (port === opened) port = null;
    // Nothing can drive the tabs now, so the debugging bar should not stay up.
    for (const tabId of [...debugged]) {
      void stopDriving(tabId).then(() => chrome.debugger.detach({ tabId }).catch(() => {}));
    }
  });
  // The app compares this with the version it ships and asks for a reload when they differ.
  post(opened, { kind: "hello", version: chrome.runtime.getManifest().version });
  void sendTabs();
}

function post(to, message) {
  try {
    to.postMessage(message);
  } catch {
    // The port closed after the caller picked it. The next connect sends fresh tabs.
  }
}

async function sendTabs() {
  const tabs = await chrome.tabs.query({});
  if (!port) return;
  const listed = tabs
    .filter((tab) => tab.id !== undefined && tab.id !== chrome.tabs.TAB_ID_NONE)
    .map((tab) => ({
      id: applicationId(tab.id),
      windowId: tab.windowId,
      title: withoutSpinner(tab.title ?? ""),
      url: tab.url ?? "",
      active: tab.active,
    }));
  sentTitles = new Map(listed.map((tab) => [tab.id, tab.title]));
  post(port, { kind: "tabs", tabs: listed });
}

function tabsChanged() {
  connect();
  if (!port || tabsTimer !== null) return;
  tabsTimer = setTimeout(() => {
    tabsTimer = null;
    void sendTabs();
  }, TABS_DEBOUNCE_MS);
}

// Chrome refuses every change to its tabs while the user drags one, with "Tabs cannot be edited
// right now (user may be dragging a tab)". A drag ends within moments, so the change waits for it.
// The app waits 5 seconds for an answer, so the wait here stays under that.
const DRAG_RETRY_MS = 250;
const DRAG_TRIES = 16;

async function onceNoTabIsDragged(change) {
  for (let tried = 1; ; tried += 1) {
    try {
      return await change();
    } catch (error) {
      const dragging = /cannot be edited right now|dragging a tab/i.test(error instanceof Error ? error.message : String(error));
      if (!dragging || tried >= DRAG_TRIES) throw error;
      await new Promise((resolve) => setTimeout(resolve, DRAG_RETRY_MS));
    }
  }
}

async function groupApplicationTab({ id: tabIds, windowId }) {
  // Session storage survives the extension going idle without reusing IDs after Chrome restarts.
  const key = `applicationGroup:${windowId}`;
  const { [key]: groupId } = await chrome.storage.session.get(key);
  if (groupId !== undefined) {
    const groups = await chrome.tabGroups.query({ windowId });
    if (groups.some((group) => group.id === groupId)) {
      await chrome.tabs.group({ tabIds, groupId });
      return;
    }
  }
  const created = await chrome.tabs.group({ tabIds, createProperties: { windowId } });
  await chrome.storage.session.set({ [key]: created });
  await chrome.tabGroups.update(created, { title: "Maverick", color: "blue" });
}

// Runs in the extension's isolated world, only on an application Maverick filled.
// Never listen on sign-in pages, forward untrusted events, or copy file inputs.
function applicationEdits(edits, expected) {
  if (location.href !== expected) return false;
  globalThis.maverickEdits?.abort();
  const controller = new AbortController();
  globalThis.maverickEdits = controller;
  const formPath = location.origin + location.pathname;
  const identify = el => {
    if (location.href !== expected || !el.matches("input, textarea, select") || el.disabled ||
        el.multiple || !el.id && !el.name || el.form?.querySelector('input[type=password]')) return;
    if (!["text", "textarea", "email", "tel", "url", "number", "date", "checkbox", "radio", "select-one"].includes(el.type)) return;
    const labelled = el.getAttribute("aria-labelledby")?.split(/\s+/)
      .map(id => document.getElementById(id)?.innerText).filter(Boolean).join(" ");
    const question = (el.labels?.[0]?.innerText || el.getAttribute("aria-label") || labelled ||
      el.getAttribute("placeholder") || el.title || "").trim();
    const identity = [el.id, el.name, question, el.autocomplete].join(" ");
    const sensitive = /password|passcode|one.?time|token|secret|captcha|cc-|verification.?code|security.?code|auth.?code|confirmation.?code|otp|2fa|mfa|cvv|\bpin\b/i;
    if (!question || sensitive.test(identity)) return;
    const toggle = el.type === "checkbox" || el.type === "radio";
    const choices = el.type === "select-one" ? Array.from(el.options, o => [o.value, o.text]) : null;
    const field = JSON.stringify([formPath, el.type, el.id, el.name, toggle ? el.value : "", choices]);
    return { field, question, prop: toggle ? "checked" : "value" };
  };
  const controls = new Map();
  const original = new WeakMap();
  for (const el of document.querySelectorAll("input, textarea, select")) {
    const identity = identify(el);
    if (!identity) continue;
    const { field, prop } = identity;
    controls.set(field, controls.has(field) ? null : el);
    original.set(el, el[prop]);
  }
  let complete = true;
  for (const { field, question, value } of edits) {
    const el = controls.get(field);
    const identity = el && identify(el);
    if (!identity || identity.question !== question || typeof el[identity.prop] !== typeof value ||
        !el.isConnected || (el.type === "select-one" && !Array.from(el.options).some(o => o.value === value))) {
      complete = false;
      continue;
    }
    const { prop } = identity;
    if (el[prop] === value) continue;
    Object.getOwnPropertyDescriptor(Object.getPrototypeOf(el), prop).set.call(el, value);
    el.dispatchEvent(new Event("input", { bubbles: true }));
    el.dispatchEvent(new Event("change", { bubbles: true }));
    if (el[prop] !== value) complete = false;
  }
  const changed = event => {
    const el = event.target;
    if (!event.isTrusted || !(el instanceof Element)) return;
    const identity = identify(el);
    if (!identity || controls.get(identity.field) !== el) return;
    // Only the newly checked radio emits input. Save the others as unchecked too.
    const group = el.type === "radio" && el.name
      ? Array.from(document.getElementsByName(el.name)).filter(item => item.type === "radio" && item.form === el.form)
      : [el];
    for (const item of group) {
      const match = identify(item);
      if (!match || controls.get(match.field) !== item) continue;
      const { field, question, prop } = match;
      const edit = { field, question, value: item[prop], edited: Boolean(original.get(item)) };
      chrome.runtime.sendMessage({ kind: "applicationEdit", edit }).catch(() => {});
    }
  };
  for (const event of ["input", "change"]) {
    document.addEventListener(event, changed, { signal: controller.signal, capture: true });
  }
  return complete;
}

const tracked = new Map();
async function trackAnswers(tabId, draftId, edits) {
  const tab = await chrome.tabs.get(tabId);
  if (tab.discarded || tab.pendingUrl) return false;
  const [frame] = await chrome.scripting.executeScript({
    target: { tabId }, func: applicationEdits, args: [edits, tab.url],
  });
  tracked.set(tabId, { draftId, documentId: frame.documentId });
  return frame.result === true;
}

chrome.runtime.onMessage.addListener((message, sender) => {
  if (message.kind !== "applicationEdit" || !port || sender.frameId !== 0) return;
  const binding = tracked.get(sender.tab?.id);
  if (!binding || debugged.has(sender.tab.id) || binding.documentId !== sender.documentId) return;
  post(port, { kind: "edit", draftId: binding.draftId, edit: message.edit });
});

// Only the app can nominate a waiting tab. The native port keeps this map alive.
// Store answers separately in extension-only session memory across worker restarts.
// Helium replaces the tab on discard. Keep the ID the app uses for its
// submission watch, activation and debugger events until the tab closes.
const replacements = new Map();
function applicationId(tabId) {
  for (const [original, current] of replacements) {
    if (current === tabId) return original;
  }
  return tabId;
}
const waiting = new Map();
let configuredMinutes;
const draftKey = (id) => "needs-you:" + id;
const busy = new Set();

async function waitForInput({ tabId, minutes, signIn }) {
  const tab = await chrome.tabs.get(tabId);
  if (tab.discarded || tab.pendingUrl || debugged.has(tabId)) return;
  const [frame] = await chrome.scripting.executeScript({
    target: { tabId },
    func: () => {
      // An active tab always stays loaded. Start a fresh interval when the user leaves.
      if (!globalThis.maverickIdle) {
        const reset = () => { globalThis.maverickIdle = Date.now(); };
        for (const event of ["visibilitychange", "input", "keydown", "pointerdown"]) {
          document.addEventListener(event, reset, true);
        }
      }
      globalThis.maverickIdle = Date.now();
      return location.href;
    },
  });
  if (frame.result !== tab.url) return;
  waiting.set(tabId, { url: tab.url, documentId: frame.documentId, minutes, signIn, since: Date.now() });
}

// Runs in the isolated world. Only replay stable native fields in a single form.
// Never capture credentials, upload contents, hidden tokens or custom widget state.
async function applicationFields(signIn, minutes, draft, url) {
  if (draft && location.href !== url) return false;
  const inspect = () => {
    const widgets = 'iframe, [contenteditable], [role="combobox"], [role="listbox"], [role="checkbox"], [role="radio"], [role="switch"]';
    if (document.querySelector(widgets)) return null;
    if (document.forms.length !== 1) return null;
    const fields = new Map();
    for (const el of document.querySelectorAll("input, textarea, select")) {
      if (["submit", "button", "reset", "image", "hidden"].includes(el.type)) continue;
      if (signIn) {
        if (el.value || el.checked) return null;
        continue;
      }
      if (/password|passcode|one.?time|otp|captcha|secret|token|verification.?code|security.?code|auth.?code|confirmation.?code|\bpin\b/i
          .test([el.id, el.name, el.labels?.[0]?.innerText, el.getAttribute("aria-label"), el.placeholder].join(" "))) return null;
      if (el.form !== document.forms[0] || el.disabled || el.multiple || el.type === "file" ||
          el.type === "password" || /password|one-time-code|cc-/.test(el.autocomplete)) return null;
      if (!el.id && !el.name) return null;
      const toggle = ["checkbox", "radio"].includes(el.type);
      const key = JSON.stringify([el.type, el.id, el.name, toggle ? el.value : "", el.labels?.[0]?.innerText]);
      if (fields.has(key)) return null;
      fields.set(key, { el, prop: toggle ? "checked" : "value" });
    }
    return fields;
  };
  if (!draft) {
    if (!globalThis.maverickIdle || Date.now() - globalThis.maverickIdle < minutes * 60000) return null;
    const fields = inspect();
    if (!fields || (!signIn && !fields.size)) return null;
    return Array.from(fields, ([key, { el, prop }]) => [key, el[prop]]);
  }
  // A client-rendered form may appear well after the load event.
  let touched = false;
  const stop = () => { touched = true; };
  document.addEventListener("beforeinput", stop, true);
  document.addEventListener("pointerdown", stop, true);
  try {
    for (let i = 0; i < 40 && !touched; i++) {
      const fields = inspect();
      if (fields?.size === draft.length && draft.every(([key]) => fields.has(key))) {
        for (const [key, value] of draft) {
          const { el, prop } = fields.get(key);
          if (el[prop] === value) continue;
          if (!el.isConnected || (prop === "value" && el.value && el.value !== el.defaultValue && el.tagName !== "SELECT")) return false;
          Object.getOwnPropertyDescriptor(Object.getPrototypeOf(el), prop).set.call(el, value);
          el.dispatchEvent(new Event("input", { bubbles: true }));
          el.dispatchEvent(new Event("change", { bubbles: true }));
        }
        await new Promise(resolve => setTimeout(resolve, 250));
        const restored = inspect();
        return draft.every(([key, value]) => {
          const field = restored?.get(key);
          return field && field.el[field.prop] === value;
        });
      }
      await new Promise(resolve => setTimeout(resolve, 250));
    }
    return false;
  } finally {
    document.removeEventListener("beforeinput", stop, true);
    document.removeEventListener("pointerdown", stop, true);
  }
}

async function unloadIdle(tabId, entry) {
  if (!entry.minutes || busy.has(tabId) || debugged.has(tabId) ||
      Date.now() - entry.since < entry.minutes * 60000) return;
  busy.add(tabId);
  const key = draftKey(tabId);
  try {
    const safe = async () => {
      const tab = await chrome.tabs.get(tabId);
      return waiting.get(tabId) === entry && !debugged.has(tabId) && !tab.active && !tab.discarded &&
        !tab.pendingUrl && tab.status === "complete" && tab.url === entry.url;
    };
    if (!await safe()) return;
    const [frame] = await chrome.scripting.executeScript({
      target: { tabId, documentIds: [entry.documentId] },
      func: applicationFields,
      args: [entry.signIn, entry.minutes, null],
    });
    if (!frame.result || !await safe()) return;
    const draft = { url: entry.url, minutes: entry.minutes, fields: frame.result, draftId: tracked.get(tabId)?.draftId };
    await chrome.storage.session.set({ [key]: draft });
    let discarded = false;
    try {
      if (await safe()) {
        const original = applicationId(tabId);
        const unloaded = await chrome.tabs.discard(tabId);
        discarded = unloaded?.discarded;
        if (discarded && unloaded.id !== tabId) {
          replacements.set(original, unloaded.id);
          // Keep the draft under the original ID until the replacement is known.
          await chrome.storage.session.set({ [draftKey(unloaded.id)]: draft });
          await chrome.storage.session.remove(key);
          tabsChanged();
        }
      }
    } finally {
      if (discarded) waiting.delete(tabId);
      else await chrome.storage.session.remove(key);
    }
  } finally {
    busy.delete(tabId);
  }
}

async function restoreDraft(tabId, tab) {
  const key = draftKey(tabId);
  const draft = (await chrome.storage.session.get(key))[key];
  if (!draft || busy.has(tabId) || tab.discarded) return;
  if (draft.url !== tab.url || !draft.fields.length) {
    await chrome.storage.session.remove(key);
    return;
  }
  busy.add(tabId);
  try {
    const [frame] = await chrome.scripting.executeScript({
      target: { tabId },
      func: applicationFields,
      args: [false, 0, draft.fields, draft.url],
    });
    if (frame.result) {
      await chrome.storage.session.remove(key);
      if (draft.draftId) await trackAnswers(tabId, draft.draftId, []);
      await waitForInput({ tabId, minutes: configuredMinutes ?? draft.minutes, signIn: false });
    } else {
      await chrome.scripting.executeScript({
        target: { tabId },
        func: () => alert("Maverick could not restore every answer. Review this application before submitting."),
      });
    }
  } finally {
    busy.delete(tabId);
  }
}

chrome.tabs.onRemoved.addListener(id => {
  tracked.delete(id);
  waiting.delete(id);
  if (!busy.has(id)) {
    replacements.delete(applicationId(id));
    void chrome.storage.session.remove(draftKey(id));
  }
});
chrome.tabs.onUpdated.addListener((id, change, tab) => {
  if (change.url || change.status === "loading") {
    waiting.delete(id);
    tracked.delete(id);
  }
  if (change.status === "complete") void restoreDraft(id, tab).catch(() => {});
});
chrome.alarms.onAlarm.addListener(alarm => {
  if (alarm.name !== "connect") return;
  for (const [id, entry] of waiting) void unloadIdle(id, entry).catch(() => {});
});

async function run(request) {
  if (replacements.has(request.tabId)) request = { ...request, tabId: replacements.get(request.tabId) };
  switch (request.method) {
    case "ping":
      return null;
    case "tabs.activate": {
      const tab = await onceNoTabIsDragged(() => chrome.tabs.update(request.tabId, { active: true }));
      // The user may have moved the tab to another window since the app saw it.
      await chrome.windows.update(tab.windowId, { focused: true });
      return null;
    }
    case "tabs.create":
    case "tabs.createApplication": {
      const tab = await onceNoTabIsDragged(() => chrome.tabs.create({ url: request.url, active: request.active }));
      if (request.method === "tabs.createApplication") {
        // The form can still be filled if Chrome cannot group the tab, e.g. during a tab drag.
        grouping = grouping.then(() => groupApplicationTab(tab)).catch((error) => {
          console.warn("Could not group Maverick application tab", error);
        });
        await grouping;
      }
      if (request.active) await chrome.windows.update(tab.windowId, { focused: true });
      return { id: tab.id, windowId: tab.windowId };
    }
    case "tabs.forget":
      tracked.delete(request.tabId);
      waiting.delete(request.tabId);
      await chrome.storage.session.remove(draftKey(request.tabId));
      return null;
    case "tabs.track":
      return trackAnswers(request.tabId, request.draftId, request.edits);
    case "tabs.wait":
      await waitForInput(request);
      return null;
    case "tabs.timeout":
      configuredMinutes = request.minutes;
      for (const [id, entry] of waiting) waiting.set(id, { ...entry, minutes: request.minutes });
      return null;
    case "tabs.has": {
      const tab = await chrome.tabs.get(request.tabId);
      if (tab.discarded || tab.status === "loading" || busy.has(request.tabId)) return false;
      // Looks at a page without the debugger, so no debugging bar shows while the app only watches.
      const [frame] = await chrome.scripting.executeScript({
        target: { tabId: request.tabId },
        func: (selector) => document.querySelector(selector) !== null,
        args: [request.selector],
      });
      return frame.result === true;
    }
    case "reload":
      // Loads the extension again from the folder the app wrote. The answer goes out first.
      setTimeout(() => chrome.runtime.reload(), 100);
      return null;
    case "debugger.attach":
      if (busy.has(request.tabId) ||
          (await chrome.storage.session.get(draftKey(request.tabId)))[draftKey(request.tabId)]) {
        throw new Error("Open the application and review the restored answers before continuing.");
      }
      waiting.delete(request.tabId);
      if (!debugged.has(request.tabId)) {
        await chrome.debugger.attach({ tabId: request.tabId }, DEVTOOLS_PROTOCOL);
        debugged.add(request.tabId);
        // Chrome now reports each place scripts run in this tab. See keepFramesOut.
        await chrome.debugger.sendCommand({ tabId: request.tabId }, "Runtime.enable");
        startSpinner();
      }
      return null;
    case "debugger.detach":
      // Chrome sends no detach event for a detach the extension asked for.
      if (await stopDriving(request.tabId)) await chrome.debugger.detach({ tabId: request.tabId });
      return null;
    case "debugger.send":
      return (await chrome.debugger.sendCommand({ tabId: request.tabId }, request.command, request.params)) ?? null;
    default:
      throw new Error(`Unknown method: ${request.method}`);
  }
}

async function answer(to, request) {
  try {
    post(to, { kind: "result", id: request.id, value: await run(request) });
  } catch (error) {
    post(to, { kind: "error", id: request.id, message: error instanceof Error ? error.message : String(error) });
  }
}

for (const event of [
  chrome.tabs.onCreated,
  chrome.tabs.onRemoved,
  chrome.tabs.onActivated,
  chrome.tabs.onMoved,
  chrome.tabs.onAttached,
  chrome.tabs.onDetached,
  chrome.tabs.onReplaced,
]) {
  event.addListener(tabsChanged);
}
// The spinner changes the title of a driven tab many times a second. The app sees titles
// without it, so those changes are no news to it.
chrome.tabs.onUpdated.addListener((tabId, change) => {
  const keys = Object.keys(change);
  const onlyTitle = keys.length === 1 && keys[0] === "title";
  if (onlyTitle && withoutSpinner(change.title) === sentTitles.get(tabId)) return;
  tabsChanged();
});

// Another extension's scripts run in a place of their own in the page. The app cannot answer
// in time, because the scripts start the moment that place exists.
function keepFramesOut(source, context) {
  const mine = `chrome-extension://${chrome.runtime.id}`;
  if (!context.origin.startsWith("chrome-extension://") || context.origin === mine) return;
  chrome.debugger
    .sendCommand(source, "Runtime.evaluate", { contextId: context.id, expression: NO_EXTENSION_FRAMES })
    .catch(() => {});
}

chrome.debugger.onEvent.addListener((source, method, params) => {
  if (!debugged.has(source.tabId)) return;
  if (method === "Runtime.executionContextCreated") keepFramesOut(source, params.context);
  // The app reads no event of this kind, and a page that logs a lot would flood it.
  if (method.startsWith("Runtime.")) return;
  if (port) post(port, { kind: "event", tabId: applicationId(source.tabId), method, params: params ?? null });
});
// Fires when the tab closes or the user dismisses the debugging bar.
chrome.debugger.onDetach.addListener((source) => {
  if (debugged.delete(source.tabId)) clearTitleWithoutDebugger(source.tabId);
});

// An open port keeps this service worker alive. While the app is closed the
// worker sleeps, and this alarm wakes it to try again.
chrome.alarms.create("connect", { periodInMinutes: 0.5 });
chrome.alarms.onAlarm.addListener(connect);
chrome.runtime.onStartup.addListener(connect);
chrome.runtime.onInstalled.addListener(connect);
connect();
