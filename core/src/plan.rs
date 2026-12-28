//! The answer plan: what the user saved, as entries a model points at, and the check every answer
//! passes before it goes on a form.
//!
//! The model reads the wording, says what kind of question it is and which entries settle it. The
//! rules here refuse an answer whose entries may not settle that kind. They trust the model on the
//! kind itself, and on which switch in Settings a question falls under.

use std::fmt::Write as _;

use serde::Deserialize;
use serde_json::json;

use crate::answers::{Answers, Kind, Question, own_words};
use crate::model::ModelAnswer;

/// What a question wants from the user.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Asks {
    #[default]
    Fact,
    Preference,
    /// Leave to do something with the user's data, documents, image or voice, or a term that binds.
    Permission,
    /// Something the user certifies or signs, which they do on every application.
    Statement,
}

impl Asks {
    pub const NAMES: [&str; 4] = ["fact", "preference", "permission", "statement"];
}

#[derive(Clone, Debug, PartialEq)]
enum Holds {
    Resume,
    Job,
    /// Which job the application is for.
    Applying,
    Fact,
    /// The user's answer to a question, or to every question with certain words in it.
    Answer(String),
    Permission {
        given: bool,
    },
}

#[derive(Clone, Debug, PartialEq)]
struct Entry {
    id: String,
    text: String,
    holds: Holds,
}

/// Everything a model may answer one application from.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Saved(Vec<Entry>);

/// Why an answer does not go on the form.
#[derive(Clone, Debug, PartialEq)]
pub enum Refused {
    /// Only the user can decide this.
    NeedsUser,
    /// The entries leave a part of the question open. The text says which.
    NotCovered(String),
    /// The model did not say what the answer rests on, and may try once more.
    NoSupport(String),
}

/// What the user lets an employer do on every application.
const AGREES: &str = "Agree to what the employer asks for in an application, and sign it. This covers terms, privacy and data \
         sharing, tools that review the application or match it to other openings, recorded interviews, \
         confidentiality, arbitration, background checks, text messages, and contact about other openings. It covers \
         sharing the applicant's resume and contact details with the employer's partners, affiliates or clients for \
         hiring, even when the form offers a no. It covers \
         every statement that the answers are true, that a notice was read, and that the applicant completed the \
         application personally or without AI. It does not cover a school transcript or grades, a promise not to \
         work for others, or contact with the applicant's current employer.";
/// What the user lets an employer do when the switch in Settings is on.
const TRANSCRIPT: &str =
    "Share a school transcript or a record of grades with the employer that asks for it on an application.";

impl Saved {
    /// `facts` are the user's facts as `apply::facts_for_a_model` words them. `job` names the job
    /// applied for, with its place when the form gives one.
    pub fn new(answers: &Answers, facts: &[String], job: &str, description: &str) -> Self {
        let mut entries = Vec::new();
        let mut add = |id: String, text: String, holds| entries.push(Entry { id, text, holds });
        if !answers.background.is_empty() {
            add("R".into(), answers.background.join("\n"), Holds::Resume);
        }
        if !description.trim().is_empty() {
            add("J".into(), description.to_owned(), Holds::Job);
        }
        if !job.trim().is_empty() {
            let text = format!(
                "The job this application is for, when a form asks which one: {}",
                job.trim()
            );
            add("T".into(), text, Holds::Applying);
        }
        for (place, fact) in (1..).zip(facts) {
            add(format!("F{place}"), fact.clone(), Holds::Fact);
        }
        // Older files hold rules for one employer's notice, which start with its name in brackets.
        let shown = |phrase: &String| !phrase.starts_with('[');
        let rules = answers
            .rules
            .iter()
            .filter(|rule| !rule.any.is_empty() && rule.any.iter().all(shown))
            .map(|rule| {
                let except = match rule.not.is_empty() {
                    true => String::new(),
                    false => format!(", without {}", json!(rule.not)),
                };
                let asked = format!("a question with any of {}{except}", json!(rule.any));
                (asked, &rule.answer)
            });
        let given = answers
            .given
            .iter()
            .chain(&answers.remembered)
            .filter(|given| shown(&given.question))
            .map(|given| (json!(given.question).to_string(), &given.answer));
        for (place, (asked, answer)) in (1..).zip(rules.chain(given)) {
            let text = format!("To {asked}, the applicant answers {}.", json!(answer));
            add(format!("A{place}"), text, Holds::Answer(answer.clone()));
        }
        for (id, text, given) in [
            ("P-agree", AGREES, true),
            ("P-transcript", TRANSCRIPT, answers.standing.share_transcript),
        ] {
            add(id.into(), text.into(), Holds::Permission { given });
        }
        Self(entries)
    }

