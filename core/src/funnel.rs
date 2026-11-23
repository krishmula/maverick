//! One pass of the job funnel: find new postings, read email replies about applications, then
//! score what is found. It never submits.

use std::path::Path;

use jiff::Timestamp;

use crate::intake;
use crate::jobs::{Posting, Stage};
use crate::mail;
use crate::score::{self, APPLY_READY, Profile, RUN_CAP};
use crate::sheet::{Session, Snapshot};
use crate::store::{Store, StoreError};

/// The run happens from 8 AM until 11 PM Pacific time, when the user can act on what it finds.
pub fn in_hours(now: Timestamp) -> bool {
    let hour = now
        .in_tz("America/Los_Angeles")
        .expect("the time zone database has Pacific time")
        .hour();
    (8..23).contains(&hour)
}

/// What one pass did.
#[derive(Debug)]
pub struct Pass {
    /// New postings intake added. `Err` when the pull failed; scoring still ran.
    pub added: Result<usize, String>,
    pub duplicates: usize,
    pub skipped_by_rules: usize,
    pub scored: Vec<Posting>,
    pub waiting: usize,
    pub unreadable: usize,
    /// Decisions written to the live tracker. `None` when no tracker is linked.
    pub written: Option<Result<usize, String>>,
    /// What the email replies and Notify.careers emails brought. `Err` when the mail could not be read.
    pub mail: Result<mail::Report, String>,
    /// Cells the email replies changed in the live tracker. `None` when there was nothing to write.
    pub mail_written: Option<Result<usize, String>>,
}

impl Pass {
    pub fn apply_ready(&self) -> usize {
        self.scored
            .iter()
            .filter(|posting| {
                posting
                    .notes
                    .as_deref()
                    .is_some_and(|notes| notes.starts_with(APPLY_READY))
            })
            .count()
    }

    pub fn to_review(&self) -> usize {
        self.scored
            .iter()
            .filter(|posting| posting.stage == Stage::Review)
            .count()
            - self.apply_ready()
    }

    /// One line for a log or a status bar.
    pub fn summary(&self) -> String {
        let added = match &self.added {
            Ok(count) => format!("{count} new postings"),
            Err(error) => format!("no new postings ({error})"),
        };
        let failed = self
            .scored
            .iter()
            .filter(|posting| posting.stage == Stage::Found)
            .count();
        let mut line = format!(
            "{added}; {} scored ({} apply-ready, {} to review)",
            self.scored.len() - failed,
            self.apply_ready(),
            self.to_review()
        );
        if failed > 0 {
            line.push_str(&format!("; {failed} could not be scored"));
        }
        if self.waiting > 0 {
            line.push_str(&format!("; {} wait for the next run", self.waiting));
        }
        match &self.written {
            Some(Ok(count)) => line.push_str(&format!("; {count} written to the sheet")),
            Some(Err(error)) => line.push_str(&format!("; the sheet was not updated ({error})")),
            None => {}
        }
        match &self.mail {
            Ok(report) => line.push_str(&format!("; {}", report.summary())),
            Err(error) => line.push_str(&format!("; email was not read ({error})")),
        }
        match &self.mail_written {
            Some(Ok(count)) if *count > 0 => line.push_str(&format!("; {count} email changes written to the sheet")),
            Some(Err(error)) => line.push_str(&format!("; email changes were not written to the sheet ({error})")),
            _ => {}
        }
        line
    }
}

fn said(error: StoreError) -> String {
    format!("the database failed: {error}")
}

/// Reads the live tracker into the database when one is linked, pulls new postings, reads the
/// email, scores up to the cap, and writes every decision back to the sheet.
/// The store is opened only between network calls, so the app's own connection is never held up.
pub async fn run_once(database: &Path, profile: Profile, sheet: Option<Session>) -> Result<Pass, String> {
    let mut snapshot = read_tracker(database, sheet.as_ref()).await?;

    let known = Store::open(database).and_then(|store| store.postings()).map_err(said)?;
    let pulled = intake::pull(&known, Timestamp::now()).await;
    let added = match pulled {
        Ok(found) => Ok(Store::open(database)
            .and_then(|mut store| store.add_found(&found))
            .map_err(said)?),
        Err(error) => Err(error),
    };
    let mail = take_mail(database).await?;
    let mail_written = settle(database, sheet.as_ref(), &mut snapshot).await?;

    let mut store = Store::open(database).map_err(said)?;
    let plan = score::plan(
        &store.postings().map_err(said)?,
        &store.applications().map_err(said)?,
        RUN_CAP,
    );
    store.save_decisions(&plan.duplicates).map_err(said)?;
    store.save_decisions(&plan.skipped).map_err(said)?;
    drop(store);

    let scored = score::score_all(plan.to_score, profile, |_| {}).await;
    Store::open(database)
        .and_then(|mut store| store.save_decisions(&scored))
        .map_err(said)?;

    let written = match (&sheet, &snapshot) {
        (Some(session), Some(snapshot)) => {
            let decided: Vec<Posting> = plan
                .duplicates
                .iter()
                .chain(&plan.skipped)
                .chain(&scored)
                .cloned()
                .collect();
            Some(session.write_decisions(snapshot, &decided).await)
        }
        _ => None,
    };
    Ok(Pass {
        added,
        duplicates: plan.duplicates.len(),
        skipped_by_rules: plan.skipped.len(),
        scored,
        waiting: plan.waiting,
        unreadable: plan.unreadable,
        written,
        mail,
        mail_written,
    })
}

