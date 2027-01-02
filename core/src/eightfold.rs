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
//! Most sites take applications without an account. Some, such as Microsoft's and Acme's, do
//! not. Maverick starts Google sign-in on sites the user chose. A tab still showing the sign-in after the
//! user signed in elsewhere, such as in another tab on the same site, loads the form again once.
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
    self, End, Enter, Field, FieldResult, FillError, FirstTryFailure, Form, Outcome, Problem, Report, during,
    expect_value, plain_text, quoted, settles,
};
use crate::page::{Key, Locator, Page, PageError};

/// What Eightfold shows once an application went through: the thanks over its success page at
/// `/careers/apply/success`, and the picture on that page.
pub const SUBMITTED: &str = r#"#form-submission-success-message, [data-test-id="success-page-svg"], [data-test-id="multistage-success-page-svg"]"#;

/// Script for the messages Eightfold writes under the fields its own check refused, after a
/// press on Submit.
pub const REFUSED: &str = r#"[...document.querySelectorAll('[id$="_error"]')].filter(error => error.getClientRects().length && getComputedStyle(error).visibility !== "hidden").map((error) => error.textContent.replace(/\s+/g, " ").trim()).filter(Boolean)"#;

pub(crate) const REMEMBER_REJECTION: &str = r#"(() => {
    const keys = [...document.querySelectorAll('[id$="_error"]')]
        .filter(el => el.getClientRects().length && getComputedStyle(el).visibility !== "hidden" && el.textContent.trim())
        .map(el => el.id.slice(0, -6));
    const values = key => JSON.stringify([...document.querySelectorAll('input:not([type=hidden]):not([type=password]), textarea, select')]
        .filter(el => !el.disabled && (key === null || el.id === key || el.name === key ||
            el.closest('[id="' + CSS.escape(key) + '"], [id="' + CSS.escape(key + "-country-code") + '"]')))
        .map(el => [el.id, el.name, el.value, el.checked]));
    const refused = (keys.length ? keys : [null]).map(key => {
        const before = values(key);
        return () => values(key) === before;
    });
    window.__maverickEightfoldPress = {unchanged:() => refused.some(check => check())};
    return true;
})()"#;

pub(crate) async fn same_tab(page: &Page, expected: &str) -> Result<bool, PageError> {
    let url = page.evaluate("location.href").await?;
    let Some((site, pid)) = url.as_str().and_then(posting_on_any_site) else {
        return Ok(false);
    };
    let Some((approved, job)) = posting_on_any_site(expected) else {
        return Ok(false);
    };
    Ok(pid == job
        && (site == approved
            || (approved.ends_with(".eightfold.ai")
                && !site.ends_with(".eightfold.ai")
                && branded_site(page, url.as_str().unwrap_or_default()).await?)))
}

pub(crate) async fn check_submit(page: &Page, expected: Option<&str>) -> Result<Option<String>, PageError> {
    if let Some(expected) = expected {
        let url = page.evaluate("location.href").await?;
        let actual = url.as_str().unwrap_or_default();
        if posting_on_any_site(actual).is_none()
            || posting_on_any_site(actual) != posting_on_any_site(expected)
            || !matches!(
                actual.split('?').next().and_then(|url| url.split_once("/careers/")),
                Some((_, "apply" | "apply/"))
            )
            || (!is_posting(actual) && !branded_site(page, actual).await?)
        {
            return Ok(Some(
                "The tab is no longer on the approved Eightfold application. Check it before submitting.".into(),
            ));
        }
    }
    let missing = page
        .evaluate(&format!(
            "({READ}).find(field => field.required && !field.held && field.control !== 'file')?.title ?? null"
        ))
        .await?;
    if let Some(name) = missing.as_str() {
        return Ok(Some(format!("Check {name} in the tab. Eightfold needs an answer.")));
    }
    let result = page.evaluate(r#"(() => {
        const controls = () => [...document.querySelectorAll('input:not([type=hidden]):not([type=password]), textarea, select')]
            .filter(el => !el.disabled && el.getClientRects().length && getComputedStyle(el).visibility === 'visible');
        // Each box of a required group says it is required, and one ticked box answers the group.
        const answered = box => box.checked || !!box.name &&
            [...box.closest('[role="group"]')?.querySelectorAll('input[type="checkbox"]') ?? []]
                .some(other => other.name === box.name && other.checked);
        const last = window.__maverickEightfoldPress;
        if (last && !last.unchanged) return "Eightfold has not confirmed the last submission. Check the tab and your email.";
        if (last && last.unchanged()) return "Eightfold rejected these answers. Correct the flagged field before trying again.";
        for (const el of controls()) {
            const label = el.getAttribute("aria-labelledby") ?? "";
            const owner = label.endsWith("_label") ? document.getElementById(label.slice(0, -6)) : null;
            const group = owner?.contains(el) ? owner : el.closest('[aria-owns]');
            const selected = el.matches('input[role="combobox"]') &&
                group?.querySelector('[id^="selectPill"] button[aria-label^="Remove "]');
            const missing = !selected && el.getAttribute("aria-required") === "true" &&
                (el.type === "checkbox" ? !answered(el) : !["radio","file"].includes(el.type) && !el.value.trim());
            if (el.validity.valid && !missing && el.getAttribute("aria-invalid") !== "true") continue;
            const name = el.labels?.[0]?.innerText || el.getAttribute("aria-label") || el.name || el.id || "the highlighted field";
            return "Check " + name + ": " + (el.validationMessage || "Eightfold needs a valid answer.");
        }
        if (!window.__maverickWatchingEightfold) {
            window.__maverickWatchingEightfold = true;
            document.addEventListener("click", event => {
                if (!event.isTrusted || !event.target.closest('button[data-test-id="submitApplicationButton"]')) return;
                window.__maverickEightfoldPress = {};
            }, true);
        }
        return null;
    })()"#).await?;
    Ok(result.as_str().map(str::to_owned))
}

