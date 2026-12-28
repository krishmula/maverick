//! Fills an application form on `jobs.ashbyhq.com` and stops. It never submits.
//!
//! Ashby's own API lists a posting's fields, so the plan comes from that list and
//! not from guesses about the page.

use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::answers::{Answer, Answers, Kind, Question, Role, SchoolPart};
use crate::apply::{
    self, Enter, Field, FieldResult, FillError, Form, Outcome, Problem, Report, Source, during, expect_value,
    plain_text, quoted, settles, text_of,
};
use crate::page::{Key, Locator, Page};
use crate::questions::{self, Describes};

const HOST: &str = "https://jobs.ashbyhq.com/";
const FORM_WAIT: Duration = Duration::from_secs(20);
const OPTIONS_WAIT: Duration = Duration::from_secs(8);
const LOCATION_WAIT: Duration = Duration::from_secs(4);
const UPLOAD_WAIT: Duration = Duration::from_secs(30);

const FORM_QUERY: &str = "query ApiJobPosting($organizationHostedJobsPageName: String!, $jobPostingId: String!) { \
    jobPosting(organizationHostedJobsPageName: $organizationHostedJobsPageName, jobPostingId: $jobPostingId) { \
    title locationName descriptionHtml \
    applicationForm { sections { fieldEntries { ... on FormFieldEntry { field isRequired } } } } \
    surveyForms { sections { fieldEntries { ... on FormFieldEntry { field isRequired } } } } } }";

/// How long the fill waits before each further try when Ashby limits requests.
const RATE_LIMIT_WAITS: [Duration; 5] = [
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(20),
    Duration::from_secs(30),
    Duration::from_secs(30),
];

/// True for Ashby's reply to a network that asked for too many forms: `{"error": "Rate limit exceeded"}`.
fn rate_limited(reply: &Value) -> bool {
    reply
        .get("error")
        .and_then(Value::as_str)
        .is_some_and(|error| error.to_lowercase().contains("rate limit"))
}

/// The element Ashby shows in place of the form once an application went through.
pub const SUBMITTED: &str = ".ashby-application-form-success-container";

/// The posting's address without anything a tracker or a campaign added to it.
pub fn posting_address(address: &str) -> Option<String> {
    posting_path(address).map(|(posting, _)| format!("{HOST}{posting}"))
}

/// True for an address this module can fill.
pub fn is_posting(address: &str) -> bool {
    posting_path(address).is_some()
}

/// The address of a posting's application form.
pub fn form_address(address: &str) -> Option<String> {
    posting_path(address).map(|(posting, _)| format!("{HOST}{posting}/application"))
}

/// The `organization/posting` part of a posting's address, and whether the address is the form itself.
fn posting_path(address: &str) -> Option<(&str, bool)> {
    let path = address.strip_prefix(HOST)?;
    let path = path.split(['?', '#']).next()?;
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    let (organization, posting) = (parts.next()?, parts.next()?);
    let is_id = posting.len() == 36 && posting.bytes().all(|byte| byte.is_ascii_hexdigit() || byte == b'-');
    is_id.then(|| {
        let end = organization.len() + 1 + posting.len();
        (&path[..end], parts.next() == Some("application"))
    })
}

/// Asks Ashby for the form of the posting at `address`, without a browser.
pub async fn read_form(address: &str) -> Result<Form, String> {
    let (path, _) = posting_path(address).ok_or("not an Ashby posting")?;
    let (organization, posting) = path.split_once('/').ok_or("not an Ashby posting")?;
    let body = json!({
        "operationName": "ApiJobPosting",
        "query": FORM_QUERY,
        "variables": { "organizationHostedJobsPageName": organization, "jobPostingId": posting },
    });
    let api = format!("{HOST}api/non-user-graphql?op=ApiJobPosting");
    let reply = crate::http::post("Ashby", &api, &[], &body).await?;
    form(&reply).map_err(|error| error.to_string())
}

