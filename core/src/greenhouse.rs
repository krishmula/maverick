//! Fills an application form on a Greenhouse job board and stops. It never submits.
//!
//! The page holds the posting and its questions as data, and draws the form from that data.
//! The plan comes from the same data and not from guesses about the page. Greenhouse's public
//! API lists the questions too, but the page's content security policy blocks requests to it.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;

use crate::answers::{Answer, Answers, Kind, Question, Role, SchoolPart, WorkPart};
use crate::apply::{
    Enter, Field, FillError, Form, Problem, Report, during, expect_value, plain_text, quoted, settles, text_of,
};
use crate::page::{Key, Locator, Page, PageError};
use crate::questions::{self, Describes};

const FORM_WAIT: Duration = Duration::from_secs(20);
const OPTIONS_WAIT: Duration = Duration::from_secs(8);
const UPLOAD_WAIT: Duration = Duration::from_secs(30);

/// The element on the page Greenhouse opens once an application went through.
pub const SUBMITTED: &str = ".confirmation__content";

/// Gives the posting the page drew itself from, or null when the page holds none.
const FORM_DATA: &str = r#"(() => {
    const held = Object.values(window.__remixContext?.state?.loaderData ?? {}).find((data) => data?.jobPost);
    if (!held) return null;
    const { title, job_post_location, content, questions, employment, education_config, eeoc_sections, demographic_questions } = held.jobPost;
    return { title, job_post_location, content, questions, employment, education_config, eeoc_sections, demographic_questions };
})()"#;

/// The form, once it is ready for input. The server sends the form already drawn, and what is
/// typed before the page's script takes the form over is lost. The script's first act is to
/// ask for the credentials its file uploads need, and an upload before they arrive fails.
/// So the form is ready when that request is done.
/// The degrees Greenhouse offers in an education section. The page lists them only once the list is open.
const DEGREES: [&str; 10] = [
    "Associate's Degree",
    "Bachelor's Degree",
    "Doctor of Medicine (M.D.)",
    "Doctor of Philosophy (Ph.D.)",
    "Engineer's Degree",
    "High School",
    "Juris Doctor (J.D.)",
    "Master of Business Administration (M.B.A.)",
    "Master's Degree",
    "Other",
];

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// The fields of the voluntary self-identification sections. They are answered only from the
/// user's disclosures.
const VOLUNTARY: [&str; 5] = [
    "gender",
    "hispanic_ethnicity",
    "race",
    "veteran_status",
    "disability_status",
];

/// The page asks whether the applicant is Hispanic or Latino before it asks for a race, and
/// shows the race list only to one who answers no.
const HISPANIC: &str = "hispanic_ethnicity";
const HISPANIC_OR_LATINO: &str = "Hispanic or Latino";
const PHONE_COUNTRY: &str = "country";

const READY_FORM: &str = r#"(() => {
    const asked = performance
        .getEntriesByType("resource")
        .some((request) => request.name.includes("/uncacheable_attributes/presigned_fields"));
    return asked ? document.getElementById("application-form") : null;
})()"#;

/// The posting's address without anything a tracker or a campaign added to it.
/// An address on the older `boards.greenhouse.io` comes back on the host that serves the form.
pub fn posting_address(address: &str) -> Option<String> {
    posting(address).map(|posting| posting.address())
}

/// True for an address this module can fill.
pub fn is_posting(address: &str) -> bool {
    posting(address).is_some()
}

/// The address of a posting's application form. A hosted board shows the form on the posting's
/// own page. A company's career page shows Greenhouse's embedded form, which opens on its own.
pub fn form_address(address: &str) -> Option<String> {
    posting(address).map(|posting| posting.form())
}

/// Where a posting is on Greenhouse.
#[derive(Debug, PartialEq)]
struct Posting<'a> {
    on: Board<'a>,
    id: &'a str,
    /// True when the address is the page that holds the form.
    on_form: bool,
}

#[derive(Debug, PartialEq)]
enum Board<'a> {
    /// A hosted board. `region` is `eu.` for a board in the European region, and empty for the others.
    Hosted { region: &'a str, board: &'a str },
    /// Greenhouse's embedded form, which names the posting by its number alone.
    Embed,
    /// A company's own career page that embeds the posting, as `stripe.com/jobs/search?gh_jid=<id>`.
    /// `page` is the address up to its query.
    Company { page: &'a str },
}

impl Posting<'_> {
    fn address(&self) -> String {
        match &self.on {
            Board::Hosted { region, board } => {
                format!("https://job-boards.{region}greenhouse.io/{board}/jobs/{}", self.id)
            }
            Board::Embed => self.form(),
            Board::Company { page } => format!("https://{page}?gh_jid={}", self.id),
        }
    }

    /// The embedded form on the older host sends the browser on to the board that holds the
    /// posting, so the posting's number is enough to find it.
    fn form(&self) -> String {
        match &self.on {
            Board::Hosted { .. } => self.address(),
            Board::Embed | Board::Company { .. } => {
                format!("https://boards.greenhouse.io/embed/job_app?token={}", self.id)
            }
        }
    }
}

fn posting(address: &str) -> Option<Posting<'_>> {
    let (host, rest) = address.strip_prefix("https://")?.split_once('/')?;
    let (path, query) = match rest.split('#').next()?.split_once('?') {
        Some((path, query)) => (path, query),
        None => (rest.split('#').next()?, ""),
    };
    let number = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let param = |name: &str| {
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
            .filter(|value| number(value))
    };
    let on_greenhouse = host == "greenhouse.io" || host.ends_with(".greenhouse.io");
    if !on_greenhouse {
        let plain_host = !host.is_empty()
            && host.contains('.')
            && host
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-".contains(&byte));
        return plain_host.then_some(()).and(param("gh_jid")).map(|id| Posting {
            on: Board::Company {
                page: &address["https://".len()..][..host.len() + 1 + path.len()],
            },
            id,
            on_form: false,
        });
    }
    // `boards.` is the older host. It sends the browser on to `job-boards.`.
    let (current, region) = [("job-boards.", true), ("boards.", false)]
        .into_iter()
        .find_map(|(start, current)| Some((current, host.strip_prefix(start)?.strip_suffix("greenhouse.io")?)))?;
    if path.trim_end_matches('/') == "embed/job_app" && region.is_empty() {
        return param("token").map(|id| Posting {
            on: Board::Embed,
            id,
            on_form: true,
        });
    }
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    let (board, jobs, id) = (parts.next()?, parts.next()?, parts.next()?);
    let plain = |text: &str| {
        text.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
    };
    let is_posting = matches!(region, "" | "eu.") && plain(board) && jobs == "jobs" && number(id);
    is_posting.then(|| Posting {
        on: Board::Hosted { region, board },
        id,
        on_form: current && parts.next().is_none(),
    })
}

