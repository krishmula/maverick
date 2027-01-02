//! What every application system shares: the form as questions, the plan for answering them,
//! and the report. Each system, such as Ashby, adds how it reads its form and how an answer
//! goes into its page.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::time::Instant;

use crate::amazon;
use crate::answers::{Answer, Answers, Kind, Question, Role, Unanswered, own_words, refuses_transcript, yes_or_no};
use crate::application_answers::sensitive;
use crate::ashby;
use crate::eightfold;
use crate::generic;
use crate::greenhouse;
use crate::icims;
use crate::jobs::Application;
use crate::lever;
use crate::model;
use crate::page::{Locator, Page, PageError};
use crate::plan::{Asks, Refused, Saved};
use crate::questions;
use crate::workday;

/// How long a page gets to show an answer after it was entered.
const SETTLE_WAIT: Duration = Duration::from_secs(3);
const SETTLE_GAP: Duration = Duration::from_millis(50);

#[derive(Default)]
pub(crate) struct Submission<'a> {
    pub posting: Option<&'a str>,
    pub presses: usize,
    pub rejected: bool,
}

/// An application system Maverick can fill.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum System {
    Ashby,
    Greenhouse,
    Lever,
    Workday,
    Icims,
    Amazon,
    Eightfold,
    /// Any other HTTP(S) application site filled with Maverick's general form filler.
    Generic,
}

impl System {
    /// A configured application system with tailored code for `address`, if one matches.
    pub fn configured(address: &str) -> Option<Self> {
        ashby::is_posting(address)
            .then_some(Self::Ashby)
            .or_else(|| greenhouse::is_posting(address).then_some(Self::Greenhouse))
            .or_else(|| lever::is_posting(address).then_some(Self::Lever))
            .or_else(|| workday::is_posting(address).then_some(Self::Workday))
            .or_else(|| icims::is_posting(address).then_some(Self::Icims))
            .or_else(|| amazon::is_posting(address).then_some(Self::Amazon))
            .or_else(|| eightfold::is_posting(address).then_some(Self::Eightfold))
    }

    /// The system that hosts the posting at `address`, if Maverick can fill it.
    pub fn of(address: &str) -> Option<Self> {
        Self::configured(address).or_else(|| generic::is_posting(address).then_some(Self::Generic))
    }

    /// The posting's address without anything a tracker or a campaign added to it.
    pub fn posting_address(self, address: &str) -> Option<String> {
        match self {
            Self::Ashby => ashby::posting_address(address),
            Self::Greenhouse => greenhouse::posting_address(address),
            Self::Lever => lever::posting_address(address),
            Self::Workday => workday::posting_address(address),
            Self::Icims => icims::posting_address(address),
            Self::Amazon => amazon::posting_address(address),
            Self::Eightfold => eightfold::posting_address(address),
            Self::Generic => generic::posting_address(address),
        }
    }

    /// The address of the posting's application form.
    pub fn form_address(self, address: &str) -> Option<String> {
        match self {
            Self::Ashby => ashby::form_address(address),
            Self::Greenhouse => greenhouse::form_address(address),
            Self::Lever => lever::form_address(address),
            Self::Workday => workday::form_address(address),
            Self::Icims => icims::form_address(address),
            Self::Amazon => amazon::form_address(address),
            Self::Eightfold => eightfold::form_address(address),
            Self::Generic => generic::form_address(address),
        }
    }

    /// True when the system says, without a browser, that the posting at `address` is gone.
    /// A system Maverick cannot ask, or a question that fails, counts as open: the fill finds out.
    pub async fn is_closed(self, address: &str) -> bool {
        let closed = FillError::Closed.to_string();
        match self {
            Self::Ashby => ashby::read_form(address).await.err() == Some(closed),
            Self::Greenhouse => greenhouse::read_form(address).await.err() == Some(closed),
            Self::Lever => match self.form_address(address) {
                Some(form) => matches!(crate::description::get(&form).await, Ok((404 | 410, _))),
                None => false,
            },
            // A closed iCIMS posting answers 410 Gone, or 404, and sends the browser to the company's site.
            Self::Icims => match self.posting_address(address) {
                Some(posting) => matches!(crate::description::get(&posting).await, Ok((404 | 410, _))),
                None => false,
            },
            // Eightfold's public data on a posting answers 404 once the posting is gone.
            Self::Eightfold => match eightfold::job_data_address(address) {
                Some(data) => matches!(crate::description::get(&data).await, Ok((404, _))),
                None => false,
            },
            Self::Workday | Self::Amazon | Self::Generic => false,
        }
    }

