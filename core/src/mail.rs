//! Gmail helpers: reading sign-in codes from connected Gmail and creating Gmail drafts
//! (with an optional resume attachment) without sending.

use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use jiff::Timestamp;
use serde_json::{Value, json};

use crate::google::{self, Account, Client, GMAIL_COMPOSE, GMAIL_READ};

pub(crate) const MESSAGES: &str = "https://gmail.googleapis.com/gmail/v1/users/me/messages";
const DRAFTS: &str = "https://gmail.googleapis.com/gmail/v1/users/me/drafts";
/// How long a site may take to send the code.
const CODE_WAIT: Duration = Duration::from_secs(90);

/// The newest code in a mail to `email` that matches the Gmail search `query` and arrived after
/// `since`. Waits for the mail to arrive. `None` when `email` is not a connected Gmail account
/// that can read mail, or no code came in time.
pub async fn sign_in_code(email: &str, query: &str, since: Timestamp) -> Result<Option<String>, String> {
    newest(email, query, since, code).await
}

/// The code in the mails to `email` that match the Gmail search `query` and arrived after `since`.
/// Waits for the mail to arrive. `None` when no code came in time, when two mails hold different
/// codes, or when `email` is not a connected Gmail account that can read mail.
pub(crate) async fn only_code(email: &str, query: &str, since: Timestamp) -> Result<Option<String>, String> {
    let Some(token) = read_token(email).await? else {
        return Ok(None);
    };
    let deadline = Timestamp::now() + CODE_WAIT;
    while Timestamp::now() < deadline {
        let codes = found(&token, query, since, code).await?;
        if let Some(first) = codes.first() {
            return Ok(codes.iter().all(|other| other == first).then(|| first.clone()));
        }
        tokio::time::sleep(Duration::from_secs(4)).await;
    }
    Ok(None)
}

/// The unique link that `wanted` accepts in a mail to `email` that matches the Gmail search
/// `query` and arrived after `since`. Waits for the mail to arrive. `None` when `email` is not a
/// connected Gmail account that can read mail, or no such link came in time.
pub async fn link(
    email: &str,
    query: &str,
    since: Timestamp,
    wanted: impl Fn(&str) -> bool,
) -> Result<Option<String>, String> {
    newest(email, query, since, |message| addressed_link(message, email, &wanted)).await
}

fn addressed_link(message: &Value, email: &str, wanted: impl Fn(&str) -> bool) -> Option<String> {
    let payload = &message["payload"];
    let mut recipients = payload["headers"]
        .as_array()?
        .iter()
        .filter(|h| h["name"].as_str().is_some_and(|name| name.eq_ignore_ascii_case("To")));
    let to = recipients.next()?["value"].as_str()?.trim();
    let address = to
        .strip_suffix('>')
        .and_then(|v| v.split_once('<'))
        .map_or(to, |(_, address)| address);
    if recipients.next().is_some() || !address.eq_ignore_ascii_case(email) {
        return None;
    }
    // A multipart email may repeat the same link in its text and HTML versions.
    let mut links = links_in(&body(payload)).into_iter().filter(|link| wanted(link));
    let first = links.next()?;
    links.all(|link| link == first).then_some(first)
}

pub(crate) async fn read_token(email: &str) -> Result<Option<crate::credentials::Password>, String> {
    let file = google::accounts_path().ok_or("this system has no application data directory")?;
    let connected = google::accounts(&file)?
        .iter()
        .any(|account| account.email.eq_ignore_ascii_case(email) && account.can(GMAIL_READ));
    if !connected {
        return Ok(None);
    }
    let client = Client::stored().await?.ok_or("Google is not set up")?;
    google::access_token(&client, email).await.map(Some)
}

/// An earlier employer-only code can belong to another posting or a resend.
pub(crate) const APPLICATION_WINDOW: Duration = Duration::from_secs(600);

