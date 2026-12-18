//! Fills an application on an Eightfold career site. The fill presses no button that sends the
//! application: `System::submit` presses "Submit application" afterwards.
//!
//! Eightfold hosts career sites at `<company>.eightfold.ai`, and some companies, such as
//! Microsoft, under a name of their own. A posting is `/careers/job/<pid>`, and its application
//! is one page at `/careers/apply?pid=<pid>`.
//!
//! The page asks `/api/application/v2/questions` for the form, and that reply lists every
//! question with its type and its options, including the questions that show only after another
//! answer. Each question on the page has a label whose id is the question's own id, so the fill
//! reads the questions on screen and takes their options from the reply. A question that shows
//! after an answer, such as the state after the country, is filled in the next round.
//!
//! Most sites take applications without an account. Microsoft's does not, and its sign-in goes
//! through Microsoft, LinkedIn, Google or Facebook, which Maverick leaves to the user.
//!
//! Verified on live forms without an account: the resume upload and its privacy agreement, text
//! fields, the phone as a number box, a date, yes or no questions, drop-down lists, tick boxes,
//! and one submitted application with what Eightfold shows after it. Signed-in forms and the
//! message for a form that Eightfold's own check refused are not verified.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use jiff::civil::Date;
use serde::Deserialize;

use crate::answers::{Answer, Answers, Kind, Question, Role};
use crate::apply::{
    self, End, Enter, Field, FieldResult, FillError, Form, Outcome, Problem, Report, during, expect_value, plain_text,
    quoted, settles,
};
use crate::page::{Key, Locator, Page, PageError};

/// What Eightfold shows once an application went through: the thanks over its success page at
/// `/careers/apply/success`, and the picture on that page.
pub const SUBMITTED: &str = r#"#form-submission-success-message, [data-test-id="success-page-svg"], [data-test-id="multistage-success-page-svg"]"#;

/// Script for the messages Eightfold writes under the fields its own check refused, after a
/// press on Submit.
pub const REFUSED: &str = r#"[...document.querySelectorAll('[id$="_error"]')].map((error) => error.textContent.replace(/\s+/g, " ").trim()).filter(Boolean)"#;

/// How long the application gets to show its form, or a sign-in, after it opens.
const SCREEN_WAIT: Duration = Duration::from_secs(30);
const LOOK_GAP: Duration = Duration::from_millis(400);
const UPLOAD_WAIT: Duration = Duration::from_secs(45);
/// How long the privacy agreement gets to close after a click, before Maverick clicks again.
const AGREEMENT_GAP: Duration = Duration::from_millis(1500);
/// How many times the fill reads the page again for questions that an answer brought out.
const MOST_ROUNDS: usize = 5;
/// How long Eightfold gets to read an uploaded resume into the form.
const PARSE_WAIT: Duration = Duration::from_secs(15);
/// How often in a row the form's fields must look the same before the resume counts as read.
const STEADY_LOOKS: u32 = 5;

/// True for an address on an Eightfold career site that names a posting.
pub fn is_posting(address: &str) -> bool {
    posting(address).is_some()
}

/// The posting's page, `https://<site>/careers/job/<pid>`.
pub fn posting_address(address: &str) -> Option<String> {
    posting(address).map(|(host, pid)| format!("https://{host}/careers/job/{pid}"))
}

/// The posting's application, `https://<site>/careers/apply?pid=<pid>`.
pub fn form_address(address: &str) -> Option<String> {
    posting(address).map(|(host, pid)| format!("https://{host}/careers/apply?pid={pid}"))
}

/// The address of the posting's public data, which answers 404 once the posting is gone.
pub fn job_data_address(address: &str) -> Option<String> {
    posting(address).map(|(host, pid)| format!("https://{host}/api/apply/v2/jobs/{pid}"))
}

/// The site and the posting's number.
fn posting(address: &str) -> Option<(&str, &str)> {
    let (host, pid) = posting_on_any_site(address)?;
    let site = (host.ends_with(".eightfold.ai") && host != "app.eightfold.ai") || host == "apply.careers.microsoft.com";
    site.then_some((host, pid))
}

/// The site and the posting's number, on a site of any name. An employer may send its
/// `eightfold.ai` address on to its own, such as `careers.example.com`, with the same paths.
fn posting_on_any_site(address: &str) -> Option<(&str, &str)> {
    let rest = address.strip_prefix("https://")?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let path = path.split('#').next().unwrap_or(path);
    let pid = match path.strip_prefix("careers/job/") {
        Some(rest) => rest.split('/').next()?,
        None if matches!(path, "careers" | "careers/" | "careers/apply" | "careers/apply/") => {
            query.split(['&', '#']).find_map(|pair| pair.strip_prefix("pid="))?
        }
        None => return None,
    };
    (!pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit())).then_some((host, pid))
}