/// How long the application gets to show its form, or a sign-in, after it opens.
const SCREEN_WAIT: Duration = Duration::from_secs(30);
const LOOK_GAP: Duration = Duration::from_millis(400);
const UPLOAD_WAIT: Duration = Duration::from_secs(45);
/// How long the privacy agreement gets to close after a click, before Maverick clicks again.
const AGREEMENT_GAP: Duration = Duration::from_millis(1500);
/// How many rounds of questions the fill takes. A round is one read of the page that found
/// something to fill. A question that shows after an answer comes in the next round.
const MOST_ROUNDS: usize = 8;
/// How long the fill keeps reading a form that shows nothing new to fill, for a question that
/// shows a moment after an answer, as a city does after its state.
const LATE_WAIT: Duration = Duration::from_millis(2500);
/// How long the fill waits for a control that is disabled until an answer, such as the state
/// until the country is chosen.
const ENABLE_WAIT: Duration = Duration::from_secs(8);
/// How long after the resume went in the fill keeps reading the form, because Eightfold reads
/// the resume into the form late, and then wipes what was typed.
const RESUME_WATCH: Duration = Duration::from_secs(8);
/// How many times the fill enters an answer again that a late resume read wiped.
const MOST_REFILLS: u32 = 2;
/// How long Eightfold gets to read an uploaded resume into the form.
const PARSE_WAIT: Duration = Duration::from_secs(15);
/// How often in a row the form's fields must look the same before the resume counts as read.
const STEADY_LOOKS: u32 = 5;

/// True for an address on an Eightfold career site that names a posting.
pub fn is_posting(address: &str) -> bool {
    posting(address).is_some()
}

pub(crate) fn is_receipt(initial: &str, current: &str) -> bool {
    let Some((host, pid)) = posting_on_any_site(initial) else {
        return false;
    };
    let Some((path, query)) = current.split_once('?') else {
        return false;
    };
    path.trim_end_matches('/') == format!("https://{host}/careers/apply/success") && query_pid(query, None) == Some(pid)
}

fn query_pid<'a>(query: &'a str, path_id: Option<&'a str>) -> Option<&'a str> {
    let mut ids = query
        .split('#')
        .next()?
        .split('&')
        .filter_map(|pair| pair.strip_prefix("pid="));
    let Some(id) = ids.next() else { return path_id };
    (ids.next().is_none() && path_id.is_none_or(|path| path == id)).then_some(id)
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

pub(crate) async fn branded_site(page: &Page, address: &str) -> Result<bool, PageError> {
    if posting_on_any_site(address).is_none() {
        return Ok(false);
    }
    let evidence = page.evaluate(r#"(() => {
        const scripts = [...document.scripts].filter(script => script.src && new URL(script.src).origin === location.origin);
        return [["pcsx-data", "pcsxPwa"], ["smartApplyData", "smartApply"]].some(([id, name]) =>
            document.getElementById(id)?.textContent.trim() &&
            scripts.some(script => new URL(script.src).pathname.startsWith("/gen/js/" + name + ".")));
    })()"#).await?;
    Ok(evidence == true)
}

/// The site and the posting's number.
fn posting(address: &str) -> Option<(&str, &str)> {
    let (host, pid) = posting_on_any_site(address)?;
    let site = (host.ends_with(".eightfold.ai") && host != "app.eightfold.ai")
        || matches!(
            host,
            "apply.careers.microsoft.com" | "explore.jobs.netflix.net" | "careers.qualcomm.com"
        );
    site.then_some((host, pid))
}

