//! Auto-apply approves new apply-ready postings within the user's scope and permits submission
//! of approved applications there.
use crate::jobs::{Decision, Posting, Stage};
use crate::platform::Platform;
use crate::score::{APPLY_SCORE, REVIEW_SCORE};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// Where the switch is kept: a file next to the database that says `off`, or `on`, since
/// when, and `backlog` while Maverick also applies to the backlog.
fn switch_file(database: &Path) -> Option<PathBuf> {
    Some(database.parent()?.join("auto-apply-jobs"))
}

/// Whether auto-apply is on. It is off until the user turns it on.
pub fn is_on(database: &Path) -> bool {
    saved_switch(database).is_some_and(|saved| saved.split_whitespace().next() == Some("on"))
}

/// When the user turned Auto-apply on, or `None` while it is off. Postings found before then are
/// the backlog, which waits until the user starts on it.
pub fn on_since(database: &Path) -> Option<Timestamp> {
    let saved = saved_switch(database)?;
    let mut words = saved.split_whitespace();
    (words.next() == Some("on")).then(|| words.next()?.parse().ok())?
}

/// Whether Maverick also applies to the backlog. Turning Auto-apply off ends it.
pub fn on_backlog(database: &Path) -> bool {
    is_on(database) && saved_switch(database).is_some_and(|saved| saved.split_whitespace().nth(2) == Some("backlog"))
}

/// Starts or stops applying to the backlog. It does nothing while Auto-apply is off.
pub fn set_on_backlog(database: &Path, on: bool) -> std::io::Result<()> {
    let (Some(file), Some(since)) = (switch_file(database), on_since(database)) else {
        return Ok(());
    };
    std::fs::write(file, format!("on {since}{}", if on { " backlog" } else { "" }))
}

fn saved_switch(database: &Path) -> Option<String> {
    std::fs::read_to_string(switch_file(database)?).ok()
}

pub fn set_on(database: &Path, on: bool) -> std::io::Result<()> {
    let file = switch_file(database).ok_or_else(|| std::io::Error::other("the database has no directory"))?;
    let saved = if on {
        format!("on {}", Timestamp::now())
    } else {
        "off".to_owned()
    };
    std::fs::write(file, saved)
}

/// How far one press moves the lowest score.
const SCORE_STEP: u8 = 5;
/// The highest the user can set the lowest score.
const MOST_MIN_SCORE: u8 = 95;

/// Which postings auto-apply acts on: those scored high enough, on a chosen platform, at a
/// company not left out.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Scope {
    pub platforms: BTreeSet<Platform>,
    /// Companies auto-apply leaves alone, as the postings name them.
    pub left_out: BTreeSet<String>,
    /// The lowest score Auto-apply approves without the user.
    #[serde(default = "default_min_score")]
    pub min_score: u8,
}

fn default_min_score() -> u8 {
    APPLY_SCORE
}

/// Until the user chooses, auto-apply covers the platforms Maverick can fill, at every company.
impl Default for Scope {
    fn default() -> Self {
        Self {
            platforms: Platform::ALL
                .into_iter()
                .filter(|platform| platform.fillable())
                .collect(),
            left_out: BTreeSet::new(),
            min_score: APPLY_SCORE,
        }
    }
}

impl Scope {
    fn file(database: &Path) -> Option<PathBuf> {
        Some(database.parent()?.join("auto-apply-scope.json"))
    }

    /// Only a missing scope gets defaults. An unreadable exclusion must never grant permission.
    pub fn load(database: &Path) -> Self {
        if let Some(file) = Self::file(database) {
            match std::fs::read_to_string(file) {
                Ok(saved) => {
                    if let Ok(scope) = serde_json::from_str(&saved) {
                        return scope;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Self::default(),
                Err(_) => {}
            }
        }
        Self {
            platforms: BTreeSet::new(),
            left_out: BTreeSet::new(),
            min_score: APPLY_SCORE,
        }
    }

    pub fn save(&self, database: &Path) -> std::io::Result<()> {
        let file = Self::file(database).ok_or_else(|| std::io::Error::other("the database has no directory"))?;
        std::fs::write(file, serde_json::to_string_pretty(self)?)
    }

    pub fn includes_company(&self, company: &str) -> bool {
        let company = company.trim();
        !self.left_out.iter().any(|out| out.eq_ignore_ascii_case(company))
    }

    pub fn covers(&self, address: &str, company: &str) -> bool {
        self.platforms.contains(&Platform::of(address)) && self.includes_company(company)
    }

    /// Moves the lowest score one step. Postings under `REVIEW_SCORE` are skipped when they are
    /// scored, so it goes no lower.
    pub fn step_min_score(&mut self, up: bool) {
        let to = if up {
            self.min_score.saturating_add(SCORE_STEP)
        } else {
            self.min_score.saturating_sub(SCORE_STEP)
        };
        self.min_score = to.clamp(REVIEW_SCORE, MOST_MIN_SCORE);
    }

    pub fn toggle_platform(&mut self, platform: Platform) {
        if !self.platforms.remove(&platform) {
            self.platforms.insert(platform);
        }
    }

    pub fn toggle_company(&mut self, company: &str) {
        let company = company.trim();
        let before = self.left_out.len();
        self.left_out.retain(|out| !out.eq_ignore_ascii_case(company));
        if self.left_out.len() == before {
            self.left_out.insert(company.to_owned());
        }
    }
}

/// The companies with postings scored high enough still waiting for a decision, with how many each,
/// most first, then by name. Companies left out are listed too, so they can be brought back.
pub fn companies(postings: &[Posting], decisions: &HashMap<String, Decision>, scope: &Scope) -> Vec<(String, usize)> {
    let mut counts: HashMap<String, (String, usize)> = HashMap::new();
    for posting in postings {
        if posting.score.is_some_and(|score| score >= scope.min_score)
            && posting.stage == Stage::Review
            && !decisions.contains_key(&posting.link)
        {
            let name = posting.company.trim();
            counts
                .entry(name.to_lowercase())
                .or_insert_with(|| (name.to_owned(), 0))
                .1 += 1;
        }
    }
    for out in &scope.left_out {
        counts.entry(out.to_lowercase()).or_insert_with(|| (out.clone(), 0));
    }
    let mut listed: Vec<(String, usize)> = counts.into_values().collect();
    listed.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase())));
    listed
}

