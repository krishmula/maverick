//! Acts on one browser tab through the Chrome DevTools Protocol.
//!
//! The extension reaches the protocol with `chrome.debugger`, so this works in the
//! browser the user already has open. Text and clicks sent this way are real input:
//! the page sees trusted events, the same as from a keyboard and a mouse.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::broadcast::Receiver;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio::time::Instant;

use crate::bridge::{Bridge, BridgeError, Command, ConnectionId, DebuggerEvent, Tab};

const LOAD_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_GAP: Duration = Duration::from_millis(100);
/// How often a click looks again at an element that something covers, and the pause between looks
/// and between presses that missed.
const COVER_RETRIES: usize = 8;
const PRESS_TRIES: usize = 5;
const COVER_GAP: Duration = Duration::from_millis(250);
/// Part of Chrome's refusal to attach a debugger to a tab that holds another extension's page.
const OTHER_EXTENSION: &str = "chrome-extension:// URL of different extension";

/// Finds one element in a page.
#[derive(Clone, Debug, PartialEq)]
pub struct Locator {
    name: String,
    script: String,
}

impl Locator {
    /// The first element that matches a CSS selector.
    pub fn css(selector: &str) -> Self {
        Self {
            name: selector.to_owned(),
            script: format!("document.querySelector({})", quoted(selector)),
        }
    }

    /// `script` is a JavaScript expression that gives the element, or null when there is none.
    /// `name` is what errors call the element.
    pub fn script(name: impl Into<String>, script: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            script: script.into(),
        }
    }

    /// The JavaScript expression that gives the element.
    pub fn as_script(&self) -> &str {
        &self.script
    }
}

/// A key that has no text of its own.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Key {
    Enter,
    Tab,
    Escape,
    ArrowDown,
    ArrowUp,
}

impl Key {
    fn name(self) -> &'static str {
        match self {
            Self::Enter => "Enter",
            Self::Tab => "Tab",
            Self::Escape => "Escape",
            Self::ArrowDown => "ArrowDown",
            Self::ArrowUp => "ArrowUp",
        }
    }

    fn code(self) -> u32 {
        match self {
            Self::Enter => 13,
            Self::Tab => 9,
            Self::Escape => 27,
            Self::ArrowDown => 40,
            Self::ArrowUp => 38,
        }
    }
}

pub struct Page {
    pub draft: Option<crate::application_answers::Draft>,
    bridge: Arc<Bridge>,
    connection: ConnectionId,
    tab_id: i32,
    /// The tab's debugger events that no one has looked at yet. See `another_extension_drew`.
    unread: Mutex<Receiver<DebuggerEvent>>,
}

#[derive(Debug, PartialEq)]
pub enum PageError {
    Bridge(BridgeError),
    /// A script this module ran in the page threw.
    Script(String),
    NoElement {
        element: String,
    },
    /// Another element lies over the middle of this one, so a click would not reach it.
    Covered {
        element: String,
    },
    CannotFocus {
        element: String,
    },
    NotLoaded(String),
    /// A file to upload is not on the disk, as a resume that was moved or renamed.
    MissingFile(PathBuf),
    /// Another extension shows its own page in a frame of this tab, as a password manager does
    /// with the menu it opens on a form field. Chrome lets no debugger on such a tab, and takes
    /// a held debugger away the moment such a frame starts to load.
    OtherExtension,
}

impl PageError {
    /// True when the tab takes no more commands, so nothing later in the same work can succeed.
    pub fn ends_the_work(&self) -> bool {
        matches!(self, Self::Bridge(_) | Self::OtherExtension)
    }
}

