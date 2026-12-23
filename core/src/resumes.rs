//! The user's resumes, and which one an application sends.
//!
//! The library keeps a resume where the user saved it, so an edit to the file counts at once.
//! An application sends the resume the user picked for that posting, else the one marked for the
//! posting's variant, else the default. The answers file's resume is always in the library. What
//! the form says about the user's work comes from the resume the application sends.

use std::path::{Path, PathBuf};

use jiff::Timestamp;
use rusqlite::{OptionalExtension as _, params};

use crate::answers::{Answers, Work};
use crate::outreach::About;
use crate::store::{Store, StoreError};

/// One resume in the library.
#[derive(Clone, Debug, PartialEq)]
pub struct Resume {
    pub id: i64,
    /// The file's name without its extension, such as `Ada Example Backend`.
    pub name: String,
    /// Where the user added the file from.
    pub path: PathBuf,
    /// Maverick's own copy, so a file the user moves or deletes afterwards can still be sent.
    /// `None` for a store that has no folder to keep copies in.
    pub kept: Option<PathBuf>,
    /// The scoring variants this resume is meant for, such as `Backend/Infra`.
    pub variants: Vec<String>,
    pub is_default: bool,
}

impl Resume {
    /// The file an application sends: the user's own file while it is there, else Maverick's copy.
    pub fn file(&self) -> &Path {
        match &self.kept {
            Some(kept) if !self.path.is_file() && kept.is_file() => kept,
            _ => &self.path,
        }
    }

    pub fn is_missing(&self) -> bool {
        !self.file().is_file()
    }

    /// Copies the user's file into Maverick's folder when there is no copy or the file is newer.
    /// A copy that cannot be made is left for the next time, since the user's file still serves.
    fn keep_copy(&self) {
        let Some(kept) = &self.kept else { return };
        let changed = |path: &Path| path.metadata().and_then(|file| file.modified()).ok();
        let Some(theirs) = changed(&self.path).filter(|_| self.path.is_file()) else {
            return;
        };
        if changed(kept).is_some_and(|ours| ours >= theirs) {
            return;
        }
        if let Some(folder) = kept.parent() {
            let _ = std::fs::create_dir_all(folder).and_then(|()| std::fs::copy(&self.path, kept));
        }
    }
}

/// Why an application sends the resume it sends.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reason {
    /// The user picked it for this posting.
    Picked,
    /// It is marked for the variant scoring picked.
    Variant,
    Default,
}

/// The resume an application to a posting sends, and why.
#[derive(Clone, Debug, PartialEq)]
pub struct Pick<'a> {
    pub resume: &'a Resume,
    pub reason: Reason,
}

/// The resume an application sends, given the user's pick for the posting and the posting's variant.
/// `None` when the library holds no resume to send, so the answers file's resume goes.
pub fn pick<'a>(resumes: &'a [Resume], picked: Option<i64>, variant: Option<&str>) -> Option<Pick<'a>> {
    let found = |reason, resume: Option<&'a Resume>| resume.map(|resume| Pick { resume, reason });
    found(
        Reason::Picked,
        picked.and_then(|id| resumes.iter().find(|resume| resume.id == id)),
    )
    .or_else(|| {
        let variant = variant?;
        found(
            Reason::Variant,
            resumes
                .iter()
                .find(|resume| resume.variants.iter().any(|marked| marked == variant)),
        )
    })
    .or_else(|| found(Reason::Default, resumes.iter().find(|resume| resume.is_default)))
}

/// The answers an application to the posting at `address` sends: the resume chosen for it, and
/// what the answers say about the user's work read from that resume. Read from the database at
/// `database`, beside the answers file.
pub fn answers_for(database: &Path, address: &str, answers: Answers) -> Result<Answers, String> {
    let chosen = resume_for(database, address, &answers.resume)?;
    let mut enriched = if same_file(&chosen.path, &answers.resume) {
        Answers {
            resume: chosen.file().to_owned(),
            ..answers
        }
    } else {
        with_resume(answers, chosen.file().to_owned())?
    };
    if let Some(fact) = prior_application_fact(database, address)
        && !enriched.facts.contains(&fact)
    {
        enriched.facts.push(fact);
    }
    Ok(enriched)
}

