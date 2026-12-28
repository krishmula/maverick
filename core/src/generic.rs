//! Fills an application on any site without a tailored module, and stops before Submit.
//!
//! Each screen runs through three stages:
//! 1. Check the tab and its iframes for one of Maverick's configured systems (Ashby, Greenhouse,
//!    Lever, Workday, iCIMS, Amazon, Eightfold) and hand off if one is found.
//! 2. Scan the visible DOM, open shadow roots and same-origin iframes into a `Form`, then fill
//!    it with the standard `apply::fill_form` pipeline (standard answers, factual model answers
//!    and drafted essays).
//! 3. On multi-step flows or landing pages, ask the model which non-submit button to click next
//!    (such as Apply or Continue) or when to stop.
//!
//! Filling stops before Submit. Only the separate submission step may press it. Whatever the model asks for, the code
//! presses only a button whose words say it opens the form, adds an entry or leads to the review.
//! A button that only says it goes on, such as Next or Continue, can be the one that sends the
//! application. Maverick presses it only when the page's own list of steps marks the current step
//! and names a review or submit step after it (`names_a_later_review`). Otherwise the form waits
//! for the user.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::answers::{Answer, Answers, Kind, Question, Role, SchoolPart, WorkPart, as_searched};
use crate::apply::{
    self, End, Enter, Field, FieldResult, FillError, Form, Problem, Report, System, during, expect_value, quoted,
    settles, text_of,
};
use crate::oracle;
use crate::page::{Key, Locator, Page, PageError};
use crate::providers::{self, Job};

/// Generic pages have no fixed confirmation selector; `runner.rs` watches tab URL and title
/// changes through `looks_submitted` instead.
pub const SUBMITTED: &str = "";

const SCREEN_WAIT: Duration = Duration::from_secs(20);
/// How long a screen with no fields and no buttons may stay that way before Maverick believes it.
const BLANK_SCREEN_WAIT: Duration = Duration::from_secs(8);
const LOOK_GAP: Duration = Duration::from_millis(350);
const STEADY_LOOKS: u32 = 2;
const MOST_SCREENS: usize = 14;
const MAX_PASSES_PER_SCREEN: usize = 3;
const MOST_FIELDS_BESIDE_A_POSTING: usize = 3;
const COMBOBOX_MAX_OPTIONS: usize = 60;
const UPLOAD_WAIT: Duration = Duration::from_secs(15);
const RESUME_PARSE_WAIT: Duration = Duration::from_millis(2000);
const LIST_WAIT: Duration = Duration::from_secs(3);
const SUGGESTION_WAIT: Duration = Duration::from_millis(1800);
/// How long an opened dropdown may take to show its options. One that fills only as you type shows none.
const OPTIONS_WAIT: Duration = Duration::from_millis(1500);
const LIST_GAP: Duration = Duration::from_millis(120);

const GENERIC_NOTE: &str = "Filled with the General Filler.";

/// Hosts Maverick deliberately leaves out of the general filler.
/// LinkedIn is driven separately with account limits; Simplify is a job board wrapper.
const EXCLUDED_HOSTS: [&str; 2] = ["linkedin.com", "simplify.jobs"];

/// Tracking query parameters stripped when normalizing an arbitrary posting address.
const TRACKING_PARAMS: [&str; 7] = ["fbclid", "gclid", "mc_cid", "mc_eid", "ref_src", "trk", "gh_src"];

/// True when `address` is an HTTP(S) page the general filler may open and fill.
pub fn is_posting(address: &str) -> bool {
    let Some(host) = host_of(address) else {
        return false;
    };
    !EXCLUDED_HOSTS
        .iter()
        .any(|excluded| host.eq_ignore_ascii_case(excluded) || host.to_lowercase().ends_with(&format!(".{excluded}")))
}

/// The posting's address without its fragment or analytics tracking parameters.
/// Functional query parameters (such as `?jobId=42`) are kept.
pub fn posting_address(address: &str) -> Option<String> {
    if !is_posting(address) {
        return None;
    }
    let without_fragment = address.split('#').next().unwrap_or(address);
    let Some((base, query)) = without_fragment.split_once('?') else {
        return Some(without_fragment.to_owned());
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter(|pair| {
            let key = pair.split('=').next().unwrap_or(pair).to_lowercase();
            !key.starts_with("utm_") && !TRACKING_PARAMS.contains(&key.as_str())
        })
        .collect();
    if kept.is_empty() {
        Some(base.to_owned())
    } else {
        Some(format!("{base}?{}", kept.join("&")))
    }
}

/// Generic postings open at their own address; the filler clicks Apply if needed.
pub fn form_address(address: &str) -> Option<String> {
    is_posting(address).then(|| address.to_owned())
}

/// Recording an application needs stronger evidence than stopping navigation.
/// A generic success page can also follow an upload or a sign-in.
pub fn confirms_application(initial_url: &str, initial_title: &str, url: &str, title: &str) -> bool {
    let receipt_url = |address: &str| {
        let path = address
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .trim_end_matches('/');
        url_looks_submitted(address)
            && matches!(
                path.rsplit('/').next(),
                Some("application-submitted" | "application-received")
            )
    };
    let receipt_title = |text: &str| {
        let lower = text.trim().to_lowercase();
        let heading = lower
            .split(" - ")
            .next()
            .unwrap_or_default()
            .split(" | ")
            .next()
            .unwrap_or_default();
        matches!(
            heading.trim_end_matches(['!', '.']),
            "thank you for applying"
                | "thanks for applying"
                | "application submitted"
                | "application received"
                | "we received your application"
                | "your application has been submitted"
                | "your application has been received"
        )
    };
    (receipt_url(url) && !receipt_url(initial_url)) || (receipt_title(title) && !receipt_title(initial_title))
}

/// True when a tab's URL or title changed from its pre-submit state to one that clearly confirms
/// a submitted application.
pub fn looks_submitted(initial_url: &str, initial_title: &str, current_url: &str, current_title: &str) -> bool {
    let url_changed = !current_url.eq_ignore_ascii_case(initial_url);
    let title_changed = current_title.trim().to_lowercase() != initial_title.trim().to_lowercase();
    if !url_changed && !title_changed {
        return false;
    }
    if url_changed && url_looks_submitted(current_url) && !url_looks_submitted(initial_url) {
        return true;
    }
    if title_changed && title_looks_submitted(current_title) && !title_looks_submitted(initial_title) {
        return true;
    }
    false
}

fn url_looks_submitted(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")) else {
        return false;
    };
    let path = rest
        .split_once('/')
        .map_or("", |(_, path)| path)
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_lowercase();
    const SEGMENTS: [&str; 11] = [
        "confirmation",
        "confirmed",
        "thank-you",
        "thankyou",
        "thanks",
        "application-submitted",
        "application-received",
        "application-complete",
        "applied",
        "submitted",
        "success",
    ];
    // Signing in and checking an email address end on pages with the same names.
    const ACCOUNT: [&str; 12] = [
        "auth", "login", "signin", "sign-in", "sso", "register", "signup", "sign-up", "verify", "email", "account",
        "users",
    ];
    if path
        .split('/')
        .any(|segment| ACCOUNT.iter().any(|word| segment.starts_with(word)))
    {
        return false;
    }
    path.split('/').any(|segment| SEGMENTS.contains(&segment))
}

fn title_looks_submitted(title: &str) -> bool {
    let lower = title.to_lowercase();
    const PHRASES: [&str; 8] = [
        "thank you for applying",
        "thanks for applying",
        "application submitted",
        "application received",
        "application complete",
        "application confirmation",
        "we received your application",
        "you have applied",
    ];
    PHRASES.iter().any(|phrase| lower.contains(phrase))
}

fn host_of(address: &str) -> Option<&str> {
    let rest = address
        .strip_prefix("https://")
        .or_else(|| address.strip_prefix("http://"))?;
    let host_port = rest.split(['/', '?', '#']).next()?;
    let host = host_port.split(':').next()?;
    if host.is_empty() { None } else { Some(host) }
}

/// Fills an application on an unconfigured site, or hands off to a configured system if the page
/// embeds or redirects to one. Never presses Submit.
pub async fn fill(page: &Page, answers: &Answers) -> Result<Report, FillError> {
    let (_, report) = fill_or_handoff(page, answers, &AtomicBool::new(false)).await?;
    Ok(report)
}

/// Like `fill`, and also returns which `System` actually filled the form (e.g., `System::Greenhouse`
/// if an embedded Greenhouse iframe was detected and handed off).
pub(crate) async fn fill_or_handoff(
    page: &Page,
    answers: &Answers,
    may_submit: &AtomicBool,
) -> Result<(System, Report), FillError> {
    fill_steps(page, answers, &ModelDecider, may_submit).await
}

/// What the screen-level model decision asks the loop to do next.
#[derive(Clone, Debug, PartialEq)]
pub enum ScreenAction {
    /// Fill the visible form fields, optionally applying `role_overrides` keyed by field id.
    Fill { role_overrides: HashMap<String, Role> },
    /// Click a non-submit button (such as Apply, Next, Continue, Add Experience).
    Click { button_id: String, reason: String },
    /// Stop and leave the tab for the user.
    Stop { reason: String, at_review: bool },
}

/// Decides the next step for a settled screen when navigation or disambiguation is needed.
pub trait ScreenDecider {
    fn decide(
        &self,
        snapshot: &Snapshot,
        already_filled: bool,
        answers: &Answers,
    ) -> impl Future<Output = Result<ScreenAction, String>>;
}

struct ModelDecider;

impl ScreenDecider for ModelDecider {
    async fn decide(
        &self,
        snapshot: &Snapshot,
        already_filled: bool,
        answers: &Answers,
    ) -> Result<ScreenAction, String> {
        decide_screen(snapshot, already_filled, answers).await
    }
}

/// Runs the generic filler loop with a caller-supplied `ScreenDecider` (used by tests).
pub async fn fill_with(
    page: &Page,
    answers: &Answers,
    decider: &impl ScreenDecider,
) -> Result<(System, Report), FillError> {
    fill_steps(page, answers, decider, &AtomicBool::new(false)).await
}

async fn fill_steps(
    page: &Page,
    answers: &Answers,
    decider: &impl ScreenDecider,
    may_submit: &AtomicBool,
) -> Result<(System, Report), FillError> {
    let mut whole = Report {
        outcomes: Vec::new(),
        model_problem: None,
        note: None,
        end: End::Page,
    };
    let mut job_title = String::new();
    let mut job_description = String::new();
    let mut processed_fields: HashSet<String> = HashSet::new();
    let mut passes_on_screen: HashMap<String, usize> = HashMap::new();
    let mut repaired_screens = HashSet::new();
    let mut clicked_buttons: HashSet<(String, String)> = HashSet::new();
    let mut opened_iframes: HashSet<String> = HashSet::new();
    let mut screens_filled: usize = 0;
    // What came of each screen Maverick could answer nothing on. It counts unless the screen turns
    // out to be a posting.
    let mut unanswered_screens: HashMap<String, Option<Report>> = HashMap::new();

    let mut code_turn = None;
    let mut addressed = HashSet::new();

    let end = 'screens: {
        for _ in 0..MOST_SCREENS {
            if let Some((system, target_url)) = detect_configured(page).await? {
                if let Some(url) = target_url {
                    page.navigate(&url)
                        .await
                        .map_err(during("opening the embedded application form"))?;
                }
                let report = system.fill_configured(page, answers, may_submit).await?;
                return Ok((system, report));
            }

            let mut snapshot = settled_snapshot(page).await?;
            // A redirect or lazy iframe may have finished loading while the page settled.
            if let Some((system, target_url)) = detect_configured_from_snapshot(page, &snapshot).await? {
                if let Some(url) = target_url {
                    page.navigate(&url)
                        .await
                        .map_err(during("opening the embedded application form"))?;
                }
                let report = system.fill_configured(page, answers, may_submit).await?;
                return Ok((system, report));
            }

            if job_title.is_empty() {
                job_title = pick_job_title(&snapshot);
            }
            if job_description.is_empty() && !snapshot.description.is_empty() {
                job_description = snapshot.description.clone();
            }

            // An open posting can mention closed ones, but only an open one has an Apply button.
            let applies = |button: &ScannedButton| !button.disabled && has_word(&button.text, "apply");
            if snapshot.closed && !snapshot.buttons.iter().any(applies) {
                return Err(FillError::Closed);
            }
            // A captcha box beside the form stays on the page after the user solves it, and only Submit
            // needs it, so it does not hold up the answers.
            if snapshot.captcha && snapshot.fields.is_empty() {
                break 'screens End::Stopped(
                    "The site shows a check that you are human. Solve it in the tab, then click Let Maverick finish."
                        .into(),
                );
            }
            if !oracle::is_email_step(&snapshot.url) {
                code_turn = None;
            } else if code_turn.is_none() {
                code_turn = Some(oracle::CodeTurn::start().await);
            }
            if let Some(turn) = &code_turn
                && oracle::asks_for_code(&snapshot)
            {
                let resend = clicked_buttons.is_empty();
                match oracle::enter_code(page, answers, turn, resend).await? {
                    Ok(()) => continue,
                    Err(problem) => break 'screens End::Stopped(problem),
                }
            }
            if oracle::is_apply_step(&snapshot.url)
                && !oracle::is_email_step(&snapshot.url)
                && addressed.insert(snapshot.url.clone())
            {
                if let Err(part) = oracle::enter_phone_and_address(page, answers).await? {
                    break 'screens End::Stopped(format!(
                        "The site did not take {part}. Enter it in the tab, then click Let Maverick finish."
                    ));
                }
                snapshot = settled_snapshot(page).await?;
            }
            if snapshot.sign_in {
                break 'screens End::Stopped(
                    "The site asks you to sign in. Sign in in the tab, then click Let Maverick finish.".into(),
                );
            }

            // If the top page has no form fields but embeds a large cross-origin iframe (such as
            // SmartRecruiters, Jobvite, or BambooHR), open that iframe directly so Maverick can
            // read and fill its fields.
            if snapshot.fields.is_empty()
                && let Some(iframe_url) = embed_form_url(&snapshot, &opened_iframes)
            {
                opened_iframes.insert(iframe_url.clone());
                page.navigate(&iframe_url)
                    .await
                    .map_err(during("opening the embedded application form"))?;
                continue;
            }

            let fingerprint = snapshot.fingerprint();
            let screen_id = screen_key(&snapshot);
            let pass_count = passes_on_screen.get(&screen_id).copied().unwrap_or(0);
            // Checked on each look, because a site can draw its Apply button after its search box.
            let beside_a_posting = unanswered_screens.contains_key(&screen_id) && only_beside_a_posting(&snapshot);
            if beside_a_posting {
                unanswered_screens.insert(screen_id.clone(), None);
            }
            let has_fields = !snapshot.fields.is_empty() && !beside_a_posting;
            let has_new_fields = snapshot
                .fields
                .iter()
                .any(|field| !field.held && !processed_fields.contains(&field_key(&screen_id, field)));
            if has_new_fields && pass_count >= MAX_PASSES_PER_SCREEN {
                break 'screens End::Stopped(
                    "The page keeps adding questions. Check the new fields in the tab.".into(),
                );
            }
            let already_filled = pass_count > 0 && !has_new_fields;
            if already_filled && snapshot.fields.iter().any(|field| !field.validation.is_empty()) {
                if repaired_screens.insert(screen_id.clone()) && repair(page, answers, &snapshot, &mut whole).await? {
                    continue;
                }
                break 'screens End::Stopped("The page still shows a field error. Check it in the tab.".into());
            }
            let has_submit = snapshot
                .buttons
                .iter()
                .any(|button| !button.disabled && is_final_submit(&button.text, has_fields));
            let has_next = snapshot
                .buttons
                .iter()
                .any(|button| !button.disabled && (is_advance_button(&button.text) || leads_to_review(&button.text)));

            // Fast path: a screen with unprocessed fields (including newly revealed conditional
            // fields on a second pass) fills directly via `apply::fill_form`.
            if has_fields && !already_filled && !needs_role_disambiguation(&snapshot, answers) {
                probe_comboboxes(page, &mut snapshot.fields).await?;
                let target = if pass_count > 0 {
                    snapshot_only_unprocessed(&snapshot, &screen_id, &processed_fields)
                } else {
                    snapshot.clone()
                };
                let (report, failed, open) =
                    run_page_fill(page, answers, &target, &job_title, &job_description, &HashMap::new()).await?;
                for field in &target.fields {
                    processed_fields.insert(field_key(&screen_id, field));
                }
                *passes_on_screen.entry(screen_id.clone()).or_default() += 1;
                if pass_count == 0 && failed == 0 && open == 0 && !report.outcomes.iter().any(holds_an_answer) {
                    unanswered_screens.insert(screen_id, Some(report));
                    continue;
                }
                merge_report(&mut whole, report);
                if pass_count == 0 {
                    screens_filled += 1;
                }

                if failed > 0 {
                    break 'screens End::Stopped(format!(
                        "Maverick could not enter {failed} of its answers on this page. Fix them in the tab, then \
                         click Let Maverick finish."
                    ));
                }
                if open > 0 {
                    break 'screens End::Stopped(format!(
                        "{open} required field{} need{} your answer. Fill {} in the tab, then click Let Maverick finish.",
                        if open == 1 { "" } else { "s" },
                        if open == 1 { "s" } else { "" },
                        if open == 1 { "it" } else { "them" },
                    ));
                }
                // Always re-scan after filling so conditional fields revealed by answers or fields
                // added after a resume upload get picked up on the next pass.
                continue;
            }

            // If we already filled this screen (and no new conditional fields appeared) and only
            // Submit remains, stop cleanly for the user.
            if already_filled && has_submit && !has_next {
                break 'screens if screens_filled > 1 { End::Review } else { End::Page };
            }
            // If we're on a review screen (0 fields, Submit visible, no Next/Apply), stop for the user.
            if !has_fields && has_submit && !has_next && screens_filled > 0 {
                break 'screens End::Review;
            }

            let action = match decider.decide(&snapshot, already_filled, answers).await {
                Ok(action) => action,
                Err(problem) => {
                    // If the model couldn't be reached on a screen with fields, still try filling
                    // standard answers deterministically before stopping.
                    if has_fields && !already_filled {
                        probe_comboboxes(page, &mut snapshot.fields).await?;
                        let (report, _, _) =
                            run_page_fill(page, answers, &snapshot, &job_title, &job_description, &HashMap::new())
                                .await?;
                        merge_report(&mut whole, report);
                    }
                    whole.model_problem = whole.model_problem.or(Some(problem));
                    break 'screens End::Stopped(
                        "Maverick could not ask the model how to continue on this page. Review the tab yourself."
                            .into(),
                    );
                }
            };

            match action {
                ScreenAction::Fill { role_overrides } => {
                    if !has_fields || already_filled {
                        break 'screens if screens_filled > 0 {
                            End::Review
                        } else {
                            End::Stopped("Maverick did not find any form fields to fill on this page.".into())
                        };
                    }
                    probe_comboboxes(page, &mut snapshot.fields).await?;
                    let target = if pass_count > 0 {
                        snapshot_only_unprocessed(&snapshot, &screen_id, &processed_fields)
                    } else {
                        snapshot.clone()
                    };
                    let (report, failed, open) =
                        run_page_fill(page, answers, &target, &job_title, &job_description, &role_overrides).await?;
                    merge_report(&mut whole, report);
                    for field in &target.fields {
                        processed_fields.insert(field_key(&screen_id, field));
                    }
                    *passes_on_screen.entry(screen_id).or_default() += 1;
                    if pass_count == 0 {
                        screens_filled += 1;
                    }

                    if failed > 0 {
                        break 'screens End::Stopped(format!(
                            "Maverick could not enter {failed} of its answers on this page. Fix them in the tab, \
                             then click Let Maverick finish."
                        ));
                    }
                    if open > 0 {
                        break 'screens End::Stopped(format!(
                            "{open} required field{} need{} your answer. Fill {} in the tab, then click Let Maverick \
                             finish.",
                            if open == 1 { "" } else { "s" },
                            if open == 1 { "s" } else { "" },
                            if open == 1 { "it" } else { "them" },
                        ));
                    }
                }
                ScreenAction::Click { button_id, reason } => {
                    let Some(button) = snapshot.buttons.iter().find(|button| button.id == button_id) else {
                        break 'screens End::Stopped(format!(
                            "Maverick could not find the button to continue ({reason}). Finish the form in the tab."
                        ));
                    };
                    // Hard Rust guard: never press a final Submit button on an unconfigured site.
                    if is_final_submit(&button.text, has_fields) {
                        break 'screens if screens_filled > 0 {
                            End::Review
                        } else {
                            End::Stopped(
                                "Maverick stopped before pressing Submit. Review the tab and submit it yourself."
                                    .into(),
                            )
                        };
                    }
                    let opening = !has_fields && screens_filled == 0;
                    match may_press(
                        button,
                        opening,
                        names_a_later_review(&snapshot.step_lists) || oracle::is_apply_step(&snapshot.url),
                    ) {
                        Press::Allowed => {}
                        Press::MayBeTheLastStep => {
                            break 'screens End::Stopped(format!(
                                "Maverick did not press {:?}, because it could not tell that this is not the last \
                                 step, where the press would send the application. Press it yourself if it only \
                                 goes on, then click Let Maverick finish.",
                                button.text
                            ));
                        }
                        Press::MaySend => {
                            break 'screens End::Stopped(format!(
                                "Maverick did not press {:?}, because it could send the application. Press it \
                                 yourself if it only goes on, then click Let Maverick finish.",
                                button.text
                            ));
                        }
                    }
                    if button.disabled {
                        break 'screens End::Stopped(format!(
                            "{:?} is disabled on this page. Check the tab for missing fields.",
                            button.text
                        ));
                    }
                    if !clicked_buttons.insert((fingerprint.clone(), button_id.clone())) {
                        break 'screens End::Stopped(
                            "The page did not advance after clicking the next button. Check the tab for errors.".into(),
                        );
                    }
                    // Links with target="_blank" would open an untracked tab; navigate this tab directly.
                    if button.opens_new_tab
                        && let Some(href) = button.href.as_deref()
                        && href != snapshot.url
                        && is_posting(href)
                    {
                        page.navigate(href)
                            .await
                            .map_err(during(format!("opening {:?}", button.text)))?;
                        continue;
                    }
                    let locator = element_locator(&button.text, &button.id);
                    if let Err(error) = click_same_tab(page, &locator).await {
                        if error.ends_the_work() {
                            return Err(during(format!("clicking {:?}", button.text))(error));
                        }
                        break 'screens End::Stopped(format!(
                            "Maverick could not click {:?}: {error}. Continue in the tab.",
                            button.text
                        ));
                    }
                    // Wait for the screen to react; if nothing changed and errors appeared, stop.
                    let after = wait_for_change(page, &fingerprint).await?;
                    if looks_submitted(&snapshot.url, &snapshot.title, &after.url, &after.title)
                        || (title_looks_submitted(&after.heading) && !title_looks_submitted(&snapshot.heading))
                    {
                        break 'screens End::MaybeSent(format!(
                            "This site took {:?} as the last step, and now says the application went through. Check \
                             the tab, then mark the posting submitted.",
                            button.text
                        ));
                    }
                    if after.captcha && !snapshot.captcha && screen_key(&after) == screen_key(&snapshot) {
                        break 'screens End::Stopped(
                            "The site shows a check that you are human. Solve it in the tab, then click Let Maverick \
                             finish."
                                .into(),
                        );
                    }
                    // A field error can change the fingerprint without advancing the form.
                    if screen_key(&after) == screen_key(&snapshot) && !opening {
                        let key = screen_key(&snapshot);
                        if after.step_lists == snapshot.step_lists
                            && after.fields.iter().any(|field| {
                                !field.validation.is_empty() && snapshot.fields.iter().any(|old| old.id == field.id)
                            })
                        {
                            if repaired_screens.insert(key) && repair(page, answers, &snapshot, &mut whole).await? {
                                clicked_buttons.remove(&(fingerprint, button_id));
                                continue;
                            }
                            break 'screens End::Stopped(
                                "The site still rejects an answer. Check the highlighted fields in the tab.".into(),
                            );
                        }
                        if after
                            .errors
                            .iter()
                            .any(|error| error.to_lowercase().contains("captcha"))
                        {
                            break 'screens End::Stopped(format!(
                                "The site's own check for bots turned Maverick away. Press {:?} in the tab yourself, \
                                 then click Let Maverick finish.",
                                button.text
                            ));
                        }
                        if !after.errors.is_empty() {
                            break 'screens End::Stopped(format!("The page did not advance: {}", after.errors[0]));
                        }
                    }
                    if after.fingerprint() == fingerprint {
                        let problem = after
                            .errors
                            .first()
                            .map(|error| format!("The page did not move on and says: {error}"))
                            .unwrap_or_else(|| {
                                format!(
                                    "The page did not change after clicking {:?}. Check the tab for missing fields.",
                                    button.text
                                )
                            });
                        break 'screens End::Stopped(problem);
                    }
                }
                ScreenAction::Stop { reason, at_review } => {
                    if at_review && screens_filled > 0 {
                        break 'screens End::Review;
                    }
                    break 'screens End::Stopped(reason);
                }
            }
        }
        End::Stopped("Maverick hit its page limit before reaching the end of the application. Review the tab.".into())
    };

    for report in unanswered_screens.into_values().flatten() {
        merge_report(&mut whole, report);
    }
    whole.end = if matches!(end, End::Page) && !whole.outcomes.iter().any(holds_an_answer) {
        End::Stopped("Maverick did not find a field it could fill on this page. Check it in the tab.".into())
    } else {
        end
    };
    whole.note = Some(GENERIC_NOTE.to_owned());
    Ok((System::Generic, whole))
}

