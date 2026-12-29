//! The scoring run: marks repeats and clear misfits from the row alone, then reads each
//! remaining posting's description and asks a model how well it fits the user.
//!
//! The model only reads the posting. The thresholds and hard rules that turn its reading
//! into a decision are code in this file, so they are tested and cannot drift.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::answers::Answers;
use crate::description::{self, Fetched, Source};
use crate::jobs::{Application, Posting, Sponsorship, Stage, posting_address};
use crate::limits::Limits;
use crate::providers::{self, Job};
use crate::rules::{SeenJobs, prefilter};
use crate::store::{FailedReads, Store, StoreError, stored};
use crate::voice::Voice;

/// A score at or above this, with no blocking flag, makes a posting ready to apply to.
pub const APPLY_SCORE: u8 = 75;
/// A score under this skips the posting.
pub const REVIEW_SCORE: u8 = 60;
/// Required years at or above this are flagged on a posting that is not skipped for them.
const NOTED_YEARS: u8 = 4;
/// The most descriptions one run reads. The rest stay found for the next run.
pub const RUN_CAP: usize = 30;
/// A posting whose description could not be read this many times is not tried again.
pub const READ_TRIES: u32 = 3;
/// The wait before a description that could not be read is tried again.
const READ_AGAIN: SignedDuration = SignedDuration::from_hours(24);
/// How many postings are read and judged at the same time.
const AT_ONCE: usize = 4;

/// The resume variants a posting can be matched to.
pub const VARIANTS: &[&str] = &["Backend/Infra", "ML Infra", "Agentic AI"];

/// The start of the notes on a posting that is ready to apply to.
pub const APPLY_READY: &str = "Apply-ready (>=75, no blocking flags) - needs your approval to submit.";

/// What the user is, and is looking for, as the model needs it.
#[derive(Clone, Debug, Default)]
pub struct Profile {
    /// The resume `background` is the text of.
    pub resume: PathBuf,
    pub background: Vec<String>,
    pub facts: Vec<String>,
    pub target: Vec<String>,
    /// How the user writes messages. Empty until `with_voice` reads it.
    pub voice: Voice,
    /// Which postings to take in. The defaults until `load` reads the user's.
    pub limits: Limits,
}

impl From<&Answers> for Profile {
    fn from(answers: &Answers) -> Self {
        Self {
            resume: answers.resume.clone(),
            background: answers.background.clone(),
            facts: answers.facts.clone(),
            target: answers.target.clone(),
            voice: answers.voice.clone(),
            limits: Limits::default(),
        }
    }
}

impl Profile {
    /// The profile in the answers file, with the voice file beside it when there is one.
    pub fn load(answers: &Path) -> Result<Self, String> {
        let mut profile = Self::from(&Answers::load(answers)?);
        profile.voice = Voice::load(&answers.with_file_name("voice.json"))?;
        profile.limits = Limits::load(answers);
        Ok(profile)
    }

    /// The profile in the answers file, or `None` when the file does not exist yet.
    pub fn load_optional(answers: &Path) -> Result<Option<Self>, String> {
        let Some(loaded) = Answers::load_optional(answers)? else {
            return Ok(None);
        };
        let mut profile = Self::from(&loaded);
        profile.voice = Voice::load(&answers.with_file_name("voice.json"))?;
        profile.limits = Limits::load(answers);
        Ok(Some(profile))
    }

    /// The profile a message about `about` is written from: its background is the text of the
    /// resume the message attaches. `self` is the answers file's profile.
    pub fn for_message(&self, database: &Path, about: &crate::outreach::About) -> Result<Self, String> {
        let resume = crate::resumes::file_for_message(database, about, &self.resume)?;
        Ok(Self {
            background: crate::resumes::background_of(&resume, &self.resume, &self.background)?,
            resume,
            ..self.clone()
        })
    }
}

/// What a run does to the found postings before any network call.
#[derive(Debug, Default)]
pub struct Plan {
    /// Postings that repeat another posting or an application, already marked.
    pub duplicates: Vec<Posting>,
    /// Postings the title and location rules skip, already marked.
    pub skipped: Vec<Posting>,
    /// Postings to read and score in this run, at most the cap.
    pub to_score: Vec<Posting>,
    /// Postings left for the next run because of the cap.
    pub waiting: usize,
    /// Postings whose address no source covers. They stay found.
    pub unreadable: usize,
    /// Postings whose description failed to read, and that wait a day before the next try.
    pub resting: usize,
    /// Postings whose description failed to read `READ_TRIES` times. They stay found.
    pub given_up: usize,
}

