//! Fills an application form on a Lever job board (`jobs.lever.co` / `jobs.eu.lever.co`) and stops.
//! It never submits.
//!
//! Lever serves each posting's form directly in the page at `/<company>/<id>/apply`, so the
//! questions are read from `#application-form` in the tab. Uploading a resume triggers Lever's
//! own parser (`/parseResume`), so Maverick waits for parsing to finish before filling the rest
//! of the form.

use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;

use crate::answers::{Answer, Answers, Kind, Question, Role, SchoolPart, WorkPart, as_searched};
use crate::apply::{Enter, Field, FillError, Form, Problem, Report, during, expect_value, quoted, settles};
use crate::description::{self, Fetched};
use crate::page::{Locator, Page};
use crate::questions::{self, Describes};

const FORM_WAIT: Duration = Duration::from_secs(20);
const OPTIONS_WAIT: Duration = Duration::from_secs(8);
const UPLOAD_WAIT: Duration = Duration::from_secs(30);
const LOOK_GAP: Duration = Duration::from_millis(250);
const OTHER_BOX_WAIT: Duration = Duration::from_millis(400);

/// The element on Lever's `/thanks` page once an application went through.
pub const SUBMITTED: &str = r#"[data-qa="msg-submit-success"], .confirmation-message"#;

/// The posting's address without anything a tracker or a campaign added to it.
pub fn posting_address(address: &str) -> Option<String> {
    posting(address).map(|posting| format!("https://{}/{}/{}", posting.host, posting.company, posting.id))
}

/// Whether `to` is where Lever sends an applicant once it has the application from the form at
/// `from`: the company's own page, with the number Lever gave the application.
pub(crate) fn is_receipt(from: &str, to: &str) -> bool {
    if !posting(from).is_some_and(|posting| posting.on_form) || !to.starts_with("https://") {
        return false;
    }
    let query = to.split('#').next().and_then(|to| to.split_once('?'));
    let id = query.and_then(|(_, query)| query.split('&').find_map(|part| part.strip_prefix("LeverAppId=")));
    id.is_some_and(|id| {
        id.len() == 36
            && id.bytes().enumerate().all(|(i, byte)| match i {
                8 | 13 | 18 | 23 => byte == b'-',
                _ => byte.is_ascii_hexdigit(),
            })
            && id.bytes().any(|byte| byte != b'0' && byte != b'-')
    })
}

/// True for an address this module can fill.
pub fn is_posting(address: &str) -> bool {
    posting(address).is_some()
}

/// The address of a posting's application form.
pub fn form_address(address: &str) -> Option<String> {
    posting(address).map(|posting| format!("https://{}/{}/{}/apply", posting.host, posting.company, posting.id))
}

struct Posting<'a> {
    host: &'a str,
    company: &'a str,
    id: &'a str,
    on_form: bool,
}

fn posting(address: &str) -> Option<Posting<'_>> {
    let (host, rest) = address.strip_prefix("https://")?.split_once('/')?;
    if !matches!(host, "jobs.lever.co" | "jobs.eu.lever.co") {
        return None;
    }
    let path = rest.split(['?', '#']).next()?;
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    let (company, id) = (parts.next()?, parts.next()?);
    let plain = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte))
    };
    let is_id = id.len() == 36 && id.bytes().all(|byte| byte.is_ascii_hexdigit() || byte == b'-');
    if !plain(company) || !is_id {
        return None;
    }
    let on_form = match parts.next() {
        None => false,
        Some("apply") if parts.next().is_none() => true,
        Some(_) => return None,
    };
    Some(Posting {
        host,
        company,
        id,
        on_form,
    })
}