/// Reads the form out of Ashby's reply to `FORM_QUERY`.
pub fn form(reply: &Value) -> Result<Form, FillError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Reply {
        data: Data,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Data {
        job_posting: Option<Posting>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Posting {
        title: String,
        location_name: Option<String>,
        description_html: Option<String>,
        application_form: Sections,
        /// The surveys Ashby draws below the form, such as gender, race and veteran status.
        survey_forms: Option<Vec<Sections>>,
    }
    #[derive(Deserialize)]
    struct Sections {
        sections: Vec<Section>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Section {
        field_entries: Vec<Entry>,
    }
    if rate_limited(reply) {
        return Err(FillError::Busy(
            "Ashby is limiting how many forms this network may open. Wait a few minutes, then try again.".into(),
        ));
    }
    if let Some(error) = reply.get("error").and_then(Value::as_str) {
        return Err(FillError::UnexpectedForm(format!("Ashby answered {error:?}")));
    }
    /// An entry that is not a field comes back empty.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Entry {
        field: Option<Described>,
        is_required: Option<bool>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Described {
        path: String,
        title: String,
        #[serde(rename = "type")]
        kind: String,
        #[serde(default)]
        selectable_values: Vec<Selectable>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Selectable {
        label: String,
        #[serde(default)]
        is_archived: bool,
    }

    let reply = Reply::deserialize(reply).map_err(|error| FillError::UnexpectedForm(error.to_string()))?;
    let posting = reply.data.job_posting.ok_or(FillError::Closed)?;
    let mut fields = Vec::new();
    for entry in std::iter::once(posting.application_form)
        .chain(posting.survey_forms.unwrap_or_default())
        .flat_map(|form| form.sections)
        .flat_map(|section| section.field_entries)
    {
        let Some(field) = entry.field else { continue };
        // The path goes into quoted CSS selectors and scripts, so nothing in it may end the quote.
        // A company names some of its own fields, such as "Portfolio Password".
        if field.path.is_empty() || field.path.contains(|c: char| c.is_control() || "\"'`\\".contains(c)) {
            return Err(FillError::UnexpectedForm(format!("the field path {:?}", field.path)));
        }
        let options = || {
            field
                .selectable_values
                .iter()
                .filter(|value| !value.is_archived)
                .map(|value| value.label.clone())
                .collect()
        };
        if field.kind == "EducationHistory" && field.path == "_systemfield_education_history" {
            for (suffix, title, kind, part) in [
                ("school", "School", Kind::Search, SchoolPart::Name),
                ("degree", "Degree", Kind::Text, SchoolPart::Degree),
                ("major", "Field of Study", Kind::Text, SchoolPart::Field),
                ("startDate", "Start Date", Kind::Text, SchoolPart::From),
                ("endDate", "End Date", Kind::Text, SchoolPart::To),
            ] {
                fields.push(Field {
                    path: format!("{}-{suffix}", field.path),
                    required: entry.is_required.unwrap_or(false),
                    held: false,
                    question: Question {
                        title: title.into(),
                        kind,
                        role: Some(Role::School(0, part)),
                    },
                });
            }
            continue;
        }
        let kind = match field.kind.as_str() {
            "String" | "Url" => Kind::Text,
            "LongText" => Kind::LongText,
            "Email" => Kind::Email,
            "Phone" => Kind::Phone,
            "Boolean" => Kind::YesNo,
            "Date" => Kind::Date,
            "Location" => Kind::Location,
            "File" => Kind::File,
            "ValueSelect" => Kind::Choice { options: options() },
            "MultiValueSelect" => Kind::Choices { options: options() },
            other => Kind::Unsupported(other.to_owned()),
        };
        let role = match field.path.as_str() {
            "_systemfield_name" => Some(Role::Name),
            "_systemfield_resume" => Some(Role::Resume),
            _ => None,
        };
        fields.push(Field {
            held: false,
            required: entry.is_required.unwrap_or(false),
            question: Question {
                title: field.title.trim().to_owned(),
                kind,
                role,
            },
            path: field.path,
        });
    }
    let job = match posting.location_name {
        Some(place) => format!("{}, {place}", posting.title.trim()),
        None => posting.title.trim().to_owned(),
    };
    let description = plain_text(posting.description_html.as_deref().unwrap_or_default());
    Ok(Form {
        job,
        description,
        fields,
    })
}

/// Fills every field it has an answer for and reports on each field, in the form's order.
/// The tab must be on an Ashby posting or its form.
///
/// The standard answers go in first. A model then answers what they left, from the user's facts.
pub async fn fill(page: &Page, answers: &Answers) -> Result<Report, FillError> {
    let address = page
        .evaluate("location.href")
        .await
        .map_err(during("reading the tab's address"))?;
    let address = address.as_str().unwrap_or_default();
    let (posting, on_form) = posting_path(address).ok_or_else(|| FillError::NotAPosting(address.to_owned()))?;
    if !on_form {
        page.navigate(&format!("{HOST}{posting}/application"))
            .await
            .map_err(during("opening the form"))?;
    }
    // Ashby limits how often one network may ask for forms. The limit lifts within a minute or two.
    let mut waits = RATE_LIMIT_WAITS.iter();
    let described = loop {
        let described = page
            .evaluate(&form_request())
            .await
            .map_err(during("asking Ashby for the form's fields"))?;
        match waits.next() {
            Some(wait) if rate_limited(&described) => tokio::time::sleep(*wait).await,
            _ => break described,
        }
    };
    fill_application(page, answers, form(&described)?).await
}

/// Fill an open Ashby application from its API description, including required
/// questions that only appear after the initial answers are entered.
pub async fn fill_application(page: &Page, answers: &Answers, form: Form) -> Result<Report, FillError> {
    if let Some(first) = form.fields.first() {
        page.wait_for(&heading(&first.path), FORM_WAIT)
            .await
            .map_err(during("waiting for the form to appear"))?;
    }

    let system = Ashby {
        country: answers
            .address
            .as_ref()
            .map(|address| crate::answers::spellings(&address.country))
            .unwrap_or_default(),
    };
    let mut report = questions::fill(page, answers, form, &system).await?;
    agree_to_data_consent(page, &mut report).await?;
    if report.held_for_the_user().is_none()
        && let Some(reason) = remaining_questions(page).await?
    {
        report.end = apply::End::Stopped(reason);
    }
    Ok(report)
}

/// The field Ashby adds for its own consent question. The API description leaves it out.
const DATA_CONSENT: &str = "_systemfield_data_consent_ack";

/// Agrees to Ashby's consent question, which asks whether the company may contact the applicant
/// about its other jobs.
async fn agree_to_data_consent(page: &Page, report: &mut Report) -> Result<(), FillError> {
    let asked = page
        .evaluate(&format!(
            r#"(() => {{
        const field = document.querySelector('[data-field-path="{DATA_CONSENT}"]');
        if (!field?.getClientRects().length || field.querySelector("input:checked")) return [];
        return [...field.querySelectorAll("p")].map((p) => p.innerText.replace(/\s+/g, " ").trim()).filter(Boolean);
    }})()"#
        ))
        .await
        .map_err(during("reading Ashby's consent question"))?;
    let asked: Vec<String> = serde_json::from_value(asked)
        .map_err(|error| FillError::UnexpectedForm(format!("the consent question could not be read: {error}")))?;
    if asked.is_empty() {
        return Ok(());
    }
    let agree = "I agree";
    let result = match check(page, DATA_CONSENT, agree).await {
        Ok(()) => FieldResult::Filled {
            shown: agree.into(),
            by: Source::StandardAnswer,
        },
        Err(problem) => FieldResult::Failed(problem.to_string()),
    };
    report.outcomes.push(Outcome {
        path: DATA_CONSENT.into(),
        title: asked[0].clone(),
        question: None,
        required: true,
        result,
    });
    Ok(())
}

