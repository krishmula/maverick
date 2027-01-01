use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use maverick_core::answers::Answers;
use maverick_core::apply::{End, FieldResult, FillError, Source, System};
use maverick_core::bridge::{self, Bridge, BrowserState, Tab};
use maverick_core::generic::{self, ScreenAction, ScreenDecider, Snapshot};
use maverick_core::page::Page;
use serde_json::{Value, json};
use tokio::time::timeout;

fn send(to: &mut impl Write, message: Value) {
    let body = serde_json::to_vec(&message).unwrap();
    to.write_all(&u32::try_from(body.len()).unwrap().to_ne_bytes()).unwrap();
    to.write_all(&body).unwrap();
}

fn receive(from: &mut impl Read) -> Option<Value> {
    let mut length = [0u8; 4];
    if from.read_exact(&mut length).is_err() {
        return None;
    }
    let mut body = vec![0u8; u32::from_ne_bytes(length) as usize];
    from.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

/// Makes the test's clock go many times as fast as a real one, so the pauses a fill makes for a
/// real page do not hold the tests up. The mock browser answers over a real socket, so the clock
/// moves in small steps, each after a real pause. On a busy computer it slows down too.
/// It needs a test on one thread.
fn speed_up_the_clock() {
    tokio::time::pause();
    tokio::spawn(async {
        loop {
            // A paused clock jumps to the next time limit while the runtime is idle, but not while
            // a blocking task runs.
            let pause = tokio::task::spawn_blocking(|| thread::sleep(Duration::from_millis(1)));
            pause.await.unwrap();
            tokio::time::advance(Duration::from_millis(25)).await;
        }
    });
}

struct ScriptedDecider(Mutex<Vec<ScreenAction>>);

impl ScreenDecider for ScriptedDecider {
    async fn decide(
        &self,
        _snapshot: &Snapshot,
        _already_filled: bool,
        _answers: &Answers,
    ) -> Result<ScreenAction, String> {
        let mut queue = self.0.lock().unwrap();
        if queue.is_empty() {
            Ok(ScreenAction::Stop {
                reason: "done".into(),
                at_review: true,
            })
        } else {
            Ok(queue.remove(0))
        }
    }
}

async fn attach_mock(
    handler: impl Fn(&str, &Value) -> Value + Send + 'static,
) -> (Arc<Bridge>, Page, tempfile::TempDir) {
    let scratch = tempfile::tempdir().unwrap();
    let socket = scratch.path().join("bridge.sock");
    let bridge = Bridge::new();
    let mut states = bridge.subscribe();
    tokio::spawn(bridge.clone().serve(bridge::bind(&socket).unwrap()));

    let mut stream = UnixStream::connect(&socket).unwrap();
    send(
        &mut stream,
        json!({
            "kind": "tabs",
            "tabs": [{ "id": 9, "windowId": 1, "title": "Careers", "url": "https://careers.example.com/jobs/42", "active": true }]
        }),
    );
    let tab: Tab = match &*timeout(
        Duration::from_secs(5),
        states.wait_for(|state| matches!(state, BrowserState::Connected { tabs } if !tabs.is_empty())),
    )
    .await
    .unwrap()
    .unwrap()
    {
        BrowserState::Connected { tabs } => tabs[0].clone(),
        BrowserState::Disconnected => unreachable!(),
    };

    thread::spawn(move || {
        while let Some(request) = receive(&mut stream) {
            let id = request["id"].clone();
            let method = request["method"].as_str().unwrap_or_default();
            let value = match method {
                "debugger.attach" | "debugger.detach" | "ping" => Value::Null,
                "debugger.send" => {
                    let command = request["command"].as_str().unwrap_or_default();
                    let params = &request["params"];
                    handler(command, params)
                }
                _ => Value::Null,
            };
            send(&mut stream, json!({ "kind": "result", "id": id, "value": value }));
        }
    });

    let page = Page::attach(bridge.clone(), &tab).await.unwrap();
    (bridge, page, scratch)
}

fn sample_answers() -> Answers {
    Answers {
        name: "Ada Example".into(),
        email: "ada@example.com".into(),
        phone: "+1 555 0100".into(),
        ..Answers::default()
    }
}

#[tokio::test]
async fn multi_page_generic_flow_clicks_apply_fills_fields_and_blocks_submit() {
    speed_up_the_clock();
    #[derive(Default)]
    struct State {
        screen: usize,
        focused: Option<String>,
        values: HashMap<String, String>,
        clicked_submit: bool,
    }
    let state = Arc::new(Mutex::new(State::default()));
    let state_for_browser = state.clone();

    let (_bridge, page, _scratch) = attach_mock(move |command, params| {
        let mut state = state_for_browser.lock().unwrap();
        match command {
            "Page.getFrameTree" => json!({
                "frameTree": { "frame": { "id": "1", "url": "https://careers.example.com/jobs/42" }, "childFrames": [] }
            }),
            "Input.insertText" => {
                if let Some(id) = state.focused.clone() {
                    state.values.insert(id, params["text"].as_str().unwrap_or_default().to_owned());
                }
                json!({})
            }
            "Input.dispatchMouseEvent" => {
                if params["type"] == "mouseReleased" {
                    let y = params["y"].as_f64().unwrap_or(0.0);
                    if (y - 100.0).abs() < 1.0 && state.screen == 0 {
                        // Clicked "Apply Now" on job description -> move to form page.
                        state.screen = 1;
                    } else if (y - 200.0).abs() < 1.0 && state.screen == 1 {
                        // Clicked "Next" on form page -> move to review page.
                        state.screen = 2;
                    } else if (y - 300.0).abs() < 1.0 {
                        state.clicked_submit = true;
                    }
                }
                json!({})
            }
            "Runtime.evaluate" => {
                let expr = params["expression"].as_str().unwrap_or_default();
                let value = if expr.contains("window.__maverickElements = registry") {
                    match state.screen {
                        0 => json!({
                            "url": "https://careers.example.com/jobs/42",
                            "title": "Backend Engineer - Example Co",
                            "heading": "Backend Engineer",
                            "description": "Build Rust services.",
                            "iframeUrls": [],
                            "closed": false,
                            "captcha": false,
                            "signIn": false,
                            "errors": [],
                            "buttons": [{ "id": "b1", "text": "Apply Now", "disabled": false }],
                            "fields": []
                        }),
                        1 => json!({
                            "url": "https://careers.example.com/jobs/42/apply",
                            "title": "Apply - Backend Engineer",
                            "heading": "Your details",
                            "description": "",
                            "iframeUrls": [],
                            "closed": false,
                            "captcha": false,
                            "signIn": false,
                            "errors": [],
                            "buttons": [{ "id": "b2", "text": "Next", "disabled": false }],
                            "fields": [
                                { "id": "f1", "widget": "text", "label": "First Name", "required": true, "held": false, "autocomplete": "given-name" },
                                { "id": "f2", "widget": "email", "label": "Email", "required": true, "held": false }
                            ],
                            "stepLists": [{ "labels": ["Your details", "Review"], "current": 0 }]
                        }),
                        _ => json!({
                            "url": "https://careers.example.com/jobs/42/review",
                            "title": "Review application",
                            "heading": "Review and submit",
                            "description": "",
                            "iframeUrls": [],
                            "closed": false,
                            "captcha": false,
                            "signIn": false,
                            "errors": [],
                            "buttons": [
                                { "id": "b3", "text": "Submit Application", "disabled": false },
                                { "id": "b4", "text": "Continue", "disabled": false }
                            ],
                            "fields": []
                        }),
                    }
                } else if expr.contains("element.focus()") {
                    for id in ["f1", "f2"] {
                        if expr.contains(&format!("\"{id}\"")) {
                            state.focused = Some(id.to_owned());
                        }
                    }
                    json!("focused")
                } else if expr.contains("elementFromPoint") {
                    if expr.contains("\"b1\"") {
                        json!({ "x": 50.0, "y": 100.0 })
                    } else if expr.contains("\"b2\"") {
                        json!({ "x": 50.0, "y": 200.0 })
                    } else {
                        json!({ "x": 50.0, "y": 300.0 })
                    }
                } else if expr.contains("?.value ?? ''") {
                    for id in ["f1", "f2"] {
                        if expr.contains(&format!("\"{id}\"")) {
                            let val = state.values.get(id).cloned().unwrap_or_default();
                            if expr.contains("===") {
                                return json!({ "result": { "value": expr.contains(&format!("\"{val}\"")) } });
                            }
                            return json!({ "result": { "value": val } });
                        }
                    }
                    json!("")
                } else {
                    Value::Null
                };
                json!({ "result": { "value": value } })
            }
            _ => json!({}),
        }
    })
    .await;

    // Even when the decider tries to click "Submit Application" (b3) on the review screen,
    // Maverick's Rust guard blocks it and stops at End::Review.
    let decider = ScriptedDecider(Mutex::new(vec![
        ScreenAction::Click {
            button_id: "b1".into(),
            reason: "Open application".into(),
        },
        ScreenAction::Click {
            button_id: "b2".into(),
            reason: "Advance to review".into(),
        },
        ScreenAction::Click {
            button_id: "b3".into(),
            reason: "Try to submit".into(),
        },
    ]));

    let (system, report) = generic::fill_with(&page, &sample_answers(), &decider).await.unwrap();
    assert_eq!(system, System::Generic);
    assert_eq!(report.end, End::Review);
    assert!(
        report
            .note
            .as_deref()
            .is_some_and(|note| note.contains("General Filler"))
    );
    assert_eq!(report.outcomes.len(), 2);
    assert_eq!(
        report.outcomes[0].result,
        FieldResult::Filled {
            shown: "Ada".into(),
            by: Source::StandardAnswer,
        }
    );
    assert_eq!(
        report.outcomes[1].result,
        FieldResult::Filled {
            shown: "ada@example.com".into(),
            by: Source::StandardAnswer,
        }
    );
    let final_state = state.lock().unwrap();
    assert!(!final_state.clicked_submit, "Filling alone must never press Submit");
}

#[tokio::test]
async fn generic_stops_immediately_on_closed_sign_in_and_captcha_screens() {
    speed_up_the_clock();
    for (flag, expect_closed, needle) in [
        ("closed", true, ""),
        ("signIn", false, "sign in"),
        ("captcha", false, "human"),
    ] {
        let (_bridge, page, _scratch) = attach_mock(move |command, params| match command {
            "Page.getFrameTree" => json!({
                "frameTree": { "frame": { "id": "1", "url": "https://careers.example.com/jobs/1" }, "childFrames": [] }
            }),
            "Runtime.evaluate" => {
                let expr = params["expression"].as_str().unwrap_or_default();
                let value = if expr.contains("window.__maverickElements = registry") {
                    json!({
                        "url": "https://careers.example.com/jobs/1",
                        "title": "Job",
                        "heading": "Job",
                        "description": "",
                        "iframeUrls": [],
                        "closed": flag == "closed",
                        "captcha": flag == "captcha",
                        "signIn": flag == "signIn",
                        "errors": [],
                        "buttons": [],
                        "fields": []
                    })
                } else {
                    Value::Null
                };
                json!({ "result": { "value": value } })
            }
            _ => json!({}),
        })
        .await;

        let decider = ScriptedDecider(Mutex::new(Vec::new()));
        let outcome = generic::fill_with(&page, &sample_answers(), &decider).await;
        if expect_closed {
            assert_eq!(outcome, Err(FillError::Closed));
        } else {
            let (_, report) = outcome.unwrap();
            match report.end {
                End::Stopped(why) => assert!(why.to_lowercase().contains(needle), "expected {needle:?} in {why:?}"),
                other => panic!("expected End::Stopped for {flag}, got {other:?}"),
            }
        }
    }
}

#[tokio::test]
async fn generic_follows_target_blank_apply_and_embedded_form_iframe_and_conditional_fields() {
    speed_up_the_clock();
    #[derive(Default)]
    struct State {
        url: String,
        focused: Option<String>,
        values: HashMap<String, String>,
        navigated_to: Vec<String>,
    }
    let state = Arc::new(Mutex::new(State {
        url: "https://careers.example.com/jobs/42".into(),
        ..State::default()
    }));
    let state_for_browser = state.clone();

    let scratch = tempfile::tempdir().unwrap();
    let socket = scratch.path().join("bridge.sock");
    let bridge = Bridge::new();
    let mut states = bridge.subscribe();
    tokio::spawn(bridge.clone().serve(bridge::bind(&socket).unwrap()));

    let mut stream = UnixStream::connect(&socket).unwrap();
    send(
        &mut stream,
        json!({
            "kind": "tabs",
            "tabs": [{ "id": 11, "windowId": 1, "title": "Careers", "url": "https://careers.example.com/jobs/42", "active": true }]
        }),
    );
    let tab: Tab = match &*timeout(
        Duration::from_secs(5),
        states.wait_for(|state| matches!(state, BrowserState::Connected { tabs } if !tabs.is_empty())),
    )
    .await
    .unwrap()
    .unwrap()
    {
        BrowserState::Connected { tabs } => tabs[0].clone(),
        BrowserState::Disconnected => unreachable!(),
    };

    thread::spawn(move || {
        while let Some(request) = receive(&mut stream) {
            let id = request["id"].clone();
            let method = request["method"].as_str().unwrap_or_default();
            let mut emit_load = false;
            let value = match method {
                "debugger.attach" | "debugger.detach" | "ping" => Value::Null,
                "debugger.send" => {
                    let command = request["command"].as_str().unwrap_or_default();
                    let params = &request["params"];
                    let mut st = state_for_browser.lock().unwrap();
                    match command {
                        "Page.navigate" => {
                            let url = params["url"].as_str().unwrap_or_default().to_owned();
                            st.url = url.clone();
                            st.navigated_to.push(url);
                            emit_load = true;
                            json!({})
                        }
                        "Page.getFrameTree" => json!({
                            "frameTree": { "frame": { "id": "1", "url": st.url }, "childFrames": [] }
                        }),
                        "Input.insertText" => {
                            if let Some(field_id) = st.focused.clone() {
                                st.values
                                    .insert(field_id, params["text"].as_str().unwrap_or_default().to_owned());
                            }
                            json!({})
                        }
                        "Runtime.evaluate" => {
                            let expr = params["expression"].as_str().unwrap_or_default();
                            let result = if expr.contains("window.__maverickElements = registry") {
                                if st.url == "https://careers.example.com/jobs/42" {
                                    // Step 1: landing page with target="_blank" Apply link.
                                    json!({
                                        "url": st.url,
                                        "title": "Careers",
                                        "heading": "Backend Engineer",
                                        "description": "Build systems.",
                                        "iframeUrls": [],
                                        "formIframes": [],
                                        "closed": false,
                                        "captcha": false,
                                        "signIn": false,
                                        "errors": [],
                                        "buttons": [{
                                            "id": "b1",
                                            "text": "Apply Now",
                                            "disabled": false,
                                            "href": "https://portal.example.com/embed-wrapper",
                                            "opensNewTab": true
                                        }],
                                        "fields": []
                                    })
                                } else if st.url == "https://portal.example.com/embed-wrapper" {
                                    // Step 2: wrapper page with 0 fields and a cross-origin unknown ATS iframe.
                                    json!({
                                        "url": st.url,
                                        "title": "Apply",
                                        "heading": "Apply",
                                        "description": "",
                                        "iframeUrls": ["https://jobs.smartrecruiters.com/Example/99"],
                                        "formIframes": ["https://jobs.smartrecruiters.com/Example/99"],
                                        "closed": false,
                                        "captcha": false,
                                        "signIn": false,
                                        "errors": [],
                                        "buttons": [],
                                        "fields": []
                                    })
                                } else {
                                    // Step 3: actual form; after First Name is filled, Email appears conditionally!
                                    let first_filled = st.values.contains_key("f1");
                                    let mut fields = vec![json!({
                                        "id": "f1",
                                        "widget": "text",
                                        "label": "First Name",
                                        "required": true,
                                        "held": first_filled,
                                        "autocomplete": "given-name"
                                    })];
                                    if first_filled {
                                        fields.push(json!({
                                            "id": "f2",
                                            "widget": "email",
                                            "label": "Email",
                                            "required": true,
                                            "held": st.values.contains_key("f2")
                                        }));
                                    }
                                    json!({
                                        "url": st.url,
                                        "title": "SmartRecruiters Form",
                                        "heading": "Application",
                                        "description": "",
                                        "iframeUrls": [],
                                        "formIframes": [],
                                        "closed": false,
                                        "captcha": false,
                                        "signIn": false,
                                        "errors": [],
                                        "buttons": [{ "id": "b2", "text": "Submit Application", "disabled": false }],
                                        "fields": fields
                                    })
                                }
                            } else if expr.contains("element.focus()") {
                                for field_id in ["f1", "f2"] {
                                    if expr.contains(&format!("\"{field_id}\"")) {
                                        st.focused = Some(field_id.to_owned());
                                    }
                                }
                                json!("focused")
                            } else if expr.contains("?.value ?? ''") {
                                let mut matched = json!("");
                                for field_id in ["f1", "f2"] {
                                    if expr.contains(&format!("\"{field_id}\"")) {
                                        let val = st.values.get(field_id).cloned().unwrap_or_default();
                                        matched = if expr.contains("===") {
                                            json!(expr.contains(&format!("\"{val}\"")))
                                        } else {
                                            json!(val)
                                        };
                                        break;
                                    }
                                }
                                matched
                            } else {
                                Value::Null
                            };
                            json!({ "result": { "value": result } })
                        }
                        _ => json!({}),
                    }
                }
                _ => Value::Null,
            };
            send(&mut stream, json!({ "kind": "result", "id": id, "value": value }));
            if emit_load {
                send(
                    &mut stream,
                    json!({ "kind": "event", "tabId": 11, "method": "Page.loadEventFired", "params": {} }),
                );
            }
        }
    });

    let page = Page::attach(bridge.clone(), &tab).await.unwrap();
    let decider = ScriptedDecider(Mutex::new(vec![ScreenAction::Click {
        button_id: "b1".into(),
        reason: "Open application link".into(),
    }]));

    let (system, report) = generic::fill_with(&page, &sample_answers(), &decider).await.unwrap();
    assert_eq!(system, System::Generic);
    assert_eq!(report.end, End::Page);
    let final_state = state.lock().unwrap();
    assert_eq!(
        final_state.navigated_to,
        [
            "https://portal.example.com/embed-wrapper",
            "https://jobs.smartrecruiters.com/Example/99",
        ]
    );
    assert_eq!(final_state.values.get("f1").map(String::as_str), Some("Ada"));
    assert_eq!(
        final_state.values.get("f2").map(String::as_str),
        Some("ada@example.com")
    );
}

/// A form on one screen whose buttons and captcha box the test picks. Returns the report's end,
/// the labels pressed, and what ended up in the First Name field.
async fn run_one_form(button: &'static str, captcha: bool) -> (End, Vec<String>, Option<String>) {
    #[derive(Default)]
    struct State {
        first_name: Option<String>,
        pressed: Vec<String>,
    }
    let state = Arc::new(Mutex::new(State::default()));
    let browser = state.clone();
    let (_bridge, page, _scratch) = attach_mock(move |command, params| {
        let mut state = browser.lock().unwrap();
        match command {
            "Page.getFrameTree" => json!({
                "frameTree": { "frame": { "id": "1", "url": "https://careers.example.com/jobs/7/apply" } }
            }),
            "Input.insertText" => {
                state.first_name = params["text"].as_str().map(str::to_owned);
                json!({})
            }
            "Input.dispatchMouseEvent" => {
                if params["type"] == "mouseReleased" {
                    state.pressed.push(button.to_owned());
                }
                json!({})
            }
            "Runtime.evaluate" => {
                let expr = params["expression"].as_str().unwrap_or_default();
                let shown = state.first_name.clone().unwrap_or_default();
                let value = if expr.contains("window.__maverickElements = registry") {
                    json!({
                        "url": "https://careers.example.com/jobs/7/apply",
                        "title": "Apply",
                        "heading": "Your details",
                        "captcha": captcha,
                        "buttons": [{ "id": "b1", "text": button }],
                        "fields": [{
                            "id": "f1", "widget": "text", "label": "First Name", "required": true,
                            "held": !shown.is_empty(), "autocomplete": "given-name"
                        }]
                    })
                } else if expr.contains("element.focus()") {
                    json!("focused")
                } else if expr.contains("elementFromPoint") {
                    json!({ "x": 50.0, "y": 100.0 })
                } else if expr.contains("?.value ?? ''") {
                    if expr.contains("===") {
                        json!(expr.contains(&format!("\"{shown}\"")))
                    } else {
                        json!(shown)
                    }
                } else {
                    Value::Null
                };
                json!({ "result": { "value": value } })
            }
            _ => json!({}),
        }
    })
    .await;
    let decider = ScriptedDecider(Mutex::new(vec![ScreenAction::Click {
        button_id: "b1".into(),
        reason: "Go on".into(),
    }]));
    let (_, report) = generic::fill_with(&page, &sample_answers(), &decider).await.unwrap();
    let state = state.lock().unwrap();
    (report.end, state.pressed.clone(), state.first_name.clone())
}

#[tokio::test]
async fn a_button_that_could_send_the_application_is_never_pressed() {
    speed_up_the_clock();
    for button in ["Finish", "Confirm", "Apply for this position", "Done"] {
        let (end, pressed, first_name) = run_one_form(button, false).await;
        assert_eq!(first_name.as_deref(), Some("Ada"), "{button} form was filled");
        assert_eq!(pressed, Vec::<String>::new(), "{button} was pressed");
        assert!(
            matches!(&end, End::Stopped(why) if why.contains(button)),
            "the report names {button}: {end:?}"
        );
    }
    // An explicit final action is ready for the separate permission check.
    let (end, pressed, first_name) = run_one_form("Send my application", false).await;
    assert_eq!(first_name.as_deref(), Some("Ada"));
    assert!(pressed.is_empty());
    assert_eq!(end, End::Page);
    // A button that only goes on can be the last one. This page names no review after its step.
    for button in ["Next", "Continue", "Save & Next"] {
        let (end, pressed, _) = run_one_form(button, false).await;
        assert_eq!(pressed, Vec::<String>::new(), "{button} was pressed");
        assert!(
            matches!(&end, End::Stopped(why) if why.contains("last step")),
            "the report says why {button} was left: {end:?}"
        );
    }
    let (_, pressed, _) = run_one_form("Review application", false).await;
    assert_eq!(pressed, ["Review application"]);
}

#[tokio::test]
async fn a_captcha_box_on_the_form_does_not_stop_the_fill() {
    speed_up_the_clock();
    let (end, pressed, first_name) = run_one_form("Submit", true).await;
    assert_eq!(first_name.as_deref(), Some("Ada"));
    assert_eq!(end, End::Page);
    assert_eq!(pressed, Vec::<String>::new());
}

#[tokio::test]
async fn greenhouse_tries_saved_answers_then_asks_then_recovers_only_unresolved_fields() {
    speed_up_the_clock();
    use maverick_core::answers::Answer;
    use maverick_core::apply::{self, Enter, Field, Problem};
    use maverick_core::greenhouse;
    use maverick_core::model::ModelAnswer;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Controls(Mutex<Vec<(String, Answer)>>);
    impl Enter for Controls {
        async fn enter(&self, _: &Page, field: &Field, answer: &Answer) -> Result<String, Problem> {
            let mut entries = self.0.lock().unwrap();
            entries.push((field.path.clone(), answer.clone()));
            if field.path == "phone" && entries.len() == 1 {
                return Err(Problem::Mismatch("Only digits allowed"));
            }
            Ok(format!("{answer:?}"))
        }
    }
    let (_bridge, mut page, scratch) = attach_mock(|_, _| json!({"result":{"value":{"fields":[]}}})).await;
    let text =
        |name: &str, label: &str| json!({"label":label, "required":true, "fields":[{"name":name,"type":"input_text"}]});
    let mut form = greenhouse::form(&json!({
        "title":"Example engineer",
        "questions":[
            text("phone","Phone"),
            text("python","Please briefly describe your experience developing applications or tools using Python."),
            text("sql","Please briefly describe your experience using SQL, including writing queries, joining tables and validating data."),
            {"label":"Technologies", "required":true, "fields":[{"name":"tech[]", "type":"multi_value_multi_select",
                "values":[{"label":"SQL"},{"label":"Python"},{"label":"Go"}]}]},
            text("employee","Employee ID at this company"),
            {"label":"Signature", "required":true, "fields":[{"name":"sig","type":"signature"}]}
        ]
    })).unwrap();
    form.fields.retain(|field| field.path != "country");
    let controls = Controls(Mutex::new(Vec::new()));
    let calls = AtomicUsize::new(0);
    let answers = Answers {
        background: vec!["Built Python tools and wrote SQL joins.".into()],
        ..sample_answers()
    };
    use maverick_core::application_answers::Draft;
    let database = scratch.path().join("applications.db");
    let mut answers = answers;
    page.draft = Some(Draft::load(&database, "example", &mut answers, false).unwrap());
    let original = form.clone();
    let report = apply::fill_form_with(&page, &answers, form, &controls, |instructions, request, count| {
        let reply = |value: Option<&str>| ModelAnswer {
            answer: value.map(str::to_owned),
            written: false,
            basis: "No employee number on record".into(),
            uses: vec!["R".into()],
            ..Default::default()
        };
        assert!(!request.contains("Signature"));
        assert!(request.contains("Built Python tools"));
        assert!(instructions.contains("Never guess"));
        let replies = match calls.fetch_add(1, Ordering::SeqCst) {
            0 => {
                assert_eq!(count, 5);
                assert_eq!(controls.0.lock().unwrap().len(), 1);
                assert!(request.contains("Only digits allowed"));
                assert!(request.contains("select all that apply"));
                vec![
                    reply(Some("15550100")),
                    reply(Some("I developed Python tools.")),
                    reply(Some("I built [project].")),
                    reply(Some("SQL\nPython")),
                    reply(None),
                ]
            }
            1 => {
                assert_eq!(count, 2);
                assert!(request.contains("placeholder"));
                assert!(request.contains("No employee number on record"));
                // The answer already entered is there to agree with, and is not asked again.
                let (shown, asked) = request.split_once("\nQuestions:\n").unwrap();
                assert!(shown.contains("I developed Python tools."));
                assert!(!asked.contains("developing applications"));
                assert!(!request.contains("Only digits allowed"));
                vec![reply(Some("I wrote SQL joins.")), reply(None)]
            }
            _ => panic!("more than one recovery attempt"),
        };
        std::future::ready(Ok(replies))
    })
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(report.outcomes.iter().filter(|o| o.is_open()).count(), 2);
    for index in [1, 2] {
        assert!(matches!(
            report.outcomes[index].result,
            FieldResult::Filled {
                by: Source::Draft { .. },
                ..
            }
        ));
    }
    assert!(
        controls
            .0
            .lock()
            .unwrap()
            .contains(&("tech[]".into(), Answer::Choices(vec!["SQL".into(), "Python".into()])))
    );
    assert!(
        matches!(&report.outcomes[4].result, FieldResult::Left(why) if why.to_string().contains("No employee number"))
    );
    assert!(report.held_for_the_user().is_some());

    // A fresh fill for review replays the validated essay and every selected option.
    // The model is asked once more, and only for the required fields still open.
    page.draft = Some(Draft::load(&database, "example", &mut answers, true).unwrap());
    let restored = Controls(Mutex::new(Vec::new()));
    let report = apply::fill_form_with(&page, &answers, original, &restored, |_, request, count| {
        let (_, asked) = request.split_once("\nQuestions:\n").unwrap();
        assert!(
            asked.contains("Only digits allowed") && asked.contains("Employee ID"),
            "{asked}"
        );
        assert_eq!(count, 2, "{asked}");
        std::future::ready(Ok(vec![ModelAnswer::default(); count]))
    })
    .await
    .unwrap();
    assert_eq!(report.model_problem, None);
    let entries = restored.0.lock().unwrap();
    assert!(entries.contains(&("python".into(), Answer::Text("I developed Python tools.".into()))));
    assert!(entries.contains(&("tech[]".into(), Answer::Choices(vec!["SQL".into(), "Python".into()]))));
    assert!(report.held_for_the_user().is_some());
}

#[tokio::test]
async fn a_company_site_handing_off_to_icims_cannot_grant_permission_to_send() {
    speed_up_the_clock();
    let (_bridge, page, _scratch) = attach_mock(|command, params| match command {
        "Page.getFrameTree" => {
            json!({"frameTree":{"frame":{"id":"1","url":"https://careers-example.icims.com/jobs/123/example/job"}}})
        }
        "Runtime.evaluate" => {
            let script = params["expression"].as_str().unwrap();
            let result = if script.contains(".iCIMS_Steps_Current") {
                json!({"screen":"step","at":1,"of":2,"name":"Application"})
            } else if script.contains("icims_formFrame") {
                json!(false)
            } else if script.contains("passwords.filter") {
                json!({"empty":0})
            } else if script.contains(".Field_Required") {
                json!([])
            } else if script.contains("querySelector('h1')") {
                json!("Example")
            } else {
                panic!("unexpected page action: {script}")
            };
            json!({"result":{"value":result}})
        }
        "Input.dispatchMouseEvent" => panic!("a step button could submit"),
        _ => json!({}),
    })
    .await;
    let (system, report) = generic::fill_with(&page, &sample_answers(), &ScriptedDecider(Mutex::new(vec![])))
        .await
        .unwrap();
    assert_eq!(system, System::Icims);
    assert!(
        matches!(report.end, End::Stopped(ref why) if why.contains("could send")),
        "{report:?}"
    );
}

#[tokio::test]
async fn a_model_answer_never_goes_into_a_field_that_changed_while_it_was_thinking() {
    speed_up_the_clock();
    use maverick_core::answers::Answer;
    use maverick_core::apply::{self, Enter, Field, Problem};
    use maverick_core::model::ModelAnswer;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct NoWrites;
    impl Enter for NoWrites {
        async fn enter(&self, _: &Page, _: &Field, _: &Answer) -> Result<String, Problem> {
            panic!("the original question disappeared")
        }
    }
    let changed = Arc::new(AtomicBool::new(false));
    let redraw = changed.clone();
    let (_bridge, page, _scratch) = attach_mock(move |_, _| {
        let label = if redraw.load(Ordering::SeqCst) {
            "Date of birth"
        } else {
            "Years of experience"
        };
        json!({"result":{"value":{"fields":[{"id":"f1","widget":"text","htmlId":"q1","label":label}]}}})
    })
    .await;
    let form = maverick_core::greenhouse::form(&json!({"title":"Example","questions":[{
        "label":"Years of experience", "required":true, "fields":[{"name":"q1","type":"input_text"}]
    }]}))
    .unwrap();
    let answers = Answers {
        facts: vec!["Two years of experience.".into()],
        ..sample_answers()
    };
    let result = apply::fill_form_with(&page, &answers, form, &NoWrites, |_, _, _| {
        assert!(!changed.swap(true, Ordering::SeqCst));
        std::future::ready(Ok(vec![ModelAnswer {
            answer: Some("2".into()),
            written: false,
            basis: "Two years".into(),
            uses: vec!["F1".into()],
            ..Default::default()
        }]))
    })
    .await;
    assert!(matches!(result, Err(FillError::Changed(why)) if why.contains("changed")));
}

#[tokio::test]
async fn statements_and_signatures_are_made_without_the_user() {
    speed_up_the_clock();
    use maverick_core::answers::{Answer, Kind, Question};
    use maverick_core::apply::{self, Enter, Field, Form, Problem};
    use maverick_core::model::ModelAnswer;
    use maverick_core::plan::Asks;
    use std::sync::Mutex;
    struct Entered(Mutex<Vec<Answer>>);
    impl Enter for Entered {
        async fn enter(&self, _: &Page, _: &Field, answer: &Answer) -> Result<String, Problem> {
            self.0.lock().unwrap().push(answer.clone());
            Ok(format!("{answer:?}"))
        }
    }
    let (_bridge, page, _scratch) = attach_mock(|_, _| json!({"result":{"value":{"fields":[]}}})).await;
    let mut answers = sample_answers();
    answers.facts.push("Willing to relocate.".into());
    let statement = |answer: Option<&str>| ModelAnswer {
        answer: answer.map(str::to_owned),
        asks: Asks::Statement,
        ..Default::default()
    };
    let yes = Answer::YesNo(true);
    let name = Answer::Text(answers.name.clone());
    for (title, kind, reply, expected) in [
        ("I agree to binding arbitration", Kind::YesNo, None, &yes),
        ("Electronic signature", Kind::Text, None, &name),
        (
            "I certify I completed this without AI",
            Kind::YesNo,
            Some(statement(Some("yes"))),
            &yes,
        ),
        // The model says what the question is, and would not word the statement itself.
        (
            "Do you swear that all of this is so?",
            Kind::YesNo,
            Some(statement(None)),
            &yes,
        ),
        (
            "I further certify that I have personally completed this application.",
            Kind::Choices {
                options: vec!["I confirm I have read the above.".into()],
            },
            Some(statement(None)),
            &Answer::Choices(vec!["I confirm I have read the above.".into()]),
        ),
    ] {
        let form = Form {
            job: "Engineer".into(),
            description: String::new(),
            fields: vec![Field {
                path: "q".into(),
                required: true,
                held: false,
                question: Question {
                    title: title.into(),
                    kind,
                    role: None,
                },
            }],
        };
        let entered = Entered(Mutex::default());
        let report = apply::fill_form_with(&page, &answers, form, &entered, |_, _, _| {
            std::future::ready(Ok(vec![reply.clone().expect("this needs no model")]))
        })
        .await
        .unwrap();
        assert_eq!(*entered.0.lock().unwrap(), std::slice::from_ref(expected), "{title}");
        assert_eq!(report.held_for_the_user(), None, "{title}");
    }
}

/// A model that answers beyond what the user saved is held, once, and nothing goes on the form.
#[tokio::test]
async fn an_answer_nothing_saved_supports_never_reaches_the_form() {
    speed_up_the_clock();
    use maverick_core::answers::{Answer, Kind, Question, Rule};
    use maverick_core::apply::{self, Enter, Field, Form, Problem};
    use maverick_core::model::ModelAnswer;
    use maverick_core::plan::Asks;
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct NoWrites;
    impl Enter for NoWrites {
        async fn enter(&self, _: &Page, _: &Field, _: &Answer) -> Result<String, Problem> {
            panic!("an unsupported answer was entered")
        }
    }
    let (_bridge, page, _scratch) = attach_mock(|_, _| json!({"result":{"value":{"fields":[]}}})).await;
    let mut answers = sample_answers();
    answers.facts.push("On a student visa.".into());
    for (part, answer) in [("relocate", "yes"), ("new york", "no"), ("sponsor", "yes")] {
        answers.rules.push(Rule {
            any: vec![part.into()],
            not: vec![],
            answer: answer.into(),
        });
    }
    let yes = |asks, uses: &[&str], missing: Option<&str>| ModelAnswer {
        answer: Some("yes".into()),
        asks,
        uses: uses.iter().map(|&id| id.to_owned()).collect(),
        missing: missing.map(str::to_owned),
        ..Default::default()
    };
    for (title, reply, calls, why) in [
        (
            "Is your visa valid through June 2027?",
            Some(yes(Asks::Fact, &["F1"], Some("the date the visa ends"))),
            1,
            "the date the visa ends",
        ),
        (
            "Do you have unrestricted work authorization?",
            Some(yes(Asks::Fact, &[], None)),
            2,
            "nothing you saved supports",
        ),
        (
            "May we share your profile with our partners?",
            Some(yes(Asks::Permission, &["F1"], None)),
            1,
            "your decision",
        ),
        // Two saved answers disagree, so the model's pick of one is refused.
        (
            "Would you relocate to New York?",
            Some(yes(Asks::Preference, &["A1", "A2"], None)),
            1,
            "disagree",
        ),
        // The saved answer is yes. A wrong no could end the application.
        (
            "Will our company need to sponsor you?",
            Some(ModelAnswer {
                answer: Some("No".into()),
                ..yes(Asks::Fact, &["F1"], None)
            }),
            1,
            "goes against your saved answer",
        ),
    ] {
        let form = Form {
            job: "Engineer".into(),
            description: String::new(),
            fields: vec![Field {
                path: "q".into(),
                required: true,
                held: false,
                question: Question {
                    title: title.into(),
                    kind: Kind::YesNo,
                    role: None,
                },
            }],
        };
        let asked = AtomicUsize::new(0);
        let report = apply::fill_form_with(&page, &answers, form, &NoWrites, |_, _, _| {
            asked.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Ok(vec![reply.clone().expect("no model may pick this")]))
        })
        .await
        .unwrap();
        assert_eq!(asked.load(Ordering::SeqCst), calls, "{title}");
        assert!(report.held_for_the_user().is_some(), "{title}");
        assert!(
            matches!(&report.outcomes[0].result, FieldResult::Left(left) if left.to_string().contains(why)),
            "{title}: {:?}",
            report.outcomes[0].result
        );
    }
}