fn same_question(left: &str, right: &str) -> bool {
    let label = |s: &str| {
        let s = s.trim();
        let s = s
            .split_once("No location found.")
            .map(|(prefix, _)| prefix)
            .filter(|prefix| {
                prefix
                    .trim_end_matches(['✱', '*', ' '])
                    .eq_ignore_ascii_case("Current location")
            })
            .unwrap_or(s);
        normalize(s.trim_end_matches(['✱', '*', ' ', ':']))
    };
    !left.is_empty() && label(left) == label(right)
}

fn entered_by_maverick(field: &ScannedField, whole: &Report) -> bool {
    field.held
        && whole.outcomes.iter().any(|outcome| {
            let FieldResult::Filled { shown, .. } = &outcome.result else {
                return false;
            };
            same_question(&field.label, &outcome.title) && shown.split_whitespace().eq(field.value.split_whitespace())
        })
}

/// Only extend an application if a value Maverick entered identifies exactly one form.
fn followups(snapshot: &Snapshot, whole: &Report) -> Option<(String, Form)> {
    let mut forms = snapshot
        .fields
        .iter()
        .filter(|field| !field.form_id.is_empty() && entered_by_maverick(field, whole))
        .map(|field| &field.form_id);
    let form_id = forms.next()?;
    if forms.any(|id| id != form_id) {
        return None;
    }
    let mut form = build_form(snapshot, &pick_job_title(snapshot), "", &HashMap::new());
    form.fields = form
        .fields
        .into_iter()
        .zip(&snapshot.fields)
        .filter(|(_, field)| {
            &field.form_id == form_id
                && field.required
                && !field.held
                && !field.label.is_empty()
                && field.widget != "file"
                && !whole
                    .outcomes
                    .iter()
                    .any(|outcome| same_question(&field.label, &outcome.title))
        })
        .map(|(target, _)| target)
        .collect();
    Some((form_id.clone(), form))
}

/// A configured form's API can omit questions revealed by an earlier answer.
pub(crate) async fn fill_followups(page: &Page, answers: &Answers, whole: &mut Report) -> Result<(), FillError> {
    let mut origin = None;
    for pass in 0..=MAX_PASSES_PER_SCREEN {
        let mut snapshot = scan_page(page).await?;
        if snapshot.sign_in || snapshot.captcha || snapshot.closed {
            return Ok(());
        }
        let Some((id, mut form)) = followups(&snapshot, whole) else {
            return Ok(());
        };
        let key = (snapshot.document_id.clone(), snapshot.url.clone(), id);
        if origin.as_ref().is_some_and(|first| first != &key) {
            return Err(FillError::Changed(
                "The application changed while checking follow-up questions.".into(),
            ));
        }
        origin = Some(key);
        if form.fields.is_empty() {
            return Ok(());
        }
        if pass == MAX_PASSES_PER_SCREEN {
            whole.end = End::Stopped("More required questions appeared. Check the new fields in the tab.".into());
            return Ok(());
        }
        read_dropdowns(page, &mut snapshot, &mut form.fields).await?;
        let step = apply::fill_form(page, answers, form, &GenericEnter::new(&snapshot)).await?;
        merge_report(whole, step);
        tokio::time::sleep(LOOK_GAP).await;
    }
    Ok(())
}

/// Opens the dropdowns behind `asked` and puts their options into the questions, so that an answer
/// is one the list offers.
async fn read_dropdowns(page: &Page, snapshot: &mut Snapshot, asked: &mut [Field]) -> Result<(), FillError> {
    let is_asked = |control: &&mut ScannedField| asked.iter().any(|field| field.path == control.id);
    probe_comboboxes(page, snapshot.fields.iter_mut().filter(is_asked)).await?;
    for field in asked {
        if let Some(control) = snapshot.fields.iter().find(|control| control.id == field.path)
            && !control.options.is_empty()
        {
            field.question.kind = infer_kind(control, field.question.role);
        }
    }
    Ok(())
}

/// Only correct fields the same page now rejects. A changed document, an unrelated
/// control, a challenge, or a stale error cannot authorize another button press.
pub(crate) async fn repair(
    page: &Page,
    answers: &Answers,
    before: &Snapshot,
    whole: &mut Report,
) -> Result<bool, FillError> {
    let mut current = scan_page(page).await?;
    if current.url.is_empty()
        || before.document_id != current.document_id
        || screen_key(before) != screen_key(&current)
        || current.sign_in
        || current.closed
        || current.captcha
        || before.step_lists != current.step_lists
    {
        return Ok(false);
    }
    // Do not send the text of the completed application as a job description.
    let mut form = build_form(&current, &pick_job_title(&current), "", &HashMap::new());
    let mut rejected = Vec::new();
    for (field, control) in form.fields.iter().zip(&current.fields) {
        if control.validation.is_empty() {
            continue;
        }
        let Some(old) = before.fields.iter().find(|old| {
            old.id == control.id
                && old.label == control.label
                && old.widget == control.widget
                && old.form_id == control.form_id
                && old.name == control.name
                && old.section == control.section
        }) else {
            return Ok(false);
        };
        let title = field.question.title.to_lowercase();
        let known = whole
            .outcomes
            .iter()
            .any(|outcome| same_question(&field.question.title, &outcome.title));
        let in_application = !old.form_id.is_empty()
            && before
                .fields
                .iter()
                .any(|other| other.form_id == old.form_id && entered_by_maverick(other, whole));
        if title.is_empty()
            || matches!(field.question.kind, Kind::File | Kind::Unsupported(_))
            || ["password", "verification code", "one-time code", "captcha"]
                .iter()
                .any(|word| title.contains(word))
            || (!known && !in_application)
            || (old.held && !entered_by_maverick(old, whole))
            || (control.held && control.value != old.value)
        {
            return Ok(false);
        }
        let mut target = field.clone();
        target.held = false;
        rejected.push(target);
    }
    if rejected.is_empty() {
        return Ok(false);
    }
    read_dropdowns(page, &mut current, &mut rejected).await?;
    form.fields = rejected;
    let report = apply::fill_form(page, answers, form, &GenericEnter::new(&current)).await?;
    let entered = report.model_problem.is_none()
        && report
            .outcomes
            .iter()
            .all(|outcome| matches!(outcome.result, FieldResult::Filled { .. }));
    merge_report(whole, report);
    if !entered {
        return Ok(false);
    }
    tokio::time::sleep(LOOK_GAP).await;
    let after = scan_page(page).await?;
    Ok(after.document_id == current.document_id
        && screen_key(&after) == screen_key(&current)
        && after.step_lists == current.step_lists
        && !after.captcha
        && !after.sign_in
        && !after.closed
        && after.errors.is_empty()
        && after.fields.len() == current.fields.len()
        && after.fields.iter().zip(&current.fields).all(|(now, old)| {
            now.id == old.id
                && now.label == old.label
                && now.form_id == old.form_id
                && now.widget == old.widget
                && now.validation.is_empty()
                && (!old.validation.is_empty() || now.value == old.value)
        }))
}

async fn run_page_fill(
    page: &Page,
    answers: &Answers,
    snapshot: &Snapshot,
    job_title: &str,
    job_description: &str,
    role_overrides: &HashMap<String, Role>,
) -> Result<(Report, usize, usize), FillError> {
    let form = build_form(snapshot, job_title, job_description, role_overrides);
    let system = GenericEnter::new(snapshot);

    let report = apply::fill_form(page, answers, form, &system).await?;
    let failed = report
        .outcomes
        .iter()
        .filter(|outcome| matches!(outcome.result, FieldResult::Failed(_)))
        .count();
    let open = report.outcomes.iter().filter(|outcome| outcome.is_open()).count();
    Ok((report, failed, open))
}

fn holds_an_answer(outcome: &apply::Outcome) -> bool {
    matches!(
        outcome.result,
        FieldResult::Filled { .. } | FieldResult::Left(crate::answers::Unanswered::Held)
    )
}

/// True when the fields on a page Maverick could answer nothing on are not an application: they are
/// few, none is required or takes a file, and the page offers to open the application. Job sites
/// keep a search box and a share link beside a posting, and there "Apply" opens the form instead of
/// sending it.
fn only_beside_a_posting(snapshot: &Snapshot) -> bool {
    snapshot.fields.len() <= MOST_FIELDS_BESIDE_A_POSTING
        && snapshot
            .fields
            .iter()
            .all(|field| !field.required && field.widget != "file" && field.widget != "email")
        && snapshot.buttons.iter().any(|button| has_word(&button.text, "apply"))
        && !snapshot
            .buttons
            .iter()
            .any(|button| is_final_submit(&button.text, false))
}

fn merge_report(whole: &mut Report, step: Report) {
    whole.model_problem = whole.model_problem.take().or(step.model_problem);
    whole.outcomes.extend(step.outcomes);
}

fn pick_job_title(snapshot: &Snapshot) -> String {
    if !snapshot.heading.is_empty() {
        snapshot.heading.clone()
    } else {
        snapshot.title.clone()
    }
}

/// Checks the current tab URL and all frame URLs (including cross-origin iframes) for one of
/// Maverick's configured application systems.
/// Returns `Some((system, None))` when the top frame itself is on `system`, or
/// `Some((system, Some(url)))` when a child iframe is on `system` and the tab should navigate there.
async fn detect_configured(page: &Page) -> Result<Option<(System, Option<String>)>, FillError> {
    let urls = match page.frame_urls().await {
        Ok(urls) => urls,
        Err(error) if error.ends_the_work() => return Err(during("inspecting frames")(error)),
        Err(_) => Vec::new(),
    };
    Ok(configured_in_urls(&urls))
}

async fn detect_configured_from_snapshot(
    page: &Page,
    snapshot: &Snapshot,
) -> Result<Option<(System, Option<String>)>, FillError> {
    if let Some(found) = detect_configured(page).await? {
        return Ok(Some(found));
    }
    let mut urls = Vec::with_capacity(1 + snapshot.iframe_urls.len());
    urls.push(snapshot.url.clone());
    urls.extend(snapshot.iframe_urls.iter().cloned());
    Ok(configured_in_urls(&urls))
}

/// Given `[top_url, child_frame_url_1, ...]`, returns a configured system if the top frame or any
/// child frame matches one.
fn configured_in_urls(urls: &[String]) -> Option<(System, Option<String>)> {
    let top = urls.first()?;
    if let Some(system) = System::configured(top) {
        return Some((system, None));
    }
    for frame_url in urls.iter().skip(1) {
        if let Some(system) = System::configured(frame_url) {
            let target = system.form_address(frame_url).unwrap_or_else(|| frame_url.clone());
            return Some((system, Some(target)));
        }
    }
    None
}

/// Waits until two consecutive scans agree on the screen's structure, so SPAs finish rendering.
async fn settled_snapshot(page: &Page) -> Result<Snapshot, FillError> {
    let started = Instant::now();
    let mut deadline = started + SCREEN_WAIT;
    let mut last_key = String::new();
    let mut steady = 0u32;
    let mut last_snapshot = None;
    loop {
        match scan_page(page).await {
            Ok(snapshot) => {
                let key = snapshot.fingerprint();
                let drawing = oracle::still_drawing(&snapshot);
                if drawing {
                    deadline = started + oracle::STEP_WAIT;
                }
                // A screen with nothing on it is most often a page that has not drawn yet.
                let blank = snapshot.fields.is_empty()
                    && snapshot.buttons.is_empty()
                    && !(snapshot.closed || snapshot.captcha || snapshot.sign_in);
                if key == last_key {
                    steady += 1;
                    if steady >= STEADY_LOOKS && !drawing && (!blank || started.elapsed() >= BLANK_SCREEN_WAIT) {
                        return Ok(snapshot);
                    }
                } else {
                    last_key = key;
                    steady = 1;
                }
                last_snapshot = Some(snapshot);
            }
            Err(FillError::Interrupted { error, .. }) if error.ends_the_work() => {
                return Err(during("reading the page")(error));
            }
            Err(_) => {
                steady = 0;
            }
        }
        if Instant::now() >= deadline {
            return match last_snapshot {
                Some(snapshot) => Ok(snapshot),
                None => scan_page(page).await,
            };
        }
        tokio::time::sleep(LOOK_GAP).await;
    }
}

/// Waits briefly for the page's fingerprint to change after a click, then settles.
async fn wait_for_change(page: &Page, before: &str) -> Result<Snapshot, FillError> {
    let started = Instant::now();
    let mut wait = Duration::from_secs(6);
    while started.elapsed() < wait {
        tokio::time::sleep(LOOK_GAP).await;
        if let Ok(snapshot) = scan_page(page).await {
            if snapshot.fingerprint() != before {
                return settled_snapshot(page).await;
            }
            if oracle::is_apply_step(&snapshot.url) {
                wait = oracle::STEP_WAIT;
            }
        }
    }
    settled_snapshot(page).await
}