// Ashby's initial API description omits conditional questions and separate consent groups.
// Read the current form without copying field values or choosing consent for the applicant.
pub(crate) async fn remaining_questions(page: &Page) -> Result<Option<String>, FillError> {
    let pending = page.evaluate(r#"(() => {
        const visible = el => el.getClientRects().length && getComputedStyle(el).visibility !== "hidden";
        const questions = new Set();
        for (const el of document.querySelectorAll('[data-field-path] textarea, [data-field-path] input, [data-field-path] select')) {
            if (!visible(el) || !el.willValidate || !el.validity.valueMissing || el.type === 'file') continue;
            const group = el.closest('[data-field-path]');
            questions.add(group.querySelector('label,legend')?.innerText?.trim() || "Required question");
        }
        for (const group of document.querySelectorAll('fieldset')) {
            if (!visible(group) || !/\bconsent\b/i.test(group.innerText)) continue;
            const radios = [...group.querySelectorAll('input[type=radio]:enabled')];
            if (radios.length && !radios.some(r => r.checked)) questions.add("Data consent");
        }
        return [...questions].map(q => q.slice(0, 160)).join(" • ");
    })()"#).await?;
    let labels = pending
        .as_str()
        .ok_or_else(|| FillError::UnexpectedForm("Could not check Ashby questions".into()))?;
    Ok((!labels.is_empty()).then(|| format!("Ashby needs your answer to {labels}")))
}

