//! Drives a real Chrome with the real extension and the real app binary as the relay.
//!
//! Run with a Chrome for Testing binary, which still accepts `--load-extension`:
//! `MAVERICK_E2E_CHROME=/path/to/chrome cargo test -p maverick --test chrome -- --ignored --nocapture`

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use base64::Engine as _;
use maverick_core::answers::{Answers, Given, Kind};
use maverick_core::application_answers::Draft;
use maverick_core::apply::{End, FieldResult, FillError, Outcome, Report, Sent, Source, System};
use maverick_core::ashby;
use maverick_core::bridge::{self, Bridge, BrowserState, Command, Tab, Unloaded};
use maverick_core::credentials::{Password, SignIn};
use maverick_core::extension::{NATIVE_HOST, native_host_manifest};
use maverick_core::generic::{self, ScreenAction, ScreenDecider, Snapshot};
use maverick_core::greenhouse;
use maverick_core::linkedin::{First, Reader, posts_page};
use maverick_core::page::{Locator, Page, PageError};
use maverick_core::workday;
use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::time::timeout;

/// Opens a second tab, so the tab titled First ends up in the background.
const TWO_TABS: &str = concat!(
    "data:text/html,<title>First</title>",
    "<script>window.open('about:blank').document.title = 'Second'</script>",
);

const FORM: &str = r#"<!doctype html>
<title>Form</title>
<input id="name" value="old name">
<textarea id="why"></textarea>
<div id="message" contenteditable="true">old draft</div>
<input id="resume" type="file">
<button id="send" type="button">Send</button>
<div style="position: relative; width: 200px">
  <button id="covered" type="button">Covered</button>
  <div style="position: absolute; inset: 0"></div>
</div>
<div style="height: 3000px"></div>
<button id="far" type="button">Far down the page</button>
<script>
  window.seen = [];
  for (const id of ["name", "why", "message"]) {
    document.getElementById(id).addEventListener("input", (event) => seen.push(`${id} input ${event.isTrusted}`));
  }
  for (const id of ["send", "covered", "far"]) {
    document.getElementById(id).addEventListener("click", (event) => seen.push(`${id} click ${event.isTrusted}`));
  }
</script>
"#;

struct Browser(Child);

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn wait_for(states: &mut watch::Receiver<BrowserState>, what: &str, found: impl Fn(&[Tab]) -> bool) -> Vec<Tab> {
    let reached = states.wait_for(|state| matches!(state, BrowserState::Connected { tabs } if found(tabs)));
    match &*timeout(Duration::from_secs(30), reached)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
        .unwrap()
    {
        BrowserState::Connected { tabs } => tabs.clone(),
        BrowserState::Disconnected => unreachable!("wait_for only accepts a connected state"),
    }
}

struct Running {
    bridge: Arc<Bridge>,
    states: watch::Receiver<BrowserState>,
    scratch: TempDir,
    _browser: Browser,
}

/// Starts the bridge and a Chrome that runs the extension, with the app binary as the relay.
fn launch(start_page: &str) -> Running {
    launch_beside(start_page, |_| Vec::new())
}

/// `launch`, in a Chrome that also runs the extensions `others` writes under the folder it is given.
fn launch_beside(start_page: &str, others: impl Fn(&Path) -> Vec<PathBuf>) -> Running {
    launch_with_args(start_page, others, &[])
}

fn launch_with_args(start_page: &str, others: impl Fn(&Path) -> Vec<PathBuf>, args: &[&str]) -> Running {
    let chrome = std::env::var("MAVERICK_E2E_CHROME").expect("MAVERICK_E2E_CHROME");
    let scratch = tempfile::tempdir().unwrap();
    let socket = scratch.path().join("bridge.sock");
    let bridge = Bridge::new();
    let states = bridge.subscribe();
    tokio::spawn(bridge.clone().serve(bridge::bind(&socket).unwrap()));

    // Chrome looks for native messaging hosts inside a custom profile folder,
    // so the test never touches the real Chrome profile.
    let profile = scratch.path().join("profile");
    let hosts = profile.join("NativeMessagingHosts");
    fs::create_dir_all(&hosts).unwrap();
    let relay = Path::new(env!("CARGO_BIN_EXE_maverick"));
    fs::write(
        hosts.join(format!("{NATIVE_HOST}.json")),
        serde_json::to_vec(&native_host_manifest(relay)).unwrap(),
    )
    .unwrap();

    let mut extensions = vec![quick_extension(scratch.path())];
    extensions.extend(others(scratch.path()));
    let extensions: Vec<String> = extensions.iter().map(|folder| folder.display().to_string()).collect();
    let browser = Browser(
        Process::new(chrome)
            .args(args)
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg(format!("--load-extension={}", extensions.join(",")))
            // A headless Chrome draws every tab. Only a Chrome with a window hides its background tabs.
            .args((!headed()).then_some("--headless=new"))
            .args([
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-popup-blocking",
                // The user's keychain is not for a test, and a CI machine has none to unlock.
                "--use-mock-keychain",
            ])
            .arg("--disable-features=DisableLoadExtensionCommandLineSwitch")
            // Headless Chrome takes one start page.
            .arg(start_page)
            .env("MAVERICK_BRIDGE_SOCKET", &socket)
            .spawn()
            .unwrap(),
    );
    Running {
        bridge,
        states,
        scratch,
        _browser: browser,
    }
}

/// Maverick's extension with its long waits made short: the pause it makes for Helium when a
/// browser session starts, the time an unused tab stays loaded, and how often it looks for one.
fn quick_extension(under: &Path) -> PathBuf {
    const WAITS: [(&str, &str); 3] = [
        ("const STARTUP_GRACE_MS = 4000;", "const STARTUP_GRACE_MS = 0;"),
        (">= entry.minutes * 60000", ">= entry.minutes * 1000"),
        ("{ periodInMinutes: 0.5 }", "{ periodInMinutes: 0.02 }"),
    ];
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../extension");
    let folder = under.join("extension");
    fs::create_dir(&folder).unwrap();
    for file in fs::read_dir(source).unwrap() {
        let file = file.unwrap();
        fs::copy(file.path(), folder.join(file.file_name())).unwrap();
    }
    let worker = folder.join("background.js");
    let mut script = fs::read_to_string(&worker).unwrap();
    for (long, short) in WAITS {
        assert_eq!(script.matches(long).count(), 1, "the extension no longer says {long}");
        script = script.replace(long, short);
    }
    fs::write(&worker, script).unwrap();
    folder
}

/// True when `MAVERICK_E2E_HEADED` asks for a Chrome with a window, as the user runs it.
fn headed() -> bool {
    std::env::var_os("MAVERICK_E2E_HEADED").is_some()
}

fn titled(tabs: &[Tab], title: &str) -> Option<Tab> {
    tabs.iter().find(|held| held.tab.title == title).cloned()
}

/// Serves one page at every path and returns its address.
async fn serve(page: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0u8; 4096];
                let _ = stream.read(&mut request).await;
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    page.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(page.as_bytes()).await;
            });
        }
    });
    format!("http://{address}/")
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME set to a Chrome for Testing binary"]
async fn chrome_lists_tabs_and_switches_them_through_the_app_binary() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch(TWO_TABS);

    let tabs = wait_for(&mut states, "both tabs listed", |tabs| {
        titled(tabs, "First").is_some() && titled(tabs, "Second").is_some()
    })
    .await;
    let background = tabs
        .iter()
        .find(|held| !held.tab.active)
        .expect("one of two tabs is in the background")
        .clone();

    let activate = Command::ActivateTab {
        tab_id: background.tab.id,
        window_id: background.tab.window_id,
    };
    bridge.request(background.connection, &activate).await.unwrap();
    wait_for(&mut states, "the background tab became active", |tabs| {
        titled(tabs, &background.tab.title).is_some_and(|held| held.tab.active)
    })
    .await;

    let third = Command::OpenTab {
        url: "data:text/html,<title>Third</title>".into(),
        active: true,
    };
    let opened = bridge.request(background.connection, &third).await.unwrap();
    wait_for(&mut states, "the opened tab listed as active", |tabs| {
        titled(tabs, "Third").is_some_and(|held| held.tab.active && opened["id"] == held.tab.id)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME set to a Chrome for Testing binary"]
async fn a_background_tab_takes_typing_clicks_and_a_file_as_real_input() {
    let Running {
        bridge,
        mut states,
        scratch,
        _browser,
    } = launch(TWO_TABS);
    let form = serve(FORM).await;
    let tabs = wait_for(&mut states, "both tabs listed", |tabs| {
        titled(tabs, "First").is_some() && titled(tabs, "Second").is_some_and(|held| held.tab.active)
    })
    .await;
    let background = titled(&tabs, "First").unwrap();
    assert!(!background.tab.active);

    let page = Page::attach(bridge.clone(), &background).await.unwrap();
    page.navigate(&form).await.unwrap();
    assert_eq!(page.evaluate("document.title.slice(-4)").await.unwrap(), "Form");

    page.fill(&Locator::css("#name"), "Ada before the drop").await.unwrap();
    page.fill(&Locator::css("#why"), "Line one\nLine two").await.unwrap();
    page.fill(&Locator::css("#message"), "Hello, \"Grace\"").await.unwrap();
    // Chrome can drop the debugger mid-work. The page attaches again and carries on.
    let dropped = Command::DetachDebugger {
        tab_id: background.tab.id,
    };
    bridge.request(background.connection, &dropped).await.unwrap();
    page.fill(&Locator::css("#name"), "Ada Lovelace").await.unwrap();
    assert!(!bridge.extension_is_outdated(), "the extension said its version");
    page.click(&Locator::css("#send")).await.unwrap();
    page.click(&Locator::css("#far")).await.unwrap();

    let resume = scratch.path().join("resume.txt");
    fs::write(&resume, "made-up resume").unwrap();
    page.upload(&Locator::css("#resume"), &[&resume]).await.unwrap();

    let read = page
        .evaluate(
            r#"(async () => {
                const file = document.getElementById("resume").files[0];
                return {
                    name: document.getElementById("name").value,
                    why: document.getElementById("why").value,
                    message: document.getElementById("message").textContent,
                    file: [file.name, await file.text()],
                    seen: [...new Set(window.seen)],
                };
            })()"#,
        )
        .await
        .unwrap();
    assert_eq!(
        read,
        json!({
            "name": "Ada Lovelace",
            "why": "Line one\nLine two",
            "message": "Hello, \"Grace\"",
            "file": ["resume.txt", "made-up resume"],
            "seen": ["name input true", "why input true", "message input true", "send click true", "far click true"],
        })
    );

    assert_eq!(
        page.click(&Locator::css("#covered")).await,
        Err(PageError::Covered {
            element: "#covered".into()
        })
    );
    assert_eq!(
        page.fill(&Locator::css("#absent"), "text").await,
        Err(PageError::NoElement {
            element: "#absent".into()
        })
    );
    assert_eq!(
        page.upload(&Locator::css("#absent"), &[&resume]).await,
        Err(PageError::NoElement {
            element: "#absent".into()
        })
    );
    assert!(matches!(
        page.evaluate("missingFunction()").await,
        Err(PageError::Script(problem)) if problem.contains("missingFunction")
    ));

    page.detach().await.unwrap();
    assert!(matches!(
        Page::attach(bridge, &background).await.unwrap().detach().await,
        Ok(())
    ));
}

/// Keeps every title the page has had, so a test can see what Maverick did to it.
const TITLES: &str = r#"<!doctype html><title>Form</title>
<script>
  window.titles = [document.title];
  new MutationObserver(() => titles.push(document.title))
    .observe(document.querySelector("title"), { childList: true, characterData: true, subtree: true });
</script>"#;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME set to a Chrome for Testing binary"]
async fn a_tab_maverick_drives_shows_a_spinner_in_its_title_until_it_lets_go() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch(TWO_TABS);
    let tabs = wait_for(&mut states, "both tabs listed", |tabs| {
        titled(tabs, "First").is_some() && titled(tabs, "Second").is_some()
    })
    .await;
    let background = titled(&tabs, "First").unwrap();
    let page = Page::attach(bridge.clone(), &background).await.unwrap();
    page.navigate(&serve(TITLES).await).await.unwrap();
    // The page names itself again mid-work, as a single-page site does.
    page.evaluate(r#"document.title = "Renamed""#).await.unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;

    let spinning = page.evaluate("document.title").await.unwrap();
    let spinning = spinning.as_str().unwrap();
    assert!(
        spinning.ends_with(" Renamed") && ('\u{2800}'..='\u{28ff}').contains(&spinning.chars().next().unwrap()),
        "{spinning:?}"
    );
    let frames = page
        .evaluate(r#"new Set(titles.filter((title) => title.endsWith(" Renamed"))).size"#)
        .await
        .unwrap();
    assert!(frames.as_u64().unwrap() > 1, "the spinner turns: {frames}");
    // The app lists the tab by its own title.
    wait_for(&mut states, "the tab listed without the spinner", |tabs| {
        titled(tabs, "Renamed").is_some()
    })
    .await;

    page.detach().await.unwrap();
    let page = Page::attach(bridge, &background).await.unwrap();
    let cleared = page
        .evaluate(
            r#"titles.findLastIndex((title) => title === "Renamed")
                > titles.findIndex((title) => title.endsWith(" Renamed"))"#,
        )
        .await
        .unwrap();
    assert_eq!(cleared, json!(true), "the title lost its spinner when Maverick let go");
    page.detach().await.unwrap();
}

/// A form inside a frame of the same site, placed away from the page's corner, as iCIMS draws its forms.
const FRAMED: &str = r#"<!doctype html><title>Framed</title>
<body style="margin: 0"><div style="height: 300px"></div>
<iframe style="margin-left: 150px; width: 400px; height: 200px; border: 7px solid" srcdoc="
<input id='name'><button id='send' style='margin-top: 80px'>Send</button>
<script>window.seen = []; for (const [id, kind] of [['name', 'input'], ['send', 'click']])
document.getElementById(id).addEventListener(kind, (event) => seen.push(id + ' ' + event.isTrusted));</script>">
</iframe></body>"#;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME set to a Chrome for Testing binary"]
async fn a_form_inside_a_frame_takes_typing_and_clicks() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch(TWO_TABS);
    let framed = serve(FRAMED).await;
    let tabs = wait_for(&mut states, "both tabs listed", |tabs| {
        titled(tabs, "First").is_some() && titled(tabs, "Second").is_some()
    })
    .await;
    let page = Page::attach(bridge, &titled(&tabs, "First").unwrap()).await.unwrap();
    page.navigate(&framed).await.unwrap();
    let inside = |id: &str| {
        Locator::script(
            id,
            format!("document.querySelector('iframe').contentDocument.getElementById('{id}')"),
        )
    };
    page.fill(&inside("name"), "Ada Lovelace").await.unwrap();
    page.click(&inside("send")).await.unwrap();
    let read = page
        .evaluate(
            "((frame) => ({ name: frame.document.getElementById('name').value, seen: [...new Set(frame.seen)] }))\
             (document.querySelector('iframe').contentWindow)",
        )
        .await
        .unwrap();
    assert_eq!(
        read,
        json!({ "name": "Ada Lovelace", "seen": ["name true", "send true"] })
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME set to a Chrome for Testing binary"]
async fn several_background_tabs_are_driven_at_the_same_time() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>Start</title>");
    let form = serve(FORM).await;
    let tabs = wait_for(&mut states, "the start tab listed", |tabs| {
        titled(tabs, "Start").is_some()
    })
    .await;
    let connection = tabs[0].connection;

    let mut runs = Vec::new();
    for number in 0..4 {
        let (bridge, form) = (bridge.clone(), form.clone());
        runs.push(tokio::spawn(async move {
            let blank = Command::OpenApplicationTab {
                url: "about:blank".into(),
                active: false,
            };
            let opened = bridge.request(connection, &blank).await.unwrap();
            let tab = Tab {
                connection,
                tab: maverick_core::bridge::BrowserTab {
                    id: opened["id"].as_i64().unwrap() as i32,
                    window_id: opened["windowId"].as_i64().unwrap() as i32,
                    title: String::new(),
                    url: String::new(),
                    active: false,
                    unloaded: None,
                },
            };
            let page = Page::attach(bridge, &tab).await.unwrap();
            page.navigate(&format!("{form}?tab={number}")).await.unwrap();
            let name = format!("Ada number {number}");
            for _ in 0..5 {
                page.fill(&Locator::css("#name"), &name).await.unwrap();
                page.fill(&Locator::css("#why"), &format!("Tab {number}"))
                    .await
                    .unwrap();
                page.click(&Locator::css("#send")).await.unwrap();
            }
            let read = page
                .evaluate(
                    r#"({
                        name: document.getElementById("name").value,
                        why: document.getElementById("why").value,
                        at: location.search,
                        seen: [...new Set(window.seen)],
                    })"#,
                )
                .await
                .unwrap();
            page.detach().await.unwrap();
            (number, read)
        }));
    }
    for run in runs {
        let (number, read) = run.await.unwrap();
        assert_eq!(
            read,
            json!({
                "name": format!("Ada number {number}"),
                "why": format!("Tab {number}"),
                "at": format!("?tab={number}"),
                "seen": ["name input true", "why input true", "send click true"],
            })
        );
    }
}

/// Writes an extension that does what Bitwarden does: when a field takes the focus, it shows a
/// page of its own in a frame, as a menu next to the field. With `keeps_the_setter`, it holds on
/// to the browser's own way to point a frame at a page from the moment it starts, which no
/// script that arrives later can take away.
fn menu_extension(under: &Path, keeps_the_setter: bool) -> PathBuf {
    let folder = under.join("menu-extension");
    fs::create_dir_all(&folder).unwrap();
    let manifest = json!({
        "manifest_version": 3,
        "name": "Menu on fields",
        "version": "1.0",
        "content_scripts": [{ "matches": ["<all_urls>"], "js": ["menu.js"], "run_at": "document_start" }],
        "web_accessible_resources": [{ "resources": ["menu.html"], "matches": ["<all_urls>"] }],
    });
    fs::write(folder.join("manifest.json"), manifest.to_string()).unwrap();
    fs::write(folder.join("menu.html"), "<p>Suggestions</p>").unwrap();
    let script = r#"const keepsTheSetter = KEEPS_THE_SETTER;
        const point = Object.getOwnPropertyDescriptor(HTMLIFrameElement.prototype, "src").set;
        document.addEventListener("focusin", () => {
            const menu = document.createElement("iframe");
            const url = chrome.runtime.getURL("menu.html");
            if (keepsTheSetter) point.call(menu, url);
            else menu.setAttribute("src", url);
            document.body.append(menu);
        });"#;
    fs::write(
        folder.join("menu.js"),
        script.replace("KEEPS_THE_SETTER", &keeps_the_setter.to_string()),
    )
    .unwrap();
    folder
}