/// Sorts the found postings into repeats, rule skips, and the ones to score: those never tried
/// first, then those whose description could not be read before, each oldest first.
pub fn plan(
    postings: &[Posting],
    applications: &[Application],
    failed: &HashMap<String, FailedReads>,
    now: Timestamp,
    cap: usize,
) -> Plan {
    let mut again = Vec::new();
    let mut seen = SeenJobs::default();
    for posting in postings.iter().filter(|posting| posting.stage != Stage::Found) {
        seen.insert(&posting.company, &posting.title);
    }
    for role in applications.iter().filter_map(|sent| sent.role.as_deref()) {
        // A role is "Company - Title" in one cell. The key joins company and title, so this matches.
        seen.insert(role, "");
    }
    let mut plan = Plan::default();
    for posting in postings.iter().filter(|posting| posting.stage == Stage::Found) {
        if seen.insert(&posting.company, &posting.title) {
            plan.duplicates.push(Posting {
                stage: Stage::Duplicate,
                notes: Some("Duplicate - same company and title as an earlier posting or application".to_owned()),
                ..posting.clone()
            });
        } else if let Some(reason) = prefilter(&posting.title, posting.location.as_deref()) {
            plan.skipped.push(Posting {
                stage: Stage::Skipped,
                notes: Some(format!("Skipped - {reason}")),
                ..posting.clone()
            });
        } else if Source::of(&posting_address(&posting.link)).is_none() {
            plan.unreadable += 1;
        } else {
            match failed.get(&posting.link) {
                None => plan.to_score.push(posting.clone()),
                Some(reads) if reads.times >= READ_TRIES => plan.given_up += 1,
                Some(reads) if now.duration_since(reads.last_at) < READ_AGAIN => plan.resting += 1,
                Some(_) => again.push(posting.clone()),
            }
        }
    }
    plan.to_score.append(&mut again);
    plan.waiting = plan.to_score.len().saturating_sub(cap);
    plan.to_score.truncate(cap);
    plan
}

/// Whether a parsed requirement is required (minimum) or nice-to-have (preferred).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequirementKind {
    Minimum,
    Preferred,
}

/// One requirement parsed from the job description, scored 0..=100 against the applicant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequirementItem {
    pub kind: RequirementKind,
    pub text: String,
    pub score: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// One responsibility or team-work item parsed from the job description, scored 0..=100.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FitItem {
    pub text: String,
    pub score: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// The structured JD breakdown for one posting: Requirements (minimum & preferred) and The Work.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Breakdown {
    pub requirements: Vec<RequirementItem>,
    pub work: Vec<FitItem>,
}

impl Breakdown {
    pub fn is_empty(&self) -> bool {
        self.requirements.is_empty() && self.work.is_empty()
    }

    pub fn minimum(&self) -> impl Iterator<Item = &RequirementItem> {
        self.requirements
            .iter()
            .filter(|item| item.kind == RequirementKind::Minimum)
    }

    pub fn preferred(&self) -> impl Iterator<Item = &RequirementItem> {
        self.requirements
            .iter()
            .filter(|item| item.kind == RequirementKind::Preferred)
    }

    /// Average 0..=100 score across all parsed requirements, if any.
    pub fn average_requirements(&self) -> Option<u8> {
        average_score(self.requirements.iter().map(|item| item.score))
    }

    /// Average 0..=100 score across all parsed work items, if any.
    pub fn average_work(&self) -> Option<u8> {
        average_score(self.work.iter().map(|item| item.score))
    }

    /// Count of minimum requirements scoring below `REVIEW_SCORE` (60).
    pub fn missing_minimum(&self) -> usize {
        self.minimum().filter(|item| item.score < REVIEW_SCORE).count()
    }
}

fn average_score(scores: impl Iterator<Item = u8>) -> Option<u8> {
    let (mut sum, mut count) = (0u32, 0u32);
    for score in scores {
        sum += u32::from(score.min(100));
        count += 1;
    }
    (count > 0).then(|| (sum / count) as u8)
}

impl Store {
    /// Saves the structured JD breakdown for one posting, replacing any earlier one.
    pub fn save_breakdown(&self, posting_link: &str, breakdown: &Breakdown, at: Timestamp) -> Result<(), StoreError> {
        let requirements = serde_json::to_string(&breakdown.requirements).expect("requirements are plain JSON");
        let work = serde_json::to_string(&breakdown.work).expect("work items are plain JSON");
        self.db.execute(
            "INSERT INTO posting_breakdowns (posting_link, requirements, work, scored_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (posting_link) DO UPDATE SET
                 requirements = excluded.requirements,
                 work = excluded.work,
                 scored_at = excluded.scored_at",
            params![posting_link, requirements, work, at.to_string()],
        )?;
        Ok(())
    }

