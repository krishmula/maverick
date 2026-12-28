//! Counts of what happened on one Pacific day: postings found, decided and applied to, and hiring
//! posts found, rejected, drafted and sent.

use jiff::civil::Date;
use jiff::{SignedDuration, Timestamp};
use rusqlite::params;

use crate::store::{Store, StoreError};

/// What happened on one day. Every count covers only that day.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DayStats {
    /// Postings found, by source, most first.
    pub jobs_by_source: Vec<(String, u32)>,
    pub approved: u32,
    pub skipped: u32,
    /// Postings Maverick applied to.
    pub applied: u32,
    /// Approved postings Maverick could not apply to.
    pub errors: u32,
    /// Hiring posts the sweep found or the user added.
    pub posts_found: u32,
    /// Of those, the ones still in Found.
    pub posts_in_found: u32,
    /// Of those, the ones with a note drafted, typed or sent.
    pub posts_with_note: u32,
    /// Of those, the ones rejected because the poster does not clearly work at the hiring company.
    pub posts_poster_elsewhere: u32,
    /// Of those, the ones the sweep's rules skipped, such as a senior role or not a hiring post.
    pub posts_skipped: u32,
    /// Of those, the ones the user rejected.
    pub posts_rejected_by_you: u32,
    /// Drafts made today to hiring posts' authors.
    pub post_drafts: u32,
    /// Notes to hiring posts' authors marked sent today.
    pub post_notes_sent: u32,
}

impl DayStats {
    pub fn jobs_found(&self) -> u32 {
        self.jobs_by_source.iter().map(|(_, count)| count).sum()
    }
}

/// A source of postings that has sent none for longer than it usually goes.
#[derive(Clone, Debug, PartialEq)]
pub struct QuietSource {
    pub source: String,
    /// When its newest posting was found.
    pub last: Timestamp,
}

/// A question whose saved answer keeps failing at the first try on one application system.
#[derive(Clone, Debug, PartialEq)]
pub struct FailingQuestion {
    pub title: String,
    pub system: String,
    pub forms: u32,
}

/// On how many forms a first try fails before Maverick says so. One form can be odd by itself.
const FAILING_FORMS: u32 = 3;
const FAILING_WINDOW: SignedDuration = SignedDuration::from_hours(7 * 24);

/// How long a source may go without a posting before Maverick says it went quiet. Notify.careers
/// sends many a day; the SWE List digest comes once a day and skips some.
fn quiet_after(source: &str) -> SignedDuration {
    match source {
        "Notify.careers" => SignedDuration::from_hours(12),
        "SWE List" => SignedDuration::from_hours(48),
        _ => SignedDuration::from_hours(24),
    }
}

/// The first instant of `day` in Pacific time, and of the day after.
fn bounds(day: Date) -> (String, String) {
    let start = |day: Date| {
        day.in_tz("America/Los_Angeles")
            .expect("the time zone database has Pacific time")
            .timestamp()
            .to_string()
    };
    (start(day), start(day.tomorrow().expect("a day after today exists")))
}

impl Store {
    /// How many postings Maverick applied to on each of the `days` Pacific days that end with
    /// `last`, oldest first.
    pub fn applied_by_day(&self, last: Date, days: usize) -> Result<Vec<u32>, StoreError> {
        let mut counts = Vec::with_capacity(days);
        let mut day = last;
        for _ in 0..days {
            let (from, to) = bounds(day);
            counts.push(self.db.query_row(
                "SELECT COUNT(DISTINCT address) FROM activity
                 WHERE kind = 'applied' AND julianday(at) >= julianday(?1) AND julianday(at) < julianday(?2)",
                params![from, to],
                |row| row.get(0),
            )?);
            day = day.yesterday().expect("a day before this one exists");
        }
        counts.reverse();
        Ok(counts)
    }

    /// The sources whose newest posting is older than they usually go, as of `now`, quietest first.
    pub fn quiet_sources(&self, now: Timestamp) -> Result<Vec<QuietSource>, StoreError> {
        let newest: Vec<(String, String)> = self
            .db
            .prepare("SELECT source, MAX(found_at) FROM postings GROUP BY source")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let mut quiet: Vec<QuietSource> = newest
            .into_iter()
            .filter_map(|(source, last)| Some((source, last.parse::<Timestamp>().ok()?)))
            .filter(|(source, last)| now.duration_since(*last) > quiet_after(source))
            .map(|(source, last)| QuietSource { source, last })
            .collect();
        quiet.sort_by_key(|source| source.last);
        Ok(quiet)
    }