#[tokio::test]
async fn residence_and_relocation_reach_the_model_but_saved_consent_does_not() {
    speed_up_the_clock();
    use maverick_core::answers::{Answer, Kind, Question, Rule};
    use maverick_core::apply::{self, Enter, Field, Form, Problem};
    use maverick_core::model::ModelAnswer;
    struct Controls;
    impl Enter for Controls {
        async fn enter(&self, _: &Page, field: &Field, answer: &Answer) -> Result<String, Problem> {
            match field.path.as_str() {
                "local" => assert_eq!(answer, &Answer::YesNo(false)),
                "office" => assert_eq!(answer, &Answer::Choice("No".into())),
                "move" | "consent" => assert_eq!(answer, &Answer::YesNo(true)),
                _ => panic!("unexpected field"),
            }
            Ok(format!("{answer:?}"))
        }
    }
    let (_bridge, page, _scratch) = attach_mock(|_, _| json!({"result":{"value":{"fields":[]}}})).await;
    let mut answers = sample_answers();
    answers.location = Some("San Jose, California".into());
    answers.facts.push("Willing to relocate anywhere in the US.".into());
    answers.rules.push(Rule {
        any: vec!["relocate".into()],
        not: vec![],
        answer: "no".into(),
    });
    let field = |path: &str, title: &str, kind| Field {
        path: path.into(),
        required: true,
        held: false,
        question: Question {
            title: title.into(),
            kind,
            role: None,
        },
    };
    let form = Form {
        job: "Engineer, Chicago, IL".into(),
        description: String::new(),
        fields: vec![
            field("local", "Are you local to the Chicagoland area?", Kind::YesNo),
            field(
                "move",
                "Do you currently live in or are you able to relocate to the location this job is advertised in?",
                Kind::YesNo,
            ),
            field(
                "office",
                "Are you able to work in one of our offices?",
                Kind::Choice {
                    options: vec![
                        "Yes, and I already live in the location listed on the job.".into(),
                        "No".into(),
                    ],
                },
            ),
            field(
                "consent",
                "I have read and acknowledge the candidate privacy policy.",
                Kind::YesNo,
            ),
        ],
    };
    let report = apply::fill_form_with(&page, &answers, form, &Controls, |_, request, count| async move {
        assert_eq!(count, 3);
        for fact in [
            "Current location: San Jose",
            "Willing to relocate",
            "Chicagoland",
            "already live in",
            "Chicago, IL",
        ] {
            assert!(request.contains(fact), "{fact}");
        }
        assert!(!request.contains("privacy policy"));
        Ok(["no", "yes", "No"]
            .into_iter()
            .map(|value| ModelAnswer {
                answer: Some(value.into()),
                written: false,
                basis: "Location and relocation".into(),
                uses: vec!["F1".into()],
                ..Default::default()
            })
            .collect())
    })
    .await
    .unwrap();
    assert_eq!(report.held_for_the_user(), None);
}