    /// Every saved JD breakdown, keyed by `posting_link`.
    pub fn breakdowns(&self) -> Result<HashMap<String, Breakdown>, StoreError> {
        let mut select = self
            .db
            .prepare("SELECT posting_link, requirements, work FROM posting_breakdowns")?;
        let mut out = HashMap::new();
        for row in select.query_map([], |row| {
            let link: String = row.get(0)?;
            let requirements: Vec<RequirementItem> = stored(row, 1, |text| serde_json::from_str(text).ok())?;
            let work: Vec<FitItem> = stored(row, 2, |text| serde_json::from_str(text).ok())?;
            Ok((link, Breakdown { requirements, work }))
        })? {
            let (link, breakdown) = row?;
            out.insert(link, breakdown);
        }
        Ok(out)
    }
}

/// What the model read in one posting.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Reading {
    pub score: u8,
    pub variant: String,
    pub reason: String,
    #[serde(deserialize_with = "sponsorship")]
    pub sponsorship: Sponsorship,
    pub citizenship_required: bool,
    pub min_years: Option<u8>,
    pub primarily_frontend: bool,
    pub us_location: bool,
    pub advisory: Vec<String>,
    #[serde(default)]
    pub requirements: Vec<RequirementItem>,
    #[serde(default)]
    pub work: Vec<FitItem>,
}

impl Reading {
    pub fn breakdown(&self) -> Breakdown {
        Breakdown {
            requirements: self
                .requirements
                .iter()
                .map(|item| RequirementItem {
                    kind: item.kind,
                    text: item.text.trim().to_owned(),
                    score: item.score.min(100),
                    note: item
                        .note
                        .as_deref()
                        .map(str::trim)
                        .filter(|note| !note.is_empty())
                        .map(str::to_owned),
                })
                .filter(|item| !item.text.is_empty())
                .collect(),
            work: self
                .work
                .iter()
                .map(|item| FitItem {
                    text: item.text.trim().to_owned(),
                    score: item.score.min(100),
                    note: item
                        .note
                        .as_deref()
                        .map(str::trim)
                        .filter(|note| !note.is_empty())
                        .map(str::to_owned),
                })
                .filter(|item| !item.text.is_empty())
                .collect(),
        }
    }
}

fn sponsorship<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Sponsorship, D::Error> {
    let text = String::deserialize(from)?;
    Sponsorship::parse(&text).ok_or_else(|| serde::de::Error::custom(format!("unknown sponsorship {text:?}")))
}

#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    Skip(String),
    Review,
    ApplyReady,
}

/// Turns the model's reading into a decision, with the blocking and advisory flags behind it.
pub fn decide(reading: &Reading, limits: Limits) -> (Decision, Vec<String>, Vec<String>) {
    let mut blocking = Vec::new();
    let mut advisory = reading.advisory.clone();
    if reading.sponsorship == Sponsorship::NoSponsorship {
        blocking.push("no sponsorship".to_owned());
    }
    if let Some(years) = reading.min_years.filter(|&years| years >= NOTED_YEARS) {
        advisory.insert(0, format!("{years} years required"));
    }
    let hard_skip = if reading.citizenship_required {
        Some("US citizenship or clearance required".to_owned())
    } else if let Some(years) = reading.min_years.filter(|&years| years >= limits.skip_years) {
        Some(format!("{years}+ years required"))
    } else if reading.primarily_frontend {
        Some("primarily frontend".to_owned())
    } else if !reading.us_location {
        Some("no location in the United States".to_owned())
    } else if reading.score < REVIEW_SCORE {
        Some(format!("{}, {}: {}", reading.score, reading.variant, reading.reason))
    } else {
        None
    };
    let decision = match hard_skip {
        Some(reason) => Decision::Skip(reason),
        None if reading.score >= APPLY_SCORE && blocking.is_empty() => Decision::ApplyReady,
        None => Decision::Review,
    };
    (decision, blocking, advisory)
}

/// The posting with the decision written into it, in the tracker's wording.
pub fn decided(posting: &Posting, reading: &Reading, address: Option<String>, limits: Limits) -> Posting {
    let (decision, blocking, advisory) = decide(reading, limits);
    let verdict = format!("{}, {}: {}", reading.score, reading.variant, reading.reason);
    let (stage, notes) = match decision {
        Decision::Skip(reason) => (Stage::Skipped, format!("Skipped - {reason}")),
        Decision::Review => (Stage::Review, format!("Review - {verdict}")),
        Decision::ApplyReady => (Stage::Review, format!("{APPLY_READY} {verdict}")),
    };
    Posting {
        stage,
        score: Some(reading.score),
        variant: Some(reading.variant.clone()),
        flags: flags(&blocking, &advisory),
        notes: Some(notes),
        address,
        sponsorship: Some(reading.sponsorship),
        ..posting.clone()
    }
}