/// Summarizes whether Maverick's store already records a prior application to the same company,
/// so forms asking "Have you previously applied to <company>?" have a grounded fact.
fn prior_application_fact(database: &Path, address: &str) -> Option<String> {
    let store = Store::open(database).ok()?;
    let postings = store.postings().ok()?;
    let current = postings
        .iter()
        .find(|posting| crate::platform::address_of(posting) == address || posting.link == address)?;
    let company = current.company.trim();
    if company.is_empty() {
        return None;
    }
    let company_lower = company.to_lowercase();
    let applied_links: std::collections::HashSet<String> = store
        .applications()
        .ok()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|app| app.link)
        .collect();
    let prior_count = postings
        .iter()
        .filter(|posting| {
            posting.company.trim().eq_ignore_ascii_case(&company_lower)
                && crate::platform::address_of(posting) != address
                && posting.link != address
                && (posting.stage == crate::jobs::Stage::Applied
                    || applied_links.contains(&posting.link)
                    || posting
                        .address
                        .as_deref()
                        .is_some_and(|addr| applied_links.contains(addr)))
        })
        .count();
    Some(if prior_count > 0 {
        format!(
            "Prior applications recorded in Maverick for {company}: Yes ({prior_count} prior application(s) on record)."
        )
    } else {
        format!(
            "Prior applications recorded in Maverick for {company}: No prior applications to {company} are recorded in Maverick."
        )
    })
}

/// The file an application to the posting at `address` sends, read from the database at `database`.
/// `answers_resume` is the answers file's resume, which the library always holds.
pub fn file_for(database: &Path, address: &str, answers_resume: &Path) -> Result<PathBuf, String> {
    resume_for(database, address, answers_resume).map(|resume| resume.file().to_owned())
}

fn resume_for(database: &Path, address: &str, answers_resume: &Path) -> Result<Resume, String> {
    let said = |error: StoreError| format!("Could not read your resumes: {error}");
    let mut store = Store::open(database).map_err(said)?;
    store.keep_answers_resume(answers_resume).map_err(said)?;
    let resumes = store.resumes().map_err(said)?;
    let picked = store.picked_resume(address).map_err(said)?;
    let variant = store
        .postings()
        .map_err(said)?
        .into_iter()
        .find(|posting| crate::platform::address_of(posting) == address)
        .and_then(|posting| posting.variant);
    let chosen = pick(&resumes, picked, variant.as_deref())
        .ok_or("Maverick has no resume to send. Add one in Settings, under resumes.")?;
    if chosen.resume.is_missing() {
        return Err(format!(
            "The resume {} is no longer at {}. Add it again in Settings, under resumes.",
            chosen.resume.name,
            chosen.resume.path.display()
        ));
    }
    Ok(chosen.resume.clone())
}

/// The resume a message about `about` attaches: for a posting, the one its application sends; for
/// a hiring post, the default. `answers_resume` is the answers file's resume.
pub fn file_for_message(database: &Path, about: &About, answers_resume: &Path) -> Result<PathBuf, String> {
    let address = match about {
        About::Posting(link) => Store::open(database)
            .and_then(|store| store.postings())
            .map_err(|error| format!("Could not read your resumes: {error}"))?
            .into_iter()
            .find(|posting| &posting.link == link)
            .map_or_else(|| link.clone(), |posting| crate::platform::address_of(&posting)),
        About::Post(link) => link.clone(),
    };
    file_for(database, &address, answers_resume)
}

/// The resume the answers file at `answers` names. `None` when there is no answers file; an answers
/// file that cannot be read is an error, so a message never goes without its resume unnoticed.
pub fn answers_resume(answers: &Path) -> Result<Option<PathBuf>, String> {
    if !answers.exists() {
        return Ok(None);
    }
    Answers::load(answers).map(|answers| Some(answers.resume))
}

/// The resume a message to a person attaches: the library's default. `answers` is the answers
/// file; the database sits beside it. A default whose file is gone is an error, so a message never
/// attaches another resume in its place.
pub fn default_file(answers: &Path) -> Result<Option<PathBuf>, String> {
    let said = |error: StoreError| format!("Could not read your resumes: {error}");
    let mut store = Store::open(&answers.with_file_name("maverick.db")).map_err(said)?;
    if let Ok(loaded) = Answers::load(answers) {
        store.keep_answers_resume(&loaded.resume).map_err(said)?;
    }
    match store
        .resumes()
        .map_err(said)?
        .into_iter()
        .find(|resume| resume.is_default)
    {
        Some(resume) if resume.is_missing() => Err(format!(
            "Your default resume {} is no longer at {}. Add it again in Settings, under resumes.",
            resume.name,
            resume.path.display()
        )),
        Some(resume) => Ok(Some(resume.file().to_owned())),
        None => Ok(None),
    }
}

