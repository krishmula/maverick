//! Oracle's candidate site, on Oracle's own host or a company's.
//!
//! The general filler reads and answers these pages. This module holds what is Oracle's own: when
//! a step has finished drawing, the code Oracle emails before the form, and the address and phone
//! lists, where one choice fills or empties the others.

use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use tokio::sync::{Mutex, MutexGuard};
use tokio::time::Instant;

use crate::answers::Answers;
use crate::apply::{FillError, during, quoted, settles};
use crate::generic::Snapshot;
use crate::mail;
use crate::page::{Key, Locator, Page};

/// How long a step may take to draw after Next.
pub(crate) const STEP_WAIT: Duration = Duration::from_secs(45);
const ROW_WAIT: Duration = Duration::from_secs(8);
const LOOK_GAP: Duration = Duration::from_millis(300);
/// Employers send this mail from their own addresses under their own subjects. All keep these words.
const CODE_MAIL: &str = r#""confirm your identity using""#;
const CODE_BOX: &str = r#"input[id^="pin-code-"]"#;

/// Oracle's mail names no posting. One application at a time asks for a code, so the code that
/// arrives belongs to it.
static ONE_CODE: Mutex<()> = Mutex::const_new(());

/// The wait for an emailed code belongs to one application, from its email step on.
pub(crate) struct CodeTurn {
    since: Timestamp,
    _turn: MutexGuard<'static, ()>,
}

impl CodeTurn {
    pub(crate) async fn start() -> Self {
        let turn = ONE_CODE.lock().await;
        Self {
            since: Timestamp::now() - SignedDuration::from_secs(2),
            _turn: turn,
        }
    }
}

/// True on a step of an application on Oracle's candidate site.
pub(crate) fn is_apply_step(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or_default();
    // The browser tests serve their pages from this computer.
    (path.starts_with("https://") || path.starts_with("http://127.0.0.1:"))
        && path.contains("/hcmUI/CandidateExperience/")
        && path.contains("/apply/")
}

/// True on the step that takes the email address, and on the code screen Oracle shows over it.
pub(crate) fn is_email_step(url: &str) -> bool {
    is_apply_step(url)
        && url
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .ends_with("/apply/email")
}

pub(crate) fn asks_for_code(snapshot: &Snapshot) -> bool {
    is_email_step(&snapshot.url)
        && snapshot
            .fields
            .iter()
            .filter(|field| field.html_id.starts_with("pin-code-"))
            .count()
            == 6
}

/// A step draws its Next or Submit button after most of its fields, and names a list it still
/// loads "Loading screen".
pub(crate) fn still_drawing(snapshot: &Snapshot) -> bool {
    is_apply_step(&snapshot.url)
        && !is_email_step(&snapshot.url)
        && (snapshot
            .fields
            .iter()
            .any(|field| field.label.ends_with("Loading screen"))
            || !snapshot.buttons.iter().any(|button| {
                let text = button.text.to_lowercase();
                text == "next" || text == "submit"
            }))
}

/// Types the code Oracle emailed and presses Verify. The error says what the user has to do.
pub(crate) async fn enter_code(
    page: &Page,
    answers: &Answers,
    turn: &CodeTurn,
    resend: bool,
) -> Result<Result<(), String>, FillError> {
    if resend {
        // The code on its way when this fill began may have run out.
        page.click(&button("Send new code"))
            .await
            .map_err(during("asking for a new code"))?;
    }
    let by_hand = "Enter it in the tab, then click Let Maverick finish.";
    let code = match mail::only_code(&answers.email, CODE_MAIL, turn.since).await {
        Ok(Some(code)) => code,
        Ok(None) => {
            return Ok(Err(format!(
                "The site emailed a code to {}, and Maverick found no single new code there. {by_hand}",
                answers.email
            )));
        }
        Err(problem) => {
            return Ok(Err(format!(
                "The site emailed a code to {}, and Maverick could not read it: {problem}. {by_hand}",
                answers.email
            )));
        }
    };
    for (at, digit) in code.chars().enumerate() {
        page.fill(&Locator::css(&format!("#pin-code-{}", at + 1)), &digit.to_string())
            .await
            .map_err(during("typing the emailed code"))?;
    }
    page.click(&button("Verify")).await.map_err(during("pressing Verify"))?;
    // The boxes go and come back while the site checks the code, whatever it finds.
    let refused = format!(
        "[...document.querySelectorAll({})].some((box) => box.getAttribute('aria-invalid') === 'true')",
        quoted(CODE_BOX)
    );
    let deadline = Instant::now() + STEP_WAIT;
    while Instant::now() < deadline {
        tokio::time::sleep(LOOK_GAP).await;
        let look = format!("[location.href, {refused}]");
        match page.evaluate(&look).await {
            Ok(seen) if !seen[0].as_str().is_none_or(is_email_step) => return Ok(Ok(())),
            Ok(seen) if seen[1] == true => break,
            Err(error) if error.ends_the_work() => return Err(during("checking the emailed code")(error)),
            _ => {}
        }
    }
    Ok(Err(format!("The site did not take the code it emailed. {by_hand}")))
}