/// Employer-only mail cannot distinguish two roles on the same board. Keep
/// recent presses even after a timeout, since delivery can lag behind the tab.
#[derive(Clone)]
pub(crate) struct CodeRequest {
    board: String,
    employer: String,
    at: Instant,
    ambiguous: Arc<AtomicBool>,
}

impl CodeRequest {
    fn record(recent: &mut Vec<Self>, board: &str, employer: &str, at: Instant) -> Self {
        recent.retain(|r| at.saturating_duration_since(r.at) < crate::mail::APPLICATION_WINDOW);
        let request = Self {
            board: board.to_lowercase(),
            employer: employer.trim().to_lowercase(),
            at,
            ambiguous: Arc::new(AtomicBool::new(false)),
        };
        for previous in recent.iter() {
            if previous.board == request.board
                || (!request.employer.is_empty() && previous.employer == request.employer)
            {
                previous.ambiguous.store(true, Ordering::SeqCst);
                request.ambiguous.store(true, Ordering::SeqCst);
            }
        }
        recent.push(request.clone());
        request
    }

    fn unique(&self) -> bool {
        !self.ambiguous.load(Ordering::SeqCst)
    }
}

pub(crate) async fn code_request(page: &Page) -> Option<CodeRequest> {
    static RECENT: Mutex<Vec<CodeRequest>> = Mutex::new(Vec::new());
    let data = page
        .evaluate(
            r#"(() => {
        const posts=Object.values(window.__remixContext?.state?.loaderData ?? {}).filter(d=>d?.jobPost);
        return { url:location.href, employer:posts.length===1 ? posts[0].jobPost.company_name : null };
    })()"#,
        )
        .await
        .ok()?;
    let Posting {
        on: Board::Hosted { board, .. },
        on_form: true,
        ..
    } = posting(data["url"].as_str()?)?
    else {
        return None;
    };
    let employer = data["employer"].as_str().unwrap_or_default();
    Some(CodeRequest::record(
        &mut *RECENT.lock().ok()?,
        board,
        employer,
        Instant::now(),
    ))
}

/// Only the original hosted board may receive an application code. Avoid
/// keyboard focus races by checking the document and setting the field together.
pub(crate) async fn verify_application(
    page: &Page,
    before: &crate::generic::Snapshot,
    email: &str,
    since: jiff::Timestamp,
    approved: &AtomicBool,
    request: &CodeRequest,
) -> bool {
    let Some(Posting {
        on: Board::Hosted { board, .. },
        id,
        on_form: true,
    }) = posting(&before.url)
    else {
        return false;
    };
    if email.is_empty() || before.document_id.is_empty() || !board.eq_ignore_ascii_case(&request.board) {
        return false;
    }
    // Greenhouse draws one box for each character, and other forms draw one for the whole code.
    let target = format!(
        r#"(() => {{
        if (location.href !== {} || String(performance.timeOrigin) !== {}) return null;
        const shown = el => el.getClientRects().length && getComputedStyle(el).visibility === 'visible';
        const inputs=[...document.querySelectorAll('input:not([disabled]):not([readonly])')].filter(el =>
          shown(el) && ['text','tel','number'].includes(el.type) &&
          (el.autocomplete==='one-time-code' || /(?:security|verification)[ _-]*code/i.test(
          [el.id, el.name, el.placeholder, el.getAttribute('aria-label'), ...[...el.labels].map(l=>l.innerText)].join(' '))));
        if(!/(security|verification) code/i.test(document.body.innerText)) return null;
        const boxes=[...document.querySelectorAll({CODE_BOXES})].filter(shown);
        if(boxes.length) return inputs.every(el=>boxes.includes(el)) ? boxes : null;
        return inputs.length===1 ? inputs : null;
    }})()"#,
        quoted(&before.url),
        quoted(&before.document_id)
    );
    let allowed = || approved.load(Ordering::SeqCst) && request.unique();
    if !allowed()
        || page
            .evaluate(&format!("({target})?.every(el => el.value === '') === true"))
            .await
            .ok()
            != Some(Value::Bool(true))
    {
        return false;
    }
    let Ok(Ok(Some(code))) = tokio::time::timeout(
        Duration::from_secs(40),
        crate::mail::application_code(email, board, id, &before.heading, Some(&request.employer), since),
    )
    .await
    else {
        return false;
    };
    if !allowed() {
        return false;
    }
    let enter = format!(
        r#"(() => {{
        const inputs={target}, code={code};
        if(!inputs || inputs.some(el=>el.value)) return false;
        if(inputs.length>1 && inputs.length!==code.length) return false;
        inputs.forEach((input,at) => {{
            const part=inputs.length>1 ? code[at] : code;
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'value').set.call(input,part);
            input.dispatchEvent(new Event('input',{{bubbles:true}}));
            input.dispatchEvent(new Event('change',{{bubbles:true}}));
        }});
        return true;
    }})()"#,
        code = quoted(&code)
    );
    if page.evaluate(&enter).await.ok() != Some(Value::Bool(true)) {
        return false;
    }
    // Some forms verify on entry. `code_is_in` tells the ones that wait for Submit.
    let verify = Locator::script(
        "Verify code",
        format!(
            r#"(() => {{
        const input={target}?.[0];
        if(!input || !input.value) return null;
        const scope=input.closest('[role="dialog"],dialog,form');
        if(!scope) return null;
        const buttons=[...scope.querySelectorAll('button')].filter(b=>!b.disabled && b.getClientRects().length &&
            /^verify( code| email)?$/i.test(b.innerText.trim()) && b.type!=='submit');
        return buttons.length===1 ? buttons[0] : null;
    }})()"#
        ),
    );
    if page.evaluate(&format!("!!({})", verify.as_script())).await.ok() == Some(Value::Bool(true)) {
        let _ = page.click_if(&verify, allowed).await;
    }
    true
}

/// The boxes a hosted board draws for the code it sends when it holds an application back.
const CODE_BOXES: &str = "'#email-verification input[id^=\"security-input-\"]'";

