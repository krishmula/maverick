//! Fills an application on an iCIMS career site step by step, and stops at the last step.
//!
//! An iCIMS site draws its pages in a frame of the same site, so every script here looks inside
//! that frame. The application lists its steps as "Step 1 of 3". Maverick fills each step,
//! presses that step's own button, and stops on the last one with its button unpressed.
//!
//! The button of any step can send the application, not only the last one's: a site lists
//! steps it then skips, and steps that come after the application is in, such as
//! "Assessments". So Maverick presses a step's button only for a posting it may submit, and
//! only while nothing in the form waits for the user. It says so when a press sent the
//! application.
//!
//! Every application is behind an account at the employer. Most sites keep it with iCIMS at
//! `login.icims.com`. Some keep logins of their own, and their first step asks for a new
//! password beside the profile. The user keeps one password for Workday and iCIMS, so Maverick
//! signs in, and makes a login, with the Workday sign-in in the Keychain.
//!
//! A step is read more than once. iCIMS reads an uploaded resume into the step's jobs and
//! schools and names their fields anew, and an answer can give another list its options.
//!
//! Seen on live sites in the user's browser: the email step, the sign-in, the passkey offer, a
//! new login on the employer's own site, the profile step with its jobs, schools and dates in
//! three parts, the lists that load their rows from the server, a step behind a hidden
//! hCaptcha, the last step, and one application that the button of its first step sent.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use jiff::civil::Date;
use serde::Deserialize;
use serde_json::Value;

use crate::answers::{
    Answer, Answers, Kind, Question, Role, School, SchoolPart, Unanswered, Work, WorkPart, name_follow_ups, spellings,
};
use crate::apply::{
    self, End, Enter, Field, FieldResult, FillError, Form, Outcome, Problem, Report, Sent, during, quoted, settles,
};
use crate::credentials::{Keychain, SignIn, SignIns};
use crate::page::{Locator, Page};
use crate::workday;

/// The Keychain item of the user's one password for Workday and iCIMS.
pub const SIGN_IN_SERVICE: &str = workday::SIGN_IN_SERVICE;

/// What iCIMS shows once an application went through. Not seen on a live site yet: the one
/// application Maverick saw go in led back to the posting's page, which `Screen::Applied` reads.
pub const SUBMITTED: &str = ".iCIMS_ConfirmationMessage, .iCIMS_Steps_Last.iCIMS_Steps_Completed";

/// How long a screen gets to change after Maverick acted on it.
const SCREEN_WAIT: Duration = Duration::from_secs(30);
const LOOK_GAP: Duration = Duration::from_millis(400);
/// How often in a row a screen must look the same before it counts.
const STEADY_LOOKS: u32 = 3;
/// The most screens one fill goes through: the posting, the email, the sign-in and the steps.
const MOST_SCREENS: usize = 14;
/// How often Maverick sends the email on the site's own sign-in step.
const EMAIL_TRIES: u32 = 2;
const LIST_WAIT: Duration = Duration::from_secs(8);
const UPLOAD_WAIT: Duration = Duration::from_secs(30);
/// The most looks one fill takes at a step. An answer can bring up fields the step did not show.
const MOST_LOOKS: usize = 4;
/// How many rows a list shows before it asks for a search to show the rest.
const LIST_PAGE: usize = 25;
/// How long iCIMS gets to read an uploaded resume and draw the step's entries anew.
const PARSE_WAIT: Duration = Duration::from_secs(20);
/// The document that holds the application: the frame's, or the tab's own when there is none.
const DOC: &str = r#"(document.getElementById("icims_content_iframe")?.contentDocument ?? document)"#;

/// True for an address on an iCIMS career site that names a posting.
pub fn is_posting(address: &str) -> bool {
    posting(address).is_some()
}

/// The posting's page, `https://<site>.icims.com/jobs/<id>/job`.
pub fn posting_address(address: &str) -> Option<String> {
    posting(address).map(|(host, id)| format!("https://{host}/jobs/{id}/job"))
}

/// The form opens from the posting's page: iCIMS accepts the apply link only with a code that
/// the posting's page makes for it.
pub fn form_address(address: &str) -> Option<String> {
    posting_address(address)
}

/// The site and the posting's number.
fn posting(address: &str) -> Option<(&str, &str)> {
    let rest = address.strip_prefix("https://")?;
    let (host, path) = rest.split_once('/')?;
    if !host.ends_with(".icims.com") || host == "login.icims.com" {
        return None;
    }
    let id = path.strip_prefix("jobs/")?.split(['/', '?', '#']).next()?;
    (!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())).then_some((host, id))
}

/// Fills the application in a tab on an iCIMS posting, or anywhere inside its application.
pub async fn fill(page: &Page, answers: &Answers) -> Result<Report, FillError> {
    fill_with(page, answers, &Keychain).await
}

/// `fill`, with the source of the sign-in chosen by the caller.
pub async fn fill_with(page: &Page, answers: &Answers, sign_ins: &impl SignIns) -> Result<Report, FillError> {
    fill_steps(page, answers, sign_ins, &AtomicBool::new(false)).await
}

pub(crate) async fn fill_steps(
    page: &Page,
    answers: &Answers,
    sign_ins: &impl SignIns,
    may_submit: &AtomicBool,
) -> Result<Report, FillError> {
    let mut whole = Report {
        outcomes: Vec::new(),
        model_problem: None,
        first_try_failures: Vec::new(),
        note: None,
        end: End::Review,
    };
    let mut job = Job::default();
    let mut notes: Vec<String> = Vec::new();
    let mut filled: Vec<String> = Vec::new();
    let mut tried = Tried::default();
    let mut last: Option<Screen> = None;
    whole.end = 'screens: {
        for _ in 0..MOST_SCREENS {
            let screen = settled(page, last.as_ref()).await?;
            last = Some(screen.clone());
            match screen {
                Screen::Posting {
                    apply,
                    title,
                    description,
                } => {
                    job = Job { title, description };
                    if std::mem::replace(&mut tried.apply, true) {
                        break 'screens stopped(
                            "the posting's page showed again after Maverick opened the application",
                        );
                    }
                    page.navigate(&apply).await.map_err(during("opening the application"))?;
                }
                Screen::Stale => {
                    break 'screens stopped(
                        "iCIMS refused the link to the application. Open the posting again in that tab, \
                         then click Let Maverick finish.",
                    );
                }
                Screen::Verify => {
                    return Err(FillError::SignIn(
                        "iCIMS sent a link to your email to check the address. Open that link, then click \
                         Let Maverick finish."
                            .into(),
                    ));
                }
                Screen::Email { consent } => {
                    // A site can show the email step once more after the first press. On a live
                    // site the second press went on to the application.
                    tried.email += 1;
                    if tried.email > EMAIL_TRIES {
                        break 'screens stopped("iCIMS asked for the email again");
                    }
                    let sign_in = sign_in(sign_ins).await?;
                    if !enter_email(page, &sign_in.account).await? {
                        break 'screens stopped("Check the agreements on the iCIMS sign-in page");
                    }
                    if consent > 0 && tried.email == 1 {
                        notes.push("Maverick accepted the site's privacy notice.".into());
                    }
                }
                Screen::Password => {
                    if std::mem::replace(&mut tried.password, true) {
                        return Err(FillError::SignIn(
                            "iCIMS refused your Workday password at sign-in. Sign in in that tab yourself, \
                             then click Let Maverick finish."
                                .into(),
                        ));
                    }
                    let sign_in = sign_in(sign_ins).await?;
                    type_password(page, &sign_in).await?;
                }
                Screen::NewAccount => {
                    if std::mem::replace(&mut tried.account, true) {
                        return Err(FillError::SignIn(
                            "iCIMS did not take the new account. Finish it in that tab, then click Let Maverick finish."
                                .into(),
                        ));
                    }
                    let sign_in = sign_in(sign_ins).await?;
                    type_password(page, &sign_in).await?;
                    notes.push(format!(
                        "Maverick created an iCIMS account for {} with your Workday password.",
                        sign_in.account
                    ));
                }
                Screen::Passkey => {
                    page.click(&Locator::css(
                        r#"button[value="snooze-enrollment"], button[value="refuse-add-device"]"#,
                    ))
                    .await
                    .map_err(during("declining iCIMS's offer of a passkey"))?;
                }
                Screen::Auth { says } => {
                    return Err(FillError::SignIn(format!(
                        "Maverick stopped at iCIMS's sign-in, which says {says:?}. Finish it in that tab, \
                         then click Let Maverick finish."
                    )));
                }
                Screen::Step { at, of, name } => {
                    if job.title.is_empty() {
                        job.title = heading(page).await?;
                    }
                    if holds_a_form_it_cannot_read(page).await? {
                        break 'screens stopped(&format!(
                            "\"{name}\" holds a form of the employer's own, which Maverick cannot fill yet. Fill \
                             it in the tab and press its button, then click Let Maverick finish"
                        ));
                    }
                    match new_login(page, sign_ins).await? {
                        Login::None => {}
                        Login::Made(account) => notes.push(format!(
                            "Maverick made a login on this site for {account} with your Workday password."
                        )),
                        Login::Refused(rules) => {
                            break 'screens stopped(&format!(
                                "\"{name}\" asks for a new password, and the site does not take your Workday \
                                 password. Its rule: {rules:?}. Type a password in the tab, then \
                                 click Let Maverick finish"
                            ));
                        }
                    }
                    let report = fill_step(page, answers, &job).await?;
                    whole.model_problem = whole.model_problem.or(report.model_problem);
                    whole.add_first_try_failures(report.first_try_failures);
                    let count =
                        |holds: fn(&Outcome) -> bool| report.outcomes.iter().filter(|outcome| holds(outcome)).count();
                    let failed = count(|outcome| matches!(outcome.result, FieldResult::Failed(_)));
                    let open = count(Outcome::is_open);
                    whole.outcomes.extend(report.outcomes);
                    filled.push(name.clone());
                    if at > 0 && at == of && failed == 0 && open == 0 {
                        break 'screens Ok(End::Review);
                    }
                    if failed > 0 {
                        break 'screens stopped(&format!(
                            "Maverick could not enter {failed} of its answers on \"{name}\". Fix them in the tab, \
                             then click Let Maverick finish"
                        ));
                    }
                    if open > 0 {
                        break 'screens stopped(&format!(
                            "\"{name}\" has {open} required question{} Maverick has no answer for",
                            if open == 1 { "" } else { "s" }
                        ));
                    }
                    // This press can send the application, so it needs all that a submit needs.
                    let left_to_you = format!(
                        "This step could send the iCIMS application, so Maverick left the button of \
                         \"{name}\" to you. Press it, then click Let Maverick finish"
                    );
                    if let Some(held) = whole.held_for_the_user() {
                        break 'screens stopped(&format!("{held} {left_to_you}"));
                    }
                    if !may_submit.load(Ordering::SeqCst) {
                        break 'screens stopped(&format!("Maverick filled \"{name}\". {left_to_you}"));
                    }
                    let before = crate::generic::scan_page(page).await?;
                    for attempt in 0..2 {
                        if !page
                            .click_if(&step_button(Some(at)), || may_submit.load(Ordering::SeqCst))
                            .await
                            .map_err(during(format!("pressing the button at the foot of \"{name}\"")))?
                        {
                            break 'screens stopped("Approval was withdrawn before continuing.");
                        }
                        match pressed(page, at).await? {
                            Pressed::Moved => break,
                            Pressed::Sent => break 'screens Ok(End::Sent),
                            Pressed::Refused(errors) => {
                                if attempt == 0
                                    && may_submit.load(Ordering::SeqCst)
                                    && crate::generic::repair(page, answers, &before, &mut whole).await?
                                {
                                    continue;
                                }
                                break 'screens stopped(&format!(
                                    "iCIMS did not take \"{name}\": {}",
                                    errors.join(" ")
                                ));
                            }
                        }
                    }
                }
                Screen::Loading => {
                    return Err(FillError::UnexpectedForm(
                        "the iCIMS page stayed empty for a minute".into(),
                    ));
                }
                Screen::Gone => return Err(FillError::Closed),
                Screen::Down => {
                    return Err(FillError::Busy(
                        "iCIMS is not answering for this site right now. Try this posting again later.".into(),
                    ));
                }
                Screen::Applied => {
                    break 'screens Ok(End::MaybeSent(
                        "iCIMS says that your application to this job is already in.".into(),
                    ));
                }
                Screen::Other { says } => {
                    return Err(FillError::UnexpectedForm(format!(
                        "the iCIMS page shows something Maverick does not know: {says:?}"
                    )));
                }
            }
        }
        stopped(&format!(
            "Maverick went through {MOST_SCREENS} screens without reaching the last step"
        ))
    }?;
    let pages = match filled.len() {
        0 => "It filled no step.".to_owned(),
        _ => format!("It filled: {}.", filled.join(", ")),
    };
    let review = match whole.end {
        End::Review => " It reached the last step.",
        End::Sent => " iCIMS confirmed submission.",
        _ => "",
    };
    notes.insert(0, format!("{pages}{review}"));
    whole.note = Some(notes.join(" "));
    Ok(whole)
}

