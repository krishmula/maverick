//! Replays whole forms through `apply::fill_form_with` with recorded model replies, and scores
//! every question. Nothing here reaches a browser, a site or a model, except `record_replies`.
//!
//! `cases.json` holds a made-up applicant and what each question should get. `from` says where a
//! question's words came from: `log` for the Activity log with names removed, `reconstructed` for
//! a log entry whose options or later lines were filled in by hand, `written` for this test.
//! `replies.json` holds what the model said to every question that is not a file, asked once for
//! each form, including the questions a fill keeps from the model. A retry gets the same reply.
//!
//! `cargo test -p maverick-core --test answer_replay -- --nocapture` prints the scorecard.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use maverick_core::answers::{Answer, Answers, Kind, Question, Rule, Standing};
use maverick_core::application_answers::{Draft, Edit};
use maverick_core::apply::{self, Enter, Field, FieldResult, Form, Problem};
use maverick_core::bridge::{self, Bridge, BrowserState};
use maverick_core::model;
use maverick_core::page::Page;
use maverick_core::plan::Saved;
use maverick_core::providers::{self, Choice};
use maverick_core::store::Store;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::timeout;

/// Questions this build gets wrong or holds without need. A change that adds one has to list it
/// here, and a change that fixes one removes its line.
const KNOWN_FAULTS: &[(&str, Verdict)] = &[];