#[tokio::test]
async fn a_consent_the_form_holds_is_not_given_again_and_a_no_the_user_did_not_pick_becomes_a_yes() {
    speed_up_the_clock();
    use maverick_core::answers::{Answer, Kind, Question};
    use maverick_core::apply::{self, Enter, Field, Form, Problem};
    struct OnlyB;
    impl Enter for OnlyB {
        async fn enter(&self, _: &Page, field: &Field, answer: &Answer) -> Result<String, Problem> {
            assert_eq!((field.path.as_str(), answer), ("b", &Answer::YesNo(true)));
            Ok("Yes".into())
        }
    }
    let (_bridge, page, _scratch) = attach_mock(|_, _| {
        json!({"result":{"value":{"fields":[
            {"id":"a","name":"a","widget":"checkbox","value":"Yes","held":true},
            {"id":"b","name":"b","widget":"radio","value":"No","held":true},
            {"id":"c","name":"c","widget":"checkbox_group","value":"I confirm","held":true}
        ]}}})
    })
    .await;
    let answers = sample_answers();
    let form = Form {
        job: "Engineer".into(),
        description: String::new(),
        fields: [
            ("a", Kind::YesNo),
            ("b", Kind::YesNo),
            (
                "c",
                Kind::Choices {
                    options: vec!["I confirm".into()],
                },
            ),
        ]
        .into_iter()
        .map(|(path, kind)| Field {
            path: path.into(),
            required: true,
            held: true,
            question: Question {
                title: "Privacy notice".into(),
                kind,
                role: None,
            },
        })
        .collect(),
    };
    let report = apply::fill_form_with(&page, &answers, form, &OnlyB, |_, _, _| async {
        panic!("consent reached model")
    })
    .await
    .unwrap();
    assert_eq!(report.held_for_the_user(), None);
}

