//! The user's resumes, and which one an application sends.
//!
//! The library keeps a resume where the user saved it, so an edit to the file counts at once.
//! An application sends the resume the user picked for that posting, else the one marked for the
//! posting's variant, else the default. With no resumes kept, it sends the one in the answers file.

use std::path::{Path, PathBuf};

use jiff::Timestamp;
use rusqlite::{OptionalExtension as _, params};

use crate::store::{Store, StoreError};

/// One resume in the library.
#[derive(Clone, Debug, PartialEq)]
pub struct Resume {
    pub id: i64,
    /// The file's name without its extension, such as `Ada Example Backend`.
    pub name: String,
    pub path: PathBuf,
    /// The scoring variants this resume is meant for, such as `Backend/Infra`.
    pub variants: Vec<String>,
    pub is_default: bool,
}

impl Resume {
    pub fn is_missing(&self) -> bool {
        !self.path.is_file()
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

/// The file an application to the posting at `address` sends, read from the database at `database`.
/// `fallback` is the answers file's resume, sent when the library holds none to send.
pub fn file_for(database: &Path, address: &str, fallback: PathBuf) -> Result<PathBuf, String> {
    let said = |error: StoreError| format!("Could not read your resumes: {error}");
    let store = Store::open(database).map_err(said)?;
    let resumes = store.resumes().map_err(said)?;
    if resumes.is_empty() {
        return Ok(fallback);
    }
    let picked = store.picked_resume(address).map_err(said)?;
    let variant = store
        .postings()
        .map_err(said)?
        .into_iter()
        .find(|posting| crate::platform::address_of(posting) == address)
        .and_then(|posting| posting.variant);
    let Some(chosen) = pick(&resumes, picked, variant.as_deref()) else {
        return Ok(fallback);
    };
    if chosen.resume.is_missing() {
        return Err(format!(
            "The resume {} is no longer at {}. Add it again in Settings, under resumes.",
            chosen.resume.name,
            chosen.resume.path.display()
        ));
    }
    Ok(chosen.resume.path.clone())
}

/// The resume a message to a person attaches: the library's default, else the answers file's resume.
/// `answers` is the answers file; the database sits beside it. A default whose file is gone is an
/// error, so a message never attaches another resume in its place.
pub fn default_file(answers: &Path) -> Result<Option<PathBuf>, String> {
    let resumes = Store::open(&answers.with_file_name("maverick.db"))
        .and_then(|store| store.resumes())
        .map_err(|error| format!("Could not read your resumes: {error}"))?;
    match resumes.into_iter().find(|resume| resume.is_default) {
        Some(resume) if resume.is_missing() => Err(format!(
            "Your default resume {} is no longer at {}. Add it again in Settings, under resumes.",
            resume.name,
            resume.path.display()
        )),
        Some(resume) => Ok(Some(resume.path)),
        None => Ok(crate::answers::Answers::load(answers)
            .ok()
            .map(|answers| answers.resume)),
    }
}

const VARIANT_SEPARATOR: char = '\n';

impl Store {
    /// Every resume in the library, the default first, then by name.
    pub fn resumes(&self) -> Result<Vec<Resume>, StoreError> {
        let mut select = self.db.prepare(
            "SELECT id, name, path, variants, is_default FROM resumes ORDER BY is_default DESC, name COLLATE NOCASE",
        )?;
        select
            .query_map([], |row| {
                let variants: String = row.get(3)?;
                Ok(Resume {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    path: PathBuf::from(row.get::<_, String>(2)?),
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
        let name = path.file_stem().map_or_else(
            || path.display().to_string(),
            |stem| stem.to_string_lossy().into_owned(),
        );
        self.db.execute(
            "INSERT INTO resumes (name, path, variants, is_default, added_at)
             VALUES (?1, ?2, '', NOT EXISTS (SELECT 1 FROM resumes), ?3)
             ON CONFLICT (path) DO NOTHING",
            params![name, path.to_string_lossy(), Timestamp::now().to_string()],
        )?;
        Ok(())
    }

    /// Takes a resume out of the library. When it was the default, the next one by name becomes it.
    pub fn remove_resume(&mut self, id: i64) -> Result<(), StoreError> {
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

    fn names(store: &Store) -> Vec<(String, bool)> {
        store
            .resumes()
            .unwrap()
            .into_iter()
            .map(|resume| (resume.name, resume.is_default))
            .collect()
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

    #[test]
    fn a_message_never_swaps_a_missing_default_for_the_answers_resume() {
        let scratch = tempfile::tempdir().unwrap();
        let answers = scratch.path().join("answers.json");
        std::fs::write(
            &answers,
            r#"{ "name": "Ada Example", "email": "ada@example.com", "phone": "+1 555 0100", "resume": "/r/answers.pdf" }"#,
        )
        .unwrap();
        let store = Store::open(&scratch.path().join("maverick.db")).unwrap();
        assert_eq!(default_file(&answers), Ok(Some(PathBuf::from("/r/answers.pdf"))));

        let kept = scratch.path().join("Kept.pdf");
        std::fs::write(&kept, b"%PDF").unwrap();
        store.add_resume(&kept).unwrap();
        assert_eq!(default_file(&answers), Ok(Some(kept.clone())));

        std::fs::remove_file(&kept).unwrap();
        let stopped = default_file(&answers).unwrap_err();
        assert!(
            stopped.starts_with("Your default resume Kept is no longer at"),
            "{stopped}"
        );
    }

    #[test]
    fn an_empty_library_picks_nothing() {
        assert_eq!(pick(&[], Some(1), Some("ML Infra")), None);
    }
}