/// Fills every field it has an answer for and reports on each field, in the form's order.
/// The tab must be on a Lever posting or its `/apply` page.
///
/// The standard answers go in first. A model then answers what they left, from the user's facts.
/// Voluntary EEO questions are answered from the user's disclosures; with none, they stay untouched.
pub async fn fill(page: &Page, answers: &Answers) -> Result<Report, FillError> {
    let address = address_of(page).await?;
    let Some(parsed) = posting(&address) else {
        return Err(FillError::NotAPosting(address));
    };
    let posting_url = format!("https://{}/{}/{}", parsed.host, parsed.company, parsed.id);
    if !parsed.on_form {
        let form_url = format!("{posting_url}/apply");
        page.navigate(&form_url).await.map_err(during("opening the form"))?;
    }
    if is_closed_page(page).await? {
        return Err(FillError::Closed);
    }
    page.wait_for(&Locator::css("#application-form"), FORM_WAIT)
        .await
        .map_err(during("waiting for the form to appear"))?;

    let page_data = read(page).await?;

    let (job, description) = match description::fetch(&posting_url).await {
        Ok(Fetched::Closed) => return Err(FillError::Closed),
        Ok(Fetched::Open(described)) => {
            let job = match described.location.as_deref().map(str::trim) {
                Some(place) if !place.is_empty() => format!("{}, {place}", described.title.trim()),
                _ => described.title.trim().to_owned(),
            };
            (job, described.text)
        }
        Err(_) => (page_data.job, String::new()),
    };

    let form = Form {
        job,
        description,
        fields: fields(&page_data.fields),
    };
    questions::fill(page, answers, form, &Lever).await
}

async fn read(page: &Page) -> Result<PageData, FillError> {
    let read = page
        .evaluate(READ)
        .await
        .map_err(during("reading the form's questions from the page"))?;
    PageData::deserialize(read)
        .map_err(|error| FillError::UnexpectedForm(format!("the form's fields could not be read: {error}")))
}

async fn address_of(page: &Page) -> Result<String, FillError> {
    let address = page
        .evaluate("location.href")
        .await
        .map_err(during("reading the tab's address"))?;
    Ok(address.as_str().unwrap_or_default().to_owned())
}

async fn is_closed_page(page: &Page) -> Result<bool, FillError> {
    let closed = page
        .evaluate(
            r#"(() => {
                if (document.getElementById("application-form")) return false;
                const text = (document.body?.innerText ?? "").toLowerCase();
                return text.includes("no longer available")
                    || text.includes("posting you're looking for could not be found")
                    || text.includes("page not found")
                    // Lever's own page for a posting that is gone: "The job posting you're looking
                    // for might have closed, or it has been removed. (404 error)."
                    || text.includes("might have closed")
                    || text.includes("404 error");
            })()"#,
        )
        .await
        .map_err(during("checking whether the posting is open"))?;
    Ok(closed == true)
}

fn is_voluntary(name: &str) -> bool {
    name.starts_with("eeo[") || name.starts_with("surveysResponses[")
}

#[derive(Debug, Deserialize)]
struct PageData {
    job: String,
    fields: Vec<Seen>,
}

/// One control as the page script reads it from `#application-form`.
#[derive(Debug, Deserialize, PartialEq)]
struct Seen {
    name: String,
    /// `file`, `text`, `email`, `tel`, `textarea`, `location`, `select`, `university`, `radios`, `checks`, `check`, `date`.
    control: String,
    title: String,
    required: bool,
    #[serde(default)]
    options: Vec<String>,
}

