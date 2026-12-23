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
      id: tab.id,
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

async function run(request) {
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
    case "tabs.has": {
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
  if (port) post(port, { kind: "event", tabId: source.tabId, method, params: params ?? null });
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