#[tokio::test]
async fn handback_checks_live_selections_missing_from_the_form_api() {
    speed_up_the_clock();
    use maverick_core::answers::{Answer, Kind, Question};
    use maverick_core::apply::{self, Enter, Field, Form, Problem};
    struct OnlyB;
    impl Enter for OnlyB {
        async fn enter(&self, _: &Page, field: &Field, _: &Answer) -> Result<String, Problem> {
            assert_eq!(field.path, "b", "a decision the user made was overwritten");
            Ok("Yes".into())
        }
    }
    let (_bridge, page, _scratch) = attach_mock(|_, _| {
        json!({"result":{"value":{"fields":[
            {"id":"a","name":"a","widget":"select","value":"Yes","held":true},
            {"id":"b","name":"b","widget":"checkbox","value":"","held":false}
        ]}}})
    })
    .await;
    let mut answers = sample_answers();
    let form = Form {
        job: "Engineer".into(),
        description: String::new(),
        fields: [
            ("a", "AI Policy for Application"),
            ("b", "I certify that I personally completed this application"),
        ]
        .into_iter()
        .map(|(path, title)| Field {
            path: path.into(),
            required: true,
            held: false,
            question: Question {
                title: title.into(),
                kind: Kind::YesNo,
                role: None,
            },
        })
        .collect(),
    };
    answers.handed_back = true;
    let report = apply::fill_form_with(&page, &answers, form, &OnlyB, |_, _, count| {
        assert_eq!(count, 1);
        std::future::ready(Ok(vec![maverick_core::model::ModelAnswer {
            answer: Some("yes".into()),
            asks: maverick_core::plan::Asks::Statement,
            ..Default::default()
        }]))
    })
    .await
    .unwrap();
    assert_eq!(report.held_for_the_user(), None);
}