/// What Ashby says for a moment when Submit is pressed while it still saves an answer. It drops
/// that press and sends nothing.
pub(crate) const SAVING: &str = "/We['\u{2019}]re updating your forms/";

/// Notes what became of a press of Submit. `__maverickSaving` says that Ashby dropped it with the
/// message above, which can come and go between two looks at the page. `__maverickLanded` says
/// that the click reached the button at all: a form that moves under the mouse gets none.
pub(crate) const WATCH_PRESS: &str = r#"(() => {
    window.__maverickSaving = false;
    window.__maverickLanded = false;
    window.__maverickPressedAt = performance.now();
    if (window.__maverickWatching) return;
    window.__maverickWatching = true;
    window.addEventListener("click", (event) => {
        if (/^submit( application)?$/i.test(event.target.closest?.("button")?.innerText.trim() ?? "")) {
            window.__maverickLanded = true;
        }
    }, true);
    new MutationObserver((changes) => {
        for (const node of changes.flatMap((change) => [...change.addedNodes])) {
            if (/We['\u2019]re updating your forms/.test(node.textContent ?? "")) window.__maverickSaving = true;
        }
    }).observe(document.body, { childList: true, subtree: true });
})()"#;

/// Leaves the last field and waits until Ashby has saved the answers. On a live form the essay
/// typed last was still being saved when Maverick pressed Submit, and the press did nothing.
pub(crate) async fn saved(page: &Page) -> Result<(), FillError> {
    page.evaluate("document.activeElement?.blur()").await?;
    let quiet = format!(
        r#"(() => {{
        const saves = performance.getEntriesByType("resource").filter((entry) => /op=ApiSetFormValue/.test(entry.name));
        return performance.now() - Math.max(0, ...saves.map((entry) => entry.responseEnd)) > {};
    }})()"#,
        SAVED_FOR.as_millis()
    );
    let deadline = Instant::now() + SAVE_WAIT;
    tokio::time::sleep(SAVED_FOR).await;
    while Instant::now() < deadline && page.evaluate(&quiet).await? != true {
        tokio::time::sleep(LOOK_GAP).await;
    }
    Ok(())
}

/// How long Ashby has to be quiet before its saves count as done.
const SAVED_FOR: Duration = Duration::from_millis(1500);
const SAVE_WAIT: Duration = Duration::from_secs(15);
const LOOK_GAP: Duration = Duration::from_millis(250);

/// How answers go into an Ashby form.
struct Ashby {
    /// The ways forms spell the user's country, for a location list that holds only countries.
    country: Vec<String>,
}

impl Enter for Ashby {
    async fn enter(&self, page: &Page, field: &Field, answer: &Answer) -> Result<String, Problem> {
        enter(page, field, answer, &self.country).await
    }
}

impl Describes for Ashby {
    fn answers_later(&self, path: &str) -> bool {
        path == DATA_CONSENT
    }
}