/// For unloaded custom comboboxes (such as React Select or MUI Select that mount options only when
/// opened), clicks each one briefly to read its options before `apply::fill_form` runs.
async fn probe_comboboxes(page: &Page, fields: impl IntoIterator<Item = &mut ScannedField>) -> Result<(), FillError> {
    for field in fields {
        if field.widget != "combobox" || field.held || !field.options.is_empty() {
            continue;
        }
        // Location/search boxes usually load options only after typing; leave them as Location/Search.
        if looks_like_location(&field.label) {
            continue;
        }
        let locator = element_locator(&field.label, &field.id);
        let offered = offered_options_script(&locator);
        // What shows before the list opens belongs to the page, not to the list.
        let Ok(before) = page.evaluate(&offered).await else {
            continue;
        };
        let before: Vec<String> = serde_json::from_value(before).unwrap_or_default();
        // The list read before this one can move the page as it closes, so that the click opens
        // another list. Its options must not pass for this one's.
        let closed = format!("({})?.getAttribute('aria-expanded') === 'false'", locator.as_script());
        let mut found: Vec<String> = Vec::new();
        for _ in 0..2 {
            if click_or_js(page, &locator).await.is_err() {
                break;
            }
            if settles(page, &format!("!({closed})")).await.unwrap_or(false) {
                found = options_shown(page, &offered, &before).await;
                break;
            }
            let _ = page.press(Key::Escape).await;
        }
        let _ = page.press(Key::Escape).await;
        if !found.is_empty() && found.len() <= COMBOBOX_MAX_OPTIONS {
            field.options = found
                .into_iter()
                .map(|label| ScannedOption {
                    value: label.clone(),
                    label,
                    id: None,
                })
                .collect();
        }
    }
    Ok(())
}

/// The options an opened list shows once they stop changing, without those in `before`.
async fn options_shown(page: &Page, offered: &str, before: &[String]) -> Vec<String> {
    let deadline = Instant::now() + OPTIONS_WAIT;
    let mut found: Vec<String> = Vec::new();
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(80)).await;
        if let Ok(value) = page.evaluate(offered).await
            && let Ok(mut options) = serde_json::from_value::<Vec<String>>(value)
        {
            options.retain(|option| !before.contains(option));
            // A list can draw its options a few at a time.
            let settled = !options.is_empty() && options == found;
            found = options;
            if settled {
                break;
            }
        }
    }
    found
}

/// Picks the first large cross-origin iframe on a fieldless page that looks like an embedded
/// application form (excluding CAPTCHA, chat, video, and ad/tracker embeds).
fn embed_form_url(snapshot: &Snapshot, visited: &HashSet<String>) -> Option<String> {
    const IGNORED_HOSTS: [&str; 16] = [
        "google.com",
        "gstatic.com",
        "recaptcha.net",
        "hcaptcha.com",
        "challenges.cloudflare.com",
        "youtube.com",
        "youtu.be",
        "vimeo.com",
        "intercom.io",
        "drift.com",
        "hubspot.com",
        "doubleclick.net",
        "googletagmanager.com",
        "facebook.com",
        "twitter.com",
        "x.com",
    ];
    snapshot
        .form_iframes
        .iter()
        .find(|url| {
            !visited.contains(url.as_str())
                && url.as_str() != snapshot.url
                && is_posting(url)
                && host_of(url).is_some_and(|host| {
                    let lower = host.to_lowercase();
                    !IGNORED_HOSTS
                        .iter()
                        .any(|ignored| lower == *ignored || lower.ends_with(&format!(".{ignored}")))
                })
        })
        .cloned()
}

fn screen_key(snapshot: &Snapshot) -> String {
    format!("{}|{}", snapshot.url, snapshot.heading)
}

fn field_key(screen_id: &str, field: &ScannedField) -> String {
    format!(
        "{}|{}|{}|{}|{}",
        screen_id,
        field.widget,
        normalize(&field.section),
        normalize(&field.label),
        field.name.to_lowercase()
    )
}

fn snapshot_only_unprocessed(snapshot: &Snapshot, screen_id: &str, processed: &HashSet<String>) -> Snapshot {
    let mut filtered = snapshot.clone();
    filtered
        .fields
        .retain(|field| !field.held && !processed.contains(&field_key(screen_id, field)));
    filtered
}

/// True when the screen has work or education fields that deterministic role inference could not
/// assign, so model role disambiguation helps (for both single and repeating blocks).
fn needs_role_disambiguation(snapshot: &Snapshot, answers: &Answers) -> bool {
    if answers.work.is_empty() && answers.education.is_empty() {
        return false;
    }
    let roles = infer_roles_for_snapshot(snapshot);
    snapshot.fields.iter().zip(roles).any(|(field, role)| {
        if role.is_some() || field.held {
            return false;
        }
        let context = format!("{} {}", field.section, field.label).to_lowercase();
        context.contains("work experience")
            || context.contains("employment")
            || context.contains("education")
            || context.contains("job title")
            || context.contains("school")
            || context.contains("degree")
    })
}

/// True when a button's text indicates final application submission.
/// On a page with form fields, bare "Apply" / "Apply now" is also treated as a submit button;
/// on a job description page with no form fields, "Apply" opens the form instead.
pub fn is_final_submit(label: &str, has_fields: bool) -> bool {
    let lower = normalize(label);
    if lower.is_empty() {
        return false;
    }
    if lower.contains("submit") {
        return true;
    }
    const ALWAYS_SUBMIT: [&str; 9] = [
        "send my application",
        "send your application",
        "send job application",
        "send application",
        "complete application",
        "finish application",
        "confirm application",
        "finish and apply",
        "confirm and apply",
    ];
    if ALWAYS_SUBMIT.iter().any(|phrase| lower.contains(phrase)) {
        return true;
    }
    if has_fields {
        const FORM_SUBMIT: [&str; 4] = ["apply", "apply now", "apply for this job", "send"];
        if FORM_SUBMIT.contains(&lower.as_str()) {
            return true;
        }
    }
    false
}

/// True for a button whose words only say that it goes on. They do not say where to: on the last
/// step of a form such a button sends the application.
fn is_advance_button(label: &str) -> bool {
    starts_with_any(
        label,
        &[
            "next",
            "continue",
            "save and continue",
            "save & continue",
            "save and next",
            "save & next",
            "go to next",
            "proceed",
        ],
    )
}

/// True for a button whose words say it leads to the review, the page an application is sent from.
/// "Review and submit" is a Submit: `is_final_submit` takes it first.
fn leads_to_review(label: &str) -> bool {
    starts_with_any(label, &["review"])
}

/// What the code answers when the model asks for a button.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Press {
    Allowed,
    /// The button only says it goes on, and the page does not show that a review comes later.
    MayBeTheLastStep,
    /// The button's words say it sends, or say nothing Maverick knows.
    MaySend,
}

/// Whether Maverick may press a button the model picked. Words it does not know count as a Submit.
/// `opening` says nothing is filled yet and the page has no fields, so "Apply" opens the form.
/// `review_later` says the page's own list of steps names a review after the current step.
fn may_press(button: &ScannedButton, opening: bool, review_later: bool) -> Press {
    if is_final_submit(&button.text, !opening) {
        return Press::MaySend;
    }
    if leads_to_review(&button.text) || starts_with_any(&button.text, &["add"]) {
        return Press::Allowed;
    }
    // A link on a page with no fields goes to another address. It sends no form.
    if opening && button.href.is_some() {
        return Press::Allowed;
    }
    // A page the user hands back can be the last one, with no fields left on it. So a button
    // that only goes on needs the same proof there as on a form.
    if is_advance_button(&button.text) {
        return if review_later {
            Press::Allowed
        } else {
            Press::MayBeTheLastStep
        };
    }
    let label = normalize(&button.text);
    let opens = opening
        && (has_word(&label, "apply")
            || label.ends_with("interested")
            || starts_with_any(
                &label,
                &[
                    "start", "begin", "accept", "agree", "allow", "got it", "reject", "decline",
                ],
            ));
    if opens { Press::Allowed } else { Press::MaySend }
}

/// True when a step's name says the application is looked over or sent on it.
fn names_review(label: &str) -> bool {
    ["review", "summary", "preview", "submit", "submission"]
        .iter()
        .any(|word| has_word(label, word))
}

/// True when a step's name says the application is already sent on it.
fn names_the_end(label: &str) -> bool {
    [
        "confirm",
        "confirmation",
        "done",
        "complete",
        "completed",
        "finish",
        "finished",
        "thanks",
        "thank",
        "success",
    ]
    .iter()
    .any(|word| has_word(label, word))
}

/// True when the page proves that the current step is not the one that sends the application:
/// every list of steps on it marks one current step, and names a review or submit step after it
/// and none at or before it.
///
/// A later step alone is no proof. A site can send the application on one step and show an
/// assessment or a confirmation as the steps after it. A step named for the review or the submit
/// is where the site itself says the application is sent, so a press before it only goes on.
///
/// A list of how the company hires ("Apply, Review, Interview, Offer") is not a list of the
/// form's steps, so nothing but the end of the form may follow the review.
pub fn names_a_later_review(lists: &[StepList]) -> bool {
    !lists.is_empty()
        && lists.iter().all(|list| {
            let (upto, later) = list.labels.split_at((list.current + 1).min(list.labels.len()));
            let Some(review) = later.iter().position(|label| names_review(label)) else {
                return false;
            };
            list.current < list.labels.len()
                && !upto.iter().any(|label| names_review(label))
                && later[review..]
                    .iter()
                    .all(|label| names_review(label) || names_the_end(label))
        })
}

fn has_word(label: &str, wanted: &str) -> bool {
    normalize(label)
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| word == wanted)
}

/// True when the label's first words are one of `openings`, past any leading "+" or arrow.
fn starts_with_any(label: &str, openings: &[&str]) -> bool {
    let lower = normalize(label);
    let lower = lower.trim_start_matches(|c: char| !c.is_alphanumeric());
    openings.iter().any(|opening| {
        lower
            .strip_prefix(opening)
            .is_some_and(|rest| !rest.starts_with(char::is_alphanumeric))
    })
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    #[serde(default)]
    pub document_id: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub heading: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub iframe_urls: Vec<String>,
    /// Visible cross-origin iframes large enough to hold an embedded application form.
    #[serde(default)]
    pub form_iframes: Vec<String>,
    #[serde(default)]
    pub closed: bool,
    #[serde(default)]
    pub captcha: bool,
    #[serde(default)]
    pub sign_in: bool,
    #[serde(default)]
    pub errors: Vec<String>,
    #[serde(default)]
    pub buttons: Vec<ScannedButton>,
    #[serde(default)]
    pub fields: Vec<ScannedField>,
    /// Each list of steps the page shows with exactly one step marked as the current one.
    #[serde(default)]
    pub step_lists: Vec<StepList>,
}

/// A page's own list of its steps, in order.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StepList {
    pub labels: Vec<String>,
    /// The place in `labels` of the step the page marks as the current one.
    pub current: usize,
}