/// Opens the form in a background tab of a Chrome that also runs the menu extension.
async fn form_beside_a_menu_extension(keeps_the_setter: bool) -> (Running, Page) {
    let mut running = launch_beside("data:text/html,<title>Start</title>", |under| {
        vec![menu_extension(under, keeps_the_setter)]
    });
    let form = serve(FORM).await;
    let tabs = wait_for(&mut running.states, "the start tab listed", |tabs| {
        titled(tabs, "Start").is_some()
    })
    .await;
    let tab = background_tab(&running.bridge, tabs[0].connection).await;
    let page = Page::attach(running.bridge.clone(), &tab).await.unwrap();
    page.navigate(&form).await.unwrap();
    (running, page)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME set to a Chrome for Testing binary"]
async fn a_tab_that_another_extension_draws_in_says_so() {
    let (_running, page) = form_beside_a_menu_extension(true).await;
    // No field has taken the focus yet, so the other extension has drawn nothing.
    assert_eq!(page.evaluate("document.title.slice(-4)").await.unwrap(), "Form");

    // Typing gives a field the focus. Chrome takes the debugger away once the menu's frame
    // starts to load, which is a moment later, so the typing itself may still go through.
    let typed = page.fill(&Locator::css("#name"), "Ada Lovelace").await;
    let stopped = match typed {
        Ok(()) => timeout(Duration::from_secs(10), async {
            loop {
                if let Err(error) = page.evaluate("document.title").await {
                    return error;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("Chrome takes the debugger away"),
        Err(error) => error,
    };
    assert_eq!(stopped, PageError::OtherExtension);
    assert!(stopped.ends_the_work());
    assert!(stopped.to_string().contains("another extension"), "{stopped}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME set to a Chrome for Testing binary"]
async fn another_extensions_menu_stays_out_of_a_tab_maverick_fills() {
    let (_running, page) = form_beside_a_menu_extension(false).await;
    for (field, text) in [("#name", "Ada Lovelace"), ("#why", "Line one")] {
        page.fill(&Locator::css(field), text).await.unwrap();
        // A menu's page would cost the debugger a moment after the focus.
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let read = page
        .evaluate(
            r#"({
                name: document.getElementById("name").value,
                why: document.getElementById("why").value,
                menus: document.querySelectorAll("iframe").length > 0,
                pages: [...document.querySelectorAll("iframe")].filter((menu) => menu.hasAttribute("src")).length,
            })"#,
        )
        .await
        .unwrap();
    // The other extension still draws its frames, and none of them holds a page.
    assert_eq!(
        read,
        json!({ "name": "Ada Lovelace", "why": "Line one", "menus": true, "pages": 0 })
    );
}

/// Fills a live Ashby form with made-up answers and prints what happened to each field.
/// It uploads a blank PDF and never submits. Set `MAVERICK_E2E_ASHBY` to a posting's address.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME and MAVERICK_E2E_ASHBY, and reaches a live site"]
async fn a_live_ashby_form_is_filled_and_not_submitted() {
    let posting = std::env::var("MAVERICK_E2E_ASHBY").expect("MAVERICK_E2E_ASHBY");
    let Running {
        bridge,
        mut states,
        scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;

    let resume = scratch.path().join("Ada-Example-Resume.pdf");
    fs::write(&resume, BLANK_PDF).unwrap();
    let answers: Answers = serde_json::from_value(json!({
        "name": "Ada Example",
        "email": "ada@example.com",
        "phone": "+1 415 555 0100",
        "resume": resume,
        "location": "Springfield, Illinois",
        "rules": [
            { "any": ["linkedin"], "answer": "https://www.linkedin.com/in/ada-example" },
            { "any": ["start date", "when can you start"], "answer": "2027-01-18" },
            { "any": ["how did you hear"], "answer": "LinkedIn" },
            { "any": ["relocat"], "answer": "yes" },
        ],
        "facts": [
            "Lives in Springfield, Illinois, United States, in the Central time zone.",
            "Citizen of Canada. Authorized to work in the United States today.",
            "Will need employer visa sponsorship in the future.",
            "Can work in an office five days a week.",
            "Current job: Software Engineer at Example Robotics.",
        ],
        "background": [
            "Ada Example. Software Engineer at Example Robotics, 2023 to present.",
            "Built a job queue in Rust that cut nightly batch time from 6 hours to 40 minutes.",
            "Shipped a retrieval feature for support agents with reranking, judged on a held-out set of 300 tickets.",
        ],
    }))
    .unwrap();

    let tab = titled(&tabs, "First").unwrap();
    let page = Page::attach(bridge.clone(), &tab).await.unwrap();
    page.navigate(&posting).await.unwrap();
    let report = ashby::fill(&page, &answers).await.unwrap();
    assert_eq!(report.model_problem, None);
    let outcomes = report.outcomes;
    for outcome in &outcomes {
        let required = if outcome.required { "required" } else { "optional" };
        match &outcome.result {
            FieldResult::Filled { shown, by } => {
                let by = match by {
                    Source::StandardAnswer => "filled ".to_owned(),
                    Source::Model { basis } => format!("model   [{basis}]"),
                    Source::Draft { basis } => format!("draft   [{basis}]"),
                };
                println!("{by} ({required}) {}: {shown}", outcome.title)
            }
            FieldResult::Left(why) => println!("left    ({required}) {}: {why}", outcome.title),
            FieldResult::Failed(problem) => println!("FAILED  ({required}) {}: {problem}", outcome.title),
        }
    }
    let failed = outcomes
        .iter()
        .filter(|outcome| matches!(outcome.result, FieldResult::Failed(_)))
        .count();
    assert_eq!(failed, 0, "every field with an answer was entered");
    assert!(
        outcomes
            .iter()
            .any(|outcome| matches!(outcome.result, FieldResult::Filled { .. })),
        "at least one field was filled"
    );

    // The extension can look at the page without the debugger. The form is there and unsent.
    let has = |selector: &str| {
        let check = Command::HasElement {
            tab_id: tab.tab.id,
            selector: selector.to_owned(),
        };
        let bridge = bridge.clone();
        async move { bridge.request(tab.connection, &check).await.unwrap() }
    };
    assert_eq!(has(".ashby-application-form-submit-button").await, true);
    assert_eq!(has(ashby::SUBMITTED).await, false);
    assert!(System::Ashby.shows_submit(&page).await.unwrap(), "one Submit button");

    // A second run finds the standard answers already in place and changes none of them.
    let again = ashby::fill(&page, &answers).await.unwrap().outcomes;
    let standard = |outcomes: &[Outcome]| -> Vec<Outcome> {
        let by_standard = |outcome: &&Outcome| {
            matches!(
                &outcome.result,
                FieldResult::Filled {
                    by: Source::StandardAnswer,
                    ..
                }
            )
        };
        outcomes.iter().filter(by_standard).cloned().collect()
    };
    assert_eq!(standard(&again), standard(&outcomes));
    assert!(
        page.evaluate("location.pathname")
            .await
            .unwrap()
            .as_str()
            .unwrap()
            .ends_with("/application"),
        "the form was not submitted"
    );
}

/// A page built to look like one page of a Workday application. Nobody signed in to Workday to
/// make it: see the comment at its top.
const WORKDAY_PAGE: &str = include_str!("workday_page.html");

/// Most of a Workday application cannot be reached without an account, so this runs the page
/// filler against `WORKDAY_PAGE`, a reconstruction. It proves the filler against the markup the
/// sources describe, not against Workday.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME set to a Chrome for Testing binary"]
async fn a_reconstructed_workday_application_is_filled_page_by_page_and_never_submitted() {
    let Running {
        bridge,
        mut states,
        scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let form = serve(WORKDAY_PAGE).await;
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let page = Page::attach(bridge, &titled(&tabs, "First").unwrap()).await.unwrap();
    page.navigate(&form).await.unwrap();

    let resume = scratch.path().join("Ada-Example-Resume.pdf");
    fs::write(&resume, BLANK_PDF).unwrap();
    let answers: Answers = serde_json::from_value(json!({
        "name": "Ada Example",
        "email": "ada@example.com",
        "phone": "+1 415 555 0100",
        "resume": resume,
        "rules": [
            { "any": ["first name"], "answer": "Ada" },
            { "any": ["state"], "answer": "illinois" },
            { "any": ["have you worked for example co before?"], "answer": "no" },
            { "any": ["i have a preferred name"], "answer": "no" },
            { "any": ["which offices could you work from?"], "answer": "remote" },
            { "any": ["anything else we should know?"], "answer": "Nothing to add." },
            { "any": ["when can you start"], "answer": "2027-01-18" },
            { "any": ["are you legally able to work in this country?"], "answer": "yes" },
            { "any": ["how did you hear about us?"], "answer": "linkedin" },
        ],
        "work": [
            { "title": "Engineer", "company": "Example Robotics", "location": "Springfield", "from": "2023-06" },
            { "title": "Intern", "company": "Example Labs", "location": "Chicago", "from": "2022-01", "to": "2022-08" },
        ],
    }))
    .unwrap();
    let job = workday::Job {
        job: "Backend Engineer, Springfield".into(),
        description: "Build things.".into(),
    };
    let captures = scratch.path().join("captures");
    let report = workday::fill_page(&page, &answers, job.clone(), Some(&captures))
        .await
        .unwrap();

    let told = |outcomes: &[Outcome]| -> Vec<(String, String)> {
        let result = |outcome: &Outcome| match &outcome.result {
            FieldResult::Filled { shown, .. } => format!("filled: {shown}"),
            FieldResult::Left(why) => format!("left: {why}"),
            FieldResult::Failed(problem) => format!("FAILED: {problem}"),
        };
        outcomes
            .iter()
            .map(|outcome| (outcome.title.clone(), result(outcome)))
            .collect()
    };
    let expected: Vec<(String, String)> = [
        ("First Name", "filled: Ada".to_owned()),
        (
            "Country Phone Code",
            "left: the form already held an answer, and Maverick kept it".to_owned(),
        ),
        ("Phone Number", "filled: 415 555 0100".to_owned()),
        ("State", "filled: Illinois".to_owned()),
        ("Have you worked for Example Co before?", "filled: No".to_owned()),
        ("I have a preferred name", "filled: No".to_owned()),
        ("Which offices could you work from?", "filled: Remote".to_owned()),
        ("Anything else we should know?", "filled: Nothing to add.".to_owned()),
        ("When can you start?", "filled: 01/18/2027".to_owned()),
        ("Resume/CV", "filled: Ada-Example-Resume.pdf".to_owned()),
        // The search finds two options, and the one spelled like the answer is picked.
        ("How Did You Hear About Us?", "filled: LinkedIn".to_owned()),
        // The page showed one job. The second one was added for the user's second job.
        ("Job Title", "filled: Engineer".to_owned()),
        ("I currently work here", "filled: Yes".to_owned()),
        (
            "To",
            "left: another answer on this page makes this one unnecessary".to_owned(),
        ),
        ("Job Title", "filled: Intern".to_owned()),
        ("I currently work here", "filled: No".to_owned()),
        ("To", "filled: 08/2022".to_owned()),
        (
            "Are you legally able to work in this country?",
            "filled: Yes".to_owned(),
        ),
    ]
    .into_iter()
    .map(|(title, result)| (title.to_owned(), result))
    .collect();
    assert_eq!(told(&report.outcomes), expected);
    let required: Vec<bool> = report.outcomes.iter().map(|outcome| outcome.required).collect();
    assert_eq!(
        required,
        [
            true, true, true, true, true, false, false, false, false, true, true, true, false, true, true, false, true,
            false
        ]
    );

    // The page holds the answers, each list was opened once to read it, and nothing moved on.
    let read = page
        .evaluate(
            r#"(() => {
                const value = (id) => document.getElementById(id).value;
                const ticked = [...document.querySelectorAll("input:checked")].map((input) => input.labels[0].textContent);
                return {
                    first: value("name--legalName--firstName"),
                    phone: value("phoneNumber--phoneNumber"),
                    state: document.getElementById("address--countryRegion").textContent,
                    ticked,
                    more: value("primaryQuestionnaire--q2"),
                    month: value("primaryQuestionnaire--q3-dateSectionMonth-input"),
                    heard: document.querySelector('[data-automation-id="formField-source"] [data-automation-id="selectedItem"]').textContent.trim(),
                    title: value("workExperience-2--jobTitle"),
                    second: [value("workExperience-7--jobTitle"), value("workExperience-7--endDate-dateSectionMonth-input")],
                    file: document.querySelector('input[type="file"]').files[0].name,
                    opened: window.opened,
                    lists: document.querySelectorAll('ul[role="listbox"]:not([data-automation-id]), [data-automation-id="activeListContainer"]').length,
                    advanced: window.advanced === true,
                };
            })()"#,
        )
        .await
        .unwrap();
    assert_eq!(
        read,
        json!({
            "first": "Ada",
            "phone": "415 555 0100",
            "state": "Illinois",
            "ticked": ["No", "Remote", "I currently work here"],
            "more": "Nothing to add.",
            "month": "1",
            "heard": "LinkedIn",
            "title": "Engineer",
            "second": ["Intern", "8"],
            "file": "Ada-Example-Resume.pdf",
            "opened": ["address--countryRegion", "primaryQuestionnaire--q4", "address--countryRegion"],
            "lists": 0,
            "advanced": false,
        })
    );

    // The capture describes the page and holds nothing a field showed or the fill typed.
    let note = report.note.expect("a Workday report says where the capture is");
    let saved: Vec<_> = fs::read_dir(&captures)
        .unwrap()
        .map(|file| file.unwrap().path())
        .collect();
    assert_eq!(saved.len(), 1);
    assert!(note.contains(&saved[0].display().to_string()), "{note}");
    let capture: serde_json::Value = serde_json::from_str(&fs::read_to_string(&saved[0]).unwrap()).unwrap();
    // The time and the test server's port hold any digits.
    let mut held = capture.clone();
    held["captured_at"].take();
    held["address"].take();
    let held = held.to_string();
    for private in ["Prefilled Person", "(+1)", "Ada", "415", "Nothing to add"] {
        assert!(!held.contains(private), "the capture holds {private:?}");
    }
    assert_eq!(capture["page"], "applyFlowMyInfoPage");
    assert_eq!(capture["step"], "My Information");
    assert_eq!(capture["structure"]["fields"].as_array().unwrap().len(), 18);
    assert_eq!(capture["structure"]["fields"][3]["label"], "State*");
    assert_eq!(
        capture["structure"]["fields"][3]["controls"][0],
        json!({
            "tag": "button",
            "type": "button",
            "role": null,
            "automationId": null,
            "fkitId": null,
            "id": "address--countryRegion",
            "aria": { "aria-haspopup": "listbox", "aria-label": null },
            "label": "State*",
            "options": null,
        })
    );
    assert_eq!(
        capture["read"][3]["kind"],
        r#"Choice { options: ["Illinois", "Ohio"] }"#
    );
    let footer = capture["structure"]["other"].as_array().unwrap();
    assert!(
        footer
            .iter()
            .any(|control| control["automationId"] == "pageFooterNextButton")
    );

    // A second run finds every answer in place and changes none of them. The last month of the
    // job the user holds now is no longer on the page.
    let again = workday::fill_page(&page, &answers, job.clone(), None).await.unwrap();
    let mut in_place = expected.clone();
    in_place.remove(13);
    assert_eq!(told(&again.outcomes), in_place);
    assert_eq!(page.evaluate("window.advanced === true").await.unwrap(), false);

    // A date that holds another day of the same month is typed anew, from its first box. On a
    // live page, keys meant for the day box alone went to the month box.
    let day = "document.getElementById('primaryQuestionnaire--q3-dateSectionDay-input')";
    page.evaluate(&format!("{day}.value = '31'")).await.unwrap();
    let changed = workday::fill_page(&page, &answers, job.clone(), None).await.unwrap();
    assert_eq!(told(&changed.outcomes), in_place);
    let date = "['Month', 'Day', 'Year'].map((part) => \
        document.getElementById(`primaryQuestionnaire--q3-dateSection${part}-input`).value)";
    assert_eq!(page.evaluate(date).await.unwrap(), json!(["1", "18", "2027"]));

    // The whole fill goes on from there. Workday does not take this page, so the fill stops on it
    // and says what Workday said.
    page.navigate(&format!("{form}?refuse")).await.unwrap();
    let refused = workday::fill_application(&page, &answers, job.clone(), None, &NO_SIGN_IN)
        .await
        .unwrap();
    let End::Stopped(why) = &refused.end else {
        panic!("the fill ended with {:?}", refused.end);
    };
    assert!(
        why.contains(
            "Workday did not take \"My Information\": The field Postal Code is required and must have a value."
        ),
        "{why}"
    );
    assert_eq!(told(&refused.outcomes), expected);
    assert_eq!(page.evaluate("window.advanced === true").await.unwrap(), false);

    // Workday takes this page. The next page is the last one, and the fill presses nothing on it.
    page.navigate(&form).await.unwrap();
    let whole = workday::fill_application(&page, &answers, job, None, &NO_SIGN_IN)
        .await
        .unwrap();
    assert_eq!(whole.end, End::Review);
    assert_eq!(told(&whole.outcomes), expected);
    let note = whole.note.unwrap();
    assert!(note.contains("It filled: My Information."), "{note}");
    assert!(note.contains("It reached the last page."), "{note}");
    assert_eq!(
        page.evaluate("[window.advanced === true, window.submitted === true]")
            .await
            .unwrap(),
        json!([true, false])
    );
}

#[tokio::test]
#[ignore = "needs MAVERICK_E2E_CHROME set to a Chrome for Testing binary"]
async fn workday_checks_only_the_terms_box() {
    let form = serve(
        r#"<div data-automation-id="progressBarActiveStep">Voluntary Disclosures</div>
        <div data-automation-id="formField-terms" data-fkit-id="termsAndConditions--acceptTermsAndConditions">
        <label for="terms">Yes, I have read and consent to the terms and conditions<abbr>*</abbr></label>
        <input type="checkbox" id="terms"></div>
        <div data-automation-id="formField-other" data-fkit-id="other">
        <label for="other">Yes<abbr>*</abbr></label><input type="checkbox" id="other"></div>"#,
    )
    .await;
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let page = Page::attach(bridge, &titled(&tabs, "First").unwrap()).await.unwrap();
    page.navigate(&form).await.unwrap();
    let answers: Answers = serde_json::from_value(json!({
        "name":"Ada Example","email":"ada@example.com","phone":"5550100","resume":"/nowhere/Ada.pdf","rules":[]
    }))
    .unwrap();
    let job = workday::Job {
        job: "Engineer".into(),
        description: String::new(),
    };
    let report = workday::fill_page(&page, &answers, job, None).await.unwrap();
    assert_eq!(
        page.evaluate("[document.getElementById('terms').checked,document.getElementById('other').checked]")
            .await
            .unwrap(),
        json!([true, false]),
        "{report:?}"
    );
}

/// A search list with no row spelled like the saved answer goes to the model, which picks a row.
/// The applicant is made up.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME set to a Chrome for Testing binary, and asks the model for real"]
async fn the_model_picks_from_a_workday_search_list_that_spells_the_answer_another_way() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let listed = "LinkedIn|LinkedIn Jobs|Employee Referral";
    assert!(WORKDAY_PAGE.contains(listed));
    let other = WORKDAY_PAGE.replace(
        listed,
        "Job Board - LinkedIn|LinkedIn Learning Course|Employee Referral",
    );
    let form = serve(Box::leak(other.into_boxed_str())).await;
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let page = Page::attach(bridge, &titled(&tabs, "First").unwrap()).await.unwrap();
    page.navigate(&form).await.unwrap();
    let answers: Answers = serde_json::from_value(json!({
        "name": "Ada Example",
        "email": "ada@example.com",
        "phone": "+1 415 555 0100",
        "rules": [{ "any": ["how did you hear"], "answer": "LinkedIn" }],
        "facts": ["Found this job on the LinkedIn job board."],
    }))
    .unwrap();
    let job = workday::Job {
        job: "Backend Engineer, Springfield".into(),
        description: String::new(),
    };
    let report = workday::fill_page(&page, &answers, job, None).await.unwrap();
    let heard = report
        .outcomes
        .iter()
        .find(|outcome| outcome.title == "How Did You Hear About Us?")
        .unwrap();
    assert!(
        matches!(&heard.result, FieldResult::Filled { shown, .. } if shown == "Job Board - LinkedIn"),
        "{heard:?} {:?}",
        report.model_problem
    );
}

/// A reconstruction of the country fields of Workday's "My Information": see the comment at its
/// top.
const WORKDAY_COUNTRY: &str = include_str!("workday_country.html");

/// Workday starts a new application on the country it guesses from where the user is. The fill
/// must leave the page with the user's own country and country code, whatever the page showed
/// first, and must not leave it otherwise.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME set to a Chrome for Testing binary"]
async fn a_reconstructed_workday_page_is_left_only_with_the_users_country() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let form = serve(WORKDAY_COUNTRY).await;
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let connection = tabs[0].connection;
    let answers: Answers = serde_json::from_value(json!({
        "name": "Ada Example",
        "email": "ada@example.com",
        "phone": "+1 415 555 0100",
        "address": {
            "street": "1 Example Way", "city": "Springfield", "region": "Illinois",
            "postal_code": "62701", "country": "United States of America",
        },
    }))
    .unwrap();
    let job = || workday::Job {
        job: "Backend Engineer, Springfield".into(),
        description: String::new(),
    };
    let fill = async |query: String| {
        let page = open_page(&bridge, connection, &format!("{form}?{query}")).await;
        let report = workday::fill_application(&page, &answers, job(), None, &NO_SIGN_IN)
            .await
            .unwrap();
        (page, report)
    };
    const SHOWN: &str = "[window.left, window.picks, window.redrawn > 0, window.submitted === true]";
    let (usa, code) = ("United States of America", "United States of America (+1)");

    let start = usa.replace(' ', "%20");
    let ((page, picked), (kept_page, kept), (reverted_page, reverted)) = tokio::join!(
        fill("start=India&redraw".into()),
        fill(format!("start={start}&redraw")),
        fill("start=India&revert".into()),
    );

    // The page shows another country, and draws each list anew right after it opens, which
    // takes the keyboard focus from the list. The pick still goes in, once.
    assert_eq!(picked.end, End::Review, "{:?}", picked.outcomes);
    assert_eq!(
        page.evaluate(SHOWN).await.unwrap(),
        json!([[usa, code, "415 555 0100"], 1, true, false])
    );

    // The page shows the user's country from the start. Nothing is picked, and the page goes on.
    assert_eq!(kept.end, End::Review, "{:?}", kept.outcomes);
    assert_eq!(
        kept_page.evaluate(SHOWN).await.unwrap(),
        json!([[usa, code, "415 555 0100"], 0, true, false])
    );

    // The page puts its first country back after the pick. The fill does not leave the page.
    let End::Stopped(why) = &reverted.end else {
        panic!("the fill ended with {:?}", reverted.end);
    };
    assert!(
        why.contains("Country shows \"India\", and your answer is \"United States of America\"."),
        "{why}"
    );
    assert_eq!(reverted_page.evaluate("window.left === undefined").await.unwrap(), true);
}

/// Proves the part of Workday that needs no account, on a live posting: the job is read, the
/// application is opened by way of "Apply Manually", and the sign-in wall is reported.
/// It is given no sign-in and never reads the Keychain, so it types nothing, creates no account
/// and never signs in. Set `MAVERICK_E2E_WORKDAY` to a posting's address.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME and MAVERICK_E2E_WORKDAY, and reaches a live site"]
async fn a_live_workday_posting_is_read_and_stops_at_the_sign_in_wall() {
    let posting = std::env::var("MAVERICK_E2E_WORKDAY").expect("MAVERICK_E2E_WORKDAY");
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let answers: Answers = serde_json::from_value(json!({
        "name": "Ada Example",
        "email": "ada@example.com",
        "phone": "+1 415 555 0100",
        "resume": "/nowhere/Ada-Example-Resume.pdf",
    }))
    .unwrap();

    let page = Page::attach(bridge, &titled(&tabs, "First").unwrap()).await.unwrap();
    page.navigate(&posting).await.unwrap();
    let job = workday::read_job(&page).await.unwrap();
    println!("job: {}", job.job);
    println!("description: {} characters", job.description.len());
    assert!(!job.job.is_empty() && !job.description.is_empty());

    let wall = Err(FillError::SignInNeeded {
        system: "Workday",
        service: workday::SIGN_IN_SERVICE,
    });
    assert_eq!(workday::fill_with(&page, &answers, None, &NO_SIGN_IN).await, wall);
    // The tab is inside the application now, where the user signs in. A second run stops there too.
    assert_eq!(workday::fill_with(&page, &answers, None, &NO_SIGN_IN).await, wall);
    let seen = page
        .evaluate(
            r#"({
                path: location.pathname,
                wall: document.querySelector('[data-automation-id="signInContent"]') !== null,
                typed: [...document.querySelectorAll('input[type="text"], input[type="email"], input[type="password"]')]
                    .map((input) => input.value)
                    .join(""),
            })"#,
        )
        .await
        .unwrap();
    println!("the wall is at {}", seen["path"]);
    assert!(seen["path"].as_str().unwrap().ends_with("/apply/applyManually"));
    assert_eq!(seen["wall"], true);
    assert_eq!(seen["typed"], "", "nothing was typed into the sign-in form");
    let address = page.evaluate("location.href").await.unwrap();
    assert_eq!(
        workday::posting_address(address.as_str().unwrap()),
        workday::posting_address(&posting),
        "the wall's address still names the posting"
    );
}

/// No stored sign-in. A fill given this never reads the Keychain and stops at a sign-in wall.
const NO_SIGN_IN: Option<SignIn> = None;

/// A made-up password with a quote, a backslash, a space and a character outside ASCII.
const MADE_UP_PASSWORD: &str = "Made-up 1 \"pass\\word\" é";

/// A made-up sign-in, handed to a fill in place of the Keychain.
fn made_up_sign_in() -> Option<SignIn> {
    Some(SignIn {
        account: "ada@example.com".into(),
        password: Password::new(MADE_UP_PASSWORD),
    })
}

/// A page built to look like Workday's sign-in wall, with a script that plays Workday's part
/// after a press. Nobody signed in to Workday or created an account to make it: see the comment
/// at its top.
const WORKDAY_WALL: &str = include_str!("workday_wall.html");

/// Opens the reconstructed wall, with what it should do in `outcome`, and runs a fill against it.
/// Returns the fill's result and what the page saw: each press of a submit button, in order.
async fn fill_behind_the_reconstructed_wall(
    bridge: &Arc<Bridge>,
    connection: bridge::ConnectionId,
    wall: &str,
    outcome: &str,
    sign_in: &Option<SignIn>,
) -> (Result<Report, FillError>, serde_json::Value) {
    let page = open_page(bridge, connection, &format!("{wall}?{outcome}")).await;
    let answers: Answers = serde_json::from_value(json!({
        "name": "Ada Example",
        "email": "ada@example.com",
        "phone": "+1 415 555 0100",
        "resume": "/nowhere/Ada-Example-Resume.pdf",
        "rules": [{ "any": ["first name"], "answer": "Ada" }],
    }))
    .unwrap();
    let job = workday::Job {
        job: "Backend Engineer, Springfield".into(),
        description: "Build things.".into(),
    };
    let result = workday::fill_application(&page, &answers, job, None, sign_in).await;
    let seen = page
        .evaluate(
            r#"({
                presses: JSON.parse(sessionStorage.presses ?? "[]"),
                path: location.pathname,
                hidden: document.querySelector('[data-automation-id="beecatcher"]').value,
                typed: [...document.querySelectorAll('[data-automation-id="signInContent"] input')].map((input) => input.value).join(""),
                first: window.saved ?? document.getElementById("name--legalName--firstName")?.value ?? null,
                advanced: window.advanced === true,
                submitted: window.submitted === true,
            })"#,
        )
        .await
        .unwrap();
    assert_eq!(seen["hidden"], "", "nothing was typed into the field for robots");
    // A fill that got past the wall goes through the application to its last page.
    assert_eq!(
        seen["advanced"],
        result.is_ok(),
        "the application moved on only after a fill"
    );
    assert_eq!(seen["submitted"], false, "nothing was submitted");
    (result, seen)
}

/// What the reconstructed wall records for a press that reached its made-up server.
fn sent(form: &str, extra: serde_json::Value) -> serde_json::Value {
    let mut press = json!({ "form": form, "email": "ada@example.com", "password": MADE_UP_PASSWORD, "sent": true });
    press
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    press
}

/// Runs the whole sign-in and create-account flow against `WORKDAY_WALL`, a RECONSTRUCTION, with
/// a made-up sign-in in place of the Keychain. Nothing after a press of Sign In or Create Account
/// was ever seen on a live Workday site, so this proves the flow against what Workday's public
/// script says the wall does, not against Workday.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME set to a Chrome for Testing binary"]
async fn a_reconstructed_workday_wall_is_passed_by_signing_in_or_by_creating_the_account() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let wall = serve(WORKDAY_WALL).await;
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let connection = tabs[0].connection;
    let sign_in = made_up_sign_in();
    let fill = |outcome| fill_behind_the_reconstructed_wall(&bridge, connection, &wall, outcome, &sign_in);
    let (signed_in, created, without_consent) = tokio::join!(
        fill("signin=ok"),
        fill("start=chooser&consent=1&signin=wrong&create=greets"),
        fill("signin=wrong&create=ok"),
    );

    // The wall opens on the create-account form, as most live walls do. The sign-in goes through.
    let (result, seen) = signed_in;
    let report = result.unwrap();
    let note = report.note.unwrap();
    assert!(
        note.starts_with("Signed in to Workday with the sign-in in your Keychain. "),
        "{note}"
    );
    assert!(note.contains("Check every answer"), "{note}");
    assert_eq!(seen["presses"], json!([sent("sign-in", json!({}))]));
    assert_eq!(seen["first"], "Ada", "the application page behind the wall was filled");

    // The wall opens on the chooser. Workday refuses the sign-in, so the account is created, with
    // the consent box ticked. A notice that shows for a moment is not taken for a stop.
    let (result, seen) = created;
    let note = result.unwrap().note.unwrap();
    assert!(
        note.starts_with(
            "Created your Workday account at this employer with the sign-in in your Keychain, \
             and ticked the consent box on its form. "
        ),
        "{note}"
    );
    let created = json!({ "verify": MADE_UP_PASSWORD, "consent": true });
    assert_eq!(
        seen["presses"],
        json!([sent("sign-in", json!({})), sent("create", created)])
    );
    assert_eq!(seen["first"], "Ada");

    // A form without a consent box.
    let (result, seen) = without_consent;
    let note = result.unwrap().note.unwrap();
    assert!(note.starts_with("Created your Workday account at this employer with the sign-in in your Keychain. "));
    assert_eq!(
        seen["presses"][1],
        sent("create", json!({ "verify": MADE_UP_PASSWORD, "consent": null }))
    );
}

/// The stops of the flow, against `WORKDAY_WALL`, the same RECONSTRUCTION: no stored sign-in, an
/// email address to verify, and refusals. Each fill presses Sign In at most once and Create
/// Account at most once, and no error holds the password.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME set to a Chrome for Testing binary"]
async fn a_reconstructed_workday_wall_stops_the_fill_after_one_try_of_each_kind() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let wall = serve(WORKDAY_WALL).await;
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let connection = tabs[0].connection;
    let sign_in = made_up_sign_in();
    let fill = |outcome| fill_behind_the_reconstructed_wall(&bridge, connection, &wall, outcome, &sign_in);
    let (no_sign_in, verify, unverified, refused, weak, invalid, echo, other) = tokio::join!(
        fill_behind_the_reconstructed_wall(&bridge, connection, &wall, "signin=ok", &NO_SIGN_IN),
        fill("signin=wrong&create=verify"),
        fill("signin=unverified"),
        fill("signin=wrong&create=exists"),
        fill("consent=1&signin=wrong&create=weak"),
        fill("signin=invalid"),
        fill("signin=echo&create=exists"),
        fill("start=other"),
    );
    let forms = |seen: &serde_json::Value| -> Vec<(String, bool)> {
        let press = |press: &serde_json::Value| (press["form"].as_str().unwrap().to_owned(), press["sent"] == true);
        seen["presses"].as_array().unwrap().iter().map(press).collect()
    };
    let (signed_in, created) = (("sign-in".to_owned(), true), ("create".to_owned(), true));
    let stopped = |result: Result<Report, FillError>| -> String {
        let error = result.expect_err("the fill stopped at the wall");
        let told = format!("{error}");
        assert!(matches!(error, FillError::SignIn(_)), "{error:?}");
        assert!(
            !format!("{error:?} {told}").contains("Made-up 1"),
            "an error holds the password: {told}"
        );
        told
    };

    // With no stored sign-in the fill stops as it always did, types nothing, and says how to store one.
    let (result, seen) = no_sign_in;
    let needed = result.unwrap_err();
    assert_eq!(
        needed,
        FillError::SignInNeeded {
            system: "Workday",
            service: "dev.maverick.workday"
        }
    );
    let told = needed.to_string();
    assert!(
        told.contains("`security add-generic-password -s dev.maverick.workday -a <email> -w`"),
        "{told}"
    );
    assert!(told.contains("type the password at the prompt"), "{told}");
    assert_eq!((forms(&seen), &seen["typed"]), (vec![], &json!("")));

    // Workday wants the new account's email address verified, and moves to its sign-in page.
    let (result, seen) = verify;
    let told = stopped(result);
    assert!(told.contains("sent an email to ada@example.com"), "{told}");
    assert!(told.contains("Open the email from Workday and verify"), "{told}");
    assert_eq!(forms(&seen), [signed_in.clone(), created.clone()]);
    assert_eq!(seen["path"], "/login");

    // The account exists and its email address is unverified. No account is created.
    let (result, seen) = unverified;
    let told = stopped(result);
    assert!(told.contains("sent an email to ada@example.com"), "{told}");
    assert!(told.contains("Open the email from Workday and verify"), "{told}");
    assert_eq!(
        forms(&seen),
        [signed_in.clone(), ("informationalBlurbButton".to_owned(), true)]
    );

    // Both are refused: a wrong password for an account that exists. Each was tried once.
    let (result, seen) = refused;
    let told = stopped(result);
    assert!(told.contains("Wrong email address or password."), "{told}");
    assert!(
        told.contains("An account with this email address exists already."),
        "{told}"
    );
    assert!(told.contains("tried each once"), "{told}");
    assert_eq!(forms(&seen), [signed_in.clone(), created.clone()]);

    // The employer's rules refuse the password before anything is sent.
    let (result, seen) = weak;
    let told = stopped(result);
    assert!(told.contains("The password must hold a made-up thing."), "{told}");
    assert_eq!(forms(&seen), [signed_in.clone(), ("create".to_owned(), false)]);

    // The sign-in form itself refuses what was typed. That says nothing about an account, so none is created.
    let (result, seen) = invalid;
    let told = stopped(result);
    assert!(
        told.contains("Enter a valid email address.") && told.contains("created no account"),
        "{told}"
    );
    assert_eq!(forms(&seen), [("sign-in".to_owned(), false)]);

    // Should Workday ever repeat the password in its own message, the message is dropped.
    let (result, seen) = echo;
    let told = stopped(result);
    assert!(told.contains("held the password, so it is left out"), "{told}");
    assert_eq!(forms(&seen), [signed_in, created]);

    // A form Maverick does not know gets no typing and no press.
    let (result, seen) = other;
    let told = stopped(result);
    assert!(told.contains("a sign-in page that Maverick does not know"), "{told}");
    assert_eq!((forms(&seen), &seen["typed"]), (vec![], &json!("")));
}

/// Proves, on a live posting, every step of the sign-in flow that comes BEFORE a press: the wall's
/// forms are brought up, a MADE-UP email and password are typed into them and read back, the
/// consent box is ticked, and a press would land on Workday's click filter.
/// It presses neither Sign In nor Create Account, so it tries no sign-in and creates no account,
/// and it never reads the Keychain. Set `MAVERICK_E2E_WORKDAY` to a posting's address.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME and MAVERICK_E2E_WORKDAY, and reaches a live site"]
async fn a_live_workday_wall_takes_a_made_up_sign_in_and_nothing_is_pressed() {
    let posting = std::env::var("MAVERICK_E2E_WORKDAY").expect("MAVERICK_E2E_WORKDAY");
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let answers: Answers = serde_json::from_value(json!({
        "name": "Ada Example",
        "email": "ada@example.com",
        "phone": "+1 415 555 0100",
        "resume": "/nowhere/Ada-Example-Resume.pdf",
    }))
    .unwrap();
    let page = Page::attach(bridge, &titled(&tabs, "First").unwrap()).await.unwrap();
    page.navigate(&posting).await.unwrap();
    let wall = workday::fill_with(&page, &answers, None, &NO_SIGN_IN).await;
    assert!(matches!(wall, Err(FillError::SignInNeeded { .. })), "{wall:?}");

    let rehearsal = workday::rehearse_wall(&page, &made_up_sign_in().unwrap())
        .await
        .unwrap();
    println!("consent box: {}", rehearsal.consented);
    assert_eq!(
        (rehearsal.create_press.as_str(), rehearsal.sign_in_press.as_str()),
        ("click_filter", "click_filter")
    );
    let seen = page
        .evaluate(
            r#"({
                path: location.pathname,
                title: document.querySelector('[data-automation-id="signInContent"] #authViewTitle')?.textContent,
                typed: [...document.querySelectorAll('[data-automation-id="signInContent"] input')].map((input) => input.value),
                hidden: document.querySelector('[data-automation-id="beecatcher"]')?.value ?? null,
                said: document.querySelectorAll('[data-automation-id="errorMessage"], [data-automation-id="alertMessage"], [data-automation-id="inputAlert"]').length,
            })"#,
        )
        .await
        .unwrap();
    println!("the wall has a field for robots: {}", !seen["hidden"].is_null());
    assert!(
        seen["path"].as_str().unwrap().ends_with("/apply/applyManually"),
        "the wall was not left"
    );
    assert_eq!(seen["title"], "Sign In");
    assert_eq!(seen["typed"], json!(["ada@example.com", MADE_UP_PASSWORD]));
    assert!(
        seen["hidden"].is_null() || seen["hidden"] == "",
        "nothing was typed into the field for robots"
    );
    assert_eq!(seen["said"], 0, "nothing was sent, so Workday said nothing");
}