fn flags(blocking: &[String], advisory: &[String]) -> Option<String> {
    let mut parts = Vec::new();
    if !blocking.is_empty() {
        parts.push(format!("Blocking: {}", blocking.join("; ")));
    }
    if !advisory.is_empty() {
        parts.push(format!("Advisory: {}", advisory.join("; ")));
    }
    (!parts.is_empty()).then(|| parts.join(". "))
}

/// One posting after its try at scoring.
pub struct Scored {
    pub posting: Posting,
    pub breakdown: Option<Breakdown>,
    /// The description could not be read. A model that failed does not count.
    pub unread: bool,
}

/// The links of the postings in `scored` whose description could not be read.
pub fn unread_links(scored: &[Scored]) -> Vec<String> {
    scored
        .iter()
        .filter(|one| one.unread)
        .map(|one| one.posting.link.clone())
        .collect()
}

/// Where to read a posting: its own address when a source covers it, else the page its link opens,
/// such as the Simplify copy of a posting on a site no source covers.
fn readable_address(posting: &Posting) -> String {
    posting
        .address
        .clone()
        .filter(|address| Source::of(address).is_some())
        .unwrap_or_else(|| posting_address(&posting.link))
}

/// Reads and judges one posting, returning the decided posting and its parsed JD breakdown.
pub async fn score_with_breakdown(posting: Posting, profile: &Profile) -> Scored {
    let description = match description::fetch(&readable_address(&posting)).await {
        Ok(Fetched::Open(description)) => description,
        Ok(Fetched::Closed) => {
            return Scored {
                posting: Posting {
                    stage: Stage::Skipped,
                    flags: Some("Blocking: posting closed".to_owned()),
                    notes: Some("Skipped - posting closed".to_owned()),
                    ..posting
                },
                breakdown: None,
                unread: false,
            };
        }
        Err(error) => {
            return Scored {
                posting: not_scored(posting, &format!("could not read the posting: {error}")),
                breakdown: None,
                unread: true,
            };
        }
    };
    let (posting, breakdown) = judge_with_breakdown(posting, &description, profile).await;
    Scored {
        posting,
        breakdown,
        unread: false,
    }
}

/// Reads and judges one posting. A failure leaves it found, with the reason in its notes,
/// so the next run tries again.
pub async fn score(posting: Posting, profile: &Profile) -> Posting {
    score_with_breakdown(posting, profile).await.posting
}

/// Judges one posting whose description is already read, returning both posting and breakdown.
pub async fn judge_with_breakdown(
    posting: Posting,
    description: &description::Description,
    profile: &Profile,
) -> (Posting, Option<Breakdown>) {
    match read(&posting, description, profile).await {
        Ok(reading) => {
            // An address intake already knows is better than one followed from a redirect.
            let address = posting.address.clone().or_else(|| description.address.clone());
            let breakdown = reading.breakdown();
            let breakdown = (!breakdown.is_empty()).then_some(breakdown);
            (decided(&posting, &reading, address, profile.limits), breakdown)
        }
        Err(error) => (not_scored(posting, &error), None),
    }
}

/// Judges one posting whose description is already read.
pub async fn judge(posting: Posting, description: &description::Description, profile: &Profile) -> Posting {
    judge_with_breakdown(posting, description, profile).await.0
}

/// Parses and scores the full JD of one posting on demand, saving the breakdown in `database`.
pub async fn analyze_posting(
    database: &Path,
    posting_link: &str,
    company: &str,
    title: &str,
    address: &str,
    location: Option<&str>,
    profile: &Profile,
) -> Result<Breakdown, String> {
    let description = match description::fetch(address).await? {
        Fetched::Open(description) => description,
        Fetched::Closed => return Err("the posting is closed".into()),
    };
    let stub = Posting {
        link: posting_link.to_owned(),
        found_at: Timestamp::now(),
        source: String::new(),
        company: company.to_owned(),
        title: title.to_owned(),
        location: location.map(str::to_owned),
        email_subject: None,
        stage: Stage::Review,
        score: None,
        variant: None,
        flags: None,
        notes: None,
        address: Some(address.to_owned()),
        sponsorship: None,
    };
    let reading = read(&stub, &description, profile).await?;
    let breakdown = reading.breakdown();
    Store::open(database)
        .and_then(|store| store.save_breakdown(posting_link, &breakdown, Timestamp::now()))
        .map_err(|error| format!("the database failed: {error}"))?;
    Ok(breakdown)
}

fn not_scored(posting: Posting, why: &str) -> Posting {
    Posting {
        notes: Some(format!("Not scored yet: {why}")),
        ..posting
    }
}