impl Snapshot {
    fn fingerprint(&self) -> String {
        let mut out = String::new();
        let _ = write!(out, "{}|{}|", self.url, self.heading);
        for field in &self.fields {
            let _ = write!(out, "{}:{}:{},", field.widget, field.label, field.required);
        }
        out.push('|');
        for button in &self.buttons {
            let _ = write!(out, "{}:{},", button.text, button.disabled);
        }
        out.push('|');
        for error in &self.errors {
            let _ = write!(out, "{error},");
        }
        if self.captcha {
            out.push_str("|captcha");
        }
        out
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ScannedButton {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub href: Option<String>,
    #[serde(default)]
    pub opens_new_tab: bool,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ScannedField {
    pub id: String,
    pub widget: String,
    #[serde(default)]
    pub html_id: String,
    #[serde(default)]
    pub form_id: String,
    #[serde(default)]
    pub constraints: String,
    #[serde(default)]
    pub validation: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub section: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub held: bool,
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub autocomplete: String,
    /// Whether this is the name box that signs an Oracle application.
    #[serde(default)]
    pub oracle_signature: bool,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub options: Vec<ScannedOption>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ScannedOption {
    pub label: String,
    #[serde(default)]
    pub value: String,
    /// Element id in `window.__maverickElements` for radio/checkbox options.
    #[serde(default)]
    pub id: Option<String>,
}

pub(crate) async fn scan_page(page: &Page) -> Result<Snapshot, FillError> {
    let raw = page
        .evaluate(SCAN_PAGE_SCRIPT)
        .await
        .map_err(during("reading the application page"))?;
    serde_json::from_value(raw).map_err(|error| FillError::UnexpectedForm(error.to_string()))
}

/// Match a platform field to a live control. A repeated label alone is ambiguous. Never
/// let the model choose a selector, or fall back to the position of a field on the page.
impl Snapshot {
    pub(crate) fn control(&self, field: &Field) -> Option<&ScannedField> {
        let title = normalize(field.question.title.trim_end_matches(['*', ' ', ':']));
        let same_label =
            |item: &ScannedField| !title.is_empty() && normalize(item.label.trim_end_matches(['*', ' ', ':'])) == title;
        let mut exact = self.fields.iter().filter(|item| {
            !field.path.is_empty()
                && (item.html_id == field.path
                    || item.name == field.path
                    || (item.id == field.path && same_label(item)))
        });
        if let Some(item) = exact.next() {
            return exact.next().is_none().then_some(item);
        }
        let mut labeled = self.fields.iter().filter(|item| same_label(item));
        let item = labeled.next()?;
        labeled.next().is_none().then_some(item)
    }
}

pub(crate) async fn enter_control(
    page: &Page,
    control: &ScannedField,
    field: &Field,
    answer: &Answer,
) -> Result<String, Problem> {
    let mut target = field.clone();
    target.path = control.id.clone();
    let system = GenericEnter {
        fields: HashMap::from([(target.path.clone(), control.clone())]),
    };
    system.enter(page, &target, answer).await
}

/// Converts a scanned page snapshot into Maverick's `apply::Form`.
pub fn build_form(
    snapshot: &Snapshot,
    job_title: &str,
    job_description: &str,
    role_overrides: &HashMap<String, Role>,
) -> Form {
    let inferred_roles = infer_roles_for_snapshot(snapshot);
    let fields = snapshot
        .fields
        .iter()
        .zip(inferred_roles)
        .map(|(scanned, inferred)| {
            // The model never decides which box takes the signature.
            let role = role_overrides
                .get(&scanned.id)
                .copied()
                .filter(|_| inferred != Some(Role::OracleSignature))
                .or(inferred);
            let kind = infer_kind(scanned, role);
            let title = if scanned.label.is_empty() {
                humanize_name(&scanned.name)
            } else {
                scanned.label.clone()
            };
            Field {
                path: scanned.id.clone(),
                required: scanned.required,
                held: scanned.held,
                question: Question { title, kind, role },
            }
        })
        .collect();
    Form {
        job: job_title.to_owned(),
        description: job_description.to_owned(),
        fields,
    }
}

/// Infers `Role` for every field in DOM order. Repeated blocks count up from the user's latest job
/// or school: `Role::Work(0, ...)`, `Role::Work(1, ...)` and so on.
fn infer_roles_for_snapshot(snapshot: &Snapshot) -> Vec<Option<Role>> {
    let (mut jobs, mut schools) = (Blocks::default(), Blocks::default());
    snapshot
        .fields
        .iter()
        .map(|field| {
            let label = normalize(&field.label);
            if let Some(part) = infer_work_part(field) {
                // A block can ask for the company as "Current company" and the next as "Company".
                let asks = match part {
                    WorkPart::Company => "company",
                    _ => &label,
                };
                let current = matches!(label.as_str(), "current company" | "current employer");
                return Some(Role::Work(jobs.place(asks, &field.section, current), part));
            }
            if let Some(part) = infer_school_part(field) {
                return Some(Role::School(schools.place(&label, &field.section, false), part));
            }
            infer_role(field)
        })
        .collect()
}

/// Counts the work or education blocks of a form. A block ends where a question it already asked
/// comes again. "Start month" and "Start year" are two questions of one block.
#[derive(Default)]
struct Blocks {
    place: usize,
    asked: HashSet<String>,
    /// The section of a block that has asked only for the current company so far.
    alone_in: Option<String>,
}

impl Blocks {
    /// The place of the block that the question `asks` belongs to. `current` marks a question about
    /// the current job, which can stand alone, outside every block.
    fn place(&mut self, asks: &str, section: &str, current: bool) -> usize {
        if self.alone_in.take().is_some_and(|alone| alone != section) {
            self.asked.clear();
        }
        if self.asked.contains(asks) {
            if current {
                return 0;
            }
            self.place += 1;
            self.asked.clear();
        }
        if current && self.asked.is_empty() {
            self.alone_in = Some(section.to_owned());
        }
        self.asked.insert(asks.to_owned());
        self.place
    }
}

fn is_work_section(section: &str) -> bool {
    let lower = normalize(section);
    !lower.contains("education")
        && (lower.contains("work experience")
            || lower.contains("employment")
            || lower.contains("work history")
            || lower.contains("professional experience")
            || lower == "experience"
            || lower.starts_with("experience "))
}

fn is_education_section(section: &str) -> bool {
    let lower = normalize(section);
    lower.contains("education")
        || lower.contains("academic")
        || lower.contains("school")
        || lower.contains("university")
}

fn infer_work_part(field: &ScannedField) -> Option<WorkPart> {
    if field.widget == "file" {
        return None;
    }
    let label = normalize(&field.label);
    let in_section = is_work_section(&field.section);
    match label.as_str() {
        "job title" | "position title" | "role title" => Some(WorkPart::Title),
        "company name" | "employer" | "employer name" | "current employer" | "current company" => {
            Some(WorkPart::Company)
        }
        "i currently work here" | "currently work here" | "current position"
            if matches!(field.widget.as_str(), "checkbox" | "radio") =>
        {
            Some(WorkPart::Current)
        }
        "title" | "role" | "position" if in_section => Some(WorkPart::Title),
        "company" | "organization" if in_section => Some(WorkPart::Company),
        "location" | "city" if in_section => Some(WorkPart::Location),
        "from" | "start date" | "start month" | "start year" if in_section => Some(WorkPart::From),
        "to" | "end date" | "end month" | "end year" if in_section => Some(WorkPart::To),
        "description" | "role description" | "responsibilities" | "summary" if in_section => {
            Some(WorkPart::Description)
        }
        _ => None,
    }
}

fn infer_school_part(field: &ScannedField) -> Option<SchoolPart> {
    if field.widget == "file" {
        return None;
    }
    let label = normalize(&field.label);
    let in_section = is_education_section(&field.section);
    match label.as_str() {
        "school" | "school name" | "university" | "college" | "school or university" | "institution" => {
            Some(SchoolPart::Name)
        }
        "degree" | "highest degree" | "degree type" => Some(SchoolPart::Degree),
        "field of study" | "major" | "discipline" | "area of study" => Some(SchoolPart::Field),
        "gpa" | "overall result (gpa)" | "grade" if in_section || label == "gpa" => Some(SchoolPart::Grade),
        "name" if in_section => Some(SchoolPart::Name),
        "from" | "start date" | "start year" if in_section => Some(SchoolPart::From),
        "to" | "end date" | "end year" | "graduation date" | "graduation year" if in_section => Some(SchoolPart::To),
        _ => None,
    }
}

pub(crate) fn infer_kind(field: &ScannedField, role: Option<Role>) -> Kind {
    let option_labels = || -> Vec<String> {
        field
            .options
            .iter()
            .map(|option| option.label.clone())
            .filter(|label| !label.is_empty())
            .collect()
    };
    match field.widget.as_str() {
        "file" => Kind::File,
        "email" => Kind::Email,
        "tel" => Kind::Phone,
        "textarea" | "contenteditable" => Kind::LongText,
        "date" | "month" => Kind::Date,
        "checkbox" => Kind::YesNo,
        "checkbox_group" => Kind::Choices {
            options: option_labels(),
        },
        "select" | "radio" => {
            let options = option_labels();
            if is_yes_no_options(&options) {
                Kind::YesNo
            } else if options.is_empty() {
                Kind::Text
            } else {
                Kind::Choice { options }
            }
        }
        "combobox" => {
            let options = option_labels();
            if is_yes_no_options(&options) {
                Kind::YesNo
            } else if !options.is_empty() {
                Kind::Choice { options }
            } else if looks_like_location(&field.label) {
                Kind::Location
            } else {
                Kind::Search
            }
        }
        _ => {
            let label = normalize(&field.label);
            let name = field.name.to_lowercase();
            let auto = field.autocomplete.to_lowercase();
            if auto == "email" || label == "email" || label == "email address" || name == "email" {
                Kind::Email
            } else if auto == "tel"
                || label == "phone"
                || label == "phone number"
                || label == "mobile phone"
                || name == "phone"
            {
                Kind::Phone
            } else if role.is_none() && looks_like_location(&field.label) {
                Kind::Location
            } else {
                Kind::Text
            }
        }
    }
}

fn infer_role(field: &ScannedField) -> Option<Role> {
    if field.oracle_signature {
        return Some(Role::OracleSignature);
    }
    let auto = field.autocomplete.trim().to_lowercase();
    let from_auto = match auto.as_str() {
        "given-name" => Some(Role::FirstName),
        "family-name" => Some(Role::LastName),
        "additional-name" => Some(Role::MiddleName),
        "name" => Some(Role::Name),
        "street-address" | "address-line1" => Some(Role::Street),
        "address-level2" => Some(Role::City),
        "address-level1" => Some(Role::Region),
        "postal-code" => Some(Role::PostalCode),
        "country" | "country-name" => Some(Role::Country),
        _ => None,
    };
    if from_auto.is_some() {
        return from_auto;
    }

    let label = normalize(&field.label);
    let name = field.name.to_lowercase();
    if field.widget == "file" {
        let mentions_resume =
            label.contains("resume") || label.contains("cv") || name.contains("resume") || name.contains("cv");
        let mentions_cover = label.contains("cover") || name.contains("cover");
        let mentions_transcript = label.contains("transcript") || name.contains("transcript");
        if mentions_resume && !mentions_cover && !mentions_transcript {
            return Some(Role::Resume);
        }
        return None;
    }

    match label.as_str() {
        "first name" | "given name" => Some(Role::FirstName),
        "last name" | "family name" | "surname" => Some(Role::LastName),
        "legal first name" => Some(Role::LegalFirstName),
        "legal last name" => Some(Role::LegalLastName),
        "middle name" => Some(Role::MiddleName),
        "full name" | "name" => Some(Role::Name),
        "street address" | "address line 1" | "address" => Some(Role::Street),
        "city" => Some(Role::City),
        "state" | "state/province" | "state / province" | "province" => Some(Role::Region),
        "zip" | "zip code" | "postal code" | "zip/postal code" | "zip / postal code" => Some(Role::PostalCode),
        "country" | "country/region" => Some(Role::Country),
        _ => None,
    }
}

fn is_yes_no_options(options: &[String]) -> bool {
    if options.len() != 2 {
        return false;
    }
    let normalized: Vec<String> = options.iter().map(|option| normalize(option)).collect();
    normalized.iter().any(|option| option == "yes") && normalized.iter().any(|option| option == "no")
}

fn looks_like_location(label: &str) -> bool {
    let lower = normalize(label);
    lower == "location"
        || lower == "current location"
        || lower == "city, state"
        || lower.starts_with("location (")
        || lower.contains("where are you located")
}

fn humanize_name(name: &str) -> String {
    name.replace(['_', '-', '.'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// Enters answers into any widget discovered by `SCAN_PAGE_SCRIPT`.
struct GenericEnter {
    fields: HashMap<String, ScannedField>,
}

impl GenericEnter {
    fn new(snapshot: &Snapshot) -> Self {
        let fields = snapshot
            .fields
            .iter()
            .cloned()
            .map(|field| (field.id.clone(), field))
            .collect();
        Self { fields }
    }
}

impl Enter for GenericEnter {
    async fn enter(&self, page: &Page, field: &Field, answer: &Answer) -> Result<String, Problem> {
        let Some(meta) = self.fields.get(&field.path) else {
            return Err(Problem::NotNeeded);
        };
        let locator = element_locator(&field.question.title, &field.path);
        // Oracle's phone and address went in together, and entering one part again empties others.
        if let Some(value) = page.evaluate(&oracle_part_script(&locator)).await?.as_str() {
            return Ok(value.to_owned());
        }
        match (meta.widget.as_str(), answer) {
            ("file", Answer::File(path)) => enter_file(page, &locator, path, field.question.role).await,
            ("checkbox", Answer::YesNo(yes)) => enter_checkbox(page, &locator, *yes).await,
            ("select", Answer::YesNo(yes)) => {
                let wanted = if *yes { "Yes" } else { "No" };
                enter_select(page, &locator, wanted).await
            }
            ("select", Answer::Choice(choice)) => enter_select(page, &locator, choice).await,
            ("radio", Answer::YesNo(yes)) => {
                let wanted = if *yes { "Yes" } else { "No" };
                enter_radio(page, meta, wanted).await
            }
            ("radio", Answer::Choice(choice)) => enter_radio(page, meta, choice).await,
            ("checkbox_group", Answer::Choices(choices)) => enter_checkbox_group(page, meta, choices).await,
            ("combobox", Answer::YesNo(yes)) => {
                let wanted = if *yes { "Yes" } else { "No" };
                enter_combobox(page, &locator, wanted).await
            }
            ("combobox", Answer::Choice(choice) | Answer::Text(choice)) => {
                match enter_combobox(page, &locator, choice).await {
                    // A list of known employers leaves the rest to "Other".
                    Err(Problem::Shows(_)) if has_word(&field.question.title, "employer") => {
                        enter_combobox(page, &locator, "Other").await
                    }
                    entered => entered,
                }
            }
            ("date" | "month", Answer::Date(date)) => {
                let formatted = if meta.widget == "month" {
                    date.strftime("%Y-%m").to_string()
                } else {
                    date.strftime("%Y-%m-%d").to_string()
                };
                enter_native_date(page, &locator, &formatted).await
            }
            (_, Answer::Date(date)) => {
                let formatted = date.strftime("%m/%d/%Y").to_string();
                enter_text(page, &locator, &formatted, meta.widget == "contenteditable").await
            }
            (_, Answer::Text(text)) if field.question.kind == Kind::Location => {
                enter_search_text(page, &locator, text).await
            }
            ("tel", Answer::Text(text)) => enter_phone(page, &locator, text).await,
            (_, Answer::Text(text)) => enter_text(page, &locator, text, meta.widget == "contenteditable").await,
            _ => Err(Problem::Mismatch("answer did not fit the field's widget")),
        }
    }
}

/// What a part of Oracle's phone number or address holds, once it holds something.
fn oracle_part_script(control: &Locator) -> String {
    format!(
        "(() => {{ const e = {}; \
         return e?.closest('.geo-hierarchy-form-element, .phone-row') && e.value?.trim() || null; }})()",
        control.as_script()
    )
}

async fn enter_file(page: &Page, locator: &Locator, path: &Path, role: Option<Role>) -> Result<String, Problem> {
    page.upload(locator, &[path]).await?;
    let has_file = format!("(({})?.files?.length ?? 0) > 0", locator.as_script());
    let deadline = Instant::now() + UPLOAD_WAIT;
    while Instant::now() < deadline {
        if page.evaluate(&has_file).await? == true {
            // Give sites that auto-parse resumes a brief moment to settle before typing other fields.
            if role == Some(Role::Resume) {
                tokio::time::sleep(RESUME_PARSE_WAIT).await;
            }
            let name = path.file_name().and_then(|name| name.to_str()).unwrap_or("uploaded");
            return Ok(name.to_owned());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(Problem::Shows(String::new()))
}

/// Some telephone widgets strip the calling code and show it on a separate button.
/// A local number alone is not evidence that the international number was accepted.
async fn enter_phone(page: &Page, locator: &Locator, text: &str) -> Result<String, Problem> {
    let entered = enter_text(page, locator, text, false).await;
    let Some(international) = text.trim().strip_prefix('+') else {
        return entered;
    };
    let shown = page
        .evaluate(&format!(
            r#"(() => {{
        const field = {};
        for (let box = field?.parentElement, depth = 0; box && depth < 4; box = box.parentElement, depth++) {{
            if (box.querySelectorAll('input[type=tel]').length !== 1) break;
            const button = box.querySelector('button[aria-label*="country for phone" i]');
            if (!button) continue;
            const prefix = button.getAttribute("aria-label").match(/\+(\d+)/)?.[1];
            return {{prefix, number: field.value}};
        }}
        return null;
    }})()"#,
            locator.as_script()
        ))
        .await?;
    if shown.is_null() {
        return entered;
    }
    let code = shown["prefix"].as_str().unwrap_or_default();
    let number = shown["number"].as_str().unwrap_or_default();
    if phone_matches_country(code, number, international) {
        return Ok(format!("+{code} {number}"));
    }
    Err(Problem::Mismatch(
        "the selected country code and number do not match the saved phone",
    ))
}

fn phone_matches_country(code: &str, number: &str, international: &str) -> bool {
    !code.is_empty() && same_phone(&format!("{code}{number}"), international)
}

async fn enter_text(page: &Page, locator: &Locator, text: &str, contenteditable: bool) -> Result<String, Problem> {
    if page.fill(locator, text).await.is_ok() {
        let _ = dispatch_change(page, locator).await;
        if contenteditable {
            let shown = text_of(page, locator).await?;
            return if shown.contains(text.trim()) {
                Ok(shown)
            } else {
                Err(Problem::Shows(shown))
            };
        }
        match expect_value(page, locator, text).await {
            Ok(shown) => return Ok(shown),
            Err(Problem::Shows(shown)) if same_phone(&shown, text) || same_amount(&shown, text) => return Ok(shown),
            Err(_) => {}
        }
    }
    // Fallback for controlled React/Vue inputs that resist focus/selection.
    let set_script = format!(
        r#"(() => {{
            const el = {el};
            if (!el) return null;
            const value = {value};
            if (el.isContentEditable) {{
                el.textContent = value;
            }} else {{
                const proto = el.tagName === "TEXTAREA" ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
                const setter = Object.getOwnPropertyDescriptor(proto, "value")?.set;
                if (setter) setter.call(el, value);
                else el.value = value;
            }}
            el.dispatchEvent(new Event("input", {{ bubbles: true }}));
            el.dispatchEvent(new Event("change", {{ bubbles: true }}));
            el.dispatchEvent(new Event("blur", {{ bubbles: true }}));
            return el.isContentEditable ? el.textContent.trim() : (el.value ?? "");
        }})()"#,
        el = locator.as_script(),
        value = quoted(text),
    );
    let shown = page.evaluate(&set_script).await?;
    let shown = shown.as_str().unwrap_or_default().to_owned();
    if shown == text
        || same_phone(&shown, text)
        || same_amount(&shown, text)
        || (contenteditable && shown.contains(text.trim()))
    {
        Ok(shown)
    } else {
        Err(Problem::Shows(shown))
    }
}

/// True when a site only grouped the digits of a whole number, as in "180,000" for "180000".
fn same_amount(shown: &str, typed: &str) -> bool {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let mut groups = shown.trim().split(',');
    let first = groups.next().unwrap_or_default();
    digits(typed)
        && (1..=3).contains(&first.len())
        && digits(first)
        && groups.all(|group| group.len() == 3 && digits(group))
        && shown.trim().replace(',', "") == typed
}

/// True when a site redrew a phone number its own way, such as "+14155550100" for
/// "+1 415 555 0100": the same digits and nothing but phone punctuation.
fn same_phone(shown: &str, entered: &str) -> bool {
    let phone_only = |text: &str| text.chars().all(|c| c.is_ascii_digit() || " +-().".contains(c));
    let digits = |text: &str| text.chars().filter(char::is_ascii_digit).collect::<String>();
    phone_only(shown) && phone_only(entered) && digits(entered).len() >= 7 && digits(shown) == digits(entered)
}

async fn enter_native_date(page: &Page, locator: &Locator, iso: &str) -> Result<String, Problem> {
    let script = format!(
        r#"(() => {{
            const el = {el};
            if (!el) return null;
            const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
            if (setter) setter.call(el, {iso});
            else el.value = {iso};
            el.dispatchEvent(new Event("input", {{ bubbles: true }}));
            el.dispatchEvent(new Event("change", {{ bubbles: true }}));
            return el.value ?? "";
        }})()"#,
        el = locator.as_script(),
        iso = quoted(iso),
    );
    let shown = page.evaluate(&script).await?;
    let shown = shown.as_str().unwrap_or_default().to_owned();
    if shown == iso {
        Ok(shown)
    } else {
        Err(Problem::Shows(shown))
    }
}

async fn enter_checkbox(page: &Page, locator: &Locator, wanted: bool) -> Result<String, Problem> {
    let checked_expr = format!(
        r#"(() => {{
            const el = {el};
            if (!el) return null;
            if (typeof el.checked === "boolean") return el.checked;
            return (el.getAttribute("aria-checked") ?? el.getAttribute("aria-pressed")) === "true";
        }})()"#,
        el = locator.as_script(),
    );
    let current = page.evaluate(&checked_expr).await?;
    if current.as_bool() == Some(wanted) {
        return Ok(if wanted { "Yes" } else { "No" }.into());
    }
    let target = if wanted { "true" } else { "false" };
    // A site that draws its own box hides the real one, and the middle of its label can be a link
    // that opens the terms. The real box takes a click of its own.
    let hidden = format!(
        r#"(() => {{
            const el = {el};
            if (el?.tagName !== "INPUT" || el.type !== "checkbox" || !el.closest("label")?.querySelector("a, button")) return false;
            const box = el.getBoundingClientRect();
            if (box.width > 0 && box.height > 0 && getComputedStyle(el).opacity !== "0") return false;
            el.click();
            return true;
        }})()"#,
        el = locator.as_script(),
    );
    if page.evaluate(&hidden).await? != true {
        click_or_label(page, locator).await?;
    }
    if settles(page, &format!("({checked_expr}) === {target}")).await? {
        Ok(if wanted { "Yes" } else { "No" }.into())
    } else {
        let after = page.evaluate(&checked_expr).await?;
        Err(Problem::Shows(format!("{after}")))
    }
}

pub(crate) async fn enter_select(page: &Page, locator: &Locator, wanted: &str) -> Result<String, Problem> {
    let script = format!(
        r#"(() => {{
            const el = {el};
            if (!el || el.tagName !== "SELECT") return null;
            const norm = (s) => (s ?? "").replace(/\s+/g, " ").trim().toLowerCase();
            const wanted = norm({wanted});
            const options = [...el.options].filter((opt) => !opt.disabled);
            let match = options.find((opt) => norm(opt.textContent) === wanted);
            if (!match) match = options.find((opt) => norm(opt.value) === wanted);
            if (!match) return {{ matched: false, shown: el.options[el.selectedIndex]?.textContent?.trim() ?? "" }};
            const setter = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value")?.set;
            if (setter) setter.call(el, match.value);
            else el.value = match.value;
            el.dispatchEvent(new Event("input", {{ bubbles: true }}));
            el.dispatchEvent(new Event("change", {{ bubbles: true }}));
            return {{ matched: true, shown: match.textContent.trim() }};
        }})()"#,
        el = locator.as_script(),
        wanted = quoted(wanted),
    );
    let reply = page.evaluate(&script).await?;
    if reply["matched"] == true {
        Ok(reply["shown"].as_str().unwrap_or(wanted).to_owned())
    } else {
        Err(Problem::Shows(reply["shown"].as_str().unwrap_or_default().to_owned()))
    }
}

async fn enter_radio(page: &Page, meta: &ScannedField, wanted: &str) -> Result<String, Problem> {
    let wanted_norm = normalize(wanted);
    let option = meta
        .options
        .iter()
        .find(|option| normalize(&option.label) == wanted_norm)
        .or_else(|| {
            meta.options
                .iter()
                .find(|option| normalize(&option.label).starts_with(&wanted_norm))
        })
        .ok_or_else(|| Problem::Shows(format!("no option {wanted:?}")))?;
    let Some(option_id) = option.id.as_deref() else {
        return Err(Problem::Shows("option element missing".into()));
    };
    let locator = element_locator(&option.label, option_id);
    click_or_label(page, &locator).await?;
    let checked_expr = format!(
        r#"(() => {{
            const el = {el};
            if (!el) return false;
            return el.checked === true || el.getAttribute("aria-checked") === "true" || el.getAttribute("aria-selected") === "true";
        }})()"#,
        el = locator.as_script(),
    );
    if settles(page, &checked_expr).await? {
        Ok(option.label.clone())
    } else {
        Err(Problem::Shows(String::new()))
    }
}

async fn enter_checkbox_group(page: &Page, meta: &ScannedField, choices: &[String]) -> Result<String, Problem> {
    let mut picked = Vec::new();
    for choice in choices {
        let wanted_norm = normalize(choice);
        let option = meta
            .options
            .iter()
            .find(|option| normalize(&option.label) == wanted_norm)
            .ok_or_else(|| Problem::Shows(format!("no option {choice:?}")))?;
        let Some(option_id) = option.id.as_deref() else {
            return Err(Problem::Shows("option element missing".into()));
        };
        let locator = element_locator(&option.label, option_id);
        enter_checkbox(page, &locator, true).await?;
        picked.push(option.label.clone());
    }
    Ok(picked.join(", "))
}