/// Whether a hosted board shows its own code boxes with a character in each. The application goes
/// out with the next press of Submit.
pub(crate) async fn code_is_in(page: &Page) -> bool {
    page.evaluate(&format!(
        "(() => {{ const boxes = [...document.querySelectorAll({CODE_BOXES})]; \
         return boxes.length > 1 && boxes.every((box) => box.value.length === 1); }})()"
    ))
    .await
    .is_ok_and(|all| all == true)
}

/// True for the address Greenhouse sends the browser to when a posting is no longer listed:
/// the board's front page, marked as an error.
fn says_closed(address: &str) -> bool {
    let on_a_board = address
        .strip_prefix("https://")
        .and_then(|rest| rest.split('/').next())
        .is_some_and(|host| host.ends_with(".greenhouse.io"));
    let marked = address
        .split_once('?')
        .is_some_and(|(_, query)| query.split(['&', '#']).any(|pair| pair == "error=true"));
    on_a_board && marked
}

/// Reads the form of the posting at `address` from the page Greenhouse serves, without a browser.
pub async fn read_form(address: &str) -> Result<Form, String> {
    let page_address = form_address(address).ok_or("not a Greenhouse posting")?;
    let (status, page) = crate::description::get(&page_address).await?;
    if status == 404 {
        return Err(FillError::Closed.to_string());
    }
    let job_post = job_post_in(&page).ok_or(format!("the page holds no form (status {status})"))?;
    form(&job_post).map_err(|error| error.to_string())
}

/// The posting a served page draws itself from, as `FORM_DATA` gives it in a browser.
fn job_post_in(page: &str) -> Option<Value> {
    let (_, context) = page.split_once("window.__remixContext = ")?;
    let context: Value = serde_json::Deserializer::from_str(context).into_iter().next()?.ok()?;
    context["state"]["loaderData"]
        .as_object()?
        .values()
        .find_map(|data| data.get("jobPost").filter(|post| post.is_object()).cloned())
}

/// Reads the form out of the posting that `FORM_DATA` gives.
pub fn form(job_post: &Value) -> Result<Form, FillError> {
    #[derive(Deserialize)]
    struct JobPost {
        title: String,
        job_post_location: Option<String>,
        content: Option<String>,
        questions: Vec<Asked>,
        /// Whether the form asks for the latest job: `required`, `optional` or `hidden`.
        #[serde(default)]
        employment: Option<String>,
        #[serde(default)]
        education_config: Option<Education>,
        #[serde(default)]
        eeoc_sections: Option<Vec<Section>>,
        #[serde(default)]
        demographic_questions: Option<Survey>,
    }
    /// The company's own survey about its applicants.
    #[derive(Deserialize)]
    struct Survey {
        #[serde(default)]
        questions: Vec<Surveyed>,
    }
    #[derive(Deserialize)]
    struct Surveyed {
        id: Value,
        name: String,
        required: Option<bool>,
        answer_type: AnswerType,
        #[serde(default)]
        answer_options: Vec<Named>,
    }
    #[derive(Deserialize)]
    struct AnswerType {
        key: String,
    }
    #[derive(Deserialize)]
    struct Named {
        name: String,
    }
    /// Each part of the education section is "required", "optional" or "hidden".
    #[derive(Deserialize)]
    struct Education {
        school_name: Option<String>,
        degree: Option<String>,
        discipline: Option<String>,
        start_month: Option<String>,
        start_year: Option<String>,
        end_month: Option<String>,
        end_year: Option<String>,
    }
    #[derive(Deserialize)]
    struct Section {
        #[serde(default)]
        questions: Vec<Asked>,
    }
    #[derive(Deserialize)]
    struct Asked {
        label: String,
        #[serde(default)]
        required: bool,
        fields: Vec<Described>,
    }
    #[derive(Deserialize)]
    struct Described {
        name: String,
        #[serde(rename = "type")]
        kind: String,
        #[serde(default)]
        values: Vec<Offered>,
    }
    #[derive(Deserialize)]
    struct Offered {
        label: String,
    }

    if job_post.is_null() {
        return Err(FillError::UnexpectedForm("the page holds no posting".to_owned()));
    }
    let post = JobPost::deserialize(job_post).map_err(|error| FillError::UnexpectedForm(error.to_string()))?;
    let mut fields = Vec::new();
    let voluntary = post
        .eeoc_sections
        .unwrap_or_default()
        .into_iter()
        .flat_map(|section| section.questions);
    for asked in post.questions.into_iter().chain(voluntary) {
        // A question's other fields are other ways to give the same answer, such as pasted
        // text in place of a file. The page draws the first one.
        let Some(field) = asked.fields.into_iter().next() else {
            continue;
        };
        // The name goes into selectors, so it must be plain. A field that takes many options has `[]` at its end.
        if field.name.is_empty()
            || !field
                .name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-[]".contains(&byte))
        {
            return Err(FillError::UnexpectedForm(format!("the field name {:?}", field.name)));
        }
        let mut options: Vec<String> = field.values.iter().map(|value| value.label.trim().to_owned()).collect();
        if field.name == "race" {
            options.retain(|option| option != HISPANIC_OR_LATINO);
            fields.push(Field {
                held: false,
                path: HISPANIC.to_owned(),
                required: false,
                question: Question {
                    title: "Are you Hispanic/Latino?".to_owned(),
                    kind: Kind::Choice {
                        options: vec!["Yes".into(), "No".into(), "Decline To Self Identify".into()],
                    },
                    role: None,
                },
            });
        }
        let (kind, role) = match (field.name.as_str(), field.kind.as_str()) {
            ("first_name", "input_text") => (Kind::Text, Some(Role::FirstName)),
            ("last_name", "input_text") => (Kind::Text, Some(Role::LastName)),
            ("email", "input_text") => (Kind::Email, None),
            ("phone", "input_text") => (Kind::Phone, None),
            ("candidate_location", "input_text") => (Kind::Location, None),
            ("resume", "input_file") => (Kind::File, Some(Role::Resume)),
            (_, "input_text") => (Kind::Text, None),
            (_, "textarea") => (Kind::LongText, None),
            (_, "input_file") => (Kind::File, None),
            (_, "multi_value_single_select") if is_yes_or_no(&options) => (Kind::YesNo, None),
            (_, "multi_value_single_select") => (Kind::Choice { options }, None),
            (_, "multi_value_multi_select") => (Kind::Choices { options }, None),
            (_, other) => (Kind::Unsupported(other.to_owned()), None),
        };
        // The page words these two its own way.
        let title = match field.name.as_str() {
            "candidate_location" => "Location (City)",
            "race" => "Please identify your race",
            _ => asked.label.trim(),
        };
        let is_phone = field.name == "phone";
        fields.push(Field {
            held: false,
            path: field.name,
            required: asked.required,
            question: Question {
                title: title.to_owned(),
                kind,
                role,
            },
        });
        if is_phone {
            // The page draws the phone number's country as a list of its own.
            fields.push(Field {
                held: false,
                path: PHONE_COUNTRY.to_owned(),
                required: false,
                question: Question {
                    title: "Country".to_owned(),
                    kind: Kind::Search,
                    role: Some(Role::Country),
                },
            });
        }
    }
    for asked in post
        .demographic_questions
        .map(|survey| survey.questions)
        .unwrap_or_default()
    {
        let options = asked
            .answer_options
            .into_iter()
            .map(|option| option.name.trim().to_owned())
            .collect();
        fields.push(Field {
            held: false,
            path: asked.id.as_str().map_or_else(|| asked.id.to_string(), str::to_owned),
            required: asked.required.unwrap_or(false),
            question: Question {
                title: asked.name.trim().to_owned(),
                kind: match asked.answer_type.key.as_str() {
                    "SINGLE_SELECT" => Kind::Choice { options },
                    "MULTI_SELECT" => Kind::Choices { options },
                    other => Kind::Unsupported(other.to_owned()),
                },
                role: None,
            },
        });
    }
    if let Some(shown) = post.employment.filter(|shown| shown != "hidden") {
        let months = || Kind::Choice {
            options: MONTHS.map(str::to_owned).to_vec(),
        };
        // The end date takes no answer once the job is marked as the current one, so the mark goes first.
        for (id, title, kind, part) in [
            ("company-name", "Company name", Kind::Text, WorkPart::Company),
            ("title", "Title", Kind::Text, WorkPart::Title),
            ("start-date-month", "Start date month", months(), WorkPart::From),
            ("start-date-year", "Start date year", Kind::Text, WorkPart::From),
            ("current-role", "Current role", Kind::YesNo, WorkPart::Current),
            ("end-date-month", "End date month", months(), WorkPart::To),
            ("end-date-year", "End date year", Kind::Text, WorkPart::To),
        ] {
            fields.push(Field {
                held: false,
                path: format!("{id}-0"),
                required: shown == "required" && part != WorkPart::Current,
                question: Question {
                    title: title.to_owned(),
                    kind,
                    role: Some(Role::Work(0, part)),
                },
            });
        }
    }
    if let Some(education) = post.education_config {
        let choice = |options: &[&str]| Kind::Choice {
            options: options.iter().map(|&option| option.to_owned()).collect(),
        };
        let parts = [
            (
                education.school_name,
                "school",
                "School",
                Kind::Search,
                SchoolPart::Name,
            ),
            (
                education.degree,
                "degree",
                "Degree",
                choice(&DEGREES),
                SchoolPart::Degree,
            ),
            (
                education.discipline,
                "discipline",
                "Discipline",
                Kind::Search,
                SchoolPart::Field,
            ),
            (
                education.start_month,
                "start-month",
                "Start date month",
                choice(&MONTHS),
                SchoolPart::From,
            ),
            (
                education.start_year,
                "start-year",
                "Start date year",
                Kind::Text,
                SchoolPart::From,
            ),
            (
                education.end_month,
                "end-month",
                "End date month",
                choice(&MONTHS),
                SchoolPart::To,
            ),
            (
                education.end_year,
                "end-year",
                "End date year",
                Kind::Text,
                SchoolPart::To,
            ),
        ];
        for (shown, id, title, kind, part) in parts {
            let Some(shown) = shown.filter(|shown| shown != "hidden") else {
                continue;
            };
            fields.push(Field {
                held: false,
                path: format!("{id}--0"),
                required: shown == "required",
                question: Question {
                    title: title.to_owned(),
                    kind,
                    role: Some(Role::School(0, part)),
                },
            });
        }
    }
    let job = match post.job_post_location.as_deref().map(str::trim) {
        Some(place) if !place.is_empty() => format!("{}, {place}", post.title.trim()),
        _ => post.title.trim().to_owned(),
    };
    let description = plain_text(post.content.as_deref().unwrap_or_default());
    Ok(Form {
        job,
        description,
        fields,
    })
}

