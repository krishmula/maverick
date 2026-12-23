//! Outreach on LinkedIn: who to reach at each company the user applies to, hiring posts worth
//! a note, and the drafts the user approves before Maverick types them. Nothing here sends.
//!
//! A check never blocks an application: "None, apply cold" is a normal verdict.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use jiff::Timestamp;
use jiff::civil::Date;
use rusqlite::{OptionalExtension as _, params};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::bridge::Bridge;
use crate::description::{self, Fetched};
use crate::email::{self, CompanyDomain, EmailRecord, EmailSource, EmailStatus};
use crate::jobs::{Application, HiringPost, Outreach, Posting, Stage, posting_address, stored_enum};
use crate::limits::Limits;
use crate::linkedin::{
    self, Connection, First, INMAIL_BODY_LIMIT, INMAIL_SUBJECT_LIMIT, InMailCost, NOTE_LIMIT, Person, Post,
    PosterCheck, Reader, Slot, Stop, Typed, company_key, company_slug, people_address, people_page,
    post_search_address, posts_page, same_company,
};
use crate::mail::{self, EmailDraft, SavedDraft};
use crate::providers::{self, Job};
use crate::resumes;
use crate::score::{self, APPLY_READY, Decision, Profile, Reading};
use crate::store::{Store, StoreError, stored};

/// The most People-page lookups one check run makes, apply-ready postings first.
pub const LOOKUP_CAP: usize = 40;
/// The most new hiring-post drafts in one Pacific day.
pub const DRAFTS_PER_DAY: usize = 40;
/// How long a saved count of no free InMail credits is believed.
const CREDITS_FRESH: jiff::SignedDuration = jiff::SignedDuration::from_hours(24);
/// The most posts one sweep reads with the model.
pub const POSTS_READ: usize = 80;
/// The most people one outreach check keeps for a posting, best first.
pub const PEOPLE_PER_POSTING: usize = 10;
/// LinkedIn content searches for hiring posts. Each one is one page load.
///
/// Every search is a hiring phrase in quotes plus plain words. LinkedIn binds `OR` looser than the
/// words around it, so `"we're hiring" backend OR infrastructure engineer` also matched every post
/// that says "infrastructure" and "engineer", hiring or not.
pub const SEARCHES: &[&str] = &[
    "\"we're hiring\" software engineer",
    "\"I'm hiring\" software engineer",
    "\"hiring for\" backend engineer",
    "\"hiring\" ML infrastructure engineer",
    "\"hiring\" \"software engineer\" \"new grad\"",
    // Searches the tracker's earlier agent ran that turned up posts the ones above missed.
    "\"hiring for\" software engineer backend infrastructure",
    "\"looking for\" ML infrastructure engineer agentic AI",
    "\"hiring for\" new grad software engineer",
    "\"hiring\" agentic AI software engineer",
    "\"hiring\" new grad software engineer 2027",
];

stored_enum! {
    /// What the outreach check found for one posting.
    Verdict {
        Connection => "connection",
        TeamMember => "team_member",
        HiringManager => "hiring_manager",
        Deferred => "deferred",
        Cold => "cold",
    }
}

impl Verdict {
    pub fn label(self) -> &'static str {
        match self {
            Self::Connection => "Connection found",
            Self::TeamMember => "Team member found",
            Self::HiringManager => "Hiring manager named",
            Self::Deferred => "People lookup deferred",
            Self::Cold => "None, apply cold",
        }
    }

    pub fn found_people(self) -> bool {
        matches!(self, Self::Connection | Self::TeamMember | Self::HiringManager)
    }
}

/// The outreach check for one posting.
#[derive(Clone, Debug, PartialEq)]
pub struct Check {
    pub posting_link: String,
    pub verdict: Verdict,
    pub team: Option<String>,
    /// Hiring managers or recruiters named by the posting, matched to LinkedIn when found.
    pub hiring_managers: Vec<Person>,
    /// People at the company, best first (team connections, team members, general company people).
    pub people: Vec<Person>,
    /// True when the company's People-page lookup was deferred (Chrome disconnected or cap reached)
    /// and should be retried once lookups are available, even if local connections were found.
    pub lookup_deferred: bool,
    pub note: Option<String>,
    pub checked_at: Timestamp,
}

impl Check {
    /// Every person the check found: hiring managers first, then team and company people.
    pub fn all_people(&self) -> impl Iterator<Item = &Person> {
        self.hiring_managers.iter().chain(&self.people)
    }

    /// The verdict as the tracker writes it, with the people named.
    pub fn summary(&self) -> String {
        let mut line = match (self.verdict, &self.team) {
            (Verdict::Deferred, Some(team)) => format!("Team named ({team}), people lookup deferred"),
            (verdict, _) => verdict.label().to_owned(),
        };
        let people: Vec<String> = self
            .all_people()
            .map(|person| {
                let mut said = person.name.clone();
                if !person.title.is_empty() {
                    let _ = write!(said, ", {}", person.title);
                }
                if let Some(degree) = &person.degree {
                    let _ = write!(said, " ({degree})");
                }
                said
            })
            .collect();
        if !people.is_empty() {
            let _ = write!(line, ": {}", people.join("; "));
        }
        line
    }
}

/// What a draft is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum About {
    /// A posting the user applies to, by its link.
    Posting(String),
    /// A hiring post, by its address.
    Post(String),
}

impl About {
    fn kind(&self) -> &'static str {
        match self {
            Self::Posting(_) => "posting",
            Self::Post(_) => "post",
        }
    }

    pub fn link(&self) -> &str {
        match self {
            Self::Posting(link) | Self::Post(link) => link,
        }
    }
}

/// A note, message, InMail, or email for one person, written for the user to approve.
#[derive(Clone, Debug, PartialEq)]
pub struct Draft {
    /// 0 until the store saves it.
    pub id: i64,
    pub about: About,
    pub person: String,
    pub headline: String,
    pub profile_url: String,
    pub slot: Slot,
    /// The InMail or email subject; `None` for a note or a message.
    pub subject: Option<String>,
    /// The note, the message, the InMail body, or the email body.
    pub text: String,
    pub status: Outreach,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    /// The recipient email address for `Slot::Email` drafts.
    pub recipient_email: Option<String>,
    /// The Gmail draft id once Maverick saves an email draft into Gmail.
    pub gmail_draft_id: Option<String>,
    /// The connected Google account holding `gmail_draft_id`.
    pub gmail_account: Option<String>,
}

fn people_json(people: &[Person]) -> String {
    serde_json::to_string(people).expect("people are plain JSON")
}

impl Store {
    /// Replaces the stored connections with a fresh export. LinkedIn's export is always complete.
    pub fn replace_connections(&mut self, connections: &[Connection]) -> Result<usize, StoreError> {
        let write = self.db.transaction()?;
        write.execute("DELETE FROM linkedin_connections", [])?;
        {
            let mut insert = write.prepare(
                "INSERT INTO linkedin_connections
                     (first_name, last_name, profile_url, email, company, position, connected_on)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for connection in connections {
                insert.execute(params![
                    connection.first_name,
                    connection.last_name,
                    connection.profile_url,
                    connection.email,
                    connection.company,
                    connection.position,
                    connection.connected_on.map(|day| day.to_string()),
                ])?;
            }
        }
        write.commit()?;
        let _ = self.sync_local_emails(Timestamp::now());
        Ok(connections.len())
    }

    pub fn connections(&self) -> Result<Vec<Connection>, StoreError> {
        let mut select = self.db.prepare(
            "SELECT first_name, last_name, profile_url, email, company, position, connected_on
             FROM linkedin_connections ORDER BY id",
        )?;
        select
            .query_map([], |row| {
                Ok(Connection {
                    first_name: row.get(0)?,
                    last_name: row.get(1)?,
                    profile_url: row.get(2)?,
                    email: row.get(3)?,
                    company: row.get(4)?,
                    position: row.get(5)?,
                    connected_on: row.get::<_, Option<String>>(6)?.and_then(|day| day.parse().ok()),
                })
            })?
            .collect()
    }

    /// Saves a check, replacing the posting's earlier one.
    pub fn save_check(&self, check: &Check) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO outreach_checks (posting_link, verdict, team, hiring_managers, people, lookup_deferred, note, checked_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (posting_link) DO UPDATE SET verdict = excluded.verdict, team = excluded.team,
                 hiring_managers = excluded.hiring_managers, people = excluded.people,
                 lookup_deferred = excluded.lookup_deferred, note = excluded.note, checked_at = excluded.checked_at",
            params![
                check.posting_link,
                check.verdict.as_str(),
                check.team,
                people_json(&check.hiring_managers),
                people_json(&check.people),
                i64::from(check.lookup_deferred),
                check.note,
                check.checked_at.to_string(),
            ],
        )?;
        Ok(())
    }

    /// The LinkedIn page address found for each company, by its reduced name.
    pub fn company_pages(&self) -> Result<std::collections::HashMap<String, String>, StoreError> {
        let mut select = self.db.prepare("SELECT company, slug FROM linkedin_company_pages")?;
        select.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?.collect()
    }

    /// Remembers the company's LinkedIn page, once a People page there showed the right company.
    pub fn save_company_page(&self, company: &str, slug: &str, at: Timestamp) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO linkedin_company_pages (company, slug, found_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (company) DO UPDATE SET slug = excluded.slug, found_at = excluded.found_at",
            params![company_key(company), slug, at.to_string()],
        )?;
        Ok(())
    }

    /// Every check, newest first.
    pub fn checks(&self) -> Result<Vec<Check>, StoreError> {
        let mut select = self.db.prepare(
            "SELECT posting_link, verdict, team, hiring_managers, people, lookup_deferred, note, checked_at
             FROM outreach_checks
             ORDER BY checked_at DESC",
        )?;
        select
            .query_map([], |row| {
                Ok(Check {
                    posting_link: row.get(0)?,
                    verdict: stored(row, 1, Verdict::parse)?,
                    team: row.get(2)?,
                    hiring_managers: stored(row, 3, |text| serde_json::from_str(text).ok())?,
                    people: stored(row, 4, |text| serde_json::from_str(text).ok())?,
                    lookup_deferred: row.get::<_, i64>(5)? != 0,
                    note: row.get(6)?,
                    checked_at: stored(row, 7, |text| text.parse().ok())?,
                })
            })?
            .collect()
    }

    /// Every hiring post, from the tracker and from Maverick's sweeps, newest first.
    pub fn hiring_posts(&self) -> Result<Vec<HiringPost>, StoreError> {
        let mut select = self.db.prepare(
            "SELECT post_link, role, found_at, poster, company, score, variant, outreach, notes
             FROM hiring_posts ORDER BY found_at DESC, id DESC",
        )?;
        select
            .query_map([], |row| {
                Ok(HiringPost {
                    post_link: row.get(0)?,
                    role: row.get(1)?,
                    found_at: stored(row, 2, |text| text.parse().ok())?,
                    poster: row.get(3)?,
                    company: row.get(4)?,
                    score: row.get(5)?,
                    variant: row.get(6)?,
                    outreach: stored(row, 7, Outreach::parse)?,
                    notes: row.get(8)?,
                })
            })?
            .collect()
    }

    /// Adds a hiring post a sweep found. A post the store already holds is left as it is.
    pub fn add_hiring_post(&self, post: &HiringPost) -> Result<bool, StoreError> {
        let added = self.db.execute(
            "INSERT INTO hiring_posts (post_link, role, found_at, poster, company, score, variant, outreach, notes)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT (post_link, role) DO NOTHING",
            params![
                post.post_link,
                post.role,
                post.found_at.to_string(),
                post.poster,
                post.company,
                post.score,
                post.variant,
                post.outreach.as_str(),
                post.notes,
            ],
        )?;
        Ok(added == 1)
    }

    /// Sets where a hiring post stands, as when the user rejects it or takes it back. Its drafts stay as they are.
    pub fn set_post_outreach(&self, post_link: &str, outreach: Outreach) -> Result<(), StoreError> {
        self.db.execute(
            "UPDATE hiring_posts SET outreach = ?2 WHERE post_link = ?1",
            params![post_link, outreach.as_str()],
        )?;
        Ok(())
    }

    /// Saves a new draft and gives its id. `None` when the person already has a draft on that channel about the same thing.
    pub fn add_draft(&self, draft: &Draft) -> Result<Option<i64>, StoreError> {
        let added = self.db.execute(
            "INSERT OR IGNORE INTO outreach_drafts
                 (about_kind, about, person, headline, profile_url, slot, text, status, created_at, updated_at,
                  subject, recipient_email, gmail_draft_id, gmail_account)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                draft.about.kind(),
                draft.about.link(),
                draft.person,
                draft.headline,
                draft.profile_url,
                draft.slot.as_str(),
                draft.text,
                draft.status.as_str(),
                draft.created_at.to_string(),
                draft.updated_at.to_string(),
                draft.subject,
                draft.recipient_email,
                draft.gmail_draft_id,
                draft.gmail_account,
            ],
        )?;
        Ok((added == 1).then(|| self.db.last_insert_rowid()))
    }

    /// Every draft, newest first.
    pub fn drafts(&self) -> Result<Vec<Draft>, StoreError> {
        let mut select = self.db.prepare(
            "SELECT id, about_kind, about, person, headline, profile_url, slot, text, status, created_at, updated_at,
                 subject, recipient_email, gmail_draft_id, gmail_account
             FROM outreach_drafts ORDER BY created_at DESC, id DESC",
        )?;
        select
            .query_map([], |row| {
                let link: String = row.get(2)?;
                Ok(Draft {
                    id: row.get(0)?,
                    about: stored(row, 1, |kind| match kind {
                        "posting" => Some(About::Posting(link.clone())),
                        "post" => Some(About::Post(link.clone())),
                        _ => None,
                    })?,
                    person: row.get(3)?,
                    headline: row.get(4)?,
                    profile_url: row.get(5)?,
                    slot: stored(row, 6, Slot::parse)?,
                    subject: row.get(11)?,
                    text: row.get(7)?,
                    status: stored(row, 8, Outreach::parse)?,
                    created_at: stored(row, 9, |text| text.parse().ok())?,
                    updated_at: stored(row, 10, |text| text.parse().ok())?,
                    recipient_email: row.get(12)?,
                    gmail_draft_id: row.get(13)?,
                    gmail_account: row.get(14)?,
                })
            })?
            .collect()
    }

    /// Records the Gmail draft created for an email draft and marks it waiting on the user's Send click.
    pub fn save_gmail_draft(
        &mut self,
        id: i64,
        gmail_draft_id: &str,
        gmail_account: &str,
        at: Timestamp,
    ) -> Result<(), StoreError> {
        let write = self.db.transaction()?;
        write.execute(
            "UPDATE outreach_drafts
             SET status = 'typed', gmail_draft_id = ?2, gmail_account = ?3, updated_at = ?4
             WHERE id = ?1",
            params![id, gmail_draft_id, gmail_account, at.to_string()],
        )?;
        let post: Option<String> = write
            .query_row(
                "SELECT about FROM outreach_drafts WHERE id = ?1 AND about_kind = 'post'",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(post) = post {
            write.execute(
                "UPDATE hiring_posts SET outreach = 'typed'
                 WHERE post_link = ?1 AND outreach NOT IN ('sent', 'replied')",
                [post],
            )?;
        }
        write.commit()
    }

    pub fn draft(&self, id: i64) -> Result<Option<Draft>, StoreError> {
        Ok(self.drafts()?.into_iter().find(|draft| draft.id == id))
    }

    /// Sets how far a draft has gone. A draft about a hiring post moves the post with it.
    pub fn set_draft_status(&mut self, id: i64, status: Outreach, at: Timestamp) -> Result<(), StoreError> {
        let write = self.db.transaction()?;
        if status == Outreach::Sent {
            // A sent InMail used a credit.
            write.execute(
                "UPDATE inmail_credits SET credits = max(credits - 1, 0)
                 WHERE EXISTS (SELECT 1 FROM outreach_drafts
                               WHERE id = ?1 AND slot = 'inmail' AND status NOT IN ('sent', 'replied'))",
                [id],
            )?;
        }
        write.execute(
            "UPDATE outreach_drafts SET status = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, status.as_str(), at.to_string()],
        )?;
        let post: Option<String> = write
            .query_row(
                "SELECT about FROM outreach_drafts WHERE id = ?1 AND about_kind = 'post'",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(post) = post {
            write.execute(
                "UPDATE hiring_posts SET outreach = ?2 WHERE post_link = ?1",
                params![post, status.as_str()],
            )?;
        }
        write.commit()
    }

    /// Puts a skipped draft, or one typed but not sent, back to waiting for approval, with its text and
    /// slot as they were. Only the draft changes: the posting's check and the hiring post stay as they
    /// are, and the draft keeps the day it was made, so it does not count against the daily cap again.
    pub fn reset_draft(&self, id: i64, at: Timestamp) -> Result<(), String> {
        let said = |error: rusqlite::Error| format!("the database failed: {error}");
        let status: Option<String> = self
            .db
            .query_row("SELECT status FROM outreach_drafts WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()
            .map_err(said)?;
        let status = status
            .and_then(|status| Outreach::parse(&status))
            .ok_or("the draft is no longer in the database")?;
        if !matches!(status, Outreach::Skipped | Outreach::Typed) {
            return Err(format!(
                "only a skipped or typed draft can be reset; this one is {}",
                status.as_str().replace('_', " ")
            ));
        }
        self.db
            .execute(
                "UPDATE outreach_drafts SET status = 'drafted', updated_at = ?2 WHERE id = ?1",
                params![id, at.to_string()],
            )
            .map_err(said)?;
        Ok(())
    }

    /// Keeps what a hiring post's page showed, so a draft can be written without loading it again.
    pub fn save_post_reading(&self, post_link: &str, post: &Post, at: Timestamp) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO post_readings (post_link, poster, poster_url, headline, degree, text, read_at, links)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (post_link) DO UPDATE SET poster = excluded.poster, poster_url = excluded.poster_url,
                 headline = excluded.headline, degree = excluded.degree, text = excluded.text,
                 read_at = excluded.read_at, links = excluded.links",
            params![
                post_link,
                post.poster,
                post.poster_url,
                post.headline,
                post.degree,
                post.text,
                at.to_string(),
                serde_json::to_string(&post.links).expect("links always serialize"),
            ],
        )?;
        Ok(())
    }

    /// What the hiring post's page showed when Maverick last read it.
    pub fn post_reading(&self, post_link: &str) -> Result<Option<Post>, StoreError> {
        Ok(self.post_readings_where(Some(post_link))?.into_values().next())
    }

    /// What each hiring post's page showed when Maverick last read it, by post link.
    pub fn post_readings(&self) -> Result<HashMap<String, Post>, StoreError> {
        self.post_readings_where(None)
    }

    fn post_readings_where(&self, post_link: Option<&str>) -> Result<HashMap<String, Post>, StoreError> {
        let mut select = self.db.prepare(
            "SELECT post_link, poster, poster_url, headline, degree, text, links FROM post_readings
             WHERE ?1 IS NULL OR post_link = ?1",
        )?;
        select
            .query_map([post_link], |row| {
                let text: String = row.get(5)?;
                let links: Vec<String> = stored(row, 6, |links| serde_json::from_str(links).ok())?;
                // A post read before links were kept still has the addresses written in its text.
                let links = if links.is_empty() {
                    linkedin::links_in_text(&text)
                } else {
                    links
                };
                Ok((
                    row.get(0)?,
                    Post {
                        poster: row.get(1)?,
                        poster_url: row.get(2)?,
                        headline: row.get(3)?,
                        degree: row.get(4)?,
                        complete: !text.ends_with('…'),
                        text,
                        links,
                    },
                ))
            })?
            .collect()
    }

    /// Keeps the people the model read in a posting's scorer note, with the note it read.
    pub fn save_scorer_people(&self, read: &ScorerPeople, at: Timestamp) -> Result<(), StoreError> {
        let people = serde_json::to_string(&read.people).expect("people always serialize");
        self.db.execute(
            "INSERT INTO scorer_people (posting_link, note, people, read_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (posting_link) DO UPDATE SET note = excluded.note, people = excluded.people,
                 read_at = excluded.read_at",
            params![read.posting_link, read.note, people, at.to_string()],
        )?;
        Ok(())
    }

    /// Every scorer note read so far.
    pub fn scorer_people(&self) -> Result<Vec<ScorerPeople>, StoreError> {
        let mut statement = self
            .db
            .prepare("SELECT posting_link, note, people FROM scorer_people")?;
        let rows = statement.query_map([], |row| {
            let people: String = row.get(2)?;
            Ok(ScorerPeople {
                posting_link: row.get(0)?,
                note: row.get(1)?,
                people: serde_json::from_str(&people).unwrap_or_default(),
            })
        })?;
        rows.collect()
    }

    /// Saves the InMail credits a LinkedIn message window said are left.
    pub fn save_inmail_credits(&self, credits: u32, at: Timestamp) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO inmail_credits (id, credits, read_at) VALUES (1, ?1, ?2)
             ON CONFLICT (id) DO UPDATE SET credits = excluded.credits, read_at = excluded.read_at",
            params![credits, at.to_string()],
        )?;
        Ok(())
    }

    /// The InMail credits no waiting draft has a claim on: the credits LinkedIn last showed, less
    /// the InMail drafts not sent yet. `None` when LinkedIn must be asked: no count is saved, or
    /// the saved count leaves none free and is over a day old, so a new month may have added some.
    pub fn free_inmail_credits(&self, now: Timestamp) -> Result<Option<u32>, StoreError> {
        let saved: Option<(u32, String)> = self
            .db
            .query_row("SELECT credits, read_at FROM inmail_credits WHERE id = 1", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        let Some((credits, read_at)) = saved else {
            return Ok(None);
        };
        let claimed: u32 = self.db.query_row(
            "SELECT count(*) FROM outreach_drafts WHERE slot = 'inmail' AND status IN ('drafted', 'typed')",
            [],
            |row| row.get(0),
        )?;
        let free = credits.saturating_sub(claimed);
        let fresh = read_at
            .parse::<Timestamp>()
            .is_ok_and(|read_at| now.duration_since(read_at) < CREDITS_FRESH);
        Ok((free > 0 || fresh).then_some(free))
    }

    /// Puts a draft in another form, such as a note rewritten as an InMail.
    pub fn set_draft_form(&self, id: i64, slot: Slot, written: &Written, at: Timestamp) -> Result<(), StoreError> {
        self.db.execute(
            "UPDATE outreach_drafts SET slot = ?2, subject = ?3, text = ?4, updated_at = ?5 WHERE id = ?1",
            params![id, slot.as_str(), written.subject, written.text, at.to_string()],
        )?;
        Ok(())
    }

    /// Replaces a draft's text with the user's edit.
    pub fn set_draft_text(&self, id: i64, text: &str, at: Timestamp) -> Result<(), StoreError> {
        self.db.execute(
            "UPDATE outreach_drafts SET text = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, text, at.to_string()],
        )?;
        Ok(())
    }
}