/// The site and the posting's number, on a site of any name. An employer may send its
/// `eightfold.ai` address on to its own, such as `careers.example.com`, with the same paths.
pub(crate) fn posting_on_any_site(address: &str) -> Option<(&str, &str)> {
    let rest = address.strip_prefix("https://")?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
    {
        return None;
    }
    let path = path.split('#').next()?;
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let pid = match path.strip_prefix("careers/job/") {
        Some(rest) => query_pid(query, rest.split('/').next())?,
        None if matches!(path, "careers" | "careers/" | "careers/apply" | "careers/apply/") => query_pid(query, None)?,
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
    let navigated = !address.contains("/careers/apply");
    if navigated {
        page.navigate(&form).await.map_err(during("opening the application"))?;
    }
    let mut shown = screen(page).await?;
    // A page keeps its sign-in after the user signed in in another tab on the site, and a page
    // that signed in without loading again can keep it too. Only a fresh load shows the form.
    if matches!(shown, Screen::SignIn) && !navigated {
        page.navigate(&form)
            .await
            .map_err(during("opening the application again after the sign-in"))?;
        shown = screen(page).await?;
    }
    let google = posting(&form).is_some_and(|(host, _)| answers.eightfold_google_sites.iter().any(|site| site == host));
    if google && matches!(shown, Screen::SignIn) {
        shown = google_sign_in(
            page,
            &form,
            answers.eightfold_google_account.as_deref(),
            answers.handed_back,
        )
        .await?;
    }
    match shown {
        Screen::Form => {}
        Screen::SignIn => return Err(sign_in_needed()),
        Screen::Closed => return Err(FillError::Closed),
    }
    if google {
        let email = page
            .evaluate("document.getElementById('Contact_Information_email')?.value?.trim() || ''")
            .await
            .map_err(during("checking the signed-in email"))?;
        if email
            .as_str()
            .is_some_and(|value| !value.is_empty() && !value.eq_ignore_ascii_case(answers.email.trim()))
        {
            return Err(FillError::SignIn(
                "Eightfold shows a different email. Check the signed-in account before continuing.".into(),
            ));
        }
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

    let eightfold = Eightfold {
        controls: Mutex::new(HashMap::new()),
        notes: Mutex::new(Vec::new()),
    };
    let mut whole = Report {
        outcomes: Vec::new(),
        model_problem: None,
        first_try_failures: Vec::new(),
        note: None,
        end: End::Page,
    };
    // An account offers the resume it kept, which can be an old one under the same name.
    let replace_saved = answers.resume.is_file()
        && page
            .evaluate(&format!(
                "{SENT_RESUME} !== {}",
                quoted(&resume_version(&answers.resume))
            ))
            .await
            .map_err(during("checking which resume the form holds"))?
            == true;
    let mut done: HashSet<String> = HashSet::new();
    // The questions in the order the fill took them, each with what happened to it last.
    let mut taken: Vec<(String, Outcome)> = Vec::new();
    let mut tried_again: HashSet<String> = HashSet::new();
    let mut rounds = 0;
    let mut quiet_since: Option<Instant> = None;
    let mut watch_until: Option<Instant> = None;
    let mut refills: HashMap<String, u32> = HashMap::new();
    let mut taken_again: HashSet<String> = HashSet::new();
    loop {
        let seen = page.evaluate(READ).await.map_err(during("reading the form"))?;
        let mut seen: Vec<Seen> = Vec::deserialize(seen)
            .map_err(|error| FillError::UnexpectedForm(format!("the form's fields could not be read: {error}")))?;
        for field in seen.iter_mut().filter(|field| field.saved && replace_saved) {
            field.held = done.contains(&field.path);
        }
        // A late resume read empties what was typed. An answer that went in and is gone from the
        // form goes in again. A box that holds anything, even something else, stays as it is: it
        // may be what the user typed.
        for field in &seen {
            let went_in = taken
                .iter()
                .any(|(path, outcome)| *path == field.path && matches!(outcome.result, FieldResult::Filled { .. }));
            let tries = refills.entry(field.path.clone()).or_default();
            if watch_until.is_some()
                && went_in
                && !field.held
                && !field.waiting
                && refillable(&field.control)
                && *tries < MOST_REFILLS
            {
                *tries += 1;
                done.remove(&field.path);
            }
        }
        // The answer stays the one on show, which may be the user's. Only the site's old error goes.
        // A resume still to go in can change the lists, so they wait for it.
        let resume_open = seen
            .iter()
            .any(|seen| seen.control == "resume" && !seen.held && !done.contains(&seen.path));
        if let Some(field) = seen
            .iter()
            .find(|seen| seen.rejected && !seen.waiting && !resume_open && !taken_again.contains(&seen.path))
        {
            taken_again.insert(field.path.clone());
            eightfold
                .accept_agreement(page)
                .await
                .map_err(during("accepting the privacy agreement"))?;
            match take_again(page, &field.path).await {
                Ok(()) => {}
                Err(Problem::Page(error)) if error.ends_the_work() => {
                    return Err(during("getting the site to check a list again")(error));
                }
                Err(problem) => whole.add_first_try_failures(vec![FirstTryFailure {
                    title: field.title.clone(),
                    problem: problem.to_string(),
                }]),
            }
            continue;
        }
        let waiting = seen
            .iter()
            .filter(|seen| seen.waiting && !done.contains(&seen.path))
            .count();
        let new = to_fill(seen, &done);
        if new.is_empty() {
            // Nothing to fill yet. A question may still show, a disabled control may still open,
            // or the resume may still be read, so the form is read again for a while.
            let since = *quiet_since.get_or_insert_with(Instant::now);
            let wait = if waiting > 0 { ENABLE_WAIT } else { LATE_WAIT };
            if since.elapsed() >= wait && watch_until.is_none_or(|until| Instant::now() >= until) {
                break;
            }
            tokio::time::sleep(LOOK_GAP).await;
            continue;
        }
        quiet_since = None;
        rounds += 1;
        if rounds > MOST_ROUNDS {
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
        whole.add_first_try_failures(report.first_try_failures);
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
            watch_until = Some(Instant::now() + RESUME_WATCH);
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

// Only the Google account chooser may select an identity. Leave consent and challenges alone.
const GOOGLE_CHOOSER: &str = r#"location.origin === 'https://accounts.google.com' &&
    /^\/(?:v\d+\/)?(?:signin\/(?:oauth\/)?)?(?:accountchooser|chooseaccount)\/?$/i.test(location.pathname)"#;

async fn choose_google_account(page: &Page, account: &str) -> Result<(), FillError> {
    let row = Locator::script(
        "saved Google account",
        format!(
            r#"(() => {{
        if (!({GOOGLE_CHOOSER})) return null;
        const email = {}.toLowerCase();
        const matches = new Set();
        for (const el of document.querySelectorAll('[data-identifier], [data-email]')) {{
            if (!el.getClientRects().length || getComputedStyle(el).visibility !== 'visible') continue;
            const ids = [el.dataset.identifier, el.dataset.email].filter(Boolean);
            if (!ids.length || !ids.every(id => id.trim().toLowerCase() === email)) continue;
            const row = el.closest('[role=link], [role=button], button, a') || el;
            if (row.closest('[aria-disabled=true], [disabled], [inert]')) continue;
            matches.add(row);
        }}
        return matches.size === 1 ? [...matches][0] : null;
    }})()"#,
            quoted(account)
        ),
    );
    let deadline = Instant::now() + Duration::from_secs(4);
    let status = format!(
        "!({GOOGLE_CHOOSER}) ? 'away' : ({}) ? 'found' : 'waiting'",
        row.as_script()
    );
    loop {
        match page.evaluate(&status).await.ok().as_ref().and_then(|v| v.as_str()) {
            Some("waiting") if Instant::now() < deadline => tokio::time::sleep(LOOK_GAP).await,
            Some("found") => return page.click(&row).await.map_err(|_| sign_in_needed()),
            Some("away") => return Ok(()),
            _ => {
                return Err(FillError::SignIn(
                    "Select your Google account. Maverick could not identify one matching account.".into(),
                ));
            }
        }
    }
}

const GOOGLE_RETURN: &str =
    "location.origin === 'https://accounts.google.com' && location.pathname === '/signin/oauth/id'";

async fn continue_google_sign_in(page: &Page, account: &str) -> Result<(), FillError> {
    let button = Locator::script(
        "Continue signing back in to Eightfold",
        format!(
            r#"(() => {{
        if (!({GOOGLE_RETURN})) return null;
        const text = document.body.innerText.toLowerCase();
        const heading = [...document.querySelectorAll('h1, [role=heading]')].some(el =>
            el.getClientRects().length && /^you['’]re signing back in to eightfold\.ai$/i.test(el.innerText.trim()));
        if (!heading || /access to|wants |permissions?|allow |will share|additional access|agree to|verify your/i.test(text)) return null;
        const emails = text.match(/[a-z0-9._%+\-]+@[a-z0-9.\-]+/g) || [];
        if (!emails.length || emails.some(email => email !== {}.toLowerCase())) return null;
        const buttons = [...document.querySelectorAll('button,[role=button]')].filter(el =>
            el.getClientRects().length && el.innerText.trim() === 'Continue' && !el.disabled && el.getAttribute('aria-disabled') !== 'true');
        return buttons.length === 1 ? buttons[0] : null;
    }})()"#,
            quoted(account)
        ),
    );
    page.click(&button)
        .await
        .map_err(|_| FillError::SignIn("Check Google's sign-in prompt and account before continuing.".into()))
}

async fn google_sign_in(
    page: &Page,
    form: &str,
    account: Option<&str>,
    handed_back: bool,
) -> Result<Screen, FillError> {
    let (host, pid) = posting(form).ok_or_else(sign_in_needed)?;
    let key = quoted(&format!("maverick.google.{pid}"));
    let eligible = format!(
        r#"location.origin === {} && /^\/careers\/apply\/?$/.test(location.pathname)
        && new URLSearchParams(location.search).getAll('pid').join(',') === {}"#,
        quoted(&format!("https://{host}")),
        quoted(pid)
    );
    let button = Locator::script(
        "Google sign-in",
        format!(
            r#"(() => {{
        if (!({eligible}) || ({LOOK}) !== "sign-in") return null;
        const buttons = [...document.querySelectorAll('button, a, [role=button]')].filter(el =>
            el.getClientRects().length && !el.disabled && el.getAttribute('aria-disabled') !== 'true' &&
            /^(?:sign in (?:using|with)|continue with) Google$/i.test((el.innerText || el.getAttribute('aria-label') || '').trim().replace(/\s+/g,' ')));
        return buttons.length === 1 ? buttons[0] : null;
    }})()"#
        ),
    );
    // Only an explicit handback can start a second sign-in after the first window closed.
    let claim = format!(
        r#"(() => {{
        const previous = sessionStorage.getItem({key});
        if (!({}) || (previous && !({handed_back} && previous === 'started'))) return false;
        sessionStorage.setItem({key}, previous ? 'retried' : 'started');
        return true;
    }})()"#,
        button.as_script()
    );
    let mut before = page.tab_ids();
    if page.evaluate(&claim).await.ok() != Some(serde_json::Value::Bool(true)) {
        return Ok(Screen::SignIn);
    }
    page.click(&button).await.map_err(|_| sign_in_needed())?;
    let deadline = Instant::now() + SCREEN_WAIT;
    let check =
        format!("({eligible}) ? ({LOOK}) : ({GOOGLE_CHOOSER}) ? 'chooser' : ({GOOGLE_RETURN}) ? 'return' : 'away'");
    let mut selected = false;
    let mut continued = false;
    let mut redirect_until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        tokio::time::sleep(LOOK_GAP).await;
        let Ok(state) = page.evaluate(&check).await else {
            continue;
        };
        match state.as_str() {
            Some("form") => return Ok(Screen::Form),
            Some("closed") => return Ok(Screen::Closed),
            Some("return") if !continued => {
                continue_google_sign_in(page, account.ok_or_else(sign_in_needed)?).await?;
                continued = true;
                redirect_until = Instant::now() + Duration::from_secs(5);
            }
            Some("chooser") if !selected && !continued => {
                choose_google_account(page, account.ok_or_else(sign_in_needed)?).await?;
                selected = true;
                redirect_until = Instant::now() + Duration::from_secs(5);
            }
            Some("away") if Instant::now() >= redirect_until => return Ok(Screen::SignIn),
            Some("sign-in") if !continued => {
                if let Some(account) = account
                    && let Some(popup) = page
                        .new_popup(&mut before, |url| {
                            url.strip_prefix("https://accounts.google.com/").is_some_and(|path| {
                                let route = path.split(['?', '#']).next().unwrap_or("").trim_end_matches('/');
                                route == "signin/oauth/id"
                                    || !selected
                                        && matches!(
                                            route.rsplit('/').next().unwrap_or("").to_ascii_lowercase().as_str(),
                                            "chooseaccount" | "accountchooser"
                                        )
                            })
                        })
                        .await
                {
                    let picked = if popup.evaluate(GOOGLE_RETURN).await.is_ok_and(|v| v == true) {
                        continued = true;
                        continue_google_sign_in(&popup, account).await
                    } else if !selected {
                        selected = true;
                        choose_google_account(&popup, account).await
                    } else {
                        Ok(())
                    };
                    let _ = popup.detach().await;
                    picked?;
                }
            }
            _ => {}
        }
    }
    Ok(Screen::SignIn)
}