/// Greenhouse has no yes or no field. It offers the two words as a list.
fn is_yes_or_no(options: &[String]) -> bool {
    let mut words: Vec<String> = options.iter().map(|option| option.to_lowercase()).collect();
    words.sort();
    words == ["no", "yes"]
}

/// Fills every field it has an answer for and reports on each field, in the form's order.
/// The tab must be on a Greenhouse posting.
///
/// The standard answers go in first. A model then answers what they left, from the user's facts.
/// The voluntary self-identification questions are answered from the user's disclosures. With
/// none, they stay as they are.
pub async fn fill(page: &Page, answers: &Answers) -> Result<Report, FillError> {
    let mut address = address_of(page).await?;
    if posting(&address).is_some_and(|posting| !posting.on_form) {
        let form = form_address(&address).expect("the address was just read as a posting");
        page.navigate(&form).await.map_err(during("opening the form"))?;
        address = address_of(page).await?;
    }
    if says_closed(&address) {
        return Err(FillError::Closed);
    }
    if !posting(&address).is_some_and(|posting| posting.on_form) {
        return Err(FillError::NotAPosting(address));
    }
    fill_open(page, answers).await
}

/// Fills the form the tab shows, whatever its address.
pub async fn fill_open(page: &Page, answers: &Answers) -> Result<Report, FillError> {
    let described = page
        .evaluate(FORM_DATA)
        .await
        .map_err(during("reading the form's questions from the page"))?;
    let form = form(&described)?;
    page.wait_for(&Locator::script("the application form", READY_FORM), FORM_WAIT)
        .await
        .map_err(during("waiting for the form to appear"))?;

    questions::fill(page, answers, form, &Greenhouse).await
}

async fn address_of(page: &Page) -> Result<String, FillError> {
    let address = page
        .evaluate("location.href")
        .await
        .map_err(during("reading the tab's address"))?;
    Ok(address.as_str().unwrap_or_default().to_owned())
}

/// How answers go into a Greenhouse form.
struct Greenhouse;