/// A few employers show a Workday application without an account. This fills the first page of
/// one with made-up answers and prints what happened to each field. It uploads nothing, never
/// clicks "Save and Continue" and never submits, so the employer receives no application.
/// Set `MAVERICK_E2E_WORKDAY_OPEN` to such a posting's address.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME and MAVERICK_E2E_WORKDAY_OPEN, and reaches a live site"]
async fn a_live_workday_page_that_needs_no_account_is_filled_and_not_left() {
    let posting = std::env::var("MAVERICK_E2E_WORKDAY_OPEN").expect("MAVERICK_E2E_WORKDAY_OPEN");
    let Running {
        bridge,
        mut states,
        scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let answers: Answers = serde_json::from_value(json!({
        "name": "Ada Example",
        "email": "ada@example.com",
        "phone": "+1 415 555 0100",
        "resume": "/nowhere/Ada-Example-Resume.pdf",
        "rules": [
            { "any": ["first name"], "answer": "Ada" },
            { "any": ["last name"], "answer": "Example" },
            { "any": ["address line 1"], "answer": "1 Example Street" },
            { "any": ["city"], "answer": "Springfield" },
            { "any": ["postal code"], "answer": "62701" },
            { "any": ["state"], "answer": "Illinois" },
            { "any": ["previously employed", "previously worked", "worked for"], "answer": "no" },
            { "any": ["preferred name"], "answer": "no" },
        ],
    }))
    .unwrap();

    let page = Page::attach(bridge, &titled(&tabs, "First").unwrap()).await.unwrap();
    page.navigate(&posting).await.unwrap();
    let captures = scratch.path().join("captures");
    let fill = || workday::fill_with(&page, &answers, Some(&captures), &NO_SIGN_IN);
    let outcomes = fill().await.unwrap().outcomes;
    for outcome in &outcomes {
        let required = if outcome.required { "required" } else { "optional" };
        match &outcome.result {
            FieldResult::Filled { shown, .. } => println!("filled  ({required}) {}: {shown}", outcome.title),
            FieldResult::Left(why) => println!("left    ({required}) {}: {why}", outcome.title),
            FieldResult::Failed(problem) => println!("FAILED  ({required}) {}: {problem}", outcome.title),
        }
    }
    let failed = outcomes
        .iter()
        .filter(|outcome| matches!(outcome.result, FieldResult::Failed(_)))
        .count();
    assert_eq!(failed, 0, "every field with an answer was entered");
    let filled = |outcomes: &[Outcome]| -> Vec<Outcome> {
        let entered = |outcome: &&Outcome| matches!(outcome.result, FieldResult::Filled { .. });
        outcomes.iter().filter(entered).cloned().collect()
    };
    assert!(
        filled(&outcomes).len() >= 3,
        "the name, the email and the phone number went in"
    );

    // A second run finds the answers in place and changes none of them.
    assert_eq!(filled(&fill().await.unwrap().outcomes), filled(&outcomes));
    let seen = page
        .evaluate(
            r#"({
                path: location.pathname,
                open: document.querySelectorAll('button[aria-expanded="true"]').length,
                errors: document.querySelectorAll('[data-automation-id="errorHeading"]').length,
            })"#,
        )
        .await
        .unwrap();
    assert!(
        seen["path"].as_str().unwrap().ends_with("/apply/applyManually"),
        "the page was not left"
    );
    assert_eq!(seen["open"], 0, "no list was left open");
    assert_eq!(seen["errors"], 0, "the page was not sent for checking");
    // The second capture was taken with the answers on the page, and holds none of them.
    for file in fs::read_dir(&captures).unwrap() {
        let capture = fs::read_to_string(file.unwrap().path()).unwrap();
        for private in ["Ada", "ada@example.com", "555", "1 Example Street", "62701"] {
            assert!(!capture.contains(private), "a capture holds {private:?}");
        }
    }
}

/// 1.5.0 opened the Degree list to read its options, and then never found the answer in it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn greenhouse_lists_take_the_saved_education_at_the_first_try() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let page = Page::attach(bridge, &titled(&tabs, "First").unwrap()).await.unwrap();
    let url = serve(include_str!("greenhouse_lists.html")).await;
    let answers: Answers = serde_json::from_value(json!({
        "name": "Ada Example",
        "email": "ada@example.com",
        "phone": "+1 415 555 0100",
        "resume": "/nowhere/Ada.pdf",
        "education": [{
            "school": "Example State University",
            "degree": "Master of Science",
            "field": "Computer Science",
        }],
    }))
    .unwrap();
    page.navigate(&url).await.unwrap();
    let report = greenhouse::fill_open(&page, &answers).await.unwrap();
    assert_eq!(report.first_try_failures, [], "{report:?}");
    let shown = "[...document.querySelectorAll('.select__single-value')].map((value) => value.textContent)";
    assert_eq!(
        page.evaluate(shown).await.unwrap(),
        json!(["Example State University", "Master's Degree", "Computer Science"])
    );
    assert_eq!(page.evaluate("window.sent ?? false").await.unwrap(), false);
}

/// Fills a live Greenhouse form with made-up answers and prints what happened to each field.
/// It uploads a blank PDF and never submits. Set `MAVERICK_E2E_GREENHOUSE` to a posting's address.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME and MAVERICK_E2E_GREENHOUSE, and reaches a live site"]
async fn a_live_greenhouse_form_is_filled_and_not_submitted() {
    let posting = std::env::var("MAVERICK_E2E_GREENHOUSE").expect("MAVERICK_E2E_GREENHOUSE");
    let system = System::of(&posting).expect("MAVERICK_E2E_GREENHOUSE holds a posting's address");
    assert_eq!(system, System::Greenhouse);
    let Running {
        bridge,
        mut states,
        scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;

    let resume = scratch.path().join("Ada-Example-Resume.pdf");
    fs::write(&resume, BLANK_PDF).unwrap();
    let answers: Answers = serde_json::from_value(json!({
        "name": "Ada Example",
        "email": "ada@example.com",
        "phone": "+1 415 555 0100",
        "resume": resume,
        "location": "Springfield, Illinois",
        "education": [{
            "school": "San Jose State University",
            "degree": "Master of Science",
            "field": "Computer Science",
            "from": "2025-08",
            "to": "2027-05",
        }],
        "rules": [
            { "any": ["linkedin"], "answer": "https://www.linkedin.com/in/ada-example" },
            { "any": ["start date", "when can you start"], "answer": "2027-01-18" },
            { "any": ["how did you hear"], "answer": "LinkedIn" },
            { "any": ["relocat"], "answer": "yes" },
        ],
        "facts": [
            "Lives in Springfield, Illinois, United States, in the Central time zone.",
            "Citizen of Canada. Authorized to work in the United States today.",
            "Will need employer visa sponsorship in the future.",
            "Can work in an office five days a week.",
            "Current job: Software Engineer at Example Robotics.",
        ],
        "disclosures": [
            "The applicant chooses to disclose gender: woman. Not transgender.",
            "The applicant chooses to disclose race or ethnicity: Asian (Indian), which is South Asian. Not Hispanic or Latino.",
            "The applicant chooses to disclose veteran status: not a veteran, and not a protected veteran.",
            "The applicant chooses to disclose disability: no disability, and no history of one.",
            "The applicant chooses to disclose sexual orientation: straight.",
        ],
        "background": [
            "Ada Example. Software Engineer at Example Robotics, 2023 to present.",
            "Built a job queue in Rust that cut nightly batch time from 6 hours to 40 minutes.",
            "Shipped a retrieval feature for support agents with reranking, judged on a held-out set of 300 tickets.",
        ],
    }))
    .unwrap();

    // The app fills an approved posting in a tab it opens in the background.
    let tab = background_tab(&bridge, tabs[0].connection).await;
    let page = Page::attach(bridge.clone(), &tab).await.unwrap();
    // The app opens the form's address, whatever shape the posting's link had.
    page.navigate(&system.form_address(&posting).unwrap()).await.unwrap();
    let report = system.fill(&page, &answers).await.unwrap();
    assert_eq!(report.model_problem, None);
    let outcomes = report.outcomes;
    print_outcomes(&outcomes);
    let failed = outcomes
        .iter()
        .filter(|outcome| matches!(outcome.result, FieldResult::Failed(_)))
        .count();
    assert_eq!(failed, 0, "every field with an answer was entered");
    let filled_by_standard = |title: &str| {
        outcomes.iter().any(|outcome| {
            let by_standard = matches!(
                &outcome.result,
                FieldResult::Filled {
                    by: Source::StandardAnswer,
                    ..
                }
            );
            by_standard && outcome.title == title
        })
    };
    assert!(
        filled_by_standard("First Name") && filled_by_standard("Last Name") && filled_by_standard("Email"),
        "the fields every Greenhouse form has were filled"
    );
    // The model tries a failed entry again, which can hide that the first one never works.
    assert_eq!(
        report.first_try_failures,
        [],
        "every saved answer went in at the first try"
    );

    // The extension can look at the page without the debugger. The form is there and unsent.
    let has = |selector: &str| {
        let check = Command::HasElement {
            tab_id: tab.tab.id,
            selector: selector.to_owned(),
        };
        let bridge = bridge.clone();
        async move { bridge.request(tab.connection, &check).await.unwrap() }
    };
    assert_eq!(has("#application-form .application--submit button").await, true);
    assert_eq!(has(system.submitted()).await, false);

    // A second run finds the standard answers already in place and changes none of them.
    let again = system.fill(&page, &answers).await.unwrap().outcomes;
    let standard = |outcomes: &[Outcome]| -> Vec<Outcome> {
        let by_standard = |outcome: &&Outcome| {
            matches!(
                &outcome.result,
                FieldResult::Filled {
                    by: Source::StandardAnswer,
                    ..
                }
            )
        };
        let mut standard: Vec<Outcome> = outcomes.iter().filter(by_standard).cloned().collect();
        // The page takes the file input away once it holds the resume, so a second run lists it last.
        standard.sort_by(|one, other| one.path.cmp(&other.path));
        standard
    };
    // A question the page added is not asked again once it holds an answer.
    let mut before = standard(&outcomes);
    before.retain(|outcome| again.iter().any(|now| now.title == outcome.title));
    assert_eq!(standard(&again), before);
    // A list refuses an option it already holds, so a second pick of one would show up here.
    let failed_again: Vec<&Outcome> = again
        .iter()
        .filter(|outcome| matches!(outcome.result, FieldResult::Failed(_)))
        .collect();
    assert_eq!(failed_again, Vec::<&Outcome>::new());
    assert_eq!(
        greenhouse::form_address(page.evaluate("location.href").await.unwrap().as_str().unwrap()),
        system.form_address(&posting),
        "the tab is still on the form"
    );
    assert!(system.shows_submit(&page).await.unwrap(), "one Submit button");
    assert_eq!(has(system.submitted()).await, false, "the form was not submitted");
}

/// The extension waits a minute here. `quick_extension` makes that a second.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn a_waiting_form_is_unloaded_and_loads_again_when_maverick_drives_it() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let connection = connected(&bridge).await;
    let url = serve(FORM).await;
    let mut tab = background_tab(&bridge, connection).await;
    tab.tab.url = url.clone();
    let page = Page::attach(bridge.clone(), &tab).await.unwrap();
    page.navigate(&url).await.unwrap();
    page.detach().await.unwrap();
    let wait = Command::WaitForInput {
        tab_id: tab.tab.id,
        minutes: 1,
        refill: true,
    };
    bridge.request(connection, &wait).await.unwrap();
    let as_listed = |unloaded| {
        let id = tab.tab.id;
        move |state: &BrowserState| {
            matches!(state, BrowserState::Connected { tabs }
                if tabs.iter().any(|held| held.tab.id == id && held.tab.unloaded == unloaded))
        }
    };
    timeout(
        Duration::from_secs(120),
        states.wait_for(as_listed(Some(Unloaded::Untouched))),
    )
    .await
    .expect("the form is unloaded")
    .unwrap();

    let page = Page::attach(bridge.clone(), &tab).await.unwrap();
    page.navigate(&url).await.unwrap();
    // The spinner may stand before the title while Maverick drives the tab.
    let title = page.evaluate("document.title").await.unwrap();
    assert!(title.as_str().unwrap().ends_with("Form"), "{title}");
    timeout(Duration::from_secs(5), states.wait_for(as_listed(None)))
        .await
        .expect("the tab is back")
        .unwrap();
    page.detach().await.unwrap();
}

/// Opens `url` in a new background tab, so that cases in one Chrome can run at the same time.
async fn open_page(bridge: &Arc<Bridge>, connection: bridge::ConnectionId, url: &str) -> Page {
    let tab = background_tab(bridge, connection).await;
    let page = Page::attach(bridge.clone(), &tab).await.unwrap();
    page.navigate(url).await.unwrap();
    page
}

/// Opens an empty tab behind the one on screen, as the app does for an approved posting.
async fn background_tab(bridge: &Bridge, connection: bridge::ConnectionId) -> Tab {
    let blank = Command::OpenTab {
        url: "about:blank".into(),
        active: false,
    };
    // A browser refuses to open a tab while the user drags one, so the request is tried again.
    let mut opened = bridge.request(connection, &blank).await;
    for _ in 0..20 {
        if opened.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        opened = bridge.request(connection, &blank).await;
    }
    let opened = opened.unwrap();
    let number = |key: &str| i32::try_from(opened[key].as_i64().unwrap()).unwrap();
    Tab {
        connection,
        tab: bridge::BrowserTab {
            id: number("id"),
            window_id: number("windowId"),
            title: String::new(),
            url: String::new(),
            active: false,
            unloaded: None,
        },
    }
}