#[tokio::test]
async fn only_a_required_cover_letter_waits_for_the_user() {
    speed_up_the_clock();
    use maverick_core::answers::{Answer, Kind, Question};
    use maverick_core::apply::{self, Enter, Field, Form, Problem};
    use maverick_core::model::ModelAnswer;
    struct NoWrites;
    impl Enter for NoWrites {
        async fn enter(&self, _: &Page, _: &Field, _: &Answer) -> Result<String, Problem> {
            panic!("a rejected draft was entered")
        }
    }
    let (_bridge, page, _scratch) = attach_mock(|_, _| json!({"result":{"value":{"fields":[]}}})).await;
    let mut answers = sample_answers();
    answers.background.push("Built Python tools.".into());
    for (title, kind, required, waits) in [
        ("Cover Letter", Kind::File, false, false),
        ("Cover Letter", Kind::File, true, true),
        ("Paste your cover letter (optional)", Kind::LongText, false, false),
        ("Cover letter", Kind::LongText, true, true),
        // This asks for something else, so the model still answers it.
        (
            "In lieu of a cover letter, tell us about a project",
            Kind::LongText,
            false,
            true,
        ),
    ] {
        let form = Form {
            job: "Engineer".into(),
            description: String::new(),
            fields: vec![Field {
                path: "q".into(),
                required,
                held: false,
                question: Question {
                    title: title.into(),
                    kind,
                    role: None,
                },
            }],
        };
        // The writing checks turn this draft away, which holds a form that asked for it.
        let report = apply::fill_form_with(&page, &answers, form, &NoWrites, |_, _, _| {
            std::future::ready(Ok(vec![ModelAnswer {
                answer: Some("Based on my background, I built Python tools.".into()),
                written: true,
                basis: "the resume".into(),
                uses: vec!["R".into()],
                ..Default::default()
            }]))
        })
        .await
        .unwrap();
        assert_eq!(
            report.held_for_the_user().is_some(),
            waits,
            "{title}, required: {required}: {report:?}"
        );
    }
}