    /// A CSS selector for the element the system shows once an application went through.
    pub fn submitted(self) -> &'static str {
        match self {
            Self::Ashby => ashby::SUBMITTED,
            Self::Greenhouse => greenhouse::SUBMITTED,
            Self::Lever => lever::SUBMITTED,
            Self::Workday => workday::SUBMITTED,
            Self::Icims => icims::SUBMITTED,
            Self::Amazon => amazon::SUBMITTED,
            Self::Eightfold => eightfold::SUBMITTED,
            Self::Generic => generic::SUBMITTED,
        }
    }

    /// Whether the extension may read this system's pages, as its manifest says.
    pub fn extension_reads(self) -> bool {
        matches!(self, Self::Ashby | Self::Greenhouse | Self::Workday)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Ashby => "Ashby",
            Self::Greenhouse => "Greenhouse",
            Self::Lever => "Lever",
            Self::Workday => "Workday",
            Self::Icims => "iCIMS",
            Self::Amazon => "Amazon",
            Self::Eightfold => "Eightfold",
            Self::Generic => "General",
        }
    }

    /// Whether Maverick may press Submit on this system once nothing is left for the user.
    pub fn auto_submits(self) -> bool {
        match self {
            Self::Ashby
            | Self::Greenhouse
            | Self::Lever
            | Self::Workday
            | Self::Icims
            | Self::Eightfold
            | Self::Amazon
            | Self::Generic => true,
        }
    }

    // A generic thank-you, navigation or disappearing form is not proof of receipt.
    // Check the same signal before pressing, including on a repaired form.
    fn confirmation(self) -> String {
        if self == Self::Eightfold {
            return format!(
                "[...document.querySelectorAll({})].some(el => el.getClientRects().length && getComputedStyle(el).visibility === 'visible')",
                quoted(eightfold::SUBMITTED)
            );
        }
        if !matches!(self, Self::Amazon | Self::Generic) {
            return format!(
                "(document.querySelector({}) || location.pathname.includes('/jobTasks/completed/'))",
                quoted(self.submitted())
            );
        }
        format!(
            r#"(() => {{
            const visible = el => el.getClientRects().length && getComputedStyle(el).visibility === "visible";
            if ({amazon} && [...document.querySelectorAll({selector})].some(visible)) return true;
            const receipt = /^(?:(?:your )?application (?:has been |was )?(?:successfully )?(?:submitted|received)(?: successfully)?|(?:thank you|thanks) for (?:applying|your (?:job )?application)|we (?:have )?received your application)[.!]?$/i;
            const confirms = text => receipt.test(text.trim().replace(/\s+/g, " "));
            return confirms(document.title.replace(/^[\u2800-\u28ff] /, "").split(/ [-|] /)[0]) ||
                [...document.querySelectorAll("h1,h2,h3,[role=status],[role=alert]")]
                    .some(el => visible(el) && confirms(el.innerText));
        }})()"#,
            amazon = self == Self::Amazon,
            selector = quoted(amazon::SUBMITTED)
        )
    }

    fn application_button(self) -> Locator {
        let script = format!(
            r#"(() => {{
            if ({confirmed}) return null;
            // Oracle draws this button on the last step alone, beside buttons for the steps before.
            if (/\/hcmUI\/CandidateExperience\/.*\/apply\/section\//.test(location.pathname)) {{
                const last = [...document.querySelectorAll("button.apply-flow-pagination__submit-button")]
                    .filter(el => el.getClientRects().length && !el.disabled);
                return last.length === 1 ? last[0] : null;
            }}
            const label = el => (el.innerText || el.value || el.getAttribute("aria-label") || "").trim().replace(/\s+/g," ");
            const scope = {amazon} ? document.getElementById("REVIEW_AND_SUBMIT") : document;
            if (!scope) return null;
            const actions = [...scope.querySelectorAll('button,input[type=submit],input[type=button],[role=button],a[href]')]
                .filter(el => el.getClientRects().length && getComputedStyle(el).visibility === "visible"
                    && !el.matches(':disabled,[aria-disabled=true]') && !el.closest('[inert]'))
                .filter(el => /\bsubmit\b|^(?:send|apply|next|continue|proceed|save (?:and|&) (?:continue|next)|review|finish|complete|confirm|done)\b/i.test(label(el)));
            if (actions.length !== 1) return null;
            const button = actions[0];
            if (!button.matches('button:not([type=reset]),input[type=submit],input[type=button],[role=button]:not(a)')) return null;
            if (/^(submit|send) (my |your |job )?application$/i.test(label(button))) return button;
            return /^submit$/i.test(label(button)) && ({amazon} || button.form?.querySelector('input[type=file][name*="resume" i]')) ? button : null;
        }})()"#,
            confirmed = self.confirmation(),
            amazon = self == Self::Amazon
        );
        Locator::script("the application Submit button", script)
    }

    /// A script that gives the button that submits the form on screen, or null when the page
    /// does not show exactly one.
    fn submit_button(self) -> Locator {
        let script = match self {
            Self::Workday => {
                r#"(() => {
                    const button = document.querySelector('[data-automation-id="pageFooterNextButton"]');
                    return button?.textContent.trim().toLowerCase() === "submit" && !button.disabled ? button : null;
                })()"#
            }
            Self::Lever => {
                r#"(() => {
                    const button = document.getElementById("btn-submit");
                    return button && button.getClientRects().length > 0 && !button.disabled ? button : null;
                })()"#
            }
            Self::Eightfold => {
                r#"(() => {
                    const found = [...document.querySelectorAll('button[data-test-id="submitApplicationButton"]')]
                        .filter((button) => button.getClientRects().length > 0 && getComputedStyle(button).visibility === "visible" && !button.disabled && button.getAttribute("aria-disabled") !== "true");
                    return found.length === 1 ? found[0] : null;
                })()"#
            }
            Self::Icims => return icims::step_button(None),
            Self::Amazon | Self::Generic => return self.application_button(),
            Self::Ashby | Self::Greenhouse => {
                r#"(() => {
                    const found = [...document.querySelectorAll("button")].filter((button) =>
                        /^submit( application)?$/i.test(button.textContent.trim())
                        && button.getClientRects().length > 0 && !button.disabled);
                    return found.length === 1 ? found[0] : null;
                })()"#
            }
        };
        Locator::script("the Submit button", script)
    }

    /// True when the page shows exactly one button that submits the form.
    pub async fn shows_submit(self, page: &Page) -> Result<bool, PageError> {
        let shown = page
            .evaluate(&format!("!!({})", self.submit_button().as_script()))
            .await?;
        Ok(shown == true)
    }

    /// Presses the form's submit button once and waits for the system to confirm.
    ///
    /// Call this only for a report that `Report::held_for_the_user` lets through. It never
    /// presses twice: a press that is not confirmed is left for the user to look at.
    pub async fn submit(self, page: &Page) -> Result<Sent, FillError> {
        self.submit_if_approved(page, &AtomicBool::new(true)).await
    }

    /// Check the queue's live approval again after waiting for the button.
    pub async fn submit_if_approved(self, page: &Page, may_submit: &AtomicBool) -> Result<Sent, FillError> {
        self.submit_once(page, may_submit, &mut Submission::default(), None)
            .await
    }

    /// Only an explicit rejection can lead to a second press. The same form must still
    /// be present, the rejected fields must be corrected and approval must still hold.
    pub async fn submit_completed(
        self,
        page: &Page,
        answers: &Answers,
        report: &mut Report,
        may_submit: &AtomicBool,
    ) -> Result<Sent, FillError> {
        self.submit_tracked(page, answers, report, may_submit, &mut Submission::default())
            .await
    }

    pub(crate) async fn submit_tracked(
        self,
        page: &Page,
        answers: &Answers,
        report: &mut Report,
        may_submit: &AtomicBool,
        submission: &mut Submission<'_>,
    ) -> Result<Sent, FillError> {
        if report.end == End::Sent {
            return Ok(Sent::Confirmed);
        }
        if let Some(reason) = report.held_for_the_user() {
            return Ok(Sent::Unconfirmed(reason));
        }
        if !self.auto_submits() || !may_submit.load(Ordering::SeqCst) {
            return Ok(Sent::Unconfirmed(
                "Automatic submission is unavailable for this application.".into(),
            ));
        }
        if self == Self::Ashby
            && let Some(reason) = ashby::remaining_questions(page).await?
        {
            return Ok(Sent::Unconfirmed(reason));
        }
        let mut before = generic::scan_page(page).await?;
        if before.captcha || before.sign_in || before.closed {
            return Ok(Sent::Unconfirmed("Check the application tab before submitting.".into()));
        }
        if before.fields.iter().any(|field| refuses(field, answers.handed_back)) {
            if !generic::repair(page, answers, &before, report).await? {
                if self == Self::Eightfold {
                    let current = generic::scan_page(page).await?;
                    if let Some(field) = current.fields.iter().find(|field| refuses(field, answers.handed_back)) {
                        return Ok(Sent::Unconfirmed(format!(
                            "Check {} in the tab: {}",
                            field.label, field.validation
                        )));
                    }
                }
                return Ok(Sent::Unconfirmed(
                    "The page still shows a field error. Check it in the tab.".into(),
                ));
            }
            before = generic::scan_page(page).await?;
        }
        if self.lists_questions() {
            if let Some(reason) = self.complete_the_list(page, answers, report).await? {
                return Ok(Sent::Unconfirmed(reason));
            }
            before = generic::scan_page(page).await?;
        }
        let sent = self
            .submit_once(page, may_submit, submission, Some((&before, &answers.email)))
            .await?;
        if submission.rejected
            && may_submit.load(Ordering::SeqCst)
            && generic::repair(page, answers, &before, report).await?
            && report.held_for_the_user().is_none()
            && may_submit.load(Ordering::SeqCst)
            && page.evaluate(&format!("!({})", self.confirmation())).await? == true
        {
            // A corrected answer can bring up another question.
            if self.lists_questions()
                && let Some(reason) = self.complete_the_list(page, answers, report).await?
            {
                return Ok(Sent::Unconfirmed(reason));
            }
            return self.submit_once(page, may_submit, submission, None).await;
        }
        Ok(sent)
    }

    /// True for a system whose fills list every question the page asks.
    fn lists_questions(self) -> bool {
        matches!(self, Self::Ashby | Self::Greenhouse | Self::Lever)
    }

    /// Answers what the page asks and the report does not list. Gives the reason to leave the form
    /// to the user when a question is still left.
    async fn complete_the_list(
        self,
        page: &Page,
        answers: &Answers,
        report: &mut Report,
    ) -> Result<Option<String>, FillError> {
        let snapshot = generic::scan_page(page).await?;
        if questions::unlisted(&snapshot, report, answers.handed_back).is_empty() {
            return Ok(None);
        }
        questions::catch_up(page, answers, report).await?;
        if let Some(reason) = report.held_for_the_user() {
            return Ok(Some(reason));
        }
        let snapshot = generic::scan_page(page).await?;
        let names = questions::unlisted(&snapshot, report, answers.handed_back);
        Ok(questions::unlisted_reason(&names))
    }

    /// The questions the page asks that the report does not list, by name.
    pub async fn unlisted_questions(self, page: &Page, report: &Report) -> Result<Vec<String>, FillError> {
        Ok(questions::unlisted(&generic::scan_page(page).await?, report, false))
    }

    async fn submit_once(
        self,
        page: &Page,
        may_submit: &AtomicBool,
        submission: &mut Submission<'_>,
        context: Option<(&generic::Snapshot, &str)>,
    ) -> Result<Sent, FillError> {
        if self == Self::Icims {
            return icims::submit(page, may_submit, &mut submission.rejected).await;
        }
        if self == Self::Ashby
            && let Some(reason) = ashby::remaining_questions(page).await?
        {
            return Ok(Sent::Unconfirmed(reason));
        }
        // Recheck the current screen even after repair, which may expose new questions.
        if matches!(self, Self::Generic | Self::Amazon) {
            let screen = generic::scan_page(page).await?;
            if screen.closed
                || screen.sign_in
                || screen.captcha
                || !screen.errors.is_empty()
                || screen
                    .fields
                    .iter()
                    .any(|field| (field.required && !field.held) || !field.validation.is_empty())
                || screen
                    .step_lists
                    .iter()
                    .any(|list| generic::names_a_later_review(std::slice::from_ref(list)))
            {
                return Ok(Sent::Unconfirmed(
                    "Check the remaining application steps and required fields in the tab.".into(),
                ));
            }
        }
        let button = self.submit_button();
        let ready = if self == Self::Eightfold {
            let receipt = self.confirmation();
            let ready = format!(
                "({receipt}) || !!({}) || ({}).length > 0",
                button.as_script(),
                eightfold::REFUSED
            );
            settles(page, &ready).await?;
            if page.evaluate(&receipt).await? == true {
                return Ok(Sent::Confirmed);
            }
            let errors = page
                .evaluate(&format!("({}).slice(0, 3).join(' ')", eightfold::REFUSED))
                .await?;
            if let Some(reason) = errors.as_str().filter(|message| !message.is_empty()) {
                return Ok(Sent::Unconfirmed(format!(
                    "Check the Eightfold form in the tab: {reason}"
                )));
            }
            if let Some(problem) = eightfold::check_submit(page, submission.posting).await? {
                return Ok(Sent::Unconfirmed(problem));
            }
            self.shows_submit(page).await?
        } else {
            self.shows_submit(page)
                .await
                .map_err(during("looking for the Submit button"))?
        };
        if !ready {
            let missing = "The form is complete, and Maverick did not find one Submit button on the page. \
                           Submit it in the tab yourself.";
            return Ok(Sent::Unconfirmed(missing.to_owned()));
        }
        // A browser-blocked native submission never dispatches a submit event. Observe
        // only the selected button's form and only the synchronous validity checks.
        page.evaluate(&format!(
            r#"(() => {{
            const button = {};
            const form = button?.form;
            window.__maverickBlocked = false;
            window.__maverickPressStart = performance.now();
            window.__maverickOracleJob = location.pathname.match(/\/hcmUI\/CandidateExperience\/.*\/job\/([^/]+)\/apply\//)?.[1];
            window.__maverickInvalidBefore = new Set(document.querySelectorAll('[aria-invalid="true"]'));
            const visibleErrors = () => [...document.querySelectorAll('[role="alert"], .ashby-application-form-error, .error-message, .field-error, .invalid-feedback')]
                .filter((el) => {{
                    const rect = el.getBoundingClientRect();
                    return rect.width > 0 && rect.height > 0 && getComputedStyle(el).visibility !== "hidden";
                }})
                .map((el) => (el.innerText ?? el.textContent ?? "").replace(/\s+/g, " ").trim())
                .filter(Boolean);
            window.__maverickErrorsBefore = new Set(visibleErrors());
            if (!form || button.type !== 'submit' || form.noValidate || button.formNoValidate) return;
            button.addEventListener("click", click => {{
                let invalid = false, sent = false;
                const refused = event => {{ if (event.isTrusted && event.target.form === form) invalid = true; }};
                const submitted = () => {{ sent = true; }};
                form.addEventListener("invalid", refused, true);
                form.addEventListener("submit", submitted, true);
                setTimeout(() => {{
                    form.removeEventListener("invalid", refused, true);
                    form.removeEventListener("submit", submitted, true);
                    window.__maverickBlocked = invalid && !sent && click.isTrusted && !click.defaultPrevented;
                }}, 0);
            }}, {{capture:true, once:true}});
        }})()"#,
            button.as_script()
        ))
        .await?;
        let lever_origin = if self == Self::Lever {
            page.evaluate("location.href").await?
        } else {
            serde_json::Value::Null
        };
        let code_request = if self == Self::Greenhouse {
            greenhouse::code_request(page).await
        } else {
            None
        };
        if self == Self::Ashby {
            ashby::saved(page).await?;
            page.evaluate(ashby::WATCH_PRESS).await?;
        }
        let since = jiff::Timestamp::now();
        if !page
            .click_if(&button, || may_submit.load(Ordering::SeqCst))
            .await
            .map_err(during("pressing Submit"))?
        {
            return Ok(Sent::Unconfirmed("Approval was withdrawn before submission.".into()));
        }
        submission.presses += 1;
        submission.rejected = false;
        let look = format!(
            r#"(() => {{
                if ({confirmation}) return "confirmed";
                // Some employers send a finished application back to their job list, with its number.
                if ({workday} && /[?&]Job_Application_ID=/.test(location.search) && !/\/apply(\/|$)/.test(location.pathname)) return "left";

                const text = document.body?.innerText ?? "";
                // Oracle lists the job by its number once it has the application, and names what it
                // is saving in an alert until then.
                const job = window.__maverickOracleJob;
                if (job) {{
                    if (/\/my-profile$/.test(location.pathname) &&
                        text.split(/\s+/).some((word, at, words) => word === job && words[at + 1] === "Applied")) return "confirmed";
                    if (/creating candidate info|saving job application info/i.test(text)) return "waiting";
                }}
                if (window.__maverickSaving) return {saving}.test(text) ? "waiting" : "dropped";
                if (window.__maverickLanded === false && performance.now() - window.__maverickPressedAt > 2000) return "dropped";
                const wrongCode = document.getElementById("email-verification-error")?.innerText?.trim();
                if (wrongCode) return "wrong code: " + wrongCode.slice(0, 200);
                if (/(security|verification) code/i.test(text)) return "code";
                const solved = [...document.querySelectorAll('textarea[name="g-recaptcha-response"], textarea[name="h-captcha-response"], input[name="cf-turnstile-response"]')]
                    .some((el) => (el.value ?? "").trim().length > 0);
                const challenges = 'iframe[src*="/recaptcha/"][src*="bframe"], iframe[src*="/recaptcha/"][src*="anchor"], iframe[src*="hcaptcha.com"], iframe[src*="challenges.cloudflare.com"]';
                const asked = !solved && [...document.querySelectorAll(challenges)].some((frame) => {{
                    const src = frame.getAttribute("src") ?? "";
                    if (src.includes("size=invisible") || frame.closest(".grecaptcha-badge")) return false;
                    const box = frame.getBoundingClientRect();
                    return box.width > 80 && box.height > 40 && getComputedStyle(frame).visibility !== "hidden";
                }});
                if (asked) return "challenge";
                if ({lever} && /[?&]LeverAppId=/.test(location.search)) return {{ url: location.href }};
                if (window.__maverickBlocked) return "refused: The browser rejected a field.";
                const refused = {eightfold} ? {refused} : [];
                if (refused.length > 0) return "refused: " + refused.slice(0, 3).join(" ");
                const before = window.__maverickErrorsBefore ?? new Set();
                const messages = [...document.querySelectorAll('[role="alert"], .ashby-application-form-error, .error-message, .field-error, .invalid-feedback')]
                    .filter((el) => {{
                        const rect = el.getBoundingClientRect();
                        return rect.width > 0 && rect.height > 0 && getComputedStyle(el).visibility !== "hidden";
                    }})
                    .map((el) => (el.innerText ?? el.textContent ?? "").replace(/\s+/g, " ").trim())
                    .filter(Boolean);
                // Long employer restrictions are terminal, not field errors to repair and retry.
                if ({ashby}) {{
                    const refusal = messages.find(t => !before.has(t) && /^we couldn['’]t submit your application/i.test(t));
                    if (refusal) return "declined: " + refusal.slice(0, 500);
                }}
                // Workday reads each new page's name out as an alert.
                const formErrors = messages.filter((t) => t.length < 240 && !/ page is loaded\.?$/i.test(t) && (!before.has(t) || /your form needs corrections|missing entry for required field|please fix the following|please correct the errors/i.test(t)));
                if (!{eightfold} && formErrors.length > 0) return "refused: " + formErrors.slice(0, 3).join(" ");
                if ({ashby} && window.__maverickInvalidBefore) {{
                    const invalid = [...document.querySelectorAll('[aria-invalid="true"]')].filter(el =>
                        !window.__maverickInvalidBefore.has(el) && el.getClientRects().length &&
                        getComputedStyle(el).visibility==="visible");
                    if (invalid.length) return "invalid";
                }}
                return "waiting";
            }})()"#,
            lever = self == Self::Lever,
            ashby = self == Self::Ashby,
            confirmation = self.confirmation(),
            eightfold = self == Self::Eightfold,
            workday = self == Self::Workday,
            refused = eightfold::REFUSED,
            saving = ashby::SAVING,
        );
        let name = self.name();
        let mut deadline = Instant::now() + CONFIRM_WAIT;

        let mut entered_code = false;
        let mut presses = 1;
        while Instant::now() < deadline {
            tokio::time::sleep(CONFIRM_GAP).await;
            let state = match page.evaluate(&look).await {
                Ok(state) => state,
                Err(error) if error.ends_the_work() => return Err(during("waiting for the confirmation")(error)),
                // The page is between two documents right after a submission.
                Err(_) => continue,
            };
            if let (Some(from), Some(url)) = (lever_origin.as_str(), state["url"].as_str())
                && lever::is_receipt(from, url)
            {
                return Ok(Sent::Confirmed);
            }
            let last = state.as_str().unwrap_or("waiting");
            if let Some(reason) = last.strip_prefix("declined: ") {
                return Ok(Sent::Unconfirmed(reason.to_owned()));
            }
            if let Some(problem) = last.strip_prefix("wrong code: ") {
                return Ok(Sent::Unconfirmed(format!(
                    "{name} did not take the code it sent to your email: {problem} The application was not sent. \
                     Enter a new code in the tab."
                )));
            }
            if let Some(errors) = last.strip_prefix("refused: ") {
                submission.rejected = !entered_code;
                if self == Self::Eightfold {
                    page.evaluate(eightfold::REMEMBER_REJECTION).await?;
                }
                return Ok(Sent::Unconfirmed(format!(
                    "Maverick pressed Submit, and {name} did not take the form: {errors} Fix it in the tab, then \
                     submit it yourself."
                )));
            }
            match last {
                "invalid" => {
                    return Ok(Sent::Unconfirmed(
                        "Ashby marked a field invalid after Submit. Check the form and your email before trying again."
                            .into(),
                    ));
                }
                "confirmed" => return Ok(Sent::Confirmed),
                "left" => {
                    return Ok(Sent::Unconfirmed(
                        "Maverick pressed Submit, and Workday went back to its job list with an application number \
                         but no confirmation. The application probably went through. Check your email before trying \
                         again."
                            .into(),
                    ));
                }
                // Ashby said that it did not take the press, or the click never reached the button.
                // Nothing was sent, so another press cannot send twice.
                "dropped" => {
                    if presses == MOST_PRESSES {
                        return Ok(Sent::Unconfirmed(
                            "Ashby did not take any press of Submit, so the application was not sent. Submit it in \
                             the tab yourself."
                                .into(),
                        ));
                    }
                    ashby::saved(page).await?;
                    page.evaluate(ashby::WATCH_PRESS).await?;
                    if !page
                        .click_if(&button, || may_submit.load(Ordering::SeqCst))
                        .await
                        .map_err(during("pressing Submit again"))?
                    {
                        return Ok(Sent::Unconfirmed("Approval was withdrawn before submission.".into()));
                    }
                    presses += 1;
                    deadline = Instant::now() + CONFIRM_WAIT;
                }
                "challenge" => {
                    return Ok(Sent::Unconfirmed(format!(
                        "Maverick pressed Submit, and {name} shows a check that you are human. Solve it in the tab."
                    )));
                }
                "code" if entered_code => continue,
                "code" => {
                    if self == Self::Greenhouse
                        && let Some((before, email)) = context
                        && let Some(request) = &code_request
                        && greenhouse::verify_application(page, before, email, since, may_submit, request).await
                    {
                        entered_code = true;
                        deadline = Instant::now() + CONFIRM_WAIT;
                        // Greenhouse held the application back for the code, so it takes one more press.
                        if greenhouse::code_is_in(page).await {
                            page.wait_for(&button, CODE_TAKEN_WAIT)
                                .await
                                .map_err(during("waiting for Submit to take the code"))?;
                            if !page
                                .click_if(&button, || may_submit.load(Ordering::SeqCst))
                                .await
                                .map_err(during("pressing Submit with the code"))?
                            {
                                return Ok(Sent::Unconfirmed("Approval was withdrawn before submission.".into()));
                            }
                        }
                        continue;
                    }
                    return Ok(Sent::Unconfirmed(format!(
                        "Maverick pressed Submit, and {name} asks for a code it sent to your email. Enter it in the tab."
                    )));
                }
                _ => {}
            }
        }
        let headline = page
            .evaluate(r#"(document.querySelector("h1, h2")?.textContent ?? document.title.replace(/^[\u2800-\u28ff] /, "")).replace(/\s+/g, " ").trim().slice(0, 120)"#)
            .await
            .ok()
            .and_then(|text| text.as_str().map(str::to_owned))
            .unwrap_or_default();
        // Only diagnostic information. An HTTP error or an unchanged form
        // cannot establish that the employer did not receive an application.
        let details = if self == Self::Ashby {
            page.evaluate(r#"(() => {
                const start=window.__maverickPressStart;
                if(start===undefined) return "The document changed.";
                const status=performance.getEntriesByType("resource").filter(e=>e.startTime>=start &&
                    ["fetch","xmlhttprequest"].includes(e.initiatorType) && new URL(e.name).hostname.endsWith(".ashbyhq.com"))
                    .map(e=>e.responseStatus || "unknown").slice(-5);
                const button=[...document.querySelectorAll("button")].find(b=>/^submit( application)?$/i.test(b.innerText.trim()));
                return "Ashby request statuses: "+(status.join(", ") || "none observed")+
                    ". Submit button: "+(!button?"absent":button.disabled?"disabled":"enabled")+". ";
            })()"#).await.ok().and_then(|v|v.as_str().map(str::to_owned)).unwrap_or_default()
        } else {
            String::new()
        };
        Ok(Sent::Unconfirmed(format!(
            "Maverick pressed Submit, and {name} did not confirm within {} seconds. The page says {headline:?}. \
                 {details}Check the tab and your email before trying again. The application may have gone through.",
            CONFIRM_WAIT.as_secs()
        )))
    }

    /// Fills a configured system directly, without delegating back to `generic`.
    pub(crate) async fn fill_configured(
        self,
        page: &Page,
        answers: &Answers,
        may_submit: &AtomicBool,
    ) -> Result<Report, FillError> {
        let mut report = match self {
            Self::Ashby => ashby::fill(page, answers).await,
            Self::Greenhouse => greenhouse::fill(page, answers).await,
            Self::Lever => lever::fill(page, answers).await,
            Self::Workday => workday::fill(page, answers).await,
            Self::Icims => icims::fill_steps(page, answers, &crate::credentials::Keychain, may_submit).await,
            Self::Amazon => amazon::fill(page, answers).await,
            Self::Eightfold => eightfold::fill(page, answers).await,
            Self::Generic => Err(FillError::UnexpectedForm("not a configured system".into())),
        }?;
        if !self.lists_questions() && report.end == End::Page {
            generic::fill_followups(page, answers, &mut report).await?;
        }
        Ok(report)
    }

    /// Fills the form in a tab that is on a posting of this system or on its form.
    /// It never submits.
    pub async fn fill(self, page: &Page, answers: &Answers) -> Result<Report, FillError> {
        let (_, report) = self.fill_resolved(page, answers, &AtomicBool::new(false)).await?;
        Ok(report)
    }

    /// Like `fill`, and also reports which system actually ran when `System::Generic` detected
    /// and handed off to a configured application system.
    pub async fn fill_resolved(
        self,
        page: &Page,
        answers: &Answers,
        may_submit: &AtomicBool,
    ) -> Result<(System, Report), FillError> {
        match self {
            Self::Generic => generic::fill_or_handoff(page, answers, may_submit).await,
            configured => Ok((configured, configured.fill_configured(page, answers, may_submit).await?)),
        }
    }
}