/// Fills the application in a tab on an Eightfold posting or on its application.
pub async fn fill(page: &Page, answers: &Answers) -> Result<Report, FillError> {
    let address = page
        .evaluate("location.href")
        .await
        .map_err(during("reading the tab's address"))?;
    let address = address.as_str().unwrap_or_default().to_owned();
    // The tab was opened on an Eightfold address, and the site may have sent it on to its own name.
    let form = posting_on_any_site(&address)
        .map(|(host, pid)| format!("https://{host}/careers/apply?pid={pid}"))
        .ok_or_else(|| FillError::NotAPosting(address.clone()))?;
    if !address.contains("/careers/apply") {
        page.navigate(&form).await.map_err(during("opening the application"))?;
    }
    match screen(page).await? {
        Screen::Form => {}
        Screen::SignIn => return Err(sign_in_needed()),
        Screen::Closed => return Err(FillError::Closed),
    }
    page.evaluate(NO_FILE_PREVIEWS)
        .await
        .map_err(during("keeping file previews out of the page"))?;

    let read = page
        .evaluate(QUESTIONS)
        .await
        .map_err(during("reading the form's questions"))?;
    let asked = Asked::deserialize(read)
        .map_err(|error| FillError::UnexpectedForm(format!("the questions could not be read: {error}")))?;
    match asked.status {
        200 => {}
        401 => return Err(sign_in_needed()),
        400 | 404 if asked.message.contains("not valid") || asked.message.contains("not found") => {
            return Err(FillError::Closed);
        }
        status => {
            return Err(FillError::UnexpectedForm(format!(
                "Eightfold answered {status} for the questions: {}",
                asked.message
            )));
        }
    }

    // An Eightfold form asks its voluntary questions beside the rest, so the model reads the
    // user's disclosures with the facts. Its instructions keep them to the questions that ask.
    let disclosing;
    let answers = match answers.disclosures.is_empty() {
        true => answers,
        false => {
            disclosing = Answers {
                facts: [answers.disclosures.as_slice(), answers.facts.as_slice()].concat(),
                ..answers.clone()
            };
            &disclosing
        }
    };
    let eightfold = Eightfold {
        agrees_to_terms: answers.standing.agrees_to_terms,
        controls: Mutex::new(HashMap::new()),
        notes: Mutex::new(Vec::new()),
    };
    let mut whole = Report {
        outcomes: Vec::new(),
        model_problem: None,
        note: None,
        end: End::Page,
    };
    let mut done: HashSet<String> = HashSet::new();
    // The questions in the order the fill took them, each with what happened to it last.
    let mut taken: Vec<(String, Outcome)> = Vec::new();
    let mut tried_again: HashSet<String> = HashSet::new();
    for _ in 0..MOST_ROUNDS {
        let seen = page.evaluate(READ).await.map_err(during("reading the form"))?;
        let seen: Vec<Seen> = Vec::deserialize(seen)
            .map_err(|error| FillError::UnexpectedForm(format!("the form's fields could not be read: {error}")))?;
        let new: Vec<Seen> = seen.into_iter().filter(|seen| !done.contains(&seen.path)).collect();
        if new.is_empty() {
            break;
        }
        // Eightfold reads an uploaded resume into the form a moment after it shows the file. On a
        // live form that wiped the phone number typed meanwhile, so the resume goes in alone.
        // The agreement can show after the resume's file does, and it then covers the whole form.
        eightfold
            .accept_agreement(page)
            .await
            .map_err(during("accepting the privacy agreement"))?;
        let resume = |seen: &Seen| seen.control == "resume" && !seen.held;
        let alone = new.iter().any(resume) && new.len() > 1;
        let new: Vec<Seen> = new.into_iter().filter(|seen| !alone || resume(seen)).collect();
        {
            let mut controls = eightfold
                .controls
                .lock()
                .expect("no code panics while holding this lock");
            for seen in &new {
                done.insert(seen.path.clone());
                controls.insert(seen.path.clone(), seen.control.clone());
            }
        }
        let report = apply::fill_form(
            page,
            answers,
            Form {
                job: asked.job.clone(),
                description: plain_text(&asked.description),
                fields: fields(&new),
            },
            &eightfold,
        )
        .await?;
        whole.model_problem = whole.model_problem.or(report.model_problem);
        for (seen, outcome) in new.iter().zip(report.outcomes) {
            // An answer that did not go in gets one more try on the next round: the page may
            // have drawn the field anew while Maverick typed.
            if matches!(outcome.result, FieldResult::Failed(_)) && tried_again.insert(seen.path.clone()) {
                done.remove(&seen.path);
            }
            match taken.iter_mut().find(|(path, _)| *path == seen.path) {
                Some((_, last)) => *last = outcome,
                None => taken.push((seen.path.clone(), outcome)),
            }
        }
        if alone {
            parsed(page).await?;
        }
    }
    whole.outcomes = taken.into_iter().map(|(_, outcome)| outcome).collect();
    let notes = eightfold
        .notes
        .into_inner()
        .expect("no code panics while holding this lock");
    whole.note = (!notes.is_empty()).then(|| notes.join(" "));
    Ok(whole)
}

/// Waits until Eightfold has read the uploaded resume: the form's fields hold still for a
/// while. Eightfold gives no sign of its own, and a resume it reads nothing from changes nothing.
async fn parsed(page: &Page) -> Result<(), FillError> {
    const FIELDS: &str = r#"[...document.querySelectorAll("input, select, textarea")]
        .map((field) => field.id + "=" + (field.value ?? "").length).join(" ")"#;
    let deadline = Instant::now() + PARSE_WAIT;
    let (mut last, mut steady) = (None::<serde_json::Value>, 0);
    while Instant::now() < deadline && steady < STEADY_LOOKS {
        tokio::time::sleep(LOOK_GAP).await;
        let now = match page.evaluate(FIELDS).await {
            Ok(now) => now,
            Err(error) if error.ends_the_work() => {
                return Err(during("waiting for Eightfold to read the resume")(error));
            }
            Err(_) => continue,
        };
        steady = if last.as_ref() == Some(&now) { steady + 1 } else { 1 };
        last = Some(now);
    }
    Ok(())
}