impl fmt::Display for PageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bridge(error) => write!(f, "{error}"),
            Self::Script(problem) => write!(f, "a script failed in the page: {problem}"),
            Self::NoElement { element } => write!(f, "the page has no element {element:?}"),
            Self::Covered { element } => write!(f, "another element covers {element:?}"),
            Self::CannotFocus { element } => write!(f, "{element:?} cannot take the keyboard focus"),
            Self::NotLoaded(problem) => write!(f, "the page did not load: {problem}"),
            Self::MissingFile(file) => write!(
                f,
                "the file {} is not there any more, so it was not uploaded. Pick the file again in Settings.",
                file.display()
            ),
            Self::OtherExtension => f.write_str(
                "Chrome took Maverick off this tab, because another extension opened its own menu or panel \
                 inside the page. Maverick keeps most of these out, and this one got through. Turn that \
                 extension off for this site, reload the page, then try again.",
            ),
        }
    }
}

impl std::error::Error for PageError {}

impl From<BridgeError> for PageError {
    fn from(error: BridgeError) -> Self {
        Self::Bridge(error)
    }
}

impl Page {
    /// Chrome shows its debugging bar from here until `detach`.
    pub async fn attach(bridge: Arc<Bridge>, tab: &Tab) -> Result<Self, PageError> {
        let page = Self {
            draft: None,
            unread: Mutex::new(bridge.events()),
            bridge,
            connection: tab.connection,
            tab_id: tab.tab.id,
        };
        page.attach_debugger().await?;
        Ok(page)
    }

    pub(crate) fn tab_ids(&self) -> Vec<i32> {
        match self.bridge.state() {
            crate::bridge::BrowserState::Connected { tabs } => tabs
                .into_iter()
                .filter(|tab| tab.connection == self.connection)
                .map(|tab| tab.tab.id)
                .collect(),
            _ => Vec::new(),
        }
    }

    // Chrome can omit openerTabId for a sign-in window. The debugger still identifies its opener.
    pub(crate) async fn new_popup(&self, before: &mut Vec<i32>, accept: impl Fn(&str) -> bool) -> Option<Page> {
        let crate::bridge::BrowserState::Connected { tabs } = self.bridge.state() else {
            return None;
        };
        let mut candidates = tabs.into_iter().filter(|tab| {
            tab.connection == self.connection
                && !before.contains(&tab.tab.id)
                && tab.tab.id != self.tab_id
                && accept(&tab.tab.url)
        });
        let tab = candidates.next()?;
        if candidates.next().is_some() {
            return None;
        }
        let info = self.send("Target.getTargetInfo", json!({})).await.ok()?;
        let parent = info["targetInfo"]["targetId"].as_str()?;
        let popup = Page::attach(self.bridge.clone(), &tab).await.ok()?;
        if popup
            .send("Target.getTargetInfo", json!({}))
            .await
            .is_ok_and(|info| info["targetInfo"]["openerId"] == parent)
        {
            return Some(popup);
        }
        before.push(tab.tab.id);
        let _ = popup.detach().await;
        None
    }

    async fn attach_debugger(&self) -> Result<(), PageError> {
        self.request(&Command::AttachDebugger { tab_id: self.tab_id }).await?;
        self.request(&self.debug("Page.enable", json!({}))).await?;
        // Lets the page take input while its tab is in the background.
        let focused = self.debug("Emulation.setFocusEmulationEnabled", json!({ "enabled": true }));
        self.request(&focused).await?;
        Ok(())
    }

    fn debug(&self, command: &str, params: Value) -> Command {
        Command::Debug {
            tab_id: self.tab_id,
            command: command.to_owned(),
            params,
        }
    }

    pub async fn detach(self) -> Result<(), PageError> {
        self.request(&Command::DetachDebugger { tab_id: self.tab_id }).await?;
        Ok(())
    }

    /// Sends one protocol command, such as `Runtime.evaluate`, and returns its result.
    ///
    /// Chrome can drop the debugger in the middle of work, for example when the user closes
    /// the debugging bar. In that case this attaches again and sends the command once more.
    /// When another extension's frame is why Chrome dropped it, this fails with
    /// `PageError::OtherExtension` instead: the frame would cost the debugger again.
    pub async fn send(&self, command: &str, params: Value) -> Result<Value, PageError> {
        let debug = self.debug(command, params);
        let mut reply = self.request(&debug).await;
        if self.lost_debugger(&reply)? {
            // The detach clears the extension's record of the tab. It fails when Chrome
            // already detached, which is the usual case here.
            let _ = self.request(&Command::DetachDebugger { tab_id: self.tab_id }).await;
            self.attach_debugger().await?;
            reply = self.request(&debug).await;
            self.lost_debugger(&reply)?;
        }
        reply
    }