/// Enters one answer and returns what the field shows afterwards.
async fn enter(page: &Page, field: &Field, answer: &Answer, country: &[String]) -> Result<String, Problem> {
    let path = &field.path;
    match (answer, &field.question.kind) {
        (Answer::Text(text), Kind::Location) => {
            let search = combobox(path);
            let first = offered_option(path, None);
            // Some location lists hold only countries, and some find a city only by its name
            // alone, so the place is typed in shorter forms until the list offers something.
            let city = text.split(',').next().unwrap_or(text).trim();
            let places = [text.as_str(), city].into_iter().map(|place| (place, false));
            let countries = country.iter().map(|name| (name.as_str(), true));
            let mut seen = None;
            for (typed, whole) in places.chain(countries) {
                if seen.as_ref().is_some_and(|(last, _): &(String, String)| last == typed) {
                    continue;
                }
                page.fill(&search, typed).await?;
                if page.wait_for(&first, LOCATION_WAIT).await.is_err() {
                    seen = Some((typed.to_owned(), String::new()));
                    continue;
                }
                let offered = text_of(page, &first).await?;
                let fits = if whole {
                    offered.eq_ignore_ascii_case(typed)
                } else {
                    offered.to_lowercase().starts_with(&typed.to_lowercase())
                };
                if fits {
                    page.click(&first).await?;
                    return expect_value(page, &search, &offered).await;
                }
                seen = Some((typed.to_owned(), offered));
            }
            page.press(Key::Escape).await?;
            match seen {
                Some((_, offered)) if !offered.is_empty() => {
                    Err(Problem::Shows(format!("{offered} as the closest place")))
                }
                _ => Err(Problem::Mismatch("the location list offers no such place")),
            }
        }
        (Answer::Text(text), Kind::Search) if path == "_systemfield_education_history-school" => {
            let search = combobox(path);
            page.fill(&search, text).await?;
            // The school name is followed by the country and domain in the same option.
            let option = Locator::script(
                "the matching school",
                format!(
                    r#"(() => {{
                const input = {};
                const list = document.getElementById(input?.getAttribute('aria-controls') ?? '');
                const wanted = {}.trim().toLowerCase();
                const matches = [...list?.querySelectorAll('[role=option]') ?? []].filter(row => {{
                    const name = row.querySelector('[class*="canonicalSchoolResultName"]') ?? row;
                    return row.getClientRects().length && name.textContent.trim().toLowerCase() === wanted;
                }});
                return matches.length === 1 ? matches[0] : null;
            }})()"#,
                    search.as_script(),
                    quoted(text)
                ),
            );
            if let Err(error) = page.wait_for(&option, OPTIONS_WAIT).await {
                page.press(Key::Escape).await?;
                return Err(error.into());
            }
            page.click(&option).await?;
            expect_value(page, &search, text).await
        }
        (Answer::Text(text), _)
            if ["startDate", "endDate"]
                .iter()
                .any(|end| path.strip_prefix("_systemfield_education_history-") == Some(end)) =>
        {
            let mut parts = text.split('-');
            let year = parts.next().unwrap_or_default();
            let month = parts
                .next()
                .map(|m| m.parse::<u8>().ok().filter(|m| (1..=12).contains(m)));
            if year.len() != 4 || !year.bytes().all(|d| d.is_ascii_digit()) || month == Some(None) {
                return Err(Problem::Mismatch("the school date needs a year or a year and month"));
            }
            let month = month.flatten();
            let select = |index| {
                Locator::script(
                    "education date",
                    format!(
                        "document.getElementById('{}')?.querySelectorAll('select')[{}]",
                        path, index
                    ),
                )
            };
            crate::generic::enter_select(page, &select(1), year).await?;
            if let Some(month) = month {
                crate::generic::enter_select(page, &select(0), &month.to_string()).await?;
                expect_value(page, &select(0), &month.to_string()).await?;
            } else if page.evaluate(&format!("({})?.required", select(0).as_script())).await? == true {
                return Err(Problem::Mismatch("the month is missing from the school record"));
            }
            expect_value(page, &select(1), year).await?;
            Ok(text.clone())
        }
        (Answer::Text(text), _) => {
            let input = Locator::css(&format!("[id=\"{path}\"]"));
            page.fill(&input, text).await?;
            expect_value(page, &input, text).await
        }
        (Answer::YesNo(yes), _) => {
            let option = if *yes { "yes" } else { "no" };
            let button = Locator::css(&format!(
                "[data-field-path=\"{path}\"] button[data-option=\"{option}\"]"
            ));
            let pressed = format!("({})?.getAttribute('aria-pressed') === 'true'", button.as_script());
            // A second click would take the answer back.
            if page.evaluate(&pressed).await? != true {
                page.click(&button).await?;
            }
            if settles(page, &pressed).await? {
                Ok(if *yes { "Yes" } else { "No" }.to_owned())
            } else {
                Err(Problem::Mismatch("the button did not stay pressed"))
            }
        }
        (Answer::Date(date), _) => {
            let input = Locator::css(&format!("[data-field-path=\"{path}\"] input"));
            let written = date.strftime("%m/%d/%Y").to_string();
            page.fill(&input, &written).await?;
            page.press(Key::Enter).await?;
            expect_value(page, &input, &written).await
        }
        (Answer::File(file), _) => {
            let input = Locator::css(&format!("input[type=\"file\"][id=\"{path}\"]"));
            page.upload(&input, &[file]).await?;
            let name = file
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            // Ashby shows the file's name once it has taken the file.
            let shown = Locator::script(
                format!("the uploaded file {name}"),
                format!(
                    "[...document.querySelectorAll('[data-field-path=\"{path}\"] *')]\
                     .find((element) => element.children.length === 0 && element.textContent.includes({})) ?? null",
                    quoted(&name)
                ),
            );
            page.wait_for(&shown, UPLOAD_WAIT).await?;
            Ok(name)
        }
        (Answer::Choice(option), _) => {
            let search = combobox(path);
            if page.evaluate(&format!("!!({})", search.as_script())).await? == true {
                page.fill(&search, option.trim()).await?;
                let offered = offered_option(path, Some(option.trim()));
                page.wait_for(&offered, OPTIONS_WAIT).await?;
                page.click(&offered).await?;
                // Some companies end an option with a space, and the box keeps it.
                let value = format!("(({})?.value ?? '').trim()", search.as_script());
                if settles(page, &format!("{value} === {}", quoted(option.trim()))).await? {
                    return Ok(option.trim().to_owned());
                }
                let shown = page.evaluate(&value).await?;
                Err(Problem::Shows(shown.as_str().unwrap_or_default().to_owned()))
            } else {
                check(page, path, option).await?;
                Ok(option.clone())
            }
        }
        (Answer::Choices(options), _) => {
            for option in options {
                check(page, path, option).await?;
            }
            Ok(options.join(", "))
        }
    }
}

