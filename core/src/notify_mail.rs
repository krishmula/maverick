//! Finds new postings in the Notify.careers emails of the connected Gmail accounts.

use jiff::{SignedDuration, Timestamp};
use scraper::{ElementRef, Html, Selector};
use serde_json::Value;

use crate::google::{self, Client, GMAIL_READ};
use crate::jobs::{Posting, Stage};
use crate::limits::Limits;
use crate::mail;

/// The `source` of a posting this module found. The tracker sheet uses the same word.
pub const SOURCE: &str = "Notify.careers";

/// Notify also sends account emails, such as a password reset, from the same address.
/// Gmail matches whole words, so the subject's singular and plural are both named.
const QUERY: &str = "from:no-reply@notify.careers subject:job {subject:posting subject:postings}";

/// A mail can reach Gmail a little after a newer one, so each pass looks back this much again.
const OVERLAP: SignedDuration = SignedDuration::from_hours(1);

/// The postings in one Notify email: a table cell for each, holding the linked title, then a line
/// with the company, then a line with the places.
fn postings_in(html: &str, subject: &str, arrived: Timestamp) -> Vec<Posting> {
    let select = |css: &str| Selector::parse(css).expect("a fixed selector parses");
    let title = select(r#"td > a[href^="https://links.notify.careers/CL0/"]"#);
    let words = |element: ElementRef| {
        let text: String = element.text().collect();
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    Html::parse_document(html)
        .select(&title)
        .filter_map(|link| {
            let mut lines = link
                .next_siblings()
                .filter_map(ElementRef::wrap)
                .filter(|element| element.value().name() == "div")
                .map(words);
            Some(Posting {
                link: link.value().attr("href")?.to_owned(),
                found_at: arrived,
                source: SOURCE.to_owned(),
                company: lines.next().filter(|company| !company.is_empty())?,
                title: Some(words(link)).filter(|title| !title.is_empty())?,
                location: lines.next().and_then(|line| places(&line)),
                email_subject: Some(subject.to_owned()),
                stage: Stage::Found,
                score: None,
                variant: None,
                flags: None,
                notes: None,
                address: None,
                sponsorship: None,
            })
        })
        .collect()
}

/// The places in a line such as `Austin, TX · Remote · +2 more places · Contract`, the way the
/// location rule reads them: `;` between places, and `...` for the ones the email left out.
fn places(line: &str) -> Option<String> {
    let places: Vec<&str> = line
        .split('·')
        .map(str::trim)
        .filter(|part| !part.is_empty() && *part != "Contract")
        .map(|part| if part.starts_with('+') { "..." } else { part })
        .collect();
    (!places.is_empty()).then(|| places.join("; "))
}

/// The postings in Gmail `messages`. An error when there are emails and none holds a posting,
/// because then Notify has changed its layout.
fn read(messages: &[Value]) -> Result<Vec<Posting>, String> {
    let mut found = Vec::new();
    for message in messages {
        let arrived = message["internalDate"]
            .as_str()
            .and_then(|at| at.parse().ok())
            .and_then(|at| Timestamp::from_millisecond(at).ok())
            .ok_or("Gmail sent a message without its time")?;
        let subject = message["payload"]["headers"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|header| {
                header["name"]
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case("subject"))
            })
            .and_then(|header| header["value"].as_str())
            .unwrap_or_default();
        found.extend(postings_in(&mail::body(&message["payload"]), subject, arrived));
    }
    if found.is_empty() && !messages.is_empty() {
        return Err(format!(
            "{} emails arrived, but no posting could be read in them; the email layout may have changed",
            messages.len()
        ));
    }
    Ok(found)
}

/// When to read from: just before the newest posting already known from Notify, but never more
/// than `days` back.
fn since(known: &[Posting], now: Timestamp, days: i64) -> Timestamp {
    let earliest = now - SignedDuration::from_hours(24 * days);
    known
        .iter()
        .filter(|posting| posting.source == SOURCE)
        .map(|posting| posting.found_at)
        .max()
        .map_or(earliest, |newest| (newest - OVERLAP).max(earliest))
}

/// Reads the Notify emails in every connected account that can read Gmail, and returns their
/// postings that `known` does not hold.
pub async fn pull(known: &[Posting], now: Timestamp, limits: Limits) -> Result<Vec<Posting>, String> {
    let file = google::accounts_path().ok_or("this system has no application data directory")?;
    let mut readers = google::accounts(&file)?;
    readers.retain(|account| account.can(GMAIL_READ));
    if readers.is_empty() {
        return Ok(Vec::new());
    }
    let client = Client::stored().await?.ok_or("Google is not set up")?;
    let since = since(known, now, limits.listing_days);
    let mut messages = Vec::new();
    let mut failed = None;
    for account in &readers {
        let received = async {
            let token = google::access_token(&client, &account.email).await?;
            mail::received(&token, QUERY, since).await
        };
        match received.await {
            Ok(received) => messages.extend(received),
            Err(error) => failed = Some(format!("{}: {error}", account.name())),
        }
    }
    // An account that cannot be read only matters when the emails were not in another one.
    match failed {
        Some(error) if messages.is_empty() => Err(error),
        _ => {
            let mut found = read(&messages)?;
            found.retain(|posting| !known.iter().any(|old| old.link == posting.link));
            Ok(found)
        }
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use serde_json::json;

    use super::*;
    use crate::rules::{SkipReason, prefilter};

    fn link(address: &str) -> String {
        format!("https://links.notify.careers/CL0/https:%2F%2F{address}/1/0111-000/x=258")
    }

    fn email(jobs: &str) -> String {
        format!(
            r#"<div>New job postings were found!</div><table><tr><td><table><tr><td><img></td>
            <td>hey <span>Sam</span>, <span>3 new jobs</span></td></tr></table></td></tr>
            <tr><td><p>A job posting was reopened!</p><table>{jobs}</table>
            <p><a href="{}">edit your preferences</a></p></td></tr>
            <tr><td><p><a href="{}">notify.careers</a></p>
            <p><a href="https://notify.careers/unsubscribe">Unsubscribe</a></p></td></tr></table>"#,
            link("app.notify.careers%2Fnotifications"),
            link("notify.careers"),
        )
    }

    fn message(html: &str) -> Value {
        let data = base64::engine::general_purpose::URL_SAFE.encode(html);
        json!({
            "internalDate": "1800000000000",
            "payload": {
                "mimeType": "multipart/alternative",
                "headers": [{ "name": "Subject", "value": "Found 3 new job postings!" }],
                "parts": [
                    { "mimeType": "text/plain", "body": { "data": "" } },
                    { "mimeType": "text/html", "body": { "data": data } },
                ],
            },
        })
    }

    #[test]
    fn each_job_cell_in_an_email_becomes_a_found_posting() {
        let html = email(&format!(
            r#"<tr><td style="x"><a href="{}">Backend  Engineer</a><div><a href="https://example.com">Example &amp; Co</a></div>
               <div>Remote · Austin, TX</div></td></tr>
               <tr><td><a href="{}">Data Engineer</a><div>Sample Labs</div>
               <div>Reno, NV · +2&nbsp;more&nbsp;places · <span><span>Contract</span></span></div><div>Found 10 mins ago</div></td></tr>
               <tr><td><a href="{}">ML Engineer</a><div>Sample Labs</div></td></tr>"#,
            link("jobs.example.com%2F1"),
            link("jobs.example.com%2F2"),
            link("jobs.example.com%2F3"),
        ));
        let found = read(&[message(&html)]).unwrap();
        let got: Vec<_> = found
            .iter()
            .map(|p| (p.title.as_str(), p.company.as_str(), p.location.as_deref()))
            .collect();
        assert_eq!(
            got,
            [
                ("Backend Engineer", "Example & Co", Some("Remote; Austin, TX")),
                ("Data Engineer", "Sample Labs", Some("Reno, NV; ...")),
                ("ML Engineer", "Sample Labs", None),
            ]
        );
        assert_eq!(found[0].link, link("jobs.example.com%2F1"));
        assert_eq!(found[0].source, "Notify.careers");
        assert_eq!(found[0].stage, Stage::Found);
        assert_eq!(found[0].found_at, Timestamp::from_second(1_800_000_000).unwrap());
        assert_eq!(found[0].email_subject.as_deref(), Some("Found 3 new job postings!"));
    }

    #[test]
    fn emails_that_hold_no_readable_posting_are_an_error_and_no_emails_are_not() {
        assert!(read(&[message(&email(""))]).unwrap_err().contains("layout"));
        assert_eq!(read(&[]).unwrap(), []);
    }

    #[test]
    fn the_location_rule_can_read_the_places() {
        let rule = |line: &str| prefilter("Software Engineer", places(line).as_deref());
        assert_eq!(rule("Toronto, ON · Reno, NV"), None);
        assert_eq!(rule("Toronto, ON · +2 more places"), None);
        assert_eq!(rule("Toronto, ON · Lyon, France"), Some(SkipReason::OutsideUs));
        assert_eq!(rule("Contract"), None);
    }

    #[test]
    fn a_pass_reads_from_the_newest_known_posting_but_not_past_the_limit() {
        let now = Timestamp::from_second(1_800_000_000).unwrap();
        let ago = |hours: i64| now - SignedDuration::from_hours(hours);
        let known = |hours: i64, source: &str| {
            let mut posting = postings_in(
                &email(&format!(
                    r#"<tr><td><a href="{}">Engineer</a><div>Example Co</div></td></tr>"#,
                    link("jobs.example.com%2F1")
                )),
                "",
                ago(hours),
            )
            .remove(0);
            posting.source = source.into();
            posting
        };
        assert_eq!(since(&[], now, 3), ago(72));
        assert_eq!(since(&[known(200, SOURCE)], now, 3), ago(72));
        assert_eq!(
            since(&[known(30, SOURCE), known(5, SOURCE), known(1, "Simplify")], now, 3),
            ago(6)
        );
    }
}