/// Prints what a fill did to each field.
/// Fills a live Eightfold application that needs no account, with made-up answers. It uploads a
/// blank PDF, accepts the site's privacy agreement for it, and never submits. Set
/// `MAVERICK_E2E_EIGHTFOLD` to a posting's address on such a site.
#[tokio::test]
#[ignore = "needs MAVERICK_E2E_CHROME and MAVERICK_E2E_EIGHTFOLD, and reaches a live site"]
async fn a_live_eightfold_form_is_filled_and_not_submitted() {
    let posting = std::env::var("MAVERICK_E2E_EIGHTFOLD").expect("MAVERICK_E2E_EIGHTFOLD");
    let system = System::of(&posting).expect("MAVERICK_E2E_EIGHTFOLD holds a posting's address");
    assert_eq!(system, System::Eightfold);
    let Running {
        bridge,
        mut states,
        scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;

    let resume = scratch.path().join("Ada-Example-Resume.pdf");
    fs::write(&resume, BLANK_PDF).unwrap();
    let answers: Answers = serde_json::from_value(json!({
        "name": "Ada Example",
        "email": "ada@example.com",
        "phone": "+1 415 555 0100",
        "resume": resume,
        "address": {
            "street": "1 Example Way", "city": "Springfield", "region": "Illinois",
            "postal_code": "62701", "country": "United States of America",
        },
        "facts": [
            "Lives in Springfield, Illinois, United States.",
            "Citizen of Canada. Authorized to work in the United States today on a student visa's training period.",
            "Will need employer visa sponsorship in the future.",
            "Is over 18. Has never worked for this company or for a company it owns. Has no relatives working there.",
        ],
        "disclosures": ["Gender: woman.", "Ethnicity: prefers not to say.", "Not a protected veteran."],
    }))
    .unwrap();

    let tab = background_tab(&bridge, tabs[0].connection).await;
    let page = Page::attach(bridge.clone(), &tab).await.unwrap();
    page.navigate(&system.posting_address(&posting).unwrap()).await.unwrap();
    let report = system.fill(&page, &answers).await.unwrap();
    println!("note: {:?}\nmodel problem: {:?}", report.note, report.model_problem);
    let outcomes = report.outcomes;
    print_outcomes(&outcomes);
    let failed: Vec<&Outcome> = outcomes
        .iter()
        .filter(|outcome| matches!(outcome.result, FieldResult::Failed(_)))
        .collect();
    assert_eq!(failed, Vec::<&Outcome>::new(), "every field with an answer was entered");
    let filled = |title: &str| {
        outcomes
            .iter()
            .any(|outcome| outcome.title == title && matches!(outcome.result, FieldResult::Filled { .. }))
    };
    assert!(filled("Email") && filled("Phone"), "the contact fields were filled");
    assert!(
        report.note.as_deref().unwrap_or_default().contains("privacy agreement"),
        "the privacy agreement for the resume was accepted and reported"
    );

    let submitted = format!(
        "!!document.querySelector({})",
        serde_json::to_string(system.submitted()).unwrap()
    );
    assert_eq!(page.evaluate(&submitted).await.unwrap(), false);
    let address = page.evaluate("location.href").await.unwrap();
    assert!(
        address.as_str().unwrap().contains("/careers/apply"),
        "the tab is still on the application"
    );
}

/// A company's own application: a job page, a form behind Apply, and a last page whose button says
/// Finish. The form shows its two steps. It keeps the ids of the buttons pressed in `window.pressed`.
const COMPANY_SITE: &str = r##"<!doctype html>
<title>Backend Engineer - Example Co</title>
<style> .options { border: 1px solid } .options div { padding: 4px } </style>
<main id="job">
  <h1>Backend Engineer</h1>
  <p>If this position has been filled, see our other openings.</p>
  <button id="apply" type="button">Apply for this position</button>
</main>
<main id="form" hidden>
  <h1>Your details</h1>
  <ol class="steps"><li aria-current="step">Your details</li><li>Review</li></ol>
  <p><label for="first">First name *</label> <input id="first" required></p>
  <div data-field-path="other"><div role="option" onclick="pressed.push('unrelated')">Springfield, IL</div></div>
  <p><label for="place">Location</label> <input id="place" autocomplete="off" aria-controls="places"></p>
  <p><label for="phone">Phone</label><input id="phone" type="tel" required
     oninput="this.value=this.value.replace(/[^0-9]/g,'').slice(-10)">
     <button type="button" aria-label="Change country for phone number, currently selected United States (+1)">+1</button></p>
  <div id="places" class="options" role="listbox" hidden>
    <div role="option">Springfield, MO, USA</div>
    <div role="option">Springfield, IL, USA</div>
  </div>
  <div><label id="country-label">Country *</label>
    <div><button id="country" type="button" aria-haspopup="listbox" aria-expanded="false" aria-labelledby="country-label">Select…</button></div>
  </div>
  <div id="countries" class="options" hidden>
    <div class="option">Australia</div><div class="option">United States</div>
  </div>
  <p><label for="now">Current position</label> <input id="now"></p>
  <iframe id="check" src="http://127.0.0.1:1/challenges.cloudflare.com/turnstile" width="300" height="65"></iframe>
  <p><button id="next" type="button">Next</button></p>
</main>
<main id="review" hidden>
  <h1>Check your answers</h1>
  <ol class="steps"><li>Your details</li><li aria-current="step">Review</li></ol>
  <button id="finish" type="button">Finish</button>
</main>
<script>
  window.pressed = [];
  const $ = (id) => document.getElementById(id);
  const show = (id) => ["job", "form", "review"].forEach((page) => { $(page).hidden = page !== id; });
  document.addEventListener("click", (event) => {
    const button = event.target.closest("button");
    if (button) pressed.push(button.id);
  });
  $("apply").onclick = () => show("form");
  $("next").onclick = () => show("review");
  $("place").oninput = () => { $("places").hidden = false; };
  $("places").onclick = (event) => {
    if (event.target.matches("[role=option]")) { $("place").value = event.target.textContent; $("places").hidden = true; }
  };
  document.addEventListener("keydown", (event) => { if (event.key === "Escape") $("countries").hidden = true; });
  $("country").onclick = () => { $("countries").hidden = !$("countries").hidden; };
  $("countries").onclick = (event) => {
    if (event.target.matches(".option")) { $("country").textContent = event.target.textContent; $("countries").hidden = true; }
  };
</script>
"##;

/// Asks for the one button on the screen, as a model that ignores its instructions would.
struct PressTheButton;

impl ScreenDecider for PressTheButton {
    async fn decide(&self, snapshot: &Snapshot, _: bool, _: &Answers) -> Result<ScreenAction, String> {
        let button = snapshot.buttons.last().ok_or("no button on the screen")?;
        Ok(ScreenAction::Click {
            button_id: button.id.clone(),
            reason: "go on".into(),
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn a_company_site_is_filled_to_its_last_page_and_finish_is_never_pressed() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let tab = background_tab(&bridge, tabs[0].connection).await;
    let page = Page::attach(bridge.clone(), &tab).await.unwrap();
    page.navigate(&serve(COMPANY_SITE).await).await.unwrap();
    let answers: Answers = serde_json::from_value(json!({
        "name": "Ada Example", "email": "ada@example.com", "phone": "+1 415 555 0100", "resume": "/unused.pdf",
        "location": "Springfield, IL",
        "address": {
            "street": "1 Example Way", "city": "Springfield", "region": "Illinois",
            "postal_code": "62701", "country": "United States of America",
        },
    }))
    .unwrap();

    let (system, report) = generic::fill_with(&page, &answers, &PressTheButton).await.unwrap();
    print_outcomes(&report.outcomes);
    assert_eq!(system, System::Generic);
    assert!(
        matches!(&report.end, End::Stopped(why) if why.contains("Finish")),
        "{:?}",
        report.end
    );
    let held = page
        .evaluate("[first.value, place.value, country.textContent, now.value, phone.value]")
        .await
        .unwrap();
    assert_eq!(
        held,
        json!(["Ada", "Springfield, IL, USA", "United States", "", "4155550100"])
    );
    let mut pressed: Vec<String> = serde_json::from_value(page.evaluate("pressed").await.unwrap()).unwrap();
    pressed.retain(|button| button != "country");
    assert_eq!(pressed, ["apply", "next"]);
}

/// An application built from its address: `?steps=<names split by |>&listed=<0 or 1>&button=<words>`.
/// Each step asks one question, but a step named Review asks none. With `listed=1` each step shows
/// the list of steps with its own marked. Every step has one button with the same words, and the
/// last step's button sends the application. It keeps the buttons pressed in `window.pressed` and
/// sets `window.sent` once the application is sent.
const STEPPED_SITE: &str = r##"<!doctype html>
<title>Apply - Example Co</title>
<body>
<script>
  const asked = new URLSearchParams(location.search);
  const names = asked.get("steps").split("|");
  const QUESTIONS = ["First name", "Last name", "Email"];
  window.pressed = [];
  window.sent = false;
  const show = (at) => {
    const list = asked.get("listed") === "1"
      ? `<ol class="steps">${names.map((name, i) => `<li${i === at ? ' aria-current="step"' : ""}>${name}</li>`).join("")}</ol>`
      : "";
    const question = /review/i.test(names[at])
      ? ""
      : `<p><label for="q${at}">${QUESTIONS[at]} *</label> <input id="q${at}" required></p>`;
    const label = (at + 1 === names.length && asked.get("final")) || asked.get("button");
    document.body.innerHTML =
      `<main><h1>${names[at]}</h1>${list}${question}<button id="go${at}" type="button">${label}</button></main>`;
    document.getElementById(`go${at}`).onclick = () => {
      pressed.push(`go${at}`);
      if (asked.has("reject") && at === 0 && (pressed.length === 1 || asked.has("always"))) {
        const input = document.getElementById("q0");
        input.value = "";
        input.setCustomValidity("Enter your first name again");
        input.oninput = () => input.setCustomValidity("");
        return;
      }
      if (at + 1 < names.length) return show(at + 1);
      sent = true;
      document.body.innerHTML = "<main><h1>Thank you for applying!</h1></main>";
    };
  };
  show(0);
</script>
"##;

/// Fills `STEPPED_SITE` as asked for in `query`, with a model that always asks for the button.
/// Gives how the fill ended, the buttons pressed, and whether the application was sent.
async fn fill_stepped_site(query: &str) -> (End, Vec<String>, bool) {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let tab = background_tab(&bridge, tabs[0].connection).await;
    let page = Page::attach(bridge.clone(), &tab).await.unwrap();
    page.navigate(&format!("{}?{query}", serve(STEPPED_SITE).await))
        .await
        .unwrap();
    let answers: Answers = serde_json::from_value(json!({
        "name": "Ada Example", "email": "ada@example.com", "phone": "+1 415 555 0100", "resume": "/unused.pdf",
    }))
    .unwrap();

    let (system, mut report) = generic::fill_with(&page, &answers, &PressTheButton).await.unwrap();
    if query.contains("&final=") {
        assert_eq!(report.end, End::Review);
        assert_eq!(page.evaluate("sent").await.unwrap(), false);
        assert_eq!(
            system
                .submit_completed(&page, &answers, &mut report, &AtomicBool::new(true))
                .await
                .unwrap(),
            Sent::Confirmed
        );
    }
    print_outcomes(&report.outcomes);
    assert_eq!(system, System::Generic);
    let pressed = serde_json::from_value(page.evaluate("pressed").await.unwrap()).unwrap();
    let sent = page.evaluate("sent").await.unwrap() == true;
    (report.end, pressed, sent)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn a_rejected_continue_repairs_only_the_lost_answer_and_retries_once() {
    let query = "steps=Details|Review&listed=1&button=Next&reject";
    let always = format!("{query}&always");
    let (once, always) = tokio::join!(fill_stepped_site(query), fill_stepped_site(&always));
    let (end, pressed, sent) = once;
    assert!(matches!(end, End::Stopped(why) if why.contains("last step")));
    assert_eq!(pressed, ["go0", "go0"]);
    assert!(!sent);
    let (end, pressed, sent) = always;
    assert!(matches!(end, End::Stopped(_)));
    assert_eq!(pressed, ["go0", "go0"]);
    assert!(!sent);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn a_one_page_form_whose_continue_sends_is_filled_and_not_sent() {
    let (end, pressed, sent) = fill_stepped_site("steps=Your%20details&listed=0&button=Continue").await;

    assert!(!sent, "the application was sent");
    assert_eq!(pressed, Vec::<String>::new());
    assert!(
        matches!(&end, End::Stopped(why) if why.contains("\"Continue\"") && why.contains("last step")),
        "{end:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn next_is_pressed_up_to_the_review_the_steps_name_and_not_on_it() {
    let (end, pressed, sent) =
        fill_stepped_site("steps=Your%20details%7CQuestions%7CReview&listed=1&button=Next").await;

    assert!(!sent, "the application was sent");
    assert_eq!(pressed, ["go0", "go1"]);
    assert!(
        matches!(&end, End::Stopped(why) if why.contains("\"Next\"") && why.contains("last step")),
        "{end:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn next_is_not_pressed_when_the_page_names_no_review_later() {
    // No list of steps at all, and a list whose later step is not a review.
    let queries = [
        "steps=Your%20details%7CQuestions&listed=0&button=Next",
        "steps=Your%20details%7CQuestions&listed=1&button=Next",
    ];
    let (first, second) = tokio::join!(fill_stepped_site(queries[0]), fill_stepped_site(queries[1]));
    for (query, (end, pressed, sent)) in queries.into_iter().zip([first, second]) {
        assert!(!sent, "the application was sent: {query}");
        assert_eq!(pressed, Vec::<String>::new(), "{query}");
        assert!(
            matches!(&end, End::Stopped(why) if why.contains("\"Next\"") && why.contains("last step")),
            "{query}: {end:?}"
        );
    }
}

/// Fills a live application on a site with no tailored module, with made-up answers. It uploads a
/// blank PDF and never submits. Set `MAVERICK_E2E_GENERIC` to a posting's address on such a site.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME and MAVERICK_E2E_GENERIC, and reaches a live site"]
async fn a_live_company_site_form_is_filled_and_not_submitted() {
    let posting = std::env::var("MAVERICK_E2E_GENERIC").expect("MAVERICK_E2E_GENERIC");
    let system = System::of(&posting).expect("MAVERICK_E2E_GENERIC holds a posting's address");
    assert_eq!(system, System::Generic);
    let Running {
        bridge,
        mut states,
        scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;

    let resume = scratch.path().join("Ada-Example-Resume.pdf");
    fs::write(&resume, BLANK_PDF).unwrap();
    let answers: Answers = serde_json::from_value(json!({
        "name": "Ada Example",
        "email": "ada@example.com",
        "phone": "+1 415 555 0100",
        "resume": resume,
        "address": {
            "street": "1 Example Way", "city": "Springfield", "region": "Illinois",
            "postal_code": "62701", "country": "United States of America",
        },
        "facts": [
            "Lives in Springfield, Illinois, United States.",
            "Citizen of Canada. Authorized to work in the United States today on a student visa's training period.",
            "Will need employer visa sponsorship in the future.",
            "Is over 18. Has never worked for this company or for a company it owns. Has no relatives working there.",
        ],
        "disclosures": ["Gender: woman.", "Ethnicity: prefers not to say.", "Not a protected veteran."],
    }))
    .unwrap();

    let tab = background_tab(&bridge, tabs[0].connection).await;
    let page = Page::attach(bridge.clone(), &tab).await.unwrap();
    let start = system.posting_address(&posting).unwrap();
    page.navigate(&start).await.unwrap();
    let (ran, report) = system
        .fill_resolved(&page, &answers, &std::sync::atomic::AtomicBool::new(false))
        .await
        .unwrap();
    println!(
        "system: {}\nend: {:?}\nnote: {:?}\nmodel problem: {:?}",
        ran.name(),
        report.end,
        report.note,
        report.model_problem
    );
    print_outcomes(&report.outcomes);

    let now = page
        .evaluate("({ url: location.href, title: document.title })")
        .await
        .unwrap();
    println!("stopped on: {} ({})", now["url"], now["title"]);
    assert!(
        !maverick_core::generic::looks_submitted(
            &start,
            "",
            now["url"].as_str().unwrap(),
            now["title"].as_str().unwrap()
        ),
        "the tab does not show a confirmation"
    );
}

/// Fills each live posting in a list and writes one JSON line per posting: the system, how long
/// the page took to open, how long the fill took, and what happened to every field.
/// Setting MAVERICK_E2E_SURVEY_SUBMIT to any value enables real submissions.
///
/// `MAVERICK_E2E_SURVEY` names a file with one posting address per line.
/// `MAVERICK_E2E_SURVEY_OUT` names the file to append to.
/// `MAVERICK_E2E_SURVEY_ANSWERS` names an answers file.
/// `MAVERICK_E2E_SURVEY_RESUME` names the resume to send in place of the one the store picks.
/// `MAVERICK_E2E_SURVEY_MOST` stops the run after that many postings that were not closed.
/// `MAVERICK_E2E_SURVEY_AT_ONCE` is how many postings are filled at the same time, 1 when unset.
/// `MAVERICK_E2E_SURVEY_SHOTS` names a folder for pictures of each form as the fill left it.
/// `MAVERICK_E2E_SURVEY_REAL`, when set, drives the user's own browser through the app's socket
/// instead of a Chrome for Testing. The app must not be running, and the answers must be the
/// user's own, because a site may be signed in as the user.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_SURVEY, and reaches live sites"]
async fn a_list_of_live_postings_is_filled_and_timed_and_not_submitted() {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name}"));
    let list = fs::read_to_string(var("MAVERICK_E2E_SURVEY")).unwrap();
    let out = Arc::new(var("MAVERICK_E2E_SURVEY_OUT"));
    let answers_file = PathBuf::from(var("MAVERICK_E2E_SURVEY_ANSWERS"));
    let answers = Arc::new(Answers::load_with_voice(&answers_file).unwrap());
    // Beside the user's own answers sits the store, where the resume for each posting is picked.
    let database = Some(answers_file.with_file_name("maverick.db")).filter(|database| database.is_file());
    let number = |name: &str| std::env::var(name).ok().and_then(|number| number.parse::<usize>().ok());
    let most = number("MAVERICK_E2E_SURVEY_MOST").unwrap_or(usize::MAX);
    let at_once = number("MAVERICK_E2E_SURVEY_AT_ONCE").unwrap_or(1);
    assert!(
        at_once > 0 && most > 0 && !list.trim().is_empty(),
        "no postings to survey"
    );

    let (bridge, _running) = if std::env::var_os("MAVERICK_E2E_SURVEY_REAL").is_some() {
        let socket = maverick_core::socket_path().unwrap();
        let _ = fs::remove_file(&socket);
        let bridge = Bridge::new();
        tokio::spawn(bridge.clone().serve(bridge::bind(&socket).unwrap()));
        (bridge, None)
    } else {
        let mut running = launch("data:text/html,<title>First</title>");
        wait_for(&mut running.states, "the tab listed", |tabs| {
            titled(tabs, "First").is_some()
        })
        .await;
        (running.bridge.clone(), Some(running))
    };

    let waiting: VecDeque<String> = list
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    let waiting = Arc::new(Mutex::new(waiting));
    let open = Arc::new(AtomicUsize::new(0));
    let mut workers = Vec::new();
    for _ in 0..at_once {
        let database = database.clone();
        let (bridge, waiting, open, out, answers) = (
            bridge.clone(),
            waiting.clone(),
            open.clone(),
            out.clone(),
            answers.clone(),
        );
        workers.push(tokio::spawn(async move {
            loop {
                if open.load(Ordering::SeqCst) >= most {
                    break;
                }
                let Some(posting) = waiting.lock().unwrap().pop_front() else {
                    break;
                };
                let answers = match (std::env::var("MAVERICK_E2E_SURVEY_RESUME"), &database) {
                    (Ok(resume), _) => {
                        maverick_core::resumes::with_resume((*answers).clone(), PathBuf::from(resume)).unwrap()
                    }
                    (Err(_), Some(database)) => {
                        maverick_core::resumes::answers_for(database, &posting, (*answers).clone()).unwrap()
                    }
                    (Err(_), None) => (*answers).clone(),
                };
                // The extension reconnects at times, so each posting takes the connection of now.
                let connection = connected(&bridge).await;
                let line = survey_one(&bridge, connection, &posting, &answers).await;
                if std::env::var_os("MAVERICK_E2E_SURVEY_SUBMIT").is_none() {
                    assert!(line.get("sent").is_none(), "unexpected submission on {posting}");
                }
                if line["sent"] == "confirmed"
                    && let Some(database) = &database
                {
                    let mut store = maverick_core::store::Store::open(database).unwrap();
                    // Matched as the app does, so a tracking link and a company page count as the posting.
                    let own = maverick_core::platform::application_key(&posting);
                    let same = |address: &str| maverick_core::platform::application_key(address) == own;
                    let known: Vec<_> = store
                        .postings()
                        .unwrap()
                        .into_iter()
                        .filter(|known| same(&known.link) || same(&maverick_core::platform::address_of(known)))
                        .collect();
                    let (title, link) = known.first().map_or((posting.as_str(), posting.as_str()), |known| {
                        (known.title.as_str(), known.link.as_str())
                    });
                    let sent = maverick_core::jobs::Application::submitted_today(title, link);
                    let links: Vec<String> = known.iter().map(|known| known.link.clone()).collect();
                    store.record_application(&links, &sent).unwrap();
                }
                if line.get("closed").is_none() {
                    open.fetch_add(1, Ordering::SeqCst);
                }
                println!(
                    "{} {:.0}s {posting}",
                    line["system"].as_str().unwrap_or("?"),
                    line["fill_seconds"].as_f64().unwrap_or_default()
                );
                use std::io::Write as _;
                let mut file = fs::OpenOptions::new().create(true).append(true).open(&*out).unwrap();
                writeln!(file, "{line}").unwrap();
            }
        }));
    }
    for worker in workers {
        worker.await.unwrap();
    }
}

/// The browser's connection, once it has held for two seconds.
async fn connected(bridge: &Bridge) -> bridge::ConnectionId {
    let states = bridge.subscribe();
    let now = || match &*states.borrow() {
        BrowserState::Connected { tabs } => tabs.first().map(|tab| tab.connection),
        _ => None,
    };
    loop {
        let first = now();
        tokio::time::sleep(Duration::from_secs(2)).await;
        if let Some(connection) = first.filter(|_| now() == first) {
            return connection;
        }
    }
}

/// One submit shows at a time, as in the app.
static SUBMIT_TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Opens one posting in a background tab, fills it, closes the tab and says what happened.
/// With `MAVERICK_E2E_SURVEY_SUBMIT` set, a form with nothing held for the user is submitted.
async fn survey_one(
    bridge: &Arc<Bridge>,
    connection: bridge::ConnectionId,
    posting: &str,
    answers: &Answers,
) -> serde_json::Value {
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    let wait = Duration::from_secs(300);
    let mut line = json!({ "posting": posting });
    let approved = AtomicBool::new(std::env::var_os("MAVERICK_E2E_SURVEY_SUBMIT").is_some());
    let mut submit = None;
    let Some(system) = System::of(posting) else {
        line["error"] = json!("not a posting Maverick can fill");
        return line;
    };
    line["system"] = json!(system.name());
    let start = system
        .form_address(posting)
        .or_else(|| system.posting_address(posting))
        .unwrap_or_else(|| posting.to_owned());
    let tab = background_tab(bridge, connection).await;
    let page = match Page::attach(bridge.clone(), &tab).await {
        Ok(page) => page,
        Err(error) => {
            line["error"] = json!(format!("attach: {error}"));
            return line;
        }
    };
    // `MAVERICK_E2E_SURVEY_ADD` puts a question with an unfamiliar control into the live form, which
    // must stop the fill by name, and afterwards an ordinary one, which must be found missing.
    let add = std::env::var_os("MAVERICK_E2E_SURVEY_ADD").is_some();
    if add {
        let kinds = [
            "<canvas width=300 height=80></canvas>",
            "<span style='cursor:pointer'>★</span><span style='cursor:pointer'>★</span>",
            "<img width=20 height=20 alt='' src='data:image/gif;base64,R0lGODlhAQABAAAAACw='>",
            "<div role=slider tabindex=0 style='width:200px;height:12px'></div>",
        ];
        let kind = kinds[posting.bytes().map(usize::from).sum::<usize>() % kinds.len()];
        line["added"] = json!(kind);
        let script = format!(
            r#"setInterval(() => {{
                const send = [...document.querySelectorAll("button")].filter((button) =>
                    /^submit/i.test(button.textContent.trim()) && button.getClientRects().length).at(-1);
                if (!send || document.getElementById("zebra")) return;
                const added = document.createElement("div");
                added.id = "zebra";
                added.style.lineHeight = "normal";
                added.innerHTML = `<div>How do you rate zebras?</div><div>{kind}</div>`;
                send.before(added);
            }}, 200)"#
        );
        page.send("Page.addScriptToEvaluateOnNewDocument", json!({ "source": script }))
            .await
            .unwrap();
        // The answers never reach the site: nothing here may press Submit.
        assert!(!approved.load(Ordering::SeqCst));
    }
    let began = Instant::now();
    let opened = timeout(wait, page.navigate(&start)).await;
    line["open_seconds"] = json!(began.elapsed().as_secs_f64());
    let began = Instant::now();
    let filled = match opened {
        Ok(Ok(())) => timeout(wait, system.fill_resolved(&page, answers, &approved)).await,
        Ok(Err(error)) => Ok(Err(error.into())),
        Err(elapsed) => Err(elapsed),
    };
    line["fill_seconds"] = json!(began.elapsed().as_secs_f64());
    match filled {
        Err(_) => line["error"] = json!("timed out after 300 seconds"),
        Ok(Err(FillError::Closed)) => line["closed"] = json!(true),
        Ok(Err(error)) => line["error"] = json!(error.to_string()),
        Ok(Ok((resolved, report))) => {
            line["system"] = json!(resolved.name());
            let fields: Vec<_> = report
                .outcomes
                .iter()
                .map(|outcome| {
                    let (result, by, said) = match &outcome.result {
                        FieldResult::Filled { shown, by } => {
                            let by = match by {
                                Source::StandardAnswer => "standard",
                                Source::Model { .. } => "model",
                                Source::Draft { .. } => "draft",
                            };
                            ("filled", by, shown.chars().take(80).collect::<String>())
                        }
                        FieldResult::Left(why) => ("left", "", why.to_string()),
                        FieldResult::Failed(problem) => ("failed", "", problem.to_string()),
                    };
                    let (kind, options) = match outcome.question.as_ref().map(|question| &question.kind) {
                        Some(Kind::Choice { options }) => ("choice".to_owned(), options.clone()),
                        Some(Kind::Choices { options }) => ("choices".to_owned(), options.clone()),
                        Some(kind) => (format!("{kind:?}"), Vec::new()),
                        None => (String::new(), Vec::new()),
                    };
                    json!({
                        "title": outcome.title.chars().take(300).collect::<String>(),
                        "kind": kind,
                        "options": options,
                        "required": outcome.required,
                        "open": outcome.is_open(),
                        "result": result,
                        "by": by,
                        "said": said,
                    })
                })
                .collect();
            line["end"] = json!(format!("{:?}", report.end));
            line["note"] = json!(report.note);
            line["model_problem"] = json!(report.model_problem);
            line["held_for_the_user"] = json!(report.held_for_the_user());
            line["fields"] = json!(fields);
            let failures = report.first_try_failures.iter();
            line["first_try_failures"] = json!(
                failures
                    .map(|failure| json!([failure.title, failure.problem]))
                    .collect::<Vec<_>>()
            );
            line["unlisted"] = match resolved.unlisted_questions(&page, &report).await {
                Ok(names) => json!(names),
                Err(error) => json!({ "error": error.to_string() }),
            };
            if add {
                let late = "document.getElementById('zebra')?.insertAdjacentHTML('afterend', \
                    '<div><label for=zebra2>Have you met a zebra?</label><input id=zebra2></div>')";
                page.evaluate(late).await.unwrap();
                line["unlisted_late"] = json!(resolved.unlisted_questions(&page, &report).await.unwrap());
            }
            if report.end == End::Sent {
                line["sent"] = json!("confirmed");
            } else if resolved.auto_submits() && report.held_for_the_user().is_none() && approved.load(Ordering::SeqCst)
            {
                submit = Some((resolved, report));
            }
        }
    }
    if let Ok(folder) = std::env::var("MAVERICK_E2E_SURVEY_SHOTS")
        && submit.is_none()
    {
        line["shots"] = match timeout(Duration::from_secs(60), photograph(&page, Path::new(&folder), posting)).await {
            Ok(Ok(shots)) => json!(shots),
            Ok(Err(error)) => json!({ "error": error.to_string() }),
            Err(_) => json!({ "error": "timed out" }),
        };
    }
    // `MAVERICK_E2E_SURVEY_SUBMIT` sends a real application, as the app does for an approved
    // posting: only a form with nothing held for the user, with the tab in front.
    if let Some((system, mut report)) = submit {
        let _turn = SUBMIT_TURN.lock().await;
        let forward = Command::ActivateTab {
            tab_id: tab.tab.id,
            window_id: tab.tab.window_id,
        };
        let _ = bridge.request(connection, &forward).await;
        let began = Instant::now();
        let sent = system.submit_completed(&page, answers, &mut report, &approved).await;
        line["submit_seconds"] = json!(began.elapsed().as_secs_f64());
        line["sent"] = json!(match &sent {
            Ok(Sent::Confirmed) => "confirmed".to_owned(),
            Ok(Sent::Unconfirmed(why)) => why.clone(),
            Err(error) => error.to_string(),
        });
        let shows = r#"JSON.stringify({
            at: location.href,
            meta: document.querySelector('meta[property="og:url"]')?.content ?? null,
            headings: [...document.querySelectorAll("h1, h2, h3")].map((h) => h.textContent.trim()).slice(0, 8),
            ids: [...new Set([...document.querySelectorAll("[data-automation-id]")].map((e) => e.getAttribute("data-automation-id")))].slice(0, 60),
            errors: [...document.querySelectorAll('[data-automation-id="errorMessage"], [role="alert"]')].map((e) => e.textContent.trim().slice(0, 200)).slice(0, 8),
        })"#;
        if let Ok(Ok(shown)) = timeout(Duration::from_secs(10), page.evaluate(shows)).await {
            line["after_submit"] = shown;
        }
        // A press that was not confirmed leaves its tab open for the user to look at.
        if !matches!(sent, Ok(Sent::Confirmed)) {
            let _ = page.detach().await;
            return line;
        }
    }
    if let Ok(Ok(at)) = timeout(Duration::from_secs(10), page.evaluate("location.href")).await {
        line["stopped_on"] = at;
    }
    // Nothing was submitted, so a site may ask before it lets the tab go. The tab goes anyway.
    let _ = timeout(Duration::from_secs(10), page.evaluate("window.onbeforeunload = null")).await;
    let _ = timeout(Duration::from_secs(5), page.send("Page.enable", json!({}))).await;
    let _ = timeout(Duration::from_secs(20), page.send("Page.close", json!({}))).await;
    // A form with unsaved answers asks "Leave site?" in a dialog. The answer is yes, so the
    // user is not left with a dialog for each tab. The loop ends when the tab is gone.
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let leave = page.send("Page.handleJavaScriptDialog", json!({ "accept": true }));
        match timeout(Duration::from_secs(5), leave).await {
            Ok(Err(error)) if error.ends_the_work() => break,
            _ => {}
        }
    }
    line
}

/// Takes pictures of the whole form from top to bottom and gives their paths. What floats over the
/// page, such as a cookie banner, is hidden first, so that no question sits behind it.
async fn photograph(page: &Page, folder: &Path, posting: &str) -> Result<Vec<PathBuf>, PageError> {
    const STEP: f64 = 1300.0;
    let size = json!({ "width": 1000, "height": 1100, "deviceScaleFactor": 1, "mobile": false });
    page.send("Emulation.setDeviceMetricsOverride", size).await?;
    let ends = page
        .evaluate(
            r##"(() => {
                for (const el of document.querySelectorAll("body *")) {
                    const floats = ["fixed", "sticky"].includes(getComputedStyle(el).position);
                    if (floats && !el.querySelector("input[type=file]")) el.style.display = "none";
                }
                const form = document.querySelector("#application-form, #application_form, .ashby-job-posting-right-pane, form:has(input[type=file]), form:has(input[type=email])") ?? document.body;
                const box = form.getBoundingClientRect();
                return [Math.max(0, box.top + scrollY - 120), Math.min(document.documentElement.scrollHeight, box.bottom + scrollY + 80)];
            })()"##,
        )
        .await?;
    let (mut top, bottom) = (
        ends[0].as_f64().unwrap_or_default(),
        ends[1].as_f64().unwrap_or_default(),
    );
    let name: String = posting
        .chars()
        .map(|letter| if letter.is_ascii_alphanumeric() { letter } else { '-' })
        .collect();
    let mut shots = Vec::new();
    while top < bottom {
        // The pictures overlap, so that no question is cut in both.
        let clip = json!({ "x": 0, "y": top, "width": 1000, "height": (STEP + 150.0).min(bottom - top), "scale": 1 });
        let asked = json!({ "format": "png", "captureBeyondViewport": true, "clip": clip });
        let shot = page.send("Page.captureScreenshot", asked).await?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(shot["data"].as_str().unwrap_or_default())
            .unwrap_or_default();
        let path = folder.join(format!("{name}-{}.png", shots.len()));
        fs::write(&path, bytes).unwrap();
        shots.push(path);
        top += STEP;
    }
    Ok(shots)
}

fn print_outcomes(outcomes: &[Outcome]) {
    for outcome in outcomes {
        let required = if outcome.required { "required" } else { "optional" };
        match &outcome.result {
            FieldResult::Filled { shown, by } => {
                let by = match by {
                    Source::StandardAnswer => "filled ".to_owned(),
                    Source::Model { basis } => format!("model   [{basis}]"),
                    Source::Draft { basis } => format!("draft   [{basis}]"),
                };
                println!("{by} ({required}) {}: {shown}", outcome.title)
            }
            FieldResult::Left(why) => println!("left    ({required}) {}: {why}", outcome.title),
            FieldResult::Failed(problem) => println!("FAILED  ({required}) {}: {problem}", outcome.title),
        }
    }
}

/// Drives a browser step by step from a shell, so that looking at a site needs no throwaway test
/// and no guess at how long a page takes. `MAVERICK_PROBE` is the Unix socket it listens on:
///
/// ```sh
/// MAVERICK_PROBE=/tmp/probe.sock cargo test -p maverick --test chrome probe -- --ignored --nocapture &
/// echo '{"op":"open","url":"https://example.com"}' | nc -U /tmp/probe.sock
/// ```
///
/// Each line is one step, and its reply comes when the step is done:
/// - `open` and `nav` take a `url`, in a new background tab or in this one, and wait until the page stops changing.
/// - `eval`, `click` and `fill` take `js`. For the last two it gives the element, and `fill` also takes `text`.
/// - `wait` waits until `js` is true, for at most `seconds` (30 unless given).
/// - `quit` closes the tabs it opened and ends the probe.
///
/// It starts a Chrome for Testing. With `MAVERICK_PROBE_LIVE` set it drives the user's own browser
/// instead, and Maverick must not be running. A click there is real: never press a button that
/// could send an application.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a tool: needs MAVERICK_PROBE, and MAVERICK_E2E_CHROME or MAVERICK_PROBE_LIVE"]
async fn probe() {
    let Some(path) = std::env::var_os("MAVERICK_PROBE") else {
        return;
    };
    let live = std::env::var_os("MAVERICK_PROBE_LIVE").is_some();
    let running = (!live).then(|| launch("data:text/html,<title>First</title>"));
    let bridge = match &running {
        Some(running) => running.bridge.clone(),
        None => {
            let bridge = Bridge::new();
            let socket = bridge::bind(&maverick_core::socket_path().unwrap()).unwrap();
            tokio::spawn(bridge.clone().serve(socket));
            bridge
        }
    };
    let connection = connected(&bridge).await;
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    println!("ready");
    let mut pages: Vec<Page> = Vec::new();
    'steps: loop {
        let (stream, _) = listener.accept().await.unwrap();
        let (from, mut to) = stream.into_split();
        let mut lines = tokio::io::BufReader::new(from).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let step: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
            let quit = step["op"] == "quit";
            let reply = match probe_step(&bridge, connection, &mut pages, &step).await {
                Ok(value) => json!({ "ok": value }),
                Err(problem) => json!({ "error": problem }),
            };
            let _ = to.write_all(format!("{reply}\n").as_bytes()).await;
            if quit {
                break 'steps;
            }
        }
    }
    fs::remove_file(&path).unwrap();
}

async fn probe_step(
    bridge: &Arc<Bridge>,
    connection: bridge::ConnectionId,
    pages: &mut Vec<Page>,
    step: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let text = |key: &str| step[key].as_str().ok_or(format!("the step has no {key}"));
    let said = |error: PageError| error.to_string();
    let op = text("op")?;
    if op == "open" {
        let url = text("url")?;
        let tab = background_tab(bridge, connection).await;
        pages.push(Page::attach(bridge.clone(), &tab).await.map_err(said)?);
        let page = pages.last().expect("a page was just added");
        page.navigate(url).await.map_err(said)?;
        return settled_page(page).await.map_err(said);
    }
    if op == "quit" {
        for page in pages.drain(..) {
            let _ = page.send("Page.close", json!({})).await;
        }
        return Ok(json!("bye"));
    }
    let page = pages.last().ok_or("open a page first")?;
    let element = || text("js").map(|js| Locator::script("the element", js));
    match op {
        "nav" => {
            page.navigate(text("url")?).await.map_err(said)?;
            settled_page(page).await.map_err(said)
        }
        "eval" => page.evaluate(text("js")?).await.map_err(said),
        "click" => page.click(&element()?).await.map(|()| json!("clicked")).map_err(said),
        "fill" => {
            let filled = page.fill(&element()?, text("text")?).await;
            filled.map(|()| json!("filled")).map_err(said)
        }
        "wait" => {
            let limit = Duration::from_secs(step["seconds"].as_u64().unwrap_or(30));
            let shown = page.wait_for(&element()?, limit).await;
            shown.map(|()| json!("true")).map_err(said)
        }
        other => Err(format!("there is no step {other}")),
    }
}

/// Waits until the page has something on it and has not changed for half a second, or for ten
/// seconds at most. Gives its address, its title and whether it settled.
async fn settled_page(page: &Page) -> Result<serde_json::Value, PageError> {
    const LOOK: &str = "[document.querySelectorAll('*').length, document.body?.innerText.trim().length ?? 0]";
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let (mut last, mut steady) = (json!(null), 0);
    while steady < 5 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
        // The page can be between two documents.
        let now = match page.evaluate(LOOK).await {
            Err(error) if error.ends_the_work() => return Err(error),
            now => now.unwrap_or_default(),
        };
        steady = if now == last && now[1] != 0 { steady + 1 } else { 0 };
        last = now;
    }
    let mut shown = page.evaluate("({ url: location.href, title: document.title })").await?;
    shown["settled"] = json!(steady >= 5);
    Ok(shown)
}

/// A one-page PDF with nothing on it.
const BLANK_PDF: &str = "%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n\
    2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n\
    3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 612 792]>>endobj\n\
    trailer<</Root 1 0 R>>\n%%EOF\n";

/// Made up, shaped like LinkedIn's content search: a screen of posts, and four more each time the
/// last one comes into view, up to twenty.
const SEARCH: &str = r#"<!doctype html>
<title>Search</title>
<main></main>
<script>
  const main = document.querySelector("main");
  let made = 0;
  const watcher = new IntersectionObserver((seen) => {
    if (seen.some((entry) => entry.isIntersecting) && made < 20) add();
  });
  function add() {
    watcher.disconnect();
    for (let more = 0; more < 4; more++) {
      made++;
      main.insertAdjacentHTML("beforeend", `
        <div role="listitem" componentkey="update-card-focus-${made}" style="height: 900px">
          <a href="https://www.linkedin.com/in/person-${made}/">Person ${made}</a>
          <p>Engineer at Example Co</p>
          <div data-testid="expandable-text-box">We are hiring engineer number ${made}.</div>
        </div>`);
    }
    watcher.observe(main.lastElementChild);
  }
  add();
</script>
"#;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME set to a Chrome for Testing binary"]
async fn a_search_page_in_a_background_tab_is_scrolled_three_times_for_more_posts() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>Start</title>");
    let search = serve(SEARCH).await;
    wait_for(&mut states, "the start tab listed", |tabs| {
        titled(tabs, "Start").is_some()
    })
    .await;

    let mut reader = Reader::open(bridge, 2).await.unwrap();
    let first_screen = posts_page(&reader.load(&search, First::Nothing).await.unwrap());
    let scrolled = posts_page(&reader.load(&search, First::ScrollForPosts).await.unwrap());
    reader.close().await;
    assert_eq!(first_screen.len(), 4);
    assert_eq!(scrolled.len(), 16);
    assert_eq!(scrolled[15].poster, "Person 16");
    assert_eq!(scrolled[15].text, "We are hiring engineer number 16.");
}

/// A form in the shape of Ashby's and Greenhouse's: one button submits it. `?code` makes the
/// page ask for an emailed code instead of confirming, and `?two` shows a second submit button.
const SUBMIT_FORM: &str = r#"<!doctype html><title>Apply</title>
<form id="form"><input id="name"><button type="button" id="submit">Submit Application</button></form>
<script>
  window.presses = 0;
  if (location.search === "?two") {
    document.body.insertAdjacentHTML("beforeend", '<button type="button" id="other">Submit</button>');
  }
  // The form moves under the mouse, so the first press gives no click on the button.
  if (location.search === "?moves") {
    document.getElementById("submit").addEventListener("mousedown", () => {
      document.getElementById("form").insertAdjacentHTML("afterbegin", '<div style="height: 200px"></div>');
    }, { once: true });
  }
  for (const button of document.querySelectorAll("button")) {
    button.addEventListener("click", () => {
      window.presses += 1;
      if (location.search === "?stuck" || (location.search === "?saving" && window.presses < 3)) {
        document.body.insertAdjacentHTML("beforeend", `<div id="toast"><div role="alert">We're updating your forms
          (e.g. uploading files), please try again when they're finished.</div></div>`);
        setTimeout(() => document.getElementById("toast").remove(), window.presses === 1 ? 100 : 1200);
        return;
      }
      setTimeout(() => {
        if (location.search === "?limit") {
          document.body.insertAdjacentHTML("beforeend", `<div role="alert">We couldn't submit your application
            ${"Thank you for your interest. ".repeat(10)}One application every six months.</div>`);
          return;
        }
        if (location.search === "?invalid") {
          document.getElementById("name").setAttribute("aria-invalid","true");
          document.body.insertAdjacentHTML("beforeend",'<div role="alert"></div>');
          return;
        }
        document.getElementById("form").outerHTML = location.search === "?code"
          ? '<p>Enter the security code we sent to your email.</p>'
          : '<div class="ashby-application-form-success-container">Thanks for applying.</div>';
      }, 700);
    });
  }