#[cfg(test)]
mod tests {
    use super::*;
    fn posting(link: &str, score: u8, stage: Stage) -> Posting {
        Posting {
            link: link.into(),
            found_at: "2026-11-22T17:00:00Z".parse().unwrap(),
            source: "Simplify".into(),
            company: "Example Co".into(),
            title: "Backend Engineer".into(),
            location: None,
            email_subject: None,
            stage,
            score: Some(score),
            variant: None,
            flags: None,
            notes: None,
            address: None,
            sponsorship: None,
        }
    }

    #[test]
    fn auto_apply_keeps_to_the_chosen_platforms_and_companies() {
        let at = |link: &str, company: &str, address: &str| Posting {
            company: company.into(),
            address: Some(address.into()),
            ..posting(link, 90, Stage::Review)
        };
        let postings = [
            at(
                "ashby",
                "Example Co",
                "https://jobs.ashbyhq.com/example/0f3b8231-3a32-478a-b994-3441f4bb9401",
            ),
            at("amazon", "Amazon", "https://www.amazon.jobs/en/jobs/123/engineer"),
            at("lever", "Lever Co", "https://jobs.lever.co/example/1"),
            at(
                "greenhouse",
                "Big Corp",
                "https://job-boards.greenhouse.io/example/jobs/123",
            ),
        ];
        let none = HashMap::new();
        let covered = |scope: &Scope| -> Vec<&str> {
            postings
                .iter()
                .filter(|posting| scope.covers(posting.address.as_deref().unwrap(), &posting.company))
                .map(|posting| posting.link.as_str())
                .collect()
        };
        let mut scope = Scope::default();
        assert_eq!(covered(&scope), ["ashby", "lever", "greenhouse"]);

        scope.toggle_platform(Platform::Lever);
        scope.toggle_company("big corp ");
        assert_eq!(covered(&scope), ["ashby"]);
        scope.toggle_platform(Platform::Lever);
        assert_eq!(covered(&scope), ["ashby", "lever"]);
        // Big Corp is left out but still listed once, under the posting's own name; a company
        // left out with nothing waiting is listed with none.
        scope.toggle_company("Gone Inc");
        let listed: Vec<(String, usize)> = companies(&postings, &none, &scope);
        let names: Vec<(&str, usize)> = listed.iter().map(|(name, count)| (name.as_str(), *count)).collect();
        assert_eq!(
            names,
            [
                ("Amazon", 1),
                ("Big Corp", 1),
                ("Example Co", 1),
                ("Lever Co", 1),
                ("Gone Inc", 0)
            ]
        );
        scope.toggle_company("gone inc");

        scope.toggle_company("Big Corp");
        assert!(scope.left_out.is_empty());

        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        assert_eq!(Scope::load(&database), Scope::default());
        for _ in 0..9 {
            scope.step_min_score(false);
        }
        assert_eq!(scope.min_score, REVIEW_SCORE);
        scope.save(&database).unwrap();
        assert_eq!(Scope::load(&database), scope);
        // A scope saved before the score could be set keeps the old one.
        std::fs::write(Scope::file(&database).unwrap(), r#"{"platforms":[],"left_out":[]}"#).unwrap();
        assert_eq!(Scope::load(&database).min_score, APPLY_SCORE);
        std::fs::write(Scope::file(&database).unwrap(), "{").unwrap();
        assert!(Scope::load(&database).platforms.is_empty());
    }

    #[test]
    fn the_switch_is_off_until_turned_on() {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        std::fs::write(scratch.path().join("auto-apply"), "on").unwrap();
        assert!(!is_on(&database));
        let before = Timestamp::now();
        set_on(&database, true).unwrap();
        assert!(is_on(&database));
        let since = on_since(&database).unwrap();
        assert!(since >= before);
        assert!(!on_backlog(&database));
        set_on_backlog(&database, true).unwrap();
        assert!(on_backlog(&database));
        assert_eq!(on_since(&database), Some(since));
        set_on(&database, false).unwrap();
        assert!(!on_backlog(&database));
        set_on_backlog(&database, true).unwrap();
        assert!(!is_on(&database));
        assert!(!is_on(&database));
        assert_eq!(on_since(&database), None);
    }
}