fn sign_in_needed() -> FillError {
    FillError::SignIn(
        "Sign in to Eightfold in the application tab. Maverick continues when the site returns to this posting. \
         If the form opens in place, click Let Maverick finish."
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

/// Says what the application shows. The form comes before a button to sign in: a signed-in page
/// can still offer one, as to link a profile, and only the words that the application needs a
/// signed-in account outrank the form.
const LOOK: &str = r#"(() => {
    const shown = (el) => el.getClientRects().length > 0;
    const text = document.body?.innerText ?? "";
    if (/need to be logged.in to apply/i.test(text)) return "sign-in";
    if (/no longer (available|accepting)|is not valid\. please select a different position|job .* not found/i.test(text)) return "closed";
    if ([...document.querySelectorAll('label[id$="_label"], legend[id$="_legend"]')].some(shown)) return "form";
    const buttons = [...document.querySelectorAll('button, a, [role=button]')].filter(shown);
    if (buttons.some(button => /^(sign in (using|with) |continue with Google$)/i.test((button.innerText || button.getAttribute('aria-label') || '').trim()))) return "sign-in";
    return "waiting";
})()"#;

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

/// Fetches the questions, and keeps them on the page for `READ`. Also fetches the job description
/// for the model.
///
/// A tab can retain requests from before sign-in or from a different posting.
const QUESTIONS: &str = r#"(async () => {
    const pid = new URLSearchParams(location.search).get("pid");
    const newest = performance.getEntriesByType("resource").map(entry => entry.name).reverse().find(name => {
        if (!name.startsWith(location.origin + "/")) return false;
        const url = new URL(name);
        return url.pathname === "/api/application/v2/questions" && url.searchParams.get("pids") === pid;
    });
    const byTheSession = (address) => {
        const url = new URL(address, location.href);
        url.searchParams.delete("user_mode");
        return url.pathname + url.search;
    };
    let domain = "";
    try { domain = JSON.parse(document.getElementById("pcsx-data")?.textContent ?? "{}").domain ?? ""; } catch {}
    const plain = `/api/application/v2/questions?domain=${encodeURIComponent(domain)}&pids=${pid}`;
    const addresses = [...new Set([
        newest?.includes("user_mode=logged_out_candidate") ? null : newest,
        newest && byTheSession(newest),
        plain,
        `${plain}&user_mode=logged_out_candidate`,
    ].filter(Boolean))];
    let first = null;
    let found = null;
    for (const address of addresses) {
        let status = 0, message = "", body = {};
        try {
            const reply = await fetch(address, { credentials: "include" });
            try { body = await reply.json(); } catch {}
            status = Number(body.status ?? reply.status);
            message = String(body.error?.message || body.data?.message || "");
        } catch (error) {
            message = String(error);
        }
        if (status === 200 && Array.isArray(body.data?.fields)) { found = body; break; }
        if (status === 200) { status = 502; message = "Eightfold returned no questions."; }
        first ??= { status, message };
    }
    if (!found) return first;
    window.__maverickQuestions = found.data?.fields ?? [];
    const position = (found.data?.positions ?? [])[0] ?? {};
    const places = (position.locations ?? []).join("; ");
    const job = [position.name, places].filter(Boolean).join(", ");
    let description = "";
    try {
        const posting = await fetch(`/api/apply/v2/jobs/${pid}`, { credentials: "include" });
        if (posting.ok) description = (await posting.json()).job_description ?? "";
    } catch {}
    return { status: 200, message: "", job, description };
})()"#;