</script>"#;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME set to a Chrome for Testing binary"]
async fn a_complete_form_is_submitted_with_one_press_and_the_page_decides_the_outcome() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let form = serve(SUBMIT_FORM).await;
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let connection = tabs[0].connection;
    let open = async |query: &str| open_page(&bridge, connection, &format!("{form}{query}")).await;
    let presses = async |page: &Page| page.evaluate("window.presses").await.unwrap();

    let confirmed = async {
        let page = open("").await;
        assert!(System::Ashby.shows_submit(&page).await.unwrap());
        assert_eq!(System::Ashby.submit(&page).await.unwrap(), Sent::Confirmed);
    };
    let saving = async {
        let page = open("?saving").await;
        assert_eq!(System::Ashby.submit(&page).await.unwrap(), Sent::Confirmed);
        assert_eq!(presses(&page).await, 3);
    };
    let stuck = async {
        let page = open("?stuck").await;
        assert!(
            matches!(System::Ashby.submit(&page).await.unwrap(), Sent::Unconfirmed(why) if why.contains("was not sent"))
        );
        assert_eq!(presses(&page).await, 4);
    };
    let moves = async {
        let page = open("?moves").await;
        assert_eq!(System::Ashby.submit(&page).await.unwrap(), Sent::Confirmed);
        assert_eq!(presses(&page).await, 1);
    };
    let limit = async {
        let page = open("?limit").await;
        assert!(
            matches!(System::Ashby.submit(&page).await.unwrap(), Sent::Unconfirmed(why) if why.contains("six months"))
        );
        assert_eq!(presses(&page).await, 1);
    };
    let open_questions = async {
        let page = open("").await;
        page.evaluate(
            r#"document.forms[0].insertAdjacentHTML('afterbegin', `
            <div data-field-path="status"><label>Immigration status</label><textarea required></textarea></div>
            <fieldset><legend>Data Consent</legend><input type="radio" name="contact">Yes
            <input type="radio" name="contact">No</fieldset>`)"#,
        )
        .await
        .unwrap();
        assert!(
            matches!(System::Ashby.submit(&page).await.unwrap(), Sent::Unconfirmed(why) if why.contains("Immigration status"))
        );
        page.evaluate("document.querySelector('textarea').value='Answered'")
            .await
            .unwrap();
        assert!(
            matches!(System::Ashby.submit(&page).await.unwrap(), Sent::Unconfirmed(why) if why.contains("Data consent"))
        );
        assert_eq!(presses(&page).await, 0);
        page.evaluate("document.querySelectorAll('input[type=radio]')[1].click()")
            .await
            .unwrap();
        assert_eq!(System::Ashby.submit(&page).await.unwrap(), Sent::Confirmed);
        assert_eq!(presses(&page).await, 1);
    };
    let invalid = async {
        let page = open("?invalid").await;
        assert!(matches!(System::Ashby.submit(&page).await.unwrap(),Sent::Unconfirmed(why) if why.contains("invalid")));
        assert_eq!(presses(&page).await, 1);
    };
    // A code sent by email is the user's to enter, and Maverick does not press again.
    let code = async {
        let page = open("?code").await;
        match System::Greenhouse.submit(&page).await.unwrap() {
            Sent::Unconfirmed(why) => assert!(why.contains("asks for a code"), "{why}"),
            Sent::Confirmed => panic!("a page that asks for a code is not a confirmation"),
        }
    };
    // With two buttons that could submit, Maverick presses neither.
    let two_buttons = async {
        let page = open("?two").await;
        assert!(!System::Ashby.shows_submit(&page).await.unwrap());
        match System::Ashby.submit(&page).await.unwrap() {
            Sent::Unconfirmed(why) => assert!(why.contains("did not find one Submit button"), "{why}"),
            Sent::Confirmed => panic!("nothing was pressed"),
        }
        assert_eq!(presses(&page).await, 0);
    };
    tokio::join!(
        confirmed,
        saving,
        stuck,
        moves,
        limit,
        open_questions,
        invalid,
        code,
        two_buttons
    );
}

/// A platform reports a successful keystroke even though the page rejects the entry.
/// The second model call must see only the rejected field and the site's actual error.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn a_rejected_answer_is_corrected_without_touching_the_other_fields_or_submit() {
    use maverick_core::answers::{Answer, Kind, Question};
    use maverick_core::apply::{self, Enter, Field, Form, Problem};
    use maverick_core::model::ModelAnswer;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const SITE: &str = r#"<!doctype html>
        <title>Application</title>
        <label for="email">Email</label><input id="email" type="email" required>
        <label for="python">Briefly describe your Python experience</label><input id="python" required>
        <label for="sql">Briefly describe your SQL experience</label><input id="sql" required>
        <label for="years">Years of experience</label><input id="years" required>
        <input type="password" value="must-stay-private" hidden>
        <button onclick="window.sent=true">Submit</button>
        <script>
          window.sent=false;
          years.oninput=()=>years.setCustomValidity(/^\d+$/.test(years.value) ? "" : "Use digits only");
        </script>"#;
    struct Site;
    impl Enter for Site {
        async fn enter(&self, page: &Page, field: &Field, answer: &Answer) -> Result<String, Problem> {
            let Answer::Text(text) = answer else { panic!() };
            assert_ne!(field.path, "sql", "the platform does not support this widget");
            let input = Locator::css(&format!("#{}", field.path));
            page.fill(&input, text).await?;
            apply::expect_value(page, &input, text).await
        }
    }
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let tab = background_tab(&bridge, tabs[0].connection).await;
    let page = Page::attach(bridge.clone(), &tab).await.unwrap();
    page.navigate(&serve(SITE).await).await.unwrap();
    let field = |id: &str, label: &str, kind| Field {
        path: id.into(),
        required: true,
        held: false,
        question: Question {
            title: label.into(),
            kind,
            role: None,
        },
    };
    let form = Form {
        job: "Example".into(),
        description: String::new(),
        fields: vec![
            field("email", "Email", Kind::Email),
            field("python", "Briefly describe your Python experience", Kind::Text),
            field(
                "sql",
                "Briefly describe your SQL experience",
                Kind::Unsupported("custom".into()),
            ),
            field("years", "Years of experience", Kind::Text),
        ],
    };
    let answers = Answers {
        email: "ada@example.com".into(),
        background: vec!["Built a Python tool with SQL joins for two years.".into()],
        ..Answers::default()
    };
    let calls = AtomicUsize::new(0);
    let report = apply::fill_form_with(&page, &answers, form, &Site, |instructions, request, count| {
        assert!(instructions.contains("single-line") || instructions.contains("regardless of the size"));
        assert!(request.contains("Built a Python tool"));
        assert!(!request.contains("must-stay-private"));
        assert!(!request.contains("ada@example.com"));
        let reply = |value: &str, written| ModelAnswer {
            answer: Some(value.into()),
            basis: "Resume".into(),
            written,
            uses: vec!["R".into()],
            ..Default::default()
        };
        let replies = match calls.fetch_add(1, Ordering::SeqCst) {
            0 => {
                assert_eq!(count, 3);
                assert!(request.contains("input: text"));
                vec![
                    reply("I built a Python tool.", true),
                    reply("I used SQL joins.", true),
                    reply("two", false),
                ]
            }
            1 => {
                assert_eq!(count, 1);
                assert!(request.contains("Use digits only"), "{request}");
                assert!(request.contains("retry: two"));
                assert!(
                    !request
                        .split_once("\nQuestions:\n")
                        .unwrap()
                        .1
                        .contains("Briefly describe")
                );
                vec![reply("2", false)]
            }
            _ => panic!("recovery did not stop"),
        };
        std::future::ready(Ok(replies))
    })
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(report.held_for_the_user(), None);
    assert!(report.outcomes.iter().all(|o| !o.is_open()), "{report:?}");
    assert!(matches!(
        report.outcomes[0].result,
        FieldResult::Filled {
            by: Source::StandardAnswer,
            ..
        }
    ));
    assert!(matches!(
        report.outcomes[1].result,
        FieldResult::Filled {
            by: Source::Draft { .. },
            ..
        }
    ));
    assert_eq!(
        page.evaluate("[email.value, python.value, sql.value, years.value, years.validity.valid, window.sent]")
            .await
            .unwrap(),
        json!([
            "ada@example.com",
            "I built a Python tool.",
            "I used SQL joins.",
            "2",
            true,
            false
        ])
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn icims_uses_one_approved_press_even_if_the_first_step_sends_the_application() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch_with_args(
        "data:text/html,<title>First</title>",
        |_| Vec::new(),
        &[
            "--no-proxy-server",
            "--host-resolver-rules=MAP careers-fixture.icims.com 127.0.0.1, MAP * ~NOTFOUND",
        ],
    );
    let fixture = r##"<title>Fixture</title><iframe id="icims_content_iframe" width="800" height="400"></iframe>
    <script>
    window.presses = 0;
    const early = location.search === "?early";
    const doc = document.querySelector("iframe").contentDocument;
    doc.body.innerHTML = '<div class="iCIMS_Steps"><div class="iCIMS_Steps_Current">Step 1 of 2. Profile</div>' +
        '<div>Step 2 of 2. ' + (early ? 'Questions' : 'Assessments') + '</div></div>' +
        '<button type="submit" name="save">Finish later</button><button type="submit" id="next">Continue</button>';
    doc.querySelector("#next").onclick = () => {
        window.presses++;
        if (location.search === "?refused") {
            doc.body.insertAdjacentHTML("beforeend", '<div class="iCIMS_ErrorMessage">Missing answer</div>');
        } else {
            doc.body.innerHTML = early ? "You are currently submitted to this job" :
                '<div class="iCIMS_ConfirmationMessage">Application received</div>';
        }
    };
    </script>"##;
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let page = Page::attach(bridge.clone(), &titled(&tabs, "First").unwrap())
        .await
        .unwrap();
    // Recent browsers upgrade HTTP even when the hostname resolves to loopback.
    // Fulfill just this fixture's document requests inside the isolated tab.
    let form = "https://careers-fixture.icims.com/";
    let body = page.evaluate(&format!("btoa({})", json!(fixture))).await.unwrap();
    page.send(
        "Fetch.enable",
        json!({"patterns":[{"urlPattern":format!("{form}*"),"resourceType":"Document"}]}),
    )
    .await
    .unwrap();
    let open = async |suffix: &str| {
        let mut events = bridge.events();
        let url = format!("{form}{suffix}");
        let serve = async {
            while let Ok(event) = events.recv().await {
                if event.method == "Fetch.requestPaused" {
                    assert_eq!(event.params["request"]["url"], url);
                    page.send(
                        "Fetch.fulfillRequest",
                        json!({
                            "requestId":event.params["requestId"], "responseCode":200,
                            "responseHeaders":[{"name":"Content-Type","value":"text/html"}], "body":body
                        }),
                    )
                    .await
                    .unwrap();
                    return;
                }
            }
        };
        let (loaded, ()) = timeout(Duration::from_secs(10), async {
            tokio::join!(page.navigate(&url), serve)
        })
        .await
        .unwrap();
        loaded.unwrap();
    };
    let presses = async |page: &Page| page.evaluate("window.presses").await.unwrap();
    let approved = AtomicBool::new(true);
    let answers = Answers::default();
    let system = System::Icims;
    assert!(system.auto_submits());

    open("?early").await;
    assert!(!system.shows_submit(&page).await.unwrap());
    assert!(matches!(
        system.fill(&page, &answers).await.unwrap().end,
        End::Stopped(_)
    ));
    assert_eq!(presses(&page).await, 0);
    let (_, report) = system.fill_resolved(&page, &answers, &approved).await.unwrap();
    assert_eq!(report.end, End::Sent);
    assert_eq!(presses(&page).await, 1);

    open("").await;
    let (_, report) = system.fill_resolved(&page, &answers, &approved).await.unwrap();
    assert_eq!(report.end, End::Review);
    assert_eq!(report.held_for_the_user(), None);
    assert_eq!(presses(&page).await, 0);
    assert!(system.shows_submit(&page).await.unwrap());
    let revoked = AtomicBool::new(true);
    let (attempt, ()) = tokio::join!(system.submit_if_approved(&page, &revoked), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        revoked.store(false, std::sync::atomic::Ordering::SeqCst);
    });
    assert!(matches!(attempt.unwrap(), Sent::Unconfirmed(why) if why.contains("withdrawn")));
    assert_eq!(presses(&page).await, 0);
    assert_eq!(system.submit(&page).await.unwrap(), Sent::Confirmed);
    assert_eq!(presses(&page).await, 1);

    open("?refused").await;
    assert!(matches!(system.submit(&page).await.unwrap(), Sent::Unconfirmed(why) if why.contains("Missing answer")));
    assert_eq!(presses(&page).await, 1);
    page.evaluate("document.querySelector('iframe').contentDocument.body.append(document.querySelector('iframe').contentDocument.querySelector('#next').cloneNode(true)); true").await.unwrap();
    assert!(!system.shows_submit(&page).await.unwrap());
    assert!(matches!(system.submit(&page).await.unwrap(), Sent::Unconfirmed(_)));
    assert_eq!(presses(&page).await, 1);
    page.detach().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn a_rejected_submit_is_retried_only_after_verified_repair() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let connection = tabs[0].connection;
    let url = serve(r#"<title>Apply</title>
    <form><label for="email">Email</label><input id="email" type="email" required value="ada@example.com">
    <button type="submit" data-test-id="submitApplicationButton">Submit</button></form>
    <script>
    if (location.search==='?amazon') document.forms[0].id='REVIEW_AND_SUBMIT';
    document.querySelector('button').textContent='Submit application';
    window.presses=0; window.sent=0;
    const form=document.forms[0], mail=document.getElementById('email');
    form.querySelector('button').onclick=()=>{
        presses++;
        if (location.search==='?eightfold') {
            if (presses===1) {
                mail.value='';
                form.insertAdjacentHTML('beforeend','<div id="email_error">Enter your email again</div>');
                mail.oninput=()=>document.getElementById('email_error')?.remove();
            } else {
                sent++;
                form.outerHTML='<div id="form-submission-success-message">Thank you</div>';
            }
            return false;
        }
        if (presses===1 || location.search==='?always') mail.value='';
    };
    form.onsubmit=e=>{e.preventDefault(); sent++; form.outerHTML='<div class="ashby-application-form-success-container"><h1>Application submitted</h1></div>';};
    </script>"#).await;
    let answers = Answers {
        email: "ada@example.com".into(),
        ..Answers::default()
    };
    let check = async |query: &str| {
        let page = open_page(&bridge, connection, &format!("{url}{query}")).await;
        let mut report = Report {
            outcomes: vec![Outcome {
                path: String::new(),
                title: "Email".into(),
                question: None,
                required: true,
                result: FieldResult::Filled {
                    shown: answers.email.clone(),
                    by: Source::StandardAnswer,
                },
            }],
            model_problem: None,
            first_try_failures: Vec::new(),
            note: None,
            end: End::Page,
        };
        if query == "?manual" {
            report.outcomes.clear();
        }
        let approved = AtomicBool::new(query != "?revoked");
        let system = if query == "?general" {
            System::Generic
        } else if query == "?amazon" {
            System::Amazon
        } else if query == "?eightfold" {
            System::Eightfold
        } else {
            System::Ashby
        };
        let outcome = system
            .submit_completed(&page, &answers, &mut report, &approved)
            .await
            .unwrap();
        assert_eq!(
            outcome == Sent::Confirmed,
            matches!(query, "" | "?eightfold" | "?general" | "?amazon"),
            "{query} {outcome:?} {report:?}"
        );
        let counts = page.evaluate("[presses,sent]").await.unwrap();
        assert_eq!(
            counts,
            match query {
                "" | "?eightfold" | "?general" | "?amazon" => json!([2, 1]),
                "?always" => json!([2, 0]),
                "?manual" => json!([1, 0]),
                _ => json!([0, 0]),
            }
        );
    };
    tokio::join!(
        check(""),
        check("?always"),
        check("?revoked"),
        check("?manual"),
        check("?eightfold"),
        check("?general"),
        check("?amazon"),
    );
}

/// A reload during Helium startup used to erase the first form. Make the server
/// hold the next question until after the observed reload window.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn first_application_keeps_answers_through_a_network_upload() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = listener.local_addr().unwrap();
    let upload = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(BLANK_PDF.as_bytes()) {
            assert!(stream.read_buf(&mut request).await.unwrap() > 0);
            assert!(request.len() < 16384);
        }
        assert!(request.starts_with(b"POST /resume "));
        tokio::time::sleep(Duration::from_secs(3)).await;
        stream.write_all(b"HTTP/1.1 200 OK\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n<label>Email<input required type=email id=email></label>").await.unwrap();
    });
    let url = serve(
        r#"<title>Application</title>
        <form onsubmit="window.sent=true; return false">
        <label>First name<input required id=first></label>
        <label>Resume<input required type=file id=resume></label>
        <div id=more></div><button>Submit application</button></form>
        <script>resume.onchange = async () => {
            const body = await resume.files[0].arrayBuffer();
            const reply = await fetch(location.hash.slice(1), {method:'POST', body});
            more.innerHTML = await reply.text();
        }</script>"#,
    )
    .await;
    let mut run = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut run.states, "first tab", |tabs| titled(tabs, "First").is_some()).await;
    let tab = background_tab(&run.bridge, tabs[0].connection).await;
    let page = Page::attach(run.bridge.clone(), &tab).await.unwrap();
    page.navigate(&format!("{url}#http://{endpoint}/resume")).await.unwrap();
    let resume = run.scratch.path().join("test.pdf");
    fs::write(&resume, BLANK_PDF).unwrap();
    let answers = Answers {
        name: "Ada Example".into(),
        email: "ada@example.com".into(),
        resume,
        ..Answers::default()
    };
    generic::fill(&page, &answers).await.unwrap();
    timeout(Duration::from_secs(10), upload).await.unwrap().unwrap();
    page.wait_for(&Locator::css("#email"), Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(
        page.evaluate("[first.value,resume.files.length,!!window.sent]")
            .await
            .unwrap(),
        json!(["Ada", 1, false])
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn general_review_submits_once_after_the_named_steps() {
    let (_, pressed, sent) =
        fill_stepped_site("steps=Details|Questions|Review&listed=1&button=Next&final=Send+application").await;
    assert!(sent);
    assert_eq!(pressed, ["go0", "go1", "go2"]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn general_final_action_requires_permission_and_fresh_confirmation() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let page = Page::attach(bridge.clone(), &titled(&tabs, "First").unwrap())
        .await
        .unwrap();
    let url = serve(
        r#"<title>Apply</title><main id="REVIEW_AND_SUBMIT">
    <button>Submit application</button></main><script>
    window.presses=0;
    document.onclick=()=>{
        presses++;
        if(location.search==='?unknown') document.title='Thank you';
        else document.body.innerHTML='<h1>Your application has been submitted.</h1>';
    };
    </script>"#,
    )
    .await;
    for system in [System::Generic, System::Amazon] {
        page.navigate(&url).await.unwrap();
        assert!(system.shows_submit(&page).await.unwrap());
        assert!(matches!(
            system.submit_if_approved(&page, &AtomicBool::new(false)).await.unwrap(),
            Sent::Unconfirmed(_)
        ));
        for extra in [
            "<button>Submit</button>",
            "<button>Continue</button>",
            "<button>Finish</button>",
            "<input required aria-label=Email>",
            "<h1>Application submitted</h1>",
        ] {
            page.evaluate(&format!(
                "document.querySelector('main').insertAdjacentHTML('beforeend','{extra}')"
            ))
            .await
            .unwrap();
            assert!(matches!(system.submit(&page).await.unwrap(), Sent::Unconfirmed(_)));
            page.evaluate("document.querySelector('main').lastElementChild.remove()")
                .await
                .unwrap();
        }
        assert_eq!(page.evaluate("presses").await.unwrap(), 0);
        assert_eq!(system.submit(&page).await.unwrap(), Sent::Confirmed);
        assert_eq!(page.evaluate("presses").await.unwrap(), 1);
    }
    // The same live button remains available throughout both timeouts.
    let tab = background_tab(&bridge, tabs[0].connection).await;
    let amazon = Page::attach(bridge.clone(), &tab).await.unwrap();
    let unknown = async |system: System, page: &Page| {
        page.navigate(&format!("{url}?unknown")).await.unwrap();
        let mut report = Report {
            end: End::Review,
            outcomes: vec![],
            model_problem: None,
            first_try_failures: Vec::new(),
            note: None,
        };
        let result = system
            .submit_completed(page, &Answers::default(), &mut report, &AtomicBool::new(true))
            .await
            .unwrap();
        assert!(matches!(result, Sent::Unconfirmed(why) if why.contains("did not confirm")));
        assert_eq!(page.evaluate("presses").await.unwrap(), 1);
    };
    tokio::join!(unknown(System::Generic, &page), unknown(System::Amazon, &amazon));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn amazon_review_uses_only_the_final_panel_after_a_completed_step() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let page = Page::attach(bridge.clone(), &titled(&tabs, "First").unwrap())
        .await
        .unwrap();
    let url=serve(r#"<title>Apply</title>
    <ul id="my-progress-menu">
    <li data-action="DETAILS"><a aria-label="review completed">Details</a></li>
    <li><a href="javascript:void(0)" id="review">Review and submit</a></li></ul>
    <main><section role="tabpanel" id="DETAILS"><button>Submit application</button></section></main>
    <script>
    window.presses=0;
    document.querySelector('main').onclick=()=>{presses++; document.body.innerHTML='<div data-test-id="application-submitted">Done</div>';};
    document.getElementById("review").onclick=()=>{
      document.querySelector('main').innerHTML='<section role="tabpanel" id="REVIEW_AND_SUBMIT"><button>Submit</button></section>';
    };
    </script>"#).await;
    page.navigate(&url).await.unwrap();
    let system = System::Amazon;
    assert!(!system.shows_submit(&page).await.unwrap());
    let answers = Answers::default();
    let mut report = system.fill(&page, &answers).await.unwrap();
    assert_eq!(report.end, End::Review);
    assert_eq!(page.evaluate("presses").await.unwrap(), 0);
    assert_eq!(
        system
            .submit_completed(&page, &answers, &mut report, &AtomicBool::new(true))
            .await
            .unwrap(),
        Sent::Confirmed
    );
    assert_eq!(page.evaluate("presses").await.unwrap(), 1);
}

/// The answers the user gave from a notification go into the open form. What Maverick entered
/// before and what the user changed in the tab since then stay as they are.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn answers_given_away_from_the_form_fill_only_the_open_questions() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let page = Page::attach(bridge.clone(), &titled(&tabs, "First").unwrap())
        .await
        .unwrap();
    let url = serve(r#"<title>Application</title><form>
        <label for="team">Favorite team</label><input id="team" required>
        <label for="go">Years of Go</label>
        <select id="go" required><option value="">Select</option><option>None</option><option>1 to 3</option><option>More</option></select>
        <label for="pay">Desired pay</label><input id="pay" required>
        <label><input type="checkbox" required id="privacy">I accept the privacy policy</label>
        <button type="submit" onclick="presses++; return false">Submit application</button></form>
        <script>window.presses=0; window.writes=[]; addEventListener("input", e => writes.push(e.target.id), true)</script>"#).await;
    page.navigate(&url).await.unwrap();
    // Nothing here gives a model anything to answer from, so none is asked.
    let mut answers = Answers {
        given: vec![Given {
            question: "Favorite team".into(),
            answer: "Reds".into(),
        }],
        ..Answers::default()
    };
    let (_, report) = generic::fill_with(&page, &answers, &PressTheButton).await.unwrap();
    print_outcomes(&report.outcomes);
    let asked: Vec<_> = report.open_questions();
    let titles: Vec<&str> = asked.iter().map(|question| question.title.as_str()).collect();
    assert_eq!(titles, ["Years of Go", "Desired pay"]);

    page.evaluate("team.value = 'Blues'; writes.length = 0").await.unwrap();
    answers.settled = report.settled();
    answers.given = asked
        .iter()
        .zip(["2", "100000"])
        .map(|(question, typed)| Given {
            question: question.title.clone(),
            answer: question.read_reply(typed).unwrap(),
        })
        .collect();
    let (_, report) = generic::fill_with(&page, &answers, &PressTheButton).await.unwrap();
    print_outcomes(&report.outcomes);
    assert_eq!(report.held_for_the_user(), None);
    assert_eq!(
        page.evaluate("[team.value, go.value, pay.value, privacy.checked, presses, [...new Set(writes)]]")
            .await
            .unwrap(),
        json!(["Blues", "1 to 3", "100000", true, 0, ["go", "pay"]])
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn consents_are_ticked_and_open_questions_block_submit_in_the_browser() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let page = Page::attach(bridge.clone(), &titled(&tabs, "First").unwrap())
        .await
        .unwrap();
    let url = serve(r#"<title>Application</title><form>
        <label for="auth">Do you currently have unrestricted work authorization in the United States?</label>
        <select id="auth" required><option value="">Select</option><option>Yes</option><option>No</option></select>
        <label for="office">Are you able to work in one of our offices?</label>
        <select id="office" required><option value="">Select</option><option>Yes, and I already live in the location listed on the job.</option><option>No</option></select>
        <label><input type="checkbox" required id="privacy">I accept the privacy policy</label>
        <label><input type="checkbox" required id="arb">I agree to binding arbitration</label>
        <button type="submit" onclick="presses++; return false">Submit application</button></form>
        <script>window.presses=0</script>"#).await;
    page.navigate(&url).await.unwrap();
    let answers = Answers::default();
    let (system, mut report) = generic::fill_with(&page, &answers, &PressTheButton).await.unwrap();
    print_outcomes(&report.outcomes);
    assert_eq!(report.outcomes.iter().filter(|o| o.is_open()).count(), 2);
    assert!(matches!(
        system
            .submit_completed(&page, &answers, &mut report, &AtomicBool::new(true))
            .await
            .unwrap(),
        Sent::Unconfirmed(_)
    ));
    assert_eq!(
        page.evaluate("[auth.value,office.value,privacy.checked,arb.checked,presses]")
            .await
            .unwrap(),
        json!(["", "", true, true, 0])
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn veteran_selection_survives_a_replaced_input_but_filter_text_is_not_a_selection() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let page = Page::attach(bridge.clone(), &titled(&tabs, "First").unwrap())
        .await
        .unwrap();
    let url = serve(
        r#"<title>Apply</title><form><label for="vet">Military service</label>
    <div class="select__control"><input id="vet" role="combobox" aria-controls="choices" required>
    <div id="choices" role="listbox" hidden><div role="option">No military service</div></div></div>
    <button type="button">Submit application</button></form>
    <script>
    const input=document.getElementById('vet'), menu=document.getElementById('choices');
    if(location.search==='?protected')menu.firstElementChild.textContent="I do not identify as a protected veteran";
    input.onclick=()=>menu.hidden=false;
    input.onkeydown=e=>{if(e.key==='Escape')menu.hidden=true};
    menu.onclick=()=>{
        menu.hidden=true;
        if(location.search==='?filter')return;
        input.outerHTML='<span class="select__multi-value">'+menu.firstElementChild.textContent+'</span><input id="vet" role="combobox">';
    };
    </script>"#,
    )
    .await;
    for query in ["", "?filter", "?protected"] {
        page.navigate(&format!("{url}{query}")).await.unwrap();
        page.evaluate("window.originalVet = document.getElementById('vet'); true")
            .await
            .unwrap();
        let original = Locator::script("Military service", "window.originalVet");
        let wanted = if query == "?protected" {
            "I am not a protected veteran"
        } else {
            "No military service"
        };
        let result = generic::enter_combobox(&page, &original, wanted).await;
        if query == "?protected" {
            assert!(matches!(result,Ok(label) if label=="I do not identify as a protected veteran"));
        } else if query.is_empty() {
            assert!(matches!(result,Ok(label) if label=="No military service"));
        } else {
            assert!(matches!(result,Err(maverick_core::apply::Problem::Shows(why)) if why.contains("no sign")));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn ashby_fills_revealed_questions_once_and_gives_the_consent_beside_them() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let page = Page::attach(bridge, &titled(&tabs, "First").unwrap()).await.unwrap();
    let url = serve(r#"<title>Application</title>
        <form>
            <div data-field-path="email"><label for="email">Email</label>
            <input type="email" id="email" required></div>
            <button type="button" onclick="presses++">Submit Application</button>
        </form>
        <form><label for="extra">Immigration status</label><input required id="extra"></form>
        <script>
        window.presses = 0;
        const form = document.forms[0];
        document.getElementById('email').addEventListener('input', () => {
            form.insertAdjacentHTML('beforeend', '<div data-field-path="status"><label for="status">Immigration status</label><textarea id="status" required></textarea></div>');
            document.getElementById('status').addEventListener('input', () => {
                form.insertAdjacentHTML('beforeend', '<div data-field-path="petition"><label for="petition">Pending petition?</label><select id="petition" required><option value="">Select</option><option>Yes</option><option>No</option></select></div>');
            }, {once:true});
        }, {once:true});
        </script>"#).await;
    let answers: Answers = serde_json::from_value(json!({
        "name":"Ada Example", "email":"ada@example.com","phone":"5550100","resume":"/nowhere/Ada.pdf",
        "rules":[
            {"any":["immigration status"],"answer":"F-1"},
            {"any":["pending petition"],"answer":"No"},
            {"any":["consent"],"answer":"Yes"}
        ]
    }))
    .unwrap();
    let described = ashby::form(&json!({"data":{"jobPosting":{"title":"Engineer",
        "applicationForm":{"sections":[{"fieldEntries":[{"field":{"path":"email","title":"Email","type":"Email"},"isRequired":true}]}]}}}})).unwrap();
    for consent in [false, true] {
        page.navigate(&url).await.unwrap();
        if consent {
            page.evaluate(r#"document.forms[0].insertAdjacentHTML('beforeend','<fieldset><legend>Data Consent</legend><label><input required name="contact" type="radio">Yes</label><label><input name="contact" type="radio">No</label></fieldset>')"#).await.unwrap();
        }
        let report = ashby::fill_application(&page, &answers, described.clone())
            .await
            .unwrap();
        assert_eq!(report.held_for_the_user(), None, "{report:?}");
        assert_eq!(
            report
                .outcomes
                .iter()
                .filter(|o| matches!(o.result, FieldResult::Filled { .. }))
                .count(),
            3 + usize::from(consent),
            "{report:?}"
        );
        let state = page
            .evaluate(
                r#"[
            document.getElementById('status').value, petition.value, extra.value,
            document.querySelectorAll(':checked:not(option)').length, presses
        ]"#,
            )
            .await
            .unwrap();
        assert_eq!(state, json!(["F-1", "No", "", usize::from(consent), 0]));
    }
}

/// The markup of a live form: no `<form>` element, and real radio buttons and boxes hidden behind
/// drawn ones. Ashby's description names only the email.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn ashby_questions_missing_from_the_description_are_answered_or_reported() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let page = Page::attach(bridge, &titled(&tabs, "First").unwrap()).await.unwrap();
    let url = serve(
        r#"<title>Application</title><style>[type=radio],[type=checkbox]{opacity:0}</style>
        <div data-field-path="email"><label for="email">Email</label><div><input type="email" id="email" required></div></div>
        <div data-field-path="office"><label class="_required_f7cvd_91" for="office">Can you work from the office?</label>
            <div role="group"><button type="button" data-option="yes" aria-pressed="false">Yes</button>
            <button type="button" data-option="no" aria-pressed="false">No</button><input type="checkbox" style="display:none"></div></div>
        <div data-field-path="veteran"><fieldset><label for="veteran">Veteran Status</label>
            <div><span><input type="radio" id="v0" name="v"></span><label for="v0">I am a protected veteran</label></div>
            <div><span><input type="radio" id="v1" name="v"></span><label for="v1">I am not a protected veteran</label></div>
        </fieldset></div>
        <div data-field-path="odd"><label for="odd">Pick a color</label><canvas></canvas></div>
        <script>for (const b of document.querySelectorAll('[data-option]')) b.onclick = () => {
            b.setAttribute('aria-pressed', 'true');
            document.body.insertAdjacentHTML('beforeend', '<div data-field-path="days"><label for="days">Which days?</label><div><input id="days"></div></div>');
        };</script>"#,
    )
    .await;
    let answers: Answers = serde_json::from_value(json!({
        "name":"Ada Example", "email":"ada@example.com","phone":"5550100","resume":"/nowhere/Ada.pdf",
        "rules":[
            {"any":["can you work from the office?"],"answer":"yes"},
            {"any":["veteran status"],"answer":"I am not a protected veteran"},
            {"any":["which days"],"answer":"Monday"}
        ]
    }))
    .unwrap();
    let described = ashby::form(&json!({"data":{"jobPosting":{"title":"Engineer",
        "applicationForm":{"sections":[{"fieldEntries":[{"field":{"path":"email","title":"Email","type":"Email"},"isRequired":true}]}]}}}})).unwrap();
    page.navigate(&url).await.unwrap();
    let report = ashby::fill_application(&page, &answers, described).await.unwrap();
    let seen: Vec<_> = report.outcomes[..4]
        .iter()
        .map(|outcome| {
            let filled = matches!(outcome.result, FieldResult::Filled { .. });
            (outcome.path.as_str(), outcome.required, filled)
        })
        .collect();
    assert_eq!(
        seen,
        [
            ("email", true, true),
            ("office", true, true),
            ("veteran", false, true),
            ("days", false, true),
        ],
        "{report:?}"
    );
    assert_eq!(report.outcomes[4].title, "Pick a color");
    assert!(
        report
            .held_for_the_user()
            .is_some_and(|why| why.contains("Pick a color"))
    );
    let state = page
        .evaluate("[document.getElementById('v1').checked, days.value]")
        .await
        .unwrap();
    assert_eq!(state, json!([true, "Monday"]));
}

/// A choice hidden behind a drawn one, in an optional section a system's description left out.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn a_scan_sees_radio_buttons_hidden_behind_their_labels() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let page = Page::attach(bridge, &titled(&tabs, "First").unwrap()).await.unwrap();
    let url = serve(
        r#"<title>Application</title><style>[type=radio]{opacity:0;position:absolute}</style>
        <h1>Engineer</h1><form><label for="email">Email</label><input type="email" id="email" required>
        <fieldset><label for="none">Veteran Status</label>
            <div><input type="radio" id="v0" name="v"><label for="v0">I am a protected veteran</label></div>
            <div><input type="radio" id="v1" name="v"><label for="v1">I am not a protected veteran</label></div></fieldset>
        <div hidden><input type="radio" id="t0" name="t"><label for="t0">A trap no person sees</label></div>
        <div style="display:none"><label><input type="checkbox" name="later">A survey not shown yet</label></div>
        <button type="button">Submit application</button></form>"#,
    )
    .await;
    let answers: Answers = serde_json::from_value(json!({
        "name":"Ada Example", "email":"ada@example.com","phone":"5550100","resume":"/nowhere/Ada.pdf",
        "rules":[{"any":["veteran status"],"answer":"I am not a protected veteran"}]
    }))
    .unwrap();
    page.navigate(&url).await.unwrap();
    let described = ashby::form(&json!({"data":{"jobPosting":{"title":"Engineer",
        "applicationForm":{"sections":[{"fieldEntries":[{"field":{"path":"email","title":"Email","type":"Email"},"isRequired":true}]}]}}}})).unwrap();
    let report = ashby::fill_application(&page, &answers, described).await.unwrap();
    let titles: Vec<_> = report.outcomes.iter().map(|outcome| outcome.title.as_str()).collect();
    assert_eq!(titles, ["Email", "Veteran Status"], "{report:?}");
    assert_eq!(
        page.evaluate("document.getElementById('v1').checked").await.unwrap(),
        true
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn a_press_never_lands_on_what_moved_under_the_mouse() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let page = Page::attach(bridge, &titled(&tabs, "First").unwrap()).await.unwrap();
    // The mouse arriving moves the wanted row down, and puts another one in its place.
    let url = serve(
        r#"<title>Moving</title><style>button { display: block; height: 40px; width: 200px }</style>
        <div id="list"><button id="wanted">Wanted</button></div>
        <script>
        window.heard = [];
        for (const kind of ['pointerdown', 'mousedown', 'mouseup', 'click'])
            document.addEventListener(kind, (event) => heard.push(kind + ' ' + event.target.id));
        document.getElementById('wanted').addEventListener('mousemove', () => {
            const other = document.createElement('button');
            other.id = 'other';
            document.getElementById('list').prepend(other);
        }, {once: true});
        </script>"#,
    )
    .await;
    page.navigate(&url).await.unwrap();
    page.click(&Locator::css("#wanted")).await.unwrap();
    assert_eq!(
        page.evaluate("[!!document.getElementById('other'), heard]")
            .await
            .unwrap(),
        json!([
            true,
            [
                "pointerdown wanted",
                "mousedown wanted",
                "mouseup wanted",
                "click wanted"
            ]
        ])
    );
    // A press meant for something else later is heard as usual.
    page.click(&Locator::css("#other")).await.unwrap();
    assert_eq!(page.evaluate("heard.at(-1)").await.unwrap(), "click other");
}

/// A dialog that is still opening moves its buttons under every press until it is done.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn a_press_waits_for_a_dialog_that_is_still_opening() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let page = Page::attach(bridge, &titled(&tabs, "First").unwrap()).await.unwrap();
    let url = serve(
        r#"<title>Opening</title><style>button { display: block; height: 20px; width: 200px }</style>
        <div id="list"><button id="wanted">Wanted</button></div>
        <script>
        window.heard = [];
        document.addEventListener('click', (event) => heard.push(event.target.id));
        let opened;
        document.getElementById('wanted').addEventListener('mousemove', () => {
            opened ??= performance.now() + 700;
            if (performance.now() > opened) return;
            const other = document.createElement('button');
            other.id = 'other';
            document.getElementById('list').prepend(other);
        });
        </script>"#,
    )
    .await;
    page.navigate(&url).await.unwrap();
    page.click(&Locator::css("#wanted")).await.unwrap();
    assert_eq!(page.evaluate("heard").await.unwrap(), json!(["wanted"]));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn every_dropdown_a_form_adds_is_opened_and_read_before_it_is_answered() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let page = Page::attach(bridge, &titled(&tabs, "First").unwrap()).await.unwrap();
    // Each list draws its options a moment after it opens, and one at a time, as on a slow computer. The box above
    // the form is no list, though its name says
    // options. The first click on a list opens the one before it, as when the page moves.
    let url = serve(
        r#"<title>Application</title><div class="autofill-options">Autofill imports your profile.</div><form>
        <div data-field-path="email"><label for="email">Email</label><input type="email" id="email" required></div>
        <button type="button">Submit Application</button></form>
        <script>
        const form = document.forms[0];
        document.getElementById('email').addEventListener('input', () => {
            for (let i = 1; i <= 12; i++) {
                const box = document.createElement('div');
                box.innerHTML = `<label for="q${i}">Question ${i}.</label>
                    <input id="q${i}" role="combobox" required><div id="m${i}" role="listbox"></div>`;
                form.append(box);
                const input = box.querySelector('input'), menu = box.lastElementChild;
                const close = () => { menu.replaceChildren(); input.setAttribute('aria-expanded', 'false'); };
                input.setAttribute('aria-expanded', 'false');
                input.onclick = () => {
                    if (i > 1 && !input.missed) {
                        input.missed = true;
                        document.getElementById(`q${i - 1}`).focus();
                        document.getElementById(`q${i - 1}`).click();
                        return;
                    }
                    close();
                    input.setAttribute('aria-expanded', 'true');
                    setTimeout(() => input.setAttribute('aria-controls', menu.id), 250);
                    [`Asian: East Asian`, `Asian: South Asian`, `Only in ${i}`].forEach((text, late) => setTimeout(() => {
                        const option = document.createElement('div');
                        option.setAttribute('role', 'option');
                        option.textContent = text;
                        option.onclick = () => { input.value = text; close(); };
                        menu.append(option);
                    }, 300 + 150 * late));
                };
                input.onkeydown = (event) => { if (event.key === 'Escape') close(); };
            }
        }, {once: true});
        </script>"#,
    )
    .await;
    let answers: Answers = serde_json::from_value(json!({
        "name":"Ada Example", "email":"ada@example.com","phone":"5550100","resume":"/nowhere/Ada.pdf",
        "rules":[{"any":(1..=12).map(|i| format!("Question {i}")).collect::<Vec<_>>(),"answer":"Asian: South Asian"}]
    }))
    .unwrap();
    let described = ashby::form(&json!({"data":{"jobPosting":{"title":"Engineer",
        "applicationForm":{"sections":[{"fieldEntries":[{"field":{"path":"email","title":"Email","type":"Email"},"isRequired":true}]}]}}}})).unwrap();
    page.navigate(&url).await.unwrap();
    let report = ashby::fill_application(&page, &answers, described).await.unwrap();
    assert_eq!(report.held_for_the_user(), None, "{report:?}");
    let read: Vec<_> = (1..=12)
        .map(|i| Kind::Choice {
            options: vec![
                "Asian: East Asian".into(),
                "Asian: South Asian".into(),
                format!("Only in {i}"),
            ],
        })
        .collect();
    let kinds: Vec<_> = report.outcomes[1..]
        .iter()
        .map(|outcome| outcome.question.as_ref().unwrap().kind.clone())
        .collect();
    assert_eq!(kinds, read);
    let shown = page
        .evaluate("[...document.querySelectorAll('[role=combobox]')].map((input) => input.value)")
        .await
        .unwrap();
    assert_eq!(shown, json!(vec!["Asian: South Asian"; 12]));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn ashbys_own_consent_question_gets_a_yes_whatever_the_employer_adds_to_it() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let page = Page::attach(bridge, &titled(&tabs, "First").unwrap()).await.unwrap();
    // The markup of the live question: the radio buttons are not marked as required.
    let url = serve(
        r#"<title>Application</title><form>
        <div data-field-path="email"><label for="email">Email</label><div><input type="email" id="email" required></div></div>
        <div data-field-path="_systemfield_data_consent_ack"><fieldset>
            <label for="_systemfield_data_consent_ack">Data Consent</label>
            <div><p>Do you agree to allow Example Co to contact you about job opportunities for up to 2 years?</p>
            <p><a href="https://example.com/privacy">Recruiting Privacy Policy</a></p></div>
            <div><span><input type="radio" id="ack-0" name="ack"></span><label for="ack-0">I agree</label></div>
            <div><span><input type="radio" id="ack-1" name="ack"></span><label for="ack-1">No, I do not agree</label></div>
        </fieldset></div>
        </form>"#,
    )
    .await;
    let described = ashby::form(&json!({"data":{"jobPosting":{"title":"Engineer",
        "applicationForm":{"sections":[{"fieldEntries":[{"field":{"path":"email","title":"Email","type":"Email"},"isRequired":true}]}]}}}})).unwrap();
    for extra in [false, true] {
        let answers: Answers = serde_json::from_value(json!({
            "name":"Ada Example", "email":"ada@example.com", "phone":"5550100", "resume":"/nowhere/Ada.pdf"
        }))
        .unwrap();
        page.navigate(&url).await.unwrap();
        if extra {
            page.evaluate(
                "document.querySelector('p').insertAdjacentHTML('afterend', '<p>You also agree to marketing.</p>')",
            )
            .await
            .unwrap();
        }
        let report = ashby::fill_application(&page, &answers, described.clone())
            .await
            .unwrap();
        assert_eq!(report.held_for_the_user(), None, "{report:?}");
        let ticked = page
            .evaluate("[document.getElementById('ack-0').checked, document.getElementById('ack-1').checked]")
            .await
            .unwrap();
        assert_eq!(ticked, json!([true, false]));
    }
}

/// Oracle's career sites show a posting beside the site's job search and keep their idle warning in
/// the page while it is hidden. The search box once passed for the whole application, and the
/// warning's heading for the page's own.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn a_search_box_beside_a_posting_is_not_the_application() {
    let mut run = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut run.states, "first tab", |tabs| titled(tabs, "First").is_some()).await;
    let tab = background_tab(&run.bridge, tabs[0].connection).await;
    let page = Page::attach(run.bridge.clone(), &tab).await.unwrap();
    let url = serve(
        r#"<title>Example careers</title>
        <div role=dialog style="display:none"><h1>Are You Still With Us?</h1><button>Stay</button></div>
        <main id=main><h1>Backend Engineer</h1><label>Search jobs<input id=search></label>
        <button id=open hidden>Apply Now</button></main>
        <script>
        window.presses = []; window.sent = false;
        setTimeout(() => { document.getElementById('open').hidden = false; }, 250);
        document.getElementById('open').onclick = () => {
            presses.push('apply');
            main.innerHTML = `<h1>Your details</h1>
                <form onsubmit="window.sent=true; return false">
                <label>First name<input required id=first></label>
                <label>Email<input required type=email id=email></label>
                <label for=terms><input required type=checkbox id=terms style="opacity:0;width:0;height:0;margin:0">
                <span>I agree with the <a href="javascript:void presses.push('terms opened')">terms and
                conditions</a></span></label></form>
                <footer><button onclick="presses.push('submit')">Submit application</button>
                <form><input type=hidden><button>Continue to newsletter</button></form></footer>`;
        };
        </script>"#,
    )
    .await;
    page.navigate(&url).await.unwrap();
    let answers = Answers {
        name: "Ada Example".into(),
        email: "ada@example.com".into(),
        ..Answers::default()
    };
    struct Headings(std::sync::Mutex<Vec<String>>);
    impl ScreenDecider for Headings {
        async fn decide(&self, snapshot: &Snapshot, filled: bool, answers: &Answers) -> Result<ScreenAction, String> {
            self.0.lock().unwrap().push(snapshot.heading.clone());
            PressTheButton.decide(snapshot, filled, answers).await
        }
    }
    let headings = Headings(Default::default());
    let (_, report) = generic::fill_with(&page, &answers, &headings).await.unwrap();
    assert_eq!(*headings.0.lock().unwrap(), ["Backend Engineer"]);
    assert_eq!(
        page.evaluate("[presses, first.value, email.value, terms.checked, sent]")
            .await
            .unwrap(),
        json!([["apply"], "Ada", "ada@example.com", true, false])
    );
    assert_eq!(report.end, End::Page);
    assert!(
        report.outcomes.iter().all(|outcome| !outcome.title.contains("Search")),
        "the job search is no part of the application"
    );
}

/// Some employers' Workday sends a finished application back to the job list and reads that page's
/// name out as an alert. That is no refusal, and a second press could send the application twice.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn a_workday_that_returns_to_its_job_list_is_not_pressed_again_or_called_confirmed() {
    let mut run = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut run.states, "first tab", |tabs| titled(tabs, "First").is_some()).await;
    let tab = background_tab(&run.bridge, tabs[0].connection).await;
    let page = Page::attach(run.bridge.clone(), &tab).await.unwrap();
    let url = serve(
        r#"<title>Review</title><main id=main><h1>Review</h1>
        <button data-automation-id="pageFooterNextButton">Submit</button></main>
        <script>
        window.presses = 0;
        document.querySelector('button').onclick = () => {
            presses++;
            main.insertAdjacentHTML('beforeend', '<div role=alert>Search for Jobs page is loaded</div>');
            setTimeout(() => history.pushState(null, '', '?Job_Application_ID=1'), 1500);
        };
        </script>"#,
    )
    .await;
    page.navigate(&url).await.unwrap();
    let mut report = Report {
        end: End::Review,
        outcomes: vec![],
        model_problem: None,
        first_try_failures: Vec::new(),
        note: None,
    };
    let sent = System::Workday
        .submit_completed(&page, &Answers::default(), &mut report, &AtomicBool::new(true))
        .await
        .unwrap();
    assert!(
        matches!(&sent, Sent::Unconfirmed(why) if why.contains("probably went through")),
        "{sent:?}"
    );
    assert_eq!(page.evaluate("presses").await.unwrap(), 1);
}

/// Oracle draws a step long after Next, keeps its Next button for last, and links the lists of the
/// address: a country empties the rest, and a postal code fills the city and the state.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn an_oracle_step_is_read_once_drawn_and_its_address_goes_in_as_one() {
    let mut run = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut run.states, "first tab", |tabs| titled(tabs, "First").is_some()).await;
    let tab = background_tab(&run.bridge, tabs[0].connection).await;
    let page = Page::attach(run.bridge.clone(), &tab).await.unwrap();
    let url = serve(
        r#"<title>Example careers</title>
        <main id=main><h1>Job application form</h1>
        <label>Email Address<input required type=email id=email></label><button id=next>Next</button></main>
        <ai-assistant-container><button>Expand Career Coach</button>
            <input type=file aria-label="Accept the terms before you can proceed."></ai-assistant-container>
        <script>
        window.presses = []; window.picks = [];
        const base = '/hcmUI/CandidateExperience/en/sites/CX_1/job/42/apply/';
        history.replaceState(null, '', base + 'email');
        const panel = document.createElement('div');
        document.documentElement.append(panel);
        panel.attachShadow({ mode: 'open' }).innerHTML = '<button>Submit</button><input aria-label="Coupon" required>';
        const row = (name, label, inner) => `<div class="input-row geo-hierarchy-form-element">
            <label class="input-row__label input-row__label--required" for=${name}>${label}</label>${inner}</div>`;
        const list = (name, label, geo = true) => row(name, label, `<input id=${name} name=${name} role=combobox
            aria-haspopup=grid aria-controls=${name}-rows aria-expanded=false>
            <button tabindex=-1 aria-expanded=false aria-controls=${name}-rows
                aria-label="Open the drop-down list for ${label}."></button>
            <div id=${name}-rows role=grid></div>`).replace(geo ? '' : ' geo-hierarchy-form-element', '');
        const rows = {
            'country-codes-dropdownphone': ['+1 (Canada)', '+1 (United States)', '+1 (United States Minor Outlying Islands)'],
            country: ['Canada', 'United States', 'United States Minor Outlying Islands'],
            postalCode: ['62701, Otherville, Elsewhere, IL', '62701, Springfield, Sangamon, IL'],
            city: ['Springfield'], state: ['IL'], veteran: ['Yes', 'No'],
        };
        const value = (name) => document.getElementById(name).value;
        const set = (name, text) => { document.getElementById(name).value = text; };
        const draw = () => {
            main.innerHTML = `<h1>Example application, step 1 of 2</h1>
                <div class=input-row><label class="input-row__label input-row__label--required" for=firstName>First Name</label>
                    <input id=firstName></div>
                <div class=phone-row>${list('country-codes-dropdownphone', 'Country code', false)}
                    <input type=tel aria-label="Phone Number"></div>
                ${list('country', 'Country')}
                ${row('addressLine1', 'Address Line 1', '<input id=addressLine1 name=addressLine1 role=combobox aria-haspopup=grid>')}
                ${list('postalCode', 'ZIP Code')}${list('city', 'City')}${list('state', 'State')}
                <div class=input-row><label class="input-row__label input-row__label--required" id=pay-label>Pay range</label>
                    <ul role=list aria-label="Pay range" class=cx-select-pills-container>
                    <li><button aria-pressed=false>50,000 - 79,000</button><li><button aria-pressed=false>80,000 - 109,000</button></ul></div>
                <div class=input-row><label class="input-row__label input-row__label--required">Are you a wizard?</label>
                    <ul role=radiogroup aria-label="Are you a wizard?"><button role=radio aria-checked=false>Yes</button>
                    <button role=radio aria-checked=false>No</button></ul></div>
                <div class=apply-flow-profile-import-awli><input type=file aria-label="Import your profile from resume"></div>
                <div class="input-row apply-flow-esign"><label class="input-row__label input-row__label--required" for=sign>Full Name</label>
                    <input id=sign></div>
                <span role=alert>apply-flow.a11y.dependency-fields-loaded</span>`;
            set('country', 'Canada');
            main.querySelectorAll('[aria-pressed]').forEach((b) => b.onclick = () => b.setAttribute('aria-pressed', b.ariaPressed !== 'true'));
            main.querySelectorAll('[role=radio]').forEach((b) => b.onclick = () => b.setAttribute('aria-checked', 'true'));
            for (const [name, texts] of Object.entries(rows)) {
                const box = document.getElementById(name), grid = document.getElementById(name + '-rows');
                if (!box) continue;
                box.oninput = () => setTimeout(() => {
                    box.setAttribute('aria-expanded', 'true');
                    const kind = name === 'country' ? 'option' : 'gridcell';
                    grid.innerHTML = texts.filter((t) => t.toLowerCase().includes(box.value.toLowerCase()))
                        .map((t) => `<div role=${kind}>${t}</div>`).join('');
                    grid.querySelectorAll('div').forEach((cell) => cell.onclick = () => {
                        picks.push(cell.textContent);
                        box.value = cell.textContent.split(name === 'country' ? '\n' : /, | \(/)[0];
                        box.setAttribute('aria-expanded', 'false'); grid.innerHTML = '';
                        if (name === 'country') ['addressLine1', 'postalCode', 'city', 'state'].forEach((n) => set(n, ''));
                        if (name === 'postalCode') {
                            const parts = cell.textContent.split(', ');
                            set('city', parts[1]); set('state', parts[3]);
                        }
                    });
                }, 200);
            }
        };
        next.onclick = () => {
            presses.push('next');
            setTimeout(() => {
                history.pushState(null, '', base + 'section/1');
                main.innerHTML = '<h1>Example application, step 1 of 2</h1><input aria-label="Loading screen">';
                setTimeout(draw, 3000);
                setTimeout(() => main.insertAdjacentHTML('beforeend', '<button onclick="presses.push(\'last\')">Next</button>'), 5000);
            }, 8000);
        };
        </script>"#,
    )
    .await;
    page.navigate(&url).await.unwrap();
    let answers: Answers = serde_json::from_value(json!({
        "name": "Ada Example", "email": "ada@example.com", "phone": "+12175550123",
        "address": { "street": "1 Main Street", "city": "Springfield", "region": "Illinois",
                     "postal_code": "62701", "country": "United States of America" },
        "rules": [{ "any": ["pay range"], "answer": "80,000 - 109,000" }, { "any": ["are you a wizard?"], "answer": "No" }],
    }))
    .unwrap();
    let (_, report) = generic::fill_with(&page, &answers, &PressTheButton).await.unwrap();
    assert_eq!(
        page.evaluate(
            "[presses, picks, firstName.value, document.querySelector('[type=tel]').value, value('country'), \
             value('addressLine1'), value('postalCode'), value('city'), value('state'), sign.value, \
             [...document.querySelectorAll('[aria-pressed=true], [aria-checked=true]')].map((b) => b.textContent)]"
        )
        .await
        .unwrap(),
        json!([
            ["next", "last"],
            [
                "+1 (United States)",
                "United States",
                "62701, Springfield, Sangamon, IL"
            ],
            "Ada",
            "2175550123",
            "United States",
            "1 Main Street",
            "62701",
            "Springfield",
            "IL",
            "Ada Example",
            ["80,000 - 109,000", "No"]
        ])
    );
    let open: Vec<_> = report
        .outcomes
        .iter()
        .filter(|outcome| outcome.is_open())
        .map(|o| o.title.as_str())
        .collect();
    assert!(open.is_empty(), "{open:?}");
    assert_eq!(page.evaluate("sign.value").await.unwrap(), json!("Ada Example"));
    assert!(
        !report.outcomes.iter().any(|o| [
            "Coupon",
            "Import your profile from resume",
            "Accept the terms before you can proceed."
        ]
        .contains(&o.title.as_str())),
        "extension panels, the assistant and the profile import are no part of the application"
    );
}

/// Oracle names what it saves in an alert before it lists the application, and its last step also
/// has buttons for the steps before.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn an_oracle_submit_counts_once_the_site_lists_the_job() {
    let mut run = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut run.states, "first tab", |tabs| titled(tabs, "First").is_some()).await;
    let connection = tabs[0].connection;
    let url = serve(
        r#"<title>Apply</title><main id=main><h1>Example application, step 2 of 2</h1>
        <button>Next</button><button class="apply-flow-pagination__submit-button">Submit</button></main>
        <script>
        window.presses = 0;
        const site = '/hcmUI/CandidateExperience/en/sites/CX_1/', listed = location.search.slice(1);
        history.replaceState(null, '', site + 'job/42/apply/section/2');
        document.querySelector('.apply-flow-pagination__submit-button').onclick = () => {
            presses++;
            main.innerHTML = '<div role=alert>All set! Saving job application info</div>';
            setTimeout(() => {
                history.pushState(null, '', site + 'my-profile');
                main.innerHTML = `<h1>Profile</h1><p>Example ${listed} Applied on 1/1/2030</p>`;
                if (listed !== '42') main.insertAdjacentHTML('beforeend', '<div role=alert>Something went wrong</div>');
            }, 1500);
        };
        </script>"#,
    )
    .await;
    let check = async |listed: &str, confirmed: bool| {
        let page = open_page(&run.bridge, connection, &format!("{url}?{listed}")).await;
        let sent = System::Generic.submit(&page).await.unwrap();
        assert_eq!(sent == Sent::Confirmed, confirmed, "{sent:?}");
        assert_eq!(page.evaluate("presses").await.unwrap(), 1);
    };
    tokio::join!(check("42", true), check("41", false));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn eightfold_selects_the_phone_code_before_typing_the_number() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch_with_args(
        "data:text/html,<title>First</title>",
        |_| Vec::new(),
        &[
            "--no-proxy-server",
            "--host-resolver-rules=MAP careers.example.test 127.0.0.1, MAP * ~NOTFOUND",
        ],
    );
    let fixture = r#"<title>Fixture</title>
    <code hidden id="pcsx-data">{"domain":"example.test"}</code>
    <script type="application/json" src="/gen/js/pcsxPwa.example.js"></script>
    <fieldset><legend id="contact_phone_legend">Mobile Phone</legend>
    <div id="contact_phone-country-code">
      <input role="combobox" aria-label="Country code" aria-controls="codes" aria-expanded="false" value="(+91) India">
    </div>
    <input id="contact_phone" type="text">
    </fieldset>
    <script>
    window.fetch = async () => ({ok:true, status:200, json: async () => ({status:200,data:{fields:[]}})});
    const code = document.querySelector('[role=combobox]');
    code.onclick = () => {
        code.setAttribute('aria-expanded','true');
        code.insertAdjacentHTML('afterend','<div id="codes" role="listbox"><button role="option">(+1) Canada</button><button role="option">(+1) United States</button></div>');
        document.getElementById('codes').onclick = e => {
            code.value = e.target.textContent;
            code.setAttribute('aria-expanded','false');
            document.getElementById('codes').remove();
        };
    };
    document.getElementById('contact_phone').oninput = () => { window.codeAtInput = code.value; };
    </script>"#;
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let page = Page::attach(bridge.clone(), &titled(&tabs, "First").unwrap())
        .await
        .unwrap();
    // Recent browsers upgrade HTTP even when the hostname resolves to loopback.
    // Fulfill just this fixture's document requests inside the isolated tab.
    let form = "https://careers.example.test/careers/apply";
    let body = page.evaluate(&format!("btoa({})", json!(fixture))).await.unwrap();
    page.send(
        "Fetch.enable",
        json!({"patterns":[{"urlPattern":format!("{form}*"),"resourceType":"Document"}]}),
    )
    .await
    .unwrap();
    let open = async |suffix: &str| {
        let mut events = bridge.events();
        let url = format!("{form}{suffix}");
        let serve = async {
            while let Ok(event) = events.recv().await {
                if event.method == "Fetch.requestPaused" {
                    assert_eq!(event.params["request"]["url"], url);
                    page.send(
                        "Fetch.fulfillRequest",
                        json!({
                            "requestId":event.params["requestId"], "responseCode":200,
                            "responseHeaders":[{"name":"Content-Type","value":"text/html"}], "body":body
                        }),
                    )
                    .await
                    .unwrap();
                    return;
                }
            }
        };
        let (loaded, ()) = timeout(Duration::from_secs(10), async {
            tokio::join!(page.navigate(&url), serve)
        })
        .await
        .unwrap();
        loaded.unwrap();
    };
    open("?pid=123").await;
    let answers = Answers {
        phone: "+1 415 555 0100".into(),
        ..Answers::default()
    };
    let (system, report) = System::Generic
        .fill_resolved(&page, &answers, &AtomicBool::new(false))
        .await
        .unwrap();
    assert_eq!(system, System::Eightfold);
    assert_eq!(page.evaluate("window.codeAtInput").await.unwrap(), "(+1) United States");
    assert_eq!(
        page.evaluate("document.getElementById('contact_phone').value")
            .await
            .unwrap(),
        "4155550100"
    );
    assert!(report.first_try_failures.is_empty(), "{report:?}");
    page.detach().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn eightfold_explains_a_disabled_submit_and_waits_for_a_late_button() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let url = serve(r#"<title>Apply</title>
      <div id="salary_error">Enter a salary</div>
      <button disabled data-test-id="submitApplicationButton" onclick="this.outerHTML='<div id=form-submission-success-message>Sent</div>'">Submit</button>"#).await;
    let page = open_page(&bridge, tabs[0].connection, &url).await;
    let sent = System::Eightfold.submit(&page).await.unwrap();
    assert!(
        matches!(sent, Sent::Unconfirmed(ref why) if why.contains("Enter a salary")),
        "{sent:?}"
    );
    page.evaluate("document.getElementById('salary_error').remove(); setTimeout(()=>document.querySelector('button').disabled=false, 250); true").await.unwrap();
    assert_eq!(System::Eightfold.submit(&page).await.unwrap(), Sent::Confirmed);
    page.detach().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn eightfold_only_retries_a_rejected_form_after_the_answer_changes() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let url = serve(r#"<title>Apply</title>
      <label id="salary_label" for="salary">Salary</label><input type="number" id="salary" required min="100" value="10"><input id="other">
      <button data-test-id="submitApplicationButton">Submit</button>
      <script>
      window.presses=0;
      document.querySelector("button").onclick=()=>{
          presses++;
          if (salary.value === "200") document.body.innerHTML='<div id="form-submission-success-message">Sent</div>';
          else document.body.insertAdjacentHTML('beforeend','<div id="salary_error">Invalid salary</div>');
      };
      </script>"#).await;
    let page = open_page(&bridge, tabs[0].connection, &url).await;
    let submit = async || System::Eightfold.submit(&page).await.unwrap();
    assert!(matches!(submit().await, Sent::Unconfirmed(_)));
    assert_eq!(page.evaluate("presses").await.unwrap(), 0);
    page.evaluate("salary.value='150'").await.unwrap();
    assert!(matches!(submit().await, Sent::Unconfirmed(_)));
    assert_eq!(page.evaluate("presses").await.unwrap(), 1);
    page.evaluate("document.getElementById('salary_error').remove(); other.value='changed'; true")
        .await
        .unwrap();
    assert!(matches!(submit().await, Sent::Unconfirmed(_)));
    assert_eq!(page.evaluate("presses").await.unwrap(), 1);
    page.evaluate("salary.value='200'").await.unwrap();
    assert_eq!(submit().await, Sent::Confirmed);
    assert_eq!(submit().await, Sent::Confirmed);
    assert_eq!(page.evaluate("presses").await.unwrap(), 2);
    page.detach().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn eightfold_checks_new_questions_and_visible_receipts_before_submit() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let url = serve(r#"<title>Apply</title>
      <div hidden id="form-submission-success-message">Thank you</div>
      <fieldset><legend id="consent_legend" class="required-field">Consent</legend>
      <input type="checkbox" id="consent" aria-required="true"></fieldset>
      <button data-test-id="submitApplicationButton" onclick="window.presses++; document.querySelector('div').hidden=false">Submit</button>
      <script>window.presses=0;</script>"#).await;
    let page = open_page(&bridge, tabs[0].connection, &url).await;
    assert!(matches!(
        System::Eightfold.submit(&page).await.unwrap(),
        Sent::Unconfirmed(_)
    ));
    assert_eq!(page.evaluate("presses").await.unwrap(), 0);
    page.evaluate("consent.checked=true").await.unwrap();
    assert_eq!(System::Eightfold.submit(&page).await.unwrap(), Sent::Confirmed);
    assert_eq!(page.evaluate("presses").await.unwrap(), 1);
    page.detach().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn eightfold_does_not_press_twice_while_a_code_is_pending() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch("data:text/html,<title>First</title>");
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let url = serve(r#"<title>Apply</title>
      <button data-test-id="submitApplicationButton" onclick="window.presses++; this.textContent='Verification code'">Submit</button>
      <script>window.presses=0;</script>"#).await;
    let page = open_page(&bridge, tabs[0].connection, &url).await;
    for _ in 0..2 {
        assert!(matches!(
            System::Eightfold.submit(&page).await.unwrap(),
            Sent::Unconfirmed(_)
        ));
        assert_eq!(page.evaluate("presses").await.unwrap(), 1);
    }
    page.detach().await.unwrap();
}

/// A Acme-like Eightfold site at `https://fixture.eightfold.ai` that shows the form only to a
/// signed-in browser. Its session is the browser's, so a sign-in in one tab holds for each tab.
struct SignedInSite {
    signed_in: Arc<std::sync::atomic::AtomicBool>,
    /// The questions requests the pages made, in order.
    asked: Arc<std::sync::Mutex<Vec<String>>>,
}

impl SignedInSite {
    /// Answers every request to the site from the tabs of `bridge`, once each tab enabled `Fetch`.
    fn serve(bridge: &Arc<Bridge>) -> Self {
        use std::sync::atomic::Ordering;
        let site = Self {
            signed_in: Arc::new(AtomicBool::new(false)),
            asked: Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        let (signed_in, asked, bridge) = (site.signed_in.clone(), site.asked.clone(), bridge.clone());
        let mut events = bridge.events();
        tokio::spawn(async move {
            while let Ok(event) = events.recv().await {
                if event.method != "Fetch.requestPaused" {
                    continue;
                }
                let url = event.params["request"]["url"].as_str().unwrap_or_default().to_owned();
                let path = url.trim_start_matches("https://fixture.eightfold.ai");
                let pid = path
                    .split("pid=")
                    .nth(1)
                    .unwrap_or("")
                    .split('&')
                    .next()
                    .unwrap_or("")
                    .to_owned();
                let (status, kind, body) = if url.starts_with("https://accounts.google.com/") {
                    let html = r#"<!doctype html><h1>Choose an account</h1>
                        <div role="link" data-identifier="other@example.org" onclick="window.picked='wrong'">Other</div>
                        <div role="link" data-identifier="Ada@Example.org" onclick="if(event.isTrusted)selectMe()">Ada</div>
                        <script>
                        let mode = location.search.slice(1);
                        function returning() {
                            document.body.innerHTML = "<h1>You're signing back in to eightfold.ai</h1><p>" +
                                (mode === "wrong" ? "other@example.org" : "ada@example.org") + "</p>" +
                                (mode === "consent" ? "<p>Requests access to your files</p>" : "") +
                                '<button>Cancel</button><button onclick="selectMe()">Continue</button>';
                        }
                        if (location.pathname === '/signin/oauth/id') returning();
                        const row = document.querySelector('[data-identifier^=Ada]');
                        if (mode === "duplicate") document.body.append(row.cloneNode(true));
                        if (mode === "missing") row.remove();
                        function selectMe() {
                          window.picked = "picked";
                          if (mode === "popup") { history.replaceState(null, "", "/signin/oauth/id?back"); mode="back"; returning(); return; }
                          if (mode === "back") opener.postMessage("selected", "https://fixture.eightfold.ai");
                          if (mode === "ok") location.replace("https://fixture.eightfold.ai/candidate/return");
                        }
                        </script>"#;
                    (200, "text/html", html.to_string())
                } else if path == "/candidate/return" {
                    signed_in.store(true, Ordering::SeqCst);
                    (
                        200,
                        "text/html",
                        "<script>location.replace('/careers/apply?pid=4')</script>".into(),
                    )
                } else if path.starts_with("/candidate/session") {
                    signed_in.store(true, Ordering::SeqCst);
                    (200, "application/json", r#"{"status":200}"#.to_owned())
                } else if path.starts_with("/api/application/v2/questions") {
                    asked.lock().unwrap().push(path.to_owned());
                    let logged_out = path.contains("user_mode=logged_out_candidate");
                    if logged_out || !signed_in.load(Ordering::SeqCst) {
                        (
                            401,
                            "application/json",
                            r#"{"status":401,"error":{"message":"Login required"}}"#.to_owned(),
                        )
                    } else {
                        let questions = json!({"status": 200, "data": {
                            "fields": [{"questions": [{"questionId": "firstname", "type": "text", "required": true}]}],
                            "positions": [{"name": "Network Engineer", "locations": ["Denver"]}],
                        }});
                        (200, "application/json", questions.to_string())
                    }
                } else if path.starts_with("/api/apply/v2/jobs/") {
                    (
                        200,
                        "application/json",
                        r#"{"job_description":"Runs networks."}"#.to_owned(),
                    )
                } else if path.starts_with("/careers/apply") {
                    let page = SIGNED_IN_SITE
                        .replace("SIGNED", &signed_in.load(Ordering::SeqCst).to_string())
                        .replace("PID", &pid);
                    (200, "text/html", page)
                } else {
                    (404, "text/plain", "Not found".to_owned())
                };
                let fulfill = Command::Debug {
                    tab_id: event.tab_id,
                    command: "Fetch.fulfillRequest".into(),
                    params: json!({
                        "requestId": event.params["requestId"],
                        "responseCode": status,
                        "responseHeaders": [{"name": "Content-Type", "value": kind}],
                        "body": base64::engine::general_purpose::STANDARD.encode(body),
                    }),
                };
                let _ = bridge.request(event.connection, &fulfill).await;
            }
        });
        site
    }

    /// A background tab whose requests to the site the site answers.
    async fn tab(bridge: &Arc<Bridge>, connection: bridge::ConnectionId) -> Page {
        let page = Page::attach(bridge.clone(), &background_tab(bridge, connection).await)
            .await
            .unwrap();
        page.send(
            "Fetch.enable",
            json!({"patterns": [{"urlPattern": "https://fixture.eightfold.ai/*"}, {"urlPattern":"https://accounts.google.com/*"}]}),
        )
        .await
        .unwrap();
        page
    }
}

/// Its application, as the site renders it: the form for a signed-in browser, else a sign-in.
/// A signed-in page still offers to sign in with LinkedIn, to link a profile.
const SIGNED_IN_SITE: &str = r#"<!doctype html><title>Apply</title><div id="root"></div>
<script>
const ask = (mode) => fetch(`/api/application/v2/questions?domain=fixture.com&pids=PID&user_mode=${mode}`, { credentials: "include" });
const form = () => { document.getElementById("root").innerHTML = '<button>Sign in with LinkedIn</button><div><label id="Contact_Information_firstname_label" class="required-field">First Name</label><input id="Contact_Information_firstname"></div>'; };
const wall = () => { document.getElementById("root").innerHTML = '<p>You need to be logged in to apply.</p><button>Sign in with email</button><button onclick="signInHere()">Sign in using Google</button>'; };
// Signs in without loading the page again, as a sign-in in a dialog does.
window.signInHere = async () => {
    if (PID === 8) {
        window.addEventListener("message", async e => {
            if (e.origin !== "https://accounts.google.com" || e.data !== "selected") return;
            await fetch("/candidate/session"); await ask("logged_in_candidate"); form();
        });
        const popup = window.open("about:blank", "_blank");
        popup.document.title = "Account window";
        return;
    }
    if (PID === 9 || PID === 10) {
        location.href = "https://accounts.google.com/signin/oauth/id?" + (PID === 9 ? "wrong" : "consent");
        return;
    }
    if (PID >= 4) {
        const path = PID === 7 ? "challenge/pwd" : "accountchooser";
        const mode = ["ok", "duplicate", "missing", "challenge"][PID - 4];
        location.href = "https://accounts.google.com/v3/signin/" + path + "?" + mode;
        return;
    }
    if (PID === 3) {
        sessionStorage.attempts = Number(sessionStorage.attempts || 0) + 1;
        history.pushState(null, "", "/candidate/login");
        return;
    }
    await fetch("/candidate/session"); await ask("logged_in_candidate"); form(); return true; };
(async () => { if (SIGNED) { await ask("logged_in_candidate"); form(); } else { await ask("logged_out_candidate"); wall(); } })();
</script>"#;

/// Two Acme applications behind one sign-in. The first tab signs in without loading again, so it
/// holds the request its page made while signed out. The second tab still shows the sign-in from
/// before. Both fill, from the questions of the signed-in session.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn eightfold_forms_go_on_with_the_session_a_sign_in_left() {
    let Running {
        bridge,
        mut states,
        scratch: _scratch,
        _browser,
    } = launch_with_args(
        "data:text/html,<title>First</title>",
        |_| Vec::new(),
        &[
            "--no-proxy-server",
            "--host-resolver-rules=MAP fixture.eightfold.ai 127.0.0.1, MAP * ~NOTFOUND",
        ],
    );
    let tabs = wait_for(&mut states, "the tab listed", |tabs| titled(tabs, "First").is_some()).await;
    let connection = tabs[0].connection;
    let site = SignedInSite::serve(&bridge);
    let answers = Answers {
        name: "Ada Example".into(),
        ..Answers::default()
    };
    let shows_wall = "document.body.innerText.includes('need to be logged in')";
    let walled = async |pid: u32| {
        let page = SignedInSite::tab(&bridge, connection).await;
        page.navigate(&format!("https://fixture.eightfold.ai/careers/apply?pid={pid}"))
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while page.evaluate(shows_wall).await.unwrap() != true {
            assert!(std::time::Instant::now() < deadline, "the sign-in shows");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        page
    };
    let (first, second) = (walled(1).await, walled(2).await);

    // A tab nobody signed in from asks again after a fresh load, and stops at the sign-in.
    let mut elsewhere = answers.clone();
    elsewhere.eightfold_google_sites.push("another.eightfold.ai".into());
    let refused = System::Eightfold.fill(&second, &elsewhere).await;
    assert!(matches!(refused, Err(FillError::SignIn(_))), "{refused:?}");

    let mut google = answers.clone();
    google.eightfold_google_sites.push("fixture.eightfold.ai".into());
    let cancelled = walled(3).await;
    for _ in 0..2 {
        let result = System::Eightfold.fill(&cancelled, &google).await;
        assert!(matches!(result, Err(FillError::SignIn(_))), "{result:?}");
        assert_eq!(cancelled.evaluate("sessionStorage.attempts").await.unwrap(), "1");
        cancelled
            .navigate("https://fixture.eightfold.ai/careers/apply?pid=3")
            .await
            .unwrap();
    }
    let mut handed_back = google.clone();
    handed_back.handed_back = true;
    for _ in 0..2 {
        let result = System::Eightfold.fill(&cancelled, &handed_back).await;
        assert!(matches!(result, Err(FillError::SignIn(_))));
        assert_eq!(cancelled.evaluate("sessionStorage.attempts").await.unwrap(), "2");
        cancelled
            .navigate("https://fixture.eightfold.ai/careers/apply?pid=3")
            .await
            .unwrap();
    }
    cancelled.detach().await.unwrap();
    let filled_first = |report: &Report, page_value: serde_json::Value| {
        assert_eq!(page_value, "Ada", "{report:?}");
        assert!(
            report
                .outcomes
                .iter()
                .any(|outcome| outcome.title == "First Name" && matches!(outcome.result, FieldResult::Filled { .. })),
            "{report:?}"
        );
    };
    let first_name = "document.getElementById('Contact_Information_firstname').value";
    let report = System::Eightfold.fill(&first, &google).await.unwrap();
    filled_first(&report, first.evaluate(first_name).await.unwrap());

    // The second tab still shows the sign-in from before, and the session holds for it too.
    assert_eq!(second.evaluate(shows_wall).await.unwrap(), true);
    let report = System::Eightfold.fill(&second, &answers).await.unwrap();
    filled_first(&report, second.evaluate(first_name).await.unwrap());
    let asked = site.asked.lock().unwrap().clone();
    assert!(
        asked
            .iter()
            .any(|path| path.contains("pids=2&user_mode=logged_in_candidate")),
        "{asked:?}"
    );
    first.detach().await.unwrap();
    second.detach().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn eightfold_selects_google_in_the_window_opened_by_the_application() {
    let mut run = launch_eightfold_fixture();
    let tabs = wait_for(&mut run.states, "first tab", |tabs| !tabs.is_empty()).await;
    let site = SignedInSite::serve(&run.bridge);
    let page = SignedInSite::tab(&run.bridge, tabs[0].connection).await;
    page.navigate("https://fixture.eightfold.ai/careers/apply?pid=8")
        .await
        .unwrap();
    let answers = Answers {
        name: "Ada Example".into(),
        email: "ada@example.org".into(),
        eightfold_google_sites: vec!["fixture.eightfold.ai".into()],
        eightfold_google_account: Some("ada@example.org".into()),
        ..Answers::default()
    };
    let open = async {
        let tabs = wait_for(&mut run.states, "account window", |tabs| {
            titled(tabs, "Account window").is_some()
        })
        .await;
        let popup = Page::attach(run.bridge.clone(), &titled(&tabs, "Account window").unwrap())
            .await
            .unwrap();
        popup
            .send(
                "Fetch.enable",
                json!({"patterns":[{"urlPattern":"https://accounts.google.com/*"}]}),
            )
            .await
            .unwrap();
        popup
            .navigate("https://accounts.google.com/signin/oauth/chooseaccount?popup")
            .await
            .unwrap();
        popup.detach().await.unwrap();
    };
    let (result, ()) = tokio::join!(System::Eightfold.fill(&page, &answers), open);
    result.unwrap();
    assert!(site.signed_in.load(std::sync::atomic::Ordering::SeqCst));
    page.detach().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn eightfold_selects_only_the_saved_google_account() {
    let mut run = launch_eightfold_fixture();
    let tabs = wait_for(&mut run.states, "first tab", |tabs| !tabs.is_empty()).await;
    let site = SignedInSite::serve(&run.bridge);
    let answers = Answers {
        name: "Ada Example".into(),
        email: "ada@example.org".into(),
        eightfold_google_sites: vec!["fixture.eightfold.ai".into()],
        eightfold_google_account: Some("ada@example.org".into()),
        ..Answers::default()
    };
    for pid in [5, 6, 7, 9, 10, 4] {
        let page = SignedInSite::tab(&run.bridge, tabs[0].connection).await;
        page.navigate(&format!("https://fixture.eightfold.ai/careers/apply?pid={pid}"))
            .await
            .unwrap();
        let result = System::Eightfold.fill(&page, &answers).await;
        if pid == 4 {
            result.unwrap();
            assert!(site.signed_in.load(std::sync::atomic::Ordering::SeqCst));
            assert_eq!(
                page.evaluate("document.getElementById('Contact_Information_firstname').value")
                    .await
                    .unwrap(),
                "Ada"
            );
        } else {
            assert!(matches!(result, Err(FillError::SignIn(_))), "{result:?}");
            assert_eq!(
                page.evaluate("location.hostname === 'accounts.google.com' && !window.picked")
                    .await
                    .unwrap(),
                true
            );
        }
        page.detach().await.unwrap();
    }
}

/// Opens a local Eightfold application in a fresh tab. The fixture's document is served inside
/// the tab for `https://fixture.eightfold.ai/careers/apply?pid=1`, so no live site is reached.
/// The fixture answers the page's request for the questions with `questions`, a JSON array of
/// Eightfold question sections.
async fn open_eightfold_fixture(run: &mut Running, body: &str, questions: &str) -> Page {
    let tabs = wait_for(&mut run.states, "the tab listed", |tabs| {
        titled(tabs, "First").is_some()
    })
    .await;
    let page = Page::attach(run.bridge.clone(), &titled(&tabs, "First").unwrap())
        .await
        .unwrap();
    let fixture = format!(
        r#"<title>Fixture</title>{body}<script>
        window.fetch = async () => ({{ ok: true, status: 200, json: async () => ({{
            status: 200, data: {{ fields: {questions}, positions: [{{ name: "Engineer", locations: ["Remote"] }}] }},
        }}) }});
        </script>"#
    );
    let url = "https://fixture.eightfold.ai/careers/apply?pid=1";
    let encoded = page
        .evaluate(&format!("btoa(unescape(encodeURIComponent({})))", json!(fixture)))
        .await
        .unwrap();
    page.send(
        "Fetch.enable",
        json!({"patterns":[{"urlPattern":"https://fixture.eightfold.ai/careers/apply*","resourceType":"Document"}]}),
    )
    .await
    .unwrap();
    let mut events = run.bridge.events();
    let serve = async {
        while let Ok(event) = events.recv().await {
            if event.method == "Fetch.requestPaused" {
                page.send(
                    "Fetch.fulfillRequest",
                    json!({
                        "requestId":event.params["requestId"], "responseCode":200,
                        "responseHeaders":[{"name":"Content-Type","value":"text/html"}], "body":encoded
                    }),
                )
                .await
                .unwrap();
                return;
            }
        }
    };
    let (loaded, ()) = timeout(Duration::from_secs(10), async {
        tokio::join!(page.navigate(url), serve)
    })
    .await
    .unwrap();
    loaded.unwrap();
    page
}

fn launch_eightfold_fixture() -> Running {
    launch_with_args(
        "data:text/html,<title>First</title>",
        |_| Vec::new(),
        &[
            "--no-proxy-server",
            "--host-resolver-rules=MAP fixture.eightfold.ai 127.0.0.1, MAP * ~NOTFOUND",
        ],
    )
}

fn eightfold_answers(resume: Option<&Path>) -> Answers {
    let mut answers = json!({
        "name": "Ada Example",
        "email": "ada@example.com",
        "phone": "+1 415 555 0100",
        "address": {
            "street": "1 Example Way", "city": "Springfield", "region": "Illinois",
            "postal_code": "62701", "country": "United States of America",
        },
    });
    if let Some(resume) = resume {
        answers["resume"] = json!(resume);
    }
    serde_json::from_value(answers).unwrap()
}

/// A country list that loads its options from a query and shows none until something is typed
/// (and none for a long name), a state that stays disabled until the country is chosen and then
/// loads its options a moment later, and a city question that appears after the state.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn eightfold_fills_a_searched_country_then_its_state_and_a_late_city() {
    let mut run = launch_eightfold_fixture();
    let page = open_eightfold_fixture(
        &mut run,
        r##"
        <div class="q"><label id="Contact_firstname_label" class="required-x">First name</label><input id="Contact_firstname"></div>
        <div class="q"><label id="Contact_country_label" class="required-x">Country</label>
          <div id="Contact_country"><input role="combobox" aria-controls="countries" aria-expanded="false" autocomplete="off"></div>
          <div id="countries" role="listbox"></div></div>
        <div class="q"><label id="Contact_state_label" class="required-x">State</label>
          <div id="Contact_state"><input role="combobox" aria-controls="states" aria-expanded="false" disabled aria-disabled="true"></div>
          <div id="states" role="listbox"></div></div>
        <div id="late"></div>
        <script>
        const country = document.querySelector("#Contact_country input");
        const state = document.querySelector("#Contact_state input");
        const countries = document.getElementById("countries"), states = document.getElementById("states");
        const option = (name) => `<div role="option">${name}</div>`;
        let timer;
        country.addEventListener("input", () => {
            clearTimeout(timer);
            const query = country.value.toLowerCase();
            timer = setTimeout(() => {
                // The list answers only for a query, and only for names that hold it.
                countries.innerHTML = !query ? "" : ["Canada", "United Kingdom", "United States"]
                    .filter((name) => name.toLowerCase().includes(query)).map(option).join("");
                country.setAttribute("aria-expanded", String(countries.children.length > 0));
            }, 150);
        });
        countries.addEventListener("click", (event) => {
            if (event.target.getAttribute("role") !== "option") return;
            country.value = event.target.textContent;
            countries.innerHTML = "";
            country.setAttribute("aria-expanded", "false");
            setTimeout(() => { state.disabled = false; state.setAttribute("aria-disabled", "false"); }, 700);
        });
        state.addEventListener("click", () => {
            setTimeout(() => { states.innerHTML = ["Illinois", "Iowa"].map(option).join(""); state.setAttribute("aria-expanded", "true"); }, 200);
        });
        states.addEventListener("click", (event) => {
            if (event.target.getAttribute("role") !== "option") return;
            state.value = event.target.textContent;
            states.innerHTML = "";
            state.setAttribute("aria-expanded", "false");
            setTimeout(() => {
                document.getElementById("late").innerHTML =
                    '<div class="q"><label id="Contact_city_label" class="required-x">City</label><input id="Contact_city"></div>';
            }, 1500);
        });
        </script>"##,
        r#"[{"questions":[
            {"questionId":"firstname","type":"text","required":true},
            {"questionId":"country","type":"select","required":true,"selectOptions":{"apiEndpoint":"/countries"}},
            {"questionId":"state","type":"select","required":true,"selectOptions":{"apiEndpoint":"/states"}},
            {"questionId":"city","type":"text","required":true}
        ]}]"#,
    )
    .await;
    let report = System::Eightfold.fill(&page, &eightfold_answers(None)).await.unwrap();
    let value = async |id: &str| {
        page.evaluate(&format!(
            "document.getElementById('{id}')?.value ?? document.querySelector('#{id} input').value"
        ))
        .await
        .unwrap()
    };
    assert_eq!(value("Contact_country").await, "United States");
    assert_eq!(value("Contact_state").await, "Illinois");
    assert_eq!(value("Contact_city").await, "Springfield");
    assert_eq!(value("Contact_firstname").await, "Ada");
    assert!(report.first_try_failures.is_empty(), "{:?}", report.first_try_failures);
    let failed: Vec<_> = report
        .outcomes
        .iter()
        .filter(|outcome| matches!(outcome.result, FieldResult::Failed(_)))
        .collect();
    assert!(failed.is_empty(), "{failed:?}");
    page.detach().await.unwrap();
}

/// Eightfold reads the resume into the form some seconds after it shows the file, and it then
/// wipes what Maverick entered meanwhile. The read comes after Maverick filled the phone, so the
/// phone must be entered again, while a last name the user typed in the meantime must stay.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn eightfold_enters_a_phone_a_late_resume_read_wiped_and_keeps_what_the_user_typed() {
    let mut run = launch_eightfold_fixture();
    let resume = run.scratch.path().join("Ada-Example-Resume.pdf");
    fs::write(&resume, BLANK_PDF).unwrap();
    let page = open_eightfold_fixture(
        &mut run,
        r##"
        <div class="q"><label id="Resume_resume_label" class="required-x">Resume</label>
          <div id="Resume_resume"><input type="file" id="resumeFile"><span id="shown"></span></div></div>
        <div class="q"><label id="Contact_firstname_label" class="required-x">First name</label><input id="Contact_firstname"></div>
        <div class="q"><label id="Contact_lastname_label" class="required-x">Last name</label><input id="Contact_lastname"></div>
        <div class="q"><label id="Contact_phone_label" class="required-x">Phone</label><input id="Contact_phone" type="tel"></div>
        <div id="agreement" hidden style="position:fixed;inset:0;background:#fff;z-index:9">
          <button id="confirmUploadResume" type="button">I Agree</button></div>
        <script>
        const phone = document.getElementById("Contact_phone"), last = document.getElementById("Contact_lastname");
        document.getElementById("resumeFile").addEventListener("change", () => {
            // The privacy agreement shows after the file, as on a live form.
            setTimeout(() => { document.getElementById("agreement").hidden = false; }, 800);
        });
        document.getElementById("confirmUploadResume").addEventListener("click", () => {
            document.getElementById("agreement").hidden = true;
            document.getElementById("shown").textContent = document.getElementById("resumeFile").files[0].name;
            // The user fixes the last name once Maverick has typed it.
            const watch = setInterval(() => {
                if (last.value === "Example") { clearInterval(watch); setTimeout(() => { last.value = "Lovelace"; }, 400); }
            }, 100);
            // The read lands well after the form holds the phone, and wipes it.
            const started = Date.now();
            const read = setInterval(() => {
                if (Date.now() - started > 5000 && phone.value !== "") {
                    clearInterval(read);
                    phone.value = "";
                    window.wiped = true;
                }
            }, 100);
        });
        </script>"##,
        r#"[{"questions":[
            {"questionId":"resume","type":"resumeUpload","required":true},
            {"questionId":"firstname","type":"text","required":true},
            {"questionId":"lastname","type":"text","required":true},
            {"questionId":"phone","type":"phone","required":true}
        ]}]"#,
    )
    .await;
    let report = System::Eightfold
        .fill(&page, &eightfold_answers(Some(&resume)))
        .await
        .unwrap();
    let value = async |id: &str| {
        page.evaluate(&format!("document.getElementById('{id}').value"))
            .await
            .unwrap()
    };
    assert_eq!(
        page.evaluate("window.wiped === true").await.unwrap(),
        true,
        "the late read never ran"
    );
    assert_eq!(value("Contact_phone").await, "4155550100");
    assert_eq!(value("Contact_lastname").await, "Lovelace", "the user's edit stays");
    assert_eq!(value("Contact_firstname").await, "Ada");
    assert!(
        report.note.as_deref().unwrap_or_default().contains("privacy agreement"),
        "{:?}",
        report.note
    );
    assert!(report.first_try_failures.is_empty(), "{:?}", report.first_try_failures);
    page.detach().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn eightfold_selects_an_option_even_when_the_search_text_matches_exactly() {
    let mut run = launch_eightfold_fixture();
    let page = open_eightfold_fixture(
        &mut run,
        r##"<div class="q"><label id="Contact_country_label" class="required-x">Country</label>
        <div id="Contact_country"><input role="combobox" aria-controls="options" aria-expanded="false"></div>
        <div id="options" role="listbox"></div></div>
        <script>
        const input = document.querySelector("#Contact_country input");
        const list = document.getElementById("options");
        input.oninput = () => {
            list.innerHTML = '<div role="option">United States of America</div>';
            input.setAttribute("aria-expanded", "true");
        };
        list.onclick = e => {
            window.selection = input.value = e.target.textContent;
            list.innerHTML = "";
            input.setAttribute("aria-expanded", "false");
        };
        </script>"##,
        r#"[{"questions":[{"questionId":"country","type":"select","required":true,"selectOptions":{"apiEndpoint":"/countries"}}]}]"#,
    ).await;
    let report = System::Eightfold.fill(&page, &eightfold_answers(None)).await.unwrap();
    assert_eq!(
        page.evaluate("window.selection ?? null").await.unwrap(),
        "United States of America"
    );
    assert!(report.first_try_failures.is_empty(), "{report:?}");
    page.detach().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn eightfold_keeps_a_selected_pill_with_an_empty_search_input() {
    let mut run = launch_eightfold_fixture();
    let page = open_eightfold_fixture(
        &mut run,
        r##"<div class="q"><label id="Contact_country_label" class="required-x">Country</label>
        <div id="Contact_country"><input aria-labelledby="Contact_country_label" role="combobox" aria-required="true" aria-controls="options" aria-expanded="false"></div>
        <div id="options" role="listbox"></div></div>
        <button data-test-id="submitApplicationButton" onclick="this.outerHTML='<div id=form-submission-success-message>Sent</div>'">Submit</button>
        <script>
        const input = document.querySelector("#Contact_country input");
        const list = document.getElementById("options");
        input.oninput = () => {
            list.innerHTML = '<div role="option">United States of America</div>';
            input.setAttribute("aria-expanded", "true");
        };
        list.onclick = e => {
            window.selection = e.target.textContent;
            input.value = "";
            input.insertAdjacentHTML("beforebegin", '<div id="selectPilloptions-option-0">United States of America<button aria-label="Remove United States of America"></button></div>');
            list.innerHTML = "";
            input.setAttribute("aria-expanded", "false");
        };
        </script>"##,
        r#"[{"questions":[{"questionId":"country","type":"select","required":true,"selectOptions":{"apiEndpoint":"/countries"}}]}]"#,
    ).await;
    let report = System::Eightfold.fill(&page, &eightfold_answers(None)).await.unwrap();
    assert_eq!(
        page.evaluate("window.selection ?? null").await.unwrap(),
        "United States of America"
    );
    assert!(report.first_try_failures.is_empty(), "{report:?}");
    let second = System::Eightfold.fill(&page, &eightfold_answers(None)).await.unwrap();
    assert_eq!(
        page.evaluate("document.querySelectorAll('[id^=selectPill]').length")
            .await
            .unwrap(),
        1,
        "{second:?}"
    );
    assert_eq!(System::Eightfold.submit(&page).await.unwrap(), Sent::Confirmed);
    page.detach().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn eightfold_keeps_a_resume_selected_in_a_closed_dropdown() {
    let mut run = launch_eightfold_fixture();
    let page = open_eightfold_fixture(
        &mut run,
        r##"<div class="q"><label id="Resume_resume_label" class="required-x">Upload your resume</label>
        <input role="combobox" aria-expanded="false" aria-invalid="false" value="Selected.pdf">
        <input type="file" onchange="window.changed = true"></div>
        <button data-test-id="submitApplicationButton" onclick="this.outerHTML='<div id=form-submission-success-message>Sent</div>'">Submit</button>"##,
        r#"[{"questions":[{"questionId":"resume","type":"resumeUpload","required":true}]}]"#,
    ).await;
    let report = System::Eightfold.fill(&page, &eightfold_answers(None)).await.unwrap();
    assert_eq!(page.evaluate("!!window.changed").await.unwrap(), false, "{report:?}");
    assert_eq!(System::Eightfold.submit(&page).await.unwrap(), Sent::Confirmed);
    page.detach().await.unwrap();
}

/// A signed-in account offers the resume it kept from an earlier application, here under the same
/// name. The one Maverick picked goes in once, and a failed upload never passes as done.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn eightfold_replaces_the_resume_an_account_kept() {
    let mut run = launch_eightfold_fixture();
    let resume = run.scratch.path().join("Ada.pdf");
    fs::write(&resume, "the picked resume").unwrap();
    let mut page = open_eightfold_fixture(
        &mut run,
        r##"<div class="q"><label id="Resume_resume_label" class="required-x">Upload your resume</label>
        <input role="combobox" aria-expanded="false" aria-invalid="false" value="Ada.pdf">
        <input type="file"></div>
        <button data-test-id="submitApplicationButton" onclick="this.outerHTML='<div id=form-submission-success-message>Sent</div>'">Submit</button>
        <script>
        window.uploads = [];
        document.querySelector("input[type=file]").onchange = async (event) => {
            const text = await event.target.files[0].text();
            event.target.value = "";
            const request = new XMLHttpRequest();
            request.open("GET", "/api/application/v2/resume_upload?domain=fixture");
            request.onload = () => uploads.push(request.status + " " + text);
            request.send();
        };
        </script>"##,
        r#"[{"questions":[{"questionId":"resume","type":"resumeUpload","required":true}]}]"#,
    )
    .await;
    page.send("Fetch.enable", json!({"patterns":[{"urlPattern":"*/resume_upload*"}]}))
        .await
        .unwrap();
    let mut events = run.bridge.events();
    // A form opened again keeps what it holds, apart from this resume.
    let mut answers = eightfold_answers(Some(&resume));
    let database = run.scratch.path().join("maverick.db");
    let address = "https://fixture.eightfold.ai/careers/job/1";
    Draft::load(&database, address, &mut answers, false).unwrap();
    page.draft = Some(Draft::load(&database, address, &mut answers, true).unwrap());
    let mut statuses = [500, 200].into_iter();
    let answers_uploads = async {
        while let Ok(event) = events.recv().await {
            if event.method != "Fetch.requestPaused" {
                continue;
            }
            tokio::time::sleep(Duration::from_millis(700)).await;
            page.send(
                "Fetch.fulfillRequest",
                json!({"requestId": event.params["requestId"], "responseCode": statuses.next().unwrap(), "body": ""}),
            )
            .await
            .unwrap();
        }
    };
    let fills = async {
        let report = System::Eightfold.fill(&page, &answers).await.unwrap();
        let wanted = json!(["500 the picked resume", "200 the picked resume"]);
        assert_eq!(page.evaluate("window.uploads").await.unwrap(), wanted, "{report:?}");
        assert!(
            matches!(report.outcomes[0].result, FieldResult::Filled { .. }),
            "{report:?}"
        );
        assert_eq!(report.first_try_failures.len(), 1, "{report:?}");
        System::Eightfold.fill(&page, &answers).await.unwrap();
        assert_eq!(page.evaluate("window.uploads").await.unwrap(), wanted);
    };
    tokio::select! {
        () = fills => {}
        () = answers_uploads => panic!("the tab went away"),
    }
    assert_eq!(System::Eightfold.submit(&page).await.unwrap(), Sent::Confirmed);
}

/// Microsoft's agreements are three questions in one fieldset, each a group of one tick box that
/// carries its question's name. The page scan takes them for one group, which the boxes ticked
/// beside it make look answered.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn eightfold_ticks_a_required_agreement_beside_ticked_ones_on_a_form_handed_back() {
    let mut run = launch_eightfold_fixture();
    let page = open_eightfold_fixture(
        &mut run,
        r##"<fieldset><legend>Acknowledgment</legend><div id="all"></div></fieldset>
        <button data-test-id="submitApplicationButton" onclick="this.outerHTML='<div id=form-submission-success-message>Sent</div>'">Submit</button>
        <script>
        window.clicks = [];
        const titles = {
            disclaimer1: "I have read and understand the privacy notice",
            disclaimer2: "By checking this you agree to the Microsoft Data Privacy Notice (DPN).",
            disclaimer3: "I acknowledge receipt of the applicant privacy notice",
        };
        for (const [id, title] of Object.entries(titles)) {
            const name = "Acknowledgment_q_cust_" + id;
            document.getElementById("all").insertAdjacentHTML("beforeend", `<div class="q">
                <legend id="${name}_legend" class="required-x">${title}</legend>
                <div id="${name}"><div><input type="checkbox" id="${name}-yes-0" name="${name}" value="yes" aria-required="true">
                <label for="${name}-yes-0"><span>Yes</span></label></div></div></div>`);
            const box = document.getElementById(name + "-yes-0");
            box.checked = id !== "disclaimer2";
            box.onclick = () => window.clicks.push(id);
        }
        </script>"##,
        r#"[{"questions":[
            {"questionId":"q_cust_disclaimer1","type":"checkbox","required":true},
            {"questionId":"q_cust_disclaimer2","type":"checkbox","required":true},
            {"questionId":"q_cust_disclaimer3","type":"checkbox","required":true}]}]"#,
    )
    .await;
    let mut answers = eightfold_answers(None);
    answers.handed_back = true;
    let report = System::Eightfold.fill(&page, &answers).await.unwrap();
    assert!(report.first_try_failures.is_empty(), "{report:?}");
    assert_eq!(report.held_for_the_user(), None, "{report:?}");
    let second = System::Eightfold.fill(&page, &answers).await.unwrap();
    assert_eq!(
        page.evaluate("window.clicks").await.unwrap(),
        json!(["disclaimer2"]),
        "{report:?} {second:?}"
    );
    assert_eq!(System::Eightfold.submit(&page).await.unwrap(), Sent::Confirmed);
    page.detach().await.unwrap();
}