pub async fn enter_combobox(page: &Page, locator: &Locator, wanted: &str) -> Result<String, Problem> {
    click_or_js(page, locator).await?;
    // If the combobox itself (or an inner input) accepts text, type to filter long lists.
    let input = Locator::script(
        "combobox input",
        format!(
            r#"(() => {{
                const el = {el};
                return el?.tagName === "INPUT" ? el : (el?.querySelector?.("input") ?? null);
            }})()"#,
            el = locator.as_script(),
        ),
    );
    let typed = page.evaluate(&format!("!!({})", input.as_script())).await? == true;
    if typed {
        // Greenhouse filters "United States +1" out for the longer country name.
        let query = if wanted.eq_ignore_ascii_case("United States of America") {
            "United States"
        } else {
            wanted
        };
        let _ = page.fill(&input, query).await;
    }
    let first = pick_from_list(page, locator, wanted, LIST_WAIT).await?;
    let picked = match first {
        Picked::Entered(shown) => Picked::Entered(shown),
        Picked::NoMatch(_) | Picked::NoList if typed => {
            // Typing an answer whose wording differs from the list (e.g. "Man" vs "Male")
            // can filter all options out. Clear the filter and inspect the full list once.
            let _ = page.fill(&input, "").await;
            if page
                .evaluate(&format!(
                    "({})?.getAttribute('aria-expanded') === 'false'",
                    input.as_script()
                ))
                .await?
                == true
            {
                page.press(Key::ArrowDown).await?;
            }
            pick_from_list(page, locator, wanted, LIST_WAIT).await?
        }
        other => other,
    };
    match picked {
        Picked::Entered(shown) => Ok(shown),
        Picked::NoMatch(_) | Picked::NoList => {
            let _ = page.press(Key::Escape).await;
            page.evaluate(&format!("({})?.blur()", input.as_script())).await?;
            Err(Problem::Shows(format!("could not pick {wanted:?}")))
        }
    }
}

async fn enter_search_text(page: &Page, locator: &Locator, query: &str) -> Result<String, Problem> {
    page.fill(locator, query).await?;
    match pick_from_list(page, locator, query, SUGGESTION_WAIT).await? {
        Picked::Entered(shown) => Ok(shown),
        Picked::NoMatch(closest) => Err(Problem::Shows(format!("{closest} as the closest place"))),
        Picked::NoList => {
            let _ = dispatch_change(page, locator).await;
            expect_value(page, locator, query).await
        }
    }
}

/// How a pick from an open list went.
enum Picked {
    /// The control shows the picked option.
    Entered(String),
    /// The list never held a match. This is its first option.
    NoMatch(String),
    NoList,
}

/// Clicks the option that says `wanted` in the list on screen, and checks that `control` took it.
async fn pick_from_list(page: &Page, control: &Locator, wanted: &str, wait: Duration) -> Result<Picked, Problem> {
    let deadline = Instant::now() + wait;
    let mut before: Vec<String> = Vec::new();
    while Instant::now() < deadline {
        tokio::time::sleep(LIST_GAP).await;
        let offered = page
            .evaluate(&offered_options_script(control))
            .await
            .unwrap_or_default();
        let offered: Vec<String> = serde_json::from_value(offered).unwrap_or_default();
        // A list still filtering may not hold the exact option yet, so a looser match waits for it to settle.
        let settled = offered == before;
        let found = best_option(wanted, &offered).filter(|index| settled || same_words(&offered[*index], wanted));
        before = offered;
        let Some(index) = found else { continue };
        let label = before.swap_remove(index);
        click_or_js(
            page,
            &Locator::script(
                &label,
                format!(
                    "(() => {{ const labels = {}; return window.__maverickOptions?.[labels.indexOf({})] ?? null; }})()",
                    offered_options_script(control),
                    quoted(&label)
                ),
            ),
        )
        .await?;
        return if settles(page, &shows_script(control, &label)).await? {
            Ok(Picked::Entered(label))
        } else {
            Err(Problem::Shows(format!("no sign of {label:?} after it was picked")))
        };
    }
    Ok(before.into_iter().next().map_or(Picked::NoList, Picked::NoMatch))
}

fn same_words(one: &str, other: &str) -> bool {
    normalize(one) == normalize(other)
}

/// The option that says `wanted`, or None when none does. Lists spell the same choice in their own
/// way: "Springfield, IL, USA" for "Springfield, Illinois", or "United States" for "United States of America".
fn best_option(wanted: &str, options: &[String]) -> Option<usize> {
    const US: [&str; 6] = [
        "united states of america",
        "united states",
        "usa",
        "us",
        "u.s.",
        "u.s.a.",
    ];
    let canonical = |text: &str| {
        normalize(text)
            .replace("don't", "do not")
            .replace("dont", "do not")
            .replace("i'm", "i am")
            .replace("im ", "i am ")
    };
    let wanted = canonical(wanted);
    if wanted.is_empty() {
        return None;
    }
    let options: Vec<String> = options.iter().map(|option| canonical(option)).collect();
    let find = |matches: &dyn Fn(&str) -> bool| options.iter().position(|option| matches(option));
    let find_unique = |matches: &dyn Fn(&str) -> bool| {
        let mut hits = options.iter().enumerate().filter(|(_, option)| matches(option));
        let first = hits.next()?.0;
        hits.next().is_none().then_some(first)
    };
    let ends_word = |rest: &str| !rest.starts_with(char::is_alphanumeric);
    let opens_with = |text: &str, start: &str| text.strip_prefix(start).is_some_and(ends_word);
    let is_straight = |text: &str| {
        matches!(
            text,
            "straight" | "heterosexual" | "straight heterosexual" | "heterosexual straight"
        ) || opens_with(text, "straight")
            || opens_with(text, "heterosexual")
    };
    // A negative protected-veteran answer does not imply no military service.
    // Never let ambiguous matches fall through to a partial text match.
    let no_service = matches!(
        wanted.as_str(),
        "no military service" | "i am not a veteran" | "no, i am not a veteran"
    );
    let not_protected = matches!(
        wanted.as_str(),
        "i am not a protected veteran" | "not a protected veteran" | "no, i am not a protected veteran"
    );
    if no_service || not_protected {
        if options.iter().any(|option| option == &wanted) {
            return find_unique(&|option| option == wanted);
        }
        return find_unique(&|option| {
            matches!(
                option.trim_end_matches('.'),
                "i am not a protected veteran"
                    | "i am not a protected veteran as defined above"
                    | "i am not a protected veteran as listed above"
                    | "not a protected veteran"
                    | "no, i am not a protected veteran"
                    | "no"
                    | "i do not identify as a protected veteran"
                    | "i am not a protected veteran as defined by vevraa"
            ) || (no_service
                && matches!(
                    option.trim_end_matches('.'),
                    "no military service" | "i am not a veteran" | "no, i am not a veteran"
                ))
        });
    }
    find(&|option| option == wanted)
        .or_else(|| {
            US.contains(&wanted.as_str())
                .then(|| find(&|option| US.contains(&option) || option == "united states +1"))?
        })
        .or_else(|| match wanted.as_str() {
            "man" => find(&|option| option == "male"),
            "male" => find(&|option| option == "man"),
            "woman" => find(&|option| option == "female"),
            "female" => find(&|option| option == "woman"),
            _ => None,
        })
        .or_else(|| is_straight(&wanted).then(|| find(&|option| is_straight(option)))?)
        .or_else(|| {
            (wanted.contains("do not have a disability") || wanted.contains("no disability")).then(|| {
                find(&|option| option.contains("do not have a disability"))
                    .or_else(|| find(&|option| option == "no" || opens_with(option, "no i do not")))
            })?
        })
        .or_else(|| {
            let opens = |option: &str| opens_with(&normalize(&as_searched(option)), &wanted);
            // A place service can list one city several times. Elsewhere two matches say different things.
            if wanted.contains(',') {
                find(&opens)
            } else {
                find_unique(&opens)
            }
        })
        .or_else(|| {
            find_unique(&|option| {
                option.match_indices(&wanted).any(|(at, _)| {
                    !option[..at].ends_with(char::is_alphanumeric) && ends_word(&option[at + wanted.len()..])
                })
            })
        })
        .or_else(|| {
            // The longest shorter name wins.
            (0..options.len())
                .filter(|index| options[*index].len() >= 4 && opens_with(&wanted, &options[*index]))
                .max_by_key(|index| options[*index].len())
        })
}

/// A script that keeps the options on screen in `window.__maverickOptions` and gives their texts.
fn offered_options_script(control: &Locator) -> String {
    format!(
        r##"(() => {{
            {QUERY_DEEP_JS}
            const clean = (s) => (s ?? "").replace(/\s+/g, " ").trim();
            const visible = (el) => {{
                const win = el.ownerDocument?.defaultView ?? window;
                const style = win.getComputedStyle(el);
                if (style.display === "none" || style.visibility === "hidden") return false;
                const rect = el.getBoundingClientRect();
                return rect.width > 0 && rect.height > 0;
            }};
            const field = {};
            if (!field) return [];
            const container = field.closest('[data-field-path]');
            const ids = (field.getAttribute("aria-controls") || field.getAttribute("aria-owns") || "").split(/\s+/).filter(Boolean);
            const lists = ids.map(id => field.getRootNode().getElementById?.(id)).filter(Boolean);
            const cells = field.getAttribute("aria-haspopup") === "grid"
                ? lists.flatMap(list => [...list.querySelectorAll('[role="gridcell"]')]).filter(visible) : [];
            const found = cells.length ? cells : queryDeep('[role="option"], [role="menuitem"], [role="listbox"] li, ul[class*="option"] li, div[class*="option"], li[class*="option"], .pac-item').filter(visible).filter(option => {{
                if (ids.length) return lists.some(list => list.contains(option));
                if (container) return container.contains(option);
                return !option.closest('[data-field-path]') && option.ownerDocument === field.ownerDocument;
            }});
            // A box around the options matches the same selector. An option holds no other option.
            const options = found.filter((el) => !found.some((other) => other !== el && el.contains(other)));
            window.__maverickOptions = options;
            // Google's place list keeps the city and the rest in separate parts with no comma between.
            return options.map((el) => el.matches(".pac-item")
                ? [...el.children].map((part) => clean(part.textContent)).filter(Boolean).join(", ")
                : clean(el.textContent));
        }})()"##,
        control.as_script()
    )
}

/// A condition that holds once `control`, or the box drawn around it alone, shows `label`.
fn shows_script(control: &Locator, label: &str) -> String {
    format!(
        r##"(() => {{
            let control = {control};
            if (!control) return false;
            // React can replace the input when the selected chip is rendered.
            if (!control.isConnected) {{
                if (!control.id || control.ownerDocument !== document) return false;
                const replacements = document.querySelectorAll("#" + CSS.escape(control.id));
                if (replacements.length !== 1 || replacements[0].tagName !== control.tagName ||
                    replacements[0].getAttribute("name") !== control.getAttribute("name")) return false;
                control = replacements[0];
            }}
            const norm = (s) => (s ?? "").replace(/\s+/g, " ").trim().toLowerCase();
            const label = norm({label});
            const input = control.matches("input") ? control : control.querySelector("input");
            // Greenhouse collapses the country to a flag and a shared calling code.
            if (input?.id === "country" && label === "united states +1") {{
                const picked = input.closest(".select__value-container")?.querySelector(".select__single-value");
                if (picked?.querySelector(".iti__flag")) {{
                    return !!picked.querySelector(".iti__us") && norm(picked.textContent) === "+1";
                }}
            }}
            const selectBox = control.closest(".select__control, .select__container, .select__value-container");
            if (selectBox) {{
                // The input is only a filter. Require a selected value outside the menu.
                const chips = [...selectBox.querySelectorAll('.select__single-value, .select__multi-value, .select__multi-value__label, [class*="-singleValue"], [class*="-multiValue"], [aria-label^="Remove "]')];
                return chips.some(chip => chip.getClientRects().length && !chip.closest('[role="listbox"],[role="option"]') &&
                    (norm(chip.textContent) === label || norm(chip.getAttribute("aria-label")) === "remove " + label));
            }}
            const value = norm(input?.value);
            if (value && (value.includes(label) || (value.length > 3 && label.startsWith(value)))) return true;
            const questions = 'input:not([type="hidden"]):not([aria-hidden="true"]):not([tabindex="-1"]), select, textarea';
            let box = control;
            for (let depth = 0; depth < 5 && box; depth += 1, box = box.parentElement) {{
                if (box.querySelectorAll(questions).length > 1) return false;
                const copy = box.cloneNode(true);
                copy.querySelectorAll('[role="listbox"], [role="menu"], [role="option"], [class*="option"], [aria-live], script, style')
                    .forEach((el) => el.remove());
                if (norm(copy.textContent).includes(label)) return true;
            }}
            return false;
        }})()"##,
        control = control.as_script(),
        label = quoted(label),
    )
}

/// Clicks a navigation/action button while keeping any `target="_blank"` or `window.open`
/// navigation inside the current attached tab.
async fn click_same_tab(page: &Page, locator: &Locator) -> Result<(), PageError> {
    let _ = page
        .evaluate(&format!(
            r#"(() => {{
                const el = {el};
                if (el && el.tagName === "A" && (el.getAttribute("target") || "").toLowerCase() === "_blank") {{
                    el.removeAttribute("target");
                }}
                if (!window.__maverickOpenHooked) {{
                    window.__maverickOpenHooked = true;
                    const origOpen = window.open;
                    window.open = function(url, target, features) {{
                        if (typeof url === "string" && /^https?:\/\//i.test(url)) {{
                            location.href = url;
                            return window;
                        }}
                        return origOpen.call(this, url, target, features);
                    }};
                }}
            }})()"#,
            el = locator.as_script(),
        ))
        .await;
    click_or_js(page, locator).await
}

async fn click_or_js(page: &Page, locator: &Locator) -> Result<(), PageError> {
    match page.click(locator).await {
        Ok(()) => Ok(()),
        Err(error) if error.ends_the_work() => Err(error),
        Err(_) => {
            let clicked = page
                .evaluate(&format!(
                    r#"(() => {{
                        const el = {el};
                        if (!el) return false;
                        el.scrollIntoView({{ block: "center", behavior: "instant" }});
                        el.click();
                        return true;
                    }})()"#,
                    el = locator.as_script(),
                ))
                .await?;
            if clicked == true {
                Ok(())
            } else {
                Err(PageError::NoElement {
                    element: "button".into(),
                })
            }
        }
    }
}

/// Clicks a checkbox/radio or its associated `<label>` when the input itself is styled off-screen.
async fn click_or_label(page: &Page, locator: &Locator) -> Result<(), PageError> {
    match page.click(locator).await {
        Ok(()) => Ok(()),
        Err(error) if error.ends_the_work() => Err(error),
        Err(_) => {
            let label = Locator::script(
                "control label",
                format!(
                    r#"(() => {{
                        const el = {el};
                        if (!el) return null;
                        if (el.id) {{
                            const byFor = el.getRootNode().querySelector(`label[for="${{CSS.escape(el.id)}}"]`);
                            if (byFor) return byFor;
                        }}
                        return el.closest("label") ?? el;
                    }})()"#,
                    el = locator.as_script(),
                ),
            );
            click_or_js(page, &label).await
        }
    }
}

async fn dispatch_change(page: &Page, locator: &Locator) -> Result<(), PageError> {
    let _ = page
        .evaluate(&format!(
            r#"(() => {{
                const el = {el};
                if (!el) return;
                el.dispatchEvent(new Event("change", {{ bubbles: true }}));
                el.dispatchEvent(new Event("blur", {{ bubbles: true }}));
            }})()"#,
            el = locator.as_script(),
        ))
        .await?;
    Ok(())
}

fn element_locator(name: &str, id: &str) -> Locator {
    Locator::script(name, format!("window.__maverickElements?.[{}] ?? null", quoted(id)))
}

const SCREEN_INSTRUCTIONS: &str = "You guide Maverick step by step through an unfamiliar job application website. \
Pick exactly one action for the current screen: \
1. 'fill' when the page has application form fields that have not been filled yet. If the form has repeating \
work experience or education sections, you may supply role_overrides mapping each field_id to a role name \
such as 'work_0_title', 'work_0_company', 'work_0_location', 'work_0_from', 'work_0_to', 'work_0_current', \
'work_0_description', 'school_0_name', 'school_0_degree', 'school_0_field', 'school_0_from', 'school_0_to', \
'school_0_grade' (0 is the newest entry, 1 is the next). \
2. 'click' with a button_id to open the application (such as 'Apply' on a job description page), add another \
work/education entry if needed, or advance to the next step (such as 'Next' or 'Save and Continue'). \
NEVER choose a button that submits the final application (such as 'Submit', 'Submit Application', or 'Apply' \
on a form page). \
3. 'stop' when the page is a review/submit screen (set at_review=true), a sign-in or account creation wall, \
a verification code, a CAPTCHA, or an error the user must fix. \
Give a short plain-English reason.";

async fn decide_screen(snapshot: &Snapshot, already_filled: bool, answers: &Answers) -> Result<ScreenAction, String> {
    let prompt = screen_prompt(snapshot, already_filled, answers);
    let reply = providers::run(Job::Forms, SCREEN_INSTRUCTIONS, prompt, &screen_schema()).await?;
    parse_screen_action(&reply)
}

fn screen_prompt(snapshot: &Snapshot, already_filled: bool, answers: &Answers) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "URL: {}",
        snapshot.url.split(['?', '#']).next().unwrap_or_default()
    );
    let _ = writeln!(out, "Title: {}", snapshot.title);
    if !snapshot.heading.is_empty() {
        let _ = writeln!(out, "Heading: {}", snapshot.heading);
    }
    let _ = writeln!(
        out,
        "Already filled this screen: {}",
        if already_filled { "yes" } else { "no" }
    );
    let _ = writeln!(
        out,
        "Applicant records available: {} work entries, {} education entries.",
        answers.work.len(),
        answers.education.len()
    );
    if !snapshot.errors.is_empty() {
        out.push_str("\nVisible errors:\n");
        for error in &snapshot.errors {
            let _ = writeln!(out, "- {error}");
        }
    }
    if !snapshot.fields.is_empty() {
        out.push_str("\nForm fields:\n");
        for field in &snapshot.fields {
            let req = if field.required { " required" } else { "" };
            let held = if field.held { " [already filled]" } else { "" };
            let section = if field.section.is_empty() {
                String::new()
            } else {
                format!(" [section: {}]", field.section)
            };
            let _ = writeln!(
                out,
                "- {} ({}{}{}): {}{}",
                field.id, field.widget, req, held, field.label, section
            );
        }
    } else {
        out.push_str("\nForm fields: none\n");
    }
    if !snapshot.buttons.is_empty() {
        out.push_str("\nButtons:\n");
        for button in &snapshot.buttons {
            let disabled = if button.disabled { " [disabled]" } else { "" };
            let _ = writeln!(out, "- {}: {:?}{}", button.id, button.text, disabled);
        }
    } else {
        out.push_str("\nButtons: none\n");
    }
    out
}

fn screen_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": { "type": "string", "enum": ["fill", "click", "stop"] },
            "button_id": { "type": ["string", "null"] },
            "at_review": { "type": "boolean" },
            "reason": { "type": "string" },
            "role_overrides": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "field_id": { "type": "string" },
                        "role": { "type": "string" },
                    },
                    "required": ["field_id", "role"],
                    "additionalProperties": false,
                },
            },
        },
        "required": ["action", "button_id", "at_review", "reason", "role_overrides"],
        "additionalProperties": false,
    })
}