impl Enter for Greenhouse {
    async fn enter(&self, page: &Page, field: &Field, answer: &Answer) -> Result<String, Problem> {
        enter(page, field, answer).await
    }
}

impl Describes for Greenhouse {
    /// A company can offer its own degrees.
    fn leaves_out_options(&self, path: &str) -> bool {
        path.starts_with("degree--")
    }

    /// A question of the company's own survey has a number for its name.
    fn is_voluntary(&self, path: &str) -> bool {
        VOLUNTARY.contains(&path) || !path.is_empty() && path.bytes().all(|byte| byte.is_ascii_digit())
    }
}

/// Enters one answer and returns what the field shows afterwards.
///
/// A list or a file field that already shows the answer is left alone, and a text field
/// takes the same text again. So a second fill changes nothing.
async fn enter(page: &Page, field: &Field, answer: &Answer) -> Result<String, Problem> {
    let path = &field.path;
    match (answer, &field.question.kind) {
        (Answer::Text(text), Kind::Location) => {
            let starts_with = format!("text.toLowerCase().startsWith({})", quoted(&text.to_lowercase()));
            match choose(page, path, text, &starts_with).await {
                Err(Problem::Page(error @ PageError::NoElement { .. })) => {
                    let closest = text_of(page, &option("a place", path, "true")).await?;
                    Err(if closest.is_empty() {
                        Problem::Page(error)
                    } else {
                        Problem::Shows(format!("{closest} as the closest place"))
                    })
                }
                entered => entered,
            }
        }
        (Answer::Text(text), Kind::Phone) => {
            let input = input(path);
            page.fill(&input, text).await?;
            // The field may regroup the digits as it formats the number, so only the digits must match.
            let value = format!("({})?.value ?? ''", input.as_script());
            let digits: String = text.chars().filter(char::is_ascii_digit).collect();
            let same_number = format!("({value}).replace(/\\D/g, '') === {}", quoted(&digits));
            let entered = settles(page, &same_number).await?;
            let shown = page.evaluate(&value).await?.as_str().unwrap_or_default().to_owned();
            if entered { Ok(shown) } else { Err(Problem::Shows(shown)) }
        }
        (Answer::Text(text), Kind::Search) if field.question.role == Some(Role::Country) => {
            choose_phone_country(page, path, text).await
        }
        (Answer::Text(text), Kind::Search) => {
            let lowered = format!("text.toLowerCase() === {}", quoted(&text.to_lowercase()));
            choose(page, path, text, &lowered).await
        }
        (Answer::Text(text), _) => {
            // A year field takes the year alone, though the user may have written a month with it.
            let text = match field.question.role {
                Some(
                    Role::School(_, SchoolPart::From | SchoolPart::To) | Role::Work(_, WorkPart::From | WorkPart::To),
                ) => text.get(..4).unwrap_or(text),
                _ => text,
            };
            let input = input(path);
            page.fill(&input, text).await?;
            expect_value(page, &input, text).await
        }
        (Answer::YesNo(true), _) if matches!(field.question.role, Some(Role::Work(..))) => {
            tick(page, path, &field.question.title).await?;
            Ok("Yes".into())
        }
        (Answer::YesNo(false), _) if matches!(field.question.role, Some(Role::Work(..))) => Err(Problem::NotNeeded),
        (Answer::YesNo(yes), _) => {
            let word = if *yes { "yes" } else { "no" };
            choose(page, path, word, &format!("text.toLowerCase() === {}", quoted(word))).await
        }
        (Answer::Choice(_), _)
            if path == "race" && page.evaluate(&format!("!({})", input(path).as_script())).await? == true =>
        {
            Err(Problem::NotNeeded)
        }
        (Answer::Choice(wanted), _) => choose(page, path, wanted, &format!("text === {}", quoted(wanted))).await,
        (Answer::Choices(options), _) => {
            // The page draws these as check boxes or as one list, as the company set it.
            let boxes = Locator::css(&format!("fieldset[id=\"{path}\"]"));
            let as_boxes = page.evaluate(&format!("!!({})", boxes.as_script())).await? == true;
            for wanted in options {
                if as_boxes {
                    tick(page, path, wanted).await?;
                } else {
                    choose(page, path, wanted, &format!("text === {}", quoted(wanted))).await?;
                }
            }
            Ok(options.join(", "))
        }
        (Answer::File(file), _) => {
            let name = file
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            // Greenhouse shows the file's name once it has taken the file, and takes the file input away.
            let attached = Locator::css(&format!(
                "[aria-labelledby=\"upload-label-{path}\"] .file-upload__filename p"
            ));
            let before = text_of(page, &attached).await?;
            if before == name {
                return Ok(name);
            }
            if !before.is_empty() {
                return Err(Problem::Shows(before));
            }
            let input = Locator::css(&format!("input[type=\"file\"][id=\"{path}\"]"));
            page.upload(&input, &[file]).await?;
            let shown = Locator::script(
                format!("the uploaded file {name}"),
                format!(
                    "(() => {{ const shown = {}; return shown?.textContent.trim() === {} ? shown : null; }})()",
                    attached.as_script(),
                    quoted(&name)
                ),
            );
            page.wait_for(&shown, UPLOAD_WAIT).await?;
            Ok(name)
        }
        (Answer::Date(_), _) => Err(Problem::Mismatch("Greenhouse forms have no date fields")),
    }
}

/// Chooses the option of a list that passes `wanted`, unless the list shows it already.
/// Returns what the list shows for it. `wanted` is a JavaScript test on `text`, an option's text.
///
/// A list that asks a service for its options, as the location does, shows the choice a moment after the click.
async fn choose(page: &Page, path: &str, typed: &str, wanted: &str) -> Result<String, Problem> {
    let chosen = chosen(path, wanted);
    let shown = format!("({chosen})?.textContent.trim() ?? ''");
    if page.evaluate(&format!("!!({chosen})")).await? != true {
        pick(page, path, typed, wanted).await?;
        if !settles(page, &format!("!!({chosen})")).await? {
            return Err(Problem::Shows(shown_choices(page, path).await?));
        }
    }
    Ok(page.evaluate(&shown).await?.as_str().unwrap_or_default().to_owned())
}