fn is_apply_ready(posting: &Posting) -> bool {
    posting
        .notes
        .as_deref()
        .is_some_and(|notes| notes.starts_with(APPLY_READY))
}

/// When the people kept per posting went up from 2 to `PEOPLE_PER_POSTING`.
const MORE_PEOPLE_SINCE: &str = "2026-11-25T08:00:00Z";

/// True for a check that found people while only 2 were kept, and kept 2, so the company may
/// have more. Checking it again once keeps up to `PEOPLE_PER_POSTING`.
pub fn cut_short(check: &Check) -> bool {
    let since: Timestamp = MORE_PEOPLE_SINCE.parse().expect("the time is valid");
    check.verdict.found_people() && check.people.len() == 2 && check.checked_at < since
}

/// The postings a check run looks at, in order: postings to review that have no verdict yet,
/// or whose lookup was deferred, apply-ready first, then by score; then the checks cut short at
/// the old limit of 2 people, in the same order.
pub fn to_check(postings: &[Posting], checks: &[Check]) -> Vec<Posting> {
    let settled: HashSet<&str> = checks
        .iter()
        .filter(|check| check.verdict != Verdict::Deferred && !check.lookup_deferred && !cut_short(check))
        .map(|check| check.posting_link.as_str())
        .collect();
    let again: HashSet<&str> = checks
        .iter()
        .filter(|check| cut_short(check) || check.lookup_deferred)
        .map(|check| check.posting_link.as_str())
        .collect();
    let mut due: Vec<Posting> = postings
        .iter()
        .filter(|posting| posting.stage == Stage::Review && !settled.contains(posting.link.as_str()))
        .cloned()
        .collect();
    due.sort_by_key(|posting| {
        (
            again.contains(posting.link.as_str()),
            !is_apply_ready(posting),
            Reverse(posting.score),
        )
    });
    due
}

/// What a posting says about its team and the people behind it.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct Named {
    pub team: Option<String>,
    /// The kind of work in a few words, such as "backend engineering", for a People search.
    pub function: String,
    /// Hiring managers or recruiters the posting names.
    pub people: Vec<NamedPerson>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct NamedPerson {
    pub name: String,
    pub role: String,
}

/// Up to `PEOPLE_PER_POSTING` of the user's connections at the company, those whose position mentions the team first.
pub fn connections_at(company: &str, team: Option<&str>, connections: &[Connection]) -> Vec<Person> {
    let at_company: Vec<&Connection> = connections
        .iter()
        .filter(|connection| same_company(&connection.company, company))
        .collect();
    let team_words = team.map(meaningful_words).unwrap_or_default();
    let on_team = |connection: &&Connection| {
        let position = connection.position.to_lowercase();
        team_words.iter().any(|word| position.contains(word.as_str()))
    };
    let (mut first, rest): (Vec<&Connection>, Vec<&Connection>) = at_company.into_iter().partition(on_team);
    first.extend(rest);
    first
        .into_iter()
        .take(PEOPLE_PER_POSTING)
        .map(|connection| Person {
            name: connection.name(),
            title: connection.position.clone(),
            profile_url: connection.profile_url.clone(),
            degree: Some("1st".to_owned()),
        })
        .collect()
}

/// Words that say something about a team or a job, in lower case.
fn meaningful_words(text: &str) -> Vec<String> {
    const FILLER: &[&str] = &["the", "and", "for", "team", "with", "of", "new", "grad"];
    company_key(text)
        .split(' ')
        .filter(|word| word.len() > 2 && !FILLER.contains(word))
        .map(str::to_owned)
        .collect()
}

/// Who to pick from the company's People page: a named person, or else the team or the function.
pub fn people_query(named: &Named) -> String {
    match (named.people.first(), &named.team) {
        (Some(person), _) => person.name.clone(),
        (None, Some(team)) => team.clone(),
        (None, None) if !named.function.trim().is_empty() => named.function.clone(),
        (None, None) => "software engineer".to_owned(),
    }
}

/// What a People-page lookup came back with.
#[derive(Clone, Debug, PartialEq)]
pub enum Lookup {
    Found(Vec<Person>),
    /// The page at the guessed address belongs to another company, or to none.
    WrongPage(String),
    /// The cap was reached, Chrome is not connected, or LinkedIn stopped the run.
    Deferred(String),
}

/// Words too common in titles to say which team someone is on.
const WEAK_TEAM_WORDS: &[&str] = &[
    "enterprise",
    "software",
    "engineer",
    "engineering",
    "senior",
    "staff",
    "lead",
    "early",
    "native",
    "technical",
    "general",
    "product",
    "data",
    "platform",
    "systems",
];

/// Two-letter domain words that still name a specific team when matched as a whole word.
const SHORT_TEAM_WORDS: &[&str] = &["ai", "ml", "ui", "ux", "qa", "db", "os", "vr", "ar"];

fn title_has_word(title: &str, sought: &[&str], prefix: bool) -> bool {
    let job = title.split('|').next().unwrap_or_default();
    job.to_lowercase().split(|c: char| !c.is_alphanumeric()).any(|word| {
        sought.iter().any(|sought| {
            word == *sought
                || word.strip_suffix('s') == Some(sought)
                || (prefix && sought.len() > 3 && word.starts_with(sought))
        })
    })
}

/// True when `title` (its job headline before `|`) names a specific word from `team`.
pub fn on_team(title: &str, team: &str) -> bool {
    let strong: Vec<String> = meaningful_words(team)
        .into_iter()
        .filter(|word| !WEAK_TEAM_WORDS.contains(&word.as_str()))
        .collect();
    let strong_refs: Vec<&str> = strong.iter().map(String::as_str).collect();
    if !strong_refs.is_empty() && title_has_word(title, &strong_refs, true) {
        return true;
    }
    let short: Vec<String> = company_key(team)
        .split(' ')
        .filter(|word| SHORT_TEAM_WORDS.contains(word))
        .map(str::to_owned)
        .collect();
    let short_refs: Vec<&str> = short.iter().map(String::as_str).collect();
    !short_refs.is_empty() && title_has_word(title, &short_refs, false)
}

fn person_identity(person: &Person) -> String {
    if let Some(url) = person
        .profile_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        linkedin::profile_address(url)
    } else {
        person.name.trim().to_lowercase()
    }
}

/// Who to reach for one posting, split into Hiring Manager and the three LinkedIn reach-out tiers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReachTiers {
    /// Hiring manager(s) found for this posting, if any.
    pub hiring_managers: Vec<Person>,
    /// Tier 1: People working on this team that the user is connected with (1st degree).
    pub team_connected: Vec<Person>,
    /// Tier 2: People working on this team that the user is not connected with.
    pub team_unconnected: Vec<Person>,
    /// Tier 3: General people working at the company (connected first, then not connected).
    pub company_general: Vec<Person>,
}

impl ReachTiers {
    /// Every person across Hiring Manager and the three tiers, in reach-out priority order.
    pub fn all_people(&self) -> impl Iterator<Item = &Person> {
        self.hiring_managers
            .iter()
            .chain(&self.team_connected)
            .chain(&self.team_unconnected)
            .chain(&self.company_general)
    }
}

/// Organizes a posting's hiring managers, LinkedIn connections at the company, and outreach check
/// people into Hiring Manager plus the three LinkedIn reach-out tiers.
pub fn reach_tiers(check: Option<&Check>, team: Option<&str>, company: &str, connections: &[Connection]) -> ReachTiers {
    let team = team.map(str::trim).filter(|team| !team.is_empty());
    let mut tiers = ReachTiers::default();
    let mut seen: HashSet<String> = HashSet::new();

    if let Some(check) = check {
        let managers: &[Person] = if !check.hiring_managers.is_empty() {
            &check.hiring_managers
        } else if check.verdict == Verdict::HiringManager {
            &check.people
        } else {
            &[]
        };
        for person in managers {
            if seen.insert(person_identity(person)) {
                tiers.hiring_managers.push(person.clone());
            }
        }
    }

    let mut candidates: Vec<Person> = Vec::new();
    let mut candidate_index: HashMap<String, usize> = HashMap::new();
    if !company.trim().is_empty() {
        for connection in connections
            .iter()
            .filter(|connection| same_company(&connection.company, company))
        {
            let person = Person {
                name: connection.name(),
                title: connection.position.clone(),
                profile_url: connection.profile_url.clone(),
                degree: Some("1st".to_owned()),
            };
            let key = person_identity(&person);
            if !seen.contains(&key) && !candidate_index.contains_key(&key) {
                candidate_index.insert(key, candidates.len());
                candidates.push(person);
            }
        }
    }
    if let Some(check) = check {
        let skip_legacy_hm = check.hiring_managers.is_empty() && check.verdict == Verdict::HiringManager;
        if !skip_legacy_hm {
            for person in &check.people {
                let key = person_identity(person);
                if seen.contains(&key) {
                    continue;
                }
                if let Some(&ix) = candidate_index.get(&key) {
                    if candidates[ix].profile_url.is_none() && person.profile_url.is_some() {
                        candidates[ix].profile_url = person.profile_url.clone();
                    }
                    if candidates[ix].title.is_empty() && !person.title.is_empty() {
                        candidates[ix].title = person.title.clone();
                    }
                } else {
                    candidate_index.insert(key, candidates.len());
                    candidates.push(person.clone());
                }
            }
        }
    }

    for person in candidates {
        let is_connected = person.degree.as_deref() == Some("1st");
        let is_on_team = team.is_some_and(|team| on_team(&person.title, team));
        match (is_on_team, is_connected) {
            (true, true) => tiers.team_connected.push(person),
            (true, false) => tiers.team_unconnected.push(person),
            (false, _) => tiers.company_general.push(person),
        }
    }
    tiers
        .company_general
        .sort_by_key(|person| person.degree.as_deref() != Some("1st"));
    tiers.team_connected.truncate(PEOPLE_PER_POSTING);
    tiers.team_unconnected.truncate(PEOPLE_PER_POSTING);
    tiers.company_general.truncate(PEOPLE_PER_POSTING);
    tiers
}

/// Up to `PEOPLE_PER_POSTING` people from a company's People page: the person named, or else engineers whose title
/// names the team, then other engineers, then recruiters. A title with no engineering or
/// recruiting word is never picked, whatever team it names. LinkedIn ignores a search on that page,
/// so the picking happens here, from the people it lists.
pub fn picked(query: &str, named: &Named, people: &[Person]) -> Vec<Person> {
    if let Some(wanted) = named.people.first() {
        let wanted = wanted.name.to_lowercase();
        return people
            .iter()
            .filter(|person| person.name.to_lowercase() == wanted)
            .take(1)
            .cloned()
            .collect();
    }
    picked_company(query, people)
}