    /// True when a reply says the debugger is no longer on the tab.
    /// Fails when another extension's frame is the reason.
    fn lost_debugger(&self, reply: &Result<Value, PageError>) -> Result<bool, PageError> {
        let lost = matches!(reply, Err(PageError::Bridge(BridgeError::Browser(message)))
            if message.contains("Detached while handling command") || message.contains("Debugger is not attached"));
        if lost && self.another_extension_drew() {
            return Err(PageError::OtherExtension);
        }
        Ok(lost)
    }

    /// True when a frame of this tab started to load an extension's page since the last look.
    /// Maverick's own extension has no pages, so such a frame belongs to another extension.
    fn another_extension_drew(&self) -> bool {
        let mut unread = self.unread.lock().expect("no code panics while holding this lock");
        let mut drew = false;
        loop {
            match unread.try_recv() {
                Ok(event) => {
                    let ours = event.connection == self.connection && event.tab_id == self.tab_id;
                    let loads = matches!(
                        event.method.as_str(),
                        "Page.frameRequestedNavigation" | "Page.frameStartedNavigating"
                    );
                    let extension_page = event.params["url"]
                        .as_str()
                        .is_some_and(|url| url.starts_with("chrome-extension://"));
                    drew |= ours && loads && extension_page;
                }
                // Only the oldest events are lost, and the frame that cost the debugger is among the newest.
                Err(TryRecvError::Lagged(_)) => {}
                Err(TryRecvError::Empty | TryRecvError::Closed) => return drew,
            }
        }
    }

