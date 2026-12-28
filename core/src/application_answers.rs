//! Answers belong to one application. A new fill reads standard answers afresh.
//! Model answers use the site's field path. Browser edits use a separate DOM
//! identity and are applied last, including deliberate clears.
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::answers::{Answer, Answers};
use crate::apply::{Field, Source};
use crate::store::{Store, StoreError};

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct Edit {
    pub field: String,
    pub question: String,
    pub value: Value,
    pub edited: bool,
}

#[derive(Debug)]
pub struct Draft {
    pub id: i64,
    database: PathBuf,
    model: HashMap<(String, String), (String, bool)>,
    pub edits: Vec<Edit>,
    pub restoring: bool,
}

pub(crate) fn sensitive(field: &str, question: &str) -> bool {
    let words = format!("{field} {question}").to_lowercase();
    let compact: String = words.chars().filter(char::is_ascii_alphanumeric).collect();
    [
        "password",
        "passcode",
        "onetime",
        "verificationcode",
        "securitycode",
        "authcode",
        "confirmationcode",
        "secret",
        "sessioncookie",
        "token",
        "creditcard",
        "captcha",
        "otp",
        "smscode",
        "2fa",
        "verifycode",
    ]
    .iter()
    .any(|key| compact.contains(key))
        || words
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| matches!(word, "otp" | "pin" | "cvv" | "2fa" | "mfa"))
}

impl Store {
    pub fn draft_addresses(&self) -> Result<Vec<String>, StoreError> {
        self.db
            .prepare("SELECT address FROM application_drafts")?
            .query_map([], |row| row.get(0))?
            .collect()
    }

    pub fn draft_id(&self, address: &str) -> Result<i64, StoreError> {
        self.db.query_row(
            "SELECT id FROM application_drafts WHERE address = ?1",
            [address],
            |row| row.get(0),
        )
    }

    pub fn save_edit(&self, id: i64, edit: &Edit) -> Result<(), StoreError> {
        if edit.field.is_empty()
            || edit.question.trim().is_empty()
            || sensitive(&edit.field, &edit.question)
            || !(edit.value.is_boolean() || edit.value.is_string())
        {
            return Ok(());
        }
        self.save_answer(
            id,
            &format!("dom:{}", edit.field),
            &edit.question,
            &edit.value.to_string(),
            if edit.edited { "edited" } else { "manual" },
        )
    }

    fn save_answer(&self, id: i64, field: &str, question: &str, answer: &str, source: &str) -> Result<(), StoreError> {
        self.db.execute(
            "INSERT INTO application_answers (draft_id, field, question, answer, source, updated_at)
             SELECT id, ?2, ?3, ?4, ?5, ?6 FROM application_drafts WHERE id = ?1
             ON CONFLICT(draft_id, field, question) DO UPDATE SET
             answer = excluded.answer, source = excluded.source, updated_at = excluded.updated_at",
            params![id, field, question, answer, source, jiff::Timestamp::now().to_string()],
        )?;
        Ok(())
    }
}

impl Draft {
    /// Makes `resume` the one the application to `address` sends, when it has a draft already.
    pub fn use_resume(database: &Path, address: &str, resume: &Path) -> Result<(), StoreError> {
        Store::open(database)?.db.execute(
            "UPDATE application_drafts SET resume = ?2 WHERE address = ?1",
            params![address, resume.to_str()],
        )?;
        Ok(())
    }