/// Up to `PEOPLE_PER_POSTING` engineers and recruiters from a company's People page, with engineers
/// whose title matches `query` first, then other engineers, then recruiters.
fn picked_company(query: &str, people: &[Person]) -> Vec<Person> {
    const ENGINEERS: &[&str] = &["software", "engineer", "engineering", "sde", "swe", "developer"];
    const RECRUITERS: &[&str] = &["recruiter", "recruiting", "recruitment", "talent"];
    let rank = |person: &Person| match (
        title_has_word(&person.title, ENGINEERS, false),
        on_team(&person.title, query),
    ) {
        (true, true) => Some(0),
        (true, false) => Some(1),
        (false, _) if title_has_word(&person.title, RECRUITERS, false) => Some(2),
        (false, _) => None,
    };
    let mut ranked: Vec<(u8, &Person)> = people
        .iter()
        .filter_map(|person| rank(person).map(|rank| (rank, person)))
        .collect();
    // Stable, so people of one rank keep the page's order.
    ranked.sort_by_key(|(rank, _)| *rank);
    ranked
        .into_iter()
        .take(PEOPLE_PER_POSTING)
        .map(|(_, person)| person.clone())
        .collect()
}

/// What `settle` decided for one posting.
#[derive(Clone, Debug, PartialEq)]
pub struct Settled {
    pub verdict: Verdict,
    pub hiring_managers: Vec<Person>,
    pub people: Vec<Person>,
    pub note: Option<String>,
}

/// The verdict, hiring managers, and tiered company people from the three sources:
/// the posting, the connections, and the People page.
pub fn settle(named: &Named, linked: Vec<Person>, lookup: Option<Lookup>) -> Settled {
    let lookup_note = match &lookup {
        Some(Lookup::WrongPage(why) | Lookup::Deferred(why)) => Some(why.clone()),
        _ => None,
    };
    let raw_found = match &lookup {
        Some(Lookup::Found(found)) => found.as_slice(),
        _ => &[],
    };

    let mut hiring_managers = Vec::new();
    let mut hm_keys = HashSet::new();
    for wanted in named.people.iter().take(PEOPLE_PER_POSTING) {
        let person = linkedin::named_in(&linked, &wanted.name)
            .or_else(|| linkedin::named_in(raw_found, &wanted.name))
            .unwrap_or_else(|| Person {
                name: wanted.name.clone(),
                title: wanted.role.clone(),
                profile_url: None,
                degree: None,
            });
        hm_keys.insert(person_identity(&person));
        hiring_managers.push(person);
    }

    let team_query = named
        .team
        .as_deref()
        .filter(|team| !team.trim().is_empty())
        .or_else(|| (!named.function.trim().is_empty()).then_some(named.function.as_str()))
        .unwrap_or("software engineer");

    // Remove already-known hiring managers and local connections before applying the People-page
    // limit so known contacts never crowd out unconnected teammates on the page.
    let mut seen = hm_keys;
    let mut people = Vec::new();
    for person in &linked {
        if seen.insert(person_identity(person)) {
            people.push(person.clone());
        }
    }
    let fresh_page_people: Vec<Person> = raw_found
        .iter()
        .filter(|person| !seen.contains(&person_identity(person)))
        .cloned()
        .collect();
    for person in picked_company(team_query, &fresh_page_people) {
        if seen.insert(person_identity(&person)) {
            people.push(person);
        }
    }
    if let Some(team) = named.team.as_deref().filter(|team| !team.trim().is_empty()) {
        people.sort_by_key(|person| {
            let connected = person.degree.as_deref() == Some("1st");
            let matches_team = on_team(&person.title, team);
            match (matches_team, connected) {
                (true, true) => 0u8,
                (true, false) => 1u8,
                (false, true) => 2u8,
                (false, false) => 3u8,
            }
        });
    }
    people.truncate(PEOPLE_PER_POSTING * 2);

    let missing_hm_note = hiring_managers
        .iter()
        .find(|person| person.profile_url.is_none())
        .map(|person| format!("no LinkedIn profile link found for {}", person.name));
    let join_notes = |first: Option<String>, second: Option<String>| match (first, second) {
        (Some(one), Some(two)) => Some(format!("{one}; {two}")),
        (one, two) => one.or(two),
    };

    if !linked.is_empty() {
        return Settled {
            verdict: Verdict::Connection,
            hiring_managers,
            people,
            note: join_notes(lookup_note, missing_hm_note),
        };
    }
    if !hiring_managers.is_empty() {
        return Settled {
            verdict: Verdict::HiringManager,
            hiring_managers,
            people,
            note: join_notes(lookup_note, missing_hm_note),
        };
    }
    match lookup {
        Some(Lookup::Found(_)) if !people.is_empty() => Settled {
            verdict: Verdict::TeamMember,
            hiring_managers,
            people,
            note: None,
        },
        Some(Lookup::Found(_) | Lookup::WrongPage(_)) => Settled {
            verdict: Verdict::Cold,
            hiring_managers,
            people: Vec::new(),
            note: lookup_note,
        },
        Some(Lookup::Deferred(_)) | None => Settled {
            verdict: Verdict::Deferred,
            hiring_managers,
            people: Vec::new(),
            note: lookup_note,
        },
    }
}

const NAMED_INSTRUCTIONS: &str = "You read one job posting. Report only what the posting text says. \
team is the name of the team or group the job is on, as the posting names it, or null when it names none. \
function is the kind of work in two or three words, such as backend engineering or ML infrastructure. \
people lists every hiring manager, recruiter or team lead the posting names as a person, with their role; \
leave it empty when it names nobody. Never guess a name.";

fn named_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "team": { "type": ["string", "null"] },
            "function": { "type": "string" },
            "people": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": { "name": { "type": "string" }, "role": { "type": "string" } },
                    "required": ["name", "role"],
                    "additionalProperties": false,
                },
            },
        },
        "required": ["team", "function", "people"],
        "additionalProperties": false,
    })
}

/// Reads the posting for its team and the people it names, returning the description text alongside
/// so free local email/domain extraction can reuse it without another fetch.
async fn named_in(posting: &Posting) -> Result<(Named, String), String> {
    let address = posting
        .address
        .clone()
        .unwrap_or_else(|| posting_address(&posting.link));
    let description = match description::fetch(&address).await? {
        Fetched::Open(description) => description,
        Fetched::Closed => return Err("the posting is closed".into()),
    };
    let request = format!(
        "Company: {}\nTitle: {}\n\n{}",
        posting.company, posting.title, description.text
    );
    let reply = providers::run(Job::Scoring, NAMED_INSTRUCTIONS, request, &named_schema()).await?;
    let named = serde_json::from_value(reply)
        .map_err(|error| format!("the model's reply was not in the agreed form: {error}"))?;
    Ok((named, description.text))
}

/// What one check run did.
#[derive(Debug, Default)]
pub struct CheckRun {
    pub checked: Vec<Check>,
    pub pages_loaded: usize,
    /// Why LinkedIn lookups stopped early, when they did.
    pub stopped: Option<String>,
}

impl CheckRun {
    pub fn summary(&self) -> String {
        let found = self.checked.iter().filter(|check| check.verdict.found_people()).count();
        let deferred = self
            .checked
            .iter()
            .filter(|check| check.verdict == Verdict::Deferred)
            .count();
        let mut line = format!(
            "outreach checked for {} postings ({found} with people, {deferred} deferred, {} LinkedIn pages)",
            self.checked.len(),
            self.pages_loaded
        );
        if let Some(stopped) = &self.stopped {
            let _ = write!(line, "; LinkedIn stopped: {stopped}");
        }
        line
    }
}

/// Runs the outreach check for every posting that needs one. With no `bridge`, or once the
/// lookup cap is spent, People-page lookups are deferred to a later run.
///
/// `only` checks just the postings with those links, whatever their earlier verdicts.
pub async fn check_postings(database: &Path, bridge: Option<Arc<Bridge>>, only: &[String]) -> Result<CheckRun, String> {
    let said = |error: StoreError| format!("the database failed: {error}");
    let (due, deferred, again, connections, mut pages) = {
        let store = Store::open(database).map_err(said)?;
        let checks = store.checks().map_err(said)?;
        let postings = store.postings().map_err(said)?;
        let due = if only.is_empty() {
            to_check(&postings, &checks)
        } else {
            postings
                .into_iter()
                .filter(|posting| only.contains(&posting.link))
                .collect()
        };
        // A check cut short keeps its people until a lookup can find more, so it waits like a deferred one.
        let deferred: HashSet<String> = checks
            .iter()
            .filter(|check| check.verdict == Verdict::Deferred)
            .map(|check| check.posting_link.clone())
            .collect();
        let again: HashSet<String> = checks
            .iter()
            .filter(|check| cut_short(check) || check.lookup_deferred)
            .map(|check| check.posting_link.clone())
            .collect();
        (
            due,
            deferred,
            again,
            store.connections().map_err(said)?,
            store.company_pages().map_err(said)?,
        )
    };
    let mut run = CheckRun::default();
    let mut reader: Option<Reader> = None;
    let mut lookups = bridge.map(|bridge| (bridge, LOOKUP_CAP));
    for posting in due {
        // A deferred posting only waits for a People lookup, so without one left reading it again is wasted.
        let can_look_up = matches!(lookups, Some((_, left)) if left > 0);
        let waits = deferred.contains(&posting.link) || again.contains(&posting.link);
        if only.is_empty() && waits && !can_look_up {
            continue;
        }
        let (named, description_text, mut note) = match named_in(&posting).await {
            Ok((named, text)) => (named, Some(text), None),
            Err(error) => (Named::default(), None, Some(format!("posting not read: {error}"))),
        };
        let linked = connections_at(&posting.company, named.team.as_deref(), &connections);
        let mut discovered_website: Option<String> = None;
        let lookup = Some(match lookups.as_mut() {
            None => Lookup::Deferred("Chrome is not connected".into()),
            Some((_, 0)) => Lookup::Deferred("the run reached its cap of People lookups".into()),
            Some((bridge, left)) => {
                *left -= 1;
                let key = company_key(&posting.company);
                // Only a slug some page links is kept: a guess can land on another company of the same name.
                let (slug, linked_page) = match pages.get(&key) {
                    Some(slug) => (slug.clone(), false),
                    None => {
                        let (found_slug, website) = found_page(&posting).await;
                        discovered_website = website;
                        match found_slug {
                            Some(slug) => (slug, true),
                            None => (company_slug(&posting.company), false),
                        }
                    }
                };
                match look_up(&mut reader, bridge, &posting.company, &slug).await {
                    Ok(Lookup::Found(people)) => {
                        if linked_page {
                            Store::open(database)
                                .and_then(|store| store.save_company_page(&posting.company, &slug, Timestamp::now()))
                                .map_err(said)?;
                            pages.insert(key, slug);
                        }
                        Lookup::Found(people)
                    }
                    Ok(other) => other,
                    Err(stop) => {
                        if !matches!(stop, Stop::CapReached) {
                            // A sign-in wall or a failure ends lookups for this run.
                            run.stopped = Some(stop.to_string());
                            lookups = None;
                        }
                        Lookup::Deferred(stop.to_string())
                    }
                }
            }
        });
        let lookup_deferred = matches!(lookup, Some(Lookup::Deferred(_)));
        let settled = settle(&named, linked, lookup);
        // A retry that still could not run the People lookup keeps its earlier check.
        if again.contains(&posting.link) && (!settled.verdict.found_people() || lookup_deferred) {
            continue;
        }
        note = match (note, settled.note) {
            (Some(one), Some(two)) => Some(format!("{one}; {two}")),
            (one, two) => one.or(two),
        };
        let check = Check {
            posting_link: posting.link.clone(),
            verdict: settled.verdict,
            team: named.team.clone(),
            hiring_managers: settled.hiring_managers,
            people: settled.people,
            lookup_deferred,
            note,
            checked_at: Timestamp::now(),
        };
        let store = Store::open(database).map_err(said)?;
        store.save_check(&check).map_err(said)?;
        if let Some(domain) = discovered_website
            .as_deref()
            .and_then(email::domain_from_url)
            .or_else(|| posting.address.as_deref().and_then(email::domain_from_url))
        {
            let _ = store.save_company_domain(&CompanyDomain {
                company: posting.company.clone(),
                domain,
                pattern: None,
                found_at: check.checked_at,
            });
        }
        if let Some(text) = description_text.as_deref() {
            for person in check.all_people() {
                if let Some(found) = email::best_email_in_text(text, &person.name, &posting.company, false) {
                    let key = email::person_key(person.profile_url.as_deref(), &person.name, &posting.company);
                    let _ = store.save_person_email(&EmailRecord {
                        person_key: key,
                        email: Some(found.clone()),
                        status: EmailStatus::Verified,
                        source: EmailSource::PostingText,
                        checked_at: check.checked_at,
                    });
                    let _ = store.learn_company_from_email(&posting.company, &person.name, &found, check.checked_at);
                }
            }
        }
        run.checked.push(check);
    }
    if let Some(reader) = reader {
        run.pages_loaded = reader.loaded();
        reader.close().await;
    }
    Ok(run)
}

/// Finds the company's LinkedIn page (and any public company website) without loading LinkedIn:
/// in the page that listed the posting, in the posting's own page, or in the company website a
/// posting page names.
async fn found_page(posting: &Posting) -> (Option<String>, Option<String>) {
    let mut pages = vec![posting_address(&posting.link)];
    if let Some(address) = posting.address.clone().filter(|address| !pages.contains(address)) {
        pages.push(address);
    }
    let mut website = None;
    for address in pages {
        let Ok((_, page)) = description::get(&address).await else {
            continue;
        };
        website = website.or_else(|| linkedin::company_website_in(&page));
        if let Some(slug) = linkedin::company_pages_in(&page).into_iter().next() {
            return (Some(slug), website);
        }
    }
    let slug = match website.as_deref() {
        Some(site_url) => description::get(site_url)
            .await
            .ok()
            .and_then(|(_, site)| linkedin::company_pages_in(&site).into_iter().next()),
        None => None,
    };
    (slug, website)
}

/// Loads the company's People page at `slug`, opening the reader on the first lookup of the run.
async fn look_up(reader: &mut Option<Reader>, bridge: &Arc<Bridge>, company: &str, slug: &str) -> Result<Lookup, Stop> {
    if reader.is_none() {
        *reader = Some(Reader::open(bridge.clone(), LOOKUP_CAP).await?);
    }
    let reader = reader.as_mut().expect("the reader was just opened");
    let html = reader.load(&people_address(slug), First::Nothing).await?;
    let page = people_page(&html);
    match page.company {
        Some(name) if same_company(&name, company) => Ok(Lookup::Found(page.people)),
        Some(name) => Ok(Lookup::WrongPage(format!(
            "linkedin.com/company/{slug} is {name}, not {company}"
        ))),
        None => Ok(Lookup::WrongPage(format!(
            "no company page at linkedin.com/company/{slug}"
        ))),
    }
}

/// What the model read in a hiring post.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct PostReading {
    pub hiring: bool,
    pub role: String,
    pub company: String,
    pub software_engineering: bool,
    pub senior_only: bool,
    #[serde(flatten)]
    pub fit: Reading,
}

/// Why a post gets no draft, or `None` when it is worth one. The scoring rules apply as for a posting.
pub fn post_skip(reading: &PostReading, limits: Limits) -> Option<String> {
    if !reading.hiring {
        return Some("not a hiring post".into());
    }
    if !reading.software_engineering {
        return Some("not a software engineering role".into());
    }
    if reading.senior_only {
        return Some("senior roles only".into());
    }
    match score::decide(&reading.fit, limits).0 {
        Decision::Skip(reason) => Some(reason),
        Decision::Review | Decision::ApplyReady => None,
    }
}

const POST_INSTRUCTIONS: &str = " This time the posting is a LinkedIn post written by a person. \
hiring is true only when the post announces an open role at a company. \
role is the role's title as the post names it; when it names several, the one that fits the applicant best. \
company is the company that is hiring, from the post, or from the author's headline when the post does not say. \
software_engineering is true for software engineering roles, including backend, infrastructure, ML infrastructure \
and agentic AI work; it is false for sales, design, data analysis, research science and other roles. \
senior_only is true when every role in the post is at senior, staff, principal, lead or manager level.";

