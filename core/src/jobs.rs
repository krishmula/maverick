//! The records of the job funnel: postings found, applications sent, and hiring posts.

use jiff::Timestamp;
use jiff::civil::{Date, DateTime};

/// Declares an enum whose variants each have one stored name.
/// `as_str` and `parse` come from the same list, so they cannot disagree.
macro_rules! stored_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum $name {
            $($variant),+
        }

        impl $name {
            pub const ALL: &[$name] = &[$($name::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self {
                    $($name::$variant => $text),+
                }
            }

            pub fn parse(text: &str) -> Option<Self> {
                match text {
                    $($text => Some($name::$variant),)+
                    _ => None,
                }
            }
        }
    };
}

stored_enum! {
    /// Where a posting is in the funnel.
    Stage {
        Found => "found",
        Duplicate => "duplicate",
        Skipped => "skipped",
        Review => "review",
        Applied => "applied",
    }
}

stored_enum! {
    /// What a posting says about sponsoring a work visa. `Unknown` when it says nothing.
    Sponsorship {
        Sponsors => "sponsors",
        NoSponsorship => "no_sponsorship",
        Unknown => "unknown",
    }
}

stored_enum! {
    ApplicationStatus {
        Pending => "pending",
        Rejected => "rejected",
    }
}

stored_enum! {
    /// How far outreach to the author of a hiring post has gone.
    Outreach {
        NotStarted => "not_started",
        Skipped => "skipped",
        Drafted => "drafted",
        Sent => "sent",
        Replied => "replied",
    }
}

stored_enum! {
    /// What an email about an application says.
    ReplyKind {
        Received => "received",
        Rejected => "rejected",
        Interview => "interview",
        Assessment => "assessment",
        TakeHome => "take_home",
        Other => "other",
    }
}

impl ReplyKind {
    /// The kind in plain words, such as `take-home`.
    pub fn name(self) -> &'static str {
        match self {
            ReplyKind::Received => "application received",
            ReplyKind::Rejected => "rejection",
            ReplyKind::Interview => "interview",
            ReplyKind::Assessment => "assessment",
            ReplyKind::TakeHome => "take-home",
            ReplyKind::Other => "not about an application",
        }
    }
}

/// A day, or a day and a time, in the user's time zone, as an email states it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum When {
    Day(Date),
    At(DateTime),
}

impl When {
    /// Reads `2026-12-01` or `2026-12-01T17:00`.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if let Ok(at) = text.parse::<DateTime>() {
            return Some(When::At(at));
        }
        text.parse::<Date>().ok().map(When::Day)
    }

    /// The form `parse` reads.
    pub fn as_text(self) -> String {
        match self {
            When::Day(day) => day.to_string(),
            When::At(at) => at.strftime("%Y-%m-%dT%H:%M").to_string(),
        }
    }

    pub fn date(self) -> Date {
        match self {
            When::Day(day) => day,
            When::At(at) => at.date(),
        }
    }
}

/// An email about an application, as Maverick read it, and the record it was matched to.
/// The Gmail message id identifies it, so each email is handled once.
#[derive(Clone, Debug, PartialEq)]
pub struct EmailReply {
    pub message_id: String,
    pub thread_id: String,
    /// The email address of the profile whose inbox holds it.
    pub account: String,
    pub received_at: Timestamp,
    pub sender: String,
    pub subject: String,
    pub kind: ReplyKind,
    pub company: Option<String>,
    pub role: Option<String>,
    /// The link of the posting it is about, when exactly one posting matched.
    pub posting: Option<String>,
    /// The tracker row of the application it is about, when one matched.
    pub sheet_row: Option<u32>,
    /// The link of the application it is about, or the one to record for the posting.
    pub application: Option<String>,
    /// The deadline the email states, such as for a take-home.
    pub deadline: Option<When>,
    /// When the interview is, if the email says.
    pub interview_at: Option<When>,
    /// What the email says, in one sentence.
    pub summary: String,
    /// True when this email is what showed the posting was applied to.
    pub newly_applied: bool,
}