/// `answers` sending `resume`, with the jobs' descriptions and the background read from it, so
/// what a form says about the user's work matches the file it sends. The answers file's own resume
/// keeps the answers file's text.
pub fn with_resume(answers: Answers, resume: PathBuf) -> Result<Answers, String> {
    if same_file(&resume, &answers.resume) {
        return Ok(Answers { resume, ..answers });
    }
    let lines = text_lines(&resume)?;
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    let descriptions = work_descriptions(&lines, &answers.work).map_err(|job| {
        format!(
            "Maverick could not find your job {} at {} in the resume {}, so it cannot say what you did \
             there from that resume. Give the job the same title in the resume as in your answers file, \
             or pick another resume.",
            job.title,
            job.company,
            name_of(&resume)
        )
    })?;
    let work = answers
        .work
        .into_iter()
        .zip(descriptions)
        .map(|(job, description)| Work { description, ..job })
        .collect();
    Ok(Answers {
        background: lines.into_iter().map(str::to_owned).collect(),
        resume,
        work,
        ..answers
    })
}

/// The background `resume` gives: the answers file's for the answers file's own resume, else the
/// resume's text.
pub fn background_of(
    resume: &Path,
    answers_resume: &Path,
    answers_background: &[String],
) -> Result<Vec<String>, String> {
    if same_file(resume, answers_resume) {
        Ok(answers_background.to_vec())
    } else {
        text_lines(resume)
    }
}

fn same_file(one: &Path, other: &Path) -> bool {
    one == other
        || matches!(
            (one.canonicalize(), other.canonicalize()),
            (Ok(one), Ok(other)) if one == other
        )
}