fn post_schema() -> Value {
    let mut schema = score::reading_schema();
    let properties = schema["properties"]
        .as_object_mut()
        .expect("the reading schema has properties");
    for (name, kind) in [
        ("hiring", "boolean"),
        ("role", "string"),
        ("company", "string"),
        ("software_engineering", "boolean"),
        ("senior_only", "boolean"),
    ] {
        properties.insert(name.into(), json!({ "type": kind }));
    }
    let required = schema["required"]
        .as_array_mut()
        .expect("the reading schema lists its fields");
    for name in ["hiring", "role", "company", "software_engineering", "senior_only"] {
        required.push(json!(name));
    }
    schema
}

fn profile_text(profile: &Profile) -> String {
    let mut text = String::from("The applicant's resume:\n");
    for line in &profile.background {
        let _ = writeln!(text, "{line}");
    }
    text.push_str("\nFacts about the applicant:\n");
    for fact in &profile.facts {
        let _ = writeln!(text, "- {fact}");
    }
    text
}

async fn read_post(post: &Post, profile: &Profile) -> Result<PostReading, String> {
    let mut request = profile_text(profile);
    request.push_str("\nThe jobs the applicant is looking for:\n");
    for line in &profile.target {
        let _ = writeln!(request, "- {line}");
    }
    let _ = write!(
        request,
        "\nThe post, by {} ({}):\n{}\n",
        post.poster, post.headline, post.text
    );
    let instructions = format!("{}{POST_INSTRUCTIONS}", score::INSTRUCTIONS);
    let reply = providers::run(Job::Scoring, &instructions, request, &post_schema()).await?;
    serde_json::from_value(reply).map_err(|error| format!("the model's reply was not in the agreed form: {error}"))
}

/// Makes a draft safe to type, or says why it cannot be used. Dashes that read as machine-written
/// become hyphens; a connection note must fit LinkedIn's limit; a placeholder means a missing fact.
pub fn check_draft(text: &str, slot: Slot) -> Result<String, String> {
    let mut text = text.trim().to_owned();
    for dash in ['\u{2014}', '\u{2013}'] {
        text = text.replace(&format!(" {dash} "), " - ").replace(dash, " - ");
    }
    let text = text
        .lines()
        .map(|line| {
            line.split(' ')
                .filter(|word| !word.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() {
        return Err("the draft is empty".into());
    }
    if text.contains(['[', ']', '{', '}']) {
        return Err("the draft has a placeholder in brackets, so a fact is missing".into());
    }
    let length = text.chars().count();
    match slot {
        Slot::Note if length > NOTE_LIMIT => Err(format!(
            "the note has {length} characters; a connection note takes at most {NOTE_LIMIT}"
        )),
        Slot::InMail if length > INMAIL_BODY_LIMIT => Err(format!(
            "the InMail has {length} characters; LinkedIn takes at most {INMAIL_BODY_LIMIT}"
        )),
        _ => Ok(text),
    }
}

/// Makes an InMail subject safe to type: one line, no machine dashes, within the limit.
pub fn check_subject(subject: &str) -> Result<String, String> {
    let subject = check_draft(subject, Slot::Message)?.replace('\n', " ");
    let length = subject.chars().count();
    if length > INMAIL_SUBJECT_LIMIT {
        return Err(format!(
            "the subject has {length} characters; keep it to {INMAIL_SUBJECT_LIMIT}"
        ));
    }
    Ok(subject)
}

/// What the model wrote: the text, and a subject for an InMail.
#[derive(Clone, Debug, PartialEq)]
pub struct Written {
    pub subject: Option<String>,
    pub text: String,
}

/// Checks a whole draft for its slot. An InMail or email needs a subject; nothing else has one.
pub fn check_written(subject: Option<&str>, text: &str, slot: Slot) -> Result<Written, String> {
    let text = check_draft(text, slot)?;
    let subject = match (slot, subject.map(str::trim).filter(|subject| !subject.is_empty())) {
        (Slot::InMail | Slot::Email, Some(subject)) => Some(check_subject(subject)?),
        (Slot::InMail, None) => return Err("the InMail has no subject".into()),
        (Slot::Email, None) => return Err("the email has no subject".into()),
        _ => None,
    };
    Ok(Written { subject, text })
}

const EMAIL_DRAFT_INSTRUCTIONS: &str = "You draft one short cold outreach email from the applicant to one person, \
for the applicant to review in Gmail and send. Write in the first person, as the applicant, plainly and specifically. \
Refer to the exact role, team or post it is about. \
Every claim about the applicant must match the resume or the facts exactly: \
the same titles, employers, dates and projects, with nothing inflated. \
Never invent experience, skills, dates, numbers, links or email addresses, \
and never describe work the resume does not list as built work. \
Never use em dashes or en dashes; use commas, hyphens or separate sentences. \
No placeholders and no bullet lists. Put the email subject line in subject, and never repeat the subject in text. \
When messages the applicant wrote are given, match their direct, plain voice and greeting/sign-off style. \
Copy nothing about the person or role from example messages. \
The applicant's rules for a message come before these instructions where they differ. \
Say the applicant applied only when told they have. \
If the resume and the facts lack something the email needs, text is null and missing says what is missing.";

const DRAFT_INSTRUCTIONS: &str = "You draft one short LinkedIn message from the applicant to one person, \
for the applicant to approve and send. Write in the first person, as the applicant, plainly and specifically. \
Refer to the exact role, team or post it is about. \
Every claim about the applicant must match the resume or the facts exactly: \
the same titles, employers, dates and projects, with nothing inflated. \
Never invent experience, skills, dates, numbers, links or email addresses, \
and never describe work the resume does not list as built work. \
Never use em dashes or en dashes; use commas, hyphens or separate sentences. \
No placeholders and no bullet lists. Put no subject line in the text: \
an InMail's subject goes in subject, and anything else has subject null. \
When messages the applicant wrote are given, write as they do: the same greeting and sign-off, \
the same length and line breaks, the same plain wording. Reuse their own sentence for a fact when it fits, \
but pick the work that fits this role, not the work the examples happen to repeat. \
Those messages are also a source of facts about the applicant. Copy nothing about the person or the role from them. \
The applicant's rules for a message come before these instructions where they differ. \
Say the applicant applied only when told they have. \
If the resume and the facts lack something the message needs, text is null and missing says what is missing.";

fn draft_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "subject": { "type": ["string", "null"] },
            "text": { "type": ["string", "null"] },
            "missing": { "type": ["string", "null"] },
        },
        "required": ["subject", "text", "missing"],
        "additionalProperties": false,
    })
}

/// Who a draft is for and what it is about, as the model reads it.
pub struct Ask<'a> {
    pub slot: Slot,
    pub person: &'a str,
    pub headline: &'a str,
    pub context: String,
}

/// What the model is told about the form of a draft in `slot`.
pub fn form_of(slot: Slot) -> String {
    match slot {
        Slot::Note => format!(
            "This is a connection request note: at most {} characters, two or three sentences, no attachment.",
            NOTE_LIMIT - 20
        ),
        Slot::Message => "This is a direct message to a connection: 40 to 90 words. \
                          It may say the resume is attached."
            .to_owned(),
        Slot::InMail => format!(
            "This is a LinkedIn InMail to someone outside the applicant's network: a subject of at most \
             {INMAIL_SUBJECT_LIMIT} characters that names the role, and a body of 50 to 100 words. \
             It may say the resume is attached."
        ),
        Slot::Email => format!(
            "This is a direct outreach email: a concise subject of at most {INMAIL_SUBJECT_LIMIT} characters \
             that names the role, and a plain-text email body of 60 to 130 words. \
             It may mention that the resume is attached."
        ),
    }
}

/// Asks the model for a draft and checks it. A draft that fails the check is asked for once more.
pub async fn write_draft(profile: &Profile, ask: &Ask<'_>) -> Result<Written, String> {
    let form = form_of(ask.slot);
    let mut request = profile_text(profile);
    request.push_str(&profile.voice.told(ask.slot));
    let _ = write!(
        request,
        "\n{form}\nIt goes to {} ({}).\n\n{}\n",
        ask.person, ask.headline, ask.context
    );
    let instructions = if ask.slot == Slot::Email {
        EMAIL_DRAFT_INSTRUCTIONS
    } else {
        DRAFT_INSTRUCTIONS
    };
    let mut problem = None;
    for _ in 0..2 {
        let asked = match &problem {
            Some(problem) => format!("{request}\nThe last draft could not be used: {problem}. Fix that.\n"),
            None => request.clone(),
        };
        let reply = providers::run(Job::Forms, instructions, asked, &draft_schema()).await?;
        let text = match (reply["text"].as_str(), reply["missing"].as_str()) {
            (Some(text), _) if !text.trim().is_empty() => text.to_owned(),
            (_, Some(missing)) => return Err(format!("missing to draft: {missing}")),
            _ => return Err("the model wrote no draft".into()),
        };
        match check_written(reply["subject"].as_str(), &text, ask.slot) {
            Ok(written) => return Ok(written),
            Err(why) => problem = Some(why),
        }
    }
    Err(problem.unwrap_or_default())
}

/// The day in Pacific time, which the daily cap counts by.
/// The draft each person was last messaged with, about anything, by `linkedin::profile_address`.
/// A person counts as messaged once a draft to them was typed into LinkedIn, sent or replied to,
/// so Maverick never messages one person twice, however many postings name them.
pub fn messaged(drafts: &[Draft]) -> HashMap<String, &Draft> {
    let mut messaged: HashMap<String, &Draft> = HashMap::new();
    for draft in drafts {
        if draft.slot == Slot::Email || draft.profile_url.trim().is_empty() {
            continue;
        }
        if !matches!(draft.status, Outreach::Typed | Outreach::Sent | Outreach::Replied) {
            continue;
        }
        let key = linkedin::profile_address(&draft.profile_url);
        if messaged
            .get(&key)
            .is_none_or(|before| before.updated_at < draft.updated_at)
        {
            messaged.insert(key, draft);
        }
    }
    messaged
}

/// Why no message goes to someone already messaged.
pub fn messaged_before(draft: &Draft) -> String {
    format!(
        "You already messaged {} on {}. Maverick messages each person once.",
        draft.person,
        pacific_day(draft.updated_at).strftime("%b %-d")
    )
}

/// The draft the person at `profile_url` was messaged with, other than the draft `except`.
fn messaged_with(database: &Path, profile_url: &str, except: Option<i64>) -> Result<Option<Draft>, String> {
    let drafts = Store::open(database)
        .and_then(|store| store.drafts())
        .map_err(|error| format!("the database failed: {error}"))?;
    let others: Vec<Draft> = drafts.into_iter().filter(|draft| Some(draft.id) != except).collect();
    Ok(messaged(&others)
        .get(&linkedin::profile_address(profile_url))
        .map(|&draft| draft.clone()))
}

pub fn pacific_day(at: Timestamp) -> Date {
    at.in_tz("America/Los_Angeles")
        .expect("the time zone database has Pacific time")
        .date()
}

/// How many hiring-post drafts were made on the Pacific day of `now`.
pub fn drafted_today(drafts: &[Draft], now: Timestamp) -> usize {
    let today = pacific_day(now);
    drafts
        .iter()
        .filter(|draft| matches!(draft.about, About::Post(_)) && pacific_day(draft.created_at) == today)
        .count()
}

/// A poster and role reduced so the same post under another LinkedIn id still matches.
pub fn poster_role_key(poster: &str, role: &str) -> String {
    format!("{}|{}", company_key(poster), company_key(role))
}

/// What one sweep did.
#[derive(Debug, Default)]
pub struct SweepRun {
    pub found: usize,
    pub read: usize,
    pub skipped: usize,
    /// Posts rejected because their author does not clearly work at the hiring company.
    pub elsewhere: usize,
    /// Posts worth a note that got none, such as when the daily cap was spent.
    pub flagged: usize,
    pub drafted: usize,
    pub pages_loaded: usize,
    pub stopped: Option<String>,
}

impl SweepRun {
    pub fn summary(&self) -> String {
        let mut line = format!(
            "hiring posts: {} found, {} read, {} skipped, {} posted from outside the company, {} flagged, \
             {} drafted ({} LinkedIn pages)",
            self.found, self.read, self.skipped, self.elsewhere, self.flagged, self.drafted, self.pages_loaded
        );
        if let Some(stopped) = &self.stopped {
            let _ = write!(line, "; LinkedIn stopped: {stopped}");
        }
        line
    }
}

/// Searches LinkedIn for hiring posts from the past day, reads each new one in full, and drafts
/// a note for each post worth one, up to the daily cap. Nothing is typed or sent.
pub async fn sweep(database: &Path, profile: &Profile, bridge: Arc<Bridge>) -> Result<SweepRun, String> {
    let said = |error: StoreError| format!("the database failed: {error}");
    let mut run = SweepRun::default();
    let mut reader = Reader::open(bridge, SEARCHES.len())
        .await
        .map_err(|stop| stop.to_string())?;
    let mut posts: Vec<Post> = Vec::new();
    for search in SEARCHES {
        match reader.load(&post_search_address(search), First::ScrollForPosts).await {
            Ok(html) => {
                for post in posts_page(&html) {
                    if !posts.iter().any(|seen| seen.link() == post.link()) {
                        posts.push(post);
                    }
                }
            }
            Err(stop) => {
                run.stopped = Some(stop.to_string());
                break;
            }
        }
    }
    run.pages_loaded = reader.loaded();
    reader.close().await;
    run.found = posts.len();

    let (known_links, mut known_pairs, mut drafted) = {
        let store = Store::open(database).map_err(said)?;
        let known = store.hiring_posts().map_err(said)?;
        let links: HashSet<String> = known.iter().map(|post| post.post_link.clone()).collect();
        let pairs: HashSet<String> = known
            .iter()
            .map(|post| poster_role_key(&post.poster, &post.role))
            .collect();
        (
            links,
            pairs,
            drafted_today(&store.drafts().map_err(said)?, Timestamp::now()),
        )
    };
    let fresh = posts.into_iter().filter(|post| {
        // A page's post has no one to write to, and a cut-short post cannot be judged.
        post.complete && post.poster_url.is_some() && !known_links.contains(&post.link())
    });
    for post in fresh.take(POSTS_READ) {
        let Ok(reading) = read_post(&post, profile).await else {
            continue;
        };
        run.read += 1;
        let pair = poster_role_key(&post.poster, &reading.role);
        if !known_pairs.insert(pair) {
            continue;
        }
        let mut kept = HiringPost {
            post_link: post.link(),
            role: reading.role.clone(),
            found_at: Timestamp::now(),
            poster: post.poster.clone(),
            company: reading.company.clone(),
            score: reading.fit.score,
            variant: reading.fit.variant.clone(),
            outreach: Outreach::NotStarted,
            notes: None,
        };
        let skip = post_skip(&reading, profile.limits);
        let draft = if let Some(reason) = &skip {
            run.skipped += 1;
            kept.outreach = Outreach::Skipped;
            kept.notes = Some(format!("Skipped - {reason}"));
            None
        } else if let Some(flag) = poster_flag(&post, &reading.company) {
            // The Posts tab lists only posts by someone at the hiring company. The user can restore one.
            run.elsewhere += 1;
            kept.outreach = Outreach::Skipped;
            kept.notes = Some(flag);
            None
        } else if let Some(before) = messaged_with(database, post.poster_url.as_deref().unwrap_or_default(), None)? {
            run.flagged += 1;
            kept.notes = Some(format!("Not drafted: {}", messaged_before(&before)));
            None
        } else if drafted >= DRAFTS_PER_DAY {
            run.flagged += 1;
            kept.notes = Some(format!(
                "Not drafted: the cap of {DRAFTS_PER_DAY} drafts a day was reached"
            ));
            None
        } else {
            let slot = Slot::to_reach(post.degree.as_deref(), inmail_credit_is_free(database));
            let ask = Ask {
                slot,
                person: &post.poster,
                headline: &post.headline,
                context: post_context(database, &reading.role, &reading.company, &post.text),
            };
            let written = match profile.for_message(database, &About::Post(kept.post_link.clone())) {
                Ok(profile) => write_draft(&profile, &ask).await,
                Err(why) => Err(why),
            };
            match written {
                Ok(written) => {
                    drafted += 1;
                    run.drafted += 1;
                    kept.outreach = Outreach::Drafted;
                    kept.notes = Some(format!(
                        "{}, {}: {}",
                        reading.fit.score, reading.fit.variant, reading.fit.reason
                    ));
                    let now = Timestamp::now();
                    Some(Draft {
                        id: 0,
                        about: About::Post(post.link()),
                        person: post.poster.clone(),
                        headline: post.headline.clone(),
                        profile_url: post.poster_url.clone().expect("posts without an author were left out"),
                        slot,
                        subject: written.subject,
                        text: written.text,
                        status: Outreach::Drafted,
                        created_at: now,
                        updated_at: now,
                        recipient_email: None,
                        gmail_draft_id: None,
                        gmail_account: None,
                    })
                }
                Err(why) => {
                    run.flagged += 1;
                    kept.notes = Some(format!("Not drafted: {why}"));
                    None
                }
            }
        };
        let store = Store::open(database).map_err(said)?;
        store.add_hiring_post(&kept).map_err(said)?;
        // Kept so the user can read the post in the Posts tab and ask for a draft later without
        // another page load.
        store
            .save_post_reading(&kept.post_link, &post, kept.found_at)
            .map_err(said)?;
        if let Some(draft) = draft {
            store.add_draft(&draft).map_err(said)?;
        }
    }
    let _ = Store::open(database).and_then(|store| store.sync_local_emails(Timestamp::now()));
    Ok(run)
}