/// One question on screen, as the page script reads it.
#[derive(Debug, Deserialize, PartialEq)]
struct Seen {
    /// The id of the question's control in the page, which its label names.
    path: String,
    /// The question's id in Eightfold's reply, or empty when the reply has none for it.
    #[serde(default)]
    id: String,
    /// `resume`, `file`, `text`, `textarea`, `phone`, `date`, `radios`, `select`, `multiselect`,
    /// `checks`, `check`,
    /// or what else the page shows.
    control: String,
    title: String,
    required: bool,
    held: bool,
    /// True for a list that shows an answer the site marks as wrong.
    #[serde(default)]
    rejected: bool,
    /// True for a resume that the signed-in account may have kept from an earlier application.
    #[serde(default)]
    saved: bool,
    /// True while the control is disabled, as the state is until the country is chosen.
    #[serde(default)]
    waiting: bool,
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
        const off = (el) => !!el && (el.disabled === true || el.getAttribute("aria-disabled") === "true");
        const box_input = control?.matches?.("input, textarea") ? control : control?.querySelector?.('input[role="combobox"], input, textarea');
        const base = { path, id: String(question?.questionId ?? ""), title, required, waiting: off(control) || off(box_input), options: [] };
        const file = box.querySelector('input[type="file"]');
        if (type === "resumeUpload" || (file && /^resume_/i.test(path))) {
            // Signed-in sites can show a saved resume only in the closed dropdown's value.
            const picker = box.querySelector('input[role="combobox"]');
            const held = picker ? picker.getAttribute("aria-expanded") === "false" &&
                picker.getAttribute("aria-invalid") !== "true" && /\.(pdf|docx?)$/i.test(picker.value.trim())
                : /\.(pdf|docx?)\b/i.test(box.innerText);
            out.push({ ...base, control: "resume", held, saved: held && !!picker });
        } else if (file) {
            out.push({ ...base, control: "file", held: false });
        } else if (control?.getAttribute("role") === "radiogroup") {
            const radios = [...control.querySelectorAll('input[type="radio"]')];
            out.push({ ...base, control: "radios", held: radios.some((radio) => radio.checked), options: radios.map(labelFor) });
        } else if (control?.querySelector('input[role="combobox"]')) {
            const options = optionsOf(question);
            const input = control.querySelector('input[role="combobox"]');
            out.push({
                ...base,
                control: !options?.length ? "search"
                    : /select-wrapper-multiple/.test(control.className) ? "multiselect" : "select",
                rejected: input.value.trim() !== "" && input.getAttribute("aria-invalid") === "true",
                held: input.value.trim() !== "" ||
                    !!control.querySelector('[id^="selectPill"] button[aria-label^="Remove "]'),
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

/// The controls to fill that are not in `done`. An optional box for a phone extension stays empty:
/// the user has a phone number without one, and the phone number would fill it.
fn to_fill(seen: Vec<Seen>, done: &HashSet<String>) -> Vec<Seen> {
    seen.into_iter()
        .filter(|seen| {
            !done.contains(&seen.path) && !seen.waiting && (seen.required || !asks_for_extension(&seen.title))
        })
        .collect()
}

/// True for a control whose answer a late resume read can wipe, and that is empty when it holds
/// nothing. A tick box is not one: it holds nothing when the answer was no.
fn refillable(control: &str) -> bool {
    matches!(
        control,
        "text" | "textarea" | "phone" | "date" | "select" | "multiselect" | "search" | "radios"
    )
}

/// One field for each control, in the same order, so that each outcome belongs to its control.
fn fields(seen: &[Seen]) -> Vec<Field> {
    seen.iter()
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
        "checks" | "multiselect" => Kind::Choices { options: options() },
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
    /// The control of each question the fill has read, by its id in the page.
    controls: Mutex<HashMap<String, String>>,
    /// What the user should know about the fill, such as an agreement Maverick accepted.
    notes: Mutex<Vec<String>>,
}

impl Enter for Eightfold {
    async fn enter(&self, page: &Page, field: &Field, answer: &Answer) -> Result<String, Problem> {
        match self.enter_once(page, field, answer).await {
            // The privacy agreement can come up between two answers.
            Err(Problem::Page(PageError::Covered { .. })) if self.accept_agreement(page).await? => {
                self.enter_once(page, field, answer).await
            }
            entered => entered,
        }
    }
}

/// How often Maverick clicks an agreement that stays on screen.
const AGREEMENT_TRIES: usize = 4;
const AGREED: &str = "Maverick accepted the site's privacy agreement for the resume.";

impl Eightfold {
    async fn enter_once(&self, page: &Page, field: &Field, answer: &Answer) -> Result<String, Problem> {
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
                    choose(page, path, &control, option).await?;
                }
                Ok(wanted.join(", "))
            }
        }
    }

    /// Accepts the privacy agreement when it is on screen, and says whether it did. On live forms it came up after the uploaded file already showed, and then every
    /// click on the form met it.
    async fn accept_agreement(&self, page: &Page) -> Result<bool, PageError> {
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
        let mut accepted = false;
        for _ in 0..AGREEMENT_TRIES {
            let asks = page.evaluate(&format!("!!({})", button.as_script())).await? == true;
            if !asks {
                break;
            }
            match page.click(&button).await {
                Ok(()) => {
                    accepted = true;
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
        Ok(accepted)
    }

    /// Uploads the resume. Eightfold then asks to accept its privacy agreement before it reads
    /// the resume.
    async fn upload_resume(&self, page: &Page, path: &str, file: &std::path::Path) -> Result<String, Problem> {
        let name = file_name(file);
        // The list can show a saved resume of the same name all along, so only the site's answer
        // to the upload says that this one is in.
        let same_name = shows_file(page, path, &name).await?;
        page.evaluate(WATCH_UPLOADS).await?;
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
            let taken = page.evaluate("window.__maverickUploaded").await?;
            if taken == false {
                return Err(Problem::Mismatch("Eightfold did not take the resume"));
            }
            let uploaded = !same_name || taken == true;
            if !asks && uploaded && shows_file(page, path, &name).await? {
                let sent = format!("{SENT_RESUME} = {}", quoted(&resume_version(file)));
                page.evaluate(&sent).await?;
                return Ok(name);
            }
            if asks {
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

/// Where a tab keeps which resume Maverick put in its form, so that a later fill leaves it alone.
const SENT_RESUME: &str = r#"sessionStorage["maverick.resume." + new URLSearchParams(location.search).get("pid")]"#;

/// Notes whether the site took an upload, once it answers.
const WATCH_UPLOADS: &str = r#"(() => {
    window.__maverickUploaded = null;
    window.__maverickUploads?.disconnect();
    window.__maverickUploads = new PerformanceObserver((list) => {
        const upload = list.getEntries().find((entry) => /\/resume_upload\b/.test(entry.name));
        if (upload) window.__maverickUploaded = upload.responseStatus >= 200 && upload.responseStatus < 300;
    });
    window.__maverickUploads.observe({ type: "resource" });
})()"#;

/// Tells one version of a resume file from the next.
fn resume_version(file: &std::path::Path) -> String {
    let (size, changed) = std::fs::metadata(file)
        .map(|found| (found.len(), found.modified().ok()))
        .unwrap_or_default();
    format!("{} {size} {changed:?}", file.display())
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
    let shows = format!(
        r#"((box, name) => {{
            const picker = box?.querySelector('input[role="combobox"]');
            return picker ? picker.getAttribute("aria-expanded") === "false" &&
                picker.getAttribute("aria-invalid") !== "true" && picker.value.trim() === name
                : (box?.innerText ?? '').includes(name);
        }})({}, {})"#,
        question_box(path),
        quoted(name)
    );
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

/// Reads the calling code out of the name of a country, such as 1268 from "(+1 268) Antigua and Barbuda".
const CALLING_CODE: &str = r"((name) => (name.match(/\+([\d\s-]+)/)?.[1] ?? '').replace(/\D/g, ''))";

/// Types the number without the country code, which the list beside it holds.
async fn enter_phone(page: &Page, path: &str, number: &str) -> Result<String, Problem> {
    let digits: String = number.chars().filter(char::is_ascii_digit).collect();
    let code_path = format!("{path}-country-code");
    let code_input = list_input(&code_path);
    let code = format!("({CALLING_CODE})(({})?.value ?? '')", code_input.as_script());
    let international = number.trim_start().starts_with('+') || (digits.len() == 11 && digits.starts_with('1'));
    let mut prefix = String::new();
    if international && page.evaluate(&format!("!!({})", code_input.as_script())).await? == true {
        prefix = page.evaluate(&code).await?.as_str().unwrap_or_default().to_owned();
        if prefix.is_empty() || !digits.starts_with(&prefix) {
            pick(page, &code_path, &digits).await?;
            prefix = page.evaluate(&code).await?.as_str().unwrap_or_default().to_owned();
            if prefix.is_empty() || !digits.starts_with(&prefix) {
                return Err(Problem::Mismatch(
                    "the selected country code does not match the phone number",
                ));
            }
        }
    } else if digits.len() == 11 && digits.starts_with('1') {
        prefix.push('1');
    }
    let national = &digits[prefix.len()..];
    if national.is_empty() {
        return Err(Problem::Mismatch("the phone number has no national digits"));
    }
    let input = by_id(path);
    page.fill(&input, national).await?;
    let value = format!("({})?.value ?? ''", input.as_script());
    let same = format!("({value}).replace(/\\D/g, '') === {}", quoted(national));
    let entered = settles(page, &same).await?;
    let shown = page.evaluate(&value).await?.as_str().unwrap_or_default().to_owned();
    if entered { Ok(shown) } else { Err(Problem::Shows(shown)) }
}

async fn choose(page: &Page, path: &str, control: &str, wanted: &str) -> Result<String, Problem> {
    match control {
        "select" | "multiselect" | "search" => pick(page, path, wanted).await,
        _ => {
            tick_option(page, path, wanted).await?;
            Ok(wanted.to_owned())
        }
    }
}

fn list_input(path: &str) -> Locator {
    Locator::script(
        format!("the list {path}"),
        format!(
            r#"document.getElementById({})?.querySelector('input[role="combobox"]') ?? null"#,
            quoted(path)
        ),
    )
}

/// Picks an option from a drop-down list. The option is the one the list spells as `wanted`,
/// or else the longest one that `wanted` starts with, or that starts with `wanted`, such as
/// "United States" for "United States of America".
async fn pick(page: &Page, path: &str, wanted: &str) -> Result<String, Problem> {
    let input = list_input(path);
    let list = format!(
        r#"(() => {{
            const input = {};
            const list = input && document.getElementById(input.getAttribute("aria-controls"));
            return list ? [...list.querySelectorAll('[role="option"]')] : null;
        }})()"#,
        input.as_script()
    );
    let clean = r#"((text) => (text ?? "").replace(/\s+/g, " ").trim())"#;
    let pill = |option: &str| {
        format!(
            r#"[...(document.getElementById({})?.querySelectorAll('[id^="selectPill"] button[aria-label]') ?? [])]
            .some(button => {clean}(button.getAttribute('aria-label')) === 'Remove ' + {})"#,
            quoted(path),
            quoted(option)
        )
    };
    let shows = |option: &str| {
        format!(
            "({clean}(({})?.value) === {} || {})",
            input.as_script(),
            quoted(option),
            pill(option)
        )
    };
    if page.evaluate(&pill(wanted)).await? == true {
        return Ok(wanted.to_owned());
    }
    let has_options = format!("(({list}) ?? []).length > 0");
    let choice = |wanted: &str| {
        format!(
            r#"(() => {{
                const clean = {clean};
                const norm = (text) => clean(text).toLowerCase();
                const wanted = norm({wanted});
                const names = (({list}) ?? []).map((option) => clean(option.title || option.textContent));
                if ({phone_code}) {{
                    const code = {CALLING_CODE};
                    const matches = names.filter(name => code(name) && wanted.startsWith(code(name)));
                    const longest = Math.max(...matches.map(name => code(name).length));
                    const same = matches.filter(name => code(name).length === longest);
                    // Several countries share +1. Eightfold stores just the calling code.
                    return same.find(name => /\(\+1\) United States( of America)?$/i.test(name)) ?? same[0] ?? null;
                }}
                const same = names.find((name) => norm(name) === wanted);
                if (same) return same;
                const near = names.filter((name) => name && (wanted.startsWith(norm(name)) || norm(name).startsWith(wanted)));
                near.sort((a, b) => b.length - a.length);
                return near[0] ?? null;
            }})()"#,
            wanted = quoted(wanted),
            phone_code = path.ends_with("-country-code"),
        )
    };
    page.click(&input).await?;
    page.press(TOUCH).await?;
    // A list that loads its options from a query shows none until something is typed, and then
    // only the names that hold what was typed. So when the list shows no option like the
    // answer, the answer is typed into it, whole and then by its first word, then by its start.
    let mut opened = settles(page, &has_options).await?;
    let mut queries: Vec<String> = Vec::new();
    if !path.ends_with("-country-code") {
        let first = wanted.split_whitespace().next().unwrap_or_default();
        let start: String = wanted.chars().take(3).collect();
        for query in [wanted, first, start.as_str()] {
            if !query.is_empty() && !queries.iter().any(|known| known == query) {
                queries.push(query.to_owned());
            }
        }
    }
    let mut queries = queries.into_iter();
    let mut typed = false;
    let chosen = loop {
        if opened {
            let chosen = page.evaluate(&choice(wanted)).await?;
            if let Some(chosen) = chosen.as_str() {
                break Some(chosen.to_owned());
            }
        }
        let Some(query) = queries.next() else { break None };
        typed = true;
        page.fill(&input, &query).await?;
        opened = settles(page, &has_options).await?;
    };
    let Some(chosen) = chosen else {
        if typed {
            // What was typed to search is not an answer.
            page.fill(&input, "").await?;
        }
        page.press(Key::Escape).await?;
        return Err(Problem::Mismatch(if opened {
            "the list has no such option"
        } else {
            "the list showed no options"
        }));
    };
    if !typed && page.evaluate(&shows(&chosen)).await? == true {
        page.press(Key::Escape).await?;
        return Ok(chosen);
    }
    click_option(page, &input, &chosen).await?;
    let closed = format!("({})?.getAttribute('aria-expanded') !== 'true'", input.as_script());
    settles(page, &shows(&chosen)).await?;
    // A list that takes several answers stays open for the next one.
    if page.evaluate(&format!("{} && !({closed})", pill(&chosen))).await? == true {
        page.press(Key::Escape).await?;
    }
    if !settles(page, &format!("{} && {closed}", shows(&chosen))).await? {
        return Err(Problem::Shows(text_shown(page, &input).await?));
    }
    // The site can keep an answer its list no longer shows. It then takes the pick for no change.
    if !settles(page, &unmarked(&input)).await? && text_shown(page, &input).await? == chosen {
        take_again(page, path).await?;
    }
    Ok(chosen)
}