/// Reads every field inside `#application-form`.
const READ: &str = r#"(() => {
    const form = document.getElementById("application-form");
    if (!form) return { job: "", fields: [] };
    const text = (el) => (el?.innerText ?? el?.textContent ?? "").replace(/\s+/g, " ").trim();
    const cleanLabel = (el) => {
        if (!el) return "";
        const copy = el.cloneNode(true);
        copy.querySelectorAll(".required, .sr-only, .eeo-option-description").forEach((n) => n.remove());
        return text(copy).replace(/[✱*]+$/, "").trim();
    };
    const optionText = (input) => {
        const label = input.closest("label");
        const alt = label?.querySelector(".application-answer-alternative");
        if (alt) return text(alt);
        if (label) return cleanLabel(label);
        return (input.value ?? "").trim();
    };
    const questionTitle = (el) => {
        const row = el.closest(".application-question");
        if (row) {
            const label = row.querySelector(".application-label .text") ?? row.querySelector(".application-label");
            const said = cleanLabel(label);
            // A card can ask in its heading and leave "Choose Yes/No" to the row.
            const card = cleanLabel(row.closest('[data-qa="additional-cards"]')?.querySelector("h4"));
            if (said && /\?\W*$/.test(card) && !said.includes("?") && !card.includes(said)) return `${card} ${said}`;
            if (said) return said;
        }
        const own = cleanLabel(el.labels?.[0]);
        if (own) return own;
        const section = el.closest(".application-form, .application-additional");
        const heading = section?.querySelector("h4");
        if (heading) return cleanLabel(heading);
        return el.getAttribute("aria-label") || el.getAttribute("placeholder") || el.name;
    };
    const isRequired = (el) => {
        if (el.required || el.getAttribute("aria-required") === "true") return true;
        const row = el.closest(".application-question");
        return !!row?.querySelector(".application-label .required, .required-field");
    };
    const placeholder = (s) => !s || /^(select\s*\.{0,3}|please select.*|if you are unable to find.*|--.*)$/i.test(s);
    const shown = (el) => el.getClientRects().length > 0 && getComputedStyle(el).visibility !== "hidden";

    const title = text(document.querySelector(".posting-headline h1, .posting-headline h2")) || document.title.replace(/^[\u2800-\u28ff] /, "");
    const place = text(document.querySelector(".posting-categories .location"));
    const job = place ? `${title}, ${place}` : title;

    const out = [];
    const grouped = new Set();
    for (const el of form.querySelectorAll("input, select, textarea")) {
        const type = (el.type || "").toLowerCase();
        if (["hidden", "submit", "button", "image", "reset", "password"].includes(type)) continue;
        if (!el.name) continue;
        if (el.closest(".awli-application-row, .select2-container")) continue;

        if (type === "radio" || type === "checkbox") {
            if (grouped.has(el.name)) continue;
            grouped.add(el.name);
            const group = [...form.querySelectorAll(`input[type="${type}"][name="${CSS.escape(el.name)}"]`)];
            if (!group.some(shown)) continue;
            if (type === "radio" || group.length > 1) {
                out.push({
                    name: el.name,
                    control: type === "radio" ? "radios" : "checks",
                    title: questionTitle(el),
                    required: group.some(isRequired),
                    options: group.map(optionText).filter((o) => o.length > 0),
                });
            } else {
                let q = questionTitle(el);
                const alt = optionText(el);
                if (!q || q === el.name) q = alt;
                else if (alt && !q.toLowerCase().includes(alt.toLowerCase())) q = `${q}: ${alt}`;
                out.push({
                    name: el.name,
                    control: "check",
                    title: q,
                    required: isRequired(el),
                    options: [],
                });
            }
            continue;
        }

        if (type === "file") {
            out.push({
                name: el.name,
                control: "file",
                title: questionTitle(el),
                required: isRequired(el),
                options: [],
            });
            continue;
        }

        const isDisabilitySig = el.name === "eeo[disabilitySignature]" || el.name === "eeo[disabilitySignatureDate]";
        const isUniversity = el.tagName === "SELECT" && el.getAttribute("data-qa") === "university-dropdown";
        if (!isDisabilitySig && !isUniversity && !shown(el)) continue;

        if (el.tagName === "SELECT") {
            if (isUniversity || el.options.length > 100) {
                out.push({
                    name: el.name,
                    control: isUniversity ? "university" : "search",
                    title: questionTitle(el),
                    required: isRequired(el),
                    options: [],
                });
            } else {
                const options = [...el.options].map(text).filter((o) => !placeholder(o));
                out.push({
                    name: el.name,
                    control: "select",
                    title: questionTitle(el),
                    required: isRequired(el),
                    options,
                });
            }
            continue;
        }

        let control = el.tagName === "TEXTAREA" ? "textarea" : type || "text";
        if (el.classList.contains("location-input") || el.id === "location-input") control = "location";
        if (el.name === "eeo[disabilitySignatureDate]") control = "date";
        out.push({
            name: el.name,
            control,
            title: questionTitle(el),
            required: isRequired(el),
            options: [],
        });
    }
    return { job, fields: out };
})()"#;