/// What the mail part of a pass did, on its own.
#[derive(Debug)]
pub struct MailPass {
    pub mail: Result<mail::Report, String>,
    pub written: Option<Result<usize, String>>,
}

/// Only the mail part of a pass: reads the tracker when one is linked, reads the email, and
/// writes what it changed to the database and the sheet.
pub async fn run_mail(database: &Path, sheet: Option<Session>) -> Result<MailPass, String> {
    let mut snapshot = read_tracker(database, sheet.as_ref()).await?;
    let mail = take_mail(database).await?;
    let written = settle(database, sheet.as_ref(), &mut snapshot).await?;
    Ok(MailPass { mail, written })
}

/// Reads the linked tracker into the database. The sheet is the source of truth.
async fn read_tracker(database: &Path, sheet: Option<&Session>) -> Result<Option<Snapshot>, String> {
    let Some(session) = sheet else {
        return Ok(None);
    };
    let snapshot = session.read().await?;
    Store::open(database)
        .and_then(|mut store| store.save_tracker(&snapshot.tracker))
        .map_err(said)?;
    Ok(Some(snapshot))
}

/// Reads new email and records what it found. A failed read is reported, not fatal.
async fn take_mail(database: &Path) -> Result<Result<mail::Report, String>, String> {
    match mail::read(database, Timestamp::now()).await {
        Ok(read) => {
            let added = Store::open(database)
                .and_then(|mut store| store.record_mail(&read))
                .map_err(said)?;
            Ok(Ok(mail::Report::from_read(read, added)))
        }
        Err(error) => Ok(Err(error)),
    }
}

/// Brings the sheet and the database up to date with what intake and the email found:
/// new postings become rows, and each reply's change goes into the database and then the sheet.
/// Returns what was written to the sheet, `None` when nothing needed writing.
async fn settle(
    database: &Path,
    sheet: Option<&Session>,
    snapshot: &mut Option<Snapshot>,
) -> Result<Option<Result<usize, String>>, String> {
    let (Some(session), Some(read)) = (sheet, snapshot.as_ref()) else {
        Store::open(database)
            .and_then(|mut store| store.apply_replies(true))
            .map_err(said)?;
        return Ok(None);
    };
    // Every posting intake or the email found goes into the sheet, including any an earlier pass could not add.
    let missing: Vec<Posting> = Store::open(database)
        .and_then(|store| store.postings())
        .map_err(said)?
        .into_iter()
        .filter(|posting| [intake::SOURCE, mail::NOTIFY_SOURCE].contains(&posting.source.as_str()))
        .filter(|posting| !read.rows.contains_key(&posting.link))
        .collect();
    if !missing.is_empty() {
        session.append_found(read, &missing).await?;
        // Read again, so the new rows have row numbers for their decisions.
        *snapshot = Some(session.read().await?);
    }
    let read = snapshot.as_ref().expect("the snapshot was just read");
    let pending = Store::open(database)
        .and_then(|mut store| store.apply_replies(false))
        .map_err(said)?;
    if pending.is_empty() {
        return Ok(None);
    }
    let written = session.write_replies(read, &pending).await;
    if written.is_ok() {
        Store::open(database)
            .and_then(|mut store| store.mark_synced(&pending))
            .map_err(said)?;
    }
    Ok(Some(written))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_summary_counts_only_postings_that_were_scored() {
        let posting = |stage: Stage, notes: &str| Posting {
            link: "https://simplify.jobs/p/1".into(),
            found_at: "2026-11-22T17:00:00Z".parse().unwrap(),
            source: "Simplify".into(),
            company: "Example Co".into(),
            title: "Engineer".into(),
            location: None,
            email_subject: None,
            stage,
            score: None,
            variant: None,
            flags: None,
            notes: Some(notes.into()),
            address: None,
            sponsorship: None,
        };
        let pass = Pass {
            added: Ok(3),
            duplicates: 0,
            skipped_by_rules: 0,
            scored: vec![
                posting(Stage::Review, &format!("{APPLY_READY} 80, Backend/Infra: fits")),
                posting(Stage::Review, "Review - 65, Backend/Infra: partial"),
                posting(Stage::Skipped, "Skipped - 40"),
                posting(Stage::Found, "Not scored yet: offline"),
            ],
            waiting: 2,
            unreadable: 0,
            written: None,
            mail: Ok(mail::Report::default()),
            mail_written: None,
        };
        assert_eq!(
            pass.summary(),
            "3 new postings; 3 scored (1 apply-ready, 1 to review); 1 could not be scored; 2 wait for the next run; \
             email: nothing new"
        );
        let failed_pull = Pass {
            added: Err("GitHub answered the Simplify list with status 503".into()),
            scored: Vec::new(),
            waiting: 0,
            written: Some(Ok(4)),
            mail: Err("Gmail answered with status 503".into()),
            mail_written: Some(Ok(2)),
            ..pass
        };
        assert_eq!(
            failed_pull.summary(),
            "no new postings (GitHub answered the Simplify list with status 503); 0 scored (0 apply-ready, 0 to review); \
             4 written to the sheet; email was not read (Gmail answered with status 503); \
             2 email changes written to the sheet"
        );
    }

    #[test]
    fn the_run_keeps_to_daytime_pacific_hours() {
        // 2026-11-22 is in standard time, eight hours behind UTC.
        let at = |utc: &str| in_hours(utc.parse().unwrap());
        assert!(!at("2026-11-22T15:59:00Z"));
        assert!(at("2026-11-22T16:00:00Z"));
        assert!(at("2026-11-23T06:59:00Z"));
        assert!(!at("2026-11-23T07:00:00Z"));
    }
}