/// The flag for a post whose author does not clearly work at the hiring company. No draft goes out for it.
fn poster_flag(post: &Post, company: &str) -> Option<String> {
    match linkedin::poster_check(&post.headline, company) {
        PosterCheck::WorksThere => None,
        PosterCheck::Elsewhere => Some(format!(
            "Poster check failed: the headline ({}) names another employer than {company}",
            post.headline
        )),
        PosterCheck::Unclear => Some(format!(
            "Poster check unclear: the headline ({}) names no employer",
            post.headline
        )),
    }
}

/// What the model is told a draft to a post's author is about.
fn post_context(database: &Path, role: &str, company: &str, text: &str) -> String {
    let applications = Store::open(database)
        .and_then(|store| store.applications())
        .unwrap_or_default();
    let applied = applied_line(&applications, company);
    format!("It is about this LinkedIn post, for the {role} role at {company}:\n{text}\n\n{applied}")
}

/// What the model is told about whether the user applied. The tracker names a company and a role
/// on one line, so the model judges whether an application there is for this role.
fn applied_line(applications: &[Application], company: &str) -> String {
    let company = company.trim().to_lowercase();
    let there: Vec<_> = applications
        .iter()
        .filter_map(|application| application.role.as_deref())
        .filter(|role| company.chars().count() >= 3 && role.to_lowercase().contains(&company))
        .collect();
    if there.is_empty() {
        return "The applicant has not applied to this role, so the message must not say they applied.".into();
    }
    format!(
        "The applicant has applied to these roles at the company: {}. \
         Say they applied only if one of them is this role.",
        there.join("; ")
    )
}

/// Writes a draft to a post's author in `slot` and keeps nothing: for reading how drafts come out.
/// The post must be one Maverick has already read, so LinkedIn is not opened.
pub async fn try_draft(database: &Path, profile: &Profile, post_link: &str, slot: Slot) -> Result<Written, String> {
    let said = |error: StoreError| format!("the database failed: {error}");
    let (found, post) = {
        let store = Store::open(database).map_err(said)?;
        let found = store
            .hiring_posts()
            .map_err(said)?
            .into_iter()
            .find(|post| post.post_link == post_link)
            .ok_or("no such post in the database")?;
        let post = store
            .post_reading(post_link)
            .map_err(said)?
            .ok_or("Maverick has not read this post, so there is nothing to draft from")?;
        (found, post)
    };
    let ask = Ask {
        slot,
        person: &post.poster,
        headline: &post.headline,
        context: post_context(database, &found.role, &found.company, &post.text),
    };
    write_draft(
        &profile.for_message(database, &About::Post(post_link.to_owned()))?,
        &ask,
    )
    .await
}

/// True when the saved count says an InMail credit is free. When LinkedIn would have to be asked,
/// this is false, so the draft is a connection note.
fn inmail_credit_is_free(database: &Path) -> bool {
    Store::open(database)
        .and_then(|store| store.free_inmail_credits(Timestamp::now()))
        .is_ok_and(|free| free.is_some_and(|free| free > 0))
}

/// Why no draft can be written from a post's link alone, or `None` when Maverick can read the post.
pub fn post_without_a_page(post_link: &str) -> Option<&'static str> {
    post_link.contains("/search/results/").then_some(
        "The tracker links this post to a search page, not to the post, so Maverick cannot tell who posted it.",
    )
}

/// A draft the user asked for, and why it is a connection note when an InMail was not ruled out.
#[derive(Debug)]
pub struct PostDraft {
    pub draft: Draft,
    pub credits_unread: Option<String>,
}

/// A LinkedIn tab that opens only when something has to be read there.
struct LazyReader {
    bridge: Option<Arc<Bridge>>,
    reader: Option<Reader>,
}

impl LazyReader {
    async fn get(&mut self) -> Result<&mut Reader, String> {
        if self.reader.is_none() {
            let bridge = self
                .bridge
                .clone()
                .ok_or("Chrome is not connected, so LinkedIn could not be read")?;
            // One page for the post and one for the poster's message window.
            self.reader = Some(Reader::open(bridge, 2).await.map_err(|stop| stop.to_string())?);
        }
        Ok(self.reader.as_mut().expect("the reader was just opened"))
    }

    async fn close(self) {
        if let Some(reader) = self.reader {
            reader.close().await;
        }
    }
}

/// The post behind a hiring post's link, read in LinkedIn unless the store holds it, and whether
/// an InMail credit is free for its author.
async fn post_and_credit(
    database: &Path,
    post_link: &str,
    linkedin: &mut LazyReader,
) -> Result<(Post, bool, Option<String>), String> {
    let said = |error: StoreError| format!("the database failed: {error}");
    let now = Timestamp::now();
    let (kept, free) = {
        let store = Store::open(database).map_err(said)?;
        (
            store.post_reading(post_link).map_err(said)?,
            store.free_inmail_credits(now).map_err(said)?,
        )
    };
    let post = match kept {
        Some(post) => post,
        None => {
            if let Some(why) = post_without_a_page(post_link) {
                return Err(why.to_owned());
            }
            let html = linkedin
                .get()
                .await?
                .load(post_link, First::OpenPosts)
                .await
                .map_err(|stop| stop.to_string())?;
            let mut posts = posts_page(&html).into_iter();
            // A post Maverick's own sweep found is linked by its author's activity page.
            let post = if post_link.contains("#post-") {
                posts
                    .find(|post| post.link() == post_link)
                    .ok_or("the post is no longer on its author's activity page")?
            } else {
                posts
                    .next()
                    .ok_or("LinkedIn showed no post at that address; it may be deleted")?
            };
            Store::open(database)
                .and_then(|store| store.save_post_reading(post_link, &post, now))
                .map_err(said)?;
            post
        }
    };
    let Some(profile_url) = &post.poster_url else {
        return Err("a company page posted this, so there is no person to write to".into());
    };
    if post.degree.as_deref() == Some("1st") {
        return Ok((post, false, None));
    }
    if let Some(free) = free {
        return Ok((post, free > 0, None));
    }
    let read = match linkedin.get().await {
        Ok(reader) => reader.inmail_cost(profile_url).await.map_err(|stop| stop.to_string()),
        Err(why) => Err(why),
    };
    match read {
        // This person takes an InMail without a credit.
        Ok(Some(InMailCost::Free)) => Ok((post, true, None)),
        Ok(Some(InMailCost::Credit { left })) => {
            let free = Store::open(database)
                .and_then(|store| {
                    store.save_inmail_credits(left, now)?;
                    store.free_inmail_credits(now)
                })
                .map_err(said)?;
            Ok((post, free.is_some_and(|free| free > 0), None))
        }
        Ok(None) => Ok((
            post,
            false,
            Some("the message window said nothing about InMail credits".into()),
        )),
        Err(why) => Ok((post, false, Some(why))),
    }
}

/// Drafts a message to a hiring post's author because the user asked for one: an InMail while a
/// credit is free, a connection note otherwise, and a message when the author is a connection.
/// The poster check and the daily cap, which hold the sweep back, do not apply.
pub async fn draft_for_post(
    database: &Path,
    profile: &Profile,
    bridge: Option<Arc<Bridge>>,
    post_link: &str,
) -> Result<PostDraft, String> {
    let said = |error: StoreError| format!("the database failed: {error}");
    let about = About::Post(post_link.to_owned());
    let found = {
        let store = Store::open(database).map_err(said)?;
        if store
            .drafts()
            .map_err(said)?
            .iter()
            .any(|draft| draft.slot != Slot::Email && draft.about == about)
        {
            return Err("this post already has a draft".into());
        }
        store
            .hiring_posts()
            .map_err(said)?
            .into_iter()
            .find(|post| post.post_link == post_link)
            .ok_or("the post is no longer in the database")?
    };
    let mut linkedin = LazyReader { bridge, reader: None };
    let read = post_and_credit(database, post_link, &mut linkedin).await;
    linkedin.close().await;
    let (post, credit, credits_unread) = read?;
    if let Some(before) = messaged_with(database, post.poster_url.as_deref().unwrap_or_default(), None)? {
        return Err(messaged_before(&before));
    }
    let slot = Slot::to_reach(post.degree.as_deref(), credit);
    let ask = Ask {
        slot,
        person: &post.poster,
        headline: &post.headline,
        context: post_context(database, &found.role, &found.company, &post.text),
    };
    let written = write_draft(&profile.for_message(database, &about)?, &ask).await?;
    let now = Timestamp::now();
    let mut draft = Draft {
        id: 0,
        about,
        person: post.poster.clone(),
        headline: post.headline.clone(),
        profile_url: post.poster_url.clone().expect("a post without an author was refused"),
        slot,
        subject: written.subject,
        text: written.text,
        status: Outreach::Drafted,
        created_at: now,
        updated_at: now,
        recipient_email: None,
        gmail_draft_id: None,
        gmail_account: None,
    };
    let mut store = Store::open(database).map_err(said)?;
    draft.id = store
        .add_draft(&draft)
        .map_err(said)?
        .ok_or_else(|| format!("{} already has a draft about this post", draft.person))?;
    // The post moves to drafted with its draft.
    store.set_draft_status(draft.id, Outreach::Drafted, now).map_err(said)?;
    Ok(PostDraft { draft, credits_unread })
}

/// The link to a LinkedIn post the user pasted, without the tracking query LinkedIn's share
/// button adds, or why it is not one.
pub fn pasted_post_link(text: &str) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("Paste a LinkedIn post's link first.".into());
    }
    let link = text.split(['?', '#']).next().unwrap_or_default().trim_end_matches('/');
    let path = link
        .strip_prefix("https://www.linkedin.com")
        .or_else(|| link.strip_prefix("https://linkedin.com"))
        .ok_or("That is not a LinkedIn link. Copy the post's link from LinkedIn and paste it here.")?;
    if !(path.starts_with("/posts/") || path.starts_with("/feed/update/")) {
        return Err("That LinkedIn link is not a post. Use the post's own link (… → Copy link to post).".into());
    }
    Ok(format!("https://www.linkedin.com{path}/"))
}

/// What adding a post by its link came to.
#[derive(Debug)]
pub enum Added {
    New(HiringPost),
    /// Maverick already held the post, as it stands now.
    Known(HiringPost),
}

/// Adds a hiring post the user found and pasted: reads it in LinkedIn, has the model read who is
/// hiring for what, and keeps it with no draft. The sweep's rules, which skip a post or hold back
/// its draft, only leave a note, since the user chose this post.
pub async fn add_post(
    database: &Path,
    profile: &Profile,
    bridge: Option<Arc<Bridge>>,
    pasted: &str,
) -> Result<Added, String> {
    let said = |error: StoreError| format!("the database failed: {error}");
    let link = pasted_post_link(pasted)?;
    let known = |link: &str| -> Result<Option<HiringPost>, String> {
        let store = Store::open(database).map_err(said)?;
        Ok(store
            .hiring_posts()
            .map_err(said)?
            .into_iter()
            .find(|post| post.post_link == link))
    };
    if let Some(post) = known(&link)? {
        return Ok(Added::Known(post));
    }
    let bridge = bridge.ok_or("Chrome is not connected, so the post could not be read.")?;
    let mut reader = Reader::open(bridge, 1).await.map_err(|stop| stop.to_string())?;
    let html = reader
        .load(&link, First::OpenPosts)
        .await
        .map_err(|stop| stop.to_string());
    reader.close().await;
    let post = posts_page(&html?)
        .into_iter()
        .next()
        .ok_or("LinkedIn showed no post at that link; it may be deleted or need you signed in.")?;
    // The sweep keeps the posts it finds under their author's activity page.
    if let Some(post) = known(&post.link())? {
        return Ok(Added::Known(post));
    }
    let reading = read_post(&post, profile).await?;
    let mut notes = vec!["Added by you".to_owned()];
    if let Some(reason) = post_skip(&reading, profile.limits) {
        notes.push(format!("the sweep would skip it: {reason}"));
    }
    if post.poster_url.is_none() {
        notes.push("a company page posted it, so there is no person to write to".into());
    } else if let Some(flag) = poster_flag(&post, &reading.company) {
        notes.push(flag);
    }
    let now = Timestamp::now();
    let kept = HiringPost {
        post_link: link,
        role: reading.role,
        found_at: now,
        poster: post.poster.clone(),
        company: reading.company,
        score: reading.fit.score,
        variant: reading.fit.variant,
        outreach: Outreach::NotStarted,
        notes: Some(notes.join("; ")),
    };
    let store = Store::open(database).map_err(said)?;
    store.add_hiring_post(&kept).map_err(said)?;
    store.save_post_reading(&kept.post_link, &post, now).map_err(said)?;
    let _ = store.sync_local_emails(now);
    Ok(Added::New(kept))
}

/// Drafts a note to one person shown on a posting's outreach section, by their profile address.
/// Looks in the posting's outreach check (hiring managers and company people) first, then falls
/// back to local LinkedIn connections so connected people can be drafted to even before a check runs.
pub async fn draft_for_check(
    database: &Path,
    profile: &Profile,
    posting_link: &str,
    person_profile: &str,
) -> Result<Draft, String> {
    let said = |error: StoreError| format!("the database failed: {error}");
    let target = linkedin::profile_address(person_profile);
    let (person, team) = {
        let store = Store::open(database).map_err(said)?;
        let check = store
            .checks()
            .map_err(said)?
            .into_iter()
            .find(|check| check.posting_link == posting_link);
        let team = check.as_ref().and_then(|check| check.team.clone());
        let from_check = check.as_ref().and_then(|check| {
            check
                .all_people()
                .find(|person| {
                    person
                        .profile_url
                        .as_deref()
                        .is_some_and(|url| linkedin::profile_address(url) == target)
                })
                .cloned()
        });
        let person = match from_check {
            Some(person) => person,
            None => store
                .connections()
                .map_err(said)?
                .into_iter()
                .find(|connection| {
                    connection
                        .profile_url
                        .as_deref()
                        .is_some_and(|url| linkedin::profile_address(url) == target)
                })
                .map(|connection| Person {
                    name: connection.name(),
                    title: connection.position,
                    profile_url: connection.profile_url,
                    degree: Some("1st".to_owned()),
                })
                .ok_or("that person is no longer in the posting's outreach list")?,
        };
        (person, team)
    };
    draft_to(database, profile, posting_link, &person, team.as_deref()).await
}

/// Drafts a note about the posting at `posting_link` to `person`, who must have a profile address.
async fn draft_to(
    database: &Path,
    profile: &Profile,
    posting_link: &str,
    person: &Person,
    team: Option<&str>,
) -> Result<Draft, String> {
    let said = |error: StoreError| format!("the database failed: {error}");
    let profile_url = person
        .profile_url
        .clone()
        .ok_or_else(|| format!("no LinkedIn profile is known for {}", person.name))?;
    if let Some(before) = messaged_with(database, &profile_url, None)? {
        return Err(messaged_before(&before));
    }
    let posting = Store::open(database)
        .map_err(said)?
        .postings()
        .map_err(said)?
        .into_iter()
        .find(|posting| posting.link == posting_link)
        .ok_or("the posting is no longer in the database")?;
    let profile = &profile.for_message(database, &About::Posting(posting.link.clone()))?;
    let slot = Slot::to_reach(person.degree.as_deref(), inmail_credit_is_free(database));
    let team = team.map(|team| format!(" on the {team} team")).unwrap_or_default();
    let ask = Ask {
        slot,
        person: &person.name,
        headline: &person.title,
        context: format!(
            "The applicant is applying to the {} role{team} at {}. {} works there as {}.",
            posting.title, posting.company, person.name, person.title
        ),
    };
    let written = write_draft(profile, &ask).await?;
    let now = Timestamp::now();
    let mut draft = Draft {
        id: 0,
        about: About::Posting(posting.link.clone()),
        person: person.name.clone(),
        headline: person.title.clone(),
        profile_url,
        slot,
        subject: written.subject,
        text: written.text,
        status: Outreach::Drafted,
        created_at: now,
        updated_at: now,
        recipient_email: None,
        gmail_draft_id: None,
        gmail_account: None,
    };
    let store = Store::open(database).map_err(said)?;
    draft.id = match store.add_draft(&draft).map_err(said)? {
        Some(id) => id,
        None => return Err(format!("{} already has a draft about this posting", person.name)),
    };
    Ok(draft)
}