fn sign_in_needed() -> FillError {
    FillError::SignIn(
        "This Eightfold career site shows the application only to a signed-in account, and its sign-in goes \
         through Microsoft, LinkedIn, Google or Facebook, which Maverick leaves to you. Sign in in that tab, \
         then click Fill form again."
            .into(),
    )
}

enum Screen {
    Form,
    SignIn,
    Closed,
}

/// Waits for the application to show its form, a sign-in, or word that the posting is gone.
async fn screen(page: &Page) -> Result<Screen, FillError> {
    const LOOK: &str = r#"(() => {
        const shown = (el) => el.getClientRects().length > 0;
        const text = document.body?.innerText ?? "";
        const buttons = [...document.querySelectorAll("button")].filter(shown);
        if (buttons.some((button) => /^sign in (using|with) /i.test(button.textContent.trim()))) return "sign-in";
        if (/need to be logged.in to apply/i.test(text)) return "sign-in";
        if (/no longer (available|accepting)|is not valid\. please select a different position|job .* not found/i.test(text)) return "closed";
        if ([...document.querySelectorAll('label[id$="_label"], legend[id$="_legend"]')].some(shown)) return "form";
        return "waiting";
    })()"#;
    let deadline = Instant::now() + SCREEN_WAIT;
    loop {
        let looked = page
            .evaluate(LOOK)
            .await
            .map_err(during("waiting for the application"))?;
        match looked.as_str() {
            Some("form") => return Ok(Screen::Form),
            Some("sign-in") => return Ok(Screen::SignIn),
            Some("closed") => return Ok(Screen::Closed),
            _ => {}
        }
        if Instant::now() >= deadline {
            return Err(FillError::UnexpectedForm(format!(
                "the application showed no form within {} seconds",
                SCREEN_WAIT.as_secs()
            )));
        }
        tokio::time::sleep(LOOK_GAP).await;
    }
}

/// Keeps the page from showing an uploaded file in a frame.
///
/// Eightfold shows an uploaded resume in a frame, and Chrome draws a PDF with its own PDF
/// viewer, which is an extension. Chrome takes the debugger off a tab the moment a frame in it
/// loads an extension's page, so the fill would stop right after the upload. The upload itself
/// does not need the preview.
const NO_FILE_PREVIEWS: &str = r#"(() => {
    if (window.__maverickNoFilePreviews) return;
    window.__maverickNoFilePreviews = true;
    const file = (url) => /[?&]inline=true|\.(pdf|docx?)([?#&]|$)/i.test(String(url ?? ""));
    for (const [kind, name] of [[HTMLIFrameElement, "src"], [HTMLEmbedElement, "src"], [HTMLObjectElement, "data"]]) {
        const own = Object.getOwnPropertyDescriptor(kind.prototype, name);
        Object.defineProperty(kind.prototype, name, {
            ...own,
            set(value) { own.set.call(this, file(value) ? "about:blank" : value); },
        });
    }
    const setAttribute = Element.prototype.setAttribute;
    Element.prototype.setAttribute = function (name, value) {
        const framed = this instanceof HTMLIFrameElement || this instanceof HTMLEmbedElement || this instanceof HTMLObjectElement;
        return setAttribute.call(this, name, framed && /^(src|data)$/i.test(name) && file(value) ? "about:blank" : value);
    };
})()"#;

/// The job and the reply about the questions, as the page script reads them.
#[derive(Debug, Deserialize)]
struct Asked {
    status: u16,
    #[serde(default)]
    message: String,
    #[serde(default)]
    job: String,
    #[serde(default)]
    description: String,
}

/// Fetches the questions the page asked for, as the page asked for them, and keeps them on the
/// page for `READ`. Also fetches the job description for the model.
const QUESTIONS: &str = r#"(async () => {
    const asked = performance.getEntriesByType("resource").map((entry) => entry.name)
        .find((name) => name.includes("/api/application/v2/questions"));
    const pid = new URLSearchParams(location.search).get("pid");
    let address = asked;
    if (!address) {
        let domain = "";
        try { domain = JSON.parse(document.getElementById("pcsx-data")?.textContent ?? "{}").domain ?? ""; } catch {}
        address = `/api/application/v2/questions?domain=${encodeURIComponent(domain)}&pids=${pid}&user_mode=logged_out_candidate`;
    }
    const reply = await fetch(address, { credentials: "include" });
    let body = {};
    try { body = await reply.json(); } catch {}
    const status = Number(body.status ?? reply.status);
    const message = String(body.error?.message || body.data?.message || "");
    if (status !== 200) return { status, message };
    window.__maverickQuestions = body.data?.fields ?? [];
    const position = (body.data?.positions ?? [])[0] ?? {};
    const places = (position.locations ?? []).join("; ");
    const job = [position.name, places].filter(Boolean).join(", ");
    let description = "";
    try {
        const posting = await fetch(`/api/apply/v2/jobs/${pid}`, { credentials: "include" });
        if (posting.ok) description = (await posting.json()).job_description ?? "";
    } catch {}
    return { status, message, job, description };
})()"#;

/// One question on screen, as the page script reads it.
#[derive(Debug, Deserialize, PartialEq)]
struct Seen {
    /// The id of the question's control in the page, which its label names.
    path: String,
    /// The question's id in Eightfold's reply, or empty when the reply has none for it.
    #[serde(default)]
    id: String,
    /// `resume`, `file`, `text`, `textarea`, `phone`, `date`, `radios`, `select`, `checks`, `check`,
    /// or what else the page shows.
    control: String,
    title: String,
    required: bool,
    held: bool,
    #[serde(default)]
    options: Vec<String>,
}