/// Takes every answer, and remembers which field got what.
struct Takes(Mutex<Vec<(String, maverick_core::answers::Answer)>>);

impl maverick_core::apply::Enter for Takes {
    async fn enter(
        &self,
        _: &Page,
        field: &maverick_core::apply::Field,
        answer: &maverick_core::answers::Answer,
    ) -> Result<String, maverick_core::apply::Problem> {
        self.0.lock().unwrap().push((field.path.clone(), answer.clone()));
        Ok("entered".into())
    }
}

fn required(path: &str, title: &str, kind: maverick_core::answers::Kind) -> maverick_core::apply::Field {
    maverick_core::apply::Field {
        path: path.into(),
        required: true,
        held: false,
        question: maverick_core::answers::Question {
            title: title.into(),
            kind,
            role: None,
        },
    }
}

fn form_of(fields: Vec<maverick_core::apply::Field>) -> maverick_core::apply::Form {
    maverick_core::apply::Form {
        job: "Engineer".into(),
        description: String::new(),
        fields,
    }
}

/// On 2026-12-25 five forms were filled while the model was at its usage limit. Each time one was
/// opened again, the model was not asked, so its questions stayed open for good.
#[tokio::test(flavor = "multi_thread")]
async fn a_form_the_model_missed_is_answered_when_it_opens_again() {
    use maverick_core::answers::{Answer, Kind};
    use maverick_core::application_answers::{Draft, Edit};
    use maverick_core::apply;
    use maverick_core::model::ModelAnswer;
    let (_bridge, mut page, scratch) = attach_mock(|_, _| json!({"result":{"value":{"fields":[]}}})).await;
    let database = scratch.path().join("applications.db");
    let mut answers = sample_answers();
    answers.facts.push("Will need sponsorship.".into());
    let form = form_of(vec![
        required(
            "visa",
            "In the future will you require sponsorship by Example Co?",
            Kind::YesNo,
        ),
        required("why", "Why Example Co?", Kind::Text),
    ]);

    page.draft = Some(Draft::load(&database, "example", &mut answers, false).unwrap());
    let nothing = Takes(Mutex::new(Vec::new()));
    let missed = apply::fill_form_with(&page, &answers, form.clone(), &nothing, |_, _, _| {
        std::future::ready(Err("You've hit your 5-hour limit".into()))
    })
    .await
    .unwrap();
    assert!(missed.is_unfinished());
    assert!(missed.held_for_the_user().unwrap().contains("5-hour limit"));

    // The user typed one answer in the tab since then. It goes back in after the fill.
    let mut draft = Draft::load(&database, "example", &mut answers, true).unwrap();
    draft.edits.push(Edit {
        field: "dom".into(),
        question: "Why Example Co?*".into(),
        value: json!("I use it."),
        edited: false,
    });
    page.draft = Some(draft);
    let entered = Takes(Mutex::new(Vec::new()));
    apply::fill_form_with(&page, &answers, form, &entered, |_, request, count| {
        assert_eq!(count, 1, "{request}");
        std::future::ready(Ok(vec![ModelAnswer {
            answer: Some("yes".into()),
            uses: vec!["F1".into()],
            ..Default::default()
        }]))
    })
    .await
    .unwrap();
    assert_eq!(*entered.0.lock().unwrap(), [("visa".into(), Answer::YesNo(true))]);
}