    /// The entries as the model reads them, the resume first.
    pub fn told(&self) -> String {
        let mut told = String::new();
        for entry in &self.0 {
            let Entry { id, text, holds } = entry;
            let _ = match holds {
                Holds::Resume => writeln!(told, "{id}, the applicant's resume:\n{text}\n"),
                Holds::Job => writeln!(told, "{id}, the job description:\n{text}\n"),
                Holds::Applying | Holds::Fact | Holds::Answer(_) => writeln!(told, "- {id}: {text}"),
                Holds::Permission { given: true } => writeln!(told, "- {id} (given): {text}"),
                Holds::Permission { given: false } => writeln!(told, "- {id} (not given): {text}"),
            };
        }
        told
    }

    /// Whether the entries `said` rests on may settle `question`. `known` is true when the answer
    /// only puts a saved value into the form's own words, so it needs no entry of its own.
    pub fn check(&self, question: &Question, said: &ModelAnswer, written: bool, known: bool) -> Result<(), Refused> {
        // The user stands behind every application, so a statement about it rests on nothing else.
        if said.asks == Asks::Statement {
            return Ok(());
        }
        if let Some(missing) = said.missing.as_ref().filter(|_| !written) {
            return Err(Refused::NotCovered(missing.clone()));
        }
        let mut used = Vec::new();
        for id in &said.uses {
            let entry = self.0.iter().find(|entry| entry.id == *id);
            used.push(entry.ok_or_else(|| Refused::NoSupport(format!("there is no entry {id:?}")))?);
        }
        if used
            .iter()
            .any(|entry| entry.holds == Holds::Permission { given: false })
        {
            return Err(Refused::NeedsUser);
        }
        let says = |word: &str| {
            used.iter()
                .any(|entry| matches!(&entry.holds, Holds::Answer(answer) if answer.trim().eq_ignore_ascii_case(word)))
        };
        if matches!(question.kind, Kind::YesNo | Kind::Choice { .. }) && says("yes") && says("no") {
            return Err(Refused::NotCovered("two of your saved answers disagree on this".into()));
        }
        if said.asks == Asks::Permission && !known {
            let granted = used.iter().any(|entry| match &entry.holds {
                Holds::Permission { given } => *given,
                Holds::Fact => agrees(&entry.text) && same_subject(&entry.text, &question.title),
                Holds::Answer(_) => same_subject(&entry.text, &question.title),
                Holds::Resume | Holds::Job | Holds::Applying => false,
            });
            return match granted {
                true => Ok(()),
                false if used.is_empty() => Err(Refused::NoSupport("uses names no entry that allows it".into())),
                false => Err(Refused::NeedsUser),
            };
        }
        // What a job asks for says nothing about the applicant, and settles what the posting says.
        if asks_what_the_posting_says(&question.title) && used.iter().any(|entry| entry.holds == Holds::Job) {
            return Ok(());
        }
        if known || used.iter().any(|entry| entry.holds != Holds::Job) {
            return Ok(());
        }
        Err(Refused::NoSupport("uses names no entry about the applicant".into()))
    }
}

/// Whether a question is about the posting's own text, as "Which language is mentioned in the job
/// description?" is. One that says "you" can ask about the applicant too.
fn asks_what_the_posting_says(title: &str) -> bool {
    let title = words(own_words(title)).collect::<Vec<_>>().join(" ");
    let has = |phrases: &[&str]| {
        phrases
            .iter()
            .any(|phrase| format!(" {title} ").contains(&format!(" {phrase} ")))
    };
    has(&[
        "job description",
        "job posting",
        "job post",
        "job ad",
        "job listing",
        "role description",
    ]) && has(&[
        "mentioned",
        "listed",
        "named",
        "stated",
        "described",
        "specified",
        "referenced",
        "mention",
        "say",
        "says",
    ]) && !has(&["you", "your", "i", "my"])
}

fn words(text: &str) -> impl Iterator<Item = String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
}

/// True when the user wrote `fact` as leave, such as "Agrees to get text messages". It reads only
/// what the user saved, never a form.
fn agrees(fact: &str) -> bool {
    words(fact).any(|word| {
        matches!(
            word.as_str(),
            "agree" | "agrees" | "allow" | "allows" | "consent" | "consents" | "opt" | "opts" | "willing" | "want"
        )
    })
}