fn fields(seen: &[Seen]) -> Vec<Field> {
    seen.iter()
        .map(|seen| {
            let (kind, role) = match (seen.name.as_str(), seen.control.as_str()) {
                ("resume", "file") => (Kind::File, Some(Role::Resume)),
                ("name", _) => (Kind::Text, Some(Role::Name)),
                ("email", _) => (Kind::Email, None),
                ("phone", _) => (Kind::Phone, None),
                ("org", _) => (Kind::Text, Some(Role::Work(0, WorkPart::Company))),
                ("eeo[disabilitySignature]", _) => (Kind::Text, Some(Role::Name)),
                ("eeo[disabilitySignatureDate]", _) => (Kind::Date, Some(Role::Today)),
                (_, "university") => (Kind::Search, Some(Role::School(0, SchoolPart::Name))),
                (_, "search") => (Kind::Search, None),
                (_, "location") => (Kind::Location, None),
                (_, "textarea") => (Kind::LongText, None),
                (_, "email") => (Kind::Email, None),
                (_, "tel") => (Kind::Phone, None),
                (_, "date") => (Kind::Date, None),
                (_, "file") => (Kind::File, None),
                (_, "check") => (Kind::YesNo, None),
                (_, "select" | "radios") if is_yes_or_no(&seen.options) => (Kind::YesNo, None),
                (_, "select" | "radios") => (
                    Kind::Choice {
                        options: seen.options.clone(),
                    },
                    None,
                ),
                (_, "checks") => (
                    Kind::Choices {
                        options: seen.options.clone(),
                    },
                    None,
                ),
                (_, "text" | "url" | "number") => (Kind::Text, None),
                (_, other) => (Kind::Unsupported(other.to_owned()), None),
            };
            Field {
                path: seen.name.clone(),
                required: seen.required,
                held: false,
                question: Question {
                    title: seen.title.clone(),
                    kind,
                    role,
                },
            }
        })
        .collect()
}

fn is_yes_or_no(options: &[String]) -> bool {
    let mut words: Vec<String> = options.iter().map(|option| option.to_lowercase()).collect();
    words.sort();
    words == ["no", "yes"]
}

struct Lever;

impl Enter for Lever {
    async fn enter(&self, page: &Page, field: &Field, answer: &Answer) -> Result<String, Problem> {
        enter(page, field, answer).await
    }
}

impl Describes for Lever {
    /// An answer brings up more of the form, such as the survey behind a location.
    async fn described_now(&self, page: &Page) -> Result<Option<Vec<Field>>, FillError> {
        Ok(Some(fields(&read(page).await?.fields)))
    }

    fn is_voluntary(&self, path: &str) -> bool {
        is_voluntary(path)
    }
}

fn by_name(name: &str) -> Locator {
    Locator::script(
        format!("the field {name}"),
        format!(
            "document.getElementById('application-form')?.querySelector('[name=\"' + CSS.escape({}) + '\"]') ?? null",
            quoted(name)
        ),
    )
}