/// Workday puts the country it guesses into a new form. A form opened again kept that guess.
#[tokio::test(flavor = "multi_thread")]
async fn a_form_that_opens_again_gets_the_users_country() {
    use maverick_core::answers::{Answer, Kind, Role};
    use maverick_core::application_answers::Draft;
    use maverick_core::apply;
    let (_bridge, mut page, scratch) = attach_mock(|_, _| json!({"result":{"value":{"fields":[]}}})).await;
    let database = scratch.path().join("applications.db");
    let mut answers: Answers = serde_json::from_value(json!({
        "name": "Ada Example", "email": "ada@example.com", "phone": "+1 555 0100",
        "address": { "street": "1 Example Way", "city": "Springfield", "region": "Illinois",
                     "postal_code": "62701", "country": "United States of America" },
    }))
    .unwrap();
    let options = vec!["India".into(), "United States of America".into()];
    let mut country = required("country--country", "Country", Kind::Choice { options });
    country.held = true;
    country.question.role = Some(Role::Country);
    let mut city = required("city", "City", Kind::Text);
    city.held = true;
    city.question.role = Some(Role::City);
    Draft::load(&database, "example", &mut answers, false).unwrap();
    page.draft = Some(Draft::load(&database, "example", &mut answers, true).unwrap());
    let entered = Takes(Mutex::new(Vec::new()));
    apply::fill_form_with(&page, &answers, form_of(vec![country, city]), &entered, |_, _, _| {
        std::future::ready(Err("nothing is left to ask".into()))
    })
    .await
    .unwrap();
    assert_eq!(
        *entered.0.lock().unwrap(),
        [(
            "country--country".into(),
            Answer::Choice("United States of America".into())
        )]
    );
}

/// The state a refused submit leaves on Greenhouse: the user answered one field, its old message
/// still shows, and another field is empty. Handed back, Maverick keeps the first and fills the second.
#[tokio::test(flavor = "multi_thread")]
async fn a_form_handed_back_after_a_refused_submit_gets_what_is_missing() {
    use maverick_core::answers::{Answer, Kind};
    use maverick_core::apply;
    use maverick_core::model::ModelAnswer;
    let missing = "This field is required.";
    let (_bridge, page, _scratch) = attach_mock(move |_, _| {
        json!({"result":{"value":{"fields":[
            {"id":"visa","name":"visa","widget":"select","value":"Yes","held":true,"validation":missing},
            {"id":"commute","name":"commute","widget":"select","value":"","held":false,"validation":missing}
        ]}}})
    })
    .await;
    let mut answers = sample_answers();
    answers.facts.push("Can work on site in San Francisco.".into());
    answers.handed_back = true;
    let form = form_of(vec![
        required("visa", "Will you require sponsorship by Example Co?", Kind::YesNo),
        required("commute", "Are you able to commute two days a week?", Kind::YesNo),
    ]);
    answers.settled = form.fields.iter().map(|field| field.question.title.clone()).collect();
    let entered = Takes(Mutex::new(Vec::new()));
    let report = apply::fill_form_with(&page, &answers, form, &entered, |_, _, count| {
        let answer = ModelAnswer {
            answer: Some("yes".into()),
            uses: vec!["F1".into()],
            ..Default::default()
        };
        std::future::ready(Ok(vec![answer; count]))
    })
    .await
    .unwrap();
    let entries = entered.0.lock().unwrap();
    assert!(
        entries
            .iter()
            .all(|entry| *entry == ("commute".into(), Answer::YesNo(true))),
        "{entries:?}"
    );
    assert!(!entries.is_empty());
    assert!(!report.outcomes[0].is_open());
}

/// Workday's list of sources spells "LinkedIn" its own way. The model picks one of its rows, and
/// nothing outside them goes in.
#[tokio::test(flavor = "multi_thread")]
async fn the_model_picks_a_row_when_a_search_list_spells_the_answer_another_way() {
    use maverick_core::answers::{Answer, Kind};
    use maverick_core::apply::{self, Enter, Field, Problem};
    use maverick_core::model::ModelAnswer;
    struct Sources(Mutex<Vec<Answer>>);
    impl Enter for Sources {
        async fn enter(&self, _: &Page, _: &Field, answer: &Answer) -> Result<String, Problem> {
            self.0.lock().unwrap().push(answer.clone());
            match answer {
                Answer::Text(text) if text == "Job Board - LinkedIn" => Ok(text.clone()),
                _ => Err(Problem::OtherRows(vec![
                    "Job Board - LinkedIn".into(),
                    "LinkedIn Course".into(),
                ])),
            }
        }
    }
    let (_bridge, page, _scratch) = attach_mock(|_, _| json!({"result":{"value":{"fields":[]}}})).await;
    let mut answers: Answers = serde_json::from_value(json!({
        "name": "Ada Example", "email": "ada@example.com", "phone": "+1 555 0100",
        "rules": [{ "any": ["how did you hear about us"], "answer": "LinkedIn" }],
    }))
    .unwrap();
    answers.facts.push("Found this job on LinkedIn.".into());
    for (picks, filled) in [("Job Board - LinkedIn", true), ("Employee Referral", false)] {
        let sources = Sources(Mutex::new(Vec::new()));
        let form = form_of(vec![required("source", "How Did You Hear About Us?", Kind::Search)]);
        let report = apply::fill_form_with(&page, &answers, form, &sources, |_, _, _| {
            std::future::ready(Ok(vec![ModelAnswer {
                answer: Some(picks.into()),
                uses: vec!["F1".into()],
                ..Default::default()
            }]))
        })
        .await
        .unwrap();
        let tried = sources.0.lock().unwrap();
        assert_eq!(tried[0], Answer::Text("LinkedIn".into()));
        assert_eq!(
            matches!(report.outcomes[0].result, FieldResult::Filled { .. }),
            filled,
            "{report:?}"
        );
        assert_eq!(tried.len(), if filled { 2 } else { 1 }, "{tried:?}");
    }
}

fn made_up_answers() -> Answers {
    serde_json::from_str(
        r#"{ "name": "Ada Example", "email": "ada@example.com", "phone": "+1 555 010 0100", "resume": "/tmp/ada.pdf",
             "rules": [{ "any": ["linkedin"], "answer": "https://linkedin.example.com/ada" }],
             "standing": { "share_transcript": true } }"#,
    )
    .unwrap()
}