/// Scores every posting, a few at a time, returning both the decided postings and their breakdowns.
pub async fn score_all_with_breakdowns(
    postings: Vec<Posting>,
    profile: Profile,
    mut done: impl FnMut(&Posting),
) -> Vec<Scored> {
    let profile = Arc::new(profile);
    let limit = Arc::new(Semaphore::new(AT_ONCE));
    let mut running = JoinSet::new();
    for posting in postings {
        let (profile, limit) = (profile.clone(), limit.clone());
        running.spawn(async move {
            let _turn = limit.acquire_owned().await.expect("the semaphore is never closed");
            score_with_breakdown(posting, &profile).await
        });
    }
    let mut scored = Vec::new();
    while let Some(finished) = running.join_next().await {
        let one = finished.expect("a scoring task does not panic");
        done(&one.posting);
        scored.push(one);
    }
    scored
}

/// Scores every posting, a few at a time, and calls `done` as each one finishes.
pub async fn score_all(postings: Vec<Posting>, profile: Profile, done: impl FnMut(&Posting)) -> Vec<Posting> {
    score_all_with_breakdowns(postings, profile, done)
        .await
        .into_iter()
        .map(|one| one.posting)
        .collect()
}

pub(crate) const INSTRUCTIONS: &str = "You read one job posting and judge how well it fits one applicant. \
You are given the applicant's resume, facts about them, and the jobs they are looking for. \
Score the fit from 0 to 100 against the resume and the target: \
90 to 100 means the level is right and the core of the job is work the resume shows; \
75 to 89 means a good fit with gaps a hiring manager would accept; \
60 to 74 means a partial fit worth a human look; \
under 60 means a poor fit, such as the wrong level, a stack the resume does not show, or a job that is not software engineering. \
The score is about the work and the level only. Do not lower it for sponsorship, citizenship, clearance, location \
or required years: those go in their own fields below and are handled separately. \
Judge like a recruiter screening for a phone call, not like a final interviewer: a job at a target level and in a target kind of work, \
where the resume shows most of the core skills, scores 75 or more. A listed tool or language the resume lacks costs a few points, not a band, \
unless the job is built around it. \
Pick the resume variant whose focus fits the job best: Backend/Infra for backend, platform, distributed systems and cloud work; \
ML Infra for model serving, training infrastructure, GPUs and inference; Agentic AI for building LLM applications and agents. \
In reason, give the deciding match or mismatch in one short sentence. \
Read these facts from the posting text alone, and never guess: \
sponsorship is sponsors only when the posting says it sponsors work visas, no_sponsorship when it says it will not sponsor \
or requires work authorization without sponsorship now or in the future, and unknown otherwise. \
citizenship_required is true when the job requires US citizenship, permanent residency, a security clearance, or ITAR US-person status. \
min_years is the minimum years of professional experience the posting requires, the low end of a range, \
and null when it states none; preferred years do not count. \
primarily_frontend is true when most of the work is user interface work; full-stack work with real backend or infrastructure work is false. \
us_location is true when any listed location is in the United States or the job is remote within the United States, \
and also true when the posting lists no location. \
advisory lists short notes the applicant should know, such as relocation needed, days in the office, \
or a preferred qualification the resume lacks, each in under ten words. \
Leave out anything already covered by the other fields, and leave the list empty when nothing stands out. \
Also parse the full job description into two itemized lists, scoring each item from 0 to 100 against the applicant's resume and background \
(90-100 direct match, 70-89 strong transferable match, 40-69 partial match, 0-39 missing or gap): \
requirements lists every Minimum/Basic requirement (kind: minimum) and Preferred/Bonus qualification (kind: preferred) from the posting; \
work lists every core item from 'What you'll do', 'What the team does', or key responsibilities. \
Keep each item's text concise and faithful to the posting, and put a short note (under twelve words) saying what matches or what is missing, or null if self-evident. \
Ground the overall score and missing-piece notes in these itemized scores.";

pub(crate) fn reading_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "score": { "type": "integer", "minimum": 0, "maximum": 100 },
            "variant": { "type": "string", "enum": VARIANTS },
            "reason": { "type": "string" },
            "sponsorship": { "type": "string", "enum": Sponsorship::ALL.iter().map(|s| s.as_str()).collect::<Vec<_>>() },
            "citizenship_required": { "type": "boolean" },
            "min_years": { "type": ["integer", "null"], "minimum": 0, "maximum": 30 },
            "primarily_frontend": { "type": "boolean" },
            "us_location": { "type": "boolean" },
            "advisory": { "type": "array", "items": { "type": "string" } },
            "requirements": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "kind": { "type": "string", "enum": ["minimum", "preferred"] },
                        "text": { "type": "string" },
                        "score": { "type": "integer", "minimum": 0, "maximum": 100 },
                        "note": { "type": ["string", "null"] },
                    },
                    "required": ["kind", "text", "score", "note"],
                    "additionalProperties": false,
                },
            },
            "work": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "text": { "type": "string" },
                        "score": { "type": "integer", "minimum": 0, "maximum": 100 },
                        "note": { "type": ["string", "null"] },
                    },
                    "required": ["text", "score", "note"],
                    "additionalProperties": false,
                },
            },
        },
        "required": [
            "score", "variant", "reason", "sponsorship", "citizenship_required",
            "min_years", "primarily_frontend", "us_location", "advisory",
            "requirements", "work",
        ],
        "additionalProperties": false,
    })
}