/// Presses the button of the last step, which sends the application, and waits for iCIMS to
/// show that it is in.
///
/// It presses only on the last step, and only the one button that step shows. A press that
/// iCIMS does not confirm is left for the user to look at.
pub(crate) async fn submit(page: &Page, may_submit: &AtomicBool, rejected: &mut bool) -> Result<Sent, FillError> {
    let unconfirmed = |why: String| Ok(Sent::Unconfirmed(why));
    let Screen::Step { at, of, name } = settled(page, None).await? else {
        return unconfirmed("The tab is not on a step of the iCIMS application. Submit it in the tab yourself.".into());
    };
    if at == 0 || at != of {
        return unconfirmed(format!(
            "The iCIMS application is on \"{name}\", which is not its last step. Finish it in the tab yourself."
        ));
    }
    let shows_button = page
        .evaluate(&format!("!!({})", step_button(None).as_script()))
        .await
        .map_err(during("looking for the last step's button"))?;
    if shows_button != true {
        return unconfirmed(format!(
            "Maverick did not find one button at the foot of \"{name}\". Submit the application in the tab yourself."
        ));
    }
    if !page
        .click_if(&step_button(None), || may_submit.load(Ordering::SeqCst))
        .await
        .map_err(during(format!("pressing the button at the foot of \"{name}\"")))?
    {
        return unconfirmed("Approval was withdrawn before submission.".into());
    }
    match pressed(page, at).await? {
        Pressed::Sent => Ok(Sent::Confirmed),
        Pressed::Moved => unconfirmed(format!(
            "Maverick pressed the button of \"{name}\", and iCIMS went on to another step. Look at the tab before \
             you do anything else: the application may have gone through."
        )),
        Pressed::Refused(errors) => {
            *rejected = true;
            unconfirmed(format!(
                "Maverick pressed the button of \"{name}\", and iCIMS did not confirm the application: {}.",
                errors.join(" ")
            ))
        }
    }
}

fn stopped(why: &str) -> Result<End, FillError> {
    Ok(End::Stopped(format!("{why}.")))
}

/// What a fill already did once, so that it never does it twice.
#[derive(Default)]
struct Tried {
    apply: bool,
    email: u32,
    password: bool,
    account: bool,
}

#[derive(Default)]
struct Job {
    title: String,
    description: String,
}

async fn sign_in(sign_ins: &impl SignIns) -> Result<SignIn, FillError> {
    sign_ins
        .sign_in(SIGN_IN_SERVICE)
        .await
        .map_err(|problem| {
            FillError::SignIn(format!(
                "Maverick could not read your Workday sign-in from the Keychain, which iCIMS uses too: \
                 {problem}. Sign in to iCIMS in that tab yourself, then click Let Maverick finish."
            ))
        })?
        .ok_or(FillError::SignInNeeded {
            system: "iCIMS",
            service: SIGN_IN_SERVICE,
        })
}

/// What the tab shows.
#[derive(Clone, Debug, PartialEq)]
enum Screen {
    /// The posting's page, with the link to its application.
    Posting {
        apply: String,
        title: String,
        description: String,
    },
    /// iCIMS refused a link to the application.
    Stale,
    /// The site sent a link to the user's email and waits for a click on it.
    Verify,
    /// The site asks for an email to sign in. `consent` counts the privacy boxes beside it.
    Email {
        consent: usize,
    },
    Password,
    NewAccount,
    /// iCIMS offers to keep a passkey.
    Passkey,
    /// Another screen of iCIMS's sign-in, such as a code sent by email.
    Auth {
        says: String,
    },
    /// A step of the application.
    Step {
        at: u32,
        of: u32,
        name: String,
    },
    Loading,
    /// The posting is closed: iCIMS says the job is not found, or it sent the browser to the
    /// company's own site.
    Gone,
    /// The site answers with an error of its own, such as "504 Gateway Timeout".
    Down,
    /// The posting's page, which says that the user's application is in.
    Applied,
    Other {
        says: String,
    },
}

const SCREEN: &str = r##"(() => {
    const text = (element) => (element?.innerText ?? element?.textContent ?? "").replace(/\s+/g, " ").trim();
    if (location.host === "login.icims.com") {
        const path = location.pathname;
        if (path.includes("enrollment")) return { screen: "passkey" };
        if (path.includes("/signup")) return { screen: "account" };
        if (document.querySelector('input[type="password"]')) return { screen: "password" };
        return { screen: "auth", says: text(document.querySelector("h1, h2, main") ?? document.body).slice(0, 200) };
    }
    // A page that did not load, as Chrome's own error page, is not the company's site.
    if (!/^https?:$/.test(location.protocol)) return { screen: "loading" };
    if (!location.hostname.endsWith(".icims.com")) return { screen: "gone" };
    const frame = document.getElementById("icims_content_iframe");
    const doc = frame?.contentDocument ?? document;
    if (!doc.body || doc.readyState === "loading") return { screen: "loading" };
    const body = text(doc.body);
    if (/unable to authenticate request/i.test(body)) return { screen: "stale" };
    if (/^50\d\b|the request could not be satisfied/i.test(body)) return { screen: "down" };
    if (/requested job could not be found|either does not exist or is no longer open/i.test(body)) return { screen: "gone" };
    if (/verify your email account with us by clicking on the link/i.test(body)) return { screen: "verify" };
    const current = text(doc.querySelector(".iCIMS_Steps_Current .iCIMS_Steps_Content, .iCIMS_Steps_Current"));
    const step = current.match(/Step\s+(\d+)\s+of\s+(\d+)\.?\s*(.*?)\s*(\(Current Step\))?$/i);
    if (step) {
        // A site's tests come after the application is in, so a step of them is not one of its own.
        const at = Number(step[1]);
        let of = Number(step[2]);
        const names = text(doc.querySelector(".iCIMS_Steps")).split(/Step\s+\d+\s+of\s+\d+\.?\s*/i).slice(1);
        while (names.length === Number(step[2]) && of > at && /^assessments?\b/i.test(names[of - 1])) of -= 1;
        return { screen: "step", at, of, name: step[3] };
    }
    if (/you are currently submitted to this job/i.test(body)) return { screen: "applied" };
    if (doc.querySelector("#email") && doc.querySelector("#enterEmailSubmitButton")) {
        const consent = [...doc.querySelectorAll('input[type="checkbox"]')].filter((box) => box.getClientRects().length > 0).length;
        return { screen: "email", consent };
    }
    const apply = doc.querySelector("a.iCIMS_ApplyOnlineButton");
    if (apply) {
        const content = doc.querySelector(".iCIMS_JobContent, .iCIMS_InfoMsg_Job") ?? doc.body;
        return {
            screen: "posting",
            apply: apply.href,
            title: text(doc.querySelector("h1")),
            description: text(content).slice(0, 20000),
        };
    }
    if (!frame && document.readyState !== "complete") return { screen: "loading" };
    if (frame && frame.contentDocument?.readyState !== "complete") return { screen: "loading" };
    // A frame starts as an empty page that already counts as complete, before the posting loads into it.
    if (frame && body === "") return { screen: "loading" };
    return { screen: "other", says: body.slice(0, 200) };
})()"##;

fn screen_in(seen: &Value) -> Screen {
    let text = |key: &str| seen[key].as_str().unwrap_or_default().to_owned();
    let number = |key: &str| {
        seen[key]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or_default()
    };
    match seen["screen"].as_str() {
        Some("posting") => Screen::Posting {
            apply: text("apply"),
            title: text("title"),
            description: text("description"),
        },
        Some("stale") => Screen::Stale,
        Some("verify") => Screen::Verify,
        Some("email") => Screen::Email {
            consent: seen["consent"].as_u64().unwrap_or_default() as usize,
        },
        Some("password") => Screen::Password,
        Some("account") => Screen::NewAccount,
        Some("passkey") => Screen::Passkey,
        Some("auth") => Screen::Auth { says: text("says") },
        Some("step") => Screen::Step {
            at: number("at"),
            of: number("of"),
            name: text("name"),
        },
        Some("gone") => Screen::Gone,
        Some("down") => Screen::Down,
        Some("applied") => Screen::Applied,
        Some("other") => Screen::Other { says: text("says") },
        _ => Screen::Loading,
    }
}