/// Reads the questions on screen. Each has a label, or a legend, whose id is the question's id
/// with `_label` or `_legend` after it.
const READ: &str = r#"(() => {
    const shown = (el) => el.getClientRects().length > 0;
    const clean = (text) => (text ?? "").replace(/\s+/g, " ").replace(/\s*\*$/, "").trim();
    const sanitized = (id) => String(id).replace(/[^A-Za-z0-9_]/g, "_");
    const questions = new Map();
    for (const section of window.__maverickQuestions ?? []) {
        for (const question of section.questions ?? []) questions.set(sanitized(question.questionId), question);
    }
    // The page's id is the section's name and the question's id, so the longest id that ends it wins.
    const questionOf = (path) => {
        let best = null, length = -1;
        for (const [id, question] of questions) {
            if ((path === id || path.endsWith("_" + id)) && id.length > length) { best = question; length = id.length; }
        }
        return best;
    };
    const optionsOf = (question) => {
        const options = question?.selectOptions ?? question?.radioOptions ?? question?.checkboxOptions ?? question?.multiselectOptions ?? {};
        if (options.apiEndpoint) return null;
        return (options.choices ?? question?.choices ?? []).map((choice) => clean(choice.label));
    };
    const labelFor = (input) => clean(document.querySelector(`label[for="${CSS.escape(input.id)}"]`)?.textContent ?? input.value);
    const out = [];
    for (const label of document.querySelectorAll('label[id$="_label"], legend[id$="_legend"]')) {
        if (!shown(label)) continue;
        const path = label.id.replace(/_(label|legend)$/, "");
        let box = label.parentElement;
        for (let up = 0; up < 6 && box; up++, box = box.parentElement) {
            if (box.querySelector('input:not([type="hidden"]), textarea, [role="radiogroup"]')) break;
        }
        if (!box) continue;
        const question = questionOf(path);
        const type = question?.type ?? "";
        const control = document.getElementById(path);
        const title = clean(label.textContent);
        const required = /(^|\s)required-/.test(label.className) || question?.required === true;
        // A site may number its questions, and the id is read as text either way.
        const base = { path, id: String(question?.questionId ?? ""), title, required, options: [] };
        const file = box.querySelector('input[type="file"]');
        if (type === "resumeUpload" || (file && /^resume_/i.test(path))) {
            out.push({ ...base, control: "resume", held: /\.(pdf|docx?)\b/i.test(box.innerText) });
        } else if (file) {
            out.push({ ...base, control: "file", held: false });
        } else if (control?.getAttribute("role") === "radiogroup") {
            const radios = [...control.querySelectorAll('input[type="radio"]')];
            out.push({ ...base, control: "radios", held: radios.some((radio) => radio.checked), options: radios.map(labelFor) });
        } else if (control?.querySelector('input[role="combobox"]')) {
            const options = optionsOf(question);
            out.push({
                ...base,
                control: options && options.length > 0 ? "select" : "search",
                held: control.querySelector('input[role="combobox"]').value.trim() !== "",
                options: options ?? [],
            });
        } else if (box.querySelector('input[type="checkbox"]')) {
            const boxes = [...box.querySelectorAll('input[type="checkbox"]')];
            out.push({
                ...base,
                control: boxes.length > 1 ? "checks" : "check",
                held: boxes.some((tick) => tick.checked),
                options: boxes.length > 1 ? boxes.map(labelFor) : [],
            });
        } else if (control?.tagName === "TEXTAREA") {
            out.push({ ...base, control: "textarea", held: control.value.trim() !== "" });
        } else if (control?.tagName === "INPUT") {
            // A box that takes only digits, as a number box does, gets the number without its code.
            const digits = control.type === "number" || control.type === "tel";
            // So does a plain box named for the number, which sits beside a list of country codes.
            const named = /^((mobile|cell|home|work|primary|contact|daytime) )?(tele)?phone( (number|no\.?))?$/i.test(title);
            const kind = type === "phone" || named || /phone/i.test(path) && (label.tagName === "LEGEND" || digits)
                ? "phone" : type === "date" ? "date" : "text";
            out.push({ ...base, control: kind, held: control.value.trim() !== "" });
        } else {
            out.push({ ...base, control: type || control?.tagName?.toLowerCase() || "unknown", held: false });
        }
    }
    return out;
})()"#;

fn fields(seen: &[Seen]) -> Vec<Field> {
    seen.iter()
        // The user has a phone number without an extension, and the phone number would fill it.
        .filter(|seen| seen.required || !asks_for_extension(&seen.title))
        .map(|seen| {
            let (kind, role) = question_of(seen);
            Field {
                path: seen.path.clone(),
                required: seen.required,
                held: seen.held,
                question: Question {
                    title: seen.title.clone(),
                    kind,
                    role,
                },
            }
        })
        .collect()
}

/// True for a box that takes a phone number's extension, such as "Phone Extension".
fn asks_for_extension(title: &str) -> bool {
    let title = title.to_lowercase();
    title.contains("phone") && title.contains("extension")
}