/// Chooses the country in front of the phone number. Its list says "United States +1" where the
/// user may have "United States of America", and shows a choice as a flag and "+1". Canada has the
/// same "+1", so the flag must match too.
async fn choose_phone_country(page: &Page, path: &str, country: &str) -> Result<String, Problem> {
    let names = crate::answers::spellings(country);
    let typed = names.iter().find(|name| *name == "United States").unwrap_or(&names[0]);
    let lowered: Vec<String> = names.iter().map(|name| name.to_lowercase()).collect();
    let named = format!(
        r"{}.includes(text.toLowerCase().replace(/\s*\(?\+[\d\s-]+\)?$/, ''))",
        serde_json::to_string(&lowered).expect("names are plain text")
    );
    page.fill(&input(path), typed).await?;
    page.press(Key::ArrowDown).await?;
    let offered = option(format!("the option {typed:?}"), path, &named);
    page.wait_for(&offered, OPTIONS_WAIT).await?;
    let picked = page
        .evaluate(&format!(
            r#"(() => {{
                const option = {};
                return [option?.textContent.trim() ?? "", option?.querySelector(".iti__flag")?.className ?? ""];
            }})()"#,
            offered.as_script()
        ))
        .await?;
    page.click(&offered).await?;
    let (text, flag) = (&picked[0], &picked[1]);
    let chosen = chosen(
        path,
        &format!(
            r#"text === {text} || (!!{flag} && element.querySelector(".iti__flag")?.className === {flag}
                && {text}.endsWith(text))"#
        ),
    );
    if settles(page, &format!("!!({chosen})")).await? {
        Ok(text.as_str().unwrap_or_default().to_owned())
    } else {
        Err(Problem::Shows(shown_choices(page, path).await?))
    }
}

/// Searches a list for `typed` and clicks the option that passes `wanted`.
async fn pick(page: &Page, path: &str, typed: &str, wanted: &str) -> Result<(), Problem> {
    // The list opens before the text goes in. A list that was opened before, to read its options,
    // does not search for text typed while it is closed. Typed text does not open it. A key does.
    page.fill(&input(path), "").await?;
    page.press(Key::ArrowDown).await?;
    page.fill(&input(path), typed).await?;
    let offered = option(format!("the option {typed:?}"), path, wanted);
    page.wait_for(&offered, OPTIONS_WAIT).await?;
    page.click(&offered).await?;
    Ok(())
}

/// Ticks the check box with this label, unless it is ticked already.
async fn tick(page: &Page, path: &str, wanted: &str) -> Result<(), Problem> {
    let label = Locator::script(
        format!("the option {wanted:?}"),
        format!(
            "[...document.querySelectorAll('[id=\"{path}\"] label')]\
             .find((label) => label.textContent.trim() === {}) ?? null",
            quoted(wanted)
        ),
    );
    let ticked = format!("(({})?.control?.checked) === true", label.as_script());
    if page.evaluate(&ticked).await? != true {
        page.click(&label).await?;
    }
    if settles(page, &ticked).await? {
        Ok(())
    } else {
        Err(Problem::Mismatch("the option did not stay ticked"))
    }
}

/// The input a field's answer is typed into. Its id is the field's name, except for the location.
fn input(path: &str) -> Locator {
    let id = if path == "candidate_location" {
        "candidate-location"
    } else {
        path
    };
    Locator::css(&format!("[id=\"{id}\"]"))
}

/// The box around a list field: its input, the options it has chosen, and its open list.
fn list(path: &str) -> String {
    format!("({})?.closest('.select__container')", input(path).as_script())
}

/// The first option in a field's open list that passes `wanted`. `name` is what errors call it.
fn option(name: impl Into<String>, path: &str, wanted: &str) -> Locator {
    Locator::script(name, among(&list(path), ".select__option", wanted))
}

const SELECTED: &str = ".select__single-value, .select__multi-value__label, .select__multi-value, [class*='-singleValue'], [class*='-multiValue']";

/// The option a list field shows as chosen, if it passes `wanted`. A list that takes many shows each one.
fn chosen(path: &str, wanted: &str) -> String {
    among(&list(path), SELECTED, wanted)
}

/// The first element under `root` that matches `selector` and whose text passes `wanted`.
fn among(root: &str, selector: &str, wanted: &str) -> String {
    format!(
        "[...({root})?.querySelectorAll({}) ?? []]\
         .find((element) => {{ const text = element.textContent.trim(); return {wanted}; }}) ?? null",
        quoted(selector)
    )
}