fn parse_screen_action(reply: &Value) -> Result<ScreenAction, String> {
    #[derive(Deserialize)]
    struct Override {
        field_id: String,
        role: String,
    }
    #[derive(Deserialize)]
    struct Reply {
        action: String,
        button_id: Option<String>,
        at_review: bool,
        reason: String,
        role_overrides: Vec<Override>,
    }
    let parsed: Reply = serde_json::from_value(reply.clone())
        .map_err(|error| format!("the model's navigation reply did not match the schema: {error}"))?;
    match parsed.action.as_str() {
        "fill" => {
            let role_overrides = parsed
                .role_overrides
                .into_iter()
                .filter_map(|item| Some((item.field_id, parse_role(&item.role)?)))
                .collect();
            Ok(ScreenAction::Fill { role_overrides })
        }
        "click" => {
            let button_id = parsed
                .button_id
                .filter(|id| !id.trim().is_empty())
                .ok_or("the model asked to click without naming a button")?;
            Ok(ScreenAction::Click {
                button_id,
                reason: parsed.reason,
            })
        }
        "stop" => Ok(ScreenAction::Stop {
            reason: if parsed.reason.trim().is_empty() {
                "Maverick stopped on this page for your review.".into()
            } else {
                parsed.reason
            },
            at_review: parsed.at_review,
        }),
        other => Err(format!("unknown screen action: {other}")),
    }
}

fn parse_role(name: &str) -> Option<Role> {
    let lower = name.trim().to_lowercase();
    match lower.as_str() {
        "name" => return Some(Role::Name),
        "first_name" => return Some(Role::FirstName),
        "middle_name" => return Some(Role::MiddleName),
        "last_name" => return Some(Role::LastName),
        "legal_first_name" => return Some(Role::LegalFirstName),
        "legal_last_name" => return Some(Role::LegalLastName),
        "resume" => return Some(Role::Resume),
        "street" => return Some(Role::Street),
        "city" => return Some(Role::City),
        "region" | "state" => return Some(Role::Region),
        "postal_code" | "zip" => return Some(Role::PostalCode),
        "country" => return Some(Role::Country),
        "today" => return Some(Role::Today),
        _ => {}
    }
    if let Some(rest) = lower.strip_prefix("work_") {
        let (index, part) = rest.split_once('_')?;
        let index: usize = index.parse().ok()?;
        let part = match part {
            "title" => WorkPart::Title,
            "company" => WorkPart::Company,
            "location" => WorkPart::Location,
            "current" => WorkPart::Current,
            "from" => WorkPart::From,
            "to" => WorkPart::To,
            "description" => WorkPart::Description,
            _ => return None,
        };
        return Some(Role::Work(index, part));
    }
    if let Some(rest) = lower.strip_prefix("school_") {
        let (index, part) = rest.split_once('_')?;
        let index: usize = index.parse().ok()?;
        let part = match part {
            "name" | "school" => SchoolPart::Name,
            "degree" => SchoolPart::Degree,
            "field" | "major" => SchoolPart::Field,
            "grade" | "gpa" => SchoolPart::Grade,
            "from" => SchoolPart::From,
            "to" => SchoolPart::To,
            _ => return None,
        };
        return Some(Role::School(index, part));
    }
    None
}

/// Helper injected into dropdown scripts so options inside open shadow roots and same-origin
/// iframes are found just like light-DOM options.
const QUERY_DEEP_JS: &str = r#"
    const queryDeep = (selector) => {
        const out = [];
        const walk = (root) => {
            if (!root || !root.querySelectorAll) return;
            for (const el of root.querySelectorAll(selector)) out.push(el);
            for (const el of root.querySelectorAll("*")) {
                if (el.shadowRoot) walk(el.shadowRoot);
                if (el.tagName === "IFRAME") {
                    try { if (el.contentDocument) walk(el.contentDocument); } catch {}
                }
            }
        };
        walk(document);
        return out;
    };
"#;