fn question_of(seen: &Seen) -> (Kind, Option<Role>) {
    let title = seen.title.to_lowercase();
    let title = title.trim();
    let role = match seen.id.as_str() {
        "firstname" => Some(Role::FirstName),
        "lastname" => Some(Role::LastName),
        _ => match title {
            "middle name" => Some(Role::MiddleName),
            "address" | "address line 1" | "street address" | "street" => Some(Role::Street),
            "city" => Some(Role::City),
            "postal code" | "zip code" | "zip" | "zip/postal code" => Some(Role::PostalCode),
            "country" => Some(Role::Country),
            _ if title.starts_with("state") => Some(Role::Region),
            // "Phone Device Type" asks for the kind of phone, not for the number.
            _ if title.contains("phone") && (title.contains("type") || title.contains("device")) => {
                Some(Role::PhoneKind)
            }
            _ => None,
        },
    };
    let options = || seen.options.clone();
    let kind = match seen.control.as_str() {
        "resume" => return (Kind::File, Some(Role::Resume)),
        "file" => Kind::File,
        "phone" => Kind::Phone,
        "text" if seen.id == "email" || title == "email" => Kind::Email,
        "text" => Kind::Text,
        "textarea" => Kind::LongText,
        "date" => Kind::Date,
        "check" => Kind::YesNo,
        "radios" | "select" if is_yes_or_no(&seen.options) => Kind::YesNo,
        // A country list words its countries its own way, so the fill picks the nearest one.
        "select" | "search" if role == Some(Role::Country) => Kind::Search,
        "radios" | "select" => Kind::Choice { options: options() },
        "checks" => Kind::Choices { options: options() },
        "search" => Kind::Search,
        other => Kind::Unsupported(other.to_owned()),
    };
    (kind, role)
}

/// True when `shown` is `date`, in any of the ways a date field writes one.
fn says_date(shown: &str, date: Date) -> bool {
    [
        "%m/%d/%Y",
        "%-m/%-d/%Y",
        "%d %b %Y",
        "%-d %b %Y",
        "%d %B %Y",
        "%-d %B %Y",
        "%b %-d, %Y",
        "%B %-d, %Y",
        "%Y-%m-%d",
    ]
    .iter()
    .any(|format| date.strftime(format).to_string().eq_ignore_ascii_case(shown.trim()))
}

fn is_yes_or_no(options: &[String]) -> bool {
    let mut words: Vec<String> = options.iter().map(|option| option.to_lowercase()).collect();
    words.sort();
    words == ["no", "yes"]
}

struct Eightfold {
    agrees_to_terms: bool,
    /// The control of each question the fill has read, by its id in the page.
    controls: Mutex<HashMap<String, String>>,
    /// What the user should know about the fill, such as an agreement Maverick accepted.
    notes: Mutex<Vec<String>>,
}

impl Enter for Eightfold {
    async fn enter(&self, page: &Page, field: &Field, answer: &Answer) -> Result<String, Problem> {
        let control = self
            .controls
            .lock()
            .expect("no code panics while holding this lock")
            .get(&field.path)
            .cloned()
            .unwrap_or_default();
        let path = field.path.as_str();
        match (answer, control.as_str()) {
            (Answer::File(file), "resume") => self.upload_resume(page, path, file).await,
            (Answer::File(file), _) => upload(page, path, file).await,
            (Answer::Text(text), "phone") => enter_phone(page, path, text).await,
            (Answer::Text(text), "select" | "search") => pick(page, path, text).await,
            (Answer::Text(text), _) => {
                let input = by_id(path);
                page.fill(&input, text).await?;
                expect_value(page, &input, text).await
            }
            (Answer::Date(date), _) => {
                let input = by_id(path);
                let written = date.strftime("%m/%d/%Y").to_string();
                page.fill(&input, &written).await?;
                page.press(Key::Escape).await?;
                // The field shows the date its own way. A live form showed "18 Dec 2026".
                let value = format!("({})?.value?.trim() ?? ''", input.as_script());
                settles(page, &format!("({value}) !== ''")).await?;
                let shown = page.evaluate(&value).await?.as_str().unwrap_or_default().to_owned();
                if says_date(&shown, *date) {
                    Ok(shown)
                } else {
                    Err(Problem::Shows(shown))
                }
            }
            (Answer::YesNo(yes), "check") => tick(page, path, *yes).await,
            (Answer::YesNo(yes), _) => choose(page, path, &control, if *yes { "Yes" } else { "No" }).await,
            (Answer::Choice(wanted), _) => choose(page, path, &control, wanted).await,
            (Answer::Choices(wanted), _) => {
                for option in wanted {
                    tick_option(page, path, option).await?;
                }
                Ok(wanted.join(", "))
            }
        }
    }
}

/// How often Maverick clicks an agreement that stays on screen.
const AGREEMENT_TRIES: usize = 4;
const AGREED: &str = "Maverick accepted the site's privacy agreement for the resume, as your standing answers allow.";