async fn enter(page: &Page, field: &Field, answer: &Answer) -> Result<String, Problem> {
    let name = &field.path;
    if matches!(
        name.as_str(),
        "eeo[disabilitySignature]" | "eeo[disabilitySignatureDate]"
    ) {
        let visible = page
            .evaluate(
                "(() => { const s = document.getElementById('disabilitySignatureSection'); \
                 return !!s && s.getClientRects().length > 0 && getComputedStyle(s).display !== 'none'; })()",
            )
            .await?;
        if visible != true {
            return Err(Problem::NotNeeded);
        }
    }

    match (answer, &field.question.kind) {
        (Answer::File(file), _) => upload_file(page, name, file).await,
        (Answer::Text(text), Kind::Location) => enter_location(page, name, text).await,
        (Answer::Text(text), Kind::Phone) => {
            let input = by_name(name);
            page.fill(&input, text).await?;
            let value = format!("({})?.value ?? ''", input.as_script());
            let digits: String = text.chars().filter(char::is_ascii_digit).collect();
            let same = format!(
                "({value}).replace(/\\D/g, '').endsWith({})",
                quoted(&digits[digits.len().saturating_sub(10)..])
            );
            let entered = settles(page, &same).await?;
            let shown = page.evaluate(&value).await?.as_str().unwrap_or_default().to_owned();
            if entered { Ok(shown) } else { Err(Problem::Shows(shown)) }
        }
        (Answer::Text(text), Kind::Search) => select_option(page, name, text, true).await,
        (Answer::Text(text), _) => {
            let input = by_name(name);
            page.fill(&input, text).await?;
            expect_value(page, &input, text).await
        }
        (Answer::Date(date), _) => {
            let input = by_name(name);
            let is_native = page
                .evaluate(&format!("({})?.type === 'date'", input.as_script()))
                .await?
                == true;
            let written = if is_native {
                date.strftime("%Y-%m-%d").to_string()
            } else {
                date.strftime("%m/%d/%Y").to_string()
            };
            page.fill(&input, &written).await?;
            expect_value(page, &input, &written).await
        }
        (Answer::YesNo(yes), Kind::YesNo) => {
            let tag = tag_of(page, name).await?;
            if tag == "SELECT" {
                return select_option(page, name, if *yes { "Yes" } else { "No" }, false).await;
            }
            let input_type = input_type_of(page, name).await?;
            if input_type == "radio" {
                let word = if *yes { "Yes" } else { "No" };
                tick_option(page, name, word).await?;
                return Ok(word.to_owned());
            }
            let input = by_name(name);
            let set = format!("({})?.checked === {yes}", input.as_script());
            if page.evaluate(&set).await? != true {
                page.click(&input).await?;
            }
            if settles(page, &set).await? {
                Ok(if *yes { "ticked" } else { "not ticked" }.into())
            } else {
                Err(Problem::Mismatch("the box did not stay as set"))
            }
        }
        (Answer::YesNo(yes), _) => choose(page, name, if *yes { "Yes" } else { "No" }).await,
        (Answer::Choice(wanted), _) => choose(page, name, wanted).await,
        (Answer::Choices(wanted), _) => {
            for option in wanted {
                tick_option(page, name, option).await?;
            }
            Ok(wanted.join(", "))
        }
    }
}

async fn upload_file(page: &Page, name: &str, file: &std::path::Path) -> Result<String, Problem> {
    let filename = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let input = by_name(name);
    page.upload(&input, &[file]).await?;
    let is_resume = name == "resume";
    let ready = if is_resume {
        format!(
            r#"(() => {{
                const row = ({})?.closest(".application-question");
                if (!row) return false;
                const shown = row.querySelector(".filename")?.textContent?.trim() ?? "";
                const working = row.querySelector(".resume-upload-working");
                const parsing = !!working && working.getClientRects().length > 0 && getComputedStyle(working).display !== "none";
                return shown.includes({}) && !parsing;
            }})()"#,
            input.as_script(),
            quoted(&filename)
        )
    } else {
        format!(
            r#"(() => {{
                const el = {};
                if (!el) return false;
                const row = el.closest(".application-question");
                const shown = row?.querySelector(".filename")?.textContent?.trim() ?? "";
                return shown.includes({}) || (el.files?.length ?? 0) > 0;
            }})()"#,
            input.as_script(),
            quoted(&filename)
        )
    };
    let deadline = Instant::now() + UPLOAD_WAIT;
    while Instant::now() < deadline {
        if page.evaluate(&ready).await? == true {
            return Ok(filename);
        }
        tokio::time::sleep(LOOK_GAP).await;
    }
    Err(Problem::Mismatch("Lever did not show the uploaded file"))
}