/// The posting's own address, for any system Maverick can fill.
pub fn posting_address(address: &str) -> Option<String> {
    System::of(address)?.posting_address(address)
}

/// How one application system puts an answer into its page.
pub trait Enter {
    /// Enters one answer and returns what the field shows afterwards.
    fn enter(&self, page: &Page, field: &Field, answer: &Answer) -> impl Future<Output = Result<String, Problem>>;
}

#[derive(Debug, PartialEq)]
pub enum FillError {
    /// The tab is not on a posting this code can fill.
    NotAPosting(String),
    /// The posting is no longer listed.
    Closed,
    UnexpectedForm(String),
    /// Stop all page loops when a model answer no longer belongs to the current page.
    Changed(String),
    /// The application is behind an account, and Maverick has no sign-in stored for the system.
    /// `service` is the name of the Keychain item it looks for.
    SignInNeeded {
        system: &'static str,
        service: &'static str,
    },
    /// The site turned the request away for now, as a limit on requests does. The text says what
    /// the user does next.
    Busy(String),
    /// Maverick tried to get past a system's sign-in and stopped. The text says what happened
    /// and what the user does next.
    SignIn(String),
    Page(PageError),
    /// The link to the tab broke. `during` says what the filler was doing.
    Interrupted {
        during: String,
        error: PageError,
    },
}