impl Eightfold {
    /// Accepts the privacy agreement when it is on screen and the user's standing answers allow
    /// it. On live forms it came up after the uploaded file already showed, and then every
    /// click on the form met it.
    async fn accept_agreement(&self, page: &Page) -> Result<(), PageError> {
        let button = Locator::script(
            "the privacy agreement's I Agree button",
            r#"(() => {
                const button = document.getElementById("confirmUploadResume");
                const box = button?.getBoundingClientRect();
                if (!box || box.width === 0) return null;
                const top = document.elementFromPoint(box.left + box.width / 2, box.top + box.height / 2);
                return top && button.contains(top) ? button : null;
            })()"#,
        );
        for _ in 0..AGREEMENT_TRIES {
            let asks = page.evaluate(&format!("!!({})", button.as_script())).await? == true;
            if !asks || !self.agrees_to_terms {
                break;
            }
            match page.click(&button).await {
                Ok(()) => {
                    let mut notes = self.notes.lock().expect("no code panics while holding this lock");
                    if !notes.iter().any(|note| note == AGREED) {
                        notes.push(AGREED.to_owned());
                    }
                }
                Err(PageError::Covered { .. }) => {}
                Err(error) => return Err(error),
            }
            tokio::time::sleep(AGREEMENT_GAP).await;
        }
        Ok(())
    }

    /// Uploads the resume. Eightfold then asks to accept its privacy agreement before it reads
    /// the resume, which Maverick does only when the user's standing answers allow it.
    async fn upload_resume(&self, page: &Page, path: &str, file: &std::path::Path) -> Result<String, Problem> {
        let name = file_name(file);
        page.upload(&file_input(path), &[file]).await?;
        let agreement = Locator::script(
            "the privacy agreement's I Agree button",
            // The closed agreement keeps its button in the page, under the rest of it, so only a
            // button on top counts.
            r#"(() => {
                const button = document.getElementById("confirmUploadResume");
                const box = button?.getBoundingClientRect();
                if (!box || box.width === 0) return null;
                const top = document.elementFromPoint(box.left + box.width / 2, box.top + box.height / 2);
                return top && button.contains(top) ? button : null;
            })()"#,
        );
        let deadline = Instant::now() + UPLOAD_WAIT;
        let mut agreed = false;
        loop {
            if Instant::now() >= deadline {
                return Err(Problem::Mismatch("Eightfold did not show the uploaded resume"));
            }
            let asks = page.evaluate(&format!("!!({})", agreement.as_script())).await? == true;
            if !asks && shows_file(page, path, &name).await? {
                return Ok(name);
            }
            if asks {
                if !self.agrees_to_terms {
                    page.click(&Locator::css("#cancelUploadResume")).await?;
                    return Err(Problem::Mismatch(
                        "the site asks you to accept its privacy agreement before it takes a resume, and your \
                         standing answers leave agreements to you",
                    ));
                }
                // A click while the agreement fades in can do nothing, so the click repeats while
                // the agreement shows.
                match page.click(&agreement).await {
                    Ok(()) if !agreed => {
                        agreed = true;
                        self.notes
                            .lock()
                            .expect("no code panics while holding this lock")
                            .push(AGREED.into());
                    }
                    Ok(()) | Err(PageError::Covered { .. }) => {}
                    Err(error) => return Err(error.into()),
                }
                tokio::time::sleep(AGREEMENT_GAP).await;
            }
            tokio::time::sleep(LOOK_GAP).await;
        }
    }
}

/// The control of the question with this id in the page.
fn by_id(path: &str) -> Locator {
    Locator::script(
        format!("the field {path}"),
        format!("document.getElementById({})", quoted(path)),
    )
}

/// The box around a question: the nearest parent of its label that holds a control.
fn question_box(path: &str) -> String {
    format!(
        r#"(() => {{
            const label = document.getElementById({label}) ?? document.getElementById({legend});
            let box = label?.parentElement;
            for (let up = 0; up < 6 && box; up++, box = box.parentElement) {{
                if (box.querySelector('input:not([type="hidden"]), textarea, [role="radiogroup"]')) return box;
            }}
            return null;
        }})()"#,
        label = quoted(&format!("{path}_label")),
        legend = quoted(&format!("{path}_legend")),
    )
}

fn file_input(path: &str) -> Locator {
    Locator::script(
        format!("the file input of {path}"),
        format!(
            r#"({})?.querySelector('input[type="file"]') ?? null"#,
            question_box(path)
        ),
    )
}

