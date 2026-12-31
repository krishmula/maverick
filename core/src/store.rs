//! The local database of the job funnel. One `Store` holds the only connection that writes.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use jiff::Timestamp;

use rusqlite::types::Type;
use rusqlite::{Connection, Row, TransactionBehavior, params};

use crate::apply::FirstTryFailure;
use crate::jobs::{
    Activity, ActivityKind, Application, ApplicationStatus, Decision, Failure, Outreach, Posting, Sponsorship, Stage,
};
use crate::tracker::Tracker;

pub use rusqlite::Error as StoreError;

/// One entry per schema version, applied in order. Add a new entry to change the schema. Never edit an old one.
const MIGRATIONS: &[&str] = &[
    "
    CREATE TABLE postings (
        id INTEGER PRIMARY KEY,
        link TEXT NOT NULL UNIQUE,
        found_at TEXT NOT NULL,
        source TEXT NOT NULL,
        company TEXT NOT NULL,
        title TEXT NOT NULL,
        location TEXT,
        email_subject TEXT,
        stage TEXT NOT NULL CHECK (stage IN ('found', 'duplicate', 'skipped', 'review', 'applied')),
        score INTEGER CHECK (score BETWEEN 0 AND 100),
        variant TEXT,
        flags TEXT,
        notes TEXT
    ) STRICT;

    CREATE TABLE applications (
        id INTEGER PRIMARY KEY,
        sheet_row INTEGER UNIQUE,
        role TEXT,
        link TEXT,
        applied_on TEXT NOT NULL,
        status TEXT NOT NULL CHECK (status IN ('pending', 'rejected')),
        notes TEXT
    ) STRICT;

    CREATE TABLE hiring_posts (
        id INTEGER PRIMARY KEY,
        post_link TEXT NOT NULL,
        role TEXT NOT NULL,
        found_at TEXT NOT NULL,
        poster TEXT NOT NULL,
        company TEXT NOT NULL,
        score INTEGER NOT NULL CHECK (score BETWEEN 0 AND 100),
        variant TEXT NOT NULL,
        outreach TEXT NOT NULL CHECK (outreach IN ('not_started', 'skipped', 'drafted', 'sent', 'replied')),
        notes TEXT,
        UNIQUE (post_link, role)
    ) STRICT;
",
    "
    ALTER TABLE postings ADD COLUMN address TEXT;
    ALTER TABLE postings ADD COLUMN sponsorship TEXT
        CHECK (sponsorship IN ('sponsors', 'no_sponsorship', 'unknown'));
",
    "
    CREATE TABLE chats (
        id INTEGER PRIMARY KEY,
        title TEXT NOT NULL,
        started_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
    ) STRICT;

    CREATE TABLE chat_lines (
        id INTEGER PRIMARY KEY,
        chat_id INTEGER NOT NULL REFERENCES chats (id) ON DELETE CASCADE,
        said_at TEXT NOT NULL,
        line TEXT NOT NULL
    ) STRICT;
    CREATE INDEX chat_lines_by_chat ON chat_lines (chat_id, id);
",
    // Decisions live apart from the postings, so a sheet sync that rewrites a posting keeps them.
    "
    CREATE TABLE decisions (
        link TEXT PRIMARY KEY,
        decision TEXT NOT NULL CHECK (decision IN ('approved', 'skipped')),
        decided_at TEXT NOT NULL
    ) STRICT;
",
    "
    CREATE TABLE hiring_posts_typed (
        id INTEGER PRIMARY KEY,
        post_link TEXT NOT NULL,
        role TEXT NOT NULL,
        found_at TEXT NOT NULL,
        poster TEXT NOT NULL,
        company TEXT NOT NULL,
        score INTEGER NOT NULL CHECK (score BETWEEN 0 AND 100),
        variant TEXT NOT NULL,
        outreach TEXT NOT NULL
            CHECK (outreach IN ('not_started', 'skipped', 'drafted', 'typed', 'sent', 'replied')),
        notes TEXT,
        UNIQUE (post_link, role)
    ) STRICT;
    INSERT INTO hiring_posts_typed SELECT * FROM hiring_posts;
    DROP TABLE hiring_posts;
    ALTER TABLE hiring_posts_typed RENAME TO hiring_posts;

    CREATE TABLE linkedin_connections (
        id INTEGER PRIMARY KEY,
        first_name TEXT NOT NULL,
        last_name TEXT NOT NULL,
        profile_url TEXT,
        email TEXT,
        company TEXT NOT NULL,
        position TEXT NOT NULL,
        connected_on TEXT
    ) STRICT;

    CREATE TABLE outreach_checks (
        posting_link TEXT PRIMARY KEY,
        verdict TEXT NOT NULL
            CHECK (verdict IN ('connection', 'team_member', 'hiring_manager', 'deferred', 'cold')),
        team TEXT,
        people TEXT NOT NULL,
        note TEXT,
        checked_at TEXT NOT NULL
    ) STRICT;

    CREATE TABLE outreach_drafts (
        id INTEGER PRIMARY KEY,
        about_kind TEXT NOT NULL CHECK (about_kind IN ('posting', 'post')),
        about TEXT NOT NULL,
        person TEXT NOT NULL,
        headline TEXT NOT NULL,
        profile_url TEXT NOT NULL,
        slot TEXT NOT NULL CHECK (slot IN ('note', 'message')),
        text TEXT NOT NULL,
        status TEXT NOT NULL
            CHECK (status IN ('not_started', 'skipped', 'drafted', 'typed', 'sent', 'replied')),
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        UNIQUE (about, profile_url)
    ) STRICT;
",
    "
    CREATE TABLE linkedin_company_pages (
        company TEXT PRIMARY KEY,
        slug TEXT NOT NULL,
        found_at TEXT NOT NULL
    ) STRICT;
",
    "
    CREATE TABLE outreach_drafts_inmail (
        id INTEGER PRIMARY KEY,
        about_kind TEXT NOT NULL CHECK (about_kind IN ('posting', 'post')),
        about TEXT NOT NULL,
        person TEXT NOT NULL,
        headline TEXT NOT NULL,
        profile_url TEXT NOT NULL,
        slot TEXT NOT NULL CHECK (slot IN ('note', 'message', 'inmail')),
        text TEXT NOT NULL,
        status TEXT NOT NULL
            CHECK (status IN ('not_started', 'skipped', 'drafted', 'typed', 'sent', 'replied')),
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        subject TEXT,
        UNIQUE (about, profile_url)
    ) STRICT;
    INSERT INTO outreach_drafts_inmail
        (id, about_kind, about, person, headline, profile_url, slot, text, status, created_at, updated_at)
        SELECT id, about_kind, about, person, headline, profile_url, slot, text, status, created_at, updated_at
        FROM outreach_drafts;
    DROP TABLE outreach_drafts;
    ALTER TABLE outreach_drafts_inmail RENAME TO outreach_drafts;
",
    "
    CREATE TABLE post_readings (
        post_link TEXT PRIMARY KEY,
        poster TEXT NOT NULL,
        poster_url TEXT,
        headline TEXT NOT NULL,
        degree TEXT,
        text TEXT NOT NULL,
        read_at TEXT NOT NULL
    ) STRICT;

    CREATE TABLE inmail_credits (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        credits INTEGER NOT NULL CHECK (credits >= 0),
        read_at TEXT NOT NULL
    ) STRICT;
",
    "
    CREATE TABLE scorer_people (
        posting_link TEXT PRIMARY KEY,
        note TEXT NOT NULL,
        people TEXT NOT NULL,
        read_at TEXT NOT NULL
    ) STRICT;
",
    "
    CREATE TABLE decisions_next (
        link TEXT PRIMARY KEY,
        decision TEXT NOT NULL CHECK (decision IN ('approved', 'skipped', 'queued')),
        decided_at TEXT NOT NULL
    ) STRICT;
    INSERT INTO decisions_next SELECT link, decision, decided_at FROM decisions;
    DROP TABLE decisions;
    ALTER TABLE decisions_next RENAME TO decisions;
",
    "
    CREATE TABLE failures (
        link TEXT PRIMARY KEY,
        failure TEXT NOT NULL CHECK (failure IN ('closed', 'unfillable', 'failed')),
        detail TEXT NOT NULL,
        failed_at TEXT NOT NULL
    ) STRICT;
",
    "
    CREATE TABLE activity (
        id INTEGER PRIMARY KEY,
        at TEXT NOT NULL,
        address TEXT NOT NULL,
        title TEXT NOT NULL,
        kind TEXT NOT NULL CHECK (kind IN ('decided', 'opened', 'filled', 'submitted', 'applied', 'waits', 'failed')),
        what TEXT NOT NULL,
        detail TEXT NOT NULL
    ) STRICT;
    CREATE INDEX activity_by_address ON activity (address);
",
    // The sweep once left posts whose author works elsewhere in Found. It now rejects them.
    "
    UPDATE hiring_posts SET outreach = 'skipped'
    WHERE outreach = 'not_started'
        AND (notes LIKE 'Poster check failed:%' OR notes LIKE 'Poster check unclear:%');
",
    // Posts the tracker sheet's earlier agent logged were never read by Maverick, so no one checked
    // where their posters work. They leave Found for Rejected, where the user can restore one.
    "
    UPDATE hiring_posts SET outreach = 'skipped'
    WHERE outreach = 'not_started'
        AND NOT EXISTS (SELECT 1 FROM post_readings WHERE post_readings.post_link = hiring_posts.post_link);
",
    "
    CREATE TABLE resumes (
        id INTEGER PRIMARY KEY,
        name TEXT NOT NULL,
        path TEXT NOT NULL UNIQUE,
        variants TEXT NOT NULL,
        is_default INTEGER NOT NULL CHECK (is_default IN (0, 1)),
        added_at TEXT NOT NULL
    ) STRICT;
    CREATE UNIQUE INDEX one_default_resume ON resumes (is_default) WHERE is_default = 1;

    CREATE TABLE resume_picks (
        address TEXT PRIMARY KEY,
        resume_id INTEGER NOT NULL REFERENCES resumes (id) ON DELETE CASCADE
    ) STRICT;
",
    "
    ALTER TABLE post_readings ADD COLUMN links TEXT NOT NULL DEFAULT '[]';
",
    "
    CREATE TABLE person_emails (
        person_key TEXT PRIMARY KEY,
        email TEXT,
        status TEXT NOT NULL CHECK (status IN ('verified', 'likely', 'not_found')),
        source TEXT NOT NULL
            CHECK (source IN ('post_text', 'posting_text', 'connections', 'linkedin', 'github', 'apollo', 'hunter', 'pattern')),
        checked_at TEXT NOT NULL
    ) STRICT;

    CREATE TABLE company_domains (
        company TEXT PRIMARY KEY,
        domain TEXT NOT NULL,
        pattern TEXT,
        found_at TEXT NOT NULL
    ) STRICT;
",
    "
    CREATE TABLE outreach_drafts_email (
        id INTEGER PRIMARY KEY,
        about_kind TEXT NOT NULL CHECK (about_kind IN ('posting', 'post')),
        about TEXT NOT NULL,
        person TEXT NOT NULL,
        headline TEXT NOT NULL,
        profile_url TEXT NOT NULL,
        slot TEXT NOT NULL CHECK (slot IN ('note', 'message', 'inmail', 'email')),
        text TEXT NOT NULL,
        status TEXT NOT NULL
            CHECK (status IN ('not_started', 'skipped', 'drafted', 'typed', 'sent', 'replied')),
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        subject TEXT,
        recipient_email TEXT,
        gmail_draft_id TEXT,
        gmail_account TEXT
    ) STRICT;
    INSERT INTO outreach_drafts_email
        (id, about_kind, about, person, headline, profile_url, slot, text, status, created_at, updated_at, subject)
        SELECT id, about_kind, about, person, headline, profile_url, slot, text, status, created_at, updated_at, subject
        FROM outreach_drafts;
    DROP TABLE outreach_drafts;
    ALTER TABLE outreach_drafts_email RENAME TO outreach_drafts;
    CREATE UNIQUE INDEX outreach_drafts_linkedin
        ON outreach_drafts (about, profile_url) WHERE slot != 'email';
    CREATE UNIQUE INDEX outreach_drafts_email_unique
        ON outreach_drafts (about, recipient_email) WHERE slot = 'email';
",
    "
    ALTER TABLE outreach_checks ADD COLUMN hiring_managers TEXT NOT NULL DEFAULT '[]';
    ALTER TABLE outreach_checks ADD COLUMN lookup_deferred INTEGER NOT NULL DEFAULT 0;
",
    "
    CREATE TABLE posting_breakdowns (
        posting_link TEXT PRIMARY KEY,
        requirements TEXT NOT NULL,
        work TEXT NOT NULL,
        scored_at TEXT NOT NULL
    ) STRICT;
",
    include_str!("application_answers.sql"),
    include_str!("fitness.sql"),
    include_str!("first_tries.sql"),
    include_str!("failed_reads.sql"),
];