/// Waits until the tab shows something other than a loading page and `passing`, the same
/// `STEADY_LOOKS` times in a row. A screen that stays as `passing` comes back after the wait,
/// so the caller decides what a screen that did not change means.
async fn settled(page: &Page, passing: Option<&Screen>) -> Result<Screen, FillError> {
    let deadline = Instant::now() + SCREEN_WAIT;
    let (mut last, mut steady) = (None::<Screen>, 0);
    loop {
        let now = match page.evaluate(SCREEN).await {
            Ok(seen) => screen_in(&seen),
            Err(error) if error.ends_the_work() => return Err(during("waiting for the iCIMS page")(error)),
            // The tab is between two documents.
            Err(_) => Screen::Loading,
        };
        steady = if last.as_ref() == Some(&now) { steady + 1 } else { 1 };
        last = Some(now.clone());
        let new = Some(&now) != passing;
        if now != Screen::Loading && steady >= STEADY_LOOKS && (new || Instant::now() >= deadline) {
            return Ok(now);
        }
        if Instant::now() >= deadline + SCREEN_WAIT {
            return Ok(now);
        }
        tokio::time::sleep(LOOK_GAP).await;
    }
}

/// Types the email on the site's own sign-in step, ticks its privacy boxes and goes on.
async fn enter_email(page: &Page, email: &str) -> Result<bool, FillError> {
    let field = in_doc("the email field", "doc.querySelector('#email')");
    page.fill(&field, email).await.map_err(during("typing the email"))?;
    // A box beside the email field that is no consent, or that refuses one, is the user's.
    let boxes = format!(
        r#"const doc = {DOC};
        const boxes = [...doc.querySelectorAll('input[type="checkbox"]')]
            .filter(box => box.getClientRects().length > 0 && !box.checked);
        const labels = boxes.map(box => [...box.labels].map(label => label.innerText).join(' ').trim());"#
    );
    let labels = page
        .evaluate(&format!("(() => {{ {boxes} return labels; }})()"))
        .await
        .map_err(during("reading sign-in agreements"))?;
    let Some(list) = labels.as_array() else {
        return Ok(false);
    };
    if !list.iter().all(|label| {
        let question = Question {
            title: label.as_str().unwrap_or_default().to_owned(),
            kind: Kind::YesNo,
            role: None,
        };
        use crate::answers::Decision;
        let label = format!(" {} ", question.title.to_lowercase());
        let refuses = [" not ", "n't ", " opt out", " opt-out"]
            .iter()
            .any(|word| label.contains(word));
        match question.decision() {
            Some(Decision::Agree) => true,
            Some(Decision::Read) => !refuses,
            _ => false,
        }
    }) {
        return Ok(false);
    }
    let ticked = format!(
        "(() => {{ {boxes} if (JSON.stringify(labels) !== JSON.stringify({labels})) return false;
        boxes.forEach(box => box.click()); return boxes.every(box => box.checked); }})()"
    );
    if page
        .evaluate(&ticked)
        .await
        .map_err(during("accepting the privacy notice"))?
        != true
    {
        return Ok(false);
    }
    let button = in_doc(
        "the email step's button",
        "doc.querySelector('#enterEmailSubmitButton')",
    );
    page.click(&button).await.map_err(during("sending the email"))?;
    // The step greys its button out while it sends the email. On live sites with a hidden
    // captcha the first press after typing sent nothing, and a second press did.
    let sending = format!(
        "(() => {{ const button = ({DOC}).querySelector('#enterEmailSubmitButton'); return !button || button.disabled; }})()"
    );
    match settles(page, &sending).await {
        Ok(false) => page.click(&button).await.map_err(during("sending the email again")),
        // The tab is between two documents: the email went out.
        Ok(true) | Err(_) => Ok(()),
    }?;
    Ok(true)
}

/// Types the password into every password field on iCIMS's sign-in screen and presses its button.
async fn type_password(page: &Page, sign_in: &SignIn) -> Result<(), FillError> {
    let password = sign_in.password.reveal();
    let fields = page
        .evaluate(r#"[...document.querySelectorAll('input[type="password"]')].length"#)
        .await
        .map_err(during("reading iCIMS's sign-in"))?
        .as_u64()
        .unwrap_or_default();
    for index in 0..fields {
        let field = Locator::script(
            "a password field",
            format!("document.querySelectorAll('input[type=\"password\"]')[{index}]"),
        );
        // An error from here never holds the password: only the field's name goes into it.
        page.fill(&field, password)
            .await
            .map_err(during("typing the password"))?;
    }
    let username = Locator::css(r#"input[name="username"], input[name="email"]"#);
    if page
        .evaluate(&format!("({})?.value === ''", username.as_script()))
        .await
        == Ok(Value::Bool(true))
    {
        page.fill(&username, &sign_in.account)
            .await
            .map_err(during("typing the email"))?;
    }
    page.click(&Locator::css(
        r#"button[type="submit"][name="action"][value="default"], button[type="submit"][name="action"]"#,
    ))
    .await
    .map_err(during("pressing iCIMS's sign-in button"))
}

/// The job's title from the page's heading.
async fn heading(page: &Page) -> Result<String, FillError> {
    let title = page
        .evaluate(&format!("{DOC}.querySelector('h1')?.innerText.trim() ?? ''"))
        .await
        .map_err(during("reading the job's title"))?;
    Ok(title.as_str().unwrap_or_default().to_owned())
}

/// Recheck the step when locating the button. Without a step number only the last step qualifies.
pub(crate) fn step_button(expected: Option<u32>) -> Locator {
    let expected = expected.map_or_else(|| "state.of".to_owned(), |at| at.to_string());
    in_doc(
        "the step's button",
        &format!(
            r#"(() => {{
            const state = {SCREEN};
            if (state.screen !== "step" || state.at < 1 || state.at !== {expected} || state.at > state.of
                || doc.querySelector({submitted})) return null;
            const shown = [...doc.querySelectorAll('input[type="submit"], button[type="submit"]')]
                .filter((button) => button.getClientRects().length > 0 && !button.matches(':disabled, [aria-disabled="true"]')
                    && !/^(save|back|cancel|previous)$/i.test(button.name)
                    && !/finish later|save for later|^(back|cancel|previous)$/i.test((button.textContent || button.value).trim()));
            return shown.length === 1 ? shown[0] : null;
        }})()"#,
            submitted = quoted(SUBMITTED)
        ),
    )
}

/// What a press of a step's button led to.
enum Pressed {
    /// The application went on to a later step.
    Moved,
    /// The application is in: iCIMS left the steps and says so on the posting's page.
    Sent,
    /// The step stays, and this is what iCIMS says is wrong with it.
    Refused(Vec<String>),
}

/// Waits for what a press of the button of step `at` leads to.
///
/// A delay or a challenge does not prove a press failed. Never press a second time.
async fn pressed(page: &Page, at: u32) -> Result<Pressed, FillError> {
    let deadline = Instant::now() + SCREEN_WAIT;
    let look = format!(
        r#"(() => {{
            const doc = {DOC};
            const text = (element) => (element?.innerText ?? "").replace(/\s+/g, " ").trim();
            const current = text(doc.querySelector(".iCIMS_Steps_Current"));
            const step = Number(current.match(/Step\s+(\d+)\s+of/i)?.[1] ?? 0);
            const errors = [...doc.querySelectorAll(".iCIMS_ErrorMessage")]
                .filter((error) => !error.classList.contains("iCIMS_NoCookies") && error.getClientRects().length > 0)
                .map(text).filter((said) => said.length > 0);
            return {{
                step,
                errors: [...new Set(errors)].slice(0, 8),
                ready: doc.readyState === "complete",
                done: !!doc.querySelector({submitted}),
            }};
        }})()"#,
        submitted = quoted(SUBMITTED),
    );
    let (mut last, mut steady) = (None::<Value>, 0);
    while Instant::now() < deadline {
        tokio::time::sleep(LOOK_GAP).await;
        let seen = match page.evaluate(&look).await {
            Ok(seen) => seen,
            Err(error) if error.ends_the_work() => return Err(during("waiting for the next step")(error)),
            Err(_) => continue,
        };
        steady = if last.as_ref() == Some(&seen) { steady + 1 } else { 1 };
        last = Some(seen.clone());
        let errors: Vec<String> = serde_json::from_value(seen["errors"].clone()).unwrap_or_default();
        if steady >= STEADY_LOOKS
            && seen["ready"] == true
            && seen["done"] != true
            && seen["step"] == at
            && !errors.is_empty()
        {
            return Ok(Pressed::Refused(errors));
        }
        if steady >= STEADY_LOOKS && seen["done"] == true && seen["ready"] == true {
            return Ok(Pressed::Sent);
        }
        if steady >= STEADY_LOOKS
            && seen["step"].as_u64().is_some_and(|step| step > u64::from(at))
            && seen["ready"] == true
        {
            return Ok(Pressed::Moved);
        }
        // The steps are gone. On a live site that was the posting's page, saying the application is in.
        if steady >= STEADY_LOOKS && seen["step"] == 0 && seen["ready"] == true {
            match page.evaluate(SCREEN).await {
                Ok(screen) if screen_in(&screen) == Screen::Applied => return Ok(Pressed::Sent),
                Err(error) if error.ends_the_work() => return Err(during("waiting for the next step")(error)),
                _ => {}
            }
        }
    }
    // A page Maverick does not know, in place of the steps, is quoted for the user to judge.
    let says = match page.evaluate(SCREEN).await.map(|screen| screen_in(&screen)) {
        Ok(Screen::Other { says }) => format!(" The page says {says:?}."),
        _ => String::new(),
    };
    Ok(Pressed::Refused(vec![format!(
        "the page did not move on within {} seconds.{says} Look at the tab before you do anything else: the \
         application may have gone through",
        SCREEN_WAIT.as_secs()
    )]))
}

/// True when the step shows a form of the employer's own in a frame from another site. A
/// script in the application's page cannot look inside such a frame.
async fn holds_a_form_it_cannot_read(page: &Page) -> Result<bool, FillError> {
    let script = format!(
        r#"(() => {{
            const frame = ({DOC}).getElementById("icims_formFrame");
            return !!frame && frame.getClientRects().length > 0 && !frame.contentDocument;
        }})()"#
    );
    let held = page
        .evaluate(&script)
        .await
        .map_err(during("looking for a form in a frame"))?;
    Ok(held == true)
}