fn file_name(file: &std::path::Path) -> String {
    file.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

async fn shows_file(page: &Page, path: &str, name: &str) -> Result<bool, Problem> {
    let shows = format!("(({})?.innerText ?? '').includes({})", question_box(path), quoted(name));
    Ok(page.evaluate(&shows).await? == true)
}

async fn upload(page: &Page, path: &str, file: &std::path::Path) -> Result<String, Problem> {
    let name = file_name(file);
    page.upload(&file_input(path), &[file]).await?;
    let deadline = Instant::now() + UPLOAD_WAIT;
    while Instant::now() < deadline {
        if shows_file(page, path, &name).await? {
            return Ok(name);
        }
        tokio::time::sleep(LOOK_GAP).await;
    }
    Err(Problem::Mismatch("Eightfold did not show the uploaded file"))
}

/// Types the number without the country code, which the list beside it holds.
async fn enter_phone(page: &Page, path: &str, number: &str) -> Result<String, Problem> {
    let digits: String = number.chars().filter(char::is_ascii_digit).collect();
    let national = match digits.len() {
        11 if digits.starts_with('1') => &digits[1..],
        _ => &digits[digits.len().saturating_sub(10)..],
    };
    let input = by_id(path);
    page.fill(&input, national).await?;
    let value = format!("({})?.value ?? ''", input.as_script());
    let same = format!("({value}).replace(/\\D/g, '').endsWith({})", quoted(national));
    let entered = settles(page, &same).await?;
    let shown = page.evaluate(&value).await?.as_str().unwrap_or_default().to_owned();
    if entered { Ok(shown) } else { Err(Problem::Shows(shown)) }
}

async fn choose(page: &Page, path: &str, control: &str, wanted: &str) -> Result<String, Problem> {
    match control {
        "select" | "search" => pick(page, path, wanted).await,
        _ => {
            tick_option(page, path, wanted).await?;
            Ok(wanted.to_owned())
        }
    }
}

/// Picks an option from a drop-down list. The option is the one the list spells as `wanted`,
/// or else the longest one that `wanted` starts with, or that starts with `wanted`, such as
/// "United States" for "United States of America".
async fn pick(page: &Page, path: &str, wanted: &str) -> Result<String, Problem> {
    let input = Locator::script(
        format!("the list {path}"),
        format!(
            r#"document.getElementById({})?.querySelector('input[role="combobox"]') ?? null"#,
            quoted(path)
        ),
    );
    let list = format!(
        r#"(() => {{
            const input = {};
            const list = input && document.getElementById(input.getAttribute("aria-controls"));
            return list ? [...list.querySelectorAll('[role="option"]')] : null;
        }})()"#,
        input.as_script()
    );
    let clean = r#"((text) => (text ?? "").replace(/\s+/g, " ").trim())"#;
    let shows = |option: &str| format!("{clean}(({})?.value) === {}", input.as_script(), quoted(option));
    page.click(&input).await?;
    if !settles(page, &format!("(({list}) ?? []).length > 0")).await? {
        return Err(Problem::Mismatch("the list showed no options"));
    }
    let chosen = page
        .evaluate(&format!(
            r#"(() => {{
                const clean = {clean};
                const norm = (text) => clean(text).toLowerCase();
                const wanted = norm({wanted});
                const names = (({list}) ?? []).map((option) => clean(option.title || option.textContent));
                const same = names.find((name) => norm(name) === wanted);
                if (same) return same;
                const near = names.filter((name) => name && (wanted.startsWith(norm(name)) || norm(name).startsWith(wanted)));
                near.sort((a, b) => b.length - a.length);
                return near[0] ?? null;
            }})()"#,
            wanted = quoted(wanted),
        ))
        .await?;
    let Some(chosen) = chosen.as_str().map(str::to_owned) else {
        page.press(Key::Escape).await?;
        return Err(Problem::Mismatch("the list has no such option"));
    };
    if page.evaluate(&shows(&chosen)).await? == true {
        page.press(Key::Escape).await?;
        return Ok(chosen);
    }
    // The list draws itself again while the page settles, so a mouse click can land on the
    // option next to this one. The option's own click does not move.
    let clicked = page
        .evaluate(&format!(
            r#"(() => {{
                const option = (({list}) ?? []).find((option) => {clean}(option.title || option.textContent) === {});
                if (!option) return false;
                option.click();
                return true;
            }})()"#,
            quoted(&chosen)
        ))
        .await?;
    if clicked != true {
        return Err(Problem::Mismatch("the option went away before Maverick could pick it"));
    }
    let closed = format!("({})?.getAttribute('aria-expanded') !== 'true'", input.as_script());
    if settles(page, &format!("{} && {closed}", shows(&chosen))).await? {
        Ok(chosen)
    } else {
        Err(Problem::Shows(text_shown(page, &input).await?))
    }
}

async fn text_shown(page: &Page, input: &Locator) -> Result<String, Problem> {
    let shown = page.evaluate(&format!("({})?.value ?? ''", input.as_script())).await?;
    Ok(shown.as_str().unwrap_or_default().trim().to_owned())
}

/// Ticks the radio button or the tick box whose label says `wanted`.
async fn tick_option(page: &Page, path: &str, wanted: &str) -> Result<(), Problem> {
    let input = Locator::script(
        format!("the option {wanted:?}"),
        format!(
            r#"(() => {{
                const norm = (text) => (text ?? "").replace(/\s+/g, " ").trim().toLowerCase();
                const box = {};
                const inputs = box ? [...box.querySelectorAll('input[type="radio"], input[type="checkbox"]')] : [];
                return inputs.find((input) => norm(document.querySelector(`label[for="${{CSS.escape(input.id)}}"]`)?.textContent ?? input.value) === {}) ?? null;
            }})()"#,
            question_box(path),
            quoted(&wanted.to_lowercase())
        ),
    );
    let set = format!("({})?.checked === true", input.as_script());
    if page.evaluate(&set).await? != true {
        page.click(&input).await?;
    }
    if settles(page, &set).await? {
        Ok(())
    } else {
        Err(Problem::Mismatch("the option did not stay ticked"))
    }
}