/// Everything a list field shows as chosen.
async fn shown_choices(page: &Page, path: &str) -> Result<String, Problem> {
    let shown = page
        .evaluate(&format!(
            "[...({})?.querySelectorAll({}) ?? []]\
             .map((element) => element.textContent.trim()).join(', ')",
            list(path),
            quoted(SELECTED)
        ))
        .await?;
    Ok(shown.as_str().unwrap_or_default().to_owned())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn overlapping_roles_invalidate_both_requests_until_the_window_expires() {
        let now = Instant::now();
        let mut recent = Vec::new();
        let first = CodeRequest::record(&mut recent, "cssmerge", "ATOMS Careers page", now);
        let other = CodeRequest::record(&mut recent, "bandwidth", "Bandwidth", now);
        assert!(first.unique() && other.unique());
        let second = CodeRequest::record(&mut recent, "another", "atoms careers page", now);
        assert!(!first.unique() && !second.unique() && other.unique());
        let third = CodeRequest::record(&mut recent, "cssmerge", "", now);
        assert!(!third.unique());
        let later = CodeRequest::record(
            &mut recent,
            "cssmerge",
            "ATOMS Careers page",
            now + crate::mail::APPLICATION_WINDOW,
        );
        assert!(later.unique());
    }

    #[test]
    fn a_posting_address_is_recognized_on_every_hosted_board() {
        let posting = "https://job-boards.greenhouse.io/example-co/jobs/4012345006";
        assert_eq!(
            super::posting(posting),
            Some(Posting {
                on: Board::Hosted {
                    region: "",
                    board: "example-co"
                },
                id: "4012345006",
                on_form: true
            })
        );
        assert_eq!(posting_address(posting).as_deref(), Some(posting));
        assert_eq!(form_address(posting).as_deref(), Some(posting));
        assert_eq!(
            posting_address(&format!("{posting}?gh_jid=4012345006&utm_source=x#app")).as_deref(),
            Some(posting)
        );
        // The older host sends the browser on, so the form is one step away.
        let older = "https://boards.greenhouse.io/example-co/jobs/4012345006?gh_jid=4012345006";
        assert!(!super::posting(older).unwrap().on_form);
        assert_eq!(form_address(older).as_deref(), Some(posting));
        assert_eq!(
            posting_address("https://boards.eu.greenhouse.io/example_co/jobs/4012345101").as_deref(),
            Some("https://job-boards.eu.greenhouse.io/example_co/jobs/4012345101")
        );
        // The page after a submission belongs to the posting, and it is not the form.
        let submitted = format!("{posting}/confirmation");
        assert!(!super::posting(&submitted).unwrap().on_form);
        assert_eq!(posting_address(&submitted).as_deref(), Some(posting));
    }

    #[test]
    fn a_posting_on_a_company_career_page_opens_in_the_embedded_form() {
        let page = "https://example.com/jobs/search?utm_source=mail&gh_jid=4012345006#top";
        let embed = "https://boards.greenhouse.io/embed/job_app?token=4012345006";
        assert_eq!(
            posting_address(page).as_deref(),
            Some("https://example.com/jobs/search?gh_jid=4012345006")
        );
        assert_eq!(form_address(page).as_deref(), Some(embed));
        assert!(!super::posting(page).unwrap().on_form);
        // The older host sends the browser on to the board that holds the posting.
        let landed = "https://job-boards.greenhouse.io/embed/job_app?for=example-co&token=4012345006";
        assert!(super::posting(landed).unwrap().on_form);
        assert_eq!(posting_address(landed).as_deref(), Some(embed));
        assert_eq!(form_address(embed).as_deref(), Some(embed));
    }

    #[test]
    fn an_address_that_is_no_posting_is_not_recognized() {
        for address in [
            "https://job-boards.greenhouse.io/example-co",
            "https://job-boards.greenhouse.io/example-co?error=true",
            "https://job-boards.greenhouse.io/example-co/jobs",
            "https://job-boards.greenhouse.io/example-co/jobs/latest",
            "https://job-boards.greenhouse.io/embed/job_app?for=example-co",
            "https://job-boards.eu.greenhouse.io/embed/job_app?token=4012345006",
            "https://job-boards.xx.greenhouse.io/example-co/jobs/4012345006",
            "https://app.greenhouse.io/example-co/jobs/4012345006",
            "https://job-boards.greenhouse.io.example.com/example-co/jobs/4012345006",
            "https://example.com/careers?gh_jid=latest",
            "https://example.com/careers?other_gh_jid=4012345006",
            "https://job-boards.greenhouse.io/example-co?gh_jid=4012345006",
            "http://job-boards.greenhouse.io/example-co/jobs/4012345006",
        ] {
            assert!(!is_posting(address), "{address}");
        }
    }

    #[test]
    fn a_posting_greenhouse_no_longer_lists_is_told_by_where_the_browser_lands() {
        assert!(says_closed("https://job-boards.greenhouse.io/example-co?error=true"));
        assert!(says_closed(
            "https://job-boards.eu.greenhouse.io/example-co?gh_jid=1&error=true"
        ));
        assert!(!says_closed("https://job-boards.greenhouse.io/example-co"));
        assert!(!says_closed("https://example.com/careers?error=true"));
    }

    fn asked(name: &str, label: &str, kind: &str, required: bool) -> Value {
        json!({ "label": label, "required": required, "description": null, "fields": [{ "name": name, "type": kind }] })
    }

    fn offering(mut question: Value, labels: &[&str]) -> Value {
        let values: Vec<Value> = labels
            .iter()
            .enumerate()
            .map(|(value, label)| json!({ "value": value, "label": label }))
            .collect();
        question["fields"][0]["values"] = json!(values);
        question
    }

    fn job_post(questions: Vec<Value>) -> Value {
        json!({
            "title": " Backend Engineer ",
            "job_post_location": "Springfield, IL",
            "content": "<p>Build <b>fast</b> things &amp; ship.</p><ul><li>Rust</li><li>SQL</li></ul>",
            "questions": questions,
        })
    }

    #[test]
    fn the_posting_in_the_page_becomes_fields() {
        let mut resume = asked("resume", "Resume/CV", "input_file", true);
        resume["fields"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "name": "resume_text", "type": "textarea" }));
        let Form {
            job,
            description,
            fields,
        } = form(&job_post(vec![
            asked("first_name", "First Name", "input_text", true),
            asked("last_name", "Last Name", "input_text", true),
            asked("preferred_name", "Preferred First Name", "input_text", false),
            asked("email", "Email", "input_text", true),
            asked("phone", "Phone", "input_text", false),
            asked("candidate_location", "Candidate Location", "input_text", true),
            resume,
            asked("cover_letter", "Cover Letter", "input_file", false),
            asked("question_101", "LinkedIn Profile", "input_text", false),
            asked("question_102", " Why us?\n", "textarea", true),
            offering(
                asked(
                    "question_103",
                    "Will you need sponsorship?",
                    "multi_value_single_select",
                    true,
                ),
                &["Yes", "No"],
            ),
            offering(
                asked(
                    "question_104",
                    "How did you hear about us?",
                    "multi_value_single_select",
                    false,
                ),
                &["Friend ", "Other"],
            ),
            offering(
                asked(
                    "question_105[]",
                    "Which offices suit you?",
                    "multi_value_multi_select",
                    false,
                ),
                &["Springfield", "Remote"],
            ),
            asked("question_106", "Sign here", "signature", false),
            json!({ "label": "Nothing to draw", "required": false, "fields": [] }),
        ]))
        .unwrap();

        assert_eq!(job, "Backend Engineer, Springfield, IL");
        assert_eq!(description, "Build fast things & ship.\nRust\nSQL");
        let field = |path: &str, required, title: &str, kind, role| Field {
            held: false,
            path: path.into(),
            required,
            question: Question {
                title: title.into(),
                kind,
                role,
            },
        };
        let options = |labels: &[&str]| labels.iter().map(|&label| label.to_owned()).collect();
        assert_eq!(
            fields,
            vec![
                field("first_name", true, "First Name", Kind::Text, Some(Role::FirstName)),
                field("last_name", true, "Last Name", Kind::Text, Some(Role::LastName)),
                field("preferred_name", false, "Preferred First Name", Kind::Text, None),
                field("email", true, "Email", Kind::Email, None),
                field("phone", false, "Phone", Kind::Phone, None),
                field("country", false, "Country", Kind::Search, Some(Role::Country)),
                field("candidate_location", true, "Location (City)", Kind::Location, None),
                field("resume", true, "Resume/CV", Kind::File, Some(Role::Resume)),
                field("cover_letter", false, "Cover Letter", Kind::File, None),
                field("question_101", false, "LinkedIn Profile", Kind::Text, None),
                field("question_102", true, "Why us?", Kind::LongText, None),
                field("question_103", true, "Will you need sponsorship?", Kind::YesNo, None),
                field(
                    "question_104",
                    false,
                    "How did you hear about us?",
                    Kind::Choice {
                        options: options(&["Friend", "Other"])
                    },
                    None
                ),
                field(
                    "question_105[]",
                    false,
                    "Which offices suit you?",
                    Kind::Choices {
                        options: options(&["Springfield", "Remote"])
                    },
                    None
                ),
                field(
                    "question_106",
                    false,
                    "Sign here",
                    Kind::Unsupported("signature".into()),
                    None
                ),
            ]
        );
    }

    #[test]
    fn the_latest_job_is_asked_with_its_current_mark_before_its_end() {
        let mut post = job_post(vec![]);
        post["employment"] = json!("hidden");
        assert!(form(&post).unwrap().fields.is_empty());
        post["employment"] = json!("required");
        let fields = form(&post).unwrap().fields;
        let seen: Vec<(&str, bool)> = fields
            .iter()
            .map(|field| (field.path.as_str(), field.required))
            .collect();
        assert_eq!(
            seen,
            [
                ("company-name-0", true),
                ("title-0", true),
                ("start-date-month-0", true),
                ("start-date-year-0", true),
                ("current-role-0", false),
                ("end-date-month-0", true),
                ("end-date-year-0", true),
            ]
        );
    }

    #[test]
    fn the_education_and_voluntary_sections_become_fields_after_the_questions() {
        let mut post = job_post(vec![asked("email", "Email", "input_text", true)]);
        post["education_config"] = json!({
            "id": 7, "school_name": "required", "degree": "optional", "discipline": "hidden",
            "start_month": "hidden", "start_year": "hidden", "end_month": "hidden", "end_year": "optional",
        });
        post["eeoc_sections"] = json!([
            { "questions": [
                offering(asked("gender", "Gender", "multi_value_single_select", false), &["Male", "Female"]),
                offering(asked("race", "Race", "multi_value_single_select", false), &["Asian", "Hispanic or Latino", "White"]),
            ]},
            { "questions": [offering(asked("veteran_status", "Veteran Status", "multi_value_single_select", false), &["I am not a protected veteran"])] },
        ]);
        let fields = form(&post).unwrap().fields;
        let seen: Vec<(&str, bool, &Kind, Option<Role>)> = fields
            .iter()
            .map(|field| {
                (
                    field.path.as_str(),
                    field.required,
                    &field.question.kind,
                    field.question.role,
                )
            })
            .collect();
        let choice = |options: &[&str]| Kind::Choice {
            options: options.iter().map(|&option| option.to_owned()).collect(),
        };
        assert_eq!(
            seen,
            [
                ("email", true, &Kind::Email, None),
                ("gender", false, &choice(&["Male", "Female"]), None),
                (
                    "hispanic_ethnicity",
                    false,
                    &choice(&["Yes", "No", "Decline To Self Identify"]),
                    None
                ),
                ("race", false, &choice(&["Asian", "White"]), None),
                (
                    "veteran_status",
                    false,
                    &choice(&["I am not a protected veteran"]),
                    None
                ),
                (
                    "school--0",
                    true,
                    &Kind::Search,
                    Some(Role::School(0, SchoolPart::Name))
                ),
                (
                    "degree--0",
                    false,
                    &choice(&DEGREES),
                    Some(Role::School(0, SchoolPart::Degree))
                ),
                ("end-year--0", false, &Kind::Text, Some(Role::School(0, SchoolPart::To))),
            ]
        );
    }

    #[test]
    fn a_list_of_yes_and_no_is_a_yes_or_no_question_however_it_is_spelled() {
        let kind_of = |labels: &[&str]| {
            let question = offering(asked("question_1", "Agree?", "multi_value_single_select", true), labels);
            form(&job_post(vec![question])).unwrap().fields.remove(0).question.kind
        };
        assert_eq!(kind_of(&["No", "Yes"]), Kind::YesNo);
        assert_eq!(kind_of(&["YES", "no "]), Kind::YesNo);
        assert!(matches!(kind_of(&["Yes", "No", "N/A"]), Kind::Choice { .. }));
        assert!(matches!(kind_of(&["Yes"]), Kind::Choice { .. }));
    }

    #[test]
    fn a_posting_without_a_place_is_named_by_its_title() {
        let mut post = job_post(vec![]);
        post["job_post_location"] = json!(null);
        post["content"] = json!(null);
        let form = form(&post).unwrap();
        assert_eq!((form.job.as_str(), form.description.as_str()), ("Backend Engineer", ""));
    }

    #[test]
    fn a_page_without_a_readable_posting_is_refused() {
        assert!(matches!(form(&Value::Null), Err(FillError::UnexpectedForm(_))));
        assert!(matches!(
            form(&json!({ "title": "Backend Engineer" })),
            Err(FillError::UnexpectedForm(_))
        ));
        let hostile = job_post(vec![asked("a\"] , body [x=\"", "Name", "input_text", true)]);
        assert!(matches!(form(&hostile), Err(FillError::UnexpectedForm(_))));
    }

    #[test]
    fn the_company_survey_becomes_fields() {
        let mut post = job_post(Vec::new());
        post["demographic_questions"] = json!({ "questions": [
            { "id": 4024620002_i64, "name": "I identify my gender as:", "required": true,
              "answer_type": { "key": "SINGLE_SELECT" }, "answer_options": [{ "id": 1, "name": "Man" }, { "id": 2, "name": "Woman" }] },
            { "id": 4024621002_i64, "name": "I identify as:", "answer_type": { "key": "MULTI_SELECT" }, "answer_options": [] },
        ] });
        let fields = form(&post).unwrap().fields;
        let survey: Vec<_> = fields
            .iter()
            .filter(|field| Greenhouse.is_voluntary(&field.path))
            .collect();
        assert_eq!(survey.len(), 2);
        assert_eq!((survey[0].path.as_str(), survey[0].required), ("4024620002", true));
        assert_eq!(
            survey[0].question.kind,
            Kind::Choice {
                options: vec!["Man".into(), "Woman".into()]
            }
        );
    }
}