/// What Maverick did about a step that asks for a new login on the employer's own site.
enum Login {
    /// The step asks for none, or it holds one already.
    None,
    /// Maverick typed the user's password for this account.
    Made(String),
    /// The site does not take the user's password. The text is the site's rule for passwords.
    Refused(String),
}

/// The password fields a step shows, and the login name beside them.
fn login_fields() -> String {
    format!(
        r#"((doc) => {{
            const shown = (element) => element.getClientRects().length > 0;
            const passwords = [...doc.querySelectorAll('input[type="password"]')].filter(shown);
            const login = [...doc.querySelectorAll("input")].find((input) => /(^|\.)Login$/.test(input.name) && shown(input));
            return {{ passwords, login }};
        }})({DOC})"#
    )
}

/// Types the user's password into a step that makes a login on the employer's own site.
///
/// Some sites keep their own logins and not iCIMS's shared one. Their first step asks for a
/// password twice, beside the fields of the profile. On live sites a step without it went
/// nowhere, or came back with "Password: required".
async fn new_login(page: &Page, sign_ins: &impl SignIns) -> Result<Login, FillError> {
    let found = login_fields();
    let state = page
        .evaluate(&format!(
            "(({{ passwords, login }}) => ({{ empty: passwords.filter((field) => field.value === '').length, \
             count: passwords.length, names: login ? login.value === '' : false, \
             rules: passwords[0]?.title ?? '' }}))({found})"
        ))
        .await
        .map_err(during("looking for the step's password fields"))?;
    let count = state["count"].as_u64().unwrap_or_default();
    if state["empty"].as_u64().unwrap_or_default() == 0 {
        return Ok(Login::None);
    }
    let sign_in = sign_in(sign_ins).await?;
    if state["names"] == true {
        let login = Locator::script("the login name", format!("({found}).login"));
        page.fill(&login, &sign_in.account)
            .await
            .map_err(during("typing the login name"))?;
    }
    for index in 0..count {
        let field = Locator::script("a password field", format!("({found}).passwords[{index}]"));
        // An error from here never holds the password: only the field's name goes into it.
        page.fill(&field, sign_in.password.reveal())
            .await
            .map_err(during("typing the new password"))?;
    }
    // iCIMS marks a password that breaks the site's rule as soon as it is typed.
    let taken = format!(
        r#"((doc) => [...doc.querySelectorAll('[id$=".FailIndicator"]')]
            .every((mark) => mark.classList.contains("NoDisplay") || mark.getClientRects().length === 0))({DOC})"#
    );
    match settles(page, &taken)
        .await
        .map_err(during("reading the site's verdict on the password"))?
    {
        true => Ok(Login::Made(sign_in.account)),
        false => Ok(Login::Refused(state["rules"].as_str().unwrap_or_default().to_owned())),
    }
}

/// One control as the page script reads it.
#[derive(Debug, Default, Deserialize, PartialEq)]
struct Seen {
    id: String,
    /// `text`, `email`, `tel`, `textarea`, `select`, `list`, `search`, `check`, `checks`, `radios`,
    /// `file`, `date`, and `date3` for a date that the page asks for in three parts.
    control: String,
    title: String,
    required: bool,
    held: bool,
    #[serde(default)]
    options: Vec<String>,
    /// What the field holds. A date in three parts reads `YYYY-MM-DD`, with `00` for a part
    /// that is not set.
    #[serde(default)]
    value: String,
    /// The heading of the part of the step the field is in, such as `Work Experience`.
    #[serde(default)]
    section: String,
    /// The entry the field belongs to, such as `Work Experience (2)`. Empty outside an entry.
    #[serde(default)]
    entry: String,
    /// What else the entry holds, so that a title such as "City" says which job it is about.
    #[serde(default)]
    context: String,
}

/// Reads the step's fields. A list that loads its rows from the server is `list`, or `search`
/// when it is searched by typing. Check boxes and radio buttons that share a name are one field,
/// and so are the month, the day and the year of one date.
const READ: &str = r#"(() => {
    const doc = (document.getElementById("icims_content_iframe")?.contentDocument ?? document);
    const text = (element) => (element?.innerText ?? element?.textContent ?? "").replace(/\s+/g, " ").trim();
    const label = (element) => {
        const found = element.id && doc.querySelector(`label[for="${CSS.escape(element.id)}"]`);
        if (found) {
            const copy = found.cloneNode(true);
            copy.querySelectorAll(".Field_Required, .sr-only").forEach((part) => part.remove());
            const said = text(copy);
            if (said) return said;
        }
        const data = element.getAttribute("data-label");
        if (data && data !== element.id) return data;
        return element.getAttribute("aria-label") ?? "";
    };
    const shown = (element) => element.getClientRects().length > 0 && getComputedStyle(element).visibility !== "hidden";
    const placeholder = (said) => !said || /^(—\s*make a selection\s*—|please select.*|select one|no results)$/i.test(said);
    const named = (heading) => text(heading).replace(/\*?\s*required\.?$/i, "").trim();
    const sections = [...doc.querySelectorAll("h1, h2, h3, h4, .iCIMS_SubHeader")];
    const section = (element) => named(sections
        .filter((heading) => heading.compareDocumentPosition(element) & Node.DOCUMENT_POSITION_FOLLOWING).at(-1));
    const shownValue = (element) => element.tagName === "SELECT" ? text(element.selectedOptions[0]) : (element.value ?? "").trim();
    const isRequired = (element) => element.getAttribute("i_required") === "true" || element.required
        || element.getAttribute("aria-required") === "true" || element.classList.contains("iCIMS_Forms_RequiredField");
    // An entry is one job, one school, one phone or one address, in a box of its own.
    const place = (element) => {
        const group = element.closest("fieldset.iCIMS_CollectionGroup");
        const entry = group ? named(group.querySelector("legend")) : "";
        if (!group || !/\(\d+\)/.test(entry)) return { section: section(element), entry: "", context: "" };
        const base = element.id.replace(/_(Month|Date|Year)$/, "");
        const others = [...group.querySelectorAll("input, select")]
            .filter((other) => !other.id.startsWith(base) && !["hidden", "password", "checkbox", "radio", "file"].includes(other.type)
                && !other.closest(".dropdown-container") && !/_(Month|Date|Year)$/.test(other.id))
            .map(shownValue).filter((said) => !placeholder(said)).slice(0, 2);
        return { section: section(element), entry, context: `${entry}${others.length ? ": " + others.join(", ") : ""}` };
    };
    const out = [];
    const grouped = new Set();
    for (const element of doc.querySelectorAll("input, select, textarea")) {
        const type = (element.type || "").toLowerCase();
        if (["hidden", "submit", "button", "image", "reset", "password"].includes(type)) continue;
        if (element.closest(".dropdown-container")) continue;
        if (/(^|\.)Login$/.test(element.name) || element.id === "keepMeAliveButton") continue;
        const required = element.getAttribute("i_required") === "true" || element.required
            || element.getAttribute("aria-required") === "true";
        if (type === "checkbox" || type === "radio") {
            const group = [...doc.querySelectorAll(`input[name="${CSS.escape(element.name)}"]`)];
            if (group.length > 1) {
                if (grouped.has(element.name)) continue;
                grouped.add(element.name);
                if (!group.some(shown)) continue;
                const row = element.closest(".iCIMS_TableRow");
                const question = text(doc.getElementById(`${element.name}_questionText`)) || text(row?.querySelector(".iCIMS_InfoField")) || element.name;
                out.push({
                    id: element.name,
                    control: type === "radio" ? "radios" : "checks",
                    title: question.replace(/\*$/, "").trim(),
                    required: group.some((one) => one.getAttribute("i_required") === "true" || one.required),
                    held: group.some((one) => one.checked),
                    options: group.map(label),
                    ...place(element),
                });
                continue;
            }
            if (!shown(element)) continue;
            out.push({ id: element.id, control: "check", title: label(element), required, held: element.checked, ...place(element) });
            continue;
        }
        if (type === "file") {
            const row = element.closest(".iCIMS_TableRow") ?? element.parentElement;
            if (!row || !shown(row)) continue;
            const kept = /replace/i.test(text(row));
            out.push({ id: element.id, control: "file", title: label(element) || text(row).slice(0, 120), required, held: kept });
            continue;
        }
        const part = element.id.match(/^(.+)_(Month|Date|Year)$/);
        if (part && doc.getElementById(`${part[1]}_Month`) && doc.getElementById(`${part[1]}_Year`)) {
            if (part[2] !== "Month" || !shown(element)) continue;
            const parts = ["Year", "Month", "Date"].map((name) => doc.getElementById(`${part[1]}_${name}`));
            const [year, month, day] = parts.map((control) => Number(control?.value ?? 0) || 0);
            const two = (number) => String(number).padStart(2, "0");
            const row = element.closest(".iCIMS_TableRow")?.parentElement?.closest(".iCIMS_TableRow");
            out.push({
                id: part[1],
                control: "date3",
                title: text(doc.getElementById(`label_${part[1]}`)) || text(row?.querySelector(".iCIMS_InfoField")).replace(/\*\s*$/, "").trim() || "Date",
                required: parts.some((control) => control && isRequired(control)),
                held: year > 0 && month > 0,
                value: year > 0 ? `${String(year).padStart(4, "0")}-${two(month)}-${two(day)}` : "",
                ...place(element),
            });
            continue;
        }
        const widget = element.tagName === "SELECT" && element.getAttribute("icimsdropdown-enabled") === "1";
        const visible = widget ? shown(doc.getElementById(`${element.id}_icimsDropdown`) ?? element) : shown(element);
        if (!visible || !element.id) continue;
        let control = element.tagName === "TEXTAREA" ? "textarea" : element.tagName === "SELECT" ? "select" : type || "text";
        if (widget) control = element.getAttribute("icimsdropdown-search") === "1" ? "search" : "list";
        const value = shownValue(element);
        out.push({
            id: element.id,
            control,
            title: label(element),
            required: isRequired(element),
            held: !placeholder(value),
            options: control === "select" ? [...element.options].map(text).filter((said) => !placeholder(said)) : [],
            value: placeholder(value) ? "" : value,
            ...place(element),
        });
    }
    return out;
})()"#;