impl fmt::Display for FillError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAPosting(address) => write!(f, "{address} is not a posting Maverick can fill"),
            Self::Closed => f.write_str("this posting is closed"),
            Self::UnexpectedForm(problem) => {
                write!(f, "the form is described in a way Maverick cannot read: {problem}")
            }
            Self::SignInNeeded { system, service } => write!(
                f,
                "{system} shows the application only to a signed-in account, and Maverick has no {system} \
                 sign-in stored. To store one, run `security add-generic-password -s {service} -a <email> -w` \
                 in Terminal and type the password at the prompt. Then click Let Maverick finish. \
                 Or sign in to {system} in that tab yourself."
            ),
            Self::Changed(what_happened) | Self::Busy(what_happened) | Self::SignIn(what_happened) => {
                f.write_str(what_happened)
            }
            Self::Page(error) => write!(f, "{error}"),
            Self::Interrupted { during, error } => write!(f, "{error} This happened while {during}."),
        }
    }
}

impl std::error::Error for FillError {}

pub fn during(step: impl Into<String>) -> impl FnOnce(PageError) -> FillError {
    let during = step.into();
    move |error| FillError::Interrupted { during, error }
}

impl From<PageError> for FillError {
    fn from(error: PageError) -> Self {
        Self::Page(error)
    }
}

/// One field of the form.
#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    /// The application system's own name for the field, which its code uses to find the field in the page.
    pub path: String,
    pub required: bool,
    /// True when the form already holds an answer in this field.
    pub held: bool,
    pub question: Question,
}

/// What happened to one field.
#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    /// The field's `Field::path`, or empty for a box a filler ticked by itself.
    pub path: String,
    pub title: String,
    /// The question as the fill read it. `None` for a box a filler ticked by itself.
    pub question: Option<Question>,
    pub required: bool,
    pub result: FieldResult,
}

/// A saved answer that did not go in at the first try, and why.
#[derive(Clone, Debug, PartialEq)]
pub struct FirstTryFailure {
    pub title: String,
    pub problem: String,
}

/// What a fill did, field by field.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub outcomes: Vec<Outcome>,
    /// Why the model could not be asked, when it could not. The standard answers still went in.
    pub model_problem: Option<String>,
    /// The saved answers that did not go in at the first try, also those a later try entered.
    pub first_try_failures: Vec<FirstTryFailure>,
    /// What else the user should know about this fill, when an application system has something to say.
    pub note: Option<String>,
    pub end: End,
}

impl Outcome {
    /// True for a required field that still needs the user's answer.
    pub fn is_open(&self) -> bool {
        let answered = matches!(
            self.result,
            FieldResult::Filled { .. } | FieldResult::Left(Unanswered::Held | Unanswered::NotNeeded)
        );
        self.required && !answered
    }
}

/// What the user reads when the model gave nothing for a form.
fn model_away(problem: &str) -> String {
    format!("The model could not be asked: {problem}. Once it answers again, click Let Maverick finish.")
}

impl Report {
    pub(crate) fn empty() -> Self {
        Self {
            outcomes: Vec::new(),
            model_problem: None,
            first_try_failures: Vec::new(),
            note: None,
            end: End::Page,
        }
    }

    /// Adds the first tries that failed on one step of the form. A field that failed on two looks counts once.
    pub(crate) fn add_first_try_failures(&mut self, failures: Vec<FirstTryFailure>) {
        for failure in failures {
            if !self.first_try_failures.iter().any(|known| known.title == failure.title) {
                self.first_try_failures.push(failure);
            }
        }
    }

    /// Notes the fields a filler does not touch, so that the user can see that the form has them.
    pub(crate) fn leave(&mut self, fields: Vec<Field>) {
        self.outcomes.extend(fields.into_iter().map(|field| Outcome {
            path: field.path,
            title: field.question.title.clone(),
            required: field.required,
            question: Some(field.question),
            result: FieldResult::Left(Unanswered::NoRule),
        }));
    }

    /// Why the form waits, when the model could not be asked.
    pub fn without_the_model(&self) -> Option<String> {
        self.model_problem.as_deref().map(model_away)
    }

    /// Whether the fill left something that another fill may answer.
    pub fn is_unfinished(&self) -> bool {
        self.model_problem.is_some()
            || self
                .outcomes
                .iter()
                .any(|outcome| outcome.is_open() || matches!(outcome.result, FieldResult::Failed(_)))
    }

    /// The questions left for the user, when short answers to them are all this form waits for.
    /// Empty when anything else holds the form, such as a consent or an answer that did not go in.
    pub fn open_questions(&self) -> Vec<Question> {
        if self.model_problem.is_some() || !matches!(self.end, End::Page | End::Stopped(_)) {
            return Vec::new();
        }
        if self
            .outcomes
            .iter()
            .any(|outcome| matches!(outcome.result, FieldResult::Failed(_)))
        {
            return Vec::new();
        }
        let named_once = |title: &str| self.outcomes.iter().filter(|outcome| outcome.title == title).count() == 1;
        self.outcomes
            .iter()
            .filter(|outcome| outcome.is_open())
            .map(|outcome| {
                outcome
                    .question
                    .clone()
                    .filter(|question| question.takes_a_short_answer() && named_once(&outcome.title))
            })
            .collect::<Option<_>>()
            .unwrap_or_default()
    }

    /// The questions this fill left nothing to do for.
    pub fn settled(&self) -> Vec<String> {
        self.outcomes
            .iter()
            .filter(|outcome| {
                matches!(
                    outcome.result,
                    FieldResult::Filled { .. } | FieldResult::Left(Unanswered::Held)
                )
            })
            .map(|outcome| outcome.title.clone())
            .collect()
    }

    /// Why the submit is left to the user, or `None` when Maverick may submit the form itself.
    ///
    /// Written answers pass the same submission checks as other answers. The fill checks
    /// their quality before entry and reports an unsuccessful attempt as a failure.
    pub fn held_for_the_user(&self) -> Option<String> {
        let count = |holds: fn(&Outcome) -> bool| self.outcomes.iter().filter(|outcome| holds(outcome)).count();
        let fields = |count: usize, one: &str, many: &str| match count {
            1 => format!("1 {one}"),
            count => format!("{count} {many}"),
        };
        match &self.end {
            End::Stopped(why) | End::MaybeSent(why) => return Some(why.clone()),
            End::Sent => return None,
            End::Page | End::Review => {}
        }
        if let Some(problem) = &self.model_problem {
            return Some(model_away(problem));
        }
        let failed = count(|outcome| matches!(outcome.result, FieldResult::Failed(_)));
        if failed > 0 {
            return Some(format!("{} could not be entered.", fields(failed, "answer", "answers")));
        }
        let decisions = self
            .outcomes
            .iter()
            .filter(|o| o.required && matches!(o.result, FieldResult::Left(Unanswered::NeedsUser)))
            .map(|o| format!("“{}”", limited(&o.title)))
            .collect::<Vec<_>>();
        if !decisions.is_empty() {
            return Some(format!("Your decision is needed on {}.", decisions.join(", ")));
        }
        // A form of several pages checked its own required fields on the way to its last page.
        let open = match self.end {
            End::Review => 0,
            _ => count(Outcome::is_open),
        };
        if open > 0 {
            let needs = if open == 1 { "needs" } else { "need" };
            return Some(format!(
                "{} {needs} your answer.",
                fields(open, "required field", "required fields")
            ));
        }
        None
    }
}

/// What happened after Maverick pressed a form's submit button.
#[derive(Clone, Debug, PartialEq)]
pub enum Sent {
    /// The application system showed that the application went through.
    Confirmed,
    /// The button was pressed and the system did not confirm. The text says what the page showed
    /// and what the user does next.
    Unconfirmed(String),
}