async fn enter_location(page: &Page, name: &str, text: &str) -> Result<String, Problem> {
    let input = by_name(name);
    // If resume parsing already picked a matching location and populated #selected-location, keep it.
    let current = page
        .evaluate(&format!(
            r#"(() => {{
                const v = ({})?.value?.trim() ?? "";
                const sel = document.getElementById("selected-location")?.value?.trim() ?? "";
                return sel.length > 0 ? v : "";
            }})()"#,
            input.as_script()
        ))
        .await?
        .as_str()
        .unwrap_or_default()
        .to_owned();
    if !current.is_empty() && current.to_lowercase().starts_with(&text.to_lowercase()) {
        return Ok(current);
    }

    page.fill(&input, text).await?;
    // Lever searches for places on a key press, and text put into the box presses no key.
    page.evaluate(&format!(
        r#"({})?.dispatchEvent(new KeyboardEvent("keydown", {{ key: "Shift", bubbles: true }}))"#,
        input.as_script()
    ))
    .await?;
    let any = Locator::css(".dropdown-location");
    page.wait_for(&any, OPTIONS_WAIT).await?;
    let offered = page
        .evaluate(r#"[...document.querySelectorAll(".dropdown-location")].map((row) => row.textContent.trim())"#)
        .await?;
    let offered: Vec<&str> = offered
        .as_array()
        .map(|rows| rows.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let Some(at) = same_place(&offered, text) else {
        let closest = offered.first().copied().unwrap_or_default();
        return Err(Problem::Shows(format!("{closest} as the closest place")));
    };
    let option = Locator::script(
        format!("the location {text:?}"),
        format!(r#"document.querySelectorAll(".dropdown-location")[{at}] ?? null"#),
    );
    let offered = offered[at].to_owned();
    page.click(&option).await?;
    expect_value(page, &input, &offered).await
}

/// Which of the places a search offers is the one wanted. Lever lists "Austin, TX, USA" where
/// the user's answers say "Austin, Texas", so both are compared with the state written out.
fn same_place(offered: &[&str], wanted: &str) -> Option<usize> {
    let wanted = as_searched(wanted).to_lowercase();
    offered
        .iter()
        .position(|place| as_searched(place).to_lowercase().starts_with(&wanted))
}

async fn tag_of(page: &Page, name: &str) -> Result<String, Problem> {
    let tag = page
        .evaluate(&format!("({})?.tagName ?? ''", by_name(name).as_script()))
        .await?;
    Ok(tag.as_str().unwrap_or_default().to_owned())
}

async fn input_type_of(page: &Page, name: &str) -> Result<String, Problem> {
    let kind = page
        .evaluate(&format!("(({})?.type ?? '').toLowerCase()", by_name(name).as_script()))
        .await?;
    Ok(kind.as_str().unwrap_or_default().to_owned())
}

async fn choose(page: &Page, name: &str, wanted: &str) -> Result<String, Problem> {
    if tag_of(page, name).await? == "SELECT" {
        return select_option(page, name, wanted, false).await;
    }
    tick_option(page, name, wanted).await?;
    Ok(wanted.to_owned())
}

async fn select_option(page: &Page, name: &str, wanted: &str, fuzzy: bool) -> Result<String, Problem> {
    let set = format!(
        r#"((select, wanted, fuzzy) => {{
            if (!select) return null;
            const norm = (s) => s.normalize("NFD").replace(/[\u0300-\u036f]/g, "")
                .replace(/\s+/g, " ").trim().toLowerCase();
            const target = norm(wanted);
            const opts = [...select.options].filter((o) => o.value !== "");
            let option = opts.find((o) => norm(o.text) === target || norm(o.value) === target);
            if (!option && fuzzy) {{
                const starts = opts.filter((o) => norm(o.text).startsWith(target));
                if (starts.length === 1) option = starts[0];
                else {{
                    const has = opts.filter((o) => norm(o.text).includes(target));
                    if (has.length === 1) option = has[0];
                }}
            }}
            if (!option && select.getAttribute("data-qa") === "university-dropdown") {{
                option = opts.find((o) => norm(o.text) === "other");
            }}
            if (!option) return null;
            if (select.value !== option.value) {{
                select.value = option.value;
                select.dispatchEvent(new Event("change", {{ bubbles: true }}));
                if (window.jQuery) window.jQuery(select).trigger("change");
            }}
            return select.selectedOptions[0]?.text.trim() ?? option.text.trim();
        }})({}, {}, {fuzzy})"#,
        by_name(name).as_script(),
        quoted(wanted),
    );
    let shown = match page.evaluate(&set).await? {
        Value::String(shown) => shown,
        _ => return Err(Problem::Mismatch("the list has no such option")),
    };
    if shown.eq_ignore_ascii_case("other") && !wanted.eq_ignore_ascii_case("other") {
        name_other(page, name, wanted).await?;
    }
    Ok(shown)
}