/// Lists that work as Eightfold's do. The site checks a picked answer only once a key was pressed
/// in the list. Until then it keeps the answer and leaves an older error beside it. A click on the
/// option that is already picked takes it back. `lists` holds `[id, title, shown, kept, error]`.
fn eightfold_lists(lists: &serde_json::Value) -> String {
    format!(
        r##"<div id="all"></div>
        <button data-test-id="submitApplicationButton" onclick="this.outerHTML='<div id=form-submission-success-message>Sent</div>'">Submit</button>
        <script>
        window.picks = [];
        window.kept = {{}};
        for (let [id, title, shown, kept, error] of {lists}) {{
            document.getElementById("all").insertAdjacentHTML("beforeend", `<div class="q">
                <label id="${{id}}_label" class="required-x">${{title}}</label>
                <div id="${{id}}"><input role="combobox" aria-labelledby="${{id}}_label" aria-required="true" aria-controls="${{id}}-list"></div>
                <div id="${{id}}-list" role="listbox"></div><div id="${{id}}_error"></div></div>`);
            const input = document.querySelector(`#${{id}} input`);
            const list = document.getElementById(id + "-list");
            let open = false, pressed = false;
            const draw = () => {{
                input.value = shown;
                input.setAttribute("aria-expanded", open);
                input.setAttribute("aria-invalid", error);
                if (error) input.setAttribute("aria-describedby", id + "_error");
                else input.removeAttribute("aria-describedby");
                document.getElementById(id + "_error").textContent = error ? "Error: Select a value." : "";
                list.innerHTML = open ? ["Yes", "No"].map(text => `<div role="option" aria-selected="${{text === shown}}">${{text}}</div>`).join("") : "";
                window.kept[id] = kept;
            }};
            input.onclick = () => {{ open = true; draw(); }};
            input.onkeydown = event => {{
                pressed = true;
                if (event.key === "Escape") {{ open = false; draw(); }}
            }};
            list.onclick = event => {{
                const text = event.target.textContent;
                window.picks.push(id + ":" + text);
                shown = shown === text ? "" : text;
                open = false;
                if (!shown || shown !== kept) {{
                    if (pressed) {{ kept = shown || null; error = !kept; }}
                    else if (shown) kept = shown;
                }}
                draw();
            }};
            draw();
        }}
        </script>"##
    )
}