fn button(text: &str) -> Locator {
    Locator::script(
        text,
        format!(
            "([...document.querySelectorAll('button')].find((b) => b.getClientRects().length && \
             b.textContent.trim().toLowerCase() === {}) ?? null)",
            quoted(&text.to_lowercase())
        ),
    )
}

/// Enters the phone number and the address, in the order Oracle needs: the country empties the
/// rest of the address, and the postal code fills the city, the county and the state.
/// The error names the part the site did not take.
pub(crate) async fn enter_phone_and_address(page: &Page, answers: &Answers) -> Result<Result<(), String>, FillError> {
    if let Some(country) = answers.address.as_ref().map(|address| address.country.as_str()) {
        let row = format!("({})", country_name(country));
        let code = "input[role=combobox][id^='country-codes-dropdown']";
        if answers.phone.starts_with('+') && shown(page, code).await?.is_some() {
            // Many countries share +1, and the list shows only the number once one is picked.
            let taken = pick(page, code, country_name(country), &|text| {
                text.contains(&row) && answers.phone.starts_with(text.split_whitespace().next().unwrap_or("?"))
            })
            .await?;
            let Some(text) = taken else {
                return Ok(Err("the country code of your phone number".into()));
            };
            let prefix = text.split_whitespace().next().unwrap_or_default();
            let local: String = answers.phone[prefix.len()..]
                .chars()
                .filter(char::is_ascii_digit)
                .collect();
            if !type_into(page, "input[type=tel]", &local).await? {
                return Ok(Err("your phone number".into()));
            }
        }
    }
    let Some(address) = &answers.address else {
        return Ok(Ok(()));
    };
    let country = "input[role=combobox][name=country]";
    if let Some(value) = shown(page, country).await?
        && !value.eq_ignore_ascii_case(country_name(&address.country))
    {
        let wanted = country_name(&address.country);
        let taken = pick(page, country, wanted, &|text| text.eq_ignore_ascii_case(wanted)).await?;
        if taken.is_none() {
            return Ok(Err("your country".into()));
        }
    }
    let postal = "input[role=combobox][name=postalCode]";
    if let Some(value) = shown(page, postal).await?
        && value != address.postal_code
    {
        let city = address.city.to_lowercase();
        let taken = pick(page, postal, &address.postal_code, &|text| {
            let mut parts = text.split(',').map(str::trim);
            parts.next() == Some(address.postal_code.as_str()) && parts.any(|part| part.to_lowercase() == city)
        })
        .await?;
        if taken.is_none() {
            return Ok(Err("your postal code".into()));
        }
    }
    // The street box suggests addresses, and a suggestion can be somebody else's. It takes typed text.
    let street = "input[name=addressLine1]";
    if let Some(value) = shown(page, street).await?
        && value != address.street
        && !type_into(page, street, &address.street).await?
    {
        return Ok(Err("your street".into()));
    }
    Ok(Ok(()))
}

/// The country as Oracle's lists name it.
fn country_name(country: &str) -> &str {
    match country.trim().to_lowercase().as_str() {
        "united states of america" | "usa" | "us" | "u.s." | "u.s.a." => "United States",
        _ => country.trim(),
    }
}

/// What a control on the page shows. `None` when the page has no such control.
async fn shown(page: &Page, css: &str) -> Result<Option<String>, FillError> {
    let value = page
        .evaluate(&format!(
            "(() => {{ const e = document.querySelector({}); return e?.getClientRects().length ? e.value.trim() : null; }})()",
            quoted(css)
        ))
        .await
        .map_err(during("reading the address"))?;
    Ok(value.as_str().map(str::to_owned))
}