/// Ticks the radio button or check box with this label, unless it is ticked already.
async fn check(page: &Page, path: &str, option: &str) -> Result<(), Problem> {
    let label = Locator::script(
        format!("the option {option:?}"),
        format!(
            "[...document.querySelectorAll('label[for=\"{path}\"] ~ div label')]\
             .find((label) => label.textContent.trim() === {}) ?? null",
            quoted(option.trim())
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

/// Never take an option from a different question on the same page.
fn offered_option(path: &str, wanted: Option<&str>) -> Locator {
    Locator::script(
        "an option for this field",
        format!(
            r#"(() => {{
        const field = document.querySelector('[data-field-path="{path}"]');
        const control = field?.querySelector('input[role=combobox]');
        const list = document.getElementById(control?.getAttribute('aria-controls') ?? '') ?? field;
        const wanted = {};
        return [...list?.querySelectorAll('[role=option]') ?? []].find(el => el.getClientRects().length &&
            (!wanted || el.textContent.trim().toLowerCase() === wanted.toLowerCase())) ?? null;
    }})()"#,
            quoted(wanted.unwrap_or_default())
        ),
    )
}

/// The question's heading. Every kind of field has one.
fn heading(path: &str) -> Locator {
    Locator::css(&format!("label[for=\"{path}\"]"))
}