const TWO_EIGHTFOLD_LISTS: &str = r#"[{"questions":[
    {"questionId":"legal","type":"select","required":true,"selectOptions":{"choices":[{"label":"Yes"},{"label":"No"}]}},
    {"questionId":"other","type":"select","required":true,"selectOptions":{"choices":[{"label":"Yes"},{"label":"No"}]}}]}]"#;

/// The answer on show may be the user's own, and no saved answer covers it here, so the fill gets
/// the site to take that same answer.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn eightfold_gets_an_old_error_off_an_answer_without_changing_it() {
    let mut run = launch_eightfold_fixture();
    let lists = eightfold_lists(&json!([
        ["Work_legal", "Is the lab open on weekends?", "No", "No", true],
        ["Work_other", "Is the lab open at night?", "No", "No", false],
    ]));
    let page = open_eightfold_fixture(&mut run, &lists, TWO_EIGHTFOLD_LISTS).await;
    let mut answers = eightfold_answers(None);
    answers.handed_back = true;
    let report = System::Eightfold.fill(&page, &answers).await.unwrap();
    assert_eq!(report.held_for_the_user(), None, "{report:?}");
    let picks = page.evaluate("window.picks").await.unwrap();
    assert_eq!(picks, json!(["Work_legal:No", "Work_legal:No"]), "{report:?}");
    System::Eightfold.fill(&page, &answers).await.unwrap();
    assert_eq!(page.evaluate("window.picks").await.unwrap(), picks);
    assert_eq!(
        page.evaluate("window.kept").await.unwrap(),
        json!({"Work_legal": "No", "Work_other": "No"})
    );
    assert_eq!(System::Eightfold.submit(&page).await.unwrap(), Sent::Confirmed);
    page.detach().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn eightfold_picks_an_answer_so_that_the_site_checks_it() {
    let mut run = launch_eightfold_fixture();
    // The second list is empty on screen while the site still keeps the answer it showed before.
    let lists = eightfold_lists(&json!([
        [
            "Work_legal",
            "Are you legally authorized to work in the United States?",
            "",
            null,
            true
        ],
        ["Work_other", "Will you require sponsorship?", "", "Yes", true],
    ]));
    let page = open_eightfold_fixture(&mut run, &lists, TWO_EIGHTFOLD_LISTS).await;
    let mut answers = eightfold_answers(None);
    answers.rules = serde_json::from_value(json!([
        {"any": ["are you legally authorized to work in the united states?"], "answer": "yes"},
        {"any": ["will you require sponsorship?"], "answer": "yes"},
    ]))
    .unwrap();
    let report = System::Eightfold.fill(&page, &answers).await.unwrap();
    assert!(report.first_try_failures.is_empty(), "{report:?}");
    assert_eq!(report.held_for_the_user(), None, "{report:?}");
    assert_eq!(
        page.evaluate("window.kept").await.unwrap(),
        json!({"Work_legal": "Yes", "Work_other": "Yes"})
    );
    let picks = page.evaluate("window.picks").await.unwrap();
    System::Eightfold.fill(&page, &answers).await.unwrap();
    assert_eq!(page.evaluate("window.picks").await.unwrap(), picks);
    assert_eq!(System::Eightfold.submit(&page).await.unwrap(), Sent::Confirmed);
    page.detach().await.unwrap();
}