/// Some forms show a text box once "Other" is picked. When one shows up, it gets the real answer.
async fn name_other(page: &Page, name: &str, wanted: &str) -> Result<(), Problem> {
    let script = format!(
        r#"((select) => {{
            const around = select?.closest(".application-question, li");
            return [...(around?.querySelectorAll('input[type="text"], input:not([type])') ?? [])]
                .find((el) => el.offsetParent !== null && !el.closest(".select2-container") && el.value === "") ?? null;
        }})({})"#,
        by_name(name).as_script(),
    );
    tokio::time::sleep(OTHER_BOX_WAIT).await;
    let present = page.evaluate(&format!("({script}) !== null")).await?;
    if present.as_bool() != Some(true) {
        return Ok(());
    }
    let input = Locator::script(format!("the box for the other {name:?}"), script);
    page.fill(&input, wanted).await?;
    Ok(())
}

async fn tick_option(page: &Page, name: &str, wanted: &str) -> Result<(), Problem> {
    let input = Locator::script(
        format!("the option {wanted:?}"),
        format!(
            r#"((name, wanted) => {{
                const form = document.getElementById("application-form");
                if (!form) return null;
                const norm = (s) => s.replace(/\s+/g, " ").replace(/[✱*]+$/, "").trim().toLowerCase();
                const inputs = [...form.querySelectorAll('input[name="' + CSS.escape(name) + '"]')]
                    .filter((el) => el.type === "radio" || el.type === "checkbox");
                return inputs.find((el) => {{
                    const label = el.closest("label");
                    const alt = label?.querySelector(".application-answer-alternative");
                    const text = alt ? alt.textContent : (label ? label.textContent : el.value);
                    return norm(text) === wanted || norm(el.value) === wanted;
                }}) ?? null;
            }})({}, {})"#,
            quoted(name),
            quoted(&wanted.to_lowercase())
        ),
    );
    let set = format!("({})?.checked === true", input.as_script());
    if page.evaluate(&set).await? != true {
        let target = Locator::script(
            format!("the option {wanted:?}"),
            format!("(({})?.closest('label') ?? ({}))", input.as_script(), input.as_script()),
        );
        page.click(&target).await?;
    }
    if settles(page, &set).await? {
        Ok(())
    } else {
        Err(Problem::Mismatch("the option did not stay ticked"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_company_page_with_the_application_number_is_a_receipt() {
        let from = "https://jobs.lever.co/example/8a3408a8-6909-4b66-92c1-98a5c80ba0a9/apply";
        let id = "LeverAppId=ad581592-270f-42b2-84f6-6842945e06ab";
        assert!(is_receipt(from, &format!("https://example.com/confirmation?{id}")));
        assert!(is_receipt(
            from,
            &format!("https://www.example.com/thanks/?ref=a&{id}#top")
        ));
        assert!(!is_receipt(from, "https://example.com/confirmation"));
        assert!(!is_receipt(from, "https://example.com/confirmation?LeverAppId=123"));
        assert!(!is_receipt(
            from,
            "https://example.com/?LeverAppId=00000000-0000-0000-0000-000000000000"
        ));
        assert!(!is_receipt(
            "https://example.com/apply",
            &format!("https://example.com/confirmation?{id}")
        ));
    }

    #[test]
    fn a_place_offered_with_a_state_code_is_the_place_with_the_state_written_out() {
        let offered = ["Springfield, MO, USA", "Springfield, IL, USA", "Springfield, MA, USA"];
        assert_eq!(same_place(&offered, "Springfield, Illinois"), Some(1));
        assert_eq!(same_place(&offered, "Springfield, IL"), Some(1));
        assert_eq!(same_place(&offered, "Springfield, Ohio"), None);
        assert_eq!(same_place(&["San Jose, CA, USA"], "San Jose, California"), Some(0));
    }

    #[test]
    fn posting_addresses_are_recognized_and_normalized() {
        let id = "8a3408a8-6909-4b66-92c1-98a5c80ba0a9";
        let bare = format!("https://jobs.lever.co/bluesight/{id}");
        let apply = format!("{bare}/apply?lever-source=Simplify");
        let eu = format!("https://jobs.eu.lever.co/acme-co/{id}/apply");

        assert!(is_posting(&bare));
        assert!(is_posting(&apply));
        assert!(is_posting(&eu));
        assert_eq!(posting_address(&apply).as_deref(), Some(bare.as_str()));
        assert_eq!(form_address(&bare).as_deref(), Some(format!("{bare}/apply").as_str()));
        assert_eq!(
            posting_address(&eu).as_deref(),
            Some(format!("https://jobs.eu.lever.co/acme-co/{id}").as_str())
        );

        assert!(!is_posting("https://jobs.lever.co/bluesight"));
        assert!(!is_posting("https://jobs.lever.co/bluesight/not-a-uuid"));
        assert!(!is_posting(&format!("{bare}/thanks")));
        assert!(!is_posting(
            "https://lever.co/bluesight/8a3408a8-6909-4b66-92c1-98a5c80ba0a9"
        ));
    }

    #[test]
    fn each_control_becomes_a_question_of_its_kind_and_role() {
        let seen = |name: &str, control: &str, title: &str, options: &[&str]| Seen {
            name: name.into(),
            control: control.into(),
            title: title.into(),
            required: true,
            options: options.iter().map(|s| (*s).to_owned()).collect(),
        };
        let read = fields(&[
            seen("resume", "file", "Resume/CV", &[]),
            seen("name", "text", "Full name", &[]),
            seen("email", "email", "Email", &[]),
            seen("phone", "text", "Phone", &[]),
            seen("location", "location", "Current location", &[]),
            seen("org", "text", "Current company", &[]),
            seen("cards[a][field0]", "radios", "Authorized?", &["Yes", "No"]),
            seen("cards[a][field1]", "university", "College or University", &[]),
            seen("cards[a][field2]", "checks", "Interests", &["Back-end", "Full-stack"]),
            seen("eeo[disabilitySignature]", "text", "Name", &[]),
            seen("eeo[disabilitySignatureDate]", "date", "Date", &[]),
        ]);
        let got: Vec<(Kind, Option<Role>)> = read.into_iter().map(|f| (f.question.kind, f.question.role)).collect();
        assert_eq!(
            got,
            vec![
                (Kind::File, Some(Role::Resume)),
                (Kind::Text, Some(Role::Name)),
                (Kind::Email, None),
                (Kind::Phone, None),
                (Kind::Location, None),
                (Kind::Text, Some(Role::Work(0, WorkPart::Company))),
                (Kind::YesNo, None),
                (Kind::Search, Some(Role::School(0, SchoolPart::Name))),
                (
                    Kind::Choices {
                        options: vec!["Back-end".into(), "Full-stack".into()],
                    },
                    None
                ),
                (Kind::Text, Some(Role::Name)),
                (Kind::Date, Some(Role::Today)),
            ]
        );
    }
}