fn request(posting: &Posting, description: &description::Description, profile: &Profile) -> String {
    let mut request = String::from("The applicant's resume:\n");
    for line in &profile.background {
        let _ = writeln!(request, "{line}");
    }
    request.push_str("\nFacts about the applicant:\n");
    for fact in &profile.facts {
        let _ = writeln!(request, "- {fact}");
    }
    request.push_str("\nThe jobs the applicant is looking for:\n");
    for line in &profile.target {
        let _ = writeln!(request, "- {line}");
    }
    let title = if description.title.is_empty() {
        &posting.title
    } else {
        &description.title
    };
    let location = description
        .location
        .as_deref()
        .or(posting.location.as_deref())
        .unwrap_or("not listed");
    let _ = write!(
        request,
        "\nThe posting:\nCompany: {}\nTitle: {title}\nLocation: {location}\n\n{}\n",
        posting.company, description.text
    );
    request
}

async fn read(posting: &Posting, description: &description::Description, profile: &Profile) -> Result<Reading, String> {
    let reply = providers::run(
        Job::Scoring,
        INSTRUCTIONS,
        request(posting, description, profile),
        &reading_schema(),
    )
    .await?;
    serde_json::from_value(reply).map_err(|error| format!("the model's reply was not in the agreed form: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::ApplicationStatus;

    fn posting(link: &str, company: &str, title: &str, stage: Stage) -> Posting {
        Posting {
            link: link.into(),
            found_at: "2026-11-01T00:00:00Z".parse().unwrap(),
            source: "Board".into(),
            company: company.into(),
            title: title.into(),
            location: Some("Austin, Texas, United States".into()),
            email_subject: None,
            stage,
            score: None,
            variant: None,
            flags: None,
            notes: None,
            address: None,
            sponsorship: None,
        }
    }

    fn reading(score: u8) -> Reading {
        Reading {
            score,
            variant: "Backend/Infra".into(),
            reason: "Go services on AWS match the resume".into(),
            sponsorship: Sponsorship::Unknown,
            citizenship_required: false,
            min_years: Some(2),
            primarily_frontend: false,
            us_location: true,
            advisory: vec![],
            requirements: vec![],
            work: vec![],
        }
    }

    const GREENHOUSE: &str = "https://job-boards.greenhouse.io/example/jobs/";

    #[test]
    fn the_plan_marks_repeats_and_rule_skips_and_caps_the_rest() {
        let postings = [
            posting(
                &format!("{GREENHOUSE}1"),
                "Example Co",
                "Backend Engineer",
                Stage::Review,
            ),
            posting(
                &format!("{GREENHOUSE}2"),
                "Example Co",
                "Backend Engineer",
                Stage::Found,
            ),
            posting(
                &format!("{GREENHOUSE}3"),
                "Sample Inc",
                "Staff Software Engineer",
                Stage::Found,
            ),
            posting(
                "https://careers.sample.com/42",
                "Sample Inc",
                "Platform Engineer",
                Stage::Found,
            ),
            posting(
                &format!("{GREENHOUSE}4"),
                "Sample Inc",
                "Software Engineer",
                Stage::Found,
            ),
            posting(
                &format!("{GREENHOUSE}5"),
                "Other LLC",
                "Infrastructure Engineer",
                Stage::Found,
            ),
            posting(&format!("{GREENHOUSE}6"), "Applied Co", "Data Engineer", Stage::Found),
            posting(
                &format!("{GREENHOUSE}7"),
                "Third Co",
                "Software Engineer II",
                Stage::Found,
            ),
        ];
        let applications = [Application {
            sheet_row: Some(2),
            role: Some("Applied Co - Data Engineer".into()),
            link: None,
            applied_on: "2026-10-01".parse().unwrap(),
            status: ApplicationStatus::Pending,
            notes: None,
        }];
        let plan = plan(&postings, &applications, &HashMap::new(), Timestamp::UNIX_EPOCH, 2);
        let links = |postings: &[Posting]| postings.iter().map(|p| p.link.clone()).collect::<Vec<_>>();
        assert_eq!(
            links(&plan.duplicates),
            [format!("{GREENHOUSE}2"), format!("{GREENHOUSE}6")]
        );
        assert!(plan.duplicates.iter().all(|p| p.stage == Stage::Duplicate));
        assert_eq!(links(&plan.skipped), [format!("{GREENHOUSE}3")]);
        assert_eq!(plan.skipped[0].notes.as_deref(), Some("Skipped - staff-level role"));
        assert_eq!(
            links(&plan.to_score),
            [format!("{GREENHOUSE}4"), format!("{GREENHOUSE}5")]
        );
        assert_eq!((plan.waiting, plan.unreadable), (1, 1));
    }

    #[test]
    fn postings_that_cannot_be_read_do_not_keep_new_ones_from_being_scored() {
        let link = |n: u32| format!("{GREENHOUSE}{n}");
        let postings: Vec<Posting> = (1..=5)
            .map(|n| posting(&link(n), &format!("Company {n}"), "Software Engineer", Stage::Found))
            .collect();
        let now: Timestamp = "2026-11-10T12:00:00Z".parse().unwrap();
        let failed = |times, hours| FailedReads {
            times,
            last_at: now - SignedDuration::from_hours(hours),
        };
        let reads = HashMap::from([
            (link(1), failed(1, 25)),
            (link(2), failed(1, 1)),
            (link(3), failed(READ_TRIES, 25)),
        ]);
        let links = |plan: &Plan| plan.to_score.iter().map(|p| p.link.clone()).collect::<Vec<_>>();

        let capped = plan(&postings, &[], &reads, now, 2);
        assert_eq!(links(&capped), [link(4), link(5)]);
        assert_eq!((capped.waiting, capped.resting, capped.given_up), (1, 1, 1));

        let roomy = plan(&postings, &[], &reads, now, 30);
        assert_eq!(links(&roomy), [link(4), link(5), link(1)]);
    }

    #[test]
    fn a_posting_on_a_site_no_source_covers_is_read_from_its_simplify_page() {
        let simplify = "https://simplify.jobs/p/0f3b8231-3a32-478a-b994-3441f4bb9401";
        let at = |address: &str| Posting {
            address: Some(address.to_owned()),
            ..posting(simplify, "Example Co", "Software Engineer", Stage::Found)
        };
        assert_eq!(
            readable_address(&at("https://example.bamboohr.com/careers/53/")),
            simplify
        );
        let covered = format!("{GREENHOUSE}1");
        assert_eq!(readable_address(&at(&covered)), covered);
    }

    #[test]
    fn scores_split_at_the_thresholds() {
        assert_eq!(decide(&reading(75), Limits::default()).0, Decision::ApplyReady);
        assert_eq!(decide(&reading(74), Limits::default()).0, Decision::Review);
        assert_eq!(decide(&reading(60), Limits::default()).0, Decision::Review);
        assert!(matches!(decide(&reading(59), Limits::default()).0, Decision::Skip(_)));
    }

    #[test]
    fn no_sponsorship_blocks_a_high_score_from_being_apply_ready() {
        let reading = Reading {
            sponsorship: Sponsorship::NoSponsorship,
            ..reading(90)
        };
        let (decision, blocking, _) = decide(&reading, Limits::default());
        assert_eq!(decision, Decision::Review);
        assert_eq!(blocking, ["no sponsorship"]);
    }

    #[test]
    fn hard_rules_skip_whatever_the_score() {
        let cases = [
            (
                Reading {
                    citizenship_required: true,
                    ..reading(95)
                },
                "US citizenship or clearance required",
            ),
            (
                Reading {
                    min_years: Some(5),
                    ..reading(95)
                },
                "5+ years required",
            ),
            (
                Reading {
                    primarily_frontend: true,
                    ..reading(95)
                },
                "primarily frontend",
            ),
            (
                Reading {
                    us_location: false,
                    ..reading(95)
                },
                "no location in the United States",
            ),
        ];
        for (reading, reason) in cases {
            assert_eq!(decide(&reading, Limits::default()).0, Decision::Skip(reason.into()));
        }
    }

    #[test]
    fn four_years_is_only_advisory() {
        let reading = Reading {
            min_years: Some(4),
            advisory: vec!["relocation needed".into()],
            ..reading(80)
        };
        let (decision, blocking, advisory) = decide(&reading, Limits::default());
        assert_eq!(decision, Decision::ApplyReady);
        assert!(blocking.is_empty());
        assert_eq!(advisory, ["4 years required", "relocation needed"]);

        // The user sets how many years skip a posting.
        let skip_at = |skip_years| Limits {
            skip_years,
            ..Limits::default()
        };
        assert_eq!(
            decide(&reading, skip_at(4)).0,
            Decision::Skip("4+ years required".into())
        );
        let six = Reading {
            min_years: Some(6),
            ..reading
        };
        let (decision, _, advisory) = decide(&six, skip_at(7));
        assert_eq!(decision, Decision::ApplyReady);
        assert_eq!(advisory[0], "6 years required");
    }

    #[test]
    fn the_decision_is_written_in_the_tracker_wording() {
        let found = posting(
            &format!("{GREENHOUSE}1"),
            "Example Co",
            "Backend Engineer",
            Stage::Found,
        );
        let ready = decided(
            &found,
            &Reading {
                min_years: Some(4),
                ..reading(82)
            },
            Some("https://jobs.example.com/1".into()),
            Limits::default(),
        );
        assert_eq!(ready.stage, Stage::Review);
        assert_eq!(ready.score, Some(82));
        assert_eq!(ready.variant.as_deref(), Some("Backend/Infra"));
        assert_eq!(ready.flags.as_deref(), Some("Advisory: 4 years required"));
        assert_eq!(
            ready.notes.as_deref(),
            Some(
                "Apply-ready (>=75, no blocking flags) - needs your approval to submit. \
                 82, Backend/Infra: Go services on AWS match the resume"
            )
        );
        assert_eq!(ready.address.as_deref(), Some("https://jobs.example.com/1"));
        assert_eq!(ready.sponsorship, Some(Sponsorship::Unknown));

        let blocked = decided(
            &found,
            &Reading {
                sponsorship: Sponsorship::NoSponsorship,
                advisory: vec!["onsite".into()],
                ..reading(70)
            },
            None,
            Limits::default(),
        );
        assert_eq!(
            blocked.flags.as_deref(),
            Some("Blocking: no sponsorship. Advisory: onsite")
        );
        assert!(blocked.notes.unwrap().starts_with("Review - 70, Backend/Infra:"));

        let low = decided(&found, &reading(40), None, Limits::default());
        assert_eq!(low.stage, Stage::Skipped);
        assert_eq!(
            low.notes.as_deref(),
            Some("Skipped - 40, Backend/Infra: Go services on AWS match the resume")
        );
    }

    #[test]
    fn the_model_reply_parses_into_a_reading() {
        let reply = json!({
            "score": 81, "variant": "ML Infra", "reason": "GPU serving matches",
            "sponsorship": "no_sponsorship", "citizenship_required": false, "min_years": null,
            "primarily_frontend": false, "us_location": true, "advisory": ["hybrid"],
        });
        let reading: Reading = serde_json::from_value(reply).unwrap();
        assert_eq!(reading.sponsorship, Sponsorship::NoSponsorship);
        assert_eq!(reading.min_years, None);
        let bad = json!({ "sponsorship": "maybe" });
        assert!(serde_json::from_value::<Reading>(bad).is_err());
    }

    #[test]
    fn load_optional_returns_none_when_answers_file_is_missing() {
        let scratch = tempfile::tempdir().unwrap();
        let missing = scratch.path().join("answers.json");
        assert!(Profile::load_optional(&missing).unwrap().is_none());
    }

    #[test]
    fn breakdown_parses_scores_and_round_trips_in_store() {
        let reply = json!({
            "score": 82,
            "variant": "Backend/Infra",
            "reason": "Rust and distributed systems match well.",
            "sponsorship": "unknown",
            "citizenship_required": false,
            "min_years": 2,
            "primarily_frontend": false,
            "us_location": true,
            "advisory": ["Kubernetes preferred"],
            "requirements": [
                {
                    "kind": "minimum",
                    "text": "2+ years of Rust or Go backend services",
                    "score": 92,
                    "note": "Direct match from systems projects"
                },
                {
                    "kind": "minimum",
                    "text": "Experience operating Kafka at scale",
                    "score": 35,
                    "note": "Missing production Kafka operations"
                },
                {
                    "kind": "preferred",
                    "text": "Kubernetes operator development",
                    "score": 65,
                    "note": "Basic k8s deployment experience"
                }
            ],
            "work": [
                {
                    "text": "Design low-latency storage APIs",
                    "score": 88,
                    "note": "Matches prior storage service work"
                },
                {
                    "text": "Own on-call reliability for ingestion pipelines",
                    "score": 74,
                    "note": null
                }
            ]
        });
        let reading: Reading = serde_json::from_value(reply).unwrap();
        let breakdown = reading.breakdown();
        assert_eq!(breakdown.minimum().count(), 2);
        assert_eq!(breakdown.preferred().count(), 1);
        assert_eq!(breakdown.missing_minimum(), 1);
        assert_eq!(breakdown.average_requirements(), Some(64));
        assert_eq!(breakdown.average_work(), Some(81));

        let scratch = tempfile::tempdir().unwrap();
        let store = Store::open(&scratch.path().join("maverick.db")).unwrap();
        let at: Timestamp = "2026-12-01T12:00:00Z".parse().unwrap();
        store
            .save_breakdown("https://example.com/jobs/1", &breakdown, at)
            .unwrap();
        let loaded = store.breakdowns().unwrap();
        assert_eq!(loaded.get("https://example.com/jobs/1"), Some(&breakdown));
    }
}