/// How often the description of a posting could not be read, and when it last failed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FailedReads {
    pub times: u32,
    pub last_at: Timestamp,
}

pub struct Store {
    pub(crate) db: Connection,
}

/// How many records the store holds, by state.
#[derive(Debug, PartialEq)]
pub struct Summary {
    pub postings: Vec<(Stage, u32)>,
    pub applications: Vec<(ApplicationStatus, u32)>,
    pub applications_without_role: u32,
    pub hiring_posts: Vec<(Outreach, u32)>,
}

impl Store {
    /// Read an existing database without creating it, migrating it or changing its journal mode.
    pub fn open_read_only(path: &Path) -> Result<Self, StoreError> {
        Ok(Self {
            db: Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?,
        })
    }

    /// Opens the database at `path`, creating it or bringing its schema up to date first.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let mut db = Connection::open(path)?;
        // The app and a funnel pass each open the store. A short wait lets one finish its write.
        db.busy_timeout(Duration::from_secs(5))?;
        // The switch to WAL takes the database alone and skips the busy wait, so a new database
        // that another opener holds is tried again.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while let Err(error) = db.pragma_update(None, "journal_mode", "WAL") {
            let busy = error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy);
            if !busy || std::time::Instant::now() > deadline {
                return Err(error);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        db.pragma_update(None, "foreign_keys", true)?;
        // Two openers can race on a new schema version, so each one takes the write lock before
        // it reads the version it has to bring up to date.
        let step = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let applied: u32 = step.pragma_query_value(None, "user_version", |row| row.get(0))?;
        for (version, migration) in (1u32..).zip(MIGRATIONS).skip(applied as usize) {
            step.execute_batch(migration)?;
            step.pragma_update(None, "user_version", version)?;
        }
        step.commit()?;
        Ok(Self { db })
    }

    /// Writes every record of the tracker, or none of them.
    /// A record the store already holds is updated in place, so a repeated import changes nothing.
    pub fn save_tracker(&mut self, tracker: &Tracker) -> Result<(), StoreError> {
        let write = self.db.transaction()?;
        {
            let mut posting = write.prepare(
                "INSERT INTO postings
                     (link, found_at, source, company, title, location, email_subject, stage, score, variant, flags, notes)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT (link) DO UPDATE SET
                     found_at = excluded.found_at, source = excluded.source, company = excluded.company,
                     title = excluded.title, location = excluded.location, email_subject = excluded.email_subject,
                     stage = excluded.stage, score = excluded.score, variant = excluded.variant,
                     flags = excluded.flags, notes = excluded.notes",
            )?;
            for found in &tracker.postings {
                posting.execute(params![
                    found.link,
                    found.found_at.to_string(),
                    found.source,
                    found.company,
                    found.title,
                    found.location,
                    found.email_subject,
                    found.stage.as_str(),
                    found.score,
                    found.variant,
                    found.flags,
                    found.notes,
                ])?;
            }

            let mut application = write.prepare(
                "INSERT INTO applications (sheet_row, role, link, applied_on, status, notes)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (sheet_row) DO UPDATE SET
                     role = excluded.role, link = excluded.link, applied_on = excluded.applied_on,
                     status = excluded.status, notes = excluded.notes",
            )?;
            for sent in &tracker.applications {
                application.execute(params![
                    sent.sheet_row,
                    sent.role,
                    sent.link,
                    sent.applied_on.to_string(),
                    sent.status.as_str(),
                    sent.notes,
                ])?;
            }
        }
        write.commit()
    }

    /// Writes what scoring decided: stage, score, variant, flags, notes, address and sponsorship.
    /// Each posting is found by its link. The fields intake wrote are left as they are.
    pub fn save_decisions(&mut self, postings: &[Posting]) -> Result<(), StoreError> {
        let write = self.db.transaction()?;
        {
            let mut update = write.prepare(
                "UPDATE postings SET stage = ?2, score = ?3, variant = ?4, flags = ?5, notes = ?6,
                     address = ?7, sponsorship = ?8
                 WHERE link = ?1",
            )?;
            for posting in postings {
                update.execute(params![
                    posting.link,
                    posting.stage.as_str(),
                    posting.score,
                    posting.variant,
                    posting.flags,
                    posting.notes,
                    posting.address,
                    posting.sponsorship.map(Sponsorship::as_str),
                ])?;
            }
        }
        write.commit()
    }

    /// Counts one more failed read, at `now`, of the description of each posting in `links`.
    pub fn record_failed_reads(&mut self, links: &[String], now: Timestamp) -> Result<(), StoreError> {
        let write = self.db.transaction()?;
        for link in links {
            write.execute(
                "INSERT INTO failed_reads (link, times, last_at) VALUES (?1, 1, ?2)
                 ON CONFLICT (link) DO UPDATE SET times = times + 1, last_at = excluded.last_at",
                params![link, now.to_string()],
            )?;
        }
        write.commit()
    }

    /// The failed description reads of each posting, by its link.
    pub fn failed_reads(&self) -> Result<HashMap<String, FailedReads>, StoreError> {
        self.db
            .prepare("SELECT link, times, last_at FROM failed_reads")?
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    FailedReads {
                        times: row.get(1)?,
                        last_at: stored(row, 2, |text| text.parse().ok())?,
                    },
                ))
            })?
            .collect()
    }

    /// Adds postings intake found and returns how many were new.
    /// A posting whose link the store already holds is left as it is.
    pub fn add_found(&mut self, postings: &[Posting]) -> Result<usize, StoreError> {
        let write = self.db.transaction()?;
        let mut added = 0;
        {
            let mut insert = write.prepare(
                "INSERT INTO postings
                     (link, found_at, source, company, title, location, email_subject, stage, score, variant, flags,
                      notes, address, sponsorship)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                 ON CONFLICT (link) DO NOTHING",
            )?;
            for found in postings {
                added += insert.execute(params![
                    found.link,
                    found.found_at.to_string(),
                    found.source,
                    found.company,
                    found.title,
                    found.location,
                    found.email_subject,
                    found.stage.as_str(),
                    found.score,
                    found.variant,
                    found.flags,
                    found.notes,
                    found.address,
                    found.sponsorship.map(Sponsorship::as_str),
                ])?;
            }
        }
        write.commit()?;
        Ok(added)
    }

    /// Records an application the user submitted: the postings at `posting_links` become applied
    /// and lose any error recorded for them, and the application is added unless one with the same link is already recorded.
    pub fn record_application(&mut self, posting_links: &[String], sent: &Application) -> Result<(), StoreError> {
        let write = self.db.transaction()?;
        if let Some(address) = &sent.link {
            write.execute("DELETE FROM application_drafts WHERE address = ?1", [address])?;
        }
        for link in posting_links {
            write.execute(
                "UPDATE postings SET stage = ?1 WHERE link = ?2",
                params![Stage::Applied.as_str(), link],
            )?;
            write.execute("DELETE FROM failures WHERE link = ?1", params![link])?;
        }
        write.execute(
            "INSERT INTO applications (sheet_row, role, link, applied_on, status, notes)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6
             WHERE NOT EXISTS (SELECT 1 FROM applications WHERE link = ?3)",
            params![
                sent.sheet_row,
                sent.role,
                sent.link,
                sent.applied_on.to_string(),
                sent.status.as_str(),
                sent.notes,
            ],
        )?;
        write.commit()
    }

    /// Records the user's decision on the posting at `link`. `None` takes the decision back.
    pub fn decide(&mut self, link: &str, decision: Option<Decision>) -> Result<(), StoreError> {
        let write = self.db.transaction()?;
        match decision {
            Some(decision) => write.execute(
                "INSERT INTO decisions (link, decision, decided_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT (link) DO UPDATE SET decision = excluded.decision, decided_at = excluded.decided_at",
                params![link, decision.as_str(), Timestamp::now().to_string()],
            )?,
            None => write.execute("DELETE FROM decisions WHERE link = ?1", [link])?,
        };
        if decision == Some(Decision::Skipped) {
            let address: Option<String> =
                write.query_row("SELECT (SELECT address FROM postings WHERE link = ?1)", [link], |row| {
                    row.get(0)
                })?;
            let address = crate::jobs::posting_address(address.as_deref().unwrap_or(link));
            let own = crate::apply::posting_address(&address).unwrap_or(address);
            write.execute("DELETE FROM application_drafts WHERE address = ?1", [own])?;
        }
        write.commit()
    }

    /// Records why Maverick could not apply to the posting at `link`, in place of any earlier reason.
    pub fn record_failure(&mut self, link: &str, failure: Failure, detail: &str) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO failures (link, failure, detail, failed_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (link) DO UPDATE SET failure = excluded.failure, detail = excluded.detail,
                 failed_at = excluded.failed_at",
            params![link, failure.as_str(), detail, Timestamp::now().to_string()],
        )?;
        Ok(())
    }

    pub fn clear_failure(&mut self, link: &str) -> Result<(), StoreError> {
        self.db.execute("DELETE FROM failures WHERE link = ?1", [link])?;
        Ok(())
    }

    /// Why Maverick could not apply, with what it said, by posting link.
    pub fn failures(&self) -> Result<HashMap<String, (Failure, String)>, StoreError> {
        let mut select = self.db.prepare("SELECT link, failure, detail FROM failures")?;
        select
            .query_map([], |row| {
                Ok((row.get(0)?, (stored(row, 1, Failure::parse)?, row.get(2)?)))
            })?
            .collect()
    }

    /// Adds an entry to the activity log.
    pub fn record_activity(&mut self, entry: &Activity) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO activity (at, address, title, kind, what, detail) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                entry.at.to_string(),
                entry.address,
                entry.title,
                entry.kind.as_str(),
                entry.what,
                entry.detail
            ],
        )?;
        Ok(())
    }

    /// Keeps the answers that did not go in at the first try on one form.
    pub fn record_first_try_failures(
        &mut self,
        at: Timestamp,
        address: &str,
        system: &str,
        failures: &[FirstTryFailure],
    ) -> Result<(), StoreError> {
        let write = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for failure in failures {
            write.execute(
                "INSERT INTO first_try_failures (at, address, system, title, problem, app_version)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    at.to_string(),
                    address,
                    system,
                    failure.title.trim(),
                    failure.problem,
                    env!("CARGO_PKG_VERSION")
                ],
            )?;
        }
        write.commit()
    }

    /// The latest `limit` entries of the activity log, the newest first.
    pub fn activity(&self, limit: usize) -> Result<Vec<Activity>, StoreError> {
        let mut select = self
            .db
            .prepare("SELECT at, address, title, kind, what, detail FROM activity ORDER BY id DESC LIMIT ?1")?;
        select
            .query_map([limit as i64], |row| {
                Ok(Activity {
                    at: stored(row, 0, |text| text.parse().ok())?,
                    address: row.get(1)?,
                    title: row.get(2)?,
                    kind: stored(row, 3, ActivityKind::parse)?,
                    what: row.get(4)?,
                    detail: row.get(5)?,
                })
            })?
            .collect()
    }

    /// The user's decisions, by posting link.
    pub fn decisions(&self) -> Result<HashMap<String, Decision>, StoreError> {
        let mut select = self.db.prepare("SELECT link, decision FROM decisions")?;
        select
            .query_map([], |row| Ok((row.get(0)?, stored(row, 1, Decision::parse)?)))?
            .collect()
    }

    /// Every posting, oldest first.
    pub fn postings(&self) -> Result<Vec<Posting>, StoreError> {
        let mut select = self.db.prepare(
            "SELECT link, found_at, source, company, title, location, email_subject, stage, score, variant, flags, notes,
                 address, sponsorship
             FROM postings ORDER BY found_at, id",
        )?;
        select
            .query_map([], |row| {
                Ok(Posting {
                    link: row.get(0)?,
                    found_at: stored(row, 1, |text| text.parse().ok())?,
                    source: row.get(2)?,
                    company: row.get(3)?,
                    title: row.get(4)?,
                    location: row.get(5)?,
                    email_subject: row.get(6)?,
                    stage: stored(row, 7, Stage::parse)?,
                    score: row.get(8)?,
                    variant: row.get(9)?,
                    flags: row.get(10)?,
                    notes: row.get(11)?,
                    address: row.get(12)?,
                    sponsorship: match row.get_ref(13)?.as_str_or_null()? {
                        Some(_) => Some(stored(row, 13, Sponsorship::parse)?),
                        None => None,
                    },
                })
            })?
            .collect()
    }

    /// Every application, in the order they were recorded.
    pub fn applications(&self) -> Result<Vec<Application>, StoreError> {
        let mut select = self
            .db
            .prepare("SELECT sheet_row, role, link, applied_on, status, notes FROM applications ORDER BY id")?;
        select
            .query_map([], |row| {
                Ok(Application {
                    sheet_row: row.get(0)?,
                    role: row.get(1)?,
                    link: row.get(2)?,
                    applied_on: stored(row, 3, |text| text.parse().ok())?,
                    status: stored(row, 4, ApplicationStatus::parse)?,
                    notes: row.get(5)?,
                })
            })?
            .collect()
    }

    pub fn summary(&self) -> Result<Summary, StoreError> {
        Ok(Summary {
            postings: self.counts("postings", "stage", Stage::ALL, Stage::as_str)?,
            applications: self.counts(
                "applications",
                "status",
                ApplicationStatus::ALL,
                ApplicationStatus::as_str,
            )?,
            applications_without_role: self.db.query_row(
                "SELECT count(*) FROM applications WHERE role IS NULL",
                [],
                |row| row.get(0),
            )?,
            hiring_posts: self.counts("hiring_posts", "outreach", Outreach::ALL, Outreach::as_str)?,
        })
    }

    /// One count per state, in the order the states are declared. `table` and `column` are names from this file.
    fn counts<T: Copy>(
        &self,
        table: &str,
        column: &str,
        states: &[T],
        name: fn(T) -> &'static str,
    ) -> Result<Vec<(T, u32)>, StoreError> {
        let mut count = self
            .db
            .prepare(&format!("SELECT count(*) FROM {table} WHERE {column} = ?1"))?;
        states
            .iter()
            .map(|&state| Ok((state, count.query_row([name(state)], |row| row.get(0))?)))
            .collect()
    }
}