    /// The questions whose saved answer failed at the first try on several forms in the week before
    /// `now`, most forms first. Only this version of Maverick counts, so a fixed fault goes away.
    pub fn failing_questions(&self, now: Timestamp) -> Result<Vec<FailingQuestion>, StoreError> {
        self.db
            .prepare(
                "SELECT title, system, COUNT(DISTINCT address) AS forms FROM first_try_failures
                 WHERE at >= ?1 AND app_version = ?2
                 GROUP BY title, system HAVING forms >= ?3 ORDER BY forms DESC, title, system",
            )?
            .query_map(
                params![
                    (now - FAILING_WINDOW).to_string(),
                    env!("CARGO_PKG_VERSION"),
                    FAILING_FORMS
                ],
                |row| {
                    Ok(FailingQuestion {
                        title: row.get(0)?,
                        system: row.get(1)?,
                        forms: row.get(2)?,
                    })
                },
            )?
            .collect()
    }

    /// What happened on the Pacific day `day`.
    pub fn day_stats(&self, day: Date) -> Result<DayStats, StoreError> {
        let (from, to) = bounds(day);
        // Stored times differ in how many fraction digits they keep, so they are compared as times, not text.
        let within =
            |column: &str| format!("julianday({column}) >= julianday(?1) AND julianday({column}) < julianday(?2)");
        let count =
            |sql: String| -> Result<u32, StoreError> { self.db.query_row(&sql, params![from, to], |row| row.get(0)) };
        let jobs_by_source = self
            .db
            .prepare(&format!(
                "SELECT source, COUNT(*) FROM postings WHERE {} GROUP BY source ORDER BY COUNT(*) DESC, source",
                within("found_at")
            ))?
            .query_map(params![from, to], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let decided = |decision: &str| {
            count(format!(
                "SELECT COUNT(*) FROM decisions WHERE decision = '{decision}' AND {}",
                within("decided_at")
            ))
        };
        let posts = |extra: &str| {
            count(format!(
                "SELECT COUNT(*) FROM hiring_posts WHERE {} {extra}",
                within("found_at")
            ))
        };
        Ok(DayStats {
            jobs_by_source,
            approved: decided("approved")?,
            skipped: decided("skipped")?,
            applied: count(format!(
                "SELECT COUNT(DISTINCT address) FROM activity WHERE kind = 'applied' AND {}",
                within("at")
            ))?,
            errors: count(format!("SELECT COUNT(*) FROM failures WHERE {}", within("failed_at")))?,
            posts_found: posts("")?,
            posts_in_found: posts("AND outreach = 'not_started'")?,
            posts_with_note: posts("AND outreach IN ('drafted', 'typed', 'sent', 'replied')")?,
            posts_poster_elsewhere: posts("AND outreach = 'skipped' AND notes LIKE 'Poster check%'")?,
            posts_skipped: posts("AND outreach = 'skipped' AND notes LIKE 'Skipped - %'")?,
            posts_rejected_by_you: posts(
                "AND outreach = 'skipped' AND NOT coalesce(notes LIKE 'Poster check%' OR notes LIKE 'Skipped - %', 0)",
            )?,
            post_drafts: count(format!(
                "SELECT COUNT(*) FROM outreach_drafts WHERE about_kind = 'post' AND {}",
                within("created_at")
            ))?,
            post_notes_sent: count(format!(
                "SELECT COUNT(*) FROM outreach_drafts
                 WHERE about_kind = 'post' AND status IN ('sent', 'replied') AND {}",
                within("updated_at")
            ))?,
        })
    }
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;

    #[test]
    fn a_day_counts_only_what_happened_between_its_pacific_midnights() {
        let scratch = tempfile::tempdir().unwrap();
        let store = Store::open(&scratch.path().join("maverick.db")).unwrap();
        // Nov 30 in Pacific time runs from 08:00 UTC on Nov 30 to 08:00 UTC on Dec 1.
        for (n, source, found_at) in [
            (1, "Notify.careers", "2026-11-30T08:00:00Z"),
            (2, "Notify.careers", "2026-11-30T17:45:43.259232Z"),
            (3, "Simplify", "2026-12-01T07:59:59Z"),
            (4, "Simplify", "2026-11-30T07:59:59Z"),
            (5, "SWE List", "2026-12-01T08:00:00Z"),
        ] {
            store
                .db
                .execute(
                    "INSERT INTO postings (link, found_at, source, company, title, stage)
                     VALUES (?1, ?2, ?3, 'Example Co', 'Engineer', 'found')",
                    params![format!("https://jobs.example.com/{n}"), found_at, source],
                )
                .unwrap();
        }
        store
            .db
            .execute_batch(
                "INSERT INTO decisions VALUES
                     ('https://jobs.example.com/1', 'approved', '2026-11-30T18:00:00Z'),
                     ('https://jobs.example.com/2', 'skipped', '2026-11-30T18:00:00Z'),
                     ('https://jobs.example.com/4', 'approved', '2026-11-29T18:00:00Z');
                 INSERT INTO activity (at, address, title, kind, what, detail) VALUES
                     ('2026-11-30T19:00:00Z', 'https://jobs.example.com/1', 'Engineer', 'applied', 'applied', ''),
                     ('2026-11-30T19:05:00Z', 'https://jobs.example.com/1', 'Engineer', 'applied', 'applied', '');
                 INSERT INTO failures VALUES ('https://jobs.example.com/3', 'closed', 'closed', '2026-11-30T20:00:00Z');
                 INSERT INTO hiring_posts (post_link, role, found_at, poster, company, score, variant, outreach, notes)
                 VALUES
                     ('p1', 'Engineer', '2026-11-30T10:00:00Z', 'A', 'Example Co', 80, 'R', 'not_started', NULL),
                     ('p2', 'Engineer', '2026-11-30T10:00:00Z', 'B', 'Example Co', 80, 'R', 'skipped',
                         'Poster check failed: the headline (Recruiter at Agency) names another employer than Example Co'),
                     ('p3', 'Engineer', '2026-11-30T10:00:00Z', 'C', 'Example Co', 10, 'R', 'skipped',
                         'Skipped - senior roles only'),
                     ('p4', 'Engineer', '2026-11-30T10:00:00Z', 'D', 'Example Co', 80, 'R', 'drafted', NULL),
                     ('p5', 'Engineer', '2026-11-29T10:00:00Z', 'E', 'Example Co', 80, 'R', 'not_started', NULL),
                     ('p6', 'Engineer', '2026-11-30T10:00:00Z', 'F', 'Example Co', 80, 'R', 'skipped', NULL);
                 INSERT INTO outreach_drafts (about_kind, about, person, headline, profile_url, slot, text, status,
                     created_at, updated_at)
                 VALUES
                     ('post', 'p4', 'D', 'Engineer at Example Co', 'https://www.linkedin.com/in/d/', 'note', 'Hi',
                         'drafted', '2026-11-30T11:00:00Z', '2026-11-30T11:00:00Z'),
                     ('post', 'p5', 'E', 'Engineer at Example Co', 'https://www.linkedin.com/in/e/', 'note', 'Hi',
                         'sent', '2026-11-29T11:00:00Z', '2026-11-30T12:00:00Z'),
                     ('posting', 'https://jobs.example.com/1', 'F', 'Engineer', 'https://www.linkedin.com/in/f/',
                         'note', 'Hi', 'sent', '2026-11-30T11:00:00Z', '2026-11-30T12:00:00Z');",
            )
            .unwrap();

        let stats = store.day_stats(date(2026, 11, 30)).unwrap();

        assert_eq!(
            stats,
            DayStats {
                jobs_by_source: vec![("Notify.careers".into(), 2), ("Simplify".into(), 1)],
                approved: 1,
                skipped: 1,
                applied: 1,
                errors: 1,
                posts_found: 5,
                posts_in_found: 1,
                posts_with_note: 1,
                posts_poster_elsewhere: 1,
                posts_skipped: 1,
                posts_rejected_by_you: 1,
                post_drafts: 1,
                post_notes_sent: 1,
            }
        );
        assert_eq!(stats.jobs_found(), 3);
    }

    #[test]
    fn applications_are_counted_for_each_pacific_day_oldest_first() {
        let scratch = tempfile::tempdir().unwrap();
        let store = Store::open(&scratch.path().join("maverick.db")).unwrap();
        store
            .db
            .execute_batch(
                "INSERT INTO activity (at, address, title, kind, what, detail) VALUES
                     ('2026-11-28T19:00:00Z', 'https://jobs.example.com/1', 'Engineer', 'applied', 'applied', ''),
                     ('2026-11-30T19:00:00Z', 'https://jobs.example.com/2', 'Engineer', 'applied', 'applied', ''),
                     ('2026-11-30T19:05:00Z', 'https://jobs.example.com/2', 'Engineer', 'applied', 'applied', ''),
                     ('2026-11-30T21:00:00Z', 'https://jobs.example.com/3', 'Engineer', 'applied', 'applied', ''),
                     ('2026-11-30T22:00:00Z', 'https://jobs.example.com/4', 'Engineer', 'opened', 'opened', ''),
                     ('2026-12-01T07:00:00Z', 'https://jobs.example.com/5', 'Engineer', 'applied', 'applied', ''),
                     ('2026-12-01T09:00:00Z', 'https://jobs.example.com/6', 'Engineer', 'applied', 'applied', '');",
            )
            .unwrap();
        // 07:00 UTC on Dec 1 is still Nov 30 in Pacific time. A posting applied to twice counts once.
        assert_eq!(store.applied_by_day(date(2026, 11, 30), 4).unwrap(), [0, 1, 0, 3]);
        assert_eq!(store.applied_by_day(date(2026, 12, 1), 1).unwrap(), [1]);
    }

    #[test]
    fn a_question_that_fails_first_on_three_forms_is_named_until_the_version_changes() {
        let scratch = tempfile::tempdir().unwrap();
        let mut store = Store::open(&scratch.path().join("maverick.db")).unwrap();
        let now: Timestamp = "2026-12-28T08:00:00Z".parse().unwrap();
        let failed = |title: &str| crate::apply::FirstTryFailure {
            title: title.into(),
            problem: "no element".into(),
        };
        let mut add = |hours: i64, form: &str, system: &str, title: &str| {
            let at = now - SignedDuration::from_hours(hours);
            store
                .record_first_try_failures(at, form, system, &[failed(title)])
                .unwrap();
        };
        add(1, "a", "Greenhouse", "Degree");
        add(2, "b", "Greenhouse", "Degree");
        // The same form twice, another system, and a form from before the window.
        add(3, "b", "Greenhouse", "Degree");
        add(3, "c", "Lever", "Degree");
        add(200, "d", "Greenhouse", "Degree");
        assert_eq!(store.failing_questions(now).unwrap(), []);
        store
            .record_first_try_failures(now, "e", "Greenhouse", &[failed("Degree")])
            .unwrap();
        assert_eq!(
            store.failing_questions(now).unwrap(),
            [FailingQuestion {
                title: "Degree".into(),
                system: "Greenhouse".into(),
                forms: 3
            }]
        );
        store
            .db
            .execute("UPDATE first_try_failures SET app_version = '0.0.1'", [])
            .unwrap();
        assert_eq!(store.failing_questions(now).unwrap(), []);
    }

    #[test]
    fn a_source_is_quiet_once_its_newest_posting_is_older_than_it_usually_goes() {
        let scratch = tempfile::tempdir().unwrap();
        let store = Store::open(&scratch.path().join("maverick.db")).unwrap();
        for (n, source, found_at) in [
            (1, "Notify.careers", "2026-11-29T18:10:18Z"),
            (2, "Notify.careers", "2026-11-28T18:00:00Z"),
            (3, "SWE List", "2026-11-28T21:11:12Z"),
            (4, "Simplify", "2026-11-30T02:18:00.5Z"),
        ] {
            store
                .db
                .execute(
                    "INSERT INTO postings (link, found_at, source, company, title, stage)
                     VALUES (?1, ?2, ?3, 'Example Co', 'Engineer', 'found')",
                    params![format!("https://jobs.example.com/{n}"), found_at, source],
                )
                .unwrap();
        }
        let now: Timestamp = "2026-11-30T20:00:00Z".parse().unwrap();
        // Notify.careers went 26 hours, past its 12; SWE List 47, short of its 48; Simplify 18, short of 24.
        assert_eq!(
            store.quiet_sources(now).unwrap(),
            [QuietSource {
                source: "Notify.careers".into(),
                last: "2026-11-29T18:10:18Z".parse().unwrap()
            }]
        );
    }
}