/// The text of the resume at `path`, one line of the page per entry, without empty lines.
pub fn text_lines(path: &Path) -> Result<Vec<String>, String> {
    Ok(read_text(path)?
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

/// The text of the resume at `path`, as `pdftotext` reads it: one line of the page per line.
fn read_text(path: &Path) -> Result<String, String> {
    let command = crate::providers::find_command("pdftotext").ok_or(
        "Maverick reads a resume's text with pdftotext, which is not installed. Install it with \
         `brew install poppler`.",
    )?;
    let output = std::process::Command::new(command)
        .args(["-enc", "UTF-8"])
        .arg(path)
        .arg("-")
        .output()
        .map_err(|error| format!("Could not run pdftotext: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "Maverick could not read the text of the resume {}: {}",
            name_of(path),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8(output.stdout)
        .map_err(|error| format!("The resume {} has unreadable text: {error}", name_of(path)))
}

/// The points under each of `work` in a resume's `lines`, each point on a line of its own, in the
/// order of `work`. A point the page wraps onto more lines comes back whole. The error names the
/// first job the resume does not list.
fn work_descriptions<'a>(lines: &[&str], work: &'a [Work]) -> Result<Vec<String>, &'a Work> {
    let heads = |line: &str| {
        work.iter()
            .any(|job| starts_job(line, &job.title) || line.eq_ignore_ascii_case(job.company.trim()))
    };
    let ends_points = |index: usize| {
        let line = lines[index];
        is_heading(line) || is_dates(line) || heads(line) || lines.get(index + 1).is_some_and(|next| is_dates(next))
    };
    let mut from = 0;
    let mut descriptions = Vec::with_capacity(work.len());
    for job in work {
        let start = (from..lines.len())
            .find(|&index| starts_job(lines[index], &job.title))
            .ok_or(job)?;
        let mut points: Vec<String> = Vec::new();
        let mut index = start + 1;
        // The dates, the place and the company come between the title and the first point.
        let own_company = |line: &str| line.eq_ignore_ascii_case(job.company.trim());
        while index < lines.len()
            && !is_point(lines[index])
            && (own_company(lines[index]) || !heads(lines[index]))
            && !is_heading(lines[index])
        {
            index += 1;
        }
        while index < lines.len() {
            let line = lines[index];
            if is_point(line) {
                points.push(line.to_owned());
            } else if ends_points(index) {
                break;
            } else if let Some(point) = points.last_mut() {
                // A word broken at its hyphen joins without a space.
                if !point.ends_with('-') {
                    point.push(' ');
                }
                point.push_str(line);
            }
            index += 1;
        }
        // A job with no points read is more likely a layout Maverick misread than a job without any.
        if points.is_empty() {
            return Err(job);
        }
        descriptions.push(points.join("\n"));
        from = index;
    }
    Ok(descriptions)
}

/// Whether `line` names the job `title`, alone or followed by its dates on the same line.
fn starts_job(line: &str, title: &str) -> bool {
    let title = title.trim();
    if line.eq_ignore_ascii_case(title) {
        return true;
    }
    match line.get(..title.len()) {
        Some(head) if head.eq_ignore_ascii_case(title) => {
            let rest = &line[title.len()..];
            rest.starts_with(char::is_whitespace) && is_dates(rest.trim())
        }
        _ => false,
    }
}

fn is_point(line: &str) -> bool {
    line.starts_with(['•', '●', '▪', '◦', '∙', '‣', '⁃', '*', '-', '–'])
}

const SECTIONS: [&str; 14] = [
    "experience",
    "employment",
    "projects",
    "skills",
    "education",
    "summary",
    "certifications",
    "awards",
    "publications",
    "leadership",
    "activities",
    "volunteering",
    "interests",
    "achievements",
];

/// A section's heading, such as `EXPERIENCE`, `WORK & PROJECTS` or `Technical Skills:`.
fn is_heading(line: &str) -> bool {
    let shouting = line.chars().filter(|c| c.is_alphabetic()).count() >= 3
        && line.chars().all(|c| c.is_uppercase() || matches!(c, ' ' | '&' | '/'));
    let words: Vec<String> = line
        .trim_end_matches(':')
        .split(|c: char| c.is_whitespace() || matches!(c, '&' | '/' | ','))
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect();
    // A heading is a few words, one of them a section's name, such as `Relevant Projects`.
    let named = (1..=3).contains(&words.len())
        && words.iter().any(|word| SECTIONS.contains(&word.as_str()))
        && words.iter().all(|word| word.chars().all(char::is_alphabetic));
    shouting || named
}

/// The skills the resume lists under its skills heading, in order, such as `Python` and `Go` from
/// `Languages: Python, Go`. A note in parentheses, as in `PyTorch (CUDA)`, is left out.
pub fn skills(lines: &[String]) -> Vec<String> {
    let Some(heading) = lines
        .iter()
        .position(|line| is_heading(line) && line.to_lowercase().contains("skill"))
    else {
        return Vec::new();
    };
    let mut skills: Vec<String> = Vec::new();
    // A lone uppercase word such as `SQL` is a skill, not the next section's heading.
    let ends = |line: &&String| {
        let lone = !line.trim().contains(char::is_whitespace);
        is_heading(line) && !(lone && !SECTIONS.contains(&line.trim_end_matches(':').to_lowercase().as_str()))
    };
    for line in lines[heading + 1..].iter().take_while(|line| !ends(line)) {
        let listed = line.split_once(':').map_or(line.as_str(), |(_, listed)| listed);
        let mut depth = 0_u32;
        let bare: String = listed
            .chars()
            .filter(|&c| {
                match c {
                    '(' => depth += 1,
                    ')' => depth = depth.saturating_sub(1),
                    _ => return depth == 0,
                }
                false
            })
            .collect();
        for skill in bare.split([',', ';', '|', '•', '·']) {
            let skill = skill.split_whitespace().collect::<Vec<_>>().join(" ");
            let skill = skill.trim_start_matches(['-', '–', '*']).trim_end_matches('.').trim();
            if !skill.is_empty() && !skills.iter().any(|known| known.eq_ignore_ascii_case(skill)) {
                skills.push(skill.to_owned());
            }
        }
    }
    skills
}

/// A job's dates, such as `Jun 2026 – Present` or `08/2022 - 07/2025`.
fn is_dates(line: &str) -> bool {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let lower = line.to_lowercase();
    let has_year = lower
        .split(|c: char| !c.is_ascii_digit())
        .any(|digits| digits.len() == 4 && (digits.starts_with("19") || digits.starts_with("20")));
    let dated = lower.contains("present") || lower.contains("current") || has_year;
    let words = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty());
    let only_dates = words.into_iter().all(|word| {
        word.chars().all(|c| c.is_ascii_digit())
            || MONTHS.iter().any(|month| word.starts_with(month))
            || ["present", "current", "now", "to"].contains(&word)
    });
    dated && only_dates
}

fn name_of(path: &Path) -> String {
    path.file_stem().map_or_else(
        || path.display().to_string(),
        |stem| stem.to_string_lossy().into_owned(),
    )
}

const VARIANT_SEPARATOR: char = '\n';

impl Store {
    /// Where Maverick keeps its copy of a resume: a folder beside the database, one per resume, so
    /// the copy has the name the user gave the file.
    fn kept_resume(&self, id: i64, path: &Path) -> Option<PathBuf> {
        let database = Path::new(self.db.path().filter(|database| !database.is_empty())?);
        Some(
            self.resume_copies(database)?
                .join(id.to_string())
                .join(path.file_name()?),
        )
    }

    fn resume_copies(&self, database: &Path) -> Option<PathBuf> {
        Some(database.parent()?.join("resumes"))
    }

    /// Every resume in the library, the default first, then by name. Each one's copy is brought
    /// up to date on the way.
    pub fn resumes(&self) -> Result<Vec<Resume>, StoreError> {
        let resumes = self.stored_resumes()?;
        resumes.iter().for_each(Resume::keep_copy);
        Ok(resumes)
    }

    pub fn stored_resumes(&self) -> Result<Vec<Resume>, StoreError> {
        let mut select = self.db.prepare(
            "SELECT id, name, path, variants, is_default FROM resumes ORDER BY is_default DESC, name COLLATE NOCASE",
        )?;
        select
            .query_map([], |row| {
                let variants: String = row.get(3)?;
                let id = row.get(0)?;
                let path = PathBuf::from(row.get::<_, String>(2)?);
                Ok(Resume {
                    id,
                    name: row.get(1)?,
                    kept: self.kept_resume(id, &path),
                    path,
                    variants: variants
                        .split(VARIANT_SEPARATOR)
                        .filter(|variant| !variant.is_empty())
                        .map(str::to_owned)
                        .collect(),
                    is_default: row.get(4)?,
                })
            })?
            .collect()
    }

    /// Adds the resume at `path`, named after the file. The first resume becomes the default.
    /// A file the library holds already is left as it is.
    pub fn add_resume(&self, path: &Path) -> Result<(), StoreError> {
        let name = name_of(path);
        self.db.execute(
            "INSERT INTO resumes (name, path, variants, is_default, added_at)
             VALUES (?1, ?2, '', NOT EXISTS (SELECT 1 FROM resumes), ?3)
             ON CONFLICT (path) DO NOTHING",
            params![name, path.to_string_lossy(), Timestamp::now().to_string()],
        )?;
        self.resumes().map(|_| ())
    }

    /// Keeps the answers file's resume in the library. A file the library lacks comes in as the
    /// default, since it is the resume applications sent before the library held any.
    pub fn keep_answers_resume(&mut self, path: &Path) -> Result<(), StoreError> {
        // It reads before it writes, so it takes the write lock first: under WAL, a read that
        // turns into a write after another connection's commit fails at once instead of waiting.
        let step = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let kept: bool = step.query_row(
            "SELECT EXISTS (SELECT 1 FROM resumes WHERE path = ?1)",
            [path.to_string_lossy()],
            |row| row.get(0),
        )?;
        if !kept {
            step.execute("UPDATE resumes SET is_default = 0 WHERE is_default = 1", [])?;
            step.execute(
                "INSERT INTO resumes (name, path, variants, is_default, added_at) VALUES (?1, ?2, '', 1, ?3)",
                params![name_of(path), path.to_string_lossy(), Timestamp::now().to_string()],
            )?;
        }
        step.commit()
    }

    /// Takes a resume out of the library. When it was the default, the next one by name becomes it.
    pub fn remove_resume(&mut self, id: i64) -> Result<(), StoreError> {
        let copies = self
            .db
            .path()
            .filter(|database| !database.is_empty())
            .and_then(|database| self.resume_copies(Path::new(database)));
        if let Some(copies) = copies {
            let _ = std::fs::remove_dir_all(copies.join(id.to_string()));
        }
        let step = self.db.transaction()?;
        step.execute("DELETE FROM resumes WHERE id = ?1", [id])?;
        step.execute(
            "UPDATE resumes SET is_default = 1
             WHERE NOT EXISTS (SELECT 1 FROM resumes WHERE is_default = 1)
                AND id = (SELECT id FROM resumes ORDER BY name COLLATE NOCASE LIMIT 1)",
            [],
        )?;
        step.commit()
    }

    pub fn set_default_resume(&mut self, id: i64) -> Result<(), StoreError> {
        let step = self.db.transaction()?;
        step.execute("UPDATE resumes SET is_default = 0 WHERE is_default = 1", [])?;
        step.execute("UPDATE resumes SET is_default = 1 WHERE id = ?1", [id])?;
        step.commit()
    }

    /// Marks the resume for `variant`, or takes the mark off. One resume holds a variant at a time.
    pub fn toggle_resume_variant(&mut self, id: i64, variant: &str) -> Result<(), StoreError> {
        let resumes = self.resumes()?;
        let step = self.db.transaction()?;
        for resume in resumes {
            let had = resume.variants.iter().any(|marked| marked == variant);
            let keeps = if resume.id == id { !had } else { false };
            if had == keeps {
                continue;
            }
            let mut variants: Vec<&str> = resume
                .variants
                .iter()
                .map(String::as_str)
                .filter(|marked| *marked != variant)
                .collect();
            if keeps {
                variants.push(variant);
            }
            step.execute(
                "UPDATE resumes SET variants = ?2 WHERE id = ?1",
                params![resume.id, variants.join(&VARIANT_SEPARATOR.to_string())],
            )?;
        }
        step.commit()
    }

    /// Records the resume the user picked for the posting at `address`, or with `None` takes the pick back.
    pub fn pick_resume(&self, address: &str, id: Option<i64>) -> Result<(), StoreError> {
        match id {
            Some(id) => self.db.execute(
                "INSERT INTO resume_picks (address, resume_id) VALUES (?1, ?2)
                 ON CONFLICT (address) DO UPDATE SET resume_id = excluded.resume_id",
                params![address, id],
            )?,
            None => self
                .db
                .execute("DELETE FROM resume_picks WHERE address = ?1", [address])?,
        };
        Ok(())
    }

    /// The resume the user picked for the posting at `address`.
    pub fn picked_resume(&self, address: &str) -> Result<Option<i64>, StoreError> {
        self.db
            .query_row(
                "SELECT resume_id FROM resume_picks WHERE address = ?1",
                [address],
                |row| row.get(0),
            )
            .optional()
    }

    /// Every pick, by posting address.
    pub fn resume_picks(&self) -> Result<std::collections::HashMap<String, i64>, StoreError> {
        let mut select = self.db.prepare("SELECT address, resume_id FROM resume_picks")?;
        select.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?.collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn library() -> (tempfile::TempDir, Store) {
        let scratch = tempfile::tempdir().unwrap();
        let store = Store::open(&scratch.path().join("maverick.db")).unwrap();
        (scratch, store)
    }

    #[test]
    fn a_resume_the_user_deleted_is_still_sent_from_the_copy() {
        let (scratch, mut store) = library();
        let theirs = scratch.path().join("downloads").join("Ada Example.pdf");
        std::fs::create_dir_all(theirs.parent().unwrap()).unwrap();
        std::fs::write(&theirs, "first").unwrap();
        store.add_resume(&theirs).unwrap();
        let database = scratch.path().join("maverick.db");
        assert_eq!(file_for(&database, "https://example.com/job", &theirs).unwrap(), theirs);

        std::fs::remove_file(&theirs).unwrap();
        let resume = store.resumes().unwrap().remove(0);
        assert!(!resume.is_missing());
        let sent = file_for(&database, "https://example.com/job", &theirs).unwrap();
        assert_eq!(sent.file_name().unwrap(), "Ada Example.pdf");
        assert_eq!(std::fs::read_to_string(&sent).unwrap(), "first");

        store.remove_resume(resume.id).unwrap();
        assert!(!sent.exists());
    }

    fn names(store: &Store) -> Vec<(String, bool)> {
        store
            .resumes()
            .unwrap()
            .into_iter()
            .map(|resume| (resume.name, resume.is_default))
            .collect()
    }

    #[test]
    fn the_skills_come_from_the_skills_section_alone() {
        let resume = [
            "Ada Example",
            "Skills in teamwork were not listed here",
            "Technical Skills:",
            "Languages: Python, C++, TypeScript",
            "ML & Inference: PyTorch (CUDA, Triton), vLLM; python",
            "Docker, Kubernetes,",
            "Terraform.",
            "EDUCATION",
            "Coursework: Operating Systems, Compilers",
        ]
        .map(str::to_owned);
        assert_eq!(
            skills(&resume),
            [
                "Python",
                "C++",
                "TypeScript",
                "PyTorch",
                "vLLM",
                "Docker",
                "Kubernetes",
                "Terraform"
            ]
        );
        assert!(skills(&resume[..2]).is_empty());
    }

    #[test]
    fn an_uppercase_skill_does_not_end_the_skills_section() {
        let resume = ["SKILLS", "SQL", "AWS", "Python", "EXPERIENCE", "Go"].map(str::to_owned);
        assert_eq!(skills(&resume), ["SQL", "AWS", "Python"]);
    }

    #[test]
    fn the_first_resume_is_the_default_and_removing_it_passes_the_default_on() {
        let (_scratch, mut store) = library();
        store.add_resume(Path::new("/r/Backend.pdf")).unwrap();
        store.add_resume(Path::new("/r/Agents.pdf")).unwrap();
        store.add_resume(Path::new("/r/Backend.pdf")).unwrap();
        assert_eq!(names(&store), [("Backend".into(), true), ("Agents".into(), false)]);

        let agents = store.resumes().unwrap()[1].id;
        store.set_default_resume(agents).unwrap();
        assert_eq!(names(&store), [("Agents".into(), true), ("Backend".into(), false)]);

        store.remove_resume(agents).unwrap();
        assert_eq!(names(&store), [("Backend".into(), true)]);
    }

    #[test]
    fn a_pick_beats_the_variant_and_the_variant_beats_the_default() {
        let (_scratch, mut store) = library();
        store.add_resume(Path::new("/r/General.pdf")).unwrap();
        store.add_resume(Path::new("/r/Infra.pdf")).unwrap();
        store.add_resume(Path::new("/r/Agents.pdf")).unwrap();
        let id = |name: &str| {
            store
                .resumes()
                .unwrap()
                .into_iter()
                .find(|resume| resume.name == name)
                .unwrap()
                .id
        };
        let (infra, agents) = (id("Infra"), id("Agents"));
        store.toggle_resume_variant(infra, "Backend/Infra").unwrap();
        store.toggle_resume_variant(infra, "ML Infra").unwrap();
        // One resume holds a variant at a time.
        store.toggle_resume_variant(agents, "ML Infra").unwrap();
        store.pick_resume("https://jobs.example/1", Some(agents)).unwrap();

        let resumes = store.resumes().unwrap();
        let sent = |address: &str, variant: Option<&str>| {
            let picked = store.picked_resume(address).unwrap();
            let pick = pick(&resumes, picked, variant).unwrap();
            (pick.resume.name.clone(), pick.reason)
        };
        assert_eq!(
            sent("https://jobs.example/1", Some("Backend/Infra")),
            ("Agents".into(), Reason::Picked)
        );
        assert_eq!(
            sent("https://jobs.example/2", Some("Backend/Infra")),
            ("Infra".into(), Reason::Variant)
        );
        assert_eq!(
            sent("https://jobs.example/2", Some("ML Infra")),
            ("Agents".into(), Reason::Variant)
        );
        assert_eq!(
            sent("https://jobs.example/2", Some("Agentic AI")),
            ("General".into(), Reason::Default)
        );
        assert_eq!(
            sent("https://jobs.example/2", None),
            ("General".into(), Reason::Default)
        );

        // A removed resume takes its picks with it.
        store.remove_resume(agents).unwrap();
        assert_eq!(store.picked_resume("https://jobs.example/1").unwrap(), None);
    }

    /// An answers file in a scratch folder whose resume is a real file, with two jobs at one company.
    fn answers_file(scratch: &Path) -> (PathBuf, PathBuf) {
        let resume = scratch.join("General.pdf");
        std::fs::write(&resume, b"%PDF").unwrap();
        let answers = scratch.join("answers.json");
        std::fs::write(
            &answers,
            serde_json::json!({
                "name": "Ada Example", "email": "ada@example.com", "phone": "+1 555 0100",
                "resume": resume,
                "work": [
                    { "title": "Software Engineer", "company": "Example Co", "location": "Springfield", "from": "2022-08",
                      "description": "• Built the general thing." },
                    { "title": "Software Engineering Intern", "company": "Example Co", "location": "Springfield",
                      "from": "2022-02", "to": "2022-08", "description": "• Interned on the general thing." }
                ],
                "background": ["Ada Example", "General resume"]
            })
            .to_string(),
        )
        .unwrap();
        (answers, resume)
    }

    #[test]
    fn the_answers_resume_stays_the_default_when_another_resume_is_added() {
        let scratch = tempfile::tempdir().unwrap();
        let (answers, general) = answers_file(scratch.path());
        let database = scratch.path().join("maverick.db");
        let other = scratch.path().join("Infra.pdf");
        std::fs::write(&other, b"%PDF").unwrap();
        // The library was started before it held the answers file's resume, so the first resume
        // added took the default.
        let mut store = Store::open(&database).unwrap();
        store.add_resume(&other).unwrap();
        let infra = store.resumes().unwrap()[0].id;
        store.toggle_resume_variant(infra, "ML Infra").unwrap();
        drop(store);

        let sent = |address: &str| file_for(&database, address, &general).unwrap();
        assert_eq!(sent("https://jobs.example/1"), general);
        assert_eq!(default_file(&answers), Ok(Some(general.clone())));
        let kept = Store::open(&database).unwrap().resumes().unwrap();
        assert_eq!(
            kept.iter()
                .map(|resume| (resume.name.as_str(), resume.is_default))
                .collect::<Vec<_>>(),
            [("General", true), ("Infra", false)]
        );

        // A pick still beats the default, and taking it back sends the default again.
        let store = Store::open(&database).unwrap();
        store.pick_resume("https://jobs.example/1", Some(infra)).unwrap();
        assert_eq!(sent("https://jobs.example/1"), other);
        store.pick_resume("https://jobs.example/1", None).unwrap();
        assert_eq!(sent("https://jobs.example/1"), general);
    }

    #[test]
    fn a_message_never_swaps_a_missing_default_for_another_resume() {
        let scratch = tempfile::tempdir().unwrap();
        let (answers, general) = answers_file(scratch.path());
        let mut store = Store::open(&scratch.path().join("maverick.db")).unwrap();
        assert_eq!(default_file(&answers), Ok(Some(general)));

        let kept = scratch.path().join("Kept.pdf");
        std::fs::write(&kept, b"%PDF").unwrap();
        store.add_resume(&kept).unwrap();
        let id = store
            .resumes()
            .unwrap()
            .into_iter()
            .find(|resume| resume.name == "Kept")
            .unwrap()
            .id;
        store.set_default_resume(id).unwrap();
        assert_eq!(default_file(&answers), Ok(Some(kept.clone())));

        std::fs::remove_file(&kept).unwrap();
        let copy = default_file(&answers).unwrap().unwrap();
        assert_ne!(copy, kept);
        std::fs::remove_file(&copy).unwrap();
        let stopped = default_file(&answers).unwrap_err();
        assert!(
            stopped.starts_with("Your default resume Kept is no longer at"),
            "{stopped}"
        );
    }

    #[test]
    fn the_answers_resume_keeps_the_answers_files_text() {
        let scratch = tempfile::tempdir().unwrap();
        let (answers, general) = answers_file(scratch.path());
        let loaded = Answers::load(&answers).unwrap();
        assert_eq!(with_resume(loaded.clone(), general), Ok(loaded));
    }

    fn jobs() -> Vec<Work> {
        let job = |title: &str, company: &str| Work {
            title: title.into(),
            company: company.into(),
            location: "Springfield".into(),
            from: "2022-01".into(),
            to: None,
            description: "• From the answers file.".into(),
        };
        vec![
            job("Software Engineer Intern", "Acme"),
            job("Software Engineer", "Example Co"),
            job("Software Engineering Intern", "Example Co"),
        ]
    }

    #[test]
    fn each_job_takes_the_points_under_it_in_the_resume() {
        // As pdftotext reads a one-page resume: wrapped points, a word broken at its hyphen, a
        // title with its dates on the same line, and two jobs at one company.
        let text = "ADA EXAMPLE
ada@example.com | github.com/ada

EXPERIENCE
Acme
Software Engineer Intern Jun 2026 – Present
• Served a reranker on one GPU, cutting p50 latency 35% (633 to
414 ms) with identical results.
• Moved production onto ECS Fargate with a freeze-copy-
verify migration.
Example Co
Software Engineer
Aug 2022 – Jul 2025
• Built a RAG pipeline over ChromaDB.
Software Engineering Intern
Feb 2022 – Aug 2022
• Automated deployments with Azure pipelines, from 2 days to
2 hours.

PROJECTS
Hibernus: GPU checkpoint-restore for PyTorch jobs
SKILLS
Languages: Python, CUDA";
        let lines: Vec<&str> = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
        let work = jobs();
        assert_eq!(
            work_descriptions(&lines, &work).unwrap(),
            [
                "• Served a reranker on one GPU, cutting p50 latency 35% (633 to 414 ms) with identical results.\n\
                 • Moved production onto ECS Fargate with a freeze-copy-verify migration.",
                "• Built a RAG pipeline over ChromaDB.",
                "• Automated deployments with Azure pipelines, from 2 days to 2 hours.",
            ]
        );

        // Headings in mixed case end a job's points too, so a project is never told as work.
        let mixed = text
            .replace("PROJECTS", "Projects")
            .replace("SKILLS", "Technical Skills:");
        let mixed: Vec<&str> = mixed.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
        assert_eq!(
            work_descriptions(&mixed, &work).unwrap(),
            work_descriptions(&lines, &work).unwrap()
        );

        // A resume without one of the jobs names it, so no job gets another resume's points.
        let without_intern: Vec<&str> = lines
            .iter()
            .copied()
            .filter(|line| !line.starts_with("Software Engineering Intern"))
            .collect();
        assert_eq!(
            work_descriptions(&without_intern, &work).unwrap_err().title,
            "Software Engineering Intern"
        );
    }

    #[test]
    fn a_company_named_after_the_title_is_skipped_and_a_job_with_no_points_is_named() {
        let text = "EXPERIENCE
Software Engineer Intern
Acme
Jun 2026 – Present
• Served a reranker on one GPU.
Software Engineer
Example Co
Aug 2022 – Jul 2025
• Built a RAG pipeline.
Software Engineering Intern
Example Co
Feb 2022 – Aug 2022
• Automated deployments.
Projects
• Hibernus: GPU checkpoint-restore.";
        let lines: Vec<&str> = text.lines().collect();
        let work = jobs();
        assert_eq!(
            work_descriptions(&lines, &work).unwrap(),
            [
                "• Served a reranker on one GPU.",
                "• Built a RAG pipeline.",
                "• Automated deployments."
            ]
        );

        let pointless: Vec<&str> = lines
            .iter()
            .copied()
            .filter(|line| *line != "• Built a RAG pipeline.")
            .collect();
        assert_eq!(
            work_descriptions(&pointless, &work).unwrap_err().title,
            "Software Engineer"
        );
    }

    #[test]
    fn an_empty_library_picks_nothing() {
        assert_eq!(pick(&[], Some(1), Some("ML Infra")), None);
    }
}