/// How long an application system gets to confirm a submission.
const CONFIRM_WAIT: Duration = Duration::from_secs(60);
/// How long Greenhouse may take to enable Submit once its code is in.
const CODE_TAKEN_WAIT: Duration = Duration::from_secs(5);
/// How often Maverick presses Submit when Ashby drops the press.
const MOST_PRESSES: u32 = 4;
const CONFIRM_GAP: Duration = Duration::from_millis(500);

/// Where a fill ended.
#[derive(Clone, Debug, PartialEq)]
pub enum End {
    /// The form is one page, and the fill went through it.
    Page,
    /// The form has several pages, and the fill stopped before the last one. The text says why.
    Stopped(String),
    /// The site may have the application already, so nothing may load the form again. The text says why.
    MaybeSent(String),
    /// The form has several pages, and the fill reached the last one, which only asks to submit.
    Review,
    /// The site confirmed submission while Maverick was advancing through the form.
    Sent,
}

/// Where an answer came from.
#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    StandardAnswer,
    /// A model worked it out from the user's facts. `basis` is the fact it says it used.
    Model {
        basis: String,
    },
    /// The model wrote this answer from the resume and facts. It passed the writing checks.
    Draft {
        basis: String,
    },
}

/// A posting's application form.
#[derive(Clone, Debug, PartialEq)]
pub struct Form {
    /// The job's title and place, for the model's context.
    pub job: String,
    /// The job description as plain text.
    pub description: String,
    pub fields: Vec<Field>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FieldResult {
    Filled {
        /// What the field shows now.
        shown: String,
        by: Source,
    },
    /// Left as it was, for the user to answer.
    Left(Unanswered),
    /// The answer was known and could not be entered.
    Failed(String),
}

/// The same sequence applies to every platform, including forms discovered by the General Filler.
pub async fn fill_form(page: &Page, answers: &Answers, form: Form, system: &impl Enter) -> Result<Report, FillError> {
    fill_form_with(page, answers, form, system, model::ask).await
}

/// The caller can supply recorded model replies to exercise the entire fill without sending
/// applicant data anywhere. Only the platform and the generic controls can interact with the page.
pub async fn fill_form_with<F>(
    page: &Page,
    answers: &Answers,
    form: Form,
    system: &impl Enter,
    ask: impl Fn(String, String, usize) -> F,
) -> Result<Report, FillError>
where
    F: Future<Output = Result<Vec<model::ModelAnswer>, String>>,
{
    let fields = &form.fields;
    let mut planned: Vec<_> = fields.iter().map(|field| answers.answer(&field.question)).collect();
    let mut sources = vec![Source::StandardAnswer; fields.len()];
    if let Some(draft) = &page.draft {
        for (i, field) in fields.iter().enumerate() {
            // Workday starts a form on the country it guesses from where the user is, so a country
            // the form holds is not one the user picked. State and phone depend on it.
            let guessed = field.question.role == Some(Role::Country) && planned[i].is_ok();
            let kept = field.held && !guessed && (draft.restoring || !draft.edits.is_empty());
            if kept || answers.handed_back && draft.cleared(field) {
                planned[i] = Err(Unanswered::Held);
            } else if planned[i].is_err()
                && !matches!(
                    planned[i],
                    Err(Unanswered::NeedsUser | Unanswered::RulesDisagree | Unanswered::LeftBlank)
                )
                && field.question.decision().is_none()
                && let Some((answer, source)) = draft.previous(field)
            {
                planned[i] = Ok(answer);
                sources[i] = source;
            }
        }
    }
    // A "no" to sharing the transcript, saved or picked on this form, keeps the file back.
    let refused = fields.iter().zip(&planned).any(|(field, plan)| match plan {
        Ok(Answer::YesNo(false)) => refuses_transcript(&field.question.title, "no"),
        Ok(Answer::Choice(picked)) => refuses_transcript(&field.question.title, picked),
        _ => false,
    }) || page.draft.as_ref().is_some_and(|draft| {
        draft.edits.iter().any(|edit| {
            let value = edit
                .value
                .as_str()
                .map_or_else(|| edit.value.to_string(), str::to_owned);
            refuses_transcript(&edit.question, &value)
        })
    });
    if refused {
        for (field, plan) in fields.iter().zip(&mut planned) {
            if matches!(plan, Ok(Answer::File(_))) && field.question.role != Some(Role::Resume) {
                *plan = Err(Unanswered::NeedsUser);
            }
        }
    }
    let mut results = vec![FieldResult::Left(Unanswered::NoRule); fields.len()];
    // The rows of each search list that spells no option like the answer.
    let mut offered = vec![Vec::new(); fields.len()];
    // A resume upload may populate or redraw the rest of the page.
    let mut order: Vec<_> = (0..fields.len()).collect();
    order.sort_by_key(|&i| fields[i].question.role != Some(Role::Resume));
    let filled_before = match answers.settled.is_empty() {
        true => None,
        false => Some(generic::scan_page(page).await?),
    };
    for i in order {
        // An earlier fill settled this one, and the page still holds the answer.
        if let Some(before) = &filled_before
            && answers.settled.contains(&fields[i].question.title)
            && before.control(&fields[i]).is_some_and(|control| control.held)
        {
            results[i] = FieldResult::Left(Unanswered::Held);
            continue;
        }
        // The user reviewed what a form they hand back holds, so it stays. So does the answer
        // Maverick would give. A platform can describe a question without what the tab holds.
        if (fields[i].held || answers.handed_back) && fields[i].question.decision().is_some() {
            let expected = match &planned[i] {
                Ok(Answer::YesNo(true)) => Some("yes"),
                Ok(Answer::Choices(saved)) if saved.len() == 1 => Some(saved[0].as_str()),
                Ok(Answer::Text(saved) | Answer::Choice(saved)) => Some(saved.as_str()),
                _ => None,
            };
            let stays = generic::scan_page(page)
                .await?
                .control(&fields[i])
                .is_some_and(|control| {
                    control.held
                        && control.validation.is_empty()
                        && (answers.handed_back
                            || expected.is_some_and(|ours| control.value.trim().eq_ignore_ascii_case(ours.trim())))
                });
            if stays || fields[i].held && answers.handed_back {
                results[i] = FieldResult::Left(Unanswered::Held);
                continue;
            }
        }
        results[i] = match &planned[i] {
            Ok(answer) => entered(system, page, &fields[i], answer, sources[i].clone(), &mut offered[i]).await?,
            Err(Unanswered::NeedsUser) => FieldResult::Left(Unanswered::NeedsUser),
            Err(_) if fields[i].held => FieldResult::Left(Unanswered::Held),
            Err(why) => FieldResult::Left(why.clone()),
        };
    }

    let mut model_problem = None;
    let mut previous = vec![String::new(); fields.len()];
    let mut snapshot = inspect(page, fields, &mut results, answers.handed_back).await?;
    // The model may get these in on a second try, which would hide that the first one never works.
    // A list that words the answer another way is the model's to match, so it is no failure.
    let first_try_failures: Vec<FirstTryFailure> = (0..fields.len())
        .filter(|&i| planned[i].is_ok() && offered[i].is_empty())
        .filter_map(|i| match &results[i] {
            FieldResult::Failed(problem) => Some(FirstTryFailure {
                title: fields[i].question.title.clone(),
                problem: problem.clone(),
            }),
            _ => None,
        })
        .collect();
    // Ashby and Greenhouse describe questions via API without the selections
    // already in the tab. On handback, verify those against the live controls.
    if answers.handed_back {
        for (field, result) in fields.iter().zip(&mut results) {
            if matches!(result, FieldResult::Left(Unanswered::NeedsUser))
                && snapshot.control(field).is_some_and(|c| c.held && !refuses(c, true))
            {
                *result = FieldResult::Left(Unanswered::Held);
            }
        }
    }
    // When the platform reports an unfamiliar widget, the DOM may still identify
    // a standard input. Try the user's saved answers against that input first.
    let mut changed = false;
    for (i, field) in fields.iter().enumerate() {
        if !matches!(field.question.kind, Kind::Unsupported(_)) || !can_try(field, &results[i]) {
            continue;
        }
        let Some(control) = snapshot.control(field) else {
            continue;
        };
        if control.held || control.widget == "file" {
            continue;
        }
        let mut target = field.clone();
        target.question.kind = generic::infer_kind(control, target.question.role);
        if let Ok(answer) = answers.answer(&target.question) {
            let result = generic::enter_control(page, control, &target, &answer).await;
            results[i] = entry_result(result, field, Source::StandardAnswer)?;
            planned[i] = Ok(answer);
            changed = true;
        }
    }
    if changed {
        snapshot = inspect(page, fields, &mut results, answers.handed_back).await?;
    }
    // Normal fills and corrections use the same disclosures, including on employer forms.
    let mut facts = facts_for_a_model(answers);
    facts.extend(answers.disclosures.iter().cloned());
    let saved = Saved::new(answers, &facts, &form.job, &form.description);
    // Where two rules disagree, the model may say which one the wording fits.
    let rivals: Vec<Vec<&str>> = fields
        .iter()
        .zip(&planned)
        .map(|(field, plan)| match plan {
            Err(Unanswered::RulesDisagree) => answers.rule_answers(own_words(&field.question.title)),
            _ => Vec::new(),
        })
        .collect();
    // First ask about every unresolved field. One fresh look at the page and one recovery
    // attempt are enough. Never repeat successful entries or advance the page in this loop.
    for recovery in [false, true] {
        let pending: Vec<_> = fields
            .iter()
            .enumerate()
            // A form opened again asks only for what still holds it up. The model may have been out
            // of reach the first time.
            .filter(|(_, field)| {
                page.draft
                    .as_ref()
                    .is_none_or(|draft| !draft.restoring || field.required && !draft.answered(field))
            })
            .filter_map(|(i, field)| {
                let question = model_question(
                    field,
                    &results[i],
                    &planned[i],
                    &rivals[i],
                    &offered[i],
                    snapshot.control(field),
                    recovery.then_some(previous[i].as_str()),
                )?;
                Some((i, question))
            })
            .collect();
        if pending.is_empty()
            || (facts.is_empty()
                && answers.background.is_empty()
                && answers.rules.is_empty()
                && answers.standing == Default::default()
                // A statement rests on nothing the user saved.
                && pending
                    .iter()
                    .all(|(i, _)| planned[*i].is_err() && fields[*i].question.decision().is_none()))
        {
            break;
        }
        let questions: Vec<_> = pending.iter().map(|(_, q)| q).collect();
        let request = model::form_request(
            &saved,
            &answers.voice,
            &form.job,
            &shown_so_far(fields, &results, &snapshot),
            &questions,
            &pending.iter().map(|(i, _)| fields[*i].required).collect::<Vec<_>>(),
        );
        let replies = match ask(model::form_instructions(answers.standing), request, pending.len()).await {
            Ok(replies) if replies.len() != pending.len() => {
                model_problem = Some("The model returned the wrong number of answers.".into());
                continue;
            }
            Ok(replies) => {
                model_problem = None;
                replies
            }
            Err(problem) => {
                model_problem = Some(problem);
                if recovery {
                    break;
                }
                snapshot = inspect(page, fields, &mut results, answers.handed_back).await?;
                continue;
            }
        };
        // A model call can outlast a redirect or redraw. Never put an answer for
        // one page into a different page, or replace a value the user just entered.
        let current = inspect(page, fields, &mut results, answers.handed_back).await?;
        if !snapshot.url.is_empty() && (snapshot.url != current.url || snapshot.document_id != current.document_id) {
            return Err(FillError::Changed(
                "The page changed while Maverick was answering. Check the new page.".into(),
            ));
        }
        for ((i, question), reply) in pending.into_iter().zip(replies) {
            let field = &fields[i];
            if !can_try(field, &results[i]) {
                continue;
            }
            if let Some(before) = snapshot.control(field)
                && current.control(field).is_none_or(|now| {
                    before.id != now.id
                        || before.form_id != now.form_id
                        || before.label != now.label
                        || before.widget != now.widget
                        || before.value != now.value
                        || before.options != now.options
                        || before.constraints != now.constraints
                })
            {
                return Err(FillError::Changed(format!(
                    "The field {:?} changed while Maverick was answering. Check it in the tab.",
                    field.question.title
                )));
            }
            // The user makes every statement, also one the model would not word.
            let signed = || answers.signed(&question).filter(|_| reply.asks == Asks::Statement);
            let Some(stated) = reply.answer.clone().or_else(signed) else {
                previous[i] = format!("no answer. {}", reply.basis);
                // Asking again cannot settle what nothing saved settles.
                if (recovery || reply.missing.is_some()) && !matches!(results[i], FieldResult::Failed(_)) {
                    let reason = [&reply.basis, reply.missing.as_ref().unwrap_or(&reply.basis)]
                        .into_iter()
                        .find(|reason| !reason.trim().is_empty())
                        .map_or_else(|| "the model gave no answer".into(), |reason| limited(reason));
                    results[i] = FieldResult::Left(Unanswered::Unresolved(reason));
                }
                continue;
            };
            previous[i] = stated.clone();
            let written = is_written(&field.question, reply.written);
            let picked = !rivals[i].is_empty();
            let checked = match rivals[i].iter().any(|rival| contains_ignoring_case(&stated, rival)) {
                false if picked => Err(Refused::NotCovered("two of your saved answers disagree on this".into())),
                fits => saved.check(&question, &reply, written, fits || has_a_saved_value(&planned[i])),
            };
            let opposed = answers
                .saved_on_work_status(&field.question)
                .is_some_and(|ours| yes_or_no(&stated).is_some_and(|theirs| theirs != ours));
            let checked = match opposed {
                true => Err(Refused::NotCovered(
                    "the model's answer goes against your saved answer on sponsorship or work authorization".into(),
                )),
                false => checked,
            };
            match checked {
                Ok(()) => {}
                Err(Refused::NeedsUser) => {
                    results[i] = FieldResult::Left(Unanswered::NeedsUser);
                    continue;
                }
                Err(Refused::NotCovered(open)) => {
                    results[i] = FieldResult::Left(Unanswered::Unresolved(limited(&open)));
                    continue;
                }
                Err(Refused::NoSupport(why)) => {
                    previous[i].push_str(&format!(" rejected: {why}"));
                    if recovery {
                        let why = "the model gave an answer that nothing you saved supports".into();
                        results[i] = FieldResult::Left(Unanswered::Unresolved(why));
                    }
                    continue;
                }
            }
            // An offered row is the saved answer in the list's own words, and the search types it.
            let from_rows = !offered[i].is_empty();
            let kept = planned[i].as_ref().ok().filter(|_| !from_rows);
            let proposed = match model_value(&question.kind, &stated, written, kept) {
                Ok(Answer::Choice(row)) if from_rows => Answer::Text(row),
                Ok(value) => value,
                Err(why) => {
                    previous[i].push_str(&format!(" rejected: {why}"));
                    if !matches!(results[i], FieldResult::Failed(_)) {
                        results[i] = FieldResult::Failed(why);
                    }
                    continue;
                }
            };
            if let Some(draft) = &page.draft {
                draft
                    .remember(field, &stated, written)
                    .map_err(|error| FillError::UnexpectedForm(format!("Could not save the answer: {error}")))?;
            }
            let by = if written {
                Source::Draft { basis: reply.basis }
            } else {
                Source::Model { basis: reply.basis }
            };
            // A failed platform interaction can use the same generic controls as an
            // unfamiliar site. The browser, never the model, identifies the target.
            let alternate = matches!(field.question.kind, Kind::Unsupported(_))
                || matches!(results[i], FieldResult::Failed(_)) && recovery;
            results[i] = if alternate && let Some(control) = current.control(field) {
                let target = Field {
                    question,
                    ..field.clone()
                };
                let result = generic::enter_control(page, control, &target, &proposed).await;
                entry_result(result, field, by)?
            } else {
                entered(system, page, field, &proposed, by, &mut offered[i]).await?
            };
        }
        snapshot = inspect(page, fields, &mut results, answers.handed_back).await?;
    }
    let outcomes = form
        .fields
        .into_iter()
        .zip(results)
        .map(|(field, result)| Outcome {
            path: field.path,
            title: field.question.title.clone(),
            required: field.required,
            question: Some(field.question),
            result,
        })
        .collect();
    Ok(Report {
        outcomes,
        model_problem,
        first_try_failures,
        note: None,
        end: End::Page,
    })
}

fn model_question(
    field: &Field,
    result: &FieldResult,
    plan: &Result<Answer, Unanswered>,
    rivals: &[&str],
    offered: &[String],
    control: Option<&generic::ScannedField>,
    retry: Option<&str>,
) -> Option<Question> {
    if !can_try(field, result)
        || matches!(plan, Err(Unanswered::NeedsUser))
        || plan.is_err() && is_optional_cover_letter(field)
        || matches!(
            result,
            FieldResult::Left(Unanswered::NeedsUser | Unanswered::Unresolved(_))
        )
    {
        return None;
    }
    let mut question = field.question.clone();
    if matches!(question.kind, Kind::Unsupported(_)) {
        let control = control?;
        question.kind = generic::infer_kind(control, question.role);
        if matches!(question.kind, Kind::File | Kind::Unsupported(_)) {
            return None;
        }
    }
    if let Some(control) = control {
        if control.widget == "file" {
            return None;
        }
        if retry.is_some()
            && !control.options.is_empty()
            && matches!(question.kind, Kind::Choice { .. } | Kind::Choices { .. })
        {
            let updated = generic::infer_kind(control, question.role);
            if std::mem::discriminant(&updated) == std::mem::discriminant(&question.kind) {
                question.kind = updated;
            }
        }
        question
            .title
            .push_str(&format!(" [input: {} {}]", control.widget, control.constraints));
        if !control.validation.is_empty() {
            question
                .title
                .push_str(&format!(" [validation: {}]", control.validation));
        }
    }
    if !offered.is_empty() {
        question.kind = Kind::Choice {
            options: offered.to_vec(),
        };
    }
    if let Some(role) = question.role {
        let label = match role {
            Role::Work(index, part) => format!("Job {} {part:?}", index + 1),
            Role::School(index, part) => format!("School {} {part:?}", index + 1),
            role => format!("{role:?}"),
        };
        question.title.push_str(&format!(" [field: {label}]"));
    }
    if matches!(plan, Err(Unanswered::RulesDisagree)) {
        // A text field can take the one its words ask for. A choice between yes and no is the user's.
        if !matches!(question.kind, Kind::Text | Kind::LongText) {
            return None;
        }
        question.title.push_str(&format!(
            " [the applicant saved these answers, and the wording decides which fits: {}]",
            limited(&rivals.join(" | "))
        ));
    }
    if let Err(Unanswered::NoSuchOption(value)) = plan {
        question.title.push_str(&format!(
            " [match this saved value to an equivalent option only: {}]",
            limited(value)
        ));
    }
    if let Ok(answer) = plan {
        let allowed = match offered.is_empty() {
            true => "reformat only",
            false => "match it to an equivalent option only",
        };
        question
            .title
            .push_str(&format!(" [saved answer: {answer:?}, {allowed}]"));
    }
    if let FieldResult::Failed(problem) = result {
        question
            .title
            .push_str(&format!(" [entry failed: {}]", limited(problem)));
    }
    if let Some(previous) = retry {
        question.title.push_str(&format!(" [retry: {}]", limited(previous)));
    }
    Some(question)
}

/// True when the plan holds a value the user saved, which the model may only put into the form's
/// own words.
fn has_a_saved_value(plan: &Result<Answer, Unanswered>) -> bool {
    matches!(
        plan,
        Ok(_) | Err(Unanswered::NoSuchOption(_) | Unanswered::NotYesOrNo(_) | Unanswered::NotADate(_))
    )
}

fn contains_ignoring_case(text: &str, part: &str) -> bool {
    text.to_lowercase().contains(&part.trim().to_lowercase())
}

/// What the form shows now, for a model to keep its answers in line with. A value that is personal
/// and settles nothing else is only said to be there. A consent is left out.
fn shown_so_far(fields: &[Field], results: &[FieldResult], snapshot: &generic::Snapshot) -> Vec<(String, String)> {
    const PRIVATE: [&str; 14] = [
        "name", "email", "phone", "address", "street", "postal", "zip", "birth", "gender", "race", "ethnic", "latino",
        "veteran", "disab",
    ];
    fields
        .iter()
        .zip(results)
        .filter(|(field, _)| field.question.decision().is_none())
        .filter_map(|(field, result)| {
            let value = match result {
                FieldResult::Filled { shown, .. } => shown.clone(),
                FieldResult::Left(Unanswered::Held) => snapshot.control(field)?.value.clone(),
                _ => return None,
            };
            let title = own_words(&field.question.title);
            let words = title.to_lowercase();
            let private = matches!(field.question.kind, Kind::File | Kind::Email | Kind::Phone)
                || PRIVATE.iter().any(|word| words.contains(word))
                || sensitive(&field.path, title);
            let value = match private || value.trim().is_empty() {
                true => "filled".to_owned(),
                false => limited(&value).replace('\n', " "),
            };
            Some((limited(title).replace('\n', " "), value))
        })
        .collect()
}

fn limited(text: &str) -> String {
    text.chars().take(240).collect()
}

/// Whether the site rejects what a field holds.
///
/// After a refused submit, Greenhouse keeps "This field is required." under a field until the next
/// submit, also once the field has an answer. On a form the user hands back, that is no refusal.
fn refuses(control: &generic::ScannedField, handed_back: bool) -> bool {
    let missing = control.validation.to_lowercase().contains("is required");
    !control.validation.is_empty() && !(handed_back && control.held && missing)
}

/// Some controls accept keystrokes but reject the value. Check the browser's validation
/// result before considering such a field finished, even when the displayed value matched.
async fn inspect(
    page: &Page,
    fields: &[Field],
    results: &mut [FieldResult],
    handed_back: bool,
) -> Result<generic::Snapshot, FillError> {
    if fields.is_empty() {
        return Ok(generic::Snapshot::default());
    }
    let snapshot = match generic::scan_page(page).await {
        Ok(snapshot) => snapshot,
        Err(FillError::Interrupted { during, error }) if error.ends_the_work() => {
            return Err(FillError::Interrupted { during, error });
        }
        // A platform can still read its own controls when a generic scan is unavailable.
        Err(_) => return Ok(generic::Snapshot::default()),
    };
    for (field, result) in fields.iter().zip(results) {
        if let Some(control) = snapshot.control(field) {
            let refused = refuses(control, handed_back);
            if matches!(result, FieldResult::Filled { .. }) && refused {
                *result = FieldResult::Failed(control.validation.clone());
            } else if matches!(
                result,
                FieldResult::Left(Unanswered::NoRule | Unanswered::Unsupported(_))
            ) && control.held
                && !refused
            {
                // A resume upload or another answer may have populated it during this pass.
                *result = FieldResult::Left(Unanswered::Held);
            }
        }
    }
    Ok(snapshot)
}

/// True for a cover letter the form can go without. Maverick does not write cover letters, so it
/// leaves the field empty. A draft that failed the writing checks would hold the whole form.
fn is_optional_cover_letter(field: &Field) -> bool {
    let title = own_words(&field.question.title).to_lowercase();
    let instead = ["in lieu of", "instead of"].iter().any(|words| title.contains(words));
    !field.required
        && matches!(field.question.kind, Kind::Text | Kind::LongText | Kind::Unsupported(_))
        && title.contains("cover letter")
        && !instead
}

fn can_try(field: &Field, result: &FieldResult) -> bool {
    if matches!(
        result,
        FieldResult::Filled { .. }
            | FieldResult::Left(Unanswered::Held | Unanswered::NotNeeded | Unanswered::LeftBlank)
    ) {
        return false;
    }
    let q = &field.question;
    let title = q.title.to_lowercase();
    if matches!(q.kind, Kind::File)
        || matches!(&q.kind, Kind::Unsupported(name) if name.to_lowercase().contains("signature"))
        || ["password", "verification code", "one-time code"]
            .iter()
            .any(|word| title.contains(word))
    {
        return false;
    }
    // Never invent a missing job, school record or identity field. A known value
    // which failed to go in can still be reformatted or entered another way.
    matches!(
        result,
        FieldResult::Failed(_) | FieldResult::Left(Unanswered::NoSuchOption(_) | Unanswered::Unsupported(_))
    ) || q.role.is_none_or(Role::takes_a_model_answer)
}

fn is_written(question: &Question, written: bool) -> bool {
    let title = question.title.to_lowercase();
    matches!(question.kind, Kind::LongText)
        || matches!(question.kind, Kind::Text | Kind::Unsupported(_))
            && (written
                || [
                    "describe ",
                    "tell us about",
                    "explain ",
                    "why do you",
                    "why are you",
                    "why us",
                ]
                .iter()
                .any(|phrase| title.contains(phrase)))
}

pub(crate) fn model_value(kind: &Kind, stated: &str, written: bool, saved: Option<&Answer>) -> Result<Answer, String> {
    let stated = if written {
        model::check_essay(stated)?
    } else {
        stated.trim().to_owned()
    };
    if stated.is_empty() {
        return Err("empty answer".into());
    }
    let answer = if let Kind::Choices { options } = kind {
        let mut selected = Vec::new();
        for label in stated.lines().map(str::trim).filter(|s| !s.is_empty()) {
            let Some(option) = options.iter().find(|s| s.as_str() == label) else {
                return Err("a selection was not among the available options".into());
            };
            if !selected.contains(option) {
                selected.push(option.clone());
            }
        }
        Answer::Choices(selected)
    } else {
        kind.answer_from(&stated).map_err(|why| why.to_string())?
    };
    if let Some(saved) = saved
        && saved != &answer
    {
        // Formatting a phone number is fine. Changing a saved answer to get past
        // validation is not.
        let digits = |s: &str| s.chars().filter(char::is_ascii_digit).collect::<String>();
        if !matches!((kind, saved, &answer), (Kind::Phone, Answer::Text(a), Answer::Text(b))
            if !digits(a).is_empty() && digits(a) == digits(b) && b.chars().all(|c| c.is_ascii_digit() || "+- ().".contains(c)))
        {
            return Err("the proposed correction changes a saved answer".into());
        }
    }
    Ok(answer)
}

/// The user's facts, with the address a form can ask for in words of its own, such as "ZIP code".
pub fn facts_for_a_model(answers: &Answers) -> Vec<String> {
    let address = answers.address.as_ref().map(|at| {
        format!(
            "Mailing address: {}, {}, {} {}, {}.",
            at.street, at.city, at.region, at.postal_code, at.country
        )
    });
    let mut facts: Vec<_> = answers.facts.iter().cloned().chain(address).collect();
    if let Some(location) = answers.location.as_deref().filter(|s| !s.trim().is_empty()) {
        facts.push(format!("Current location: {location}."));
    }
    for (i, job) in answers.work.iter().enumerate() {
        facts.push(format!("Job {}: {}", i + 1, serde_json::json!(job)));
    }
    for (i, school) in answers.education.iter().enumerate() {
        facts.push(format!("School {}: {}", i + 1, serde_json::json!(school)));
    }
    facts
}

/// The fact that says where the user applied before, from the applications on record. A model
/// answers "have you applied here before" from it.
pub fn applied_before(applications: &[Application]) -> Option<String> {
    let mut sent: Vec<&str> = applications.iter().filter_map(|sent| sent.role.as_deref()).collect();
    sent.sort_unstable();
    sent.dedup();
    (!sent.is_empty()).then(|| {
        format!(
            "Applications already sent, each as company and role: {}. Has applied to no other company.",
            sent.join("; ")
        )
    })
}

/// The places of the questions the standard answers left for a model: the essays, or the rest.
/// The gaps rehearsal skips writing essays.
fn open_for_a_model(fields: &[Field], planned: &[Result<Answer, Unanswered>], essays: bool) -> Vec<usize> {
    (0..fields.len())
        .filter(|&index| {
            let kind = &fields[index].question.kind;
            let supported = !matches!(kind, Kind::File | Kind::Unsupported(_));
            // An answer the form holds came from the user, so no model replaces it.
            let for_a_model = fields[index].question.role.is_none_or(Role::takes_a_model_answer);
            let open = planned[index].is_err()
                && !matches!(planned[index], Err(Unanswered::NeedsUser | Unanswered::RulesDisagree))
                && !fields[index].held
                && for_a_model;
            open && supported && is_written(&fields[index].question, false) == essays
        })
        .collect()
}

/// What a fill of `form` would do, worked out without a page. Nothing is entered anywhere.
///
/// The rehearsal checks factual answers only. A required essay stays unverified until
/// an actual fill generates and checks it.
pub async fn rehearse(answers: &Answers, form: Form) -> Report {
    let Form {
        job,
        description,
        fields,
    } = form;
    let planned: Vec<Result<Answer, Unanswered>> = fields.iter().map(|field| answers.answer(&field.question)).collect();
    let factual = open_for_a_model(&fields, &planned, false);
    let would = |shown: String, by| FieldResult::Filled { shown, by };
    let mut results: Vec<Option<FieldResult>> = vec![None; fields.len()];
    for index in open_for_a_model(&fields, &planned, true) {
        results[index] = Some(FieldResult::Left(Unanswered::NotRehearsed));
    }
    let mut model_problem = None;
    let facts = facts_for_a_model(answers);
    if !facts.is_empty() && !factual.is_empty() {
        let saved = Saved::new(answers, &facts, &job, &description);
        let questions: Vec<&Question> = factual.iter().map(|&index| &fields[index].question).collect();
        let request = model::form_request(
            &saved,
            &answers.voice,
            &job,
            &[],
            &questions,
            &factual.iter().map(|&index| fields[index].required).collect::<Vec<_>>(),
        );
        let instructions = format!(
            "{} Leave written questions unanswered during rehearsal.",
            model::form_instructions(answers.standing)
        );
        match model::ask(instructions, request, questions.len()).await {
            Err(problem) => model_problem = Some(problem),
            Ok(said) => {
                for (&index, said) in factual.iter().zip(said) {
                    let Some(stated) = &said.answer else { continue };
                    let question = &fields[index].question;
                    let known = has_a_saved_value(&planned[index]);
                    results[index] = Some(match saved.check(question, &said, false, known) {
                        Err(Refused::NeedsUser) => FieldResult::Left(Unanswered::NeedsUser),
                        Err(Refused::NotCovered(why) | Refused::NoSupport(why)) => {
                            FieldResult::Left(Unanswered::Unresolved(why))
                        }
                        Ok(()) => match model_value(&question.kind, stated, said.written, None) {
                            Ok(_) => would(stated.clone(), Source::Model { basis: said.basis }),
                            Err(why) => FieldResult::Failed(why),
                        },
                    });
                }
            }
        }
    }
    let outcomes = fields
        .into_iter()
        .zip(results)
        .zip(planned)
        .map(|((field, result), planned)| Outcome {
            path: field.path,
            title: field.question.title.clone(),
            required: field.required,
            question: Some(field.question),
            result: match (result, planned) {
                (Some(result), _) => result,
                (None, Ok(_)) => would(String::new(), Source::StandardAnswer),
                (None, Err(why)) => FieldResult::Left(why),
            },
        })
        .collect();
    Report {
        outcomes,
        model_problem,
        first_try_failures: Vec::new(),
        note: None,
        end: End::Page,
    }
}

/// Enters one answer. An error means the link to the tab is gone, so no later field can work either.
async fn entered(
    system: &impl Enter,
    page: &Page,
    field: &Field,
    answer: &Answer,
    by: Source,
    offered: &mut Vec<String>,
) -> Result<FieldResult, FillError> {
    let result = system.enter(page, field, answer).await;
    if let Err(Problem::OtherRows(rows)) = &result {
        offered.clone_from(rows);
    }
    entry_result(result, field, by)
}

fn entry_result(result: Result<String, Problem>, field: &Field, by: Source) -> Result<FieldResult, FillError> {
    match result {
        Ok(shown) => Ok(FieldResult::Filled { shown, by }),
        Err(Problem::Page(error)) if error.ends_the_work() => {
            Err(during(format!("filling {:?}", field.question.title))(error))
        }
        Err(Problem::NotNeeded) => Ok(FieldResult::Left(Unanswered::NotNeeded)),
        Err(Problem::NoSuchRow(answer)) if !field.required => Ok(FieldResult::Left(Unanswered::NoSuchOption(answer))),
        Err(problem) => Ok(FieldResult::Failed(problem.to_string())),
    }
}

/// How `Problem::OtherRows` starts, before the rows.
pub const OTHER_ROWS: &str = "the list spells no option like the answer. It offers: ";

/// Why a known answer could not be entered.
pub enum Problem {
    Page(PageError),
    /// The field does not show what was entered.
    Shows(String),
    Mismatch(&'static str),
    /// A searchable list has no matching row for this answer.
    NoSuchRow(String),
    /// A searchable list has rows, and none is spelled like the answer. The model can pick one.
    OtherRows(Vec<String>),
    /// The page took the field away because of another answer.
    NotNeeded,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Page(error) => write!(f, "{error}"),
            Self::Shows(shown) if shown.is_empty() => f.write_str("the field stayed empty"),
            Self::Shows(shown) => write!(f, "the field shows {shown:?} instead"),
            Self::Mismatch(problem) => f.write_str(problem),
            Self::NoSuchRow(answer) => write!(f, "the list has no row for {answer:?}"),
            Self::OtherRows(rows) => write!(f, "{OTHER_ROWS}{}", rows.join(" | ")),
            Self::NotNeeded => Unanswered::NotNeeded.fmt(f),
        }
    }
}