/// Reads a text column that this file wrote, such as a state name or a time.
pub(crate) fn stored<T>(row: &Row<'_>, column: usize, parse: impl Fn(&str) -> Option<T>) -> Result<T, StoreError> {
    let text: String = row.get(column)?;
    parse(&text).ok_or_else(|| {
        StoreError::FromSqlConversionFailure(
            column,
            Type::Text,
            format!("{text:?} is not a value this version of Maverick wrote").into(),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openers_racing_on_a_new_database_each_get_the_whole_schema() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("maverick.db");
        let openers: Vec<_> = (0..8)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || Store::open(&path).map(|_| ()).map_err(|error| error.to_string()))
            })
            .collect();
        for opener in openers {
            assert_eq!(opener.join().unwrap(), Ok(()));
        }
    }

    #[test]
    fn a_failure_is_kept_until_it_is_cleared_and_a_new_one_replaces_it() {
        let scratch = tempfile::tempdir().unwrap();
        let mut store = Store::open(&scratch.path().join("maverick.db")).unwrap();
        store
            .record_failure("p/1", Failure::Unfillable, "a company site")
            .unwrap();
        store
            .record_failure("p/2", Failure::Failed, "the page did not load")
            .unwrap();
        store
            .record_failure("p/2", Failure::Closed, "this posting is closed")
            .unwrap();
        let failures = store.failures().unwrap();
        assert_eq!(failures["p/1"], (Failure::Unfillable, "a company site".to_owned()));
        assert_eq!(failures["p/2"], (Failure::Closed, "this posting is closed".to_owned()));
        store.clear_failure("p/1").unwrap();
        assert_eq!(store.failures().unwrap().len(), 1);
    }

    #[test]
    fn the_activity_log_gives_back_its_latest_entries_newest_first() {
        let scratch = tempfile::tempdir().unwrap();
        let mut store = Store::open(&scratch.path().join("maverick.db")).unwrap();
        let opened = Activity::now(
            "p/1",
            "Engineer at Example Co",
            ActivityKind::Opened,
            "Opened the form.",
        );
        let filled = Activity::now(
            "p/1",
            "Engineer at Example Co",
            ActivityKind::Filled,
            "Filled 3 fields.",
        )
        .with_detail("Email: from your answers");
        let failed = Activity::now(
            "p/2",
            "Designer at Example Co",
            ActivityKind::Failed,
            "The posting is closed.",
        );
        for entry in [&opened, &filled, &failed] {
            store.record_activity(entry).unwrap();
        }
        assert_eq!(store.activity(2).unwrap(), [failed, filled]);
    }

    #[test]
    fn a_recorded_submit_clears_the_posting_s_error() {
        let scratch = tempfile::tempdir().unwrap();
        let mut store = Store::open(&scratch.path().join("maverick.db")).unwrap();
        store.record_failure("p/1", Failure::Failed, "the tab closed").unwrap();
        store
            .record_application(
                &["p/1".to_owned()],
                &Application::submitted_today("Engineer at Example Co", "p/1"),
            )
            .unwrap();
        assert!(store.failures().unwrap().is_empty());
    }

    #[test]
    fn the_fifth_migration_keeps_the_hiring_posts_and_lets_them_be_typed() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("maverick.db");
        {
            let db = Connection::open(&path).unwrap();
            for migration in &MIGRATIONS[..3] {
                db.execute_batch(migration).unwrap();
            }
            db.pragma_update(None, "user_version", 3).unwrap();
            db.execute(
                "INSERT INTO hiring_posts (post_link, role, found_at, poster, company, score, variant, outreach, notes)
                 VALUES ('https://example.test/post/1', 'Backend Engineer', '2026-11-20T17:00:00Z', 'Sam Poster',
                     'Example Co', 81, 'Backend/Infra', 'replied', 'a note')",
                [],
            )
            .unwrap();
        }
        let store = Store::open(&path).unwrap();
        let version: u32 = store
            .db
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, MIGRATIONS.len() as u32);
        let kept: (String, String, Option<String>) = store
            .db
            .query_row("SELECT post_link, outreach, notes FROM hiring_posts", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap();
        assert_eq!(
            kept,
            (
                "https://example.test/post/1".to_owned(),
                "replied".to_owned(),
                Some("a note".to_owned())
            )
        );
        store
            .db
            .execute("UPDATE hiring_posts SET outreach = 'typed'", [])
            .unwrap();
    }

    #[test]
    fn failed_reads_are_counted_for_each_posting_and_keep_the_last_time() {
        let scratch = tempfile::tempdir().unwrap();
        let mut store = Store::open(&scratch.path().join("maverick.db")).unwrap();
        let (first, second): (Timestamp, Timestamp) = (
            "2026-11-10T12:00:00Z".parse().unwrap(),
            "2026-11-11T12:00:00Z".parse().unwrap(),
        );
        let (one, two) = ("https://example.test/1".to_owned(), "https://example.test/2".to_owned());
        store.record_failed_reads(&[one.clone(), two.clone()], first).unwrap();
        store.record_failed_reads(std::slice::from_ref(&one), second).unwrap();
        let reads = store.failed_reads().unwrap();
        assert_eq!(
            reads[&one],
            FailedReads {
                times: 2,
                last_at: second
            }
        );
        assert_eq!(
            reads[&two],
            FailedReads {
                times: 1,
                last_at: first
            }
        );
    }

    #[test]
    fn found_posts_by_someone_at_another_company_move_to_rejected() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("maverick.db");
        let before = 12;
        {
            let db = Connection::open(&path).unwrap();
            for migration in &MIGRATIONS[..before] {
                db.execute_batch(migration).unwrap();
            }
            db.pragma_update(None, "user_version", before as u32).unwrap();
            for (n, outreach, notes) in [
                (
                    1,
                    "not_started",
                    "Poster check failed: the headline (Recruiter at Agency) names another employer",
                ),
                (
                    2,
                    "not_started",
                    "Poster check unclear: the headline (Recruiter) names no employer; no draft",
                ),
                (
                    3,
                    "not_started",
                    "Added by you; Poster check failed: the headline (Recruiter at Agency)",
                ),
                (
                    4,
                    "drafted",
                    "Poster check failed: the headline (Recruiter at Agency) names another employer",
                ),
                (5, "not_started", "From the tracker"),
            ] {
                let link = format!("https://example.test/post/{n}");
                db.execute(
                    "INSERT INTO hiring_posts (post_link, role, found_at, poster, company, score, variant, outreach, notes)
                     VALUES (?1, 'Backend Engineer', '2026-11-20T17:00:00Z', 'Sam Poster', 'Example Co', 81,
                         'Backend/Infra', ?2, ?3)",
                    params![link, outreach, notes],
                )
                .unwrap();
                // Maverick read each of them, so the later migration for unread posts leaves them alone.
                db.execute(
                    "INSERT INTO post_readings (post_link, poster, poster_url, headline, degree, text, read_at)
                     VALUES (?1, 'Sam Poster', NULL, 'Recruiter at Agency', NULL, 'Hiring.', '2026-11-20T17:00:00Z')",
                    [&link],
                )
                .unwrap();
            }
        }
        let store = Store::open(&path).unwrap();
        let states: Vec<String> = store
            .db
            .prepare("SELECT outreach FROM hiring_posts ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        // A post the user added or already drafted for stays where it was.
        assert_eq!(states, ["skipped", "skipped", "not_started", "drafted", "not_started"]);
    }

    #[test]
    fn found_posts_maverick_never_read_move_to_rejected() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("maverick.db");
        let before = 13;
        {
            let db = Connection::open(&path).unwrap();
            for migration in &MIGRATIONS[..before] {
                db.execute_batch(migration).unwrap();
            }
            db.pragma_update(None, "user_version", before as u32).unwrap();
            db.execute_batch(
                "INSERT INTO hiring_posts (post_link, role, found_at, poster, company, score, variant, outreach, notes)
                 VALUES
                     ('https://example.test/post/1', 'Engineer', '2026-11-20T17:00:00Z', 'Sam', 'Example Co', 81,
                         'R', 'not_started', 'From the sheet'),
                     ('https://example.test/post/2', 'Engineer', '2026-11-20T17:00:00Z', 'Ada', 'Example Co', 81,
                         'R', 'not_started', NULL),
                     ('https://example.test/post/3', 'Engineer', '2026-11-20T17:00:00Z', 'Bo', 'Example Co', 81,
                         'R', 'sent', 'From the sheet');
                 INSERT INTO post_readings (post_link, poster, poster_url, headline, degree, text, read_at)
                 VALUES ('https://example.test/post/2', 'Ada', 'https://www.linkedin.com/in/ada/',
                     'Engineer at Example Co', '2nd', 'We are hiring.', '2026-11-20T17:00:00Z');",
            )
            .unwrap();
        }
        let store = Store::open(&path).unwrap();
        let states: Vec<String> = store
            .db
            .prepare("SELECT outreach FROM hiring_posts ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        // A post Maverick read stays in Found, and a note already sent stays sent.
        assert_eq!(states, ["skipped", "not_started", "sent"]);
    }

    #[test]
    fn drafts_made_before_inmail_survive_and_an_inmail_can_be_stored() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("maverick.db");
        {
            let db = Connection::open(&path).unwrap();
            for migration in &MIGRATIONS[..6] {
                db.execute_batch(migration).unwrap();
            }
            db.pragma_update(None, "user_version", 6).unwrap();
            db.execute(
                "INSERT INTO outreach_drafts (about_kind, about, person, headline, profile_url, slot, text, status,
                     created_at, updated_at)
                 VALUES ('posting', 'https://example.test/p/1', 'Bo Sample', 'Engineer', 'https://www.linkedin.com/in/bo/',
                     'note', 'Hi Bo.', 'typed', '2026-11-20T17:00:00Z', '2026-11-21T17:00:00Z')",
                [],
            )
            .unwrap();
        }
        let store = Store::open(&path).unwrap();
        let kept: (i64, String, String, Option<String>) = store
            .db
            .query_row("SELECT id, slot, status, subject FROM outreach_drafts", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap();
        assert_eq!(kept, (1, "note".to_owned(), "typed".to_owned(), None));
        store
            .db
            .execute(
                "UPDATE outreach_drafts SET slot = 'inmail', subject = 'About the role'",
                [],
            )
            .unwrap();
        assert!(
            store
                .db
                .execute("UPDATE outreach_drafts SET slot = 'letter'", [])
                .is_err()
        );
    }
}