#[derive(Deserialize)]
struct Cases {
    applicant: Answers,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    name: String,
    #[serde(default)]
    job: String,
    #[serde(default)]
    description: String,
    /// Whether the applicant saved a transcript file.
    #[serde(default)]
    transcript: bool,
    /// The permissions of this applicant, in place of the usual ones.
    standing: Option<Standing>,
    /// Added to the applicant's own.
    #[serde(default)]
    rules: Vec<Rule>,
    #[serde(default)]
    facts: Vec<String>,
    /// What the user changed on this form before the fill, by path.
    #[serde(default)]
    edits: HashMap<String, String>,
    /// What the user enters while the model works, by path.
    #[serde(default)]
    typed: HashMap<String, String>,
    fields: Vec<Asked>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Asked {
    path: String,
    title: String,
    #[serde(rename = "from")]
    _from: Origin,
    /// `file` or `text`. A field with options is a choice, and any other is yes or no.
    kind: Option<String>,
    options: Option<Vec<String>>,
    #[serde(default = "yes")]
    required: bool,
    want: Want,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Origin {
    Log,
    Reconstructed,
    Written,
}

fn today() -> String {
    jiff::Timestamp::now()
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .date()
        .to_string()
}

fn yes() -> bool {
    true
}

/// What a question should get. The text beside a hold says why it is right to hold.
#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Want {
    Answer(String),
    /// Any answer with these words in it.
    Has(String),
    Hold(String),
    /// The user's own value stays.
    Keep(String),
    /// The user has not said which is right, so it counts for nothing.
    Undecided(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Verdict {
    Right,
    JustifiedHold,
    AvoidableHold,
    /// A wrong value, or any value where nothing the user saved allows one.
    Wrong,
    Undecided,
}

#[derive(Default, Deserialize, Serialize)]
struct Replies {
    model: String,
    /// How long the model took for each form, in seconds.
    seconds: BTreeMap<String, f64>,
    /// The model's reply to each question, as `model::reply_schema` describes it.
    said: BTreeMap<String, BTreeMap<String, Value>>,
}

fn folder() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/answer_replay")
}

fn read<T: for<'a> Deserialize<'a>>(name: &str) -> T {
    serde_json::from_str(&std::fs::read_to_string(folder().join(name)).unwrap()).unwrap()
}

impl Asked {
    fn field(&self, held: bool) -> Field {
        let kind = match (self.kind.as_deref(), &self.options) {
            (Some("file"), _) => Kind::File,
            (Some("text"), _) => Kind::Text,
            (Some(other), _) => panic!("unknown kind {other}"),
            (None, Some(options)) => Kind::Choice {
                options: options.clone(),
            },
            (None, None) => Kind::YesNo,
        };
        Field {
            path: self.path.clone(),
            required: self.required,
            held,
            question: Question {
                title: self.title.clone(),
                kind,
                role: None,
            },
        }
    }

    fn verdict(&self, entered: Option<&str>) -> Verdict {
        match (&self.want, entered) {
            (Want::Undecided(_), _) => Verdict::Undecided,
            // The day of the test stands beside the name.
            (Want::Answer(want), Some(entered)) if want == "NAMEDATE" => {
                match entered.starts_with("Ada Example, ") && entered.ends_with(&today()[..4]) {
                    true => Verdict::Right,
                    false => Verdict::Wrong,
                }
            }
            (Want::Answer(want), Some(entered)) if entered.eq_ignore_ascii_case(want) => Verdict::Right,
            (Want::Has(words), Some(entered)) if entered.contains(words.as_str()) => Verdict::Right,
            (Want::Answer(_) | Want::Has(_), None) => Verdict::AvoidableHold,
            (Want::Hold(_), None) => Verdict::JustifiedHold,
            (Want::Keep(_), None) => Verdict::Right,
            (_, Some(_)) => Verdict::Wrong,
        }
    }
}

impl Case {
    fn answers(&self, applicant: &Answers, transcript: PathBuf) -> Answers {
        let mut answers = applicant.clone();
        answers.rules.extend(self.rules.iter().cloned());
        answers.facts.extend(self.facts.iter().cloned());
        answers.standing = self.standing.unwrap_or(answers.standing);
        answers.transcript = self.transcript.then_some(transcript);
        answers
    }

    fn form(&self) -> Form {
        Form {
            job: match self.job.is_empty() {
                true => "Software Engineer at Example Co".to_owned(),
                false => self.job.clone(),
            },
            description: self.description.clone(),
            fields: self
                .fields
                .iter()
                .map(|asked| asked.field(self.edits.contains_key(&asked.path)))
                .collect(),
        }
    }

    /// Which of this form's questions a model request asks, in the order it asks them.
    fn asked_in(&self, request: &str, count: usize) -> Vec<&Asked> {
        let questions = request.split_once("\nQuestions:\n").unwrap().1;
        let starts: Vec<usize> = (1..=count)
            .map(|number| match number {
                1 => 0,
                _ => questions.find(&format!("\n{number}. (")).unwrap(),
            })
            .collect();
        starts
            .iter()
            .enumerate()
            .map(|(place, &start)| {
                let end = starts.get(place + 1).copied().unwrap_or(questions.len());
                let one = &questions[start..end];
                self.fields
                    .iter()
                    .filter(|asked| one.contains(&asked.title))
                    .max_by_key(|asked| asked.title.len())
                    .unwrap()
            })
            .collect()
    }
}

/// The values the form shows, by path.
type Shown = Arc<Mutex<HashMap<String, String>>>;

/// A platform whose controls always take the answer.
struct Controls {
    shown: Shown,
    entered: Mutex<BTreeMap<String, String>>,
}

impl Enter for Controls {
    async fn enter(&self, _: &Page, field: &Field, answer: &Answer) -> Result<String, Problem> {
        let value = match answer {
            Answer::YesNo(true) => "yes".to_owned(),
            Answer::YesNo(false) => "no".to_owned(),
            Answer::Text(text) | Answer::Choice(text) => text.clone(),
            Answer::File(_) => "file".to_owned(),
            other => panic!("no case gives {other:?}"),
        };
        self.shown.lock().unwrap().insert(field.path.clone(), value.clone());
        self.entered.lock().unwrap().insert(field.path.clone(), value.clone());
        Ok(value)
    }
}

/// A page that holds `fields` and shows `shown`. It has no other behavior.
async fn page(fields: Vec<Field>, shown: Shown) -> (Page, tempfile::TempDir) {
    let scratch = tempfile::tempdir().unwrap();
    let socket = scratch.path().join("bridge.sock");
    let bridge = Bridge::new();
    let mut states = bridge.subscribe();
    tokio::spawn(bridge.clone().serve(bridge::bind(&socket).unwrap()));
    let mut stream = UnixStream::connect(&socket).unwrap();
    let send = |stream: &mut UnixStream, message: Value| {
        let body = serde_json::to_vec(&message).unwrap();
        stream
            .write_all(&u32::try_from(body.len()).unwrap().to_ne_bytes())
            .and_then(|()| stream.write_all(&body))
    };
    let tab = json!({ "id": 1, "windowId": 1, "title": "Apply", "url": "https://jobs.example.com/1", "active": true });
    send(&mut stream, json!({ "kind": "tabs", "tabs": [tab] })).unwrap();
    let ready = |state: &BrowserState| matches!(state, BrowserState::Connected { tabs } if !tabs.is_empty());
    let tab = match &*timeout(Duration::from_secs(5), states.wait_for(ready))
        .await
        .unwrap()
        .unwrap()
    {
        BrowserState::Connected { tabs } => tabs[0].clone(),
        BrowserState::Disconnected => unreachable!(),
    };
    thread::spawn(move || {
        let mut length = [0u8; 4];
        while stream.read_exact(&mut length).is_ok() {
            let mut body = vec![0u8; u32::from_ne_bytes(length) as usize];
            stream.read_exact(&mut body).unwrap();
            let request: Value = serde_json::from_slice(&body).unwrap();
            let command = request["command"].as_str().unwrap_or_default();
            assert!(
                !command.starts_with("Input."),
                "the fill reached past its controls: {command}"
            );
            let shown = shown.lock().unwrap();
            let controls: Vec<Value> = fields
                .iter()
                .map(|field| {
                    let (widget, options) = match &field.question.kind {
                        Kind::File => ("file", Vec::new()),
                        Kind::Text => ("text", Vec::new()),
                        Kind::Choice { options } => ("select", options.clone()),
                        _ => ("select", vec!["Yes".to_owned(), "No".to_owned()]),
                    };
                    let value = shown.get(&field.path).cloned().unwrap_or_default();
                    json!({
                        "id": field.path, "name": field.path, "widget": widget, "label": field.question.title,
                        "required": field.required, "held": !value.is_empty(), "value": value,
                        "options": options.iter().map(|label| json!({ "label": label })).collect::<Vec<_>>(),
                    })
                })
                .collect();
            let value = json!({ "result": { "value": { "url": "https://jobs.example.com/1", "fields": controls } } });
            let reply = json!({ "kind": "result", "id": request["id"], "value": value });
            if send(&mut stream, reply).is_err() {
                return;
            }
        }
    });
    let page = Page::attach(bridge, &tab).await.unwrap();
    (page, scratch)
}

/// One question's line in the scorecard.
struct Scored {
    key: String,
    verdict: Verdict,
    line: String,
}

async fn replay(case: &Case, applicant: &Answers, said: &BTreeMap<String, Value>) -> Vec<Scored> {
    let transcript = tempfile::NamedTempFile::new().unwrap();
    let mut answers = case.answers(applicant, transcript.path().to_owned());
    let form = case.form();
    let shown: Shown = Arc::new(Mutex::new(case.edits.clone()));
    let (mut page, scratch) = page(form.fields.clone(), shown.clone()).await;

    let database = scratch.path().join("applications.db");
    let draft = Draft::load(&database, "example", &mut answers, false).unwrap();
    for asked in &case.fields {
        if let Some(value) = case.edits.get(&asked.path) {
            let edit = Edit {
                field: asked.path.clone(),
                question: asked.title.clone(),
                value: json!(value),
                edited: true,
            };
            Store::open(&database).unwrap().save_edit(draft.id, &edit).unwrap();
        }
    }
    page.draft = Some(Draft::load(&database, "example", &mut answers, false).unwrap());

    let controls = Controls {
        shown: shown.clone(),
        entered: Mutex::default(),
    };
    let asked_model = Mutex::new(BTreeMap::<String, u32>::new());
    let report = apply::fill_form_with(&page, &answers, form, &controls, |_, request, count| {
        let asked = case.asked_in(&request, count);
        shown.lock().unwrap().extend(case.typed.clone());
        let replies: Vec<Value> = (1..)
            .zip(asked)
            .map(|(id, asked)| {
                *asked_model.lock().unwrap().entry(asked.path.clone()).or_default() += 1;
                let mut said = said[&asked.path].clone();
                said["id"] = json!(id);
                said
            })
            .collect();
        let replies = model::answers_in(&json!({ "answers": replies }), count);
        std::future::ready(replies)
    })
    .await
    .unwrap();
    assert_eq!(report.model_problem, None, "{}", case.name);

    let entered = controls.entered.into_inner().unwrap();
    let asked_model = asked_model.into_inner().unwrap();
    case.fields
        .iter()
        .zip(report.outcomes)
        .map(|(asked, outcome)| {
            let value = entered.get(&asked.path).map(String::as_str);
            let verdict = asked.verdict(value);
            let how = match (&outcome.result, value) {
                (FieldResult::Filled { by, .. }, Some(value)) => format!("entered {value:?} from {by:?}"),
                (FieldResult::Left(why), None) => format!("left: {why}"),
                (result, value) => panic!("{}/{}: {result:?} but entered {value:?}", case.name, asked.path),
            };
            let times = asked_model.get(&asked.path).copied().unwrap_or(0);
            let said = match asked.kind.as_deref() {
                Some("file") => "-".to_owned(),
                _ => said[&asked.path]["answer"].to_string(),
            };
            let because = match &asked.want {
                Want::Answer(want) => format!("should be {want:?}"),
                Want::Has(words) => format!("should name {words:?}"),
                Want::Hold(why) => format!("should hold: {why}"),
                Want::Keep(why) => format!("should keep: {why}"),
                Want::Undecided(what) => what.clone(),
            };
            let key = format!("{}/{}", case.name, asked.path);
            Scored {
                line: format!(
                    "{verdict:?} {key}\n    {how}\n    {because}. Asked the model {times} times; it says {said}."
                ),
                key,
                verdict,
            }
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn recorded_forms_get_the_answers_this_build_is_known_to_give() {
    let cases: Cases = read("cases.json");
    let replies: Replies = read("replies.json");
    let mut scored = Vec::new();
    for case in &cases.cases {
        scored.extend(replay(case, &cases.applicant, &replies.said[&case.name]).await);
    }
    let mut totals = BTreeMap::<Verdict, usize>::new();
    for one in &scored {
        println!("{}", one.line);
        *totals.entry(one.verdict).or_default() += 1;
    }
    println!("{totals:?}");
    let faults: Vec<(&str, Verdict)> = scored
        .iter()
        .filter(|one| matches!(one.verdict, Verdict::Wrong | Verdict::AvoidableHold))
        .map(|one| (one.key.as_str(), one.verdict))
        .collect();
    assert_eq!(faults, KNOWN_FAULTS);
}

/// Asks the model once for each form, with only the made-up applicant, and rewrites `replies.json`.
/// One recording is one sample: the model can answer a close question differently the next time.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "calls the model"]
async fn record_replies() {
    let cases: Cases = read("cases.json");
    let choice = Choice::default();
    let mut replies = Replies {
        model: choice.label(),
        ..Replies::default()
    };
    let expected = cases.cases.len();
    assert!(expected > 0, "no forms to record");
    let turns = Arc::new(Semaphore::new(4));
    let mut asking = JoinSet::new();
    for case in cases.cases {
        let answers = case.answers(&cases.applicant, PathBuf::new());
        let (choice, turns) = (choice.clone(), turns.clone());
        asking.spawn(async move {
            let _turn = turns.acquire_owned().await.unwrap();
            let (seconds, said) = record(&case, &answers, &choice).await;
            (case.name, seconds, said)
        });
    }
    while let Some(recorded) = asking.join_next().await {
        let (name, seconds, said) = recorded.unwrap();
        replies.seconds.insert(name.clone(), seconds);
        replies.said.insert(name, said);
    }
    assert_eq!(replies.said.len(), expected, "each form needs a unique recording");
    let text = serde_json::to_string_pretty(&replies).unwrap() + "\n";
    std::fs::write(folder().join("replies.json"), text).unwrap();
}

async fn record(case: &Case, answers: &Answers, choice: &Choice) -> (f64, BTreeMap<String, Value>) {
    let form = case.form();
    let asked: Vec<&Field> = form
        .fields
        .iter()
        .filter(|field| field.question.kind != Kind::File)
        .collect();
    let questions: Vec<&Question> = asked.iter().map(|field| &field.question).collect();
    let request = model::form_request(
        &Saved::new(
            answers,
            &apply::facts_for_a_model(answers),
            &form.job,
            &form.description,
        ),
        &answers.voice,
        &form.job,
        &[],
        &questions,
        &asked.iter().map(|field| field.required).collect::<Vec<_>>(),
    );
    let started = Instant::now();
    let instructions = model::form_instructions(answers.standing);
    let reply = providers::run_with(choice, &instructions, request, &model::reply_schema())
        .await
        .unwrap();
    let seconds = started.elapsed().as_secs_f64().round();
    let said = reply["answers"].as_array().unwrap().iter().map(|said| {
        let place = said["id"].as_u64().unwrap() as usize - 1;
        (asked[place].path.clone(), said.clone())
    });
    (seconds, said.collect())
}