/// Scans the current document, open shadow roots, and same-origin iframes into a `Snapshot`,
/// tagging discovered elements in `window.__maverickElements` for reliable interaction.
const SCAN_PAGE_SCRIPT: &str = r##"(() => {
    const registry = Object.create(null);
    window.__maverickElements = registry;
    // Never reuse an earlier field's locator for a different element after a redraw.
    const ids = window.__maverickIds ??= { nodes: new WeakMap(), seq: 0 };
    const register = (prefix, el) => {
        if (!ids.nodes.has(el)) ids.nodes.set(el, ++ids.seq);
        const id = prefix + ids.nodes.get(el);
        registry[id] = el;
        return id;
    };
    const regField = (el) => register("f", el);
    let buttonSeq = 0;
    const regButton = (el) => { const id = `b${++buttonSeq}`; registry[id] = el; return id; };
    const regOpt = (el) => register("o", el);

    const clean = (s) => (s ?? "").replace(/\s+/g, " ").trim();
    const isPlaceholderOption = (text, value) => {
        const shown = clean(text).toLowerCase();
        if (!shown) return true;
        // "-- No answer --" and "–Select–" are placeholders whatever value the option carries.
        const t = shown.replace(/^[\s\-\u2013\u2014.([]+|[\s\-\u2013\u2014.)\]]+$/g, "");
        if (!t) return true;
        if (t !== shown && /^(select|choose|please (select|choose)|pick|no (answer|selection)|none)\b/.test(t)) return true;
        const noValue = !value || /^no[_ -]?(selection|answer)$|no_selection/i.test(value);
        return noValue && /^(select|choose|please (select|choose)|no (answer|selection)|none)\b/.test(t);
    };
    const GENERIC_FILE = /^(file[-_ ]?(input|upload)?|upload( (a )?file)?|choose( a)? file|browse|attach(ment)?s?|no file (selected|chosen)|or)$/i;
    const isGenericFileText = (text) => GENERIC_FILE.test(clean(text).replace(/\*+$/, "").trim());
    const isVisible = (el) => {
        if (!el || el.nodeType !== 1) return false;
        if (el.closest?.('[hidden], [aria-hidden="true"]')) return false;
        const win = el.ownerDocument?.defaultView ?? window;
        const style = win.getComputedStyle(el);
        if (style.display === "none" || style.visibility === "hidden" || style.opacity === "0") return false;
        const rect = el.getBoundingClientRect();
        return rect.width > 0 && rect.height > 0;
    };
    const isFileUsable = (el) => {
        if (el.disabled) return false;
        if (isVisible(el)) return true;
        const root = el.getRootNode();
        if (el.id) {
            const lbl = root.querySelector?.(`label[for="${CSS.escape(el.id)}"]`);
            if (lbl && isVisible(lbl)) return true;
        }
        const wrap = el.closest?.("label") ?? el.parentElement;
        return !!wrap && isVisible(wrap);
    };
    const textWithoutControls = (root) => {
        const clone = root.cloneNode(true);
        clone.querySelectorAll?.("input, select, textarea, button, script, style").forEach((n) => n.remove());
        return clean(clone.textContent);
    };
    const labelOf = (el) => {
        const root = el.getRootNode();
        const doc = el.ownerDocument ?? document;
        const byIds = el.getAttribute?.("aria-labelledby");
        if (byIds) {
            const parts = byIds.split(/\s+/).map((id) => {
                const node = root.getElementById?.(id) ?? doc.getElementById?.(id);
                return node ? textWithoutControls(node) : "";
            }).filter(Boolean);
            if (parts.length) return parts.join(" ");
        }
        const aria = clean(el.getAttribute?.("aria-label"));
        if (aria) return aria;
        if (el.id) {
            const lbl = root.querySelector?.(`label[for="${CSS.escape(el.id)}"]`)
                ?? doc.querySelector?.(`label[for="${CSS.escape(el.id)}"]`);
            if (lbl) {
                const text = textWithoutControls(lbl);
                if (text) return text;
            }
        }
        const wrapping = el.closest?.("label");
        if (wrapping) {
            const text = textWithoutControls(wrapping);
            if (text) return text;
        }
        let parent = el.parentElement;
        for (let depth = 0; depth < 3 && parent; depth += 1, parent = parent.parentElement) {
            const candidate = parent.querySelector?.("label, legend, [class*='label']");
            if (candidate && !candidate.contains(el)) {
                const text = textWithoutControls(candidate);
                if (text && text.length < 180) return text;
            }
        }
        return clean(el.getAttribute?.("placeholder") || el.getAttribute?.("title") || el.name || el.id || "");
    };
    // A file input often names itself "file-input" while the question sits in plain text above it.
    const fileLabelOf = (el) => {
        const direct = labelOf(el);
        if (direct && !isGenericFileText(direct)) return direct;
        let parent = el.parentElement;
        for (let depth = 0; depth < 6 && parent; depth += 1, parent = parent.parentElement) {
            if (parent.querySelectorAll('input[type="file"]').length > 1) break;
            const line = (parent.innerText ?? "").split("\n").map(clean)
                .find((text) => text && text.length < 80 && !isGenericFileText(text));
            if (line) return line;
        }
        return direct;
    };
    const stripRequiredMark = (label) => {
        const hasStar = /\*\s*$/.test(label) || /\(required\)\s*$/i.test(label);
        const text = label.replace(/(\*|\(required\))\s*$/i, "").trim();
        return { text, hasStar };
    };
    const sectionOf = (el) => {
        const fieldset = el.closest?.("fieldset");
        const legend = fieldset?.querySelector?.(":scope > legend");
        if (legend) {
            const text = clean(legend.textContent);
            if (text) return text;
        }
        let node = el.closest?.("section, fieldset, form, div") ?? el.parentElement;
        for (let depth = 0; depth < 5 && node; depth += 1, node = node.parentElement) {
            const heading = node.querySelector?.(":scope > h1, :scope > h2, :scope > h3, :scope > h4");
            if (heading && !heading.contains(el)) {
                const text = clean(heading.textContent);
                if (text && text.length < 100) return text;
            }
        }
        return "";
    };

    const allElements = [];
    const iframeUrls = [];
    const formIframes = [];
    // Browser extensions draw beside the page's body, and Oracle's assistant beside the form.
    const beside = [...document.documentElement.children].filter((el) => !["HEAD", "BODY"].includes(el.tagName))
        .concat([...document.querySelectorAll("ai-assistant-container")]);
    const walk = (root) => {
        if (!root) return;
        const nodes = root.querySelectorAll ? root.querySelectorAll("*") : [];
        for (const el of nodes) {
            if (beside.some((other) => other.contains(el))) continue;
            allElements.push(el);
            if (el.tagName === "IFRAME") {
                const src = el.getAttribute("src");
                let resolved = null;
                if (src) {
                    try { resolved = new URL(src, el.ownerDocument.baseURI).href; } catch {}
                    if (resolved) iframeUrls.push(resolved);
                }
                let accessible = false;
                try {
                    if (el.contentDocument) {
                        accessible = true;
                        walk(el.contentDocument);
                    }
                } catch {}
                if (!accessible && resolved && /^https?:\/\//i.test(resolved) && isVisible(el)) {
                    const rect = el.getBoundingClientRect();
                    if (rect.width >= 300 && rect.height >= 200) formIframes.push(resolved);
                }
            }
            if (el.shadowRoot) walk(el.shadowRoot);
        }
    };
    walk(document);

    const fields = [];
    const seenRadioKeys = new Set();
    const seenCheckboxGroups = new Set();
    const radioGroups = new Map();
    const handledNodes = new Set();

    // First pass: collect native radio buttons by name/root so they stay in DOM order.
    for (const el of allElements) {
        if (el.tagName === "INPUT" && el.type === "radio" && !el.disabled) {
            if (!isVisible(el) && !el.closest("label")) continue;
            const key = el.name ? `${el.name}` : `unnamed:${fields.length}`;
            if (!radioGroups.has(key)) radioGroups.set(key, []);
            radioGroups.get(key).push(el);
        }
    }

    // A choice drawn as a button says its name inside, and a label near it belongs to the question.
    const choiceOf = (el) => {
        const named = el.tagName === "INPUT" || el.getAttribute("aria-label") || el.getAttribute("aria-labelledby");
        return named ? labelOf(el) : clean(el.textContent) || labelOf(el);
    };
    const pushRadioGroup = (groupEl, radios) => {
        const legend = groupEl?.querySelector?.(":scope > legend");
        const rawLabel = clean(
            groupEl?.getAttribute?.("aria-label")
            || (legend ? textWithoutControls(legend) : "")
            || labelOf(groupEl ?? radios[0])
        );
        const { text: label, hasStar } = stripRequiredMark(rawLabel);
        const options = radios.map((r) => ({
            label: stripRequiredMark(choiceOf(r)).text || clean(r.value),
            value: r.value ?? "",
            id: regOpt(r),
        }));
        const checked = radios.find((r) => r.checked || r.getAttribute("aria-checked") === "true");
        const required = hasStar || radios.some((r) => r.required || r.getAttribute("aria-required") === "true");
        fields.push({
            id: regField(groupEl ?? radios[0]),
            widget: "radio",
            label,
            section: sectionOf(groupEl ?? radios[0]),
            required,
            held: !!checked,
            value: checked ? (choiceOf(checked) || checked.value || "") : "",
            autocomplete: "",
            name: radios[0].name ?? "",
            options,
        });
        radios.forEach((r) => handledNodes.add(r));
    };

    for (const el of allElements) {
        if (handledNodes.has(el)) continue;
        const tag = el.tagName;
        const role = (el.getAttribute?.("role") ?? "").toLowerCase();

        // ARIA radio group
        if (role === "radiogroup" && isVisible(el)) {
            const radios = [...el.querySelectorAll('[role="radio"], input[type="radio"]')].filter((r) => !r.disabled);
            if (radios.length > 0) {
                pushRadioGroup(el, radios);
                continue;
            }
        }

        // Native radio group (emitted at the first radio's position)
        if (tag === "INPUT" && el.type === "radio" && !el.disabled && el.name) {
            if (seenRadioKeys.has(el.name)) continue;
            seenRadioKeys.add(el.name);
            const radios = radioGroups.get(el.name) ?? [];
            if (radios.length > 0) {
                const container = el.closest("fieldset, [role='radiogroup']");
                pushRadioGroup(container, radios);
            }
            continue;
        }

        // Oracle draws a question that takes several answers as a list of toggles.
        if (tag === "UL" && el.classList.contains("cx-select-pills-container") && isVisible(el)) {
            const toggles = [...el.querySelectorAll("button:not([role=radio])")];
            if (toggles.length) {
                const { text: label, hasStar } = stripRequiredMark(labelOf(el));
                const pressed = toggles.filter((toggle) => toggle.getAttribute("aria-pressed") === "true");
                const words = (toggle) => clean(toggle.textContent);
                fields.push({
                    id: regField(el),
                    widget: "checkbox_group",
                    label,
                    section: sectionOf(el),
                    required: hasStar,
                    held: pressed.length > 0,
                    value: pressed.map(words).join(", "),
                    autocomplete: "",
                    name: "",
                    options: toggles.map((toggle) => ({ label: words(toggle), value: words(toggle), id: regOpt(toggle) })),
                });
                toggles.forEach((toggle) => handledNodes.add(toggle));
                continue;
            }
        }

        // Native checkbox groups inside a labeled fieldset or [role=group] with 2+ checkboxes
        if ((tag === "FIELDSET" || role === "group") && isVisible(el) && !seenCheckboxGroups.has(el)) {
            const boxes = [...el.querySelectorAll('input[type="checkbox"]')].filter((b) => !b.disabled && (isVisible(b) || b.closest("label")));
            const hasOtherInputs = el.querySelector('input:not([type="checkbox"]):not([type="hidden"]), select, textarea');
            const legend = el.querySelector(":scope > legend");
            const groupLabel = clean(el.getAttribute("aria-label") || (legend ? textWithoutControls(legend) : ""));
            if (boxes.length >= 2 && !hasOtherInputs && groupLabel) {
                seenCheckboxGroups.add(el);
                const { text: label, hasStar } = stripRequiredMark(groupLabel);
                const options = boxes.map((b) => ({
                    label: stripRequiredMark(labelOf(b)).text || clean(b.value),
                    value: b.value ?? "",
                    id: regOpt(b),
                }));
                const checked = boxes.filter((b) => b.checked);
                fields.push({
                    id: regField(el),
                    widget: "checkbox_group",
                    label,
                    section: sectionOf(el),
                    required: hasStar || el.getAttribute("aria-required") === "true",
                    held: checked.length > 0,
                    value: checked.map((b) => labelOf(b)).join(", "),
                    autocomplete: "",
                    name: "",
                    options,
                });
                boxes.forEach((b) => handledNodes.add(b));
                continue;
            }
        }

        // File inputs (may be visually hidden behind a dropzone)
        if (tag === "INPUT" && el.type === "file") {
            // Oracle's import replaces what the form already holds. The resume has a box of its own.
            if (!isFileUsable(el) || el.closest('[class*="apply-flow-profile-import"]')) continue;
            const { text: label, hasStar } = stripRequiredMark(fileLabelOf(el) || "Resume");
            fields.push({
                id: regField(el),
                widget: "file",
                label,
                section: sectionOf(el),
                required: el.required || el.getAttribute("aria-required") === "true" || hasStar,
                held: (el.files?.length ?? 0) > 0,
                value: el.files?.[0]?.name ?? "",
                autocomplete: "",
                name: el.name || el.id || "",
                options: [],
            });
            continue;
        }

        // Native inputs, textareas, selects
        if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") {
            if (el.disabled || el.readOnly) continue;
            const type = tag === "INPUT" ? (el.type || "text").toLowerCase() : tag.toLowerCase();
            if (["hidden", "submit", "button", "reset", "image", "password", "radio", "file"].includes(type)) continue;
            if (!isVisible(el) && !(type === "checkbox" && el.closest("label"))) continue;
            const { text: label, hasStar } = stripRequiredMark(labelOf(el));
            const required = el.required || el.getAttribute("aria-required") === "true" || hasStar;
            if (tag === "SELECT") {
                const opts = [...el.options]
                    .filter((o) => !o.disabled && !isPlaceholderOption(o.textContent, o.value))
                    .map((o) => ({ label: clean(o.textContent), value: o.value, id: null }));
                const sel = el.options[el.selectedIndex];
                const held = !!sel && !isPlaceholderOption(sel.textContent, sel.value);
                fields.push({
                    id: regField(el),
                    widget: "select",
                    label,
                    section: sectionOf(el),
                    required,
                    held,
                    value: held ? clean(sel.textContent) : "",
                    autocomplete: el.getAttribute("autocomplete") ?? "",
                    name: el.name || el.id || "",
                    options: opts,
                });
                continue;
            }
            if (type === "checkbox") {
                fields.push({
                    id: regField(el),
                    widget: "checkbox",
                    label,
                    section: sectionOf(el),
                    required,
                    held: el.checked,
                    value: el.checked ? "Yes" : "",
                    autocomplete: "",
                    name: el.name || el.id || "",
                    options: [],
                });
                continue;
            }
            const isCombo = role === "combobox" || el.getAttribute("aria-haspopup") === "listbox" || !!el.getAttribute("list");
            const widget = isCombo ? "combobox" : (["email", "tel", "number", "url", "date", "month", "textarea"].includes(type) ? type : "text");
            let options = [];
            if (el.list) {
                options = [...el.list.options].map((o) => ({ label: clean(o.value || o.textContent), value: o.value, id: null })).filter((o) => o.label);
            }
            const val = clean(el.value);
            fields.push({
                id: regField(el),
                widget,
                label,
                section: sectionOf(el),
                required,
                held: val.length > 0,
                value: val,
                autocomplete: el.getAttribute("autocomplete") ?? "",
                name: el.name || el.id || "",
                options,
            });
            continue;
        }

        // Custom ARIA combobox / non-ARIA dropdown trigger / checkbox / contenteditable
        if (!isVisible(el)) continue;
        const cls = typeof el.className === "string" ? el.className.toLowerCase() : "";
        const hasExpanded = el.hasAttribute?.("aria-expanded");
        const looksLikeCustomSelect =
            role === "combobox"
            || (tag === "BUTTON" && el.getAttribute("aria-haspopup") === "listbox")
            || ((tag === "BUTTON" || (tag === "DIV" && el.tabIndex >= 0))
                && (hasExpanded || cls.includes("select") || cls.includes("dropdown"))
                && !el.closest("header, nav, footer")
                && (el.getAttribute("aria-haspopup") === "menu"
                    || el.hasAttribute?.("aria-controls")
                    || isPlaceholderOption(el.textContent, "")));
        if (looksLikeCustomSelect) {
            if (el.querySelector("input, select")) continue;
            // A date picker's button opens a dialog, and a clear button empties a list: neither is a question.
            if (["dialog", "grid"].includes(el.getAttribute("aria-haspopup"))) continue;
            const shown = clean(el.textContent);
            let named = labelOf(el);
            if (/^(clear|remove|reset|open the drop-?down list)\b/i.test(named)) continue;
            // Some lists put the question and the value shown into one name, such as "State –Select–".
            if (shown && named.length > shown.length && named.endsWith(shown)) {
                named = clean(named.slice(0, named.length - shown.length));
            }
            const { text: label, hasStar } = stripRequiredMark(named);
            if (!label) continue;
            const held = shown.length > 0 && !isPlaceholderOption(shown, "") && shown.toLowerCase() !== label.toLowerCase();
            let options = [];
            const listId = el.getAttribute("aria-controls") || el.getAttribute("aria-owns");
            if (listId) {
                const list = el.getRootNode().getElementById?.(listId) ?? document.getElementById(listId);
                if (list) {
                    options = [...list.querySelectorAll('[role="option"], li')]
                        .map((o) => ({ label: clean(o.textContent), value: clean(o.textContent), id: null }))
                        .filter((o) => o.label);
                }
            }
            fields.push({
                id: regField(el),
                widget: "combobox",
                label,
                section: sectionOf(el),
                required: el.getAttribute("aria-required") === "true" || hasStar,
                held,
                value: held ? shown : "",
                autocomplete: "",
                name: el.id || "",
                options,
            });
            handledNodes.add(el);
            continue;
        }
        if (role === "checkbox") {
            const { text: label, hasStar } = stripRequiredMark(labelOf(el));
            const checked = el.getAttribute("aria-checked") === "true";
            fields.push({
                id: regField(el),
                widget: "checkbox",
                label,
                section: sectionOf(el),
                required: el.getAttribute("aria-required") === "true" || hasStar,
                held: checked,
                value: checked ? "Yes" : "",
                autocomplete: "",
                name: el.id || "",
                options: [],
            });
            continue;
        }
        if (el.isContentEditable && !el.parentElement?.isContentEditable) {
            const { text: label, hasStar } = stripRequiredMark(labelOf(el));
            const val = clean(el.textContent);
            fields.push({
                id: regField(el),
                widget: "contenteditable",
                label,
                section: sectionOf(el),
                required: el.getAttribute("aria-required") === "true" || hasStar,
                held: val.length > 0,
                value: val,
                autocomplete: "",
                name: el.id || "",
                options: [],
            });
        }
    }

    // Collect clickable action buttons and Apply/Next links.
    const buttons = [];
    const seenBtnText = new Set();
    const ACTION_LINK = /\b(apply|next|continue|save|submit|add|upload|autofill|start|proceed|review)\b/i;
    for (const el of allElements) {
        if (handledNodes.has(el) || !isVisible(el)) continue;
        const tag = el.tagName;
        const role = (el.getAttribute?.("role") ?? "").toLowerCase();
        const isBtn = tag === "BUTTON"
            || (tag === "INPUT" && ["submit", "button"].includes((el.type || "").toLowerCase()))
            || role === "button";
        const isActionLink = tag === "A" && el.getAttribute("href");
        if (!isBtn && !isActionLink) continue;
        if (el.getAttribute("aria-haspopup") === "listbox") continue;
        const text = clean(el.value || el.textContent || el.getAttribute("aria-label"));
        if (!text || text.length > 80) continue;
        // Oracle's history forms are optional, and the resume already tells what they ask.
        if (/^add\b/i.test(text) && el.closest(".apply-flow-block")) continue;
        if (isActionLink && !ACTION_LINK.test(text)) continue;
        // Some forms keep the buttons that move between their steps in the page's footer.
        // A whole form inside the footer is the site's own, such as a newsletter's.
        const edge = el.closest("header, nav, footer");
        const moves = isBtn && !(edge && el.form && edge.contains(el.form))
            && /^(next|continue|save (and|&) (next|continue)|review|submit)\b/i.test(text);
        if (edge && !moves && !/\bapply\b/i.test(text)) continue;
        const disabled = !!el.disabled || el.getAttribute("aria-disabled") === "true";
        const dedupe = `${text.toLowerCase()}|${disabled}`;
        if (seenBtnText.has(dedupe)) continue;
        seenBtnText.add(dedupe);
        let href = null;
        if (tag === "A") {
            const rawHref = el.getAttribute("href");
            if (rawHref && !rawHref.startsWith("#") && !rawHref.toLowerCase().startsWith("javascript:")) {
                try {
                    const resolved = new URL(rawHref, el.ownerDocument.baseURI).href;
                    if (/^https?:\/\//i.test(resolved)) href = resolved;
                } catch {}
            }
        }
        const opensNewTab = tag === "A" && (el.getAttribute("target") || "").toLowerCase() === "_blank";
        buttons.push({ id: regButton(el), text, disabled, href, opensNewTab });
    }

    // Lists of steps with exactly one step marked as the current one. Only a mark the site sets
    // for the purpose counts: aria-current, a selected tab, or an active item in a list named for steps.
    const stepLists = [];
    const stepParents = new Set();
    const STEP_NAMED = /step|wizard|progress|breadcrumb/i;
    const ACTIVE = /(^|[\s_-])(active|current|selected)([\s_-]|$)/i;
    const namedForSteps = (el) => {
        for (let at = el, depth = 0; at && depth < 3; at = at.parentElement, depth++) {
            const cls = typeof at.className === "string" ? at.className : "";
            if (STEP_NAMED.test(`${cls} ${at.id ?? ""} ${at.getAttribute?.("aria-label") ?? ""}`)) return true;
        }
        return false;
    };
    const isCurrentStep = (el) => {
        if (el.getAttribute("aria-current") === "step") return true;
        if (el.getAttribute("role") === "tab") {
            return el.getAttribute("aria-selected") === "true" && !!el.closest('[role="tablist"]');
        }
        const cls = typeof el.className === "string" ? el.className : "";
        return el.tagName === "LI" && ACTIVE.test(cls) && !!el.parentElement && namedForSteps(el.parentElement);
    };
    for (const marked of allElements) {
        if (!marked.getAttribute || !isVisible(marked) || !isCurrentStep(marked)) continue;
        let item = marked.closest('li, [role="tab"], [role="listitem"]') ?? marked;
        while (item.parentElement && item.parentElement.children.length < 2) item = item.parentElement;
        const parent = item.parentElement;
        if (!parent || stepParents.has(parent)) continue;
        stepParents.add(parent);
        const items = [...parent.children].filter((child) =>
            child.tagName === item.tagName && isVisible(child) && clean(child.textContent));
        const current = items.filter((child) =>
            isCurrentStep(child) || [...child.querySelectorAll("*")].some((inner) => isCurrentStep(inner)));
        if (items.length < 2 || items.length > 12 || current.length !== 1) continue;
        stepLists.push({
            labels: items.map((child) => clean(child.textContent).slice(0, 80)),
            current: items.indexOf(current[0]),
        });
    }

    // Only field-local diagnostics go to the answer model. Do not include raw HTML or
    // unrelated values, hidden inputs, credentials or page scripts.
    for (const field of fields) {
        const el = registry[field.id];
        field.htmlId = el.id || "";
        // Oracle marks a required question on its label alone, and signs with a plain name field.
        if (el.closest(".input-row")?.querySelector(".input-row__label--required")) field.required = true;
        if (/^please provide a response$/i.test(field.label)) {
            const above = (el.closest(".apply-flow-block")?.innerText ?? "").split(/please provide a response/i)[0];
            field.label = clean(above).slice(0, 600) || field.label;
        }
        if (el.closest(".apply-flow-esign")) {
            field.oracleSignature = /^full name\W*$/i.test(field.label)
                && location.pathname.includes("/hcmUI/CandidateExperience/");
            field.label = "Electronic signature: " + field.label;
        }
        field.formId = el.form ? register("form", el.form) : "";
        field.constraints = ["placeholder", "pattern", "min", "max", "maxlength", "step"]
            .filter(key => el.hasAttribute(key))
            .map(key => key + "=" + clean(el.getAttribute(key)).slice(0, 100)).join(", ");
        const invalid = el.getAttribute("aria-invalid") === "true";
        const ref = invalid && (el.getAttribute("aria-errormessage") || el.getAttribute("aria-describedby"));
        const message = ref && ref.split(/\s+/).map(id => el.getRootNode().getElementById?.(id))
            .filter(isVisible).map(node => clean(node.textContent)).join(" ");
        const root = el.getRootNode();
        const linked = el.id && ["_error", "-error", "_err"].map(suffix => root.getElementById?.(el.id + suffix))
            .find(node => node && isVisible(node) && clean(node.textContent));
        const group = el.closest('.form-group, .iCIMS_FieldRow, [data-automation-id^="formField-"]');
        const local = group && group.querySelectorAll("input:not([type=hidden]),textarea,select").length === 1
            && [...group.querySelectorAll('.invalid-feedback,.iCIMS_ErrorMessage,[role=alert],.error-message,[data-automation-id="inputAlert"]')].find(isVisible);
        field.validation = (message || clean((linked || local)?.textContent) || el.validationMessage || (invalid ? "The site marked this field invalid" : "")).slice(0, 240);
    }

    // Visible errors
    const errors = [];
    const seenErrors = new Set();
    for (const el of allElements) {
        if (!isVisible(el)) continue;
        const role = (el.getAttribute?.("role") ?? "").toLowerCase();
        const cls = typeof el.className === "string" ? el.className.toLowerCase() : "";
        if (role === "alert" || cls.includes("error-message") || cls.includes("field-error") || cls.includes("invalid-feedback")) {
            const text = clean(el.textContent);
            // Oracle reads the bare name of a message out when its text is missing.
            if (/^apply-flow\./.test(text)) continue;
            if (text && text.length < 240 && !seenErrors.has(text)) {
                seenErrors.add(text);
                errors.push(text);
            }
        }
    }

    // Sites keep dialogs such as an idle warning in the page while they are hidden, headings included.
    const shownHeading = clean([...document.querySelectorAll("h1, h2")].find(isVisible)?.textContent);

    // Detection flags
    const bodyText = (document.body?.innerText ?? "").slice(0, 12000);
    const hasPassword = allElements.some((el) => el.tagName === "INPUT" && el.type === "password" && isVisible(el));
    const signInHeading = fields.length <= 2 && /\b(sign in|log in|login|create an account|enter verification code)\b/i.test(
        shownHeading
    );
    // Some applications ask for a new password beside the resume. A sign-in page takes no resume.
    const signIn = (hasPassword && !fields.some((field) => field.widget === "file")) || signInHeading;
    const closed = fields.length === 0 && /\b(job (is )?(no longer|closed|filled|expired)|position has been filled|no longer accepting applications|posting (is )?(closed|expired|unavailable)|this job has expired)\b/i.test(bodyText);
    const solvedCaptcha = [...document.querySelectorAll('textarea[name="g-recaptcha-response"], textarea[name="h-captcha-response"], input[name="cf-turnstile-response"]')]
        .some((el) => (el.value ?? "").trim().length > 0);
    const challenges = 'iframe[src*="/recaptcha/"][src*="bframe"], iframe[src*="/recaptcha/"][src*="anchor"], iframe[src*="hcaptcha.com"], iframe[src*="challenges.cloudflare.com"]';
    const captcha = !solvedCaptcha && [...document.querySelectorAll(challenges)].some((frame) => {
        const src = frame.getAttribute("src") ?? "";
        // An invisible hCaptcha keeps that word when it opens a puzzle for the user, in a frame of its own.
        const puzzle = src.includes("frame=challenge");
        if ((src.includes("size=invisible") && !puzzle) || frame.closest(".grecaptcha-badge")) return false;
        const box = frame.getBoundingClientRect();
        if (puzzle && (box.right <= 0 || box.bottom <= 0)) return false;
        return box.width > 80 && box.height > 40 && getComputedStyle(frame).visibility !== "hidden";
    });

    const heading = shownHeading.slice(0, 160);
    const main = document.querySelector("main, [role='main'], article") ?? document.body;
    const description = (main?.innerText ?? "").replace(/\n{3,}/g, "\n\n").trim().slice(0, 6000);

    return {
        documentId: String(performance.timeOrigin),
        url: location.href,
        title: document.title.replace(/^[\u2800-\u28ff] /, "").trim(),
        heading,
        description,
        iframeUrls,
        formIframes,
        closed,
        captcha,
        signIn,
        errors,
        buttons,
        fields,
        stepLists,
    };
})()"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn followups_stay_in_the_identified_application_and_preserve_existing_values() {
        let mut snapshot: Snapshot = serde_json::from_value(json!({"fields":[
            {"id":"f1","formId":"job","label":"Email *","widget":"email","held":true,"value":"ada@example.com"},
            {"id":"f2","formId":"job","label":"License number","widget":"text","required":true},
            {"id":"f3","formId":"newsletter","label":"Full name","widget":"text","required":true},
            {"id":"f4","formId":"job","label":"City","widget":"text","required":true,"held":true,"value":"Chicago"}
        ]}))
        .unwrap();
        let whole = Report {
            outcomes: vec![apply::Outcome {
                title: "Email".into(),
                question: None,
                required: true,
                result: FieldResult::Filled {
                    shown: "ada@example.com".into(),
                    by: apply::Source::StandardAnswer,
                },
            }],
            model_problem: None,
            note: None,
            end: End::Page,
        };
        let (_, form) = followups(&snapshot, &whole).unwrap();
        assert_eq!(form.fields.len(), 1);
        assert_eq!(form.fields[0].path, "f2");
        snapshot.fields[0].value = "another@example.com".into();
        assert!(followups(&snapshot, &whole).is_none());
    }

    #[test]
    fn generic_accepts_company_sites_and_excludes_linkedin_and_simplify() {
        assert!(is_posting("https://careers.example.com/jobs/42"));
        assert!(is_posting("https://example.fa.us2.oraclecloud.com/hcmUI/job/1"));
        assert!(is_posting("http://127.0.0.1:8080/apply"));
        assert!(!is_posting("https://www.linkedin.com/jobs/view/123"));
        assert!(!is_posting("https://linkedin.com/jobs/view/123"));
        assert!(!is_posting("https://simplify.jobs/p/1"));
        assert!(!is_posting("chrome://extensions/"));
        assert!(!is_posting("about:blank"));
    }

    #[test]
    fn posting_address_strips_tracking_params_but_keeps_functional_ones() {
        assert_eq!(
            posting_address("https://careers.example.com/apply?jobId=42&utm_source=linkedin&fbclid=abc#form")
                .as_deref(),
            Some("https://careers.example.com/apply?jobId=42")
        );
        assert_eq!(
            posting_address("https://careers.example.com/jobs/42?utm_medium=email#top").as_deref(),
            Some("https://careers.example.com/jobs/42")
        );
        assert_eq!(posting_address("https://simplify.jobs/p/1"), None);
    }

    #[test]
    fn configured_in_urls_hands_off_top_level_and_embedded_ats_iframes() {
        assert_eq!(
            configured_in_urls(&[
                "https://careers.example.com/jobs/42".into(),
                "https://boards.greenhouse.io/embed/job_app?token=12345".into(),
            ]),
            Some((
                System::Greenhouse,
                Some("https://boards.greenhouse.io/embed/job_app?token=12345".into())
            ))
        );
        assert_eq!(
            configured_in_urls(&["https://jobs.ashbyhq.com/example/0f3b8231-3a32-478a-b994-3441f4bb9401".into(),]),
            Some((System::Ashby, None))
        );
        assert_eq!(
            configured_in_urls(&["https://careers.example.com/jobs/42".into()]),
            None
        );
    }

    #[test]
    fn a_grouped_number_is_the_number_typed() {
        assert!(same_amount("180,000", "180000"));
        assert!(same_amount("1,180,000", "1180000"));
        for (shown, typed) in [
            ("18,0000", "180000"),
            ("180,000", "18000"),
            ("1,2", "12"),
            ("", ""),
            ("a,bcd", "abcd"),
        ] {
            assert!(!same_amount(shown, typed), "{shown} is not {typed}");
        }
    }

    #[test]
    fn only_oracles_application_steps_prove_that_next_goes_on() {
        let oracle = "/hcmUI/CandidateExperience/en/sites/CX_1/job/42";
        assert!(oracle::is_apply_step(&format!(
            "https://example.fa.ocs.oraclecloud.com{oracle}/apply/email"
        )));
        assert!(oracle::is_apply_step(&format!(
            "https://careers.example.com{oracle}/apply/section/1?x=1"
        )));
        assert!(!oracle::is_apply_step(&format!(
            "https://example.fa.ocs.oraclecloud.com{oracle}"
        )));
        assert!(!oracle::is_apply_step(
            "https://careers.example.com/jobs/42/apply/email"
        ));
        assert!(!oracle::is_apply_step(&format!(
            "https://careers.example.com/apply/?next={oracle}"
        )));
    }

    #[test]
    fn final_submit_guard_blocks_submit_but_allows_apply_on_job_description_pages() {
        assert!(is_final_submit("Submit", false));
        assert!(is_final_submit("Submit Application", true));
        assert!(is_final_submit("Send application", true));
        assert!(is_final_submit("Send my application", false));
        assert!(is_final_submit("Apply Now", true));
        // On a job description page with no fields yet, "Apply" opens the form.
        assert!(!is_final_submit("Apply", false));
        assert!(!is_final_submit("Apply Now", false));
        assert!(!is_final_submit("Next", true));
        assert!(!is_final_submit("Save and Continue", true));
    }

    #[test]
    fn lever_required_marks_and_location_feedback_do_not_create_new_questions() {
        assert!(same_question(
            "Current location ✱No location found. Try entering a different locationLoading",
            "Current location"
        ));
        assert!(same_question("Undergraduate GPA?✱", "Undergraduate GPA?"));
        assert!(!same_question("Graduate GPA?✱", "Undergraduate GPA?"));
    }

    #[test]
    fn a_list_option_is_picked_only_when_it_says_the_answer() {
        let pick = |wanted: &str, options: &[&str]| {
            let options: Vec<String> = options.iter().map(|option| (*option).to_owned()).collect();
            best_option(wanted, &options).map(|index| options[index].clone())
        };
        assert_eq!(
            pick("United States of America", &["Canada +1", "United States +1"]).as_deref(),
            Some("United States +1")
        );
        let places = ["Springfield, MO, USA", "Springfield, IL, USA"];
        assert_eq!(
            pick("Springfield, Illinois", &places).as_deref(),
            Some("Springfield, IL, USA")
        );
        assert_eq!(pick("Austin, Texas", &places), None);
        assert_eq!(
            pick("US", &["Australia", "Austria", "United States"]).as_deref(),
            Some("United States")
        );
        assert_eq!(
            pick("United States of America", &["United", "United States"]).as_deref(),
            Some("United States")
        );
        assert_eq!(
            pick(
                "I am not a protected veteran",
                &["I am a protected veteran", "I do not identify as a protected veteran"]
            )
            .as_deref(),
            Some("I do not identify as a protected veteran")
        );
        assert_eq!(
            pick(
                "I am not a protected veteran",
                &["No military service", "I am a veteran"]
            ),
            None
        );
        assert_eq!(
            pick("No military service", &["No", "I am not a protected veteran"]),
            None
        );
        assert_eq!(pick("Male", &["Female", "Male"]).as_deref(), Some("Male"));
        assert_eq!(pick("Man", &["Woman", "Male"]).as_deref(), Some("Male"));
        assert_eq!(pick("Male", &["Woman", "Man"]).as_deref(), Some("Man"));
        assert_eq!(pick("Male", &["Female", "Other"]), None);
        assert_eq!(pick("Man", &["Woman", "Other"]), None);
        assert_eq!(
            pick(
                "No, I am not a veteran",
                &["I am a protected veteran", "I am not a protected veteran"]
            )
            .as_deref(),
            Some("I am not a protected veteran")
        );
        assert_eq!(
            pick("I am not a veteran", &["Yes", "No", "Prefer not to say"]).as_deref(),
            Some("No")
        );
        assert_eq!(
            pick(
                "No, I do not have a disability",
                &["Yes, I have a disability", "No, I don't have a disability"]
            )
            .as_deref(),
            Some("No, I don't have a disability")
        );
        assert_eq!(
            pick(
                "No, I do not have a disability and have not had one in the past",
                &["Yes", "No", "I don't wish to answer"]
            )
            .as_deref(),
            Some("No")
        );
        assert_eq!(pick("Asian", &["East Asian", "South Asian", "Southeast Asian"]), None);
        assert_eq!(
            pick("Asian", &["Asian: East Asian", "Asian: South Asian", "White"]),
            None
        );
        assert_eq!(
            pick("Asian", &["White", "Asian (Not Hispanic)"]).as_deref(),
            Some("Asian (Not Hispanic)")
        );
        assert_eq!(
            pick("I am not a veteran", &["Yes, I am a veteran", "No, I am not a veteran"]).as_deref(),
            Some("No, I am not a veteran")
        );
        assert_eq!(
            pick(
                "San Jose, California",
                &["San Jose, CA, USA", "San Jose, CA, USA, Airport"]
            )
            .as_deref(),
            Some("San Jose, CA, USA")
        );
        assert_eq!(
            pick("South Asian", &["East Asian", "South Asian", "Southeast Asian"]).as_deref(),
            Some("South Asian")
        );
        assert_eq!(
            pick(
                "Straight / heterosexual",
                &["Bisexual", "Gay or Lesbian", "Heterosexual"]
            )
            .as_deref(),
            Some("Heterosexual")
        );
        assert_eq!(
            pick(
                "Straight / heterosexual",
                &["Bisexual", "Straight (not gay or lesbian)"]
            )
            .as_deref(),
            Some("Straight (not gay or lesbian)")
        );
        assert_eq!(pick("No", &["I do not know", "None"]), None);
        assert_eq!(
            pick("Bachelor", &["Master's Degree", "Bachelor's Degree"]).as_deref(),
            Some("Bachelor's Degree")
        );
    }

    #[test]
    fn a_current_position_typed_as_text_is_not_a_yes_or_no() {
        let role = |widget: &str| {
            infer_work_part(&ScannedField {
                widget: widget.into(),
                label: "Current position".into(),
                ..Default::default()
            })
        };
        assert_eq!(role("text"), None);
        assert_eq!(role("checkbox"), Some(WorkPart::Current));
    }

    #[test]
    fn only_buttons_that_open_add_or_lead_to_the_review_may_be_pressed() {
        let button = |text: &str| ScannedButton {
            text: text.into(),
            ..Default::default()
        };
        for text in ["+ Add another", "Add experience", "Review application", "Review"] {
            assert_eq!(may_press(&button(text), false, false), Press::Allowed, "{text}");
        }
        for text in [
            "Apply",
            "Quick apply",
            "I'm interested",
            "Start application",
            "Accept all cookies",
        ] {
            assert_eq!(
                may_press(&button(text), true, false),
                Press::Allowed,
                "{text} opens the form"
            );
            assert_eq!(
                may_press(&button(text), false, false),
                Press::MaySend,
                "{text} on a form"
            );
        }
        // A review page the user hands back has no fields, so it looks like a first page.
        for text in [
            "Finish",
            "Confirm",
            "Done",
            "Send",
            "Complete",
            "Confirm and apply",
            "Submit",
            "Review and submit",
        ] {
            assert_eq!(
                may_press(&button(text), true, true),
                Press::MaySend,
                "{text} on a page without fields"
            );
        }
        let link = ScannedButton {
            href: Some("https://careers.example.com/bewerben".into()),
            ..button("Jetzt bewerben")
        };
        assert_eq!(may_press(&link, true, false), Press::Allowed);
        assert_eq!(may_press(&link, false, false), Press::MaySend);
    }

    #[test]
    fn a_button_that_only_goes_on_needs_a_review_named_later_in_the_steps() {
        let button = |text: &str| ScannedButton {
            text: text.into(),
            ..Default::default()
        };
        for text in ["Next", "Next \u{2192}", "Continue", "Save & Continue", "Proceed"] {
            for opening in [false, true] {
                assert_eq!(
                    may_press(&button(text), opening, false),
                    Press::MayBeTheLastStep,
                    "{text} with no proof"
                );
                assert_eq!(
                    may_press(&button(text), opening, true),
                    Press::Allowed,
                    "{text} with proof"
                );
            }
        }
    }

    #[test]
    fn only_a_review_after_the_current_step_proves_the_step_is_not_the_last() {
        let list = |labels: &[&str], current: usize| StepList {
            labels: labels.iter().map(|label| (*label).to_owned()).collect(),
            current,
        };
        let form = ["1 Your details", "2 Questions", "3 Review & submit"];
        assert!(names_a_later_review(&[list(&form, 0)]));
        assert!(names_a_later_review(&[list(&form, 1)]));
        assert!(names_a_later_review(&[list(&["Details", "Review", "Confirmation"], 0)]));
        assert!(names_a_later_review(&[list(&["Details", "Summary", "Done"], 0)]));

        // No list, the review itself, and a mark outside the list.
        assert!(!names_a_later_review(&[]));
        assert!(!names_a_later_review(&[list(&form, 2)]));
        assert!(!names_a_later_review(&[list(&form, 3)]));
        // Later steps that do not say where the application is sent.
        assert!(!names_a_later_review(&[list(&["Details", "Questions"], 0)]));
        assert!(!names_a_later_review(&[list(&["Profile", "Assessments"], 0)]));
        assert!(!names_a_later_review(&[list(&["Details", "Confirmation"], 0)]));
        // How the company hires is not the form's steps.
        assert!(!names_a_later_review(&[list(
            &["Apply", "Review", "Interview", "Offer"],
            0
        )]));
        // Two lists that disagree.
        assert!(!names_a_later_review(&[list(&form, 0), list(&form, 2)]));
    }

    #[test]
    fn recording_requires_a_new_application_receipt() {
        let start = "https://careers.example/apply";
        for end in ["success", "thank-you", "confirmation", "auth/application-submitted"] {
            assert!(!confirms_application(
                start,
                "Apply",
                &format!("{start}/{end}"),
                "Thank you"
            ));
        }
        assert!(!confirms_application(
            start,
            "Apply",
            start,
            "Application submitted? Check here"
        ));
        assert!(!confirms_application(
            start,
            "Application submitted",
            start,
            "Application submitted - ACME"
        ));
        assert!(confirms_application(
            start,
            "Apply",
            start,
            "Application received - ACME"
        ));
        assert!(confirms_application(
            start,
            "Apply",
            "https://careers.example/application-submitted",
            "Done"
        ));
    }

    #[test]
    fn looks_submitted_requires_a_change_to_a_confirmation_url_or_title() {
        let initial_url = "https://careers.example.com/jobs/42/apply";
        let initial_title = "Apply - Backend Engineer";
        assert!(!looks_submitted(initial_url, initial_title, initial_url, initial_title));
        assert!(looks_submitted(
            initial_url,
            initial_title,
            "https://careers.example.com/jobs/42/thank-you",
            initial_title
        ));
        assert!(looks_submitted(
            initial_url,
            initial_title,
            initial_url,
            "Thank you for applying - Example Co"
        ));
        // A sign-in or an email check that went through is not an application that went through.
        for address in [
            "https://careers.example.com/auth/success",
            "https://careers.example.com/login/success?next=apply",
            "https://careers.example.com/users/confirmation?token=abc",
            "https://careers.example.com/verify-email/confirmed",
        ] {
            assert!(
                !looks_submitted(initial_url, initial_title, address, initial_title),
                "{address}"
            );
        }
        // If the page already started on a URL with "success", do not false-positive.
        assert!(!looks_submitted(
            "https://careers.example.com/customer-success/apply",
            initial_title,
            "https://careers.example.com/customer-success/apply?step=2",
            initial_title
        ));
    }

    #[test]
    fn build_form_maps_widgets_roles_and_overrides_into_questions() {
        let snapshot = Snapshot {
            fields: vec![
                ScannedField {
                    id: "f1".into(),
                    widget: "file".into(),
                    label: "Resume / CV".into(),
                    required: true,
                    ..Default::default()
                },
                ScannedField {
                    id: "f2".into(),
                    widget: "text".into(),
                    label: "First Name".into(),
                    autocomplete: "given-name".into(),
                    required: true,
                    ..Default::default()
                },
                ScannedField {
                    id: "f3".into(),
                    widget: "select".into(),
                    label: "Authorized to work in the US?".into(),
                    options: vec![
                        ScannedOption {
                            label: "Yes".into(),
                            ..Default::default()
                        },
                        ScannedOption {
                            label: "No".into(),
                            ..Default::default()
                        },
                    ],
                    required: true,
                    ..Default::default()
                },
                ScannedField {
                    id: "f4".into(),
                    widget: "text".into(),
                    label: "Title".into(),
                    section: "Work Experience 1".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let overrides = HashMap::from([("f4".to_owned(), Role::Work(0, WorkPart::Title))]);
        let form = build_form(&snapshot, "Backend Engineer", "Build APIs.", &overrides);
        assert_eq!(form.fields.len(), 4);
        assert_eq!(form.fields[0].question.kind, Kind::File);
        assert_eq!(form.fields[0].question.role, Some(Role::Resume));
        assert_eq!(form.fields[1].question.role, Some(Role::FirstName));
        assert_eq!(form.fields[2].question.kind, Kind::YesNo);
        assert_eq!(form.fields[3].question.role, Some(Role::Work(0, WorkPart::Title)));
    }

    #[test]
    fn screen_action_parses_fill_click_stop_and_role_overrides() {
        let fill = parse_screen_action(&json!({
            "action": "fill",
            "button_id": null,
            "at_review": false,
            "reason": "Fill the work history fields.",
            "role_overrides": [
                { "field_id": "f4", "role": "work_0_title" },
                { "field_id": "f5", "role": "school_1_degree" },
                { "field_id": "f6", "role": "unknown_role" }
            ]
        }))
        .unwrap();
        assert_eq!(
            fill,
            ScreenAction::Fill {
                role_overrides: HashMap::from([
                    ("f4".to_owned(), Role::Work(0, WorkPart::Title)),
                    ("f5".to_owned(), Role::School(1, SchoolPart::Degree)),
                ])
            }
        );

        let click = parse_screen_action(&json!({
            "action": "click",
            "button_id": "b2",
            "at_review": false,
            "reason": "Open the application form.",
            "role_overrides": []
        }))
        .unwrap();
        assert_eq!(
            click,
            ScreenAction::Click {
                button_id: "b2".into(),
                reason: "Open the application form.".into(),
            }
        );

        let stop = parse_screen_action(&json!({
            "action": "stop",
            "button_id": null,
            "at_review": true,
            "reason": "Ready to submit.",
            "role_overrides": []
        }))
        .unwrap();
        assert_eq!(
            stop,
            ScreenAction::Stop {
                reason: "Ready to submit.".into(),
                at_review: true,
            }
        );
    }

    #[test]
    fn a_phone_number_a_site_redrew_counts_as_entered() {
        assert!(phone_matches_country("1", "(415) 555-0100", "14155550100"));
        assert!(!phone_matches_country("91", "(415) 555-0100", "14155550100"));
        assert!(same_phone("+14155550100", "+1 415 555 0100"));
        assert!(same_phone("(415) 555-0100", "415 555 0100"));
        assert!(!same_phone("+14155550199", "+1 415 555 0100"));
        assert!(!same_phone("62701", "62 701"));
        assert!(!same_phone("Ada", "Ada"));
    }

    #[test]
    fn embed_form_url_picks_unknown_form_iframes_and_skips_trackers_and_captchas() {
        let snapshot = Snapshot {
            url: "https://careers.example.com/jobs/42".into(),
            form_iframes: vec![
                "https://www.google.com/recaptcha/api2/anchor".into(),
                "https://www.youtube.com/embed/abc".into(),
                "https://jobs.smartrecruiters.com/ExampleCo/7440000123".into(),
            ],
            ..Default::default()
        };
        let mut visited = HashSet::new();
        assert_eq!(
            embed_form_url(&snapshot, &visited).as_deref(),
            Some("https://jobs.smartrecruiters.com/ExampleCo/7440000123")
        );
        visited.insert("https://jobs.smartrecruiters.com/ExampleCo/7440000123".into());
        assert_eq!(embed_form_url(&snapshot, &visited), None);
    }

    #[test]
    fn build_form_maps_single_and_repeated_work_and_education_blocks_in_order() {
        let snapshot = Snapshot {
            fields: vec![
                ScannedField {
                    id: "f1".into(),
                    widget: "text".into(),
                    label: "Job Title".into(),
                    section: "Work Experience".into(),
                    ..Default::default()
                },
                ScannedField {
                    id: "f2".into(),
                    widget: "text".into(),
                    label: "Company".into(),
                    section: "Work Experience".into(),
                    ..Default::default()
                },
                ScannedField {
                    id: "f3".into(),
                    widget: "text".into(),
                    label: "Job Title".into(),
                    section: "Work Experience".into(),
                    ..Default::default()
                },
                ScannedField {
                    id: "f4".into(),
                    widget: "text".into(),
                    label: "School".into(),
                    section: "Education".into(),
                    ..Default::default()
                },
                ScannedField {
                    id: "f5".into(),
                    widget: "text".into(),
                    label: "Degree".into(),
                    section: "Education".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let form = build_form(&snapshot, "Engineer", "", &HashMap::new());
        let roles: Vec<Option<Role>> = form.fields.iter().map(|field| field.question.role).collect();
        assert_eq!(
            roles,
            [
                Some(Role::Work(0, WorkPart::Title)),
                Some(Role::Work(0, WorkPart::Company)),
                Some(Role::Work(1, WorkPart::Title)),
                Some(Role::School(0, SchoolPart::Name)),
                Some(Role::School(0, SchoolPart::Degree)),
            ]
        );
    }

    fn work_answers(fields: &[(&str, &str)]) -> Vec<Option<Answer>> {
        let answers: Answers = serde_json::from_str(
            r#"{ "name": "Ada Example", "email": "ada@example.com", "phone": "+1 555 0100", "resume": "/tmp/ada.pdf",
                 "rules": [],
                 "work": [
                    { "title": "Engineer", "company": "Example Robotics", "location": "Springfield", "from": "2023-06" },
                    { "title": "Intern", "company": "Example Labs", "location": "Chicago", "from": "2022-01", "to": "2022-08" }
                 ] }"#,
        )
        .unwrap();
        let snapshot = Snapshot {
            fields: fields
                .iter()
                .enumerate()
                .map(|(at, (label, section))| ScannedField {
                    id: format!("f{at}"),
                    widget: "text".into(),
                    label: (*label).into(),
                    section: (*section).into(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        build_form(&snapshot, "Engineer", "", &HashMap::new())
            .fields
            .iter()
            .map(|field| answers.answer(&field.question).ok())
            .collect()
    }

    #[test]
    fn a_standalone_company_question_does_not_shift_the_work_block() {
        let text = |text: &str| Some(Answer::Text(text.into()));
        assert_eq!(
            work_answers(&[
                ("Current company", "Personal information"),
                ("Job title", "Work Experience"),
                ("Company", "Work Experience"),
            ]),
            [text("Example Robotics"), text("Engineer"), text("Example Robotics")]
        );
    }

    #[test]
    fn start_month_and_year_are_of_one_job() {
        let section = "Work Experience";
        let snapshot = Snapshot {
            fields: ["Job title", "Start month", "Start year"]
                .iter()
                .enumerate()
                .map(|(at, label)| ScannedField {
                    id: format!("f{at}"),
                    widget: "text".into(),
                    label: (*label).into(),
                    section: section.into(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let form = build_form(&snapshot, "Engineer", "", &HashMap::new());
        let jobs: Vec<_> = form
            .fields
            .iter()
            .map(|field| match field.question.role {
                Some(Role::Work(place, _)) => place,
                role => panic!("{role:?}"),
            })
            .collect();
        assert_eq!(jobs, [0, 0, 0], "the job each field is about");
    }

    #[test]
    fn work_blocks_count_up_when_a_question_comes_again() {
        let text = |text: &str| Some(Answer::Text(text.into()));
        let section = "Work Experience";
        // The current job's block says "Current company", and has a city beside its location.
        assert_eq!(
            work_answers(&[
                ("Current company", section),
                ("Job title", section),
                ("Location", section),
                ("City", section),
                ("Company", section),
                ("Job title", section),
            ]),
            [
                text("Example Robotics"),
                text("Engineer"),
                text("Springfield"),
                text("Springfield"),
                text("Example Labs"),
                text("Intern"),
            ]
        );
        // A question about the current job after the blocks is still about the first job.
        assert_eq!(
            work_answers(&[
                ("Company", section),
                ("Company", section),
                ("Current employer", "Other questions")
            ])[2],
            text("Example Robotics")
        );
    }
}