impl From<PageError> for Problem {
    fn from(error: PageError) -> Self {
        Self::Page(error)
    }
}

/// Waits for an input to show `expected`, and says what it shows instead when it does not.
pub async fn expect_value(page: &Page, input: &Locator, expected: &str) -> Result<String, Problem> {
    let value = format!("({})?.value ?? ''", input.as_script());
    if settles(page, &format!("({value}) === {}", quoted(expected))).await? {
        return Ok(expected.to_owned());
    }
    let shown = page.evaluate(&value).await?;
    Err(Problem::Shows(shown.as_str().unwrap_or_default().to_owned()))
}

/// Waits a short time for a JavaScript condition to hold. The page redraws after input, not during it.
pub async fn settles(page: &Page, condition: &str) -> Result<bool, PageError> {
    let deadline = Instant::now() + SETTLE_WAIT;
    loop {
        if page.evaluate(condition).await? == true {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        tokio::time::sleep(SETTLE_GAP).await;
    }
}

/// The text of an element, trimmed. Empty when the element is missing.
pub async fn text_of(page: &Page, element: &Locator) -> Result<String, PageError> {
    let text = page
        .evaluate(&format!("({})?.textContent.trim() ?? ''", element.as_script()))
        .await?;
    Ok(text.as_str().unwrap_or_default().to_owned())
}

/// HTML as plain text: tags go, block ends become line breaks, and common entities are read.
pub fn plain_text(html: &str) -> String {
    let mut text = String::new();
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        text.push_str(&rest[..open]);
        let Some(close) = rest[open..].find('>') else {
            rest = "";
            break;
        };
        let tag = rest[open + 1..open + close].to_lowercase();
        if ["/p", "/li", "/h1", "/h2", "/h3", "/h4", "/div", "br", "br/", "br /"].contains(&tag.as_str()) {
            text.push('\n');
        }
        rest = &rest[open + close + 1..];
    }
    text.push_str(rest);
    let text = [
        ("&nbsp;", " "),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&amp;", "&"),
    ]
    .iter()
    .fold(text, |text, (entity, plain)| text.replace(entity, plain));
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    lines.join("\n")
}