impl EmailReply {
    /// The company and role, as one line for a card or a log.
    pub fn job(&self) -> String {
        match (self.role.as_deref(), self.company.as_deref()) {
            (Some(role), Some(company)) => format!("{role} at {company}"),
            (None, Some(company)) => company.to_owned(),
            (Some(role), None) => role.to_owned(),
            (None, None) => self.subject.clone(),
        }
    }
}

/// A job posting that intake found. `link` is the address as intake received it, and it identifies the posting.
#[derive(Clone, Debug, PartialEq)]
pub struct Posting {
    pub link: String,
    pub found_at: Timestamp,
    pub source: String,
    pub company: String,
    pub title: String,
    pub location: Option<String>,
    pub email_subject: Option<String>,
    pub stage: Stage,
    pub score: Option<u8>,
    pub variant: Option<String>,
    pub flags: Option<String>,
    pub notes: Option<String>,
    /// The posting's own address, when `link` is a job board's copy of it. Found while scoring.
    pub address: Option<String>,
    /// Found while scoring. `None` for a posting Maverick has not scored.
    pub sponsorship: Option<Sponsorship>,
}

/// An application that was submitted.
#[derive(Clone, Debug, PartialEq)]
pub struct Application {
    /// The row in the tracker sheet. `None` for an application Maverick recorded itself.
    pub sheet_row: Option<u32>,
    /// Company and role as one line. The sheet export can lose it, so it may be absent.
    pub role: Option<String>,
    pub link: Option<String>,
    pub applied_on: Date,
    pub status: ApplicationStatus,
    pub notes: Option<String>,
}

impl Application {
    /// An application the user just submitted through Maverick.
    pub fn submitted_today(role: &str, link: &str) -> Self {
        Self {
            sheet_row: None,
            role: Some(role.to_owned()),
            link: Some(link.to_owned()),
            // The tracker keeps its dates in Pacific time, so this does too.
            applied_on: Timestamp::now()
                .in_tz("America/Los_Angeles")
                .expect("the time zone database has Pacific time")
                .date(),
            status: ApplicationStatus::Pending,
            notes: Some("Submitted with Maverick".to_owned()),
        }
    }
}

/// A post where someone says they are hiring. `post_link` and `role` together identify it.
#[derive(Clone, Debug, PartialEq)]
pub struct HiringPost {
    pub post_link: String,
    pub role: String,
    pub found_at: Timestamp,
    pub poster: String,
    pub company: String,
    pub score: u8,
    pub variant: String,
    pub outreach: Outreach,
    pub notes: Option<String>,
}

/// The posting's own address. Links from Notify wrap it, URL-encoded, as one part of their path.
pub fn posting_address(link: &str) -> String {
    let wrapped = link
        .strip_prefix("https://links.notify.careers/CL0/")
        .and_then(|rest| rest.split('/').next());
    match wrapped {
        Some(encoded) => percent_decoded(encoded),
        None => link.to_owned(),
    }
}

pub(crate) fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escaped = (bytes[at] == b'%')
            .then(|| text.get(at + 1..at + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(byte) => {
                decoded.push(byte);
                at += 3;
            }
            None => {
                decoded.push(bytes[at]);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_notify_link_gives_the_posting_it_wraps() {
        assert_eq!(
            posting_address(
                "https://links.notify.careers/CL0/https:%2F%2Fjobs.example.com%2Fco%2F42%3Fa=b%20c/1/0111-000/x=258"
            ),
            "https://jobs.example.com/co/42?a=b c"
        );
        assert_eq!(
            posting_address("https://jobs.example.com/co/42"),
            "https://jobs.example.com/co/42"
        );
        assert_eq!(percent_decoded("100%25 %zz %4"), "100% %zz %4");
    }
}