/// True when both texts name the same thing. Leave for one thing never covers another, whatever
/// the model says, and wording this does not recognize is left to the user.
fn same_subject(entry: &str, title: &str) -> bool {
    const COMMON: [&str; 36] = [
        "about", "agree", "allow", "answe", "any", "appli", "are", "can", "compa", "conse", "does", "durin", "emplo",
        "for", "from", "have", "into", "may", "not", "our", "pleas", "posit", "provi", "quest", "role", "that", "the",
        "this", "want", "what", "when", "will", "willi", "with", "would", "your",
    ];
    let subjects = |text: &str| {
        words(text)
            .filter(|word| word.chars().count() > 2)
            .map(|word| word.chars().take(5).collect::<String>())
            .filter(|stem| !COMMON.contains(&stem.as_str()) && stem != "you" && stem != "and")
            .collect::<Vec<_>>()
    };
    let entry = subjects(entry);
    subjects(own_words(title)).iter().any(|stem| entry.contains(stem))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::answers::{Rule, Standing};

    fn saved() -> Saved {
        let answers = Answers {
            background: vec!["Built Python tools.".into()],
            rules: vec![
                Rule {
                    any: vec!["willing to relocate".into()],
                    not: vec![],
                    answer: "yes".into(),
                },
                Rule {
                    any: vec!["relocate to new york".into()],
                    not: vec![],
                    answer: "no".into(),
                },
                Rule {
                    any: vec!["[OpenAI] agree to the terms".into()],
                    not: vec![],
                    answer: "yes".into(),
                },
            ],
            standing: Standing {
                share_transcript: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let facts = [
            "Able to work onsite four or five days a week.".to_owned(),
            "Agrees to text messages about the application.".to_owned(),
            "Willing to complete a security questionnaire. Answer yes to willingness questions.".to_owned(),
        ];
        Saved::new(
            &answers,
            &facts,
            "Engineer I, San Diego",
            "Six days a week in the office.",
        )
    }

    fn check(title: &str, asks: Asks, uses: &[&str], missing: Option<&str>) -> Result<(), Refused> {
        let question = Question {
            title: title.into(),
            kind: Kind::YesNo,
            role: None,
        };
        let said = ModelAnswer {
            answer: Some("yes".into()),
            asks,
            uses: uses.iter().map(|&id| id.to_owned()).collect(),
            missing: missing.map(str::to_owned),
            ..Default::default()
        };
        saved().check(&question, &said, false, false)
    }

    #[test]
    fn an_answer_has_to_rest_on_an_entry_about_the_user() {
        let title = "Can you work onsite four days a week?";
        assert_eq!(check(title, Asks::Fact, &["F1"], None), Ok(()));
        for uses in [&[][..], &["J"], &["F1", "F99"]] {
            assert!(
                matches!(check(title, Asks::Fact, uses, None), Err(Refused::NoSupport(_))),
                "{uses:?}"
            );
        }
        let open = check(title, Asks::Fact, &["F1", "J"], Some("the sixth day"));
        assert_eq!(open, Err(Refused::NotCovered("the sixth day".into())));
        assert_eq!(check(title, Asks::Statement, &[], None), Ok(()));
        let posting = "Which programming language is explicitly mentioned in the job description?";
        assert_eq!(check(posting, Asks::Fact, &["J"], None), Ok(()));
        for (title, uses) in [
            (posting, &[][..]),
            ("Do you know the languages mentioned in the job description?", &["J"]),
            ("Years with the framework in the job description", &["J"]),
        ] {
            assert!(
                matches!(check(title, Asks::Fact, uses, None), Err(Refused::NoSupport(_))),
                "{title}"
            );
        }
        assert_eq!(
            check("What job are you applying for?", Asks::Fact, &["T"], None),
            Ok(())
        );
    }

    #[test]
    fn only_the_users_own_leave_for_the_same_thing_grants_a_permission() {
        let texts = "May we send you text messages about your application?";
        let grades = "Can we see your record of college grades?";
        assert_eq!(check(texts, Asks::Permission, &["F2"], None), Ok(()));
        assert_eq!(
            check("Can our notetaker join?", Asks::Permission, &["P-agree"], None),
            Ok(())
        );
        for (title, uses) in [
            // A fact that is no leave, leave for something else, a switch that is off, no leave at all.
            (texts, "F1"),
            (grades, "F3"),
            (grades, "F2"),
            (grades, "P-transcript"),
            (grades, "A1"),
            (grades, "R"),
            (grades, "T"),
        ] {
            assert_eq!(
                check(title, Asks::Permission, &[uses], None),
                Err(Refused::NeedsUser),
                "{title} {uses}"
            );
        }
        // A switch that is off holds the answer whatever the model calls the question.
        assert_eq!(
            check(grades, Asks::Fact, &["R", "P-transcript"], None),
            Err(Refused::NeedsUser)
        );
    }

    #[test]
    fn saved_answers_that_disagree_settle_nothing() {
        let both = check("Would you move to New York?", Asks::Preference, &["A1", "A2"], None);
        assert!(matches!(both, Err(Refused::NotCovered(_))));
    }

    #[test]
    fn the_model_reads_each_entry_with_its_id_and_none_for_one_employer() {
        let told = saved().told();
        for line in [
            "R, the applicant's resume:\nBuilt Python tools.",
            "J, the job description:\nSix days a week in the office.",
            "- T: The job this application is for, when a form asks which one: Engineer I, San Diego",
            "- F1: Able to work onsite four or five days a week.",
            "- A2: To a question with any of [\"relocate to new york\"], the applicant answers \"no\".",
            "- P-agree (given): Agree to what the employer asks for",
            "- P-transcript (not given): Share a school transcript",
        ] {
            assert!(told.contains(line), "{line}\n{told}");
        }
        assert!(!told.contains("agree to the terms"));
    }
}