/// The fields of the step on screen, as questions. A field of a job or a school in the user's
/// record is marked as that part of it.
fn fields(seen: &[Seen], answers: &Answers) -> Vec<Field> {
    let mut fields: Vec<Field> = seen
        .iter()
        .zip(entry_roles(seen, answers))
        .map(|(seen, of_entry)| {
            let kind = match seen.control.as_str() {
                "textarea" => Kind::LongText,
                "email" => Kind::Email,
                "tel" => Kind::Phone,
                _ if seen.id.ends_with("PhoneNumber") => Kind::Phone,
                "text" | "number" | "url" => Kind::Text,
                "date" | "date3" => Kind::Date,
                "select" | "radios" => Kind::Choice {
                    options: seen.options.clone(),
                },
                // The rows load from the server when the list opens. `with_options` reads them.
                "list" => Kind::Choice { options: Vec::new() },
                "search" => Kind::Search,
                "check" => Kind::YesNo,
                "checks" => Kind::Choices {
                    options: seen.options.clone(),
                },
                "file" => Kind::File,
                other => Kind::Unsupported(other.to_owned()),
            };
            Field {
                path: seen.id.clone(),
                required: seen.required,
                held: seen.held,
                question: Question {
                    title: match seen.context.is_empty() {
                        true => seen.title.clone(),
                        false => format!("{} ({})", seen.title, seen.context),
                    },
                    kind,
                    role: role_of(&seen.id).or(of_entry),
                },
            }
        })
        .collect();
    name_follow_ups(fields.iter_mut().map(|field| &mut field.question.title).collect());
    fields
}

/// Lower case letters and digits, with every other run of characters as one space.
fn plain(text: &str) -> String {
    let spaced: String = text
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect();
    spaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// True when one of two names holds the other, as "Example State University" is held by a
/// longer name a form gives the same school.
fn names_the_same(one: &str, other: &str) -> bool {
    let (one, other) = (format!(" {} ", plain(one)), format!(" {} ", plain(other)));
    one.len() > 2 && other.len() > 2 && (one.contains(&other) || other.contains(&one))
}

/// True when one of the field's own words starts with one of `stems`.
fn says(seen: &Seen, stems: &[&str]) -> bool {
    plain(&seen.title)
        .split(' ')
        .any(|word| stems.iter().any(|stem| word.starts_with(stem)))
}

/// Which part of a job a field of a work entry asks for, by the field's own words.
fn work_part(seen: &Seen) -> Option<WorkPart> {
    let date = matches!(seen.control.as_str(), "date" | "date3");
    let typed = matches!(seen.control.as_str(), "text" | "textarea");
    Some(match () {
        () if date && says(seen, &["start", "from", "begin"]) => WorkPart::From,
        () if date && says(seen, &["end", "to", "until", "left"]) => WorkPart::To,
        () if date => return None,
        () if !typed && says(seen, &["current"]) => WorkPart::Current,
        () if typed && says(seen, &["title", "position"]) => WorkPart::Title,
        () if typed && says(seen, &["employer", "company", "organization"]) => WorkPart::Company,
        () if typed && says(seen, &["description", "responsibilit", "duties"]) => WorkPart::Description,
        () => return None,
    })
}

/// Which part of a school a field of an education entry asks for: by the name iCIMS gives its
/// own fields, or else by the field's own words.
fn school_part(seen: &Seen) -> Option<SchoolPart> {
    let date = matches!(seen.control.as_str(), "date" | "date3");
    let asks = seen.title.trim_end().ends_with('?') || matches!(seen.control.as_str(), "check" | "checks" | "radios");
    Some(match seen.id.rsplit('.').next().unwrap_or_default() {
        "School" => SchoolPart::Name,
        "Degree" => SchoolPart::Degree,
        "Major" => SchoolPart::Field,
        "GPA" => SchoolPart::Grade,
        "EducationStartDate" => SchoolPart::From,
        "GraduationDate" => SchoolPart::To,
        _ if date && says(seen, &["start", "from", "begin"]) => SchoolPart::From,
        _ if date && says(seen, &["end", "to", "graduat", "complet"]) => SchoolPart::To,
        _ if date || asks => return None,
        _ if says(seen, &["degree"]) => SchoolPart::Degree,
        _ if says(seen, &["major", "field", "discipline"]) => SchoolPart::Field,
        _ if says(seen, &["gpa"]) => SchoolPart::Grade,
        _ if says(seen, &["school", "university", "college", "institution"]) => SchoolPart::Name,
        _ => return None,
    })
}

/// How much what an entry holds says that it is this job. Zero when nothing says so.
fn job_likeness(job: &Work, held: &[(WorkPart, &str)]) -> u32 {
    held.iter()
        .map(|(part, value)| match part {
            WorkPart::Company if names_the_same(&job.company, value) => 4,
            WorkPart::Title if plain(&job.title) == plain(value) => 2,
            WorkPart::Title if names_the_same(&job.title, value) => 1,
            // A month the user wrote as `YYYY-MM`, against a date read as `YYYY-MM-DD`.
            WorkPart::From if value.get(..7) == Some(job.from.trim()) => 2,
            WorkPart::From if value.get(..4) == job.from.trim().get(..4) => 1,
            _ => 0,
        })
        .sum()
}

/// How much what an entry holds says that it is this school.
fn school_likeness(school: &School, held: &[(SchoolPart, &str)]) -> u32 {
    held.iter()
        .map(|(part, value)| match part {
            SchoolPart::Name if names_the_same(&school.school, value) => 4,
            SchoolPart::To
                if school
                    .to
                    .as_deref()
                    .is_some_and(|to| value.get(..4) == to.trim().get(..4)) =>
            {
                1
            }
            _ => 0,
        })
        .sum()
}

/// The record each entry is about. An entry that holds something takes the record most like
/// it, or none when no record is like it: iCIMS read that entry from the resume, and it is
/// not one the user keeps. An empty entry takes the next record that no entry took.
fn records_of<Part>(
    entries: &[Vec<(Part, &str)>],
    records: usize,
    likeness: impl Fn(usize, &[(Part, &str)]) -> u32,
) -> Vec<Option<usize>> {
    let mut of: Vec<Option<usize>> = vec![None; entries.len()];
    let mut taken = vec![false; records];
    for (at, held) in entries.iter().enumerate().filter(|(_, held)| !held.is_empty()) {
        let best = (0..records)
            .filter(|&record| !taken[record])
            .map(|record| (likeness(record, held), record))
            .filter(|(likeness, _)| *likeness > 0)
            // The first of two records that are as like the entry wins.
            .max_by_key(|&(likeness, record)| (likeness, std::cmp::Reverse(record)));
        if let Some((_, record)) = best {
            taken[record] = true;
            of[at] = Some(record);
        }
    }
    for (at, _) in entries.iter().enumerate().filter(|(_, held)| held.is_empty()) {
        if let Some(record) = (0..records).find(|&record| !taken[record]) {
            taken[record] = true;
            of[at] = Some(record);
        }
    }
    of
}

/// For each field, the part of a job or a school in the user's record that it asks for.
///
/// iCIMS reads the resume into entries of its own, in its own order, so an entry is matched to
/// the record by what it holds and not by its place.
fn entry_roles(seen: &[Seen], answers: &Answers) -> Vec<Option<Role>> {
    let mut roles = vec![None; seen.len()];
    let mut entries: Vec<(&str, Vec<usize>)> = Vec::new();
    for (at, field) in seen.iter().enumerate().filter(|(_, field)| !field.entry.is_empty()) {
        match entries.iter_mut().find(|(entry, _)| *entry == field.entry) {
            Some((_, of)) => of.push(at),
            None => entries.push((&field.entry, vec![at])),
        }
    }
    let about = |entry: &str, at: &[usize], stems: &[&str]| {
        let named = format!("{} {}", plain(entry), plain(&seen[at[0]].section));
        named
            .split(' ')
            .any(|word| stems.iter().any(|stem| word.starts_with(stem)))
    };
    let (mut jobs, mut schools) = (Vec::new(), Vec::new());
    for (entry, at) in &entries {
        let own_school = at.iter().any(|&at| seen[at].id.contains("CandProfileFields.School"));
        if own_school || about(entry, at, &["education", "school", "academic", "college", "universit"]) {
            schools.push(
                at.iter()
                    .filter_map(|&at| Some((at, school_part(&seen[at])?)))
                    .collect::<Vec<_>>(),
            );
        } else if about(entry, at, &["work", "employ", "experience", "job"]) {
            jobs.push(
                at.iter()
                    .filter_map(|&at| Some((at, work_part(&seen[at])?)))
                    .collect::<Vec<_>>(),
            );
        }
    }
    // What an entry holds that names its job or its school.
    fn held<'a, Part: Copy>(
        seen: &'a [Seen],
        parts: &[(usize, Part)],
        names: fn(Part) -> bool,
    ) -> Vec<(Part, &'a str)> {
        parts
            .iter()
            .filter(|(at, part)| names(*part) && !seen[*at].value.is_empty())
            .map(|(at, part)| (*part, seen[*at].value.as_str()))
            .collect()
    }
    let names_a_job = |part| matches!(part, WorkPart::Company | WorkPart::Title | WorkPart::From);
    let names_a_school = |part| matches!(part, SchoolPart::Name | SchoolPart::To);
    let job_of = records_of(
        &jobs
            .iter()
            .map(|parts| held(seen, parts, names_a_job))
            .collect::<Vec<_>>(),
        answers.work.len(),
        |record, held| job_likeness(&answers.work[record], held),
    );
    for (parts, record) in jobs.iter().zip(job_of) {
        for &(at, part) in parts {
            roles[at] = record.map(|record| Role::Work(record, part));
        }
    }
    let school_of = records_of(
        &schools
            .iter()
            .map(|parts| held(seen, parts, names_a_school))
            .collect::<Vec<_>>(),
        answers.education.len(),
        |record, held| school_likeness(&answers.education[record], held),
    );
    for (parts, record) in schools.iter().zip(school_of) {
        for &(at, part) in parts {
            roles[at] = record.map(|record| Role::School(record, part));
        }
    }
    roles
}

fn role_of(id: &str) -> Option<Role> {
    let name = id.rsplit('.').next().unwrap_or(id);
    Some(match name {
        _ if name.contains("Resume") => Role::Resume,
        "AddressStreet1" => Role::Street,
        "AddressCity" => Role::City,
        "AddressZip" => Role::PostalCode,
        "AddressCountry" => Role::Country,
        "AddressState" => Role::Region,
        "PhoneType" => Role::PhoneKind,
        _ => return None,
    })
}