/// The search box of a field that offers a list.
fn combobox(path: &str) -> Locator {
    Locator::css(&format!("label[for=\"{path}\"] ~ div input[role=\"combobox\"]"))
}

/// Asks Ashby for the form from inside the page, where the request is same-origin.
fn form_request() -> String {
    let body = json!({
        "operationName": "ApiJobPosting",
        "query": FORM_QUERY,
    });
    format!(
        r#"(async () => {{
            const [, organization, posting] = location.pathname.split("/").map(decodeURIComponent);
            const body = {body};
            body.variables = {{ organizationHostedJobsPageName: organization, jobPostingId: posting }};
            const reply = await fetch("/api/non-user-graphql?op=ApiJobPosting", {{
                method: "POST",
                headers: {{ "content-type": "application/json" }},
                body: JSON.stringify(body),
            }});
            return await reply.json();
        }})()"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rate_limit_reply_says_to_wait_and_is_not_an_unreadable_form() {
        let said = form(&json!({ "error": "Rate limit exceeded" }))
            .unwrap_err()
            .to_string();
        assert!(said.starts_with("Ashby is limiting"), "{said}");
        let said = form(&json!({ "error": "Not found" })).unwrap_err().to_string();
        assert!(said.contains("Ashby answered \"Not found\""), "{said}");
    }

    #[test]
    fn the_surveys_below_the_form_are_part_of_the_application() {
        let entries = |path: &str, title: &str, kind: &str| {
            json!([{ "fieldEntries": [{
                "field": { "path": path, "title": title, "type": kind,
                    "selectableValues": [{ "label": "I am not a protected veteran" }] },
                "isRequired": false,
            }] }])
        };
        let described = form(&json!({ "data": { "jobPosting": {
            "title": "Engineer",
            "applicationForm": { "sections": entries("_systemfield_email", "Email", "Email") },
            "surveyForms": [{ "sections": entries("veteran", "Veteran Status", "ValueSelect") }],
        } } }))
        .unwrap();
        let titles: Vec<_> = described
            .fields
            .iter()
            .map(|field| field.question.title.as_str())
            .collect();
        assert_eq!(titles, ["Email", "Veteran Status"]);
        assert!(FORM_QUERY.contains("surveyForms"));
    }

    #[test]
    fn a_posting_address_is_recognized_with_or_without_the_form() {
        let posting = "example-co/0f3b8231-3a32-478a-b994-3441f4bb9455";
        assert_eq!(
            posting_path(&format!("https://jobs.ashbyhq.com/{posting}")),
            Some((posting, false))
        );
        assert_eq!(
            posting_path(&format!(
                "https://jobs.ashbyhq.com/{posting}/application?utm_source=x#top"
            )),
            Some((posting, true))
        );
        assert_eq!(posting_path("https://jobs.ashbyhq.com/example-co"), None);
        assert_eq!(posting_path("https://jobs.ashbyhq.com/example-co/about-us"), None);
        assert_eq!(posting_path(&format!("https://example.com/{posting}")), None);
        assert!(is_posting(&format!("https://jobs.ashbyhq.com/{posting}")));
        assert_eq!(
            posting_address(&format!("https://jobs.ashbyhq.com/{posting}/application?utm_source=x")),
            Some(format!("https://jobs.ashbyhq.com/{posting}"))
        );
        assert_eq!(
            form_address(&format!("https://jobs.ashbyhq.com/{posting}?utm_source=x")),
            Some(format!("https://jobs.ashbyhq.com/{posting}/application"))
        );
    }

    fn entry(path: &str, title: &str, kind: &str, required: bool) -> Value {
        json!({ "field": { "path": path, "title": title, "type": kind }, "isRequired": required })
    }

    fn reply(entries: Vec<Value>) -> Value {
        json!({ "data": { "jobPosting": {
            "title": " Backend Engineer ",
            "locationName": "Remote (US)",
            "descriptionHtml": "<p>Build <b>fast</b> things &amp; ship.</p><ul><li>Rust</li><li>SQL</li></ul>",
            "applicationForm": { "sections": [{ "fieldEntries": entries }] },
        } } })
    }

    #[test]
    fn education_history_uses_the_first_school_record() {
        let fields = form(&reply(vec![entry(
            "_systemfield_education_history",
            "Education",
            "EducationHistory",
            true,
        )]))
        .unwrap()
        .fields;
        assert_eq!(fields.len(), 5);
        for (field, part) in fields.iter().zip([
            SchoolPart::Name,
            SchoolPart::Degree,
            SchoolPart::Field,
            SchoolPart::From,
            SchoolPart::To,
        ]) {
            assert_eq!(field.question.role, Some(Role::School(0, part)));
            assert!(field.required);
        }
        assert_eq!(fields[0].question.kind, Kind::Search);
        assert_eq!(fields[4].path, "_systemfield_education_history-endDate");
    }

    #[test]
    fn the_form_reply_becomes_fields() {
        let mut select = entry("a1b2", "How did you hear about us?", "ValueSelect", false);
        select["field"]["selectableValues"] = json!([
            { "label": "Friend", "value": "Friend" },
            { "label": "Old option", "value": "Old option", "isArchived": true },
            { "label": "Other", "value": "Other", "isArchived": false },
        ]);
        let Form {
            job,
            description,
            fields,
        } = form(&reply(vec![
            entry("_systemfield_name", " Name ", "String", true),
            entry("_systemfield_resume", "Resume", "File", true),
            json!({}),
            select,
            entry("c3d4", "Sign here", "Signature", false),
        ]))
        .unwrap();

        assert_eq!(job, "Backend Engineer, Remote (US)");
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
        assert_eq!(
            fields,
            vec![
                field("_systemfield_name", true, "Name", Kind::Text, Some(Role::Name)),
                field("_systemfield_resume", true, "Resume", Kind::File, Some(Role::Resume)),
                field(
                    "a1b2",
                    false,
                    "How did you hear about us?",
                    Kind::Choice {
                        options: vec!["Friend".into(), "Other".into()]
                    },
                    None
                ),
                field("c3d4", false, "Sign here", Kind::Unsupported("Signature".into()), None),
            ]
        );
    }

    #[test]
    fn a_posting_ashby_no_longer_lists_is_closed() {
        assert_eq!(form(&json!({ "data": { "jobPosting": null } })), Err(FillError::Closed));
    }

    #[test]
    fn a_field_path_that_could_break_a_selector_is_refused() {
        let hostile = reply(vec![entry("a\"] , body [x=\"", "Name", "String", true)]);
        assert!(matches!(form(&hostile), Err(FillError::UnexpectedForm(_))));
        assert!(matches!(
            form(&json!({ "errors": [] })),
            Err(FillError::UnexpectedForm(_))
        ));
    }

    #[test]
    fn another_persons_email_and_phone_are_not_the_users() {
        let answers: Answers = serde_json::from_str(
            r#"{ "name": "Ada Example", "email": "ada@example.com", "phone": "+1 555 0100", "resume": "/tmp/ada.pdf",
                 "rules": [{ "any": ["Manager's email address"], "answer": "boss@example.com" }] }"#,
        )
        .unwrap();
        let fields = form(&reply(vec![
            entry("_systemfield_email", "Email", "Email", true),
            entry("a1", "Referrer's email address", "Email", false),
            entry("a2", "Emergency contact phone number", "Phone", false),
            entry("a3", "Manager's email address", "Email", false),
            entry("a4", "Contact phone number", "Phone", false),
        ]))
        .unwrap()
        .fields;
        let got: Vec<_> = fields
            .iter()
            .map(|field| answers.answer(&field.question).ok())
            .collect();
        let text = |text: &str| Some(Answer::Text(text.into()));
        assert_eq!(
            got,
            [
                text("ada@example.com"),
                None,
                None,
                text("boss@example.com"),
                text("+1 555 0100")
            ]
        );
    }
}