    /// Opens `url` in this tab and waits for the page's load event.
    pub async fn navigate(&self, url: &str) -> Result<(), PageError> {
        let mut events = self.bridge.events();
        let started = self.send("Page.navigate", json!({ "url": url })).await?;
        if let Some(problem) = started.get("errorText").and_then(Value::as_str) {
            return Err(PageError::NotLoaded(problem.to_owned()));
        }
        let loaded = async {
            loop {
                match events.recv().await {
                    Ok(event) => {
                        let ours = event.connection == self.connection && event.tab_id == self.tab_id;
                        if ours && event.method == "Page.loadEventFired" {
                            return true;
                        }
                    }
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return false,
                }
            }
        };
        match tokio::time::timeout(LOAD_TIMEOUT, loaded).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(PageError::Bridge(BridgeError::Disconnected)),
            Err(_) => Err(PageError::NotLoaded(format!("{url} sent no load event in time"))),
        }
    }

    /// The URLs of every frame in this tab, top frame first, including cross-origin iframes.
    pub async fn frame_urls(&self) -> Result<Vec<String>, PageError> {
        let tree = self.send("Page.getFrameTree", json!({})).await?;
        Ok(collect_frame_urls(&tree["frameTree"]))
    }

    /// Runs a JavaScript expression in the page and returns its value. A promise is awaited.
    pub async fn evaluate(&self, expression: &str) -> Result<Value, PageError> {
        let mut reply = self
            .send(
                "Runtime.evaluate",
                json!({ "expression": expression, "returnByValue": true, "awaitPromise": true }),
            )
            .await?;
        if let Some(thrown) = reply.get("exceptionDetails") {
            let problem = thrown["exception"]["description"]
                .as_str()
                .or(thrown["text"].as_str())
                .unwrap_or("no description");
            return Err(PageError::Script(problem.to_owned()));
        }
        Ok(reply["result"]["value"].take())
    }

    /// Replaces the content of a text field or an editable element with `text`.
    pub async fn fill(&self, element: &Locator, text: &str) -> Result<(), PageError> {
        let focused = self
            .evaluate(&format!(
                r#"(() => {{
                    const element = {};
                    if (!element) return "missing";
                    element.scrollIntoView({{ block: "center", behavior: "instant" }});
                    // Typed text goes to the focused frame, so each frame around the element takes the focus first.
                    const frames = [];
                    for (let view = element.ownerDocument.defaultView; view.frameElement; view = view.parent) frames.unshift(view.frameElement);
                    frames.forEach((frame) => frame.focus());
                    element.focus();
                    if (typeof element.select === "function") element.select();
                    else getSelection().selectAllChildren(element);
                    // Inside a shadow root, the document's active element is the root's host.
                    return element.getRootNode().activeElement === element ? "focused" : "unfocused";
                }})()"#,
                element.script
            ))
            .await?;
        match focused.as_str() {
            Some("focused") => {}
            Some("missing") => return Err(no_element(element)),
            _ => {
                return Err(PageError::CannotFocus {
                    element: element.name.clone(),
                });
            }
        }
        self.send("Input.insertText", json!({ "text": text })).await?;
        Ok(())
    }

    /// Clicks the middle of an element with the mouse.
    pub async fn click(&self, element: &Locator) -> Result<(), PageError> {
        self.click_if(element, || true).await.map(|_| ())
    }

    /// A covered button may take time to become clickable. Check approval immediately before
    /// mouse-down and return false if the user withdrew it while we waited.
    ///
    /// A page can move between the look and the press: a list that opened late once put another
    /// question's option under the mouse. The page never hears a press that lands elsewhere, and
    /// the click is tried again.
    pub(crate) async fn click_if(&self, element: &Locator, approved: impl Fn() -> bool) -> Result<bool, PageError> {
        let find = format!(
            r#"(() => {{
                    const element = {};
                    if (!element) return "missing";
                    const root = element.getRootNode();
                    const probe = () => {{
                        const box = element.getBoundingClientRect();
                        if (box.width <= 0 || box.height <= 0) return null;
                        const pts = [[0.5, 0.5], [0.25, 0.5], [0.75, 0.5], [0.5, 0.25], [0.5, 0.75]];
                        for (const [fx, fy] of pts) {{
                            const x = box.left + box.width * fx;
                            const y = box.top + box.height * fy;
                            if (x < 0 || y < 0 || x >= window.innerWidth || y >= window.innerHeight) continue;
                            const top = root.elementFromPoint(x, y);
                            if (top && element.contains(top)) return {{ x, y }};
                        }}
                        return null;
                    }};
                    let hit = null;
                    for (const block of ["center", "start", "end"]) {{
                        element.scrollIntoView({{ block, behavior: "instant" }});
                        hit = probe();
                        if (hit) break;
                    }}
                    if (!hit) return "covered";
                    const view = element.ownerDocument.defaultView;
                    window.__maverickPress?.stop();
                    const press = window.__maverickPress = {{ missed: false }};
                    const kinds = ["pointerdown", "mousedown", "pointerup", "mouseup", "click"];
                    const guard = (event) => {{
                        if (!event.isTrusted) return;
                        if (!press.missed) {{
                            // The user may click elsewhere at the same moment.
                            if (Math.abs(event.clientX - hit.x) > 1 || Math.abs(event.clientY - hit.y) > 1) return;
                            const path = event.composedPath();
                            // The page may have drawn the element anew.
                            if (path.includes(element) || path.includes({})) {{
                                press.stop();
                                return;
                            }}
                            press.missed = true;
                        }}
                        event.stopImmediatePropagation();
                        if (event.type !== "pointerdown") event.preventDefault();
                    }};
                    press.stop = () => kinds.forEach((kind) => view.removeEventListener(kind, guard, true));
                    kinds.forEach((kind) => view.addEventListener(kind, guard, true));
                    // Mouse events go to the tab's own page, so a point inside a frame moves by the frame's place.
                    let left = 0, above = 0;
                    for (let view = element.ownerDocument.defaultView; view.frameElement; view = view.parent) {{
                        const frame = view.frameElement.getBoundingClientRect();
                        left += frame.left + view.frameElement.clientLeft;
                        above += frame.top + view.frameElement.clientTop;
                    }}
                    return {{ x: hit.x + left, y: hit.y + above }};
                }})()"#,
            element.script, element.script
        );
        let dismiss_overlay = format!(
            r#"(() => {{
                    const element = {};
                    if (!element) return false;
                    element.scrollIntoView({{ block: "center", behavior: "instant" }});
                    const box = element.getBoundingClientRect();
                    const top = element.getRootNode().elementFromPoint(box.left + box.width / 2, box.top + box.height / 2);
                    if (!top || element.contains(top)) return false;
                    if (top.closest('[role="listbox"], [role="menu"]')) {{
                        if (document.activeElement && !document.activeElement.contains(element)) {{
                            document.activeElement.blur?.();
                        }}
                        document.dispatchEvent(new KeyboardEvent("keydown", {{ key: "Escape", bubbles: true }}));
                        return true;
                    }}
                    const cookieHost = top.closest(
                        '#onetrust-banner-sdk, #onetrust-consent-sdk, [id*="cookie" i], [class*="cookie" i], [aria-label*="cookie" i], [role="dialog"]'
                    );
                    if (cookieHost && !cookieHost.closest("form") && !cookieHost.contains(element)) {{
                        const text = (cookieHost.innerText ?? "").slice(0, 600);
                        if (/cookie/i.test(text)) {{
                            const btn = [...cookieHost.querySelectorAll('button, [role="button"]')].find((b) => {{
                                const label = ((b.innerText ?? "") + " " + (b.getAttribute("aria-label") ?? "")).trim();
                                return /^(close|dismiss|reject( all)?|accept( all)?|got it|ok|save|×|x)$/i.test(label)
                                    || /close|dismiss|reject all|accept all/i.test(label);
                            }});
                            if (btn) {{
                                btn.click();
                                return true;
                            }}
                        }}
                    }}
                    return false;
                }})()"#,
            element.script
        );
        for _ in 0..PRESS_TRIES {
            // A page that draws itself anew can lay something over an element for a moment. On a
            // live Workday form a list button was covered right after the field before it was typed.
            let mut target = self.evaluate(&find).await?;
            let mut tried_dismiss = false;
            for _ in 0..COVER_RETRIES {
                if target != "covered" {
                    break;
                }
                if !tried_dismiss {
                    tried_dismiss = true;
                    let _ = self.evaluate(&dismiss_overlay).await;
                }
                tokio::time::sleep(COVER_GAP).await;
                target = self.evaluate(&find).await?;
            }
            let (Some(x), Some(y)) = (target["x"].as_f64(), target["y"].as_f64()) else {
                return Err(match target.as_str() {
                    Some("missing") => no_element(element),
                    _ => PageError::Covered {
                        element: element.name.clone(),
                    },
                });
            };
            self.send(
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseMoved", "x": x, "y": y, "button": "none", "buttons": 0, "clickCount": 1
                }),
            )
            .await?;
            if !approved() {
                let _ = self.evaluate("window.__maverickPress?.stop()").await;
                return Ok(false);
            }
            let mouse = |kind: &str, buttons: u8| {
                json!({
                    "type": kind, "x": x, "y": y, "button": "left", "buttons": buttons, "clickCount": 1
                })
            };
            self.send("Input.dispatchMouseEvent", mouse("mousePressed", 1)).await?;
            // Asked before the release, which may leave the page.
            let landed_elsewhere = self
                .evaluate("window.__maverickPress?.missed === true")
                .await
                .is_ok_and(|elsewhere| elsewhere == true);
            self.send("Input.dispatchMouseEvent", mouse("mouseReleased", 0)).await?;
            if !landed_elsewhere {
                return Ok(true);
            }
            let _ = self.evaluate("window.__maverickPress?.stop()").await;
            // A dialog that is still opening moves the element for a few hundred milliseconds.
            tokio::time::sleep(COVER_GAP).await;
        }
        Err(PageError::Covered {
            element: element.name.clone(),
        })
    }

    /// Puts files from this computer into a file input, as if the user had picked them.
    pub async fn upload(&self, element: &Locator, files: &[&Path]) -> Result<(), PageError> {
        // Chrome takes the name of a file that is not there without a word, and the form stays empty.
        if let Some(missing) = files.iter().find(|file| !file.is_file()) {
            return Err(PageError::MissingFile(missing.to_path_buf()));
        }
        let found = self
            .send("Runtime.evaluate", json!({ "expression": element.script }))
            .await?;
        let object = found["result"]["objectId"]
            .as_str()
            .ok_or_else(|| no_element(element))?;
        self.send("DOM.setFileInputFiles", json!({ "objectId": object, "files": files }))
            .await?;
        Ok(())
    }

    /// Presses a key in whatever has the keyboard focus.
    pub async fn press(&self, key: Key) -> Result<(), PageError> {
        for kind in ["rawKeyDown", "keyUp"] {
            self.send(
                "Input.dispatchKeyEvent",
                json!({
                    "type": kind,
                    "key": key.name(),
                    "code": key.name(),
                    "windowsVirtualKeyCode": key.code(),
                }),
            )
            .await?;
        }
        Ok(())
    }

    /// Presses the key of each digit in whatever has the keyboard focus, as a keyboard does.
    /// A field that reads key presses, and not the text that arrives, needs this.
    pub async fn press_digits(&self, digits: &str) -> Result<(), PageError> {
        for digit in digits.chars().filter(char::is_ascii_digit) {
            let key = json!({
                "key": digit.to_string(),
                "code": format!("Digit{digit}"),
                "windowsVirtualKeyCode": u32::from(digit),
            });
            let mut down = key.clone();
            down["type"] = json!("keyDown");
            down["text"] = json!(digit.to_string());
            let mut up = key;
            up["type"] = json!("keyUp");
            self.send("Input.dispatchKeyEvent", down).await?;
            self.send("Input.dispatchKeyEvent", up).await?;
        }
        Ok(())
    }

    /// Waits until the page has the element.
    pub async fn wait_for(&self, element: &Locator, limit: Duration) -> Result<(), PageError> {
        let deadline = Instant::now() + limit;
        loop {
            if self.evaluate(&format!("!!({})", element.script)).await? == true {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(no_element(element));
            }
            tokio::time::sleep(POLL_GAP).await;
        }
    }

    async fn request(&self, command: &Command) -> Result<Value, PageError> {
        match self.bridge.request(self.connection, command).await {
            Err(BridgeError::Browser(message)) if message.contains(OTHER_EXTENSION) => Err(PageError::OtherExtension),
            reply => Ok(reply?),
        }
    }
}