/// Fills the step on screen and stays on it.
///
/// A field that already holds an answer is left as it is: iCIMS keeps the user's profile from
/// one application to the next, and the user may have corrected it there.
///
/// The step is read up to `MOST_LOOKS` times, and each look takes the fields that are new or
/// that changed. On live forms iCIMS read the uploaded resume and drew the jobs and schools
/// anew under other names, so the resume goes in alone before anything else. An answer can
/// also give another list its options, as the source of the application does to "Please
/// specify".
async fn fill_step(page: &Page, answers: &Answers, job: &Job) -> Result<Report, FillError> {
    // Each field a look took, as it was read then, and what happened to it.
    let mut taken: Vec<(Field, Outcome)> = Vec::new();
    let mut model_problem = None;
    let mut whole = Report::empty();
    let mut order: Vec<String> = Vec::new();
    for _ in 0..MOST_LOOKS {
        let seen = page.evaluate(READ).await.map_err(during("reading the step's fields"))?;
        let seen: Vec<Seen> = serde_json::from_value(seen)
            .map_err(|error| FillError::UnexpectedForm(format!("the step's fields could not be read: {error}")))?;
        let is =
            |field: &Field, control: &str| seen.iter().any(|seen| seen.id == field.path && seen.control == control);
        let loads_rows = |field: &Field| is(field, "list");
        let now = fields(&seen, answers);
        order = now.iter().map(|field| field.path.clone()).collect();
        let is_resume = |field: &Field| field.question.role == Some(Role::Resume);
        let takes_a_file = now
            .iter()
            .any(|field| is_resume(field) && field.question.kind == Kind::File);
        // A field that left the page takes its outcome with it.
        taken.retain(|(field, _)| order.contains(&field.path));
        let fresh: Vec<Field> = now
            .into_iter()
            .filter(|field| match taken.iter().find(|(old, _)| old.path == field.path) {
                None => true,
                // A question that changed since it got no answer, as a list that has options now.
                Some((old, outcome)) => {
                    old.question != field.question
                        && matches!(&outcome.result, FieldResult::Left(why) if *why != Unanswered::Held)
                }
            })
            .collect();
        if fresh.is_empty() {
            break;
        }
        taken.retain(|(old, _)| !fresh.iter().any(|field| field.path == old.path));
        let resume = |field: &Field| is_resume(field) && field.question.kind == Kind::File && !field.held;
        let alone = fresh.iter().any(resume);
        let fresh: Vec<Field> = fresh.into_iter().filter(|field| !alone || resume(field)).collect();
        let (held, open): (Vec<Field>, Vec<Field>) = fresh.into_iter().partition(|field| field.held);
        // A plain list without options has nothing to pick yet. It waits for the answer that fills it.
        let (waiting, open): (Vec<Field>, Vec<Field>) = open.into_iter().partition(|field| {
            matches!(&field.question.kind, Kind::Choice { options } if options.is_empty()) && !loads_rows(field)
        });
        let (essays, open): (Vec<Field>, Vec<Field>) = open
            .into_iter()
            .partition(|field| is_optional_entry_essay(field, &seen));
        // A box for the resume's text beside the upload: the file is the resume.
        let (pasted, open): (Vec<Field>, Vec<Field>) = open
            .into_iter()
            .partition(|field| takes_a_file && field.question.kind == Kind::LongText && asks_for_resume_text(field));
        let read = open.clone();
        let mut with_rows = Vec::new();
        for field in open {
            with_rows.push(match () {
                () if loads_rows(&field) => with_options(page, field).await?,
                // The standard answers know these lists' rows without a look at them.
                () if is(&field, "search") && field.question.role.is_none_or(|role| !of_address(role)) => {
                    with_few_rows(page, field).await?
                }
                () => field,
            });
        }
        let form = Form {
            job: job.title.clone(),
            description: job.description.clone(),
            fields: with_rows,
        };
        let report = apply::fill_form(page, answers, form, &Icims).await?;
        model_problem = model_problem.or(report.model_problem);
        whole.add_first_try_failures(report.first_try_failures);
        taken.extend(read.into_iter().zip(report.outcomes));
        let left = |field: Field, why: Unanswered| {
            let outcome = Outcome {
                path: field.path.clone(),
                title: field.question.title.clone(),
                question: Some(field.question.clone()),
                required: field.required,
                result: FieldResult::Left(why),
            };
            (field, outcome)
        };
        taken.extend(held.into_iter().map(|field| left(field, Unanswered::Held)));
        taken.extend(waiting.into_iter().map(|field| left(field, Unanswered::NoRule)));
        taken.extend(pasted.into_iter().map(|field| left(field, Unanswered::NotNeeded)));
        taken.extend(essays.into_iter().map(|field| left(field, Unanswered::NoRule)));
        if alone {
            parsed(page).await?;
        }
    }
    taken.sort_by_key(|(field, _)| order.iter().position(|path| *path == field.path));
    Ok(Report {
        outcomes: taken.into_iter().map(|(_, outcome)| outcome).collect(),
        model_problem,
        first_try_failures: whole.first_try_failures,
        note: None,
        end: End::Page,
    })
}

/// True for an optional essay about one job or one school, such as "Reason for leaving". Only the
/// user knows the answer, and a model would make one up.
fn is_optional_entry_essay(field: &Field, seen: &[Seen]) -> bool {
    !field.required
        && field.question.kind == Kind::LongText
        && field.question.role.is_none()
        && seen.iter().any(|seen| seen.id == field.path && !seen.entry.is_empty())
}

/// True for a box that takes the resume as text, such as "Or, copy and paste the text version
/// of your resume".
fn asks_for_resume_text(field: &Field) -> bool {
    let title = plain(&field.question.title);
    field.question.role == Some(Role::Resume)
        || (title.contains("resume") && (title.contains("paste") || title.contains("text version")))
}

/// Waits until iCIMS has read the uploaded resume: the step's fields keep their names for a
/// while. iCIMS gives no sign of its own, and a resume it reads nothing from changes nothing.
async fn parsed(page: &Page) -> Result<(), FillError> {
    let names = format!(
        r#"[...({DOC}).querySelectorAll("input, select, textarea")].map((field) => field.id + "=" + (field.value ?? "").length).join(" ")"#
    );
    let deadline = Instant::now() + PARSE_WAIT;
    let (mut last, mut steady) = (None::<Value>, 0);
    while Instant::now() < deadline && steady < 3 * STEADY_LOOKS {
        tokio::time::sleep(LOOK_GAP).await;
        let now = match page.evaluate(&names).await {
            Ok(now) => now,
            Err(error) if error.ends_the_work() => return Err(during("waiting for iCIMS to read the resume")(error)),
            Err(_) => continue,
        };
        steady = if last.as_ref() == Some(&now) { steady + 1 } else { 1 };
        last = Some(now);
    }
    Ok(())
}

/// True for a part of the user's address, which a form lists in full: every country, every state.
fn of_address(role: Role) -> bool {
    matches!(
        role,
        Role::Street | Role::City | Role::Region | Role::PostalCode | Role::Country
    )
}

/// Turns a searched list that shows all of its rows without a search into a question with
/// options. A search for the user's own words then cannot miss a row spelled another way: on a
/// live form "Highest Education Level" and "Degree Type" were searched lists of a few rows,
/// and a search for the user's degree found none of them.
async fn with_few_rows(page: &Page, mut field: Field) -> Result<Field, FillError> {
    let found = rows(page, &field.path).await;
    close_list(page, &field.path).await;
    match found {
        Ok(rows) if !rows.is_empty() && rows.len() < LIST_PAGE => field.question.kind = Kind::Choice { options: rows },
        Err(Problem::Page(error)) if error.ends_the_work() => {
            return Err(during(format!("opening the list {:?}", field.question.title))(error));
        }
        _ => {}
    }
    Ok(field)
}

/// Reads the rows of a list that loads them from the server.
async fn with_options(page: &Page, mut field: Field) -> Result<Field, FillError> {
    if let Kind::Choice { options } = &mut field.question.kind {
        *options = match rows(page, &field.path).await {
            Ok(rows) => rows,
            Err(Problem::Page(error)) if error.ends_the_work() => {
                return Err(during(format!("opening the list {:?}", field.question.title))(error));
            }
            Err(_) => Vec::new(),
        };
        close_list(page, &field.path).await;
    }
    Ok(field)
}

/// Opens a list that loads its rows from the server and gives the rows' labels.
async fn rows(page: &Page, id: &str) -> Result<Vec<String>, Problem> {
    open_list(page, id).await?;
    let labels = format!(
        "[...({DOC}).getElementById({})?.querySelectorAll('li.result-selectable') ?? []].map((row) => row.textContent.trim() || row.title)",
        quoted(&format!("{id}_dropdown-results"))
    );
    settles(
        page,
        &format!("{labels}.filter((label) => !/^(—|No Results|Loading)/i.test(label)).length > 0"),
    )
    .await?;
    let labels: Vec<String> = serde_json::from_value(page.evaluate(&labels).await?).unwrap_or_default();
    Ok(labels
        .into_iter()
        .filter(|label| !label.starts_with('—') && !label.eq_ignore_ascii_case("No Results"))
        .collect())
}

fn list_open(id: &str) -> String {
    format!(
        "!(({DOC}).getElementById({})?.classList.contains('dropdown-invisible') ?? true)",
        quoted(&format!("{id}_icimsDropdown_ctnr"))
    )
}

/// Opens a list with the mouse. The list listens for real clicks only.
async fn open_list(page: &Page, id: &str) -> Result<(), Problem> {
    let open = list_open(id);
    for _ in 0..2 {
        if page.evaluate(&open).await? == true {
            return Ok(());
        }
        page.click(&in_doc(
            "the list",
            &format!("doc.getElementById({})", quoted(&format!("{id}_icimsDropdown"))),
        ))
        .await?;
        if settles(page, &open).await? {
            return Ok(());
        }
    }
    Err(Problem::Mismatch("the list did not open"))
}

/// Closes an open list. A list that stays open covers the field below it.
async fn close_list(page: &Page, id: &str) {
    if page.evaluate(&list_open(id)).await == Ok(Value::Bool(true)) {
        let _ = page
            .click(&in_doc(
                "the list",
                &format!("doc.getElementById({})", quoted(&format!("{id}_icimsDropdown"))),
            ))
            .await;
    }
}

/// An element in the application's document. `script` reads it from `doc`.
fn in_doc(name: &str, script: &str) -> Locator {
    Locator::script(name, format!("((doc) => {script})({DOC})"))
}

fn element(id: &str) -> Locator {
    in_doc(
        &format!("the field {id}"),
        &format!("doc.getElementById({})", quoted(id)),
    )
}