/// Ticks or clears a question's one tick box.
async fn tick(page: &Page, path: &str, yes: bool) -> Result<String, Problem> {
    let input = Locator::script(
        format!("the tick box of {path}"),
        format!(
            r#"({})?.querySelector('input[type="checkbox"]') ?? null"#,
            question_box(path)
        ),
    );
    let set = format!("({})?.checked === {yes}", input.as_script());
    if page.evaluate(&set).await? != true {
        page.click(&input).await?;
    }
    if settles(page, &set).await? {
        Ok(if yes { "ticked" } else { "not ticked" }.into())
    } else {
        Err(Problem::Mismatch("the box did not stay as set"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postings_are_recognized_on_eightfold_sites() {
        let job = "https://acme.eightfold.ai/careers/job/137484449509";
        for address in [
            job,
            "https://acme.eightfold.ai/careers/job/137484449509/1/011101a1-0000/abc=258",
            "https://acme.eightfold.ai/careers/apply?pid=137484449509&domain=acme.com",
            "https://acme.eightfold.ai/careers?pid=137484449509&domain=acme.com#job",
        ] {
            assert_eq!(posting_address(address).as_deref(), Some(job), "{address}");
        }
        assert_eq!(
            form_address(job).as_deref(),
            Some("https://acme.eightfold.ai/careers/apply?pid=137484449509")
        );
        assert_eq!(
            posting_address("https://apply.careers.microsoft.com/careers/job/1970393557074643?hl=en").as_deref(),
            Some("https://apply.careers.microsoft.com/careers/job/1970393557074643")
        );
        for address in [
            "https://acme.eightfold.ai/careers",
            "https://acme.eightfold.ai/careers/job/abc",
            "https://app.eightfold.ai/careers/job/1",
            "https://eightfold.ai.example.com/careers/job/1",
            "https://careers.microsoft.com/careers/job/1",
            "http://acme.eightfold.ai/careers/job/1",
        ] {
            assert!(!is_posting(address), "{address}");
        }
    }

    fn seen(path: &str, id: &str, control: &str, title: &str, options: &[&str]) -> Seen {
        Seen {
            path: path.into(),
            id: id.into(),
            control: control.into(),
            title: title.into(),
            required: true,
            held: false,
            options: options.iter().map(|&option| option.to_owned()).collect(),
        }
    }

    #[test]
    fn a_date_field_may_show_the_date_its_own_way() {
        let date = Date::constant(2026, 3, 5);
        for shown in ["03/05/2026", "5 Mar 2026", "05 Mar 2026", "March 5, 2026", "2026-03-05"] {
            assert!(says_date(shown, date), "{shown}");
        }
        assert!(!says_date("5 Apr 2026", date));
        assert!(!says_date("", date));
    }

    #[test]
    fn a_question_about_the_kind_of_phone_is_not_one_about_the_number() {
        let kind = seen(
            "Application_questions_q_device",
            "q_device",
            "select",
            "Phone Device Type",
            &["Mobile", "Landline"],
        );
        assert_eq!(question_of(&kind).1, Some(Role::PhoneKind));
        let number = seen("Contact_Information_phone", "phone", "phone", "Phone", &[]);
        assert_eq!(question_of(&number), (Kind::Phone, None));
    }

    #[test]
    fn an_optional_box_for_a_phone_extension_is_left_out() {
        let optional = |path: &str, title: &str| Seen {
            required: false,
            ..seen(path, "", "phone", title, &[])
        };
        let asked = fields(&[
            optional("Contact_Information_phone", "Phone Number"),
            optional("Contact_Information_ext", "Phone Extension"),
        ]);
        let paths: Vec<_> = asked.iter().map(|field| field.path.as_str()).collect();
        assert_eq!(paths, ["Contact_Information_phone"]);
        // A required one stays, so that the form's own check does not surprise the user.
        let required = seen("Contact_Information_ext", "", "phone", "Phone Extension", &[]);
        assert_eq!(fields(&[required]).len(), 1);
    }

    #[test]
    fn each_control_becomes_a_question_of_its_kind_and_role() {
        let read = [
            seen("Resume_resume", "resume", "resume", "Upload your resume", &[]),
            seen(
                "Contact_Information_firstname",
                "firstname",
                "text",
                "Legal First Name",
                &[],
            ),
            seen(
                "Contact_Information_lastname",
                "lastname",
                "text",
                "Legal Last Name",
                &[],
            ),
            seen("Contact_Information_email", "email", "text", "Email", &[]),
            seen("Contact_Information_phone", "phone", "phone", "Phone", &[]),
            seen(
                "Application_questions_126102_3",
                "126102-3",
                "radios",
                "Are you 18?",
                &["Yes", "No"],
            ),
            seen(
                "Application_questions_q_country",
                "q_country",
                "select",
                "Country",
                &["Chad", "United States"],
            ),
            seen(
                "Application_questions_q_state_q_country_1",
                "q_state_q_country_1",
                "select",
                "State / Province",
                &["Iowa"],
            ),
            seen("Application_questions_q_city", "q_city", "text", "City", &[]),
            seen("Application_questions_q_zip", "q_zip", "text", "Postal Code", &[]),
            seen(
                "Application_questions_q_middleName",
                "q_middleName",
                "text",
                "Middle Name",
                &[],
            ),
            seen(
                "Application_questions_q_gender",
                "q_gender",
                "select",
                "Gender",
                &["Female", "Male"],
            ),
            seen("Application_questions_q_attach", "q_attach", "file", "Attachments", &[]),
            seen("Application_questions_q_when", "q_when", "date", "Date Granted", &[]),
            seen("Application_questions_q_odd", "q_odd", "slider", "Odd", &[]),
        ];
        let got: Vec<(Kind, Option<Role>)> = fields(&read)
            .into_iter()
            .map(|field| (field.question.kind, field.question.role))
            .collect();
        assert_eq!(
            got,
            vec![
                (Kind::File, Some(Role::Resume)),
                (Kind::Text, Some(Role::FirstName)),
                (Kind::Text, Some(Role::LastName)),
                (Kind::Email, None),
                (Kind::Phone, None),
                (Kind::YesNo, None),
                (Kind::Search, Some(Role::Country)),
                (
                    Kind::Choice {
                        options: vec!["Iowa".into()]
                    },
                    Some(Role::Region)
                ),
                (Kind::Text, Some(Role::City)),
                (Kind::Text, Some(Role::PostalCode)),
                (Kind::Text, Some(Role::MiddleName)),
                (
                    Kind::Choice {
                        options: vec!["Female".into(), "Male".into()]
                    },
                    None
                ),
                (Kind::File, None),
                (Kind::Date, None),
                (Kind::Unsupported("slider".into()), None),
            ]
        );
    }
}