fn collect_frame_urls(node: &Value) -> Vec<String> {
    let mut urls = Vec::new();
    fn visit(node: &Value, urls: &mut Vec<String>) {
        if let Some(url) = node["frame"]["url"].as_str().filter(|url| !url.is_empty()) {
            urls.push(url.to_owned());
        }
        if let Some(children) = node["childFrames"].as_array() {
            for child in children {
                visit(child, urls);
            }
        }
    }
    visit(node, &mut urls);
    urls
}

/// A string as a JavaScript literal.
fn quoted(text: &str) -> String {
    serde_json::to_string(text).expect("a string is plain JSON")
}

fn no_element(element: &Locator) -> PageError {
    PageError::NoElement {
        element: element.name.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_tree_collects_top_and_nested_frame_urls_in_order() {
        let tree = json!({
            "frame": { "id": "1", "url": "https://careers.example.com/jobs/42" },
            "childFrames": [
                {
                    "frame": { "id": "2", "url": "https://boards.greenhouse.io/embed/job_app?token=42" },
                    "childFrames": [
                        { "frame": { "id": "3", "url": "https://challenges.cloudflare.com/turnstile" } }
                    ]
                },
                { "frame": { "id": "4", "url": "" } }
            ]
        });
        assert_eq!(
            collect_frame_urls(&tree),
            [
                "https://careers.example.com/jobs/42",
                "https://boards.greenhouse.io/embed/job_app?token=42",
                "https://challenges.cloudflare.com/turnstile",
            ]
        );
    }
}