struct Icims;

impl Enter for Icims {
    async fn enter(&self, page: &Page, field: &Field, answer: &Answer) -> Result<String, Problem> {
        enter(page, field, answer).await
    }
}

async fn enter(page: &Page, field: &Field, answer: &Answer) -> Result<String, Problem> {
    let id = &field.path;
    match (answer, &field.question.kind) {
        (Answer::Text(text), Kind::Search) => match pick(page, id, text, true).await {
            // A list of schools that lacks the user's school has a row for every other school.
            Err(Problem::NoSuchRow(_)) if matches!(field.question.role, Some(Role::School(_, SchoolPart::Name))) => {
                pick(page, id, "Other", true).await
            }
            entered => entered,
        },
        (Answer::Text(text), Kind::Phone) => {
            let input = element(id);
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
        (Answer::Text(text), _) => {
            let input = element(id);
            page.fill(&input, text).await?;
            apply::expect_value(page, &input, text).await
        }
        (Answer::YesNo(yes), Kind::YesNo) => {
            let input = element(id);
            let set = format!("({})?.checked === {yes}", input.as_script());
            if page.evaluate(&set).await? != true {
                page.click(&input).await?;
            }
            match settles(page, &set).await? {
                true => Ok(if *yes { "ticked" } else { "not ticked" }.into()),
                false => Err(Problem::Mismatch("the box did not stay as set")),
            }
        }
        (Answer::YesNo(yes), _) => choose(page, field, if *yes { "Yes" } else { "No" }).await,
        (Answer::Choice(wanted), _) => choose(page, field, wanted).await,
        (Answer::Choices(wanted), _) => {
            for option in wanted {
                tick_option(page, id, option).await?;
            }
            Ok(wanted.join(", "))
        }
        (Answer::File(file), _) => {
            let name = file
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            page.upload(&element(id), &[file]).await?;
            let row = format!(
                "(() => {{ \
                    const el = {}; \
                    const box = el?.closest('.iCIMS_TableRow, .iCIMS_ResumeSection, .iCIMS_InfoData') ?? el?.parentElement; \
                    const text = box?.innerText ?? ''; \
                    return text.includes({}) || /replace/i.test(text); \
                }})()",
                element(id).as_script(),
                quoted(&name)
            );
            let deadline = Instant::now() + UPLOAD_WAIT;
            while Instant::now() < deadline {
                if page.evaluate(&row).await? == true {
                    return Ok(name);
                }
                tokio::time::sleep(LOOK_GAP).await;
            }
            Err(Problem::Mismatch("iCIMS did not show the uploaded file"))
        }
        (Answer::Date(date), _) => enter_date(page, id, *date).await,
    }
}

/// Enters a date: into the lists for its month and its day and the box for its year, or into
/// one date field.
///
/// On live forms the month is a list of `Jan` to `Dec` with the values `01` to `12`, the day
/// a list of numbers, and the year a box that takes four digits.
async fn enter_date(page: &Page, id: &str, date: Date) -> Result<String, Problem> {
    let shown = date.strftime("%B %-d, %Y").to_string();
    let part = |name: &str| element(&format!("{id}_{name}"));
    let whole = page
        .evaluate(&format!(
            "!({}) && !({})",
            part("Month").as_script(),
            part("Year").as_script()
        ))
        .await?;
    if whole == true {
        // A date field takes its value as `YYYY-MM-DD`, whatever it shows.
        let set = format!(
            r#"((input, day) => {{
                if (!input) return null;
                input.value = day;
                ["input", "change"].forEach((kind) => input.dispatchEvent(new Event(kind, {{ bubbles: true }})));
                return input.value;
            }})({}, {})"#,
            element(id).as_script(),
            quoted(&date.to_string())
        );
        return match page.evaluate(&set).await? {
            Value::String(now) if now == date.to_string() => Ok(shown),
            Value::String(now) => Err(Problem::Shows(now)),
            _ => Err(Problem::Mismatch("the page has no such date field")),
        };
    }
    let wanted = [
        ("Month", i64::from(date.month()), date.strftime("%b").to_string()),
        ("Date", i64::from(date.day()), String::new()),
        ("Year", i64::from(date.year()), String::new()),
    ];
    for (name, number, word) in wanted {
        let control = part(name);
        let kind = page
            .evaluate(&format!("({})?.tagName ?? null", control.as_script()))
            .await?;
        match kind.as_str() {
            // A date without a day asks for none.
            None if name == "Date" => {}
            None => return Err(Problem::Mismatch("the date has no such part")),
            Some("SELECT") => {
                let set = format!(
                    r#"((list, number, word) => {{
                        const options = [...list.options].filter((option) => option.value !== "" && option.value !== "0");
                        const option = options.find((option) => Number(option.value) === number)
                            ?? options.find((option) => Number(option.text) === number)
                            ?? options.find((option) => word !== "" && option.text.trim().toLowerCase().startsWith(word));
                        if (!option) return false;
                        if (list.value !== option.value) {{
                            list.value = option.value;
                            list.dispatchEvent(new Event("change", {{ bubbles: true }}));
                        }}
                        return list.value === option.value;
                    }})({}, {number}, {})"#,
                    control.as_script(),
                    quoted(&word.to_lowercase())
                );
                if page.evaluate(&set).await? != true {
                    return Err(Problem::Mismatch("the date's list has no such row"));
                }
            }
            Some(_) => {
                let typed = number.to_string();
                page.fill(&control, &typed).await?;
                apply::expect_value(page, &control, &typed).await?;
            }
        }
    }
    Ok(shown)
}

/// Picks an option in a list of any kind: a plain list, one that loads its rows, or radio buttons.
async fn choose(page: &Page, field: &Field, wanted: &str) -> Result<String, Problem> {
    let id = &field.path;
    let control = page
        .evaluate(&format!("(({}) ?? null)?.tagName ?? 'radios'", element(id).as_script()))
        .await?;
    if control == "SELECT" {
        let widget = page
            .evaluate(&format!(
                "({})?.getAttribute('icimsdropdown-enabled') === '1'",
                element(id).as_script()
            ))
            .await?;
        if widget == true {
            return pick(page, id, wanted, false).await;
        }
        let set = format!(
            r#"((select, wanted) => {{
                const option = [...select.options].find((option) => option.text.trim().toLowerCase() === wanted.toLowerCase());
                if (!option) return null;
                if (select.value !== option.value) {{
                    select.value = option.value;
                    select.dispatchEvent(new Event("change", {{ bubbles: true }}));
                }}
                return select.selectedOptions[0]?.text.trim() ?? null;
            }})({}, {})"#,
            element(id).as_script(),
            quoted(wanted)
        );
        return match page.evaluate(&set).await? {
            Value::String(shown) => Ok(shown),
            _ => Err(Problem::Mismatch("the list has no such option")),
        };
    }
    tick_option(page, id, wanted).await?;
    Ok(wanted.to_owned())
}

/// Ticks the radio button or check box named `name` whose label is `wanted`.
async fn tick_option(page: &Page, name: &str, wanted: &str) -> Result<(), Problem> {
    let input = in_doc(
        &format!("the option {wanted:?}"),
        &format!(
            r#"[...doc.querySelectorAll('input[name="' + CSS.escape({}) + '"]')].find((input) => {{
                const label = doc.querySelector('label[for="' + CSS.escape(input.id) + '"]');
                return (label?.innerText ?? "").replace(/\s+/g, " ").replace(/\*$/, "").trim().toLowerCase() === {};
            }}) ?? null"#,
            quoted(name),
            quoted(&wanted.to_lowercase())
        ),
    );
    let set = format!("({})?.checked === true", input.as_script());
    if page.evaluate(&set).await? != true {
        page.click(&input).await?;
    }
    match settles(page, &set).await? {
        true => Ok(()),
        false => Err(Problem::Mismatch("the option did not stay ticked")),
    }
}

