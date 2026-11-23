//! The user's standard answers, and how a question on an application form gets one.
//!
//! A question the answers do not cover gets no answer. Nothing here guesses.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use jiff::civil::Date;
use serde::Deserialize;

/// The standard answers file. It holds personal details, so it lives outside the repository.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Answers {
    pub name: String,
    pub email: String,
    pub phone: String,
    pub resume: PathBuf,
    /// As the user would type it into a location search, such as `Springfield, Illinois`.
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub rules: Vec<Rule>,
    /// Facts about the user, one per entry. A model answers from these what the rules do not cover.
    /// With no facts, no model is asked.
    #[serde(default)]
    pub facts: Vec<String>,
    /// The user's resume as text, one line per entry. A model drafts answers to essay questions
    /// from it. With no background, essay questions are left for the user.
    #[serde(default)]
    pub background: Vec<String>,
    /// The jobs the user is looking for, one statement per entry, such as levels and kinds of work.
    /// Scoring judges each posting against these and the background.
    #[serde(default)]
    pub target: Vec<String>,
    /// The user's jobs, most recent first, for forms that ask for each one in its own fields.
    #[serde(default)]
    pub work: Vec<Work>,
    /// The user's schools, most recent first, for forms that ask for each one in its own fields.
    #[serde(default)]
    pub education: Vec<Education>,
}

/// One job of the user's work history.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Work {
    pub title: String,
    pub company: String,
    #[serde(default)]
    pub location: Option<String>,
    pub from: When,
    /// Left out while the user still works there.
    #[serde(default)]
    pub to: Option<When>,
    /// True while the user still works there. A form then gets no end date.
    #[serde(default)]
    pub current: bool,
    #[serde(default)]
    pub description: Option<String>,
}

/// One school of the user's education.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Education {
    pub school: String,
    /// Spelled as the form lists it, such as `Bachelor's Degree`.
    #[serde(default)]
    pub degree: Option<String>,
    /// The field of study, such as `Computer Science`.
    #[serde(default)]
    pub field: Option<String>,
    #[serde(default)]
    pub from: Option<When>,
    #[serde(default)]
    pub to: Option<When>,
}

/// A date as exactly as the user gave it: `YYYY`, `YYYY-MM` or `YYYY-MM-DD`.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(try_from = "String")]
pub enum When {
    Year(i16),
    Month { year: i16, month: i8 },
    Day(Date),
}

impl When {
    pub fn year(self) -> i16 {
        match self {
            Self::Year(year) | Self::Month { year, .. } => year,
            Self::Day(date) => date.year(),
        }
    }

    pub fn month(self) -> Option<i8> {
        match self {
            Self::Year(_) => None,
            Self::Month { month, .. } => Some(month),
            Self::Day(date) => Some(date.month()),
        }
    }

    pub fn day(self) -> Option<i8> {
        match self {
            Self::Day(date) => Some(date.day()),
            _ => None,
        }
    }

    /// The date, when the user gave the day.
    pub fn full(self) -> Option<Date> {
        match self {
            Self::Day(date) => Some(date),
            _ => None,
        }
    }
}

impl FromStr for When {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let wrong = || format!("{text:?} is not a date written as YYYY, YYYY-MM or YYYY-MM-DD");
        let number = |part: &str, digits: usize| {
            (part.len() == digits && part.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| part.parse::<i16>().ok())
                .flatten()
        };
        match text.split('-').collect::<Vec<_>>().as_slice() {
            [year] => number(year, 4).map(Self::Year).ok_or_else(wrong),
            [year, month] => match (number(year, 4), number(month, 2)) {
                (Some(year), Some(month @ 1..=12)) => Ok(Self::Month {
                    year,
                    month: month as i8,
                }),
                _ => Err(wrong()),
            },
            [_, _, _] => text.parse().map(Self::Day).map_err(|_| wrong()),
            _ => Err(wrong()),
        }
    }
}

impl TryFrom<String> for When {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        text.parse()
    }
}