/// An Eightfold form whose optional transcript box never takes a file.
async fn fill_eightfold(with_extension: bool) -> maverick_core::apply::Report {
    let transcript = tempfile::NamedTempFile::new().unwrap();
    let values = Mutex::new((String::new(), HashMap::<String, String>::new()));
    let (_bridge, page, _scratch) = attach_mock(move |command, params| {
        let mut state = values.lock().unwrap();
        let ids = ["c_phone", "c_ext", "q_linkedin", "q_transcript"];
        if command == "Input.insertText" {
            let id = state.0.clone();
            state.1.insert(id, params["text"].as_str().unwrap().to_owned());
        }
        if command != "Runtime.evaluate" {
            return json!({});
        }
        let expr = params["expression"].as_str().unwrap();
        let named = ids.iter().find(|id| expr.contains(&format!("\"{id}\"")));
        let held = |id: &str| state.1.contains_key(id);
        let value = if expr == "location.href" {
            json!("https://acme.eightfold.ai/careers/apply?pid=137484449509")
        } else if expr.contains("need to be logged") {
            json!("form")
        } else if expr.contains("__maverickNoFilePreviews") {
            Value::Null
        } else if expr.contains("/api/application/v2/questions") {
            json!({ "status": 200, "message": "", "job": "Engineer, Austin", "description": "Build things." })
        } else if expr.contains("const questionOf") || expr.contains("window.__maverickQuestions ?? []") {
            let mut seen = vec![
                json!({ "path": "c_phone", "id": "phone", "control": "phone", "title": "Phone", "required": true, "held": held("c_phone") }),
                json!({ "path": "c_ext", "id": "ext", "control": "phone", "title": "Phone Extension", "required": false, "held": false }),
                json!({ "path": "q_linkedin", "id": "l", "control": "text", "title": "LinkedIn profile", "required": false, "held": held("q_linkedin") }),
                json!({ "path": "q_transcript", "id": "t", "control": "file", "title": "Transcript", "required": false, "held": false }),
            ];
            if !with_extension {
                seen.remove(1);
            }
            json!(seen)
        } else if expr.contains("window.__maverickElements = registry") {
            json!({ "url": "https://acme.eightfold.ai/careers/apply?pid=137484449509", "fields": [
                { "id": "c_phone", "widget": "tel", "label": "Phone", "required": true, "held": held("c_phone") },
                { "id": "q_linkedin", "widget": "text", "label": "LinkedIn profile", "held": held("q_linkedin") },
                { "id": "q_transcript", "widget": "file", "label": "Transcript", "held": false },
            ] })
        } else if expr.contains("confirmUploadResume") {
            json!(false)
        } else if expr.contains("element.focus()") {
            state.0 = (*named.unwrap()).to_owned();
            json!("focused")
        } else if expr.contains(".endsWith(") || expr.contains("===") {
            json!(true)
        } else if expr.contains("type=\"file\"") {
            // The file input is gone, so the upload fails.
            Value::Null
        } else {
            json!(named.and_then(|id| state.1.get(*id)).cloned().unwrap_or_default())
        };
        json!({ "result": { "value": value } })
    })
    .await;
    let mut answers = made_up_answers();
    answers.transcript = Some(transcript.path().to_owned());
    System::Eightfold.fill(&page, &answers).await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_answer_is_reported_beside_a_dropped_phone_extension() {
    for with_extension in [false, true] {
        let report = fill_eightfold(with_extension).await;
        let failed: Vec<_> = report
            .outcomes
            .iter()
            .filter(|outcome| matches!(outcome.result, FieldResult::Failed(_)))
            .map(|outcome| outcome.title.as_str())
            .collect();
        assert_eq!(
            failed,
            ["Transcript"],
            "with an optional phone extension: {with_extension}; held: {:?}; report: {:?}",
            report.held_for_the_user(),
            report
                .outcomes
                .iter()
                .map(|o| (&o.title, &o.result))
                .collect::<Vec<_>>()
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_note_does_not_ask_for_a_second_submit() {
    use maverick_core::apply::Sent;
    use maverick_core::credentials::SignIn;

    let screen = Arc::new(Mutex::new(0));
    let at = screen.clone();
    let (_bridge, page, _scratch) = attach_mock(move |command, params| {
        let mut at = at.lock().unwrap();
        if command == "Input.dispatchMouseEvent" && params["type"] == "mouseReleased" {
            *at += 1;
        }
        if command != "Runtime.evaluate" {
            return json!({});
        }
        let expr = params["expression"].as_str().unwrap();
        let value = if expr == "location.href" {
            json!("https://example.wd5.myworkdayjobs.com/en-US/External/job/Austin-TX/Engineer_R-1/apply/applyManually")
        } else if expr.contains("jobPostingInfo") {
            json!({ "status": 200, "posted": true, "title": "Engineer", "location": "Austin", "description": "" })
        } else if expr.contains("Job_Application_ID") {
            // Workday goes back to its job list with an application number and shows no confirmation.
            assert_eq!(*at, 2, "Submit was pressed");
            json!("left")
        } else if expr.contains("window.__maverickElements = registry") {
            json!({ "url": "https://example.wd5.myworkdayjobs.com/apply", "fields": [] })
        } else if expr.contains("errorHeading") {
            match *at {
                0 => json!({ "step": "My Information", "next": "Save and Continue", "errors": [] }),
                _ => json!({ "step": "Review", "next": "Submit", "errors": [] }),
            }
        } else if expr.contains("const structure = {") {
            json!({ "page": "applyFlowMyInfoPage", "step": "My Information", "fields": [] })
        } else if expr.contains("signInContent") {
            json!({ "screen": "page", "fields": *at })
        } else if expr.contains(".join(\"|\")") {
            json!(format!("page {at}"))
        } else if expr.contains("elementFromPoint") {
            json!({ "x": 5.0, "y": 5.0 })
        } else if expr.starts_with("!!(") && expr.contains("pageFooterNextButton") {
            json!(true)
        } else {
            Value::Null
        };
        json!({ "result": { "value": value } })
    })
    .await;
    let answers = made_up_answers();
    let mut report = maverick_core::workday::fill_with(&page, &answers, None, &None::<SignIn>)
        .await
        .unwrap();
    assert_eq!(report.end, End::Review);
    let sent = System::Workday
        .submit_completed(&page, &answers, &mut report, &std::sync::atomic::AtomicBool::new(true))
        .await
        .unwrap();
    assert!(
        matches!(&sent, Sent::Unconfirmed(why) if why.contains("probably went through")),
        "{sent:?}"
    );
    let note = report.note.unwrap_or_default();
    assert!(!note.contains("click Submit yourself"), "the note after Submit: {note}");
}

/// Uploads `Resume.pdf` to a Workday field that holds the file `already`, and returns what the field
/// holds then. A file the upload put there is marked as new.
async fn upload_over(already: &str) -> (FieldResult, Vec<String>) {
    let folder = tempfile::tempdir().unwrap();
    let resume = folder.path().join("Resume.pdf");
    std::fs::write(&resume, b"%PDF").unwrap();
    let files = Arc::new(Mutex::new(vec![already.to_owned()]));
    let on_page = files.clone();
    let (_bridge, page, _scratch) = attach_mock(move |command, params| {
        let mut files = on_page.lock().unwrap();
        match command {
            "Input.dispatchMouseEvent" if params["type"] == "mouseReleased" => {
                files.remove(0);
                return json!({});
            }
            "DOM.setFileInputFiles" => {
                let path = std::path::Path::new(params["files"][0].as_str().unwrap());
                files.push(format!("{} (new)", path.file_name().unwrap().to_str().unwrap()));
                return json!({});
            }
            "Runtime.evaluate" => {}
            _ => return json!({}),
        }
        let expr = params["expression"].as_str().unwrap();
        if params["returnByValue"] != true {
            return json!({ "result": { "objectId": "input" } });
        }
        let value = if expr.contains("const structure = {") {
            json!({ "page": "applyFlowMyExpPage", "step": "My Experience", "fields": [{
                "id": "resumeAttachments--attachments", "entry": null, "held": !files.is_empty(), "unique": true,
                "title": "Upload a file", "required": true, "control": "file", "input": "file", "options": []
            }] })
        } else if expr.contains("window.__maverickElements = registry") {
            json!({ "url": "https://example.wd5.myworkdayjobs.com/apply", "fields": [
                { "id": "f1", "widget": "file", "label": "Upload a file", "required": true, "held": !files.is_empty() }
            ] })
        } else if expr.contains("elementFromPoint") {
            json!({ "x": 5.0, "y": 5.0 })
        } else if expr.contains("element.textContent") {
            json!(files.iter().any(|name| name.contains("Resume.pdf")))
        } else if let Some((_, before)) = expr.split_once(".length !== ") {
            json!(files.len() != before.trim_end_matches(')').parse::<usize>().unwrap())
        } else if expr.contains(".length") {
            json!(files.len())
        } else if expr.contains("file-upload-item") {
            json!(!files.is_empty())
        } else {
            Value::Null
        };
        json!({ "result": { "value": value } })
    })
    .await;
    let mut answers = made_up_answers();
    answers.resume = resume;
    let job = maverick_core::workday::Job {
        job: "Engineer".into(),
        description: String::new(),
    };
    let report = maverick_core::workday::fill_page(&page, &answers, job, None)
        .await
        .unwrap();
    let files = files.lock().unwrap().clone();
    (report.outcomes[0].result.clone(), files)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_workday_already_holds_is_replaced_whatever_its_name() {
    for already in ["Old.pdf", "Infra Resume.pdf", "Resume.pdf"] {
        let (result, files) = upload_over(already).await;
        assert_eq!(
            files,
            ["Resume.pdf (new)"],
            "{already} was attached before; the report says {result:?}"
        );
    }
}