/// Picks a row in a list that loads its rows from the server. With `search`, it first types
/// `wanted` into the list's search box. A row that reads `wanted` wins over one that starts with it.
async fn pick(page: &Page, id: &str, wanted: &str, search: bool) -> Result<String, Problem> {
    let shown = format!("({})?.selectedOptions[0]?.text.trim() ?? ''", element(id).as_script());
    // On a live form the country list said "United States" for "United States of America".
    let names = spellings(wanted);
    let already = page.evaluate(&shown).await?;
    if let Some(said) = already
        .as_str()
        .filter(|said| names.iter().any(|name| name.eq_ignore_ascii_case(said)))
    {
        return Ok(said.to_owned());
    }
    open_list(page, id).await?;
    let results = format!("({DOC}).getElementById({})", quoted(&format!("{id}_dropdown-results")));
    // A street is looked up as an address, and its rows spell the street in their own way. On a
    // live form the row "Enter Manually" turned the list into a box that takes the street as typed.
    let by_hand = format!(
        r#"((list) => {{
            const row = [...(list?.querySelectorAll("li.result-selectable") ?? [])]
                .find((row) => /^\W*enter manually\W*$/i.test((row.title || row.textContent).trim()));
            if (!row) return false;
            ["mousedown", "mouseup", "click"].forEach((kind) => row.dispatchEvent(new MouseEvent(kind, {{ bubbles: true }})));
            return true;
        }})({results})"#
    );
    if search && page.evaluate(&by_hand).await? == true {
        let input = element(id);
        if !settles(page, &format!("({})?.tagName === 'INPUT'", input.as_script())).await? {
            return Err(Problem::Mismatch("the list did not turn into a box to type in"));
        }
        page.fill(&input, wanted).await?;
        return apply::expect_value(page, &input, wanted).await;
    }
    if search {
        // The list searches when a key comes up in its box.
        let typed = format!(
            r#"((box) => {{
                if (!box) return false;
                box.value = {};
                box.dispatchEvent(new Event("input", {{ bubbles: true }}));
                box.dispatchEvent(new KeyboardEvent("keyup", {{ bubbles: true, key: "a" }}));
                return true;
            }})(({DOC}).getElementById({})?.querySelector("input.dropdown-search"))"#,
            // The shortest spelling finds the rows of every longer one.
            quoted(
                names
                    .iter()
                    .filter(|name| name.len() > 3)
                    .min_by_key(|name| name.len())
                    .map_or(wanted, String::as_str)
            ),
            quoted(&format!("{id}_icimsDropdown_ctnr"))
        );
        if page.evaluate(&typed).await? != true {
            return Err(Problem::Mismatch("the list has no search box"));
        }
    }
    let row = format!(
        r#"((list, wanted) => {{
            const rows = [...(list?.querySelectorAll("li.result-selectable") ?? [])]
                .map((row) => [row, (row.textContent.trim() || row.title).toLowerCase()]);
            const named = wanted.map((name) => rows.find(([, label]) => label === name)).find(Boolean);
            // On a live form the school "Example State University" was the row "CA-Example State University".
            const words = (text) => " " + text.replace(/[^a-z0-9]+/g, " ").trim() + " ";
            const holding = rows.filter(([, label]) => wanted.some((name) => words(label).includes(words(name))));
            const found = named ?? rows.find(([, label]) => label.startsWith(wanted[0])) ?? (holding.length === 1 ? holding[0] : null);
            return found?.[0] ?? null;
        }})({results}, {})"#,
        serde_json::to_string(&names.iter().map(|name| name.to_lowercase()).collect::<Vec<_>>()).unwrap_or_default()
    );
    let deadline = Instant::now() + LIST_WAIT;
    while page.evaluate(&format!("!!{row}")).await? != true {
        if Instant::now() >= deadline {
            close_list(page, id).await;
            return Err(Problem::NoSuchRow(wanted.to_owned()));
        }
        tokio::time::sleep(LOOK_GAP).await;
    }
    // The list takes a row on the mouse's press and release, which a script can send.
    let chosen = format!(
        r#"((row) => {{ ["mousedown", "mouseup", "click"].forEach((kind) => row.dispatchEvent(new MouseEvent(kind, {{ bubbles: true }}))); return true; }})({row})"#
    );
    page.evaluate(&chosen).await?;
    let picked = format!("({shown}) !== ''");
    settles(page, &picked).await?;
    let now = page.evaluate(&shown).await?.as_str().unwrap_or_default().to_owned();
    close_list(page, id).await;
    if now.is_empty() {
        Err(Problem::Shows(now))
    } else {
        Ok(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_posting_is_known_by_its_site_and_number() {
        let at = "https://careers-example.icims.com/jobs/21486/software-engineer-1/job?mode=apply&apply=yes";
        assert!(is_posting(at));
        assert_eq!(
            posting_address(at).as_deref(),
            Some("https://careers-example.icims.com/jobs/21486/job")
        );
        assert_eq!(
            form_address("https://careers-example.icims.com/jobs/21486/job?in_iframe=1").as_deref(),
            Some("https://careers-example.icims.com/jobs/21486/job")
        );
        assert!(!is_posting("https://login.icims.com/jobs/1/job"));
        assert!(!is_posting("https://careers-example.icims.com/jobs/search?ss=1"));
        assert!(!is_posting("https://jobs.example.com/jobs/56742?icims=1"));
        assert!(!is_posting("https://example.icims.com.attacker.io/jobs/1/job"));
    }

    fn seen(id: &str, control: &str, title: &str) -> Seen {
        Seen {
            id: id.into(),
            control: control.into(),
            title: title.into(),
            required: true,
            options: vec!["Yes".into(), "No".into()],
            ..Seen::default()
        }
    }

    #[test]
    fn each_control_becomes_a_question_of_its_kind() {
        let read = fields(
            &[
                seen("442593_PersonProfileFields.AddressState", "search", "State/Province"),
                seen(
                    "459550_PersonProfileFields.PhoneNumber",
                    "text",
                    "Number (XXX-XXX-XXXX)",
                ),
                seen("Q162", "select", "Are you over the age of 18?"),
                seen("rcf3553", "list", "Text messages"),
                seen("rcf3214", "date3", "Earliest start date"),
                seen("Q261", "check", "I attest that all information is true"),
                seen("PortalProfileFields.Resume_File", "file", "Please upload your resume"),
            ],
            &Answers::default(),
        );
        let kinds: Vec<(Kind, Option<Role>)> = read
            .into_iter()
            .map(|field| (field.question.kind, field.question.role))
            .collect();
        assert_eq!(
            kinds,
            vec![
                (Kind::Search, Some(Role::Region)),
                (Kind::Phone, None),
                (
                    Kind::Choice {
                        options: vec!["Yes".into(), "No".into()]
                    },
                    None
                ),
                (Kind::Choice { options: Vec::new() }, None),
                (Kind::Date, None),
                (Kind::YesNo, None),
                (Kind::File, Some(Role::Resume)),
            ]
        );
    }

    /// A field of an entry, as the page script reads it.
    fn of_entry(entry: &str, id: &str, control: &str, title: &str, value: &str) -> Seen {
        Seen {
            value: value.into(),
            held: !value.is_empty(),
            section: entry.split(" (").next().unwrap_or_default().into(),
            entry: entry.into(),
            context: entry.into(),
            ..seen(id, control, title)
        }
    }

    fn with_two_jobs_and_a_school() -> Answers {
        serde_json::from_str(
            r#"{
                "name": "Ada Example",
                "work": [
                    { "title": "Staff Engineer", "company": "Initech", "location": "Springfield, Illinois", "from": "2024-03" },
                    { "title": "Engineer", "company": "Globex Corporation", "location": "Shelbyville", "from": "2021-06", "to": "2024-02" }
                ],
                "education": [
                    { "school": "Springfield State University", "degree": "Master of Science", "field": "Computer Science", "from": "2019", "to": "2021" }
                ]
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn an_entry_takes_the_record_it_holds_and_an_empty_one_takes_the_next() {
        let first = "Work Experience (1)";
        let second = "Work Experience (2)";
        let school = "Education (1)";
        let read = fields(
            &[
                // iCIMS read the older job from the resume into the first entry.
                of_entry(first, "-7_Fields.rcf1", "text", "Employer name", "Globex Corp"),
                of_entry(first, "-7_Fields.rcf2", "text", "Title", ""),
                of_entry(first, "-7_Fields.rcf3", "date3", "Start date", "2021-06-01"),
                of_entry(first, "-7_Fields.rcf4", "date3", "End date", ""),
                of_entry(first, "-7_Fields.rcf5", "text", "City", ""),
                of_entry(second, "-8_Fields.rcf1", "text", "Employer name", ""),
                of_entry(second, "-8_Fields.rcf2", "text", "Title", ""),
                of_entry(second, "-8_Fields.rcf6", "list", "Is this your current job?", ""),
                of_entry(second, "-8_Fields.rcf7", "textarea", "Reason for leaving", ""),
                of_entry(
                    school,
                    "-1_CandProfileFields.School",
                    "search",
                    "School or University",
                    "Springfield State University - Main Campus",
                ),
                of_entry(school, "-1_CandProfileFields.Degree", "list", "Degree type", ""),
                of_entry(
                    school,
                    "-1_CandProfileFields.GraduationDate",
                    "date3",
                    "End date and/or graduation date",
                    "",
                ),
                of_entry(
                    school,
                    "-1_CandProfileFields.IsGraduated",
                    "select",
                    "Did you graduate?",
                    "",
                ),
            ],
            &with_two_jobs_and_a_school(),
        );
        let roles: Vec<Option<Role>> = read.iter().map(|field| field.question.role).collect();
        assert_eq!(
            roles,
            vec![
                Some(Role::Work(1, WorkPart::Company)),
                Some(Role::Work(1, WorkPart::Title)),
                Some(Role::Work(1, WorkPart::From)),
                Some(Role::Work(1, WorkPart::To)),
                None,
                Some(Role::Work(0, WorkPart::Company)),
                Some(Role::Work(0, WorkPart::Title)),
                Some(Role::Work(0, WorkPart::Current)),
                None,
                Some(Role::School(0, SchoolPart::Name)),
                Some(Role::School(0, SchoolPart::Degree)),
                Some(Role::School(0, SchoolPart::To)),
                None,
            ]
        );
        assert_eq!(read[4].question.title, "City (Work Experience (1))");
    }

    #[test]
    fn only_an_optional_essay_inside_an_entry_is_left_to_the_user() {
        let essay = |entry: &str, control: &str, title: &str, required: bool| {
            let seen = vec![Seen {
                required,
                ..of_entry(entry, "-8_Fields.rcf7", control, title, "")
            }];
            is_optional_entry_essay(&fields(&seen, &with_two_jobs_and_a_school())[0], &seen)
        };
        let job = "Work Experience (2)";
        assert!(essay(job, "textarea", "Reason for leaving", false));
        assert!(essay("Education (1)", "textarea", "Explain any gap", false));
        assert!(!essay(job, "textarea", "Reason for leaving", true));
        assert!(!essay(job, "text", "Reason for leaving", false));
        assert!(!essay("", "textarea", "Why do you want this job?", false));
    }

    #[test]
    fn an_entry_that_holds_a_job_the_user_does_not_keep_is_left_alone() {
        let entry = "Work Experience (1)";
        let read = fields(
            &[
                of_entry(entry, "-7_Fields.rcf1", "text", "Employer name", "Umbrella Group"),
                of_entry(entry, "-7_Fields.rcf2", "text", "Title", ""),
            ],
            &with_two_jobs_and_a_school(),
        );
        assert_eq!(read[1].question.role, None);
    }

    #[test]
    fn a_question_that_follows_another_says_which_one() {
        let read = fields(
            &[
                seen("rcf3048", "select", "How did you hear about us?"),
                seen("rcf3049", "select", "Please specify"),
            ],
            &Answers::default(),
        );
        assert_eq!(
            read[1].question.title,
            "Please specify (This follows the question: How did you hear about us?)"
        );
    }

    #[test]
    fn the_screen_is_read_from_what_the_page_script_saw() {
        let step = serde_json::json!({ "screen": "step", "at": 2, "of": 3, "name": "Job Specific Questions" });
        assert_eq!(
            screen_in(&step),
            Screen::Step {
                at: 2,
                of: 3,
                name: "Job Specific Questions".into()
            }
        );
        assert_eq!(screen_in(&serde_json::json!({ "screen": "passkey" })), Screen::Passkey);
        assert_eq!(screen_in(&serde_json::json!({ "screen": "applied" })), Screen::Applied);
        assert_eq!(screen_in(&serde_json::json!({ "screen": "down" })), Screen::Down);
        assert_eq!(screen_in(&serde_json::json!({})), Screen::Loading);
    }

    #[test]
    fn a_box_for_the_resumes_text_is_told_from_other_essays() {
        let box_of = |title: &str| fields(&[seen("rcf9", "textarea", title)], &Answers::default()).remove(0);
        assert!(asks_for_resume_text(&box_of(
            "Or, copy and paste the text version of your resume"
        )));
        assert!(!asks_for_resume_text(&box_of("Explain any gap in your resume")));
    }
}