/// Two countries of the list start with the same digits, and the list names the country in full.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn eightfold_picks_the_whole_calling_code() {
    let mut run = launch_eightfold_fixture();
    let page = open_eightfold_fixture(
        &mut run,
        r##"<fieldset class="q"><legend id="Contact_phone_legend" class="required-x">Phone</legend>
        <div id="Contact_phone-country-code"><input role="combobox" aria-label="Country code" aria-required="true"
            aria-controls="codes" aria-expanded="false"></div>
        <div id="codes" role="listbox"></div>
        <input id="Contact_phone" aria-required="true"></fieldset>
        <button data-test-id="submitApplicationButton" onclick="this.outerHTML='<div id=form-submission-success-message>Sent</div>'">Submit</button>
        <script>
        const input = document.querySelector("#Contact_phone-country-code input");
        const list = document.getElementById("codes");
        const names = ["(+1 268) Antigua and Barbuda", "(+1) Canada", "(+44) United Kingdom", "(+1) United States of America"];
        input.onclick = () => {
            input.setAttribute("aria-expanded", "true");
            list.innerHTML = names.map(name => `<div role="option">${name}</div>`).join("");
        };
        list.onclick = event => {
            input.value = event.target.textContent;
            input.setAttribute("aria-expanded", "false");
            list.innerHTML = "";
        };
        </script>"##,
        r#"[{"questions":[{"questionId":"phone","type":"phone","required":true}]}]"#,
    )
    .await;
    let read = "[document.querySelector('#Contact_phone-country-code input').value, document.getElementById('Contact_phone').value]";
    let wanted = json!(["(+1) United States of America", "4155550100"]);
    let report = System::Eightfold.fill(&page, &eightfold_answers(None)).await.unwrap();
    assert_eq!(page.evaluate(read).await.unwrap(), wanted, "{report:?}");
    assert!(report.first_try_failures.is_empty(), "{report:?}");
    assert_eq!(System::Eightfold.submit(&page).await.unwrap(), Sent::Confirmed);
    page.detach().await.unwrap();
}

/// A list that takes several answers stays open after a pick, and shows each answer as a pill.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn eightfold_picks_from_a_list_that_takes_several_answers() {
    let mut run = launch_eightfold_fixture();
    let page = open_eightfold_fixture(
        &mut run,
        r##"<div class="q"><label id="Work_place_label" class="required-x">Where would you like to apply?</label>
        <div id="Work_place" class="select-module_select-wrapper__a select-module_select-wrapper-multiple__b">
            <input role="combobox" aria-labelledby="Work_place_label" aria-required="true" aria-controls="places" aria-expanded="false" readonly></div>
        <div id="places" role="listbox" aria-multiselectable="true"></div></div>
        <button data-test-id="submitApplicationButton" onclick="this.outerHTML='<div id=form-submission-success-message>Sent</div>'">Submit</button>
        <script>
        const input = document.querySelector("#Work_place input");
        const list = document.getElementById("places");
        const picked = new Set();
        const draw = open => {
            input.setAttribute("aria-expanded", open);
            list.innerHTML = open ? ["Atlanta", "Redmond"].map(name => `<div role="option">${name}</div>`).join("") : "";
            document.querySelectorAll("[id^=selectPill]").forEach(pill => pill.remove());
            for (const name of picked) input.insertAdjacentHTML("beforebegin", `<div id="selectPill-${name}">${name}<button aria-label="Remove ${name}"></button></div>`);
        };
        input.onclick = () => draw(true);
        input.onkeydown = event => { if (event.key === "Escape") draw(false); };
        list.onclick = event => {
            const name = event.target.textContent;
            picked.delete(name) || picked.add(name);
            draw(true);
        };
        </script>"##,
        r#"[{"questions":[{"questionId":"place","type":"multiselect","required":true,
            "multiselectOptions":{"choices":[{"label":"Atlanta"},{"label":"Redmond"}]}}]}]"#,
    )
    .await;
    let mut answers = eightfold_answers(None);
    answers.rules =
        serde_json::from_value(json!([{"any": ["where would you like to apply?"], "answer": "Redmond"}])).unwrap();
    let report = System::Eightfold.fill(&page, &answers).await.unwrap();
    assert_eq!(report.held_for_the_user(), None, "{report:?}");
    assert!(report.first_try_failures.is_empty(), "{report:?}");
    let question = report.outcomes[0].question.as_ref().unwrap();
    assert!(
        matches!(question.kind, maverick_core::answers::Kind::Choices { .. }),
        "{question:?}"
    );
    let read = "[[...document.querySelectorAll('[id^=selectPill]')].map(pill => pill.textContent), document.querySelector('#Work_place input').getAttribute('aria-expanded')]";
    let wanted = json!([["Redmond"], "false"]);
    assert_eq!(page.evaluate(read).await.unwrap(), wanted);
    System::Eightfold.fill(&page, &answers).await.unwrap();
    assert_eq!(page.evaluate(read).await.unwrap(), wanted);
    assert_eq!(System::Eightfold.submit(&page).await.unwrap(), Sent::Confirmed);
    page.detach().await.unwrap();
}

/// The site marks every box of a required group as required, while one ticked box answers it. Two
/// agreements with names of their own are each needed.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn eightfold_submits_a_required_group_with_one_box_ticked() {
    let mut run = launch_eightfold_fixture();
    let page = open_eightfold_fixture(
        &mut run,
        r##"<div class="q"><legend id="Work_shift_legend" class="required-x">Which shifts can you work?</legend>
        <div id="Work_shift" role="group" aria-labelledby="Work_shift_legend">
            <input type="checkbox" id="day" name="Work_shift" aria-required="true"><label for="day">Day</label>
            <input type="checkbox" id="night" name="Work_shift" aria-required="true"><label for="night">Night</label>
        </div></div>
        <div role="group">
            <input type="checkbox" id="terms" name="terms" aria-required="true" checked><label for="terms">Terms</label>
            <input type="checkbox" id="notice" name="notice" aria-required="true"><label for="notice">Notice</label>
        </div>
        <button data-test-id="submitApplicationButton" onclick="this.outerHTML='<div id=form-submission-success-message>Sent</div>'">Submit</button>"##,
        r#"[{"questions":[{"questionId":"shift","type":"checkbox","required":true}]}]"#,
    )
    .await;
    let waits_for = async |name: &str| {
        let sent = System::Eightfold.submit(&page).await;
        assert!(format!("{sent:?}").contains(&format!("Check {name}")), "{sent:?}");
    };
    waits_for("Which shifts can you work?").await;
    page.evaluate("document.getElementById('night').click()").await.unwrap();
    waits_for("Notice").await;
    page.evaluate("document.getElementById('notice').click()")
        .await
        .unwrap();
    assert_eq!(System::Eightfold.submit(&page).await.unwrap(), Sent::Confirmed);
    page.detach().await.unwrap();
}

/// The privacy agreement for the resume can come up while the lists fill, and covers them all.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs MAVERICK_E2E_CHROME"]
async fn eightfold_accepts_an_agreement_that_comes_up_between_two_answers() {
    let mut run = launch_eightfold_fixture();
    let lists = eightfold_lists(&json!([
        ["Work_legal", "Are you authorized to work?", "", null, false],
        ["Work_other", "Will you require sponsorship?", "", null, false],
    ])) + r#"<script>
        document.getElementById("Work_legal-list").addEventListener("click", () => {
            document.body.insertAdjacentHTML("beforeend", `<div id="cover" style="position:fixed;inset:0;background:white">
                <button id="confirmUploadResume" onclick="window.agreed = true; this.parentElement.remove()">I Agree</button></div>`);
        }, { once: true });
        </script>"#;
    let page = open_eightfold_fixture(&mut run, &lists, TWO_EIGHTFOLD_LISTS).await;
    let mut answers = eightfold_answers(None);
    answers.rules = serde_json::from_value(json!([
        {"any": ["are you authorized to work?"], "answer": "yes"},
        {"any": ["will you require sponsorship?"], "answer": "yes"},
    ]))
    .unwrap();
    let report = System::Eightfold.fill(&page, &answers).await.unwrap();
    assert!(report.first_try_failures.is_empty(), "{report:?}");
    assert_eq!(page.evaluate("window.agreed").await.unwrap(), true);
    assert_eq!(System::Eightfold.submit(&page).await.unwrap(), Sent::Confirmed);
    page.detach().await.unwrap();
}
