//! Gmail helpers: reading sign-in codes from connected Gmail and creating Gmail drafts
//! (with an optional resume attachment) without sending.

use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use jiff::Timestamp;
use serde_json::{Value, json};

use crate::google::{self, Account, Client, GMAIL_COMPOSE, GMAIL_READ};

const MESSAGES: &str = "https://gmail.googleapis.com/gmail/v1/users/me/messages";
const DRAFTS: &str = "https://gmail.googleapis.com/gmail/v1/users/me/drafts";
/// How long a site may take to send the code.
const CODE_WAIT: Duration = Duration::from_secs(90);

/// The newest code in a mail to `email` that matches the Gmail search `query` and arrived after
/// `since`. Waits for the mail to arrive. `None` when `email` is not a connected Gmail account
/// that can read mail, or no code came in time.
pub async fn sign_in_code(email: &str, query: &str, since: Timestamp) -> Result<Option<String>, String> {
    newest(email, query, since, code).await
}

/// The first link that `wanted` accepts in a mail to `email` that matches the Gmail search
/// `query` and arrived after `since`. Waits for the mail to arrive. `None` when `email` is not a
/// connected Gmail account that can read mail, or no such link came in time.
pub async fn link(
    email: &str,
    query: &str,
    since: Timestamp,
    wanted: impl Fn(&str) -> bool,
) -> Result<Option<String>, String> {
    newest(email, query, since, |message| {
        links_in(&body(&message["payload"]))
            .into_iter()
            .find(|link| wanted(link))
    })
    .await
}

async fn read_token(email: &str) -> Result<Option<crate::credentials::Password>, String> {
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

/// Application codes must be unique across the entire fresh result set.
/// Never reuse the newest sign-in code or guess between simultaneous applications.
pub(crate) async fn application_code(
    email: &str,
    board: &str,
    job: &str,
    title: &str,
    since: Timestamp,
) -> Result<Option<String>, String> {
    let Some(token) = read_token(email).await? else {
        return Ok(None);
    };
    let query = crate::http::form_encoded(&format!("from:greenhouse.io after:{} code", since.as_second()));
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
        if let Some(result) = application_match(&messages, email, board, job, title, since) {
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
    since: Timestamp,
) -> Option<Option<String>> {
    let mut matches = messages
        .iter()
        .filter_map(|m| after(m, since, |m| application_message(m, email, board, job, title)));
    let first = matches.next()?;
    Some(first.filter(|_| matches.next().is_none()))
}

// A relevant message without one clear code also makes the result ambiguous.
fn application_message(message: &Value, email: &str, board: &str, job: &str, title: &str) -> Option<Option<String>> {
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
    if !matches!(
        sender.split_once('@')?.1,
        "greenhouse.io" | "us.greenhouse.io" | "eu.greenhouse.io"
    ) || !mailbox(header("To")?).eq_ignore_ascii_case(email)
    {
        return None;
    }
    let subject = header("Subject")?;
    let content = crate::apply::plain_text(&body(&message["payload"]));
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
    let search = format!(
        "{MESSAGES}?maxResults=5&q={}",
        crate::http::form_encoded(&format!("{query} newer_than:1h"))
    );
    let deadline = Timestamp::now() + CODE_WAIT;
    while Timestamp::now() < deadline {
        let found = google::call(&token, "GET", &search, None).await?;
        for id in found["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["id"].as_str())
        {
            let message = google::call(&token, "GET", &format!("{MESSAGES}/{id}?format=full"), None).await?;
            if let Some(found) = after(&message, since, &read) {
                return Ok(Some(found));
            }
        }
        tokio::time::sleep(Duration::from_secs(4)).await;
    }
    Ok(None)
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
fn body(part: &Value) -> String {
    let own = part["body"]["data"]
        .as_str()
        .filter(|_| part["mimeType"].as_str().is_some_and(|kind| kind.starts_with("text/")))
        .and_then(|data| base64::engine::general_purpose::URL_SAFE.decode(data).ok())
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    let parts = part["parts"].as_array().into_iter().flatten().map(body);
    std::iter::once(own).chain(parts).collect::<Vec<_>>().join(" ")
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
    fn application_verification_is_bound_to_time_employer_job_and_recipient() {
        let since = Timestamp::from_second(100).unwrap();
        let message = json!({"internalDate":"100001","payload":{"headers":[
            {"name":"From","value":"Hiring <no-reply@greenhouse.io>"},
            {"name":"To","value":"ada@example.org"},
            {"name":"Subject","value":"Application verification code"}
        ]},"snippet":"For Software Engineer at ExampleCo 123456"});
        let read = |m: &Value| {
            after(m, since, |m| {
                application_message(m, "ada@example.org", "exampleco", "7777777", "Software Engineer")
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