/// The people a posting's scorer note names, as the model read them from `note`.
#[derive(Clone, Debug, PartialEq)]
pub struct ScorerPeople {
    pub posting_link: String,
    /// The note as it was read. A changed note is read again.
    pub note: String,
    pub people: Vec<Person>,
}

const SCORER_INSTRUCTIONS: &str = "You read a note that says whom an applicant could reach at a company \
about one job posting. List each person the note names who works at that company. name is the name as \
the note writes it. title is their job title as the note writes it, or an empty string. profile_url is the \
LinkedIn profile link the note writes for them, or null when it writes none. degree is 1st when the note \
says they are the applicant's own connection, 2nd or 3rd+ when the note says so, or null. Leave out \
people the note says work at another company, and return an empty list when the note names nobody. \
Never guess a name or a link.";

fn scorer_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "people": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string" },
                        "title": { "type": "string" },
                        "profile_url": { "type": ["string", "null"] },
                        "degree": { "type": ["string", "null"], "enum": ["1st", "2nd", "3rd+", null] },
                    },
                    "required": ["name", "title", "profile_url", "degree"],
                    "additionalProperties": false,
                },
            },
        },
        "required": ["people"],
        "additionalProperties": false,
    })
}

/// The people in a posting's scorer note. A note read before is not read again; a new or changed
/// one is read by the model and kept.
pub async fn scorer_people(database: &Path, posting_link: &str, note: &str) -> Result<Vec<Person>, String> {
    let said = |error: StoreError| format!("the database failed: {error}");
    let kept = Store::open(database)
        .map_err(said)?
        .scorer_people()
        .map_err(said)?
        .into_iter()
        .find(|read| read.posting_link == posting_link && read.note == note);
    if let Some(kept) = kept {
        return Ok(kept.people);
    }
    #[derive(Deserialize)]
    struct Reply {
        people: Vec<Person>,
    }
    // "None — apply cold" names nobody, so the model is not asked.
    let people = if note.trim_start().to_lowercase().starts_with("none") {
        Vec::new()
    } else {
        let reply = providers::run(Job::Scoring, SCORER_INSTRUCTIONS, note.to_owned(), &scorer_schema()).await?;
        let reply: Reply = serde_json::from_value(reply)
            .map_err(|error| format!("the model's reply was not in the agreed form: {error}"))?;
        tidied(reply.people)
    };
    let read = ScorerPeople {
        posting_link: posting_link.to_owned(),
        note: note.to_owned(),
        people: people.clone(),
    };
    Store::open(database)
        .and_then(|store| store.save_scorer_people(&read, Timestamp::now()))
        .map_err(said)?;
    Ok(people)
}

/// The people with profile links in one form, without the same person twice.
fn tidied(people: Vec<Person>) -> Vec<Person> {
    let mut kept: Vec<Person> = Vec::new();
    for mut person in people {
        person.name = person.name.trim().to_owned();
        person.profile_url = person
            .profile_url
            .filter(|link| link.contains("/in/"))
            .map(|link| linkedin::profile_address(&link));
        if !person.name.is_empty() && !kept.iter().any(|seen| seen.name == person.name) {
            kept.push(person);
        }
    }
    kept
}

/// Drafts a note to a person the posting's scorer note names, by their name. A person the note
/// gives no profile link for is first looked up on LinkedIn by name and company, one page load,
/// and the link found is kept.
pub async fn draft_for_scorer(
    database: &Path,
    profile: &Profile,
    bridge: Option<Arc<Bridge>>,
    posting_link: &str,
    name: &str,
) -> Result<Draft, String> {
    let said = |error: StoreError| format!("the database failed: {error}");
    let (mut read, posting) = {
        let store = Store::open(database).map_err(said)?;
        let read = store
            .scorer_people()
            .map_err(said)?
            .into_iter()
            .find(|read| read.posting_link == posting_link)
            .ok_or("the scorer note has not been read yet")?;
        let posting = store
            .postings()
            .map_err(said)?
            .into_iter()
            .find(|posting| posting.link == posting_link)
            .ok_or("the posting is no longer in the database")?;
        (read, posting)
    };
    let at = read
        .people
        .iter()
        .position(|person| person.name == name)
        .ok_or_else(|| format!("{name} is no longer in the scorer note"))?;
    if read.people[at].profile_url.is_none() {
        let bridge =
            bridge.ok_or_else(|| format!("Chrome is not connected, so {name}'s profile cannot be looked up"))?;
        let found = find_profile(bridge, name, &posting.company).await?;
        read.people[at].profile_url = found.profile_url;
        if read.people[at].degree.is_none() {
            read.people[at].degree = found.degree;
        }
        if read.people[at].title.is_empty() {
            read.people[at].title = found.title;
        }
        Store::open(database)
            .and_then(|store| store.save_scorer_people(&read, Timestamp::now()))
            .map_err(said)?;
    }
    draft_to(database, profile, posting_link, &read.people[at], None).await
}

/// Finds one person's profile with a LinkedIn people search for their name and company: one page load.
async fn find_profile(bridge: Arc<Bridge>, name: &str, company: &str) -> Result<Person, String> {
    let mut reader = Reader::open(bridge, 1).await.map_err(|stop| stop.to_string())?;
    let loaded = reader
        .load(
            &linkedin::people_search_address(&format!("{name} {company}")),
            First::Nothing,
        )
        .await;
    reader.close().await;
    let html = loaded.map_err(|stop| stop.to_string())?;
    linkedin::named_in(&people_page(&html).people, name)
        .ok_or_else(|| format!("LinkedIn's people search for {name} at {company} showed no one by that name"))
}

/// Rewrites a waiting draft to someone outside the network in the other form: a note becomes an
/// InMail and back. The model keeps to the earlier draft's facts and the resume.
pub async fn redraft(database: &Path, profile: &Profile, id: i64) -> Result<Draft, String> {
    let said = |error: StoreError| format!("the database failed: {error}");
    let store = Store::open(database).map_err(said)?;
    let mut draft = store
        .draft(id)
        .map_err(said)?
        .ok_or("the draft is no longer in the database")?;
    if draft.status != Outreach::Drafted {
        return Err("only a draft still waiting for approval can change its form".into());
    }
    let slot = draft
        .slot
        .switched()
        .ok_or("a message to a connection has no other form")?;
    let about = match &draft.about {
        About::Posting(link) => store
            .postings()
            .map_err(said)?
            .into_iter()
            .find(|posting| &posting.link == link)
            .map(|posting| format!("the {} role at {}", posting.title, posting.company)),
        About::Post(link) => store
            .hiring_posts()
            .map_err(said)?
            .into_iter()
            .find(|post| &post.post_link == link)
            .map(|post| {
                format!(
                    "the {} role at {}, which {} posted about",
                    post.role, post.company, draft.person
                )
            }),
    }
    .ok_or("what the draft is about is no longer in the database")?;
    let ask = Ask {
        slot,
        person: &draft.person,
        headline: &draft.headline,
        context: redraft_context(&about, &draft),
    };
    let profile = profile.for_message(database, &draft.about)?;
    let written = write_draft(&profile, &ask).await?;
    let now = Timestamp::now();
    store.set_draft_form(id, slot, &written, now).map_err(said)?;
    draft.slot = slot;
    draft.subject = written.subject;
    draft.text = written.text;
    draft.updated_at = now;
    Ok(draft)
}

/// What the model reads when it rewrites `draft` in another form.
pub fn redraft_context(about: &str, draft: &Draft) -> String {
    format!(
        "The applicant is reaching out about {about}. An earlier draft in another form said:\n{}\n\
         Keep to its facts and add none the resume and the facts do not hold.",
        draft.text
    )
}

/// Types an approved draft into LinkedIn in the user's Chrome and marks it typed. A message or an
/// InMail gets the resume an application to its posting sends attached, or the default for a hiring
/// post. `answers_resume` is the answers file's resume; with none, nothing is attached. The user
/// clicks Send.
pub async fn type_approved(
    database: &Path,
    bridge: Arc<Bridge>,
    id: i64,
    answers_resume: Option<&Path>,
) -> Result<Typed, String> {
    let said = |error: StoreError| format!("the database failed: {error}");
    let draft = Store::open(database)
        .and_then(|store| store.draft(id))
        .map_err(said)?
        .ok_or("the draft is no longer in the database")?;
    let resume = answers_resume
        .map(|answers_resume| resumes::file_for_message(database, &draft.about, answers_resume))
        .transpose()?;
    let resume = resume.as_deref();
    if let Some(before) = messaged_with(database, &draft.profile_url, Some(draft.id))? {
        return Err(messaged_before(&before));
    }
    let written = check_written(draft.subject.as_deref(), &draft.text, draft.slot)?;
    let typed = linkedin::type_draft(
        bridge,
        &draft.profile_url,
        draft.slot,
        written.subject.as_deref(),
        &written.text,
        resume,
    )
    .await?;
    let now = Timestamp::now();
    Store::open(database)
        .and_then(|mut store| {
            if let Some(credits) = typed.credits {
                store.save_inmail_credits(credits, now)?;
            }
            store.set_draft_status(id, Outreach::Typed, now)
        })
        .map_err(said)?;
    Ok(typed)
}

/// Who an email draft is for and what posting or hiring post it is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmailDraftTarget {
    pub about: About,
    pub person: String,
    pub headline: String,
    pub profile_url: Option<String>,
    pub recipient_email: String,
    pub team: Option<String>,
}

/// Writes an outreach email draft in the user's voice and stores it for review before saving to Gmail.
pub async fn draft_email(database: &Path, profile: &Profile, target: &EmailDraftTarget) -> Result<Draft, String> {
    let said = |error: StoreError| format!("the database failed: {error}");
    let recipient = target.recipient_email.trim().to_ascii_lowercase();
    if !email::is_valid_email(&recipient) {
        return Err(format!("{:?} is not a valid email address", target.recipient_email));
    }
    let (context, headline) = {
        let store = Store::open(database).map_err(said)?;
        if store.drafts().map_err(said)?.iter().any(|draft| {
            draft.slot == Slot::Email
                && draft.about == target.about
                && draft.recipient_email.as_deref() == Some(recipient.as_str())
        }) {
            return Err(format!("{} already has an email draft for this", target.person));
        }
        match &target.about {
            About::Posting(link) => {
                let posting = store
                    .postings()
                    .map_err(said)?
                    .into_iter()
                    .find(|posting| &posting.link == link)
                    .ok_or("the posting is no longer in the database")?;
                let applications = store.applications().unwrap_or_default();
                let applied = applied_line(&applications, &posting.company);
                let team = target
                    .team
                    .as_deref()
                    .map(|team| format!(" on the {team} team"))
                    .unwrap_or_default();
                let role_note = if target.headline.trim().is_empty() {
                    String::new()
                } else {
                    format!(" {} works there as {}.", target.person, target.headline)
                };
                (
                    format!(
                        "The applicant is reaching out about the {} role{team} at {}.{role_note}\n\n{applied}",
                        posting.title, posting.company
                    ),
                    target.headline.clone(),
                )
            }
            About::Post(link) => {
                let found = store
                    .hiring_posts()
                    .map_err(said)?
                    .into_iter()
                    .find(|post| &post.post_link == link)
                    .ok_or("the post is no longer in the database")?;
                let reading = store.post_reading(link).map_err(said)?;
                let headline = if !target.headline.trim().is_empty() {
                    target.headline.clone()
                } else {
                    reading.as_ref().map(|post| post.headline.clone()).unwrap_or_default()
                };
                let text = reading
                    .as_ref()
                    .map(|post| post.text.as_str())
                    .unwrap_or("Hiring post on LinkedIn.");
                (post_context(database, &found.role, &found.company, text), headline)
            }
        }
    };
    let ask = Ask {
        slot: Slot::Email,
        person: &target.person,
        headline: &headline,
        context,
    };
    let written = write_draft(&profile.for_message(database, &target.about)?, &ask).await?;
    let now = Timestamp::now();
    let mut draft = Draft {
        id: 0,
        about: target.about.clone(),
        person: target.person.clone(),
        headline,
        profile_url: target
            .profile_url
            .as_deref()
            .filter(|url| !url.trim().is_empty())
            .map(linkedin::profile_address)
            .unwrap_or_default(),
        slot: Slot::Email,
        subject: written.subject,
        text: written.text,
        status: Outreach::Drafted,
        created_at: now,
        updated_at: now,
        recipient_email: Some(recipient),
        gmail_draft_id: None,
        gmail_account: None,
    };
    let mut store = Store::open(database).map_err(said)?;
    draft.id = store
        .add_draft(&draft)
        .map_err(said)?
        .ok_or_else(|| format!("{} already has an email draft for this", target.person))?;
    if matches!(draft.about, About::Post(_)) {
        store.set_draft_status(draft.id, Outreach::Drafted, now).map_err(said)?;
    }
    Ok(draft)
}