async fn type_into(page: &Page, css: &str, text: &str) -> Result<bool, FillError> {
    let typing = || during("typing the address");
    page.fill(&Locator::css(css), text).await.map_err(typing())?;
    page.press(Key::Tab).await.map_err(typing())?;
    // A phone number is drawn with spaces and brackets of the site's own.
    let same = format!(
        "(() => {{ const bare = (t) => t.replace(/[\\s().-]/g, ''); \
         return bare(document.querySelector({})?.value ?? '') === bare({}); }})()",
        quoted(css),
        quoted(text)
    );
    settles(page, &same).await.map_err(typing())
}

/// Picks a row, and tries once more: a step that has just been drawn can redraw a list under the pick.
async fn pick(page: &Page, css: &str, query: &str, fits: &impl Fn(&str) -> bool) -> Result<Option<String>, FillError> {
    match pick_once(page, css, query, fits).await? {
        None => pick_once(page, css, query, fits).await,
        taken => Ok(taken),
    }
}

/// Oracle's newer sites draw a list as options, the older ones as the cells of a grid.
/// Types `query` into a list and clicks the only row that `fits`. Returns the row's text once the
/// list has closed on a value.
async fn pick_once(
    page: &Page,
    css: &str,
    query: &str,
    fits: &impl Fn(&str) -> bool,
) -> Result<Option<String>, FillError> {
    let picking = || during("choosing from a list in the address");
    let list = Locator::css(css);
    page.click(&list).await.map_err(picking())?;
    page.fill(&list, query).await.map_err(picking())?;
    let rows = format!(
        "[...(document.getElementById(document.querySelector({})?.getAttribute('aria-controls'))\
         ?.querySelectorAll('[role=gridcell], [role=option]') ?? [])]",
        quoted(css)
    );
    let deadline = Instant::now() + ROW_WAIT;
    let mut before = Vec::new();
    while Instant::now() < deadline {
        tokio::time::sleep(LOOK_GAP).await;
        let offered = page
            .evaluate(&format!(
                "{rows}.map((row) => row.textContent.replace(/\\s+/g, ' ').trim())"
            ))
            .await
            .map_err(picking())?;
        let offered: Vec<String> = serde_json::from_value(offered).unwrap_or_default();
        let settled = offered == before;
        before = offered;
        let mut fitting = before.iter().enumerate().filter(|(_, text)| fits(text));
        let (Some((at, text)), None, true) = (fitting.next(), fitting.next(), settled) else {
            continue;
        };
        page.click(&Locator::script(text.as_str(), format!("({rows}[{at}] ?? null)")))
            .await
            .map_err(picking())?;
        let closed = format!(
            "(() => {{ const e = document.querySelector({}); \
             return !!e?.value.trim() && e.getAttribute('aria-expanded') !== 'true'; }})()",
            quoted(css)
        );
        let taken = settles(page, &closed).await.map_err(picking())?;
        return Ok(taken.then(|| text.clone()));
    }
    let _ = page.press(Key::Escape).await;
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generic::{ScannedButton, ScannedField};

    const JOB: &str = "https://example.fa.ocs.oraclecloud.com/hcmUI/CandidateExperience/en/sites/CX_1/job/42";

    #[test]
    fn a_step_is_drawn_once_it_has_its_last_button() {
        let step = |url: &str, buttons: &[&str]| Snapshot {
            url: format!("{JOB}{url}"),
            buttons: buttons
                .iter()
                .map(|text| ScannedButton {
                    text: (*text).to_owned(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        assert!(still_drawing(&step("/apply/section/1", &["Add Experience"])));
        assert!(!still_drawing(&step("/apply/section/1", &["Next"])));
        assert!(!still_drawing(&step("/apply/section/4", &["Submit"])));
        let mut loading = step("/apply/section/1", &["Next"]);
        loading.fields.push(ScannedField {
            label: "Country Loading screen".into(),
            ..Default::default()
        });
        assert!(still_drawing(&loading));
        assert!(!still_drawing(&step("/apply/email", &[])));
        assert!(!still_drawing(&step("", &[])));
    }

    #[test]
    fn only_six_code_boxes_on_the_email_step_ask_for_a_code() {
        let screen = |url: &str, boxes: usize| Snapshot {
            url: format!("{JOB}{url}"),
            fields: (1..=boxes)
                .map(|at| ScannedField {
                    html_id: format!("pin-code-{at}"),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        assert!(asks_for_code(&screen("/apply/email", 6)));
        assert!(!asks_for_code(&screen("/apply/email", 1)));
        assert!(!asks_for_code(&screen("/apply/section/1", 6)));
    }
}