/// The key that tells the site a list is in use. Without a key press, Eightfold's lists keep a
/// picked answer and never check it, so an older error stays. This one changes nothing by itself.
const TOUCH: Key = Key::ArrowUp;

fn unmarked(input: &Locator) -> String {
    format!("({})?.getAttribute('aria-invalid') !== 'true'", input.as_script())
}

/// Clicks an option of an open list. The list draws itself again while the page settles, so a
/// mouse click can land on the option next to this one. The option's own click does not move.
async fn click_option(page: &Page, input: &Locator, option: &str) -> Result<(), Problem> {
    let clicked = format!(
        r#"(() => {{
            const clean = (text) => (text ?? "").replace(/\s+/g, " ").trim();
            const input = {};
            const list = input && document.getElementById(input.getAttribute("aria-controls"));
            const option = [...(list?.querySelectorAll('[role="option"]') ?? [])]
                .find((option) => clean(option.title || option.textContent) === {});
            option?.click();
            return !!option;
        }})()"#,
        input.as_script(),
        quoted(option)
    );
    if settles(page, &clicked).await? {
        Ok(())
    } else {
        Err(Problem::Mismatch("the option went away before Maverick could pick it"))
    }
}

/// Gets the site to check the answer a list shows, when the site marks it as wrong. A click on the
/// option on show takes it back, and the next one picks it again.
async fn take_again(page: &Page, path: &str) -> Result<(), Problem> {
    let input = list_input(path);
    let shown = text_shown(page, &input).await?;
    for _ in 0..2 {
        page.click(&input).await?;
        page.press(TOUCH).await?;
        if let Err(problem) = click_option(page, &input, &shown).await {
            page.press(Key::Escape).await?;
            return Err(problem);
        }
        let closed = format!("({})?.getAttribute('aria-expanded') !== 'true'", input.as_script());
        settles(page, &closed).await?;
        if text_shown(page, &input).await? == shown && settles(page, &unmarked(&input)).await? {
            return Ok(());
        }
    }
    Err(Problem::Mismatch("the site still marks the answer as wrong"))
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
            "https://acme.eightfold.ai/careers/apply?pid=111&pid=222",
            "https://acme.eightfold.ai/careers/job/111?pid=222",
            "https://acme.eightfold.ai/careers/apply?x=1#pid=222",
            "https://app.eightfold.ai/careers/job/1",
            "https://eightfold.ai.example.com/careers/job/1",
            "https://careers.microsoft.com/careers/job/1",
            "http://acme.eightfold.ai/careers/job/1",
        ] {
            assert!(!is_posting(address), "{address}");
        }
    }

    #[test]
    fn branded_eightfold_sites_keep_their_own_host_and_posting() {
        for host in ["explore.jobs.netflix.net", "careers.qualcomm.com"] {
            let job = format!("https://{host}/careers/job/790000000001");
            let form = format!("https://{host}/careers/apply?pid=790000000001");
            assert_eq!(apply::System::of(&job), Some(apply::System::Eightfold));
            assert_eq!(form_address(&job), Some(form.clone()));
            assert_eq!(posting_address(&form), Some(job));
        }
        for host in [
            "sofi.com",
            "explore.jobs.netflix.net.example.com",
            "careers.qualcomm.com@evil.eightfold.ai",
        ] {
            assert!(!is_posting(&format!("https://{host}/careers/job/123")));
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
            rejected: false,
            saved: false,
            waiting: false,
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
        let asked = to_fill(
            vec![
                optional("Contact_Information_phone", "Phone Number"),
                optional("Contact_Information_ext", "Phone Extension"),
            ],
            &HashSet::new(),
        );
        let paths: Vec<_> = asked.iter().map(|seen| seen.path.as_str()).collect();
        assert_eq!(paths, ["Contact_Information_phone"]);
        // A required one stays, so that the form's own check does not surprise the user.
        let required = seen("Contact_Information_ext", "", "phone", "Phone Extension", &[]);
        assert_eq!(to_fill(vec![required], &HashSet::new()).len(), 1);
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