    pub fn load(database: &Path, address: &str, answers: &mut Answers, restoring: bool) -> Result<Self, StoreError> {
        let store = Store::open(database)?;
        if !restoring {
            store.db.execute(
                "INSERT OR IGNORE INTO application_drafts(address, resume, transcript) VALUES (?1, ?2, ?3)",
                params![
                    address,
                    answers.resume.to_str(),
                    answers.transcript.as_deref().and_then(Path::to_str)
                ],
            )?;
        }
        let (id, resume, transcript): (i64, Option<String>, Option<String>) = store.db.query_row(
            "SELECT id, resume, transcript FROM application_drafts WHERE address = ?1",
            [address],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        if let Some(file) = resume {
            answers.resume = file.into();
        }
        answers.transcript = transcript.map(Into::into);
        let mut draft = Self {
            id,
            database: database.to_owned(),
            model: HashMap::new(),
            edits: Vec::new(),
            restoring,
        };
        let mut select = store
            .db
            .prepare("SELECT field, question, answer, source FROM application_answers WHERE draft_id = ?1")?;
        let mut rows = select.query([id])?;
        while let Some(row) = rows.next()? {
            let (field, question, value, source): (String, String, String, String) =
                (row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?);
            if let Some(path) = field.strip_prefix("dom:") {
                if let Ok(value) = serde_json::from_str(&value) {
                    draft.edits.push(Edit {
                        field: path.to_owned(),
                        question,
                        value,
                        edited: source == "edited",
                    });
                }
            } else {
                draft.model.insert((field, question), (value, source == "draft"));
            }
        }
        Ok(draft)
    }

    pub(crate) fn remember(&self, field: &Field, stated: &str, essay: bool) -> Result<(), StoreError> {
        if field.path.is_empty()
            || field.question.title.trim().is_empty()
            || sensitive(&field.path, &field.question.title)
        {
            return Ok(());
        }
        Store::open(&self.database)?.save_answer(
            self.id,
            &format!("model:{}", field.path),
            &field.question.title,
            stated,
            if essay { "draft" } else { "model" },
        )
    }

    /// The user's edits to a field, found by its question.
    fn edits_to(&self, field: &Field) -> impl Iterator<Item = &Edit> {
        let words = |text: &str| {
            let text = text.trim().trim_end_matches(['*', ' ']).to_lowercase();
            text.split_whitespace().collect::<Vec<_>>().join(" ")
        };
        let title = words(&field.question.title);
        self.edits.iter().filter(move |edit| words(&edit.question) == title)
    }

    /// Whether the user emptied a field Maverick had filled.
    pub(crate) fn cleared(&self, field: &Field) -> bool {
        self.edits_to(field).any(|edit| edit.edited && edit.value == "")
    }

    /// Whether the user's own edit settles a field, so the model is not asked about it.
    pub(crate) fn answered(&self, field: &Field) -> bool {
        self.cleared(field)
            || self
                .edits_to(field)
                .any(|edit| edit.value.as_str().is_some_and(|value| !value.trim().is_empty()))
    }

    pub(crate) fn previous(&self, field: &Field) -> Option<(Answer, Source)> {
        let (text, essay) = self
            .model
            .get(&(format!("model:{}", field.path), field.question.title.clone()))?;
        let answer = crate::apply::model_value(&field.question.kind, text, *essay, None).ok()?;
        let basis = "Saved for this application".to_owned();
        Some((
            answer,
            if *essay {
                Source::Draft { basis }
            } else {
                Source::Model { basis }
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::answers::{Kind, Question};
    use crate::jobs::{Application, Decision};
    use serde_json::json;

    fn essay() -> Field {
        Field {
            path: "why".into(),
            required: true,
            held: false,
            question: Question {
                title: "Why us?".into(),
                kind: Kind::LongText,
                role: None,
            },
        }
    }

    fn edit(value: &str) -> Edit {
        Edit {
            field: "why".into(),
            question: "Why us?".into(),
            value: json!(value),
            edited: true,
        }
    }

    #[test]
    fn recovery_matches_the_question_and_keeps_original_files_and_manual_clears() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("jobs.db");
        let mut answers = Answers {
            resume: "first.pdf".into(),
            transcript: Some("school.pdf".into()),
            ..Default::default()
        };
        let first = Draft::load(&file, "job-a", &mut answers, false).unwrap();
        first.remember(&essay(), "Original draft", true).unwrap();
        let store = Store::open(&file).unwrap();
        store.save_edit(first.id, &edit("An edit")).unwrap();
        store.save_edit(first.id, &edit("")).unwrap();
        drop(store);
        let mut next = Answers {
            resume: "other.pdf".into(),
            ..Default::default()
        };
        let restored = Draft::load(&file, "job-a", &mut next, true).unwrap();
        assert_eq!(next.resume, answers.resume);
        assert_eq!(next.transcript, answers.transcript);
        assert_eq!(restored.edits, vec![edit("")]);
        assert!(
            matches!(restored.previous(&essay()),Some((Answer::Text(text),Source::Draft{..})) if text=="Original draft")
        );
        let mut changed = essay();
        changed.question.title = "Why now?".into();
        assert_eq!(restored.previous(&changed), None);
        changed = essay();
        changed.path = "other".into();
        assert_eq!(restored.previous(&changed), None);
        let second = Draft::load(&file, "job-b", &mut next, false).unwrap();
        assert_eq!(second.previous(&essay()), None);
        assert!(second.edits.is_empty());
    }

    #[test]
    fn a_draft_keeps_its_resume_until_another_one_is_chosen_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("jobs.db");
        let load = |resume: &str| {
            let mut answers = Answers {
                resume: resume.into(),
                ..Default::default()
            };
            Draft::load(&file, "job-a", &mut answers, false).unwrap();
            answers.resume
        };
        assert_eq!(load("first.pdf"), Path::new("first.pdf"));
        assert_eq!(load("second.pdf"), Path::new("first.pdf"));
        Draft::use_resume(&file, "job-a", Path::new("second.pdf")).unwrap();
        assert_eq!(load("first.pdf"), Path::new("second.pdf"));
    }

    #[test]
    fn sensitive_fields_and_late_writes_cannot_leave_saved_answers() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("jobs.db");
        let mut store = Store::open(&file).unwrap();
        let mut answers = Answers::default();
        let address = "https://example.com/jobs/1";
        let draft = Draft::load(&file, address, &mut answers, false).unwrap();
        for label in ["Password", "Verification code", "One-time PIN", "OTP", "Session cookie"] {
            let mut field = essay();
            field.question.title = label.into();
            draft.remember(&field, "ignore", false).unwrap();
            store
                .save_edit(
                    draft.id,
                    &Edit {
                        question: label.into(),
                        ..edit("ignore")
                    },
                )
                .unwrap();
        }
        let count = || {
            Store::open(&file)
                .unwrap()
                .db
                .query_row("SELECT COUNT(*) FROM application_answers", [], |r| r.get::<_, i64>(0))
                .unwrap()
        };
        assert_eq!(count(), 0);
        store.save_edit(draft.id, &edit("first")).unwrap();
        assert_eq!(count(), 1);
        store.decide(address, Some(Decision::Skipped)).unwrap();
        assert_eq!(count(), 0);
        let second = Draft::load(&file, address, &mut answers, false).unwrap();
        assert_ne!(draft.id, second.id);
        store.save_edit(draft.id, &edit("stale")).unwrap();
        assert_eq!(count(), 0);
        store.save_edit(second.id, &edit("second")).unwrap();
        second.remember(&essay(), "draft", true).unwrap();
        assert_eq!(count(), 2);
        store
            .record_application(&[], &Application::submitted_today("Test", address))
            .unwrap();
        store.save_edit(second.id, &edit("late")).unwrap();
        assert_eq!(count(), 0);
        assert!(store.draft_addresses().unwrap().is_empty());
    }
}