impl fmt::Display for When {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Year(year) => write!(f, "{year:04}"),
            Self::Month { year, month } => write!(f, "{year:04}-{month:02}"),
            Self::Day(date) => write!(f, "{date}"),
        }
    }
}

/// Answers every question whose text holds one of `any` and none of `not`.
/// Phrases are matched without regard to case.
///
/// A yes or no question takes `yes` or `no`. A date takes `YYYY-MM-DD`.
/// A question with options takes the text of one option.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub any: Vec<String>,
    #[serde(default)]
    pub not: Vec<String>,
    pub answer: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Question {
    pub title: String,
    pub kind: Kind,
    /// What the application system says the field is for, when it says.
    pub role: Option<Role>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Text,
    LongText,
    Email,
    Phone,
    YesNo,
    Date,
    Location,
    File,
    /// Pick one option.
    Choice {
        options: Vec<String>,
    },
    /// Pick any number of options.
    Choices {
        options: Vec<String>,
    },
    /// Search a list too long to show, such as schools or countries, and pick the item found.
    Search,
    /// A kind of field this code does not fill.
    Unsupported(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Role {
    Name,
    /// A form that asks for the name in two fields marks each of them.
    FirstName,
    LastName,
    Resume,
    /// A field of one entry in a list the form repeats for each job or each school.
    Entry(Entry),
}

/// Which entry of the user's work history or education a field belongs to, and which part of it
/// the field asks for. The index counts from 0 in the order of the answers file.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Entry {
    Work(usize, WorkPart),
    Education(usize, SchoolPart),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WorkPart {
    Title,
    Company,
    Location,
    /// Whether the user still works there.
    Current,
    From,
    To,
    Description,
    /// A part the answers file does not hold.
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SchoolPart {
    School,
    Degree,
    Field,
    From,
    To,
    /// A part the answers file does not hold.
    Other,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    Text(String),
    YesNo(bool),
    Date(When),
    File(PathBuf),
    /// The option to pick, spelled as the form spells it. For a search, what to search for.
    Choice(String),
    Choices(Vec<String>),
}

/// Why a question got no answer.
#[derive(Clone, Debug, PartialEq)]
pub enum Unanswered {
    NoRule,
    /// More than one rule covers the question, and they give different answers.
    RulesDisagree,
    NotYesOrNo(String),
    NotADate(String),
    NoSuchOption(String),
    Unsupported(String),
    /// The form has an entry for a job or a school that the answers file does not list.
    NoEntry(&'static str),
    /// The matching entry of the answers file does not give this part.
    EntryLacks(&'static str),
}

impl fmt::Display for Unanswered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRule => f.write_str("your standard answers do not cover this"),
            Self::RulesDisagree => f.write_str("two of your standard answers cover this and they differ"),
            Self::NotYesOrNo(answer) => write!(f, "this needs yes or no, and your standard answer is {answer:?}"),
            Self::NotADate(answer) => write!(f, "this needs a date, and your standard answer is {answer:?}"),
            Self::NoSuchOption(answer) => write!(f, "none of the options is your standard answer, {answer:?}"),
            Self::Unsupported(kind) => write!(f, "Maverick cannot fill a {kind} field yet"),
            Self::NoEntry(list) => write!(f, "your answers file lists no {list} entry for this"),
            Self::EntryLacks(list) => write!(f, "your {list} entry in the answers file does not give this"),
        }
    }
}

impl Kind {
    /// Turns an answer written as text into the form this kind of field takes.
    pub fn answer_from(&self, stated: &str) -> Result<Answer, Unanswered> {
        let stated = stated.trim();
        match self {
            Self::Text | Self::LongText | Self::Email | Self::Phone => Ok(Answer::Text(match stated.parse::<Date>() {
                Ok(date) => date.strftime("%B %-d, %Y").to_string(),
                Err(_) => stated.to_owned(),
            })),
            Self::Location => Ok(Answer::Text(stated.to_owned())),
            Self::YesNo => match stated.to_lowercase().as_str() {
                "yes" => Ok(Answer::YesNo(true)),
                "no" => Ok(Answer::YesNo(false)),
                _ => Err(Unanswered::NotYesOrNo(stated.to_owned())),
            },
            Self::Date => stated
                .parse()
                .map(Answer::Date)
                .map_err(|_| Unanswered::NotADate(stated.to_owned())),
            Self::Choice { options } => option(options, stated).map(Answer::Choice),
            Self::Search => Ok(Answer::Choice(stated.to_owned())),
            Self::Choices { options } => option(options, stated).map(|option| Answer::Choices(vec![option])),
            // A model cannot supply a file, and an unsupported field cannot be filled at all.
            Self::File => Err(Unanswered::NoRule),
            Self::Unsupported(kind) => Err(Unanswered::Unsupported(kind.clone())),
        }
    }
}

impl Answers {
    pub fn load(file: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(file).map_err(|error| format!("could not read {}: {error}", file.display()))?;
        serde_json::from_str(&text).map_err(|error| format!("{} is not a valid answers file: {error}", file.display()))
    }

    pub fn answer(&self, question: &Question) -> Result<Answer, Unanswered> {
        match (&question.kind, question.role) {
            (kind, Some(Role::Entry(entry))) => return self.entry_answer(entry, kind),
            (Kind::File, Some(Role::Resume)) => return Ok(Answer::File(self.resume.clone())),
            (Kind::File, _) => return Err(Unanswered::NoRule),
            (Kind::Email, _) => return Ok(Answer::Text(self.email.clone())),
            (Kind::Phone, _) => return Ok(Answer::Text(self.phone.clone())),
            (Kind::Unsupported(kind), _) => return Err(Unanswered::Unsupported(kind.clone())),
            _ => {}
        }
        let stated = match self.rule_answer(&question.title)? {
            Some(stated) => stated,
            None => match (&question.kind, question.role) {
                (Kind::Text, Some(Role::Name)) if !asks_for_part_of_a_name(&question.title) => &self.name,
                (Kind::Text, Some(Role::FirstName)) => self.name_parts().0,
                (Kind::Text, Some(Role::LastName)) => self.name_parts().1.ok_or(Unanswered::NoRule)?,
                (Kind::Location, _) => self.location.as_deref().ok_or(Unanswered::NoRule)?,
                _ => return Err(Unanswered::NoRule),
            },
        };
        question.kind.answer_from(stated)
    }

    /// The answer to one part of a job or a school, from the `work` and `education` lists.
    fn entry_answer(&self, entry: Entry, kind: &Kind) -> Result<Answer, Unanswered> {
        let stated = match entry {
            Entry::Work(index, part) => {
                let work = self.work.get(index).ok_or(Unanswered::NoEntry("work"))?;
                let yes_no = |yes: bool| Some(if yes { "yes" } else { "no" }.to_owned());
                let stated = match part {
                    WorkPart::Title => Some(work.title.clone()),
                    WorkPart::Company => Some(work.company.clone()),
                    WorkPart::Location => work.location.clone(),
                    WorkPart::Current => yes_no(work.current),
                    WorkPart::From => Some(work.from.to_string()),
                    WorkPart::To if work.current => None,
                    WorkPart::To => work.to.map(|to| to.to_string()),
                    WorkPart::Description => work.description.clone(),
                    WorkPart::Other => None,
                };
                stated.ok_or(Unanswered::EntryLacks("work"))?
            }
            Entry::Education(index, part) => {
                let school = self.education.get(index).ok_or(Unanswered::NoEntry("education"))?;
                let stated = match part {
                    SchoolPart::School => Some(school.school.clone()),
                    SchoolPart::Degree => school.degree.clone(),
                    SchoolPart::Field => school.field.clone(),
                    SchoolPart::From => school.from.map(|from| from.to_string()),
                    SchoolPart::To => school.to.map(|to| to.to_string()),
                    SchoolPart::Other => None,
                };
                stated.ok_or(Unanswered::EntryLacks("education"))?
            }
        };
        kind.answer_from(&stated)
    }

    /// The first word of the name, and the rest of it as the last name. A name of one word has no last name.
    fn name_parts(&self) -> (&str, Option<&str>) {
        match self.name.trim().split_once(char::is_whitespace) {
            Some((first, last)) => (first, Some(last.trim_start())),
            None => (self.name.trim(), None),
        }
    }

    /// The answer every matching rule agrees on, if any rule matches.
    fn rule_answer(&self, title: &str) -> Result<Option<&str>, Unanswered> {
        let title = normalized(title);
        let holds = |phrases: &[String]| phrases.iter().any(|phrase| title.contains(&normalized(phrase)));
        let mut matching = self
            .rules
            .iter()
            .filter(|rule| holds(&rule.any) && !holds(&rule.not))
            .map(|rule| rule.answer.as_str());
        let Some(first) = matching.next() else {
            return Ok(None);
        };
        if matching.all(|answer| answer == first) {
            Ok(Some(first))
        } else {
            Err(Unanswered::RulesDisagree)
        }
    }
}

fn option(options: &[String], stated: &str) -> Result<String, Unanswered> {
    options
        .iter()
        .find(|option| normalized(option) == normalized(stated))
        .cloned()
        .ok_or_else(|| Unanswered::NoSuchOption(stated.to_owned()))
}

/// True for a title such as "Legal first name", where the full name would be a wrong answer.
fn asks_for_part_of_a_name(title: &str) -> bool {
    normalized(title)
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| matches!(word, "first" | "last" | "middle" | "given" | "family"))
}

/// Lower case, with each run of white space as one space.
fn normalized(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answers() -> Answers {
        serde_json::from_str(
            r#"{
                "name": "Ada Example",
                "email": "ada@example.com",
                "phone": "+1 555 0100",
                "resume": "/tmp/ada.pdf",
                "location": "Springfield, Illinois",
                "rules": [
                    { "any": ["linkedin"], "answer": "https://linkedin.example/ada" },
                    { "any": ["sponsor"], "not": ["without"], "answer": "yes" },
                    { "any": ["authorized to work"], "not": ["sponsor"], "answer": "yes" },
                    { "any": ["start date"], "answer": "2027-01-18" },
                    { "any": ["how did you hear"], "answer": "linkedin" },
                    { "any": ["website"], "answer": "https://ada.example" },
                    { "any": ["legal name"], "answer": "Ada Byron Example" }
                ]
            }"#,
        )
        .unwrap()
    }

    fn ask(title: &str, kind: Kind) -> Result<Answer, Unanswered> {
        answers().answer(&Question {
            title: title.into(),
            kind,
            role: None,
        })
    }

    fn options(labels: &[&str]) -> Vec<String> {
        labels.iter().map(|&label| label.to_owned()).collect()
    }

    #[test]
    fn the_kind_of_field_decides_contact_details_and_the_resume() {
        assert_eq!(ask("Email", Kind::Email), Ok(Answer::Text("ada@example.com".into())));
        assert_eq!(ask("Mobile", Kind::Phone), Ok(Answer::Text("+1 555 0100".into())));
        let resume = Question {
            title: "Resume".into(),
            kind: Kind::File,
            role: Some(Role::Resume),
        };
        assert_eq!(answers().answer(&resume), Ok(Answer::File("/tmp/ada.pdf".into())));
        assert_eq!(ask("Cover letter", Kind::File), Err(Unanswered::NoRule));
    }

    #[test]
    fn the_name_field_takes_the_name_unless_a_rule_covers_its_title() {
        let name = |title: &str| {
            answers().answer(&Question {
                title: title.into(),
                kind: Kind::Text,
                role: Some(Role::Name),
            })
        };
        assert_eq!(name("Name"), Ok(Answer::Text("Ada Example".into())));
        assert_eq!(name("Legal Name"), Ok(Answer::Text("Ada Byron Example".into())));
        assert_eq!(name("Legal First Name"), Err(Unanswered::NoRule));
    }

    #[test]
    fn a_form_with_two_name_fields_gets_the_name_in_two_parts() {
        let part = |answers: &Answers, title: &str, role| {
            answers.answer(&Question {
                title: title.into(),
                kind: Kind::Text,
                role: Some(role),
            })
        };
        let mut answers = answers();
        assert_eq!(
            part(&answers, "First Name", Role::FirstName),
            Ok(Answer::Text("Ada".into()))
        );
        assert_eq!(
            part(&answers, "Last Name", Role::LastName),
            Ok(Answer::Text("Example".into()))
        );
        // A rule that covers the title wins, as it does for every other question.
        assert_eq!(
            part(&answers, "Legal Name", Role::FirstName),
            Ok(Answer::Text("Ada Byron Example".into()))
        );

        answers.name = "Ada  Byron Example".into();
        assert_eq!(
            part(&answers, "First Name", Role::FirstName),
            Ok(Answer::Text("Ada".into()))
        );
        assert_eq!(
            part(&answers, "Last Name", Role::LastName),
            Ok(Answer::Text("Byron Example".into()))
        );

        answers.name = "Ada".into();
        assert_eq!(
            part(&answers, "First Name", Role::FirstName),
            Ok(Answer::Text("Ada".into()))
        );
        assert_eq!(part(&answers, "Last Name", Role::LastName), Err(Unanswered::NoRule));
    }

    #[test]
    fn a_rule_answers_in_the_form_the_field_needs() {
        assert_eq!(
            ask("LinkedIn  Profile URL", Kind::Text),
            Ok(Answer::Text("https://linkedin.example/ada".into()))
        );
        assert_eq!(
            ask("Will you now or in the future require sponsorship?", Kind::YesNo),
            Ok(Answer::YesNo(true))
        );
        assert_eq!(
            ask("What is your earliest start date?", Kind::Date),
            Ok(Answer::Date(When::Day(jiff::civil::date(2027, 1, 18))))
        );
        assert_eq!(
            ask("Earliest start date", Kind::Text),
            Ok(Answer::Text("January 18, 2027".into()))
        );
        let hear = options(&["Company website", "LinkedIn", "Other"]);
        assert_eq!(
            ask("How did you hear about us?", Kind::Choice { options: hear.clone() }),
            Ok(Answer::Choice("LinkedIn".into()))
        );
        assert_eq!(
            ask("How did you hear about us?", Kind::Choices { options: hear }),
            Ok(Answer::Choices(vec!["LinkedIn".into()]))
        );
    }

    #[test]
    fn a_question_no_rule_covers_gets_no_answer() {
        assert_eq!(
            ask("What is your desired compensation?", Kind::Text),
            Err(Unanswered::NoRule)
        );
        assert_eq!(ask("Why us?", Kind::LongText), Err(Unanswered::NoRule));
        // The `not` phrase keeps the sponsorship rule away from this one.
        assert_eq!(
            ask("Can you work in the US without sponsorship?", Kind::YesNo),
            Err(Unanswered::NoRule)
        );
    }

    #[test]
    fn rules_that_disagree_give_no_answer() {
        assert_eq!(ask("Website or LinkedIn", Kind::Text), Err(Unanswered::RulesDisagree));
    }

    #[test]
    fn an_answer_that_does_not_fit_the_field_gives_no_answer() {
        assert_eq!(
            ask("LinkedIn member?", Kind::YesNo),
            Err(Unanswered::NotYesOrNo("https://linkedin.example/ada".into()))
        );
        assert_eq!(
            ask("LinkedIn join date", Kind::Date),
            Err(Unanswered::NotADate("https://linkedin.example/ada".into()))
        );
        let statuses = options(&["I hold a visa and need sponsorship later", "I am a citizen"]);
        assert_eq!(
            ask(
                "Are you authorized to work in the US?",
                Kind::Choice { options: statuses }
            ),
            Err(Unanswered::NoSuchOption("yes".into()))
        );
        assert_eq!(
            ask("Signature", Kind::Unsupported("Signature".into())),
            Err(Unanswered::Unsupported("Signature".into()))
        );
    }

    #[test]
    fn a_location_field_takes_the_location_and_stays_empty_without_one() {
        assert_eq!(
            ask("Where are you located?", Kind::Location),
            Ok(Answer::Text("Springfield, Illinois".into()))
        );
        let mut answers = answers();
        answers.location = None;
        let question = Question {
            title: "Where are you located?".into(),
            kind: Kind::Location,
            role: None,
        };
        assert_eq!(answers.answer(&question), Err(Unanswered::NoRule));
    }

    #[test]
    fn a_date_is_read_as_exactly_as_it_is_written() {
        assert_eq!("2023".parse(), Ok(When::Year(2023)));
        assert_eq!("2023-06".parse(), Ok(When::Month { year: 2023, month: 6 }));
        assert_eq!(" 2023-06-30 ".parse(), Ok(When::Day(jiff::civil::date(2023, 6, 30))));
        for wrong in [
            "23",
            "2023-6",
            "2023-13",
            "2023-00",
            "2023-02-30",
            "June 2023",
            "2023-06-30-1",
            "",
        ] {
            assert!(wrong.parse::<When>().is_err(), "{wrong}");
        }
        for written in ["2023", "2023-06", "2023-06-30"] {
            assert_eq!(written.parse::<When>().unwrap().to_string(), written);
        }
        let month: When = "2023-06".parse().unwrap();
        assert_eq!(
            (month.year(), month.month(), month.day(), month.full()),
            (2023, Some(6), None, None)
        );
    }

    fn with_history() -> Answers {
        let mut answers = answers();
        let history: Answers = serde_json::from_str(
            r#"{
                "name": "Ada Example", "email": "ada@example.com", "phone": "1", "resume": "/r.pdf",
                "work": [
                    { "title": "Software Engineer", "company": "Example Robotics", "from": "2023-06", "current": true,
                      "description": "Built a job queue in Rust." },
                    { "title": "Intern", "company": "Example Labs", "location": "Springfield, IL",
                      "from": "2022-05", "to": "2022-08" }
                ],
                "education": [
                    { "school": "Example University", "degree": "Bachelor's Degree", "field": "Computer Science",
                      "from": "2019", "to": "2023" }
                ]
            }"#,
        )
        .unwrap();
        answers.work = history.work;
        answers.education = history.education;
        answers
    }

    fn entry(answers: &Answers, entry: Entry, kind: Kind) -> Result<Answer, Unanswered> {
        answers.answer(&Question {
            title: "Work Experience 1: Anything".into(),
            kind,
            role: Some(Role::Entry(entry)),
        })
    }

    #[test]
    fn an_entry_field_takes_its_part_of_the_matching_job_or_school() {
        let answers = with_history();
        let text = |text: &str| Ok(Answer::Text(text.into()));
        assert_eq!(
            entry(&answers, Entry::Work(0, WorkPart::Title), Kind::Text),
            text("Software Engineer")
        );
        assert_eq!(
            entry(&answers, Entry::Work(1, WorkPart::Company), Kind::Text),
            text("Example Labs")
        );
        assert_eq!(
            entry(&answers, Entry::Work(1, WorkPart::Location), Kind::Text),
            text("Springfield, IL")
        );
        assert_eq!(
            entry(&answers, Entry::Work(0, WorkPart::Description), Kind::LongText),
            text("Built a job queue in Rust.")
        );
        assert_eq!(
            entry(&answers, Entry::Work(0, WorkPart::Current), Kind::YesNo),
            Ok(Answer::YesNo(true))
        );
        assert_eq!(
            entry(&answers, Entry::Work(1, WorkPart::Current), Kind::YesNo),
            Ok(Answer::YesNo(false))
        );
        assert_eq!(
            entry(&answers, Entry::Work(0, WorkPart::From), Kind::Date),
            Ok(Answer::Date(When::Month { year: 2023, month: 6 }))
        );
        assert_eq!(
            entry(&answers, Entry::Work(1, WorkPart::To), Kind::Date),
            Ok(Answer::Date(When::Month { year: 2022, month: 8 }))
        );
        assert_eq!(
            entry(&answers, Entry::Education(0, SchoolPart::School), Kind::Search),
            Ok(Answer::Choice("Example University".into()))
        );
        let degrees = Kind::Choice {
            options: vec!["Master's Degree".into(), "Bachelor's Degree".into()],
        };
        assert_eq!(
            entry(&answers, Entry::Education(0, SchoolPart::Degree), degrees),
            Ok(Answer::Choice("Bachelor's Degree".into()))
        );
        assert_eq!(
            entry(&answers, Entry::Education(0, SchoolPart::To), Kind::Date),
            Ok(Answer::Date(When::Year(2023)))
        );
    }

    #[test]
    fn an_entry_field_the_answers_file_does_not_cover_gets_no_answer() {
        let history = with_history();
        // A job the user still has gets no end date, and a part the file does not hold gets nothing.
        assert_eq!(
            entry(&history, Entry::Work(0, WorkPart::To), Kind::Date),
            Err(Unanswered::EntryLacks("work"))
        );
        assert_eq!(
            entry(&history, Entry::Work(0, WorkPart::Location), Kind::Text),
            Err(Unanswered::EntryLacks("work"))
        );
        assert_eq!(
            entry(&history, Entry::Education(0, SchoolPart::Other), Kind::Text),
            Err(Unanswered::EntryLacks("education"))
        );
        assert_eq!(
            entry(&history, Entry::Work(2, WorkPart::Title), Kind::Text),
            Err(Unanswered::NoEntry("work"))
        );
        assert_eq!(
            entry(&history, Entry::Education(0, SchoolPart::School), Kind::Text),
            Ok(Answer::Text("Example University".into()))
        );
        // Without the lists, every entry field is left, and the rules never answer one.
        assert_eq!(
            entry(&answers(), Entry::Work(0, WorkPart::Title), Kind::Text),
            Err(Unanswered::NoEntry("work"))
        );
        assert_eq!(
            entry(&answers(), Entry::Education(0, SchoolPart::Field), Kind::Search),
            Err(Unanswered::NoEntry("education"))
        );
    }

    #[test]
    fn an_answers_file_without_the_lists_still_loads_and_a_wrong_entry_is_an_error() {
        let plain = r#"{ "name": "A", "email": "a@example.com", "phone": "1", "resume": "/r.pdf" }"#;
        let answers: Answers = serde_json::from_str(plain).unwrap();
        assert!(answers.work.is_empty() && answers.education.is_empty());
        for wrong in [
            r#"{ "name": "A", "email": "a@example.com", "phone": "1", "resume": "/r.pdf", "work": [{ "title": "T", "company": "C", "from": "June 2023" }] }"#,
            r#"{ "name": "A", "email": "a@example.com", "phone": "1", "resume": "/r.pdf", "work": [{ "title": "T", "from": "2023" }] }"#,
            r#"{ "name": "A", "email": "a@example.com", "phone": "1", "resume": "/r.pdf", "education": [{ "school": "S", "major": "M" }] }"#,
        ] {
            assert!(serde_json::from_str::<Answers>(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_search_list_takes_the_answer_as_the_text_to_search_for() {
        assert_eq!(
            ask("How did you hear about us?", Kind::Search),
            Ok(Answer::Choice("linkedin".into()))
        );
    }

    #[test]
    fn a_misspelled_key_in_the_file_is_an_error() {
        let file = r#"{ "name": "A", "email": "a@example.com", "phone": "1", "resume": "/r.pdf", "rule": [] }"#;
        assert!(serde_json::from_str::<Answers>(file).is_err());
    }
}