/// A string as a JavaScript literal.
pub fn quoted(text: &str) -> String {
    serde_json::to_string(text).expect("a string is plain JSON")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_preserves_saved_values_and_rejects_invented_options() {
        let phone = Answer::Text("+1 234 567".into());
        assert!(model_value(&Kind::Phone, "1234567", false, Some(&phone)).is_ok());
        assert!(model_value(&Kind::Phone, "1234568", false, Some(&phone)).is_err());
        assert!(model_value(&Kind::YesNo, "yes", false, Some(&Answer::YesNo(false))).is_err());
        let choices = Kind::Choices {
            options: vec!["Rust".into(), "C++".into()],
        };
        assert!(model_value(&choices, "Rust\nGo", false, None).is_err());
        assert_eq!(
            model_value(&choices, "C++\nRust\nRust", false, None).unwrap(),
            Answer::Choices(vec!["C++".into(), "Rust".into()])
        );
    }

    #[test]
    fn a_repeated_question_needs_a_unique_target_for_recovery() {
        let mut snapshot = generic::Snapshot::default();
        for name in ["school_1", "school_2"] {
            snapshot.fields.push(generic::ScannedField {
                label: "School".into(),
                name: name.into(),
                ..Default::default()
            });
        }
        let mut field = Field {
            path: String::new(),
            required: true,
            held: false,
            question: Question {
                title: "School".into(),
                kind: Kind::Text,
                role: None,
            },
        };
        assert!(snapshot.control(&field).is_none());
        field.path = "school_2".into();
        assert_eq!(snapshot.control(&field).unwrap().name, "school_2");
    }

    #[test]
    fn the_applications_on_record_say_where_the_user_applied_before() {
        assert_eq!(applied_before(&[]), None);
        let sent = |role: Option<&str>| Application {
            role: role.map(str::to_owned),
            ..Application::submitted_today("", "https://jobs.example/1")
        };
        assert_eq!(
            applied_before(&[
                sent(Some("Example Co, Backend Engineer")),
                sent(None),
                sent(Some("Acme, SRE"))
            ]),
            Some(
                "Applications already sent, each as company and role: Acme, SRE; Example Co, Backend Engineer. \
                 Has applied to no other company."
                    .into()
            )
        );
    }

    fn outcome(required: bool, result: FieldResult) -> Outcome {
        Outcome {
            path: String::new(),
            title: "Field".into(),
            question: None,
            required,
            result,
        }
    }

    fn filled(by: Source) -> FieldResult {
        FieldResult::Filled {
            shown: "shown".into(),
            by,
        }
    }

    fn report(outcomes: Vec<Outcome>, end: End) -> Report {
        Report {
            outcomes,
            model_problem: None,
            first_try_failures: Vec::new(),
            note: None,
            end,
        }
    }

    #[test]
    fn maverick_submits_only_a_form_with_nothing_left_for_the_user() {
        let own = || outcome(true, filled(Source::StandardAnswer));
        let from_facts = || outcome(true, filled(Source::Model { basis: "a fact".into() }));
        let draft = |required| {
            outcome(
                required,
                filled(Source::Draft {
                    basis: "the resume".into(),
                }),
            )
        };
        let left = |required| outcome(required, FieldResult::Left(Unanswered::NoRule));
        let held = |outcomes| report(outcomes, End::Page).held_for_the_user();

        assert_eq!(held(vec![own(), from_facts(), left(false)]), None);
        assert_eq!(
            held(vec![own(), outcome(true, FieldResult::Left(Unanswered::Held))]),
            None
        );
        assert_eq!(
            held(vec![own(), left(true)]).as_deref(),
            Some("1 required field needs your answer.")
        );
        assert_eq!(held(vec![own(), draft(false), draft(true)]), None);
        assert!(held(vec![draft(true), left(true)]).is_some());
        assert!(
            held(vec![
                draft(true),
                outcome(true, FieldResult::Failed("invalid essay".into()))
            ])
            .is_some()
        );
        assert_eq!(
            held(vec![
                own(),
                outcome(false, FieldResult::Failed("the field stayed empty".into()))
            ])
            .as_deref(),
            Some("1 answer could not be entered.")
        );
        let mut unasked = report(vec![own(), draft(true)], End::Page);
        unasked.model_problem = Some("no model is set up".into());
        assert!(unasked.held_for_the_user().is_some());
    }

    #[tokio::test]
    async fn a_rehearsal_cannot_count_an_unwritten_required_essay_as_filled() {
        let form = Form {
            job: "Engineer".into(),
            description: String::new(),
            fields: vec![Field {
                path: "experience".into(),
                required: true,
                held: false,
                question: Question {
                    title: "Describe your Python experience".into(),
                    kind: Kind::Text,
                    role: None,
                },
            }],
        };
        let answers = Answers {
            background: vec!["Built Python tools.".into()],
            ..Answers::default()
        };
        let report = rehearse(&answers, form).await;
        assert!(matches!(
            report.outcomes[0].result,
            FieldResult::Left(Unanswered::NotRehearsed)
        ));
        assert!(report.held_for_the_user().is_some());
    }

    #[test]
    fn a_form_of_several_pages_can_finish_at_review_or_with_a_confirmed_submission() {
        let own = || outcome(true, filled(Source::StandardAnswer));
        let left = || outcome(true, FieldResult::Left(Unanswered::NoRule));
        // The system let every page through, so it holds an answer Maverick did not see.
        assert_eq!(report(vec![own(), left()], End::Review).held_for_the_user(), None);
        assert_eq!(
            report(vec![own()], End::Stopped("Workday did not take My Experience.".into()))
                .held_for_the_user()
                .as_deref(),
            Some("Workday did not take My Experience.")
        );
        let draft = outcome(
            false,
            filled(Source::Draft {
                basis: "the resume".into(),
            }),
        );
        assert_eq!(
            report(vec![own(), draft.clone()], End::Review).held_for_the_user(),
            None
        );
        assert_eq!(report(vec![own(), left(), draft], End::Sent).held_for_the_user(), None);
    }
}