/// Creates a real Gmail draft (with the matching resume PDF attached) for an approved `Slot::Email`
/// draft, and marks it waiting in Gmail Drafts for the user to review and click Send.
pub async fn save_to_gmail(database: &Path, id: i64, answers_resume: Option<&Path>) -> Result<SavedDraft, String> {
    let said = |error: StoreError| format!("the database failed: {error}");
    let draft = Store::open(database)
        .and_then(|store| store.draft(id))
        .map_err(said)?
        .ok_or("the draft is no longer in the database")?;
    if draft.slot != Slot::Email {
        return Err("only an email draft can be saved to Gmail".into());
    }
    let to = draft
        .recipient_email
        .as_deref()
        .filter(|email| email::is_valid_email(email))
        .ok_or("this email draft has no valid recipient address")?;
    let written = check_written(draft.subject.as_deref(), &draft.text, Slot::Email)?;
    let subject = written.subject.as_deref().ok_or("the email has no subject")?;
    let resume = answers_resume
        .map(|answers_resume| resumes::file_for_message(database, &draft.about, answers_resume))
        .transpose()?;
    let saved = mail::create_draft(&EmailDraft {
        to,
        subject,
        body: &written.text,
        attachment: resume.as_deref(),
    })
    .await?;
    let now = Timestamp::now();
    Store::open(database)
        .and_then(|mut store| store.save_gmail_draft(id, &saved.id, &saved.account, now))
        .map_err(said)?;
    Ok(saved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::Sponsorship;

    fn posting(link: &str, score: u8, notes: &str) -> Posting {
        Posting {
            link: link.into(),
            found_at: "2026-11-22T17:00:00Z".parse().unwrap(),
            source: "Simplify".into(),
            company: "Example Co".into(),
            title: "Backend Engineer".into(),
            location: None,
            email_subject: None,
            stage: Stage::Review,
            score: Some(score),
            variant: Some("Backend/Infra".into()),
            flags: None,
            notes: Some(notes.into()),
            address: None,
            sponsorship: None,
        }
    }

    fn connection(first: &str, company: &str, position: &str) -> Connection {
        Connection {
            first_name: first.into(),
            last_name: "Sample".into(),
            profile_url: Some(format!("https://www.linkedin.com/in/{}-sample/", first.to_lowercase())),
            email: None,
            company: company.into(),
            position: position.into(),
            connected_on: None,
        }
    }

    fn check(link: &str, verdict: Verdict) -> Check {
        Check {
            posting_link: link.into(),
            verdict,
            team: None,
            hiring_managers: Vec::new(),
            people: Vec::new(),
            lookup_deferred: false,
            note: None,
            checked_at: "2026-11-22T18:00:00Z".parse().unwrap(),
        }
    }

    #[test]
    fn a_scorer_note_read_before_is_not_read_again_and_links_keep_one_form() {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let people = tidied(vec![
            Person {
                name: " Ann Named ".into(),
                title: "SWE".into(),
                profile_url: Some("linkedin.com/in/ann-named?trk=x".into()),
                degree: Some("2nd".into()),
            },
            Person {
                name: "Ann Named".into(),
                title: String::new(),
                profile_url: None,
                degree: None,
            },
            Person {
                name: "Cy Nolink".into(),
                title: "Recruiter".into(),
                profile_url: Some("not a profile".into()),
                degree: None,
            },
        ]);
        assert_eq!(
            people
                .iter()
                .map(|person| (person.name.as_str(), person.profile_url.as_deref()))
                .collect::<Vec<_>>(),
            [
                ("Ann Named", Some("https://www.linkedin.com/in/ann-named/")),
                ("Cy Nolink", None)
            ]
        );
        let read = ScorerPeople {
            posting_link: "https://simplify.jobs/p/1".into(),
            note: "Team member found — Ann Named".into(),
            people,
        };
        Store::open(&database)
            .unwrap()
            .save_scorer_people(&read, Timestamp::now())
            .unwrap();
        // The same note comes back from the store; reading it again would need the model.
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let kept = runtime
            .block_on(scorer_people(&database, &read.posting_link, &read.note))
            .unwrap();
        assert_eq!(kept, read.people);
    }

    #[test]
    fn apply_ready_postings_are_checked_first_and_settled_ones_are_not_checked_again() {
        let postings = [
            posting("a", 70, "Review - 70"),
            posting("b", 90, &format!("{APPLY_READY} 90")),
            posting("c", 80, &format!("{APPLY_READY} 80")),
            posting("d", 72, "Review - 72"),
            posting("e", 88, "Review - 88"),
            Posting {
                stage: Stage::Skipped,
                ..posting("f", 40, "Skipped - 40")
            },
        ];
        let checks = [check("e", Verdict::Cold), check("d", Verdict::Deferred)];
        let order: Vec<String> = to_check(&postings, &checks)
            .into_iter()
            .map(|posting| posting.link)
            .collect();
        assert_eq!(order, ["b", "c", "d", "a"]);

        // A check that kept 2 people under the old limit is checked again once, after the new ones.
        let at = |time: &str| time.parse::<Timestamp>().unwrap();
        let two = vec![person("Bo", "Engineer"), person("Cy", "Engineer")];
        let found = |link: &str, people: Vec<Person>, checked_at: &str| Check {
            verdict: Verdict::TeamMember,
            people,
            checked_at: at(checked_at),
            ..check(link, Verdict::TeamMember)
        };
        let checks = [
            found("e", two.clone(), "2026-11-24T12:00:00Z"),
            found("b", vec![person("Bo", "Engineer")], "2026-11-24T12:00:00Z"),
            found("c", two, "2026-11-26T12:00:00Z"),
        ];
        let order: Vec<String> = to_check(&postings, &checks)
            .into_iter()
            .map(|posting| posting.link)
            .collect();
        assert_eq!(order, ["d", "a", "e"]);
    }

    #[test]
    fn connections_at_the_company_count_and_the_team_comes_first() {
        let connections = [
            connection("Ada", "Example Co", "Recruiter"),
            connection("Bo", "Other LLC", "Storage Engineer"),
            connection("Cy", "Example Co, Inc.", "Software Engineer, Storage"),
            connection("Di", "Example", "Product Manager"),
        ];
        let found = connections_at("Example Co", Some("Storage team"), &connections);
        let names: Vec<&str> = found.iter().map(|person| person.name.as_str()).collect();
        assert_eq!(names, ["Cy Sample", "Ada Sample", "Di Sample"]);
        assert_eq!(found[0].degree.as_deref(), Some("1st"));
        assert!(connections_at("Nowhere Inc", None, &connections).is_empty());
    }

    fn person(name: &str, title: &str) -> Person {
        Person {
            name: name.into(),
            title: title.into(),
            profile_url: Some(format!("https://www.linkedin.com/in/{}/", name.to_lowercase())),
            degree: Some("2nd".into()),
        }
    }

    #[test]
    fn the_verdict_follows_the_order_connection_then_named_then_team() {
        let named = Named {
            team: Some("Storage".into()),
            function: "backend engineering".into(),
            people: Vec::new(),
        };
        let linked = vec![person("Ada", "Engineer")];
        assert_eq!(settle(&named, linked.clone(), None).verdict, Verdict::Connection);

        let found = Lookup::Found(vec![person("Bo", "Storage Engineer")]);
        let settled = settle(&named, Vec::new(), Some(found));
        assert_eq!((settled.verdict, settled.people.len()), (Verdict::TeamMember, 1));

        let settled = settle(&named, Vec::new(), Some(Lookup::Found(Vec::new())));
        assert_eq!(
            (settled.verdict, settled.people.len(), settled.note),
            (Verdict::Cold, 0, None)
        );

        let deferred = Lookup::Deferred("the run reached its cap of People lookups".into());
        let settled = settle(&named, Vec::new(), Some(deferred));
        assert_eq!(settled.verdict, Verdict::Deferred);
        assert!(settled.note.unwrap().contains("cap"));

        let wrong = Lookup::WrongPage("no company page at linkedin.com/company/example-co".into());
        assert_eq!(settle(&named, Vec::new(), Some(wrong)).verdict, Verdict::Cold);

        let manager = Named {
            people: vec![NamedPerson {
                name: "Cy Lead".into(),
                role: "Engineering Manager".into(),
            }],
            ..named
        };
        let settled = settle(&manager, Vec::new(), Some(Lookup::Found(Vec::new())));
        assert_eq!(settled.verdict, Verdict::HiringManager);
        assert_eq!(settled.hiring_managers[0].title, "Engineering Manager");
        assert_eq!(settled.hiring_managers[0].profile_url, None);
        assert_eq!(
            settled.note.as_deref(),
            Some("no LinkedIn profile link found for Cy Lead")
        );
        assert_eq!(people_query(&manager), "Cy Lead");
    }

    #[test]
    fn settle_and_reach_tiers_separate_hiring_manager_and_three_linkedin_tiers() {
        let named = Named {
            team: Some("Payments".into()),
            function: "backend engineering".into(),
            people: vec![NamedPerson {
                name: "Pat Manager".into(),
                role: "Engineering Manager".into(),
            }],
        };
        let connections = [
            connection("Ada", "Example Co", "Senior Payments Engineer"),
            connection("Ben", "Example Co", "Staff Infrastructure Engineer"),
        ];
        let linked = connections_at("Example Co", named.team.as_deref(), &connections);
        let page_people = vec![
            person("Pat Manager", "Engineering Manager, Payments"),
            person("Cara", "Software Engineer, Payments"),
            person("Dan", "Software Engineer, Search"),
            person("Eve", "Technical Recruiter"),
            Person {
                name: "Ada Sample".into(),
                title: "Senior Payments Engineer".into(),
                profile_url: Some("https://www.linkedin.com/in/ada-sample/".into()),
                degree: Some("1st".into()),
            },
        ];
        let settled = settle(&named, linked, Some(Lookup::Found(page_people)));
        assert_eq!(settled.verdict, Verdict::Connection);
        assert_eq!(settled.hiring_managers.len(), 1);
        assert_eq!(settled.hiring_managers[0].name, "Pat Manager");
        assert!(settled.hiring_managers[0].profile_url.is_some());

        let saved = Check {
            posting_link: "https://example.com/jobs/1".into(),
            verdict: settled.verdict,
            team: named.team.clone(),
            hiring_managers: settled.hiring_managers,
            people: settled.people,
            lookup_deferred: false,
            note: settled.note,
            checked_at: "2026-11-22T18:00:00Z".parse().unwrap(),
        };
        let tiers = reach_tiers(Some(&saved), saved.team.as_deref(), "Example Co", &connections);
        fn names(list: &[Person]) -> Vec<&str> {
            list.iter().map(|p| p.name.as_str()).collect()
        }
        assert_eq!(names(&tiers.hiring_managers), ["Pat Manager"]);
        assert_eq!(names(&tiers.team_connected), ["Ada Sample"]);
        assert_eq!(names(&tiers.team_unconnected), ["Cara"]);
        assert_eq!(names(&tiers.company_general), ["Ben Sample", "Dan", "Eve"]);

        let unclear = reach_tiers(Some(&saved), None, "Example Co", &connections);
        assert_eq!(names(&unclear.hiring_managers), ["Pat Manager"]);
        assert!(unclear.team_connected.is_empty());
        assert!(unclear.team_unconnected.is_empty());
        assert_eq!(
            names(&unclear.company_general),
            ["Ada Sample", "Ben Sample", "Cara", "Dan", "Eve"]
        );

        let legacy = Check {
            posting_link: "https://example.com/jobs/2".into(),
            verdict: Verdict::HiringManager,
            team: None,
            hiring_managers: Vec::new(),
            people: vec![person("Pat Manager", "Engineering Manager")],
            lookup_deferred: false,
            note: None,
            checked_at: "2026-11-22T18:00:00Z".parse().unwrap(),
        };
        let legacy_tiers = reach_tiers(Some(&legacy), None, "Example Co", &[]);
        assert_eq!(names(&legacy_tiers.hiring_managers), ["Pat Manager"]);
        assert!(legacy_tiers.company_general.is_empty());
    }

    #[test]
    fn a_people_search_keeps_titles_that_fit_or_the_person_named() {
        let results = [
            person("Ada", "Account Executive"),
            person("Bo", "Software Engineer, Search"),
            person("Cy", "Storage Platform Lead"),
            person("Di", "Recruiting Partner"),
            person("Ed", "Senior Engineer, Storage"),
        ];
        let named = Named {
            team: Some("Storage".into()),
            ..Named::default()
        };
        let names = |query: &str, named: &Named, people: &[Person]| -> Vec<String> {
            picked(query, named, people)
                .into_iter()
                .map(|person| person.name)
                .collect()
        };
        // An engineer on the team first, then another engineer, then a recruiter; Cy names the team
        // but is no engineer, and Ada is neither.
        assert_eq!(names("Storage", &named, &results), ["Ed", "Bo", "Di"]);
        // A weak team word picks no one by itself, "swe" is not "Sweden" and "Engineered" is no engineer.
        let others = [
            person("Ed", "Senior Analyst, Enterprise Cybersecurity"),
            person("Ha", "Supply Chain Analyst at Example Co | MS Systems Engineering"),
            person("Fa", "Sales Lead, Sweden"),
            person("Jo", "Ads, Engineered | Marketing at Example Co"),
            person("Di", "Recruiting Partner"),
            person("Gi", "SWE II"),
        ];
        let enterprise = Named {
            team: Some("Enterprise AI".into()),
            ..Named::default()
        };
        assert_eq!(names("Enterprise AI", &enterprise, &others), ["Gi", "Di"]);
        assert!(names("Enterprise AI", &enterprise, &others[..4]).is_empty());
        let manager = Named {
            people: vec![NamedPerson {
                name: "di".into(),
                role: "Recruiter".into(),
            }],
            ..Named::default()
        };
        assert_eq!(picked("di", &manager, &results)[0].name, "Di");
    }

    #[test]
    fn the_summary_names_the_people_and_a_deferred_team() {
        let mut found = check("a", Verdict::TeamMember);
        found.people = vec![person("Bo", "Storage Engineer")];
        assert_eq!(found.summary(), "Team member found: Bo, Storage Engineer (2nd)");
        let mut deferred = check("b", Verdict::Deferred);
        deferred.team = Some("Storage".into());
        assert_eq!(deferred.summary(), "Team named (Storage), people lookup deferred");
        assert_eq!(check("c", Verdict::Cold).summary(), "None, apply cold");
    }

    fn reading(score: u8) -> PostReading {
        PostReading {
            hiring: true,
            role: "Backend Engineer, New Grad".into(),
            company: "Example Co".into(),
            software_engineering: true,
            senior_only: false,
            fit: Reading {
                score,
                variant: "Backend/Infra".into(),
                reason: "Go services".into(),
                sponsorship: Sponsorship::Unknown,
                citizenship_required: false,
                min_years: None,
                primarily_frontend: false,
                us_location: true,
                advisory: Vec::new(),
                requirements: Vec::new(),
                work: Vec::new(),
            },
        }
    }

    #[test]
    fn posts_follow_the_scoring_rules_and_the_post_rules() {
        assert_eq!(post_skip(&reading(80), Limits::default()), None);
        assert_eq!(post_skip(&reading(65), Limits::default()), None);
        assert!(post_skip(&reading(55), Limits::default()).unwrap().starts_with("55"));
        let gated = PostReading {
            fit: Reading {
                citizenship_required: true,
                ..reading(90).fit
            },
            ..reading(90)
        };
        assert_eq!(
            post_skip(&gated, Limits::default()).unwrap(),
            "US citizenship or clearance required"
        );
        let senior = PostReading {
            senior_only: true,
            ..reading(90)
        };
        assert_eq!(post_skip(&senior, Limits::default()).unwrap(), "senior roles only");
        let sales = PostReading {
            software_engineering: false,
            ..reading(90)
        };
        assert_eq!(
            post_skip(&sales, Limits::default()).unwrap(),
            "not a software engineering role"
        );
        let schema = post_schema();
        assert!(schema["required"].as_array().unwrap().contains(&json!("senior_only")));
        assert!(
            schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("citizenship_required"))
        );
    }

    #[test]
    fn a_draft_loses_its_dashes_and_a_note_keeps_to_the_limit() {
        assert_eq!(
            check_draft("  Hi Sam \u{2014} I saw your post.\u{2013}Thanks ", Slot::Note).unwrap(),
            "Hi Sam - I saw your post. - Thanks"
        );
        let long = "word ".repeat(70);
        assert!(check_draft(&long, Slot::Note).unwrap_err().contains("at most 300"));
        assert!(check_draft(&long, Slot::Message).is_ok());
        assert!(check_draft("Hi [Name], hello", Slot::Message).is_err());
        assert!(check_draft("   ", Slot::Message).is_err());
    }

    #[test]
    fn the_daily_cap_counts_post_drafts_by_the_pacific_day() {
        let draft = |about: About, at: &str| Draft {
            id: 1,
            about,
            person: "Sam Poster".into(),
            headline: String::new(),
            profile_url: "https://www.linkedin.com/in/sam/".into(),
            slot: Slot::Note,
            subject: None,
            text: "Hi".into(),
            status: Outreach::Drafted,
            created_at: at.parse().unwrap(),
            updated_at: at.parse().unwrap(),
            recipient_email: None,
            gmail_draft_id: None,
            gmail_account: None,
        };
        let post = || About::Post("https://www.linkedin.com/feed/update/urn:li:activity:1/".into());
        let drafts = [
            // 11 PM Pacific on the 22nd, so the day before.
            draft(post(), "2026-11-23T07:00:00Z"),
            draft(post(), "2026-11-23T08:30:00Z"),
            draft(post(), "2026-11-23T20:00:00Z"),
            draft(About::Posting("x".into()), "2026-11-23T20:00:00Z"),
        ];
        assert_eq!(drafted_today(&drafts, "2026-11-23T21:00:00Z".parse().unwrap()), 2);
        assert_eq!(
            poster_role_key("Sam  Poster", "Backend Engineer (New Grad)"),
            poster_role_key("sam poster", "backend engineer new grad")
        );
    }

    #[test]
    fn an_inmail_credit_is_free_until_waiting_inmails_claim_it_and_a_sent_one_uses_it() {
        let scratch = tempfile::tempdir().unwrap();
        let mut store = Store::open(&scratch.path().join("maverick.db")).unwrap();
        let read: Timestamp = "2026-11-24T17:00:00Z".parse().unwrap();
        let soon: Timestamp = "2026-11-24T18:00:00Z".parse().unwrap();
        let two_days_on: Timestamp = "2026-11-26T18:00:00Z".parse().unwrap();
        // Nothing saved yet, so LinkedIn must be asked.
        assert_eq!(store.free_inmail_credits(soon).unwrap(), None);
        assert_eq!(Slot::to_reach(Some("2nd"), false), Slot::Note);

        store.save_inmail_credits(2, read).unwrap();
        assert_eq!(store.free_inmail_credits(soon).unwrap(), Some(2));
        let inmail = |profile: &str| Draft {
            id: 0,
            about: About::Post(format!("https://www.linkedin.com/feed/update/{profile}/")),
            person: "Sam Poster".into(),
            headline: "Engineer at Example Co".into(),
            profile_url: format!("https://www.linkedin.com/in/{profile}/"),
            slot: Slot::InMail,
            subject: Some("Backend role".into()),
            text: "Hi Sam".into(),
            status: Outreach::Drafted,
            created_at: read,
            updated_at: read,
            recipient_email: None,
            gmail_draft_id: None,
            gmail_account: None,
        };
        let first = store.add_draft(&inmail("one")).unwrap().unwrap();
        let second = store.add_draft(&inmail("two")).unwrap().unwrap();
        // Two waiting InMails claim both credits. The count is fresh, so it is believed.
        assert_eq!(store.free_inmail_credits(soon).unwrap(), Some(0));
        // A skipped draft gives its credit back.
        store.set_draft_status(second, Outreach::Skipped, soon).unwrap();
        assert_eq!(store.free_inmail_credits(soon).unwrap(), Some(1));
        // A typed one still claims its credit, and sending it uses that credit once.
        store.set_draft_status(first, Outreach::Typed, soon).unwrap();
        assert_eq!(store.free_inmail_credits(soon).unwrap(), Some(1));
        store.set_draft_status(first, Outreach::Sent, soon).unwrap();
        store.set_draft_status(first, Outreach::Sent, soon).unwrap();
        store.set_draft_status(first, Outreach::Replied, soon).unwrap();
        assert_eq!(store.free_inmail_credits(soon).unwrap(), Some(1));
        // An old count with none free is not believed: a new month may have added credits.
        store.save_inmail_credits(0, read).unwrap();
        assert_eq!(store.free_inmail_credits(soon).unwrap(), Some(0));
        assert_eq!(store.free_inmail_credits(two_days_on).unwrap(), None);
    }

    #[test]
    fn what_a_posts_page_showed_is_kept_for_a_later_draft() {
        let scratch = tempfile::tempdir().unwrap();
        let store = Store::open(&scratch.path().join("maverick.db")).unwrap();
        let at: Timestamp = "2026-11-24T17:00:00Z".parse().unwrap();
        let link = "https://www.linkedin.com/feed/update/urn:li:activity:1/";
        assert_eq!(store.post_reading(link).unwrap(), None);
        let post = Post {
            poster: "Sam Poster".into(),
            poster_url: Some("https://www.linkedin.com/in/sam-poster/".into()),
            headline: "Engineer at Example Co".into(),
            degree: Some("2nd".into()),
            text: "We are hiring a backend engineer. Apply: https://jobs.example.test/1".into(),
            complete: true,
            links: vec!["https://jobs.example.test/1".into()],
        };
        store.save_post_reading(link, &post, at).unwrap();
        assert_eq!(store.post_reading(link).unwrap(), Some(post.clone()));
        // A later reading replaces the earlier one, and its links with it.
        let longer = Post {
            text: "We are hiring a backend engineer in Seattle. Apply: lnkd.in/abc".into(),
            links: vec!["https://example.test/form".into()],
            ..post
        };
        store.save_post_reading(link, &longer, at).unwrap();
        assert_eq!(store.post_reading(link).unwrap(), Some(longer.clone()));
        assert_eq!(store.post_readings().unwrap().get(link), Some(&longer));
        // A post read before links were kept gives the addresses written in its text.
        store.db.execute("UPDATE post_readings SET links = '[]'", []).unwrap();
        assert_eq!(
            store.post_reading(link).unwrap().unwrap().links,
            ["https://lnkd.in/abc"]
        );
        assert!(post_without_a_page("https://www.linkedin.com/search/results/content/?keywords=hiring").is_some());
        assert_eq!(post_without_a_page(link), None);
    }

    #[test]
    fn a_company_page_found_once_is_kept_by_the_company_name() {
        let scratch = tempfile::tempdir().unwrap();
        let store = Store::open(&scratch.path().join("maverick.db")).unwrap();
        let at: Timestamp = "2026-11-23T17:00:00Z".parse().unwrap();
        store
            .save_company_page("Example Co, Inc.", "example-co-ai", at)
            .unwrap();
        store.save_company_page("Example Co", "example-co-labs", at).unwrap();
        let pages = store.company_pages().unwrap();
        assert_eq!(pages.len(), 1);
        assert_eq!(
            pages.get(&company_key("Example Co")).map(String::as_str),
            Some("example-co-labs")
        );
    }

    #[tokio::test]
    async fn a_deferred_posting_is_not_read_again_when_no_lookup_can_run() {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let mut store = Store::open(&database).unwrap();
        store
            .add_found(&[posting("https://simplify.jobs/p/1", 80, "Review - 80")])
            .unwrap();
        store
            .save_check(&check("https://simplify.jobs/p/1", Verdict::Deferred))
            .unwrap();
        drop(store);

        let run = check_postings(&database, None, &[]).await.unwrap();

        assert_eq!(run.checked, []);
    }

    #[test]
    fn a_pasted_post_link_loses_its_tracking_and_anything_else_is_refused() {
        assert_eq!(
            pasted_post_link(
                " https://www.linkedin.com/posts/sam-poster_hiring-activity-7400000000000000000-AbCd?utm_source=share&utm_medium=member_desktop "
            ),
            Ok("https://www.linkedin.com/posts/sam-poster_hiring-activity-7400000000000000000-AbCd/".into())
        );
        assert_eq!(
            pasted_post_link("https://linkedin.com/feed/update/urn:li:activity:7400000000000000000"),
            Ok("https://www.linkedin.com/feed/update/urn:li:activity:7400000000000000000/".into())
        );
        assert!(pasted_post_link("https://www.linkedin.com/in/sam-poster/").is_err());
        assert!(pasted_post_link("https://www.linkedin.com/search/results/content/?keywords=hiring").is_err());
        assert!(pasted_post_link("https://example.com/posts/1").is_err());
        assert!(pasted_post_link("").is_err());
    }

    #[test]
    fn checks_drafts_and_connections_survive_in_the_store() {
        let scratch = tempfile::tempdir().unwrap();
        let mut store = Store::open(&scratch.path().join("maverick.db")).unwrap();
        let connections = [connection("Ada", "Example Co", "Engineer")];
        assert_eq!(store.replace_connections(&connections).unwrap(), 1);
        assert_eq!(store.replace_connections(&connections).unwrap(), 1);
        assert_eq!(store.connections().unwrap(), connections);

        let mut found = check("https://simplify.jobs/p/1", Verdict::TeamMember);
        found.people = vec![person("Bo", "Storage Engineer")];
        store.save_check(&found).unwrap();
        found.verdict = Verdict::Connection;
        store.save_check(&found).unwrap();
        assert_eq!(store.checks().unwrap(), [found]);

        let link = "https://www.linkedin.com/feed/update/urn:li:activity:1/";
        let post = HiringPost {
            post_link: link.into(),
            role: "Backend Engineer".into(),
            found_at: "2026-11-23T17:00:00Z".parse().unwrap(),
            poster: "Sam Poster".into(),
            company: "Example Co".into(),
            score: 82,
            variant: "Backend/Infra".into(),
            outreach: Outreach::Drafted,
            notes: None,
        };
        assert!(store.add_hiring_post(&post).unwrap());
        assert!(!store.add_hiring_post(&post).unwrap());
        let at: Timestamp = "2026-11-23T17:00:00Z".parse().unwrap();
        let draft = Draft {
            id: 0,
            about: About::Post(link.into()),
            person: "Sam Poster".into(),
            headline: "Engineering Manager at Example Co".into(),
            profile_url: "https://www.linkedin.com/in/sam-poster/".into(),
            slot: Slot::Note,
            subject: None,
            text: "Hi Sam, I saw your post.".into(),
            status: Outreach::Drafted,
            created_at: at,
            updated_at: at,
            recipient_email: None,
            gmail_draft_id: None,
            gmail_account: None,
        };
        let id = store.add_draft(&draft).unwrap().unwrap();
        assert_eq!(store.add_draft(&draft).unwrap(), None);
        store.set_draft_text(id, "Hi Sam, thanks for posting.", at).unwrap();
        store.set_draft_status(id, Outreach::Typed, at).unwrap();
        let saved = store.draft(id).unwrap().unwrap();
        assert_eq!(saved.text, "Hi Sam, thanks for posting.");
        assert_eq!(saved.status, Outreach::Typed);
        assert_eq!(store.hiring_posts().unwrap()[0].outreach, Outreach::Typed);

        // Reset touches the draft only: the hiring post stays typed, and the day's count stays one.
        let today = drafted_today(&store.drafts().unwrap(), at);
        store.reset_draft(id, at).unwrap();
        let saved = store.draft(id).unwrap().unwrap();
        assert_eq!(
            (saved.status, saved.text.as_str(), saved.slot),
            (Outreach::Drafted, "Hi Sam, thanks for posting.", Slot::Note)
        );
        assert_eq!(store.hiring_posts().unwrap()[0].outreach, Outreach::Typed);
        assert_eq!(drafted_today(&store.drafts().unwrap(), at), today);
        assert!(
            store
                .reset_draft(id, at)
                .unwrap_err()
                .contains("only a skipped or typed draft")
        );
        store.set_draft_status(id, Outreach::Skipped, at).unwrap();
        store.reset_draft(id, at).unwrap();
        assert_eq!(store.draft(id).unwrap().unwrap().status, Outreach::Drafted);
        store.set_draft_status(id, Outreach::Sent, at).unwrap();
        assert!(store.reset_draft(id, at).is_err());
        assert!(store.reset_draft(999, at).unwrap_err().contains("no longer"));

        let inmail = Written {
            subject: Some("The backend role on Storage".into()),
            text: "Hi Sam, I am applying to the backend role.".into(),
        };
        store.set_draft_form(id, Slot::InMail, &inmail, at).unwrap();
        let saved = store.draft(id).unwrap().unwrap();
        assert_eq!(saved.slot, Slot::InMail);
        assert_eq!(saved.subject.as_deref(), Some("The backend role on Storage"));
        assert_eq!(saved.text, inmail.text);
    }

    #[test]
    fn an_inmail_needs_a_short_subject_and_a_body_linkedin_takes() {
        let body = "word ".repeat(120);
        let written = check_written(Some("  Backend role \u{2014} Storage "), &body, Slot::InMail).unwrap();
        assert_eq!(written.subject.as_deref(), Some("Backend role - Storage"));
        assert_eq!(written.text, body.trim());
        // A body over the note limit is fine in an InMail, but not past LinkedIn's own limit.
        assert!(check_draft(&"a".repeat(INMAIL_BODY_LIMIT), Slot::InMail).is_ok());
        assert!(
            check_draft(&"a".repeat(INMAIL_BODY_LIMIT + 1), Slot::InMail)
                .unwrap_err()
                .contains("at most 1900")
        );
        assert!(
            check_written(None, "Hi Sam.", Slot::InMail)
                .unwrap_err()
                .contains("no subject")
        );
        assert!(check_written(Some("  "), "Hi Sam.", Slot::InMail).is_err());
        let long = "s".repeat(INMAIL_SUBJECT_LIMIT + 1);
        assert!(
            check_written(Some(&long), "Hi Sam.", Slot::InMail)
                .unwrap_err()
                .contains("subject")
        );
        assert!(check_written(Some("[Role] at Example Co"), "Hi Sam.", Slot::InMail).is_err());
        // Only an InMail keeps a subject.
        assert_eq!(check_written(Some("Hi"), "Hi Sam.", Slot::Note).unwrap().subject, None);
    }

    #[test]
    fn a_draft_is_told_the_user_applied_only_when_the_tracker_has_the_company() {
        let applied = |role: &str| Application {
            role: Some(role.to_owned()),
            ..Application::submitted_today("", "https://example.com/job")
        };
        let applications = [
            applied("Example Co Backend Engineer"),
            applied("Other Co Platform Engineer"),
        ];
        let told = applied_line(&applications, "example co");
        assert!(told.contains("Example Co Backend Engineer"));
        assert!(!told.contains("Other Co"));
        assert!(applied_line(&applications, "Third Co").contains("must not say they applied"));
        assert!(applied_line(&applications, "").contains("must not say they applied"));
    }

    #[test]
    fn a_redraft_asks_for_the_other_form_and_keeps_the_earlier_facts() {
        assert!(form_of(Slot::InMail).contains("subject of at most 200 characters"));
        assert!(form_of(Slot::InMail).contains("50 to 100 words"));
        assert!(form_of(Slot::Note).contains("at most 280 characters"));
        let at: Timestamp = "2026-11-23T17:00:00Z".parse().unwrap();
        let draft = Draft {
            id: 1,
            about: About::Posting("https://example.test/p/1".into()),
            person: "Bo Sample".into(),
            headline: "Engineer".into(),
            profile_url: "https://www.linkedin.com/in/bo-sample/".into(),
            slot: Slot::Note,
            subject: None,
            text: "Hi Bo, I applied to the backend role.".into(),
            status: Outreach::Drafted,
            created_at: at,
            updated_at: at,
            recipient_email: None,
            gmail_draft_id: None,
            gmail_account: None,
        };
        let context = redraft_context("the Backend Engineer role at Example Co", &draft);
        assert!(context.contains("Backend Engineer role at Example Co"));
        assert!(context.contains("Hi Bo, I applied to the backend role."));
        assert_eq!(draft.slot.switched(), Some(Slot::InMail));
    }

    #[tokio::test]
    async fn a_person_messaged_once_is_not_messaged_again_about_anything() {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let at: Timestamp = "2026-11-24T18:00:00Z".parse().unwrap();
        let draft = |about: &str, profile: &str| Draft {
            id: 0,
            about: About::Posting(about.into()),
            person: "Bo Sample".into(),
            headline: "Engineer".into(),
            profile_url: profile.into(),
            slot: Slot::Note,
            subject: None,
            text: "Hi Bo, I applied to the backend role.".into(),
            status: Outreach::Drafted,
            created_at: at,
            updated_at: at,
            recipient_email: None,
            gmail_draft_id: None,
            gmail_account: None,
        };
        let mut store = Store::open(&database).unwrap();
        let first = store
            .add_draft(&draft("p/1", "https://www.linkedin.com/in/bo-sample/"))
            .unwrap()
            .unwrap();
        let second = store
            .add_draft(&draft("p/2", "https://linkedin.com/in/bo-sample?trk=x"))
            .unwrap()
            .unwrap();
        // A draft alone is no message.
        assert!(messaged(&store.drafts().unwrap()).is_empty());
        store.set_draft_status(first, Outreach::Sent, at).unwrap();
        let drafts = store.drafts().unwrap();
        let sent = messaged(&drafts);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent["https://www.linkedin.com/in/bo-sample/"].id, first);

        // Typing the second draft is refused before anything reaches LinkedIn.
        let refused = type_approved(&database, crate::bridge::Bridge::new(), second, None).await;
        assert_eq!(
            refused.unwrap_err(),
            "You already messaged Bo Sample on Nov 24. Maverick messages each person once."
        );
        assert_eq!(
            Store::open(&database).unwrap().draft(second).unwrap().unwrap().status,
            Outreach::Drafted
        );
    }

    #[test]
    fn email_drafts_coexist_with_linkedin_drafts_and_save_gmail_metadata() {
        let scratch = tempfile::tempdir().unwrap();
        let mut store = Store::open(&scratch.path().join("maverick.db")).unwrap();
        let at: Timestamp = "2026-12-03T18:00:00Z".parse().unwrap();
        let posting = "https://simplify.jobs/p/1";
        let linkedin_draft = Draft {
            id: 0,
            about: About::Posting(posting.into()),
            person: "Bo Sample".into(),
            headline: "Storage Engineer".into(),
            profile_url: "https://www.linkedin.com/in/bo-sample/".into(),
            slot: Slot::Note,
            subject: None,
            text: "Hi Bo, saw the storage role.".into(),
            status: Outreach::Drafted,
            created_at: at,
            updated_at: at,
            recipient_email: None,
            gmail_draft_id: None,
            gmail_account: None,
        };
        let email_draft = Draft {
            id: 0,
            about: About::Posting(posting.into()),
            person: "Bo Sample".into(),
            headline: "Storage Engineer".into(),
            profile_url: "https://www.linkedin.com/in/bo-sample/".into(),
            slot: Slot::Email,
            subject: Some("Backend Engineer - Storage".into()),
            text: "Hi Bo,\n\nI applied to the backend role and attached my resume.".into(),
            status: Outreach::Drafted,
            created_at: at,
            updated_at: at,
            recipient_email: Some("bo.sample@example.com".into()),
            gmail_draft_id: None,
            gmail_account: None,
        };
        let li_id = store.add_draft(&linkedin_draft).unwrap().unwrap();
        let em_id = store.add_draft(&email_draft).unwrap().unwrap();
        assert_ne!(li_id, em_id);
        // Duplicate email draft for the same posting + email is ignored.
        assert_eq!(store.add_draft(&email_draft).unwrap(), None);

        store.save_gmail_draft(em_id, "r-12345", "me@gmail.com", at).unwrap();
        let saved = store.draft(em_id).unwrap().unwrap();
        assert_eq!(saved.status, Outreach::Typed);
        assert_eq!(saved.gmail_draft_id.as_deref(), Some("r-12345"));
        assert_eq!(saved.gmail_account.as_deref(), Some("me@gmail.com"));
        // Saving a Gmail draft does not mark the LinkedIn profile as messaged.
        assert!(messaged(&store.drafts().unwrap()).is_empty());
        // Email drafts require a subject and do not switch forms.
        assert!(check_written(None, "Hi Bo.", Slot::Email).is_err());
        assert_eq!(Slot::Email.switched(), None);
    }
}