/// Application codes must be unique across the entire fresh result set.
/// Never reuse the newest sign-in code or guess between simultaneous applications.
pub(crate) async fn application_code(
    email: &str,
    board: &str,
    job: &str,
    title: &str,
    employer: Option<&str>,
    since: Timestamp,
) -> Result<Option<String>, String> {
    let Some(token) = read_token(email).await? else {
        return Ok(None);
    };
    let query = crate::http::form_encoded(&format!(
        "{{from:greenhouse.io from:no-reply@us.greenhouse-mail.io}} after:{} code",
        (since - APPLICATION_WINDOW).as_second() - 1
    ));
    let search = format!("{MESSAGES}?maxResults=10&q={query}");
    loop {
        let found = google::call(&token, "GET", &search, None).await?;
        if found.get("nextPageToken").is_some() {
            return Ok(None);
        }
        let mut messages = Vec::new();
        for id in found["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["id"].as_str())
        {
            messages.push(google::call(&token, "GET", &format!("{MESSAGES}/{id}?format=full"), None).await?);
        }
        if let Some(result) = application_match(&messages, email, board, job, title, employer, since) {
            return Ok(result);
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

/// No match yet keeps polling. An ambiguous match stops immediately.
fn application_match(
    messages: &[Value],
    email: &str,
    board: &str,
    job: &str,
    title: &str,
    employer: Option<&str>,
    since: Timestamp,
) -> Option<Option<String>> {
    let mut matches = messages.iter().filter_map(|m| {
        after(m, since - APPLICATION_WINDOW, |m| {
            let fresh = after(m, since, |_| Some(())).is_some();
            application_message(m, email, board, job, title, employer, fresh.then_some(since))
        })
    });
    let first = matches.next()?;
    Some(first.filter(|_| matches.next().is_none()))
}

// A relevant message without one clear code also makes the result ambiguous.
fn application_message(
    message: &Value,
    email: &str,
    board: &str,
    job: &str,
    title: &str,
    employer: Option<&str>,
    fresh: Option<Timestamp>,
) -> Option<Option<String>> {
    let headers = message["payload"]["headers"].as_array()?;
    let header = |key: &str| {
        let mut values = headers
            .iter()
            .filter(|h| h["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(key)));
        let value = values.next()?["value"].as_str()?.trim().to_lowercase();
        values.next().is_none().then_some(value)
    };
    let mailbox = |value: String| {
        let address = value
            .strip_suffix('>')
            .and_then(|s| s.rsplit_once('<'))
            .map_or(value.as_str(), |(_, a)| a);
        address.to_owned()
    };
    let sender = mailbox(header("From")?);
    if !mailbox(header("To")?).eq_ignore_ascii_case(email) {
        return None;
    }
    let subject = header("Subject")?;
    let content = crate::apply::plain_text(&body(&message["payload"]));
    if sender == "no-reply@us.greenhouse-mail.io" {
        let company = subject.strip_prefix("security code for your application to ")?;
        if company.is_empty() || company != employer?.trim().to_lowercase() {
            return None;
        }
        // Gmail may deliver an older message after Submit. Check the sender's
        // timestamp as well as Gmail's delivery time, at email precision.
        let sent = headers
            .iter()
            .find(|h| h["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case("date")))
            .and_then(|h| jiff::fmt::rfc2822::parse(h["value"].as_str()?).ok())
            .map(|date| date.timestamp().as_second());
        let Some(since) = fresh else { return Some(None) };
        if !sent.is_some_and(|t| (since.as_second()..=since.as_second() + 40).contains(&t)) {
            return Some(None);
        }
        return Some(security_code(&content));
    }
    fresh?;
    if !matches!(
        sender.split_once('@')?.1,
        "greenhouse.io" | "us.greenhouse.io" | "eu.greenhouse.io"
    ) {
        return None;
    }
    let text = format!(
        "{subject} {}",
        if content.trim().is_empty() {
            message["snippet"].as_str()?
        } else {
            &content
        }
    )
    .to_lowercase();
    let words = |s: &str| {
        s.split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    };
    let normalized = format!(" {} ", words(&text));
    let mentions = |s: &str| normalized.contains(&format!(" {} ", words(&s.to_lowercase())));
    if !mentions(board)
        || !(mentions(job) || (title.len() >= 5 && mentions(&format!("for {title} at {board}"))))
        || !mentions("application")
        || !(mentions("verification code") || mentions("security code"))
        || ["sign in", "login", "password", "log in"].iter().any(|s| mentions(s))
    {
        return None;
    }
    if text.split("/jobs/").skip(1).any(|suffix| {
        let linked = suffix.split(|c: char| !c.is_ascii_digit()).next().unwrap_or_default();
        !linked.is_empty() && linked != job
    }) {
        return Some(None);
    }
    let mut codes = normalized
        .split_whitespace()
        .filter(|w| w.len() == 6 && w.bytes().all(|b| b.is_ascii_digit()) && *w != job);
    let first = codes.next();
    Some(
        first
            .filter(|first| codes.all(|other| other == *first))
            .map(str::to_owned),
    )
}

/// Greenhouse repeats the same code in the plain text and HTML alternatives.
/// Only accept the code immediately following the application instruction.
fn security_code(content: &str) -> Option<String> {
    let text = content.split_whitespace().collect::<Vec<_>>().join(" ");
    let lowered = text.to_ascii_lowercase();
    let marker = "security code field on your application:";
    let mut found = None;
    for (at, _) in lowered.match_indices(marker) {
        let code = text[at + marker.len()..].split_whitespace().next()?;
        if code.len() != 8
            || !code.bytes().all(|b| b.is_ascii_alphanumeric())
            || found.is_some_and(|prior| prior != code)
        {
            return None;
        }
        found = Some(code);
    }
    let code = found?;
    if text
        .split(|c: char| !c.is_alphanumeric())
        .any(|n| n.len() == 8 && n.bytes().all(|b| b.is_ascii_digit()) && n != code)
    {
        return None;
    }
    Some(code.to_owned())
}

/// What `read` finds in the newest mail that arrived after `since` and holds it.
async fn newest(
    email: &str,
    query: &str,
    since: Timestamp,
    read: impl Fn(&Value) -> Option<String>,
) -> Result<Option<String>, String> {
    let Some(token) = read_token(email).await? else {
        return Ok(None);
    };
    let deadline = Timestamp::now() + CODE_WAIT;
    while Timestamp::now() < deadline {
        if let Some(newest) = found(&token, query, since, &read).await?.into_iter().next() {
            return Ok(Some(newest));
        }
        tokio::time::sleep(Duration::from_secs(4)).await;
    }
    Ok(None)
}

/// What `read` finds in each mail that arrived after `since`, the newest first.
async fn found(
    token: &crate::credentials::Password,
    query: &str,
    since: Timestamp,
    read: impl Fn(&Value) -> Option<String>,
) -> Result<Vec<String>, String> {
    let search = format!(
        "{MESSAGES}?maxResults=5&q={}",
        crate::http::form_encoded(&format!("{query} newer_than:1h"))
    );
    let listed = google::call(token, "GET", &search, None).await?;
    let mut all = Vec::new();
    for id in listed["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["id"].as_str())
    {
        let message = google::call(token, "GET", &format!("{MESSAGES}/{id}?format=full"), None).await?;
        all.extend(after(&message, since, &read));
    }
    Ok(all)
}

/// Every mail that matches the Gmail search `query` and arrived after `since`, in full.
pub(crate) async fn received(
    token: &crate::credentials::Password,
    query: &str,
    since: Timestamp,
) -> Result<Vec<Value>, String> {
    let search = format!(
        "{MESSAGES}?maxResults=500&q={}",
        crate::http::form_encoded(&format!("{query} after:{}", since.as_second()))
    );
    let mut messages = Vec::new();
    let mut page = search.clone();
    loop {
        let listed = google::call(token, "GET", &page, None).await?;
        for id in listed["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["id"].as_str())
        {
            messages.push(google::call(token, "GET", &format!("{MESSAGES}/{id}?format=full"), None).await?);
        }
        match listed["nextPageToken"].as_str() {
            Some(next) => page = format!("{search}&pageToken={}", crate::http::form_encoded(next)),
            None => return Ok(messages),
        }
    }
}

/// An outgoing email to save into Gmail's Drafts folder. Maverick never sends it directly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmailDraft<'a> {
    pub to: &'a str,
    pub subject: &'a str,
    pub body: &'a str,
    pub attachment: Option<&'a Path>,
}

/// A draft created in Gmail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedDraft {
    pub id: String,
    pub account: String,
}

impl SavedDraft {
    /// Opens Gmail's Drafts view in the browser signed in to `account`.
    pub fn drafts_url(&self) -> String {
        gmail_drafts_url(&self.account)
    }
}

/// The Gmail Drafts address for `account`.
pub fn gmail_drafts_url(account: &str) -> String {
    format!(
        "https://mail.google.com/mail/u/?authuser={}#drafts",
        crate::http::form_encoded(account)
    )
}

/// Picks which connected Google profile receives new Gmail drafts: the one marked `sends_email`,
/// otherwise the first connected profile that has `GMAIL_COMPOSE`.
pub fn draft_account(accounts: &[Account]) -> Result<Account, String> {
    if accounts.is_empty() {
        return Err("No Google profile is connected. Connect one in Settings, under Connections.".into());
    }
    if let Some(chosen) = accounts.iter().find(|account| account.sends_email) {
        if chosen.can(GMAIL_COMPOSE) {
            return Ok(chosen.clone());
        }
        return Err(format!(
            "{} needs Gmail draft permission. Sign in again for {} in Settings, under Connections.",
            chosen.name(),
            chosen.name()
        ));
    }
    if let Some(ready) = accounts.iter().find(|account| account.can(GMAIL_COMPOSE)) {
        return Ok(ready.clone());
    }
    Err(
        "None of your Google profiles has Gmail draft permission yet. Sign in again in Settings, under Connections."
            .into(),
    )
}

/// Creates a Gmail draft in the chosen connected Profile, attaching `draft.attachment` if present.
/// Never sends the email.
pub async fn create_draft(draft: &EmailDraft<'_>) -> Result<SavedDraft, String> {
    let file = google::accounts_path().ok_or("this system has no application data directory")?;
    let accounts = google::accounts(&file)?;
    let account = draft_account(&accounts)?;
    let client = Client::stored().await?.ok_or("Google is not set up")?;
    let token = google::access_token(&client, &account.email).await?;
    let raw = build_mime_message(&account.email, draft)?;
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw.as_bytes());
    let payload = json!({
        "message": {
            "raw": encoded,
        }
    });
    let reply = google::call(&token, "POST", DRAFTS, Some(&payload)).await?;
    let id = reply["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or("Gmail did not return a draft id")?
        .to_owned();
    Ok(SavedDraft {
        id,
        account: account.email,
    })
}

/// Builds an RFC 2822 MIME message (plain text, or `multipart/mixed` when an attachment is given).
pub fn build_mime_message(from: &str, draft: &EmailDraft<'_>) -> Result<String, String> {
    let clean_header = |value: &str| value.replace(['\r', '\n'], " ").trim().to_owned();
    let to = clean_header(draft.to);
    if to.is_empty() || !to.contains('@') {
        return Err("the email draft has no valid recipient address".into());
    }
    let from = clean_header(from);
    let subject = encode_header(&clean_header(draft.subject));
    let body = draft.body.replace("\r\n", "\n").replace('\n', "\r\n");

    let Some(path) = draft.attachment else {
        return Ok(format!(
            "From: {from}\r\n\
             To: {to}\r\n\
             Subject: {subject}\r\n\
             MIME-Version: 1.0\r\n\
             Content-Type: text/plain; charset=\"UTF-8\"\r\n\
             \r\n\
             {body}\r\n"
        ));
    };

    let bytes = std::fs::read(path).map_err(|error| format!("could not read {}: {error}", path.display()))?;
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.replace(['"', '\r', '\n', '\\'], "_"))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "resume.pdf".to_owned());
    let content_type = if filename.to_ascii_lowercase().ends_with(".pdf") {
        "application/pdf"
    } else {
        "application/octet-stream"
    };
    let boundary = format!("maverick-boundary-{:016x}", fastrand::u64(..));
    let encoded_attachment = wrap_base64(&base64::engine::general_purpose::STANDARD.encode(&bytes));
    Ok(format!(
        "From: {from}\r\n\
         To: {to}\r\n\
         Subject: {subject}\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: multipart/mixed; boundary=\"{boundary}\"\r\n\
         \r\n\
         --{boundary}\r\n\
         Content-Type: text/plain; charset=\"UTF-8\"\r\n\
         Content-Transfer-Encoding: 8bit\r\n\
         \r\n\
         {body}\r\n\
         --{boundary}\r\n\
         Content-Type: {content_type}; name=\"{filename}\"\r\n\
         Content-Disposition: attachment; filename=\"{filename}\"\r\n\
         Content-Transfer-Encoding: base64\r\n\
         \r\n\
         {encoded_attachment}\r\n\
         --{boundary}--\r\n"
    ))
}

/// Encodes non-ASCII header values using RFC 2047 UTF-8 Base64 so subjects render cleanly everywhere.
fn encode_header(value: &str) -> String {
    if value.is_ascii() {
        value.to_owned()
    } else {
        format!(
            "=?UTF-8?B?{}?=",
            base64::engine::general_purpose::STANDARD.encode(value.as_bytes())
        )
    }
}

fn wrap_base64(encoded: &str) -> String {
    encoded
        .as_bytes()
        .chunks(76)
        .map(|chunk| std::str::from_utf8(chunk).expect("base64 is ASCII"))
        .collect::<Vec<_>>()
        .join("\r\n")
}

/// What `read` finds in a message that arrived at or after `since`.
fn after<T>(message: &Value, since: Timestamp, read: impl Fn(&Value) -> Option<T>) -> Option<T> {
    let arrived: i64 = message["internalDate"].as_str()?.parse().ok()?;
    (arrived >= since.as_millisecond()).then(|| read(message)).flatten()
}

/// The six-digit code a message holds, in its preview or its body.
fn code(message: &Value) -> Option<String> {
    code_in(message["snippet"].as_str().unwrap_or_default()).or_else(|| code_in(&body(&message["payload"])))
}

/// Every text part of a message payload, decoded.
pub(crate) fn body(part: &Value) -> String {
    let own = part["body"]["data"]
        .as_str()
        .filter(|_| part["mimeType"].as_str().is_some_and(|kind| kind.starts_with("text/")))
        .and_then(|data| base64::engine::general_purpose::URL_SAFE.decode(data).ok())
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    let parts = part["parts"].as_array().into_iter().flatten().map(body);
    std::iter::once(own).chain(parts).collect::<Vec<_>>().join(" ")
}

/// A message payload as one plain text: its plain text parts, or its HTML without tags when it has none.
pub(crate) fn readable(payload: &Value) -> String {
    let text = parts_of(payload, "text/plain").join("\n");
    if !text.trim().is_empty() {
        return text;
    }
    crate::apply::plain_text(&without_styles(&parts_of(payload, "text/html").join("\n")))
}

/// The decoded parts of one kind, in order.
fn parts_of(part: &Value, kind: &str) -> Vec<String> {
    if part["mimeType"] == kind {
        return vec![body(part)];
    }
    let inner = part["parts"].as_array().into_iter().flatten();
    inner.flat_map(|part| parts_of(part, kind)).collect()
}

/// HTML without its `style` blocks, whose rules would read as text.
fn without_styles(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let (mut kept, mut at) = (String::new(), 0);
    while let Some(open) = lower[at..].find("<style") {
        kept.push_str(&html[at..at + open]);
        match lower[at + open..].find("</style>") {
            Some(close) => at += open + close + "</style>".len(),
            None => return kept,
        }
    }
    kept + &html[at..]
}

/// Every web address in a text or an HTML body, in order, with HTML's `&amp;` read as `&`.
fn links_in(text: &str) -> Vec<String> {
    let ends = |c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']');
    text.match_indices("https://")
        .map(|(at, _)| {
            let rest = &text[at..];
            rest[..rest.find(ends).unwrap_or(rest.len())].replace("&amp;", "&")
        })
        .collect()
}

/// The first number of exactly six digits that stands on its own.
fn code_in(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let digit = |at: usize| bytes.get(at).is_some_and(u8::is_ascii_digit);
    (0..bytes.len().saturating_sub(5))
        .find(|&at| {
            (at..at + 6).all(digit) && !digit(at + 6) && (at == 0 || !digit(at - 1)) && !text[..at].ends_with('#')
        })
        .map(|at| text[at..at + 6].to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn readable_text_prefers_plain_parts_and_drops_html_styles() {
        let part = |kind: &str, text: &str| {
            let data = base64::engine::general_purpose::URL_SAFE.encode(text);
            json!({ "mimeType": kind, "body": { "data": data } })
        };
        let html = part("text/html", "<STYLE>p { color: red }</STYLE><p>We got it \u{2019}</p>");
        let both = json!({ "mimeType": "multipart/alternative", "parts": [part("text/plain", "Got it"), html] });
        assert_eq!(readable(&both), "Got it");
        assert_eq!(readable(&html).trim(), "We got it \u{2019}");
    }

    #[test]
    fn activation_mail_must_be_fresh_unambiguous_and_addressed_to_the_applicant() {
        let mut message = security_message("Company", "00000000");
        let encode = |text: &str| json!(base64::engine::general_purpose::URL_SAFE.encode(text));
        message["payload"]["body"]["data"] = encode("https://example.org/a https://example.org/a");
        let read = |message: &Value| addressed_link(message, "ada@example.org", |_| true);
        assert_eq!(
            after(&message, Timestamp::from_second(100).unwrap(), read).as_deref(),
            Some("https://example.org/a")
        );
        assert!(after(&message, Timestamp::from_second(102).unwrap(), read).is_none());
        message["payload"]["body"]["data"] = encode("https://example.org/a https://example.org/b");
        assert!(read(&message).is_none());
        message["payload"]["body"]["data"] = encode("https://example.org/a");
        message["payload"]["headers"][1]["value"] = json!("Other <other@example.org>");
        assert!(read(&message).is_none());
    }

    fn security_message(company: &str, digits: &str) -> Value {
        let body = format!("Copy and paste this code into the security code field on your application:\n{digits}\n");
        let encoded = base64::engine::general_purpose::URL_SAFE.encode(body);
        json!({"internalDate":"101000","payload":{"headers":[
            {"name":"From","value":"Greenhouse <no-reply@us.greenhouse-mail.io>"},
            {"name":"To","value":"Ada <ada@example.org>"},
            {"name":"Subject","value":format!("Security code for your application to {company}")},
            {"name":"Date","value":"Thu, 01 Jan 1970 00:01:41 +0000"}
        ],"mimeType":"text/plain","body":{"data":encoded}}})
    }

    #[test]
    fn employer_only_codes_match_the_posting_name_and_preserve_leading_zeros() {
        let companies = [
            ("cssmerge", "ATOMS Careers page"),
            ("bandwidth", "Bandwidth"),
            ("wasabi", "Wasabi Technologies"),
        ];
        let messages = companies
            .iter()
            .enumerate()
            .map(|(i, (_, name))| security_message(name, &format!("{i:08}")))
            .collect::<Vec<_>>();
        for (i, (board, company)) in companies.iter().enumerate() {
            let result = application_match(
                &messages,
                "ada@example.org",
                board,
                "7777777",
                "Engineer",
                Some(company),
                Timestamp::from_second(100).unwrap(),
            );
            assert_eq!(result, Some(Some(format!("{i:08}"))));
        }
    }

    #[test]
    fn a_code_with_letters_keeps_its_capitals() {
        let content =
            |code: &str| format!("Copy and paste this code into the Security Code field on your application: {code} ");
        assert_eq!(security_code(&content("aB3dE9fG")).as_deref(), Some("aB3dE9fG"));
        assert_eq!(security_code(&content("aB3-E9fG")), None);
        assert_eq!(security_code(&content("aB3dE9f")), None);
    }

    #[test]
    fn employer_only_codes_require_one_fresh_message_for_the_exact_employer() {
        let select = |messages: &[Value]| {
            application_match(
                messages,
                "ada@example.org",
                "wasabi",
                "7777777",
                "Engineer",
                Some("Wasabi Technologies"),
                Timestamp::from_second(100).unwrap(),
            )
        };
        let good = security_message("Wasabi Technologies", "01234567");
        let other = security_message("Wasabi Technologies Europe", "87654321");
        assert_eq!(select(&[other]), None);
        let mut stale = good.clone();
        stale["internalDate"] = json!("99000");
        assert_eq!(select(&[stale.clone()]), Some(None));
        assert_eq!(select(&[stale, good.clone()]), Some(None));
        assert_eq!(
            select(&[good.clone(), security_message("Wasabi Technologies", "12345678")]),
            Some(None)
        );
        for (index, wrong) in [
            (0, "no-reply@us.greenhouse-mail.io.example.org"),
            (0, "someone@us.greenhouse-mail.io"),
            (1, "different@example.org"),
            (2, "Security code for login to Wasabi Technologies"),
            (3, "Thu, 01 Jan 1970 00:01:39 +0000"),
        ] {
            let mut msg = good.clone();
            msg["payload"]["headers"][index]["value"] = json!(wrong);
            assert_eq!(select(&[msg]).flatten(), None);
        }
        for invalid in ["123456", "123456789", "12345678 23456789", "12345678A", ""] {
            assert_eq!(select(&[security_message("Wasabi Technologies", invalid)]), Some(None));
        }
    }

    #[test]
    fn application_verification_is_bound_to_time_employer_job_and_recipient() {
        let since = Timestamp::from_second(100).unwrap();
        let message = json!({"internalDate":"100001","payload":{"headers":[
            {"name":"From","value":"Hiring <no-reply@greenhouse.io>"},
            {"name":"To","value":"ada@example.org"},
            {"name":"Subject","value":"Application verification code"}
        ]},"snippet":"For Software Engineer at ExampleCo 123456"});
        let read = |m: &Value| {
            after(m, since, |m| {
                application_message(
                    m,
                    "ada@example.org",
                    "exampleco",
                    "7777777",
                    "Software Engineer",
                    None,
                    Some(since),
                )
            })
        };
        assert_eq!(read(&message), Some(Some("123456".into())));
        let mut stale = message.clone();
        stale["internalDate"] = json!("99999");
        assert_eq!(read(&stale), None);
        let select = |messages: &[Value]| {
            application_match(
                messages,
                "ada@example.org",
                "exampleco",
                "7777777",
                "Software Engineer",
                None,
                since,
            )
        };
        assert_eq!(select(&[stale, message.clone()]), Some(Some("123456".into())));
        assert_eq!(select(&[message.clone(), message.clone()]), Some(None));
        for bad in [
            "For Software Engineer at ExampleCo /jobs/4444444 123456",
            "For Software Engineer at WrongCo 123456",
            "For Software Engineer II at ExampleCo 123456",
            "ExampleCo Product Designer 123456",
            "For Software Engineer at ExampleCo 123456 654321",
        ] {
            let mut m = message.clone();
            m["snippet"] = json!(bad);
            assert_eq!(read(&m).flatten(), None);
        }
        for (index, value) in [(0, "fake@notgreenhouse.io"), (1, "other@example.org")] {
            let mut m = message.clone();
            m["payload"]["headers"][index]["value"] = json!(value);
            assert_eq!(read(&m), None);
        }
    }

    #[test]
    fn links_are_read_from_text_and_from_html() {
        assert_eq!(
            links_in(
                r#"Verify: <a href="https://jobs.example.com/verify?a=1&amp;b=2">here</a> or https://example.com/x."#
            ),
            ["https://jobs.example.com/verify?a=1&b=2", "https://example.com/x."]
        );
    }

    #[test]
    fn the_code_is_the_lone_six_digit_number() {
        assert_eq!(
            code_in("Your verification code is 482913. It expires in 10 minutes."),
            Some("482913".into())
        );
        assert_eq!(code_in("Order 12345678 shipped"), None);
        assert_eq!(code_in("Use 004211 to sign in"), Some("004211".into()));
    }

    #[test]
    fn a_mail_from_before_the_sign_in_is_not_read() {
        let message = json!({ "internalDate": "1000", "snippet": "code 123456" });
        assert_eq!(after(&message, Timestamp::from_millisecond(2000).unwrap(), code), None);
        assert_eq!(
            after(&message, Timestamp::from_millisecond(500).unwrap(), code),
            Some("123456".into())
        );
    }

    #[test]
    fn mime_builder_handles_plain_and_pdf_attachments() {
        let plain = build_mime_message(
            "me@example.com",
            &EmailDraft {
                to: "ada@stripe.com",
                subject: "Backend Engineer role",
                body: "Hi Ada,\n\nI applied to the role.",
                attachment: None,
            },
        )
        .unwrap();
        assert!(plain.contains("From: me@example.com\r\n"));
        assert!(plain.contains("To: ada@stripe.com\r\n"));
        assert!(plain.contains("Subject: Backend Engineer role\r\n"));
        assert!(plain.contains("Hi Ada,\r\n\r\nI applied to the role."));

        let scratch = tempfile::tempdir().unwrap();
        let pdf = scratch.path().join("Krishna Resume.pdf");
        std::fs::write(&pdf, b"%PDF-1.4 fake resume bytes").unwrap();
        let with_pdf = build_mime_message(
            "me@example.com",
            &EmailDraft {
                to: "ada@stripe.com",
                subject: "Backend Engineer — Systems",
                body: "Hi Ada, resume attached.",
                attachment: Some(&pdf),
            },
        )
        .unwrap();
        assert!(with_pdf.contains("Content-Type: multipart/mixed; boundary=\"maverick-boundary-"));
        assert!(with_pdf.contains("Subject: =?UTF-8?B?"));
        assert!(with_pdf.contains("Content-Type: application/pdf; name=\"Krishna Resume.pdf\""));
        assert!(with_pdf.contains("Content-Disposition: attachment; filename=\"Krishna Resume.pdf\""));
        let expected_b64 = base64::engine::general_purpose::STANDARD.encode(b"%PDF-1.4 fake resume bytes");
        assert!(with_pdf.contains(&expected_b64));
    }

    #[test]
    fn draft_account_prefers_marked_profile_and_requires_compose_scope() {
        let plain = Account {
            email: "old@example.com".into(),
            scopes: vec![GMAIL_READ.into()],
            ..Account::default()
        };
        let ready = Account {
            email: "work@example.com".into(),
            scopes: vec![GMAIL_READ.into(), GMAIL_COMPOSE.into()],
            ..Account::default()
        };
        let marked = Account {
            email: "personal@example.com".into(),
            scopes: vec![GMAIL_READ.into(), GMAIL_COMPOSE.into()],
            sends_email: true,
            ..Account::default()
        };
        assert!(draft_account(std::slice::from_ref(&plain)).is_err());
        assert_eq!(
            draft_account(&[plain.clone(), ready.clone()]).unwrap().email,
            "work@example.com"
        );
        assert_eq!(draft_account(&[ready, marked]).unwrap().email, "personal@example.com");
    }
}
