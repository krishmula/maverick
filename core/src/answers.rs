//! The user's standard answers, and how a question on an application form gets one.
//!
//! A question the answers do not cover gets no answer. Nothing here guesses.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use jiff::civil::Date;
use serde::{Deserialize, Serialize};

use crate::resumes;
use crate::voice::Voice;

/// The standard answers file. It holds personal details, so it lives outside the repository.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Answers {
    /// The name the user goes by, such as `Ada Example`.
    #[serde(default)]
    pub name: String,
    /// The name on the user's papers, when it differs from `name`. A question that asks for the
    /// legal name takes it from here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legal_name: Option<LegalName>,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub phone: String,
    #[serde(default)]
    pub resume: PathBuf,
    /// The user's school transcript. A form that asks for a transcript file takes this one, when
    /// `Standing::share_transcript` allows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<PathBuf>,
    /// As the user would type it into a location search, such as `Springfield, Illinois`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// Where the user gets mail. A form that asks for the address in parts takes them from here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<Address>,
    /// The jobs the user has held, the newest first. A form that asks for each job on its own
    /// takes them from here, in this order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub work: Vec<Work>,
    /// The schools the user went to, the newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub education: Vec<School>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<Rule>,
    /// Facts about the user, one per entry. A model answers from these what the rules do not cover.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub facts: Vec<String>,
    /// The user's resume as text, one line per entry. A model drafts answers to essay questions
    /// from it and the saved facts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub background: Vec<String>,
    /// What the user chooses to tell an employer about gender, ethnicity, veteran status and
    /// disability, one statement per entry. A form's voluntary questions are answered from these
    /// and from the facts. With no entry, those questions are left for the user.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disclosures: Vec<String>,
    /// The jobs the user is looking for, one statement per entry, such as levels and kinds of work.
    /// Scoring judges each posting against these and the background.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub target: Vec<String>,
    /// The answers the user gave once for every form.
    #[serde(default, skip_serializing_if = "Standing::is_default")]
    pub standing: Standing,
    /// Only for a run started by Let Maverick finish. Never saved or loaded.
    #[serde(skip)]
    pub handed_back: bool,
    #[serde(skip)]
    pub eightfold_google_sites: Vec<String>,
    #[serde(skip)]
    pub eightfold_google_account: Option<String>,
    /// What the user answered for this one application, away from the form. Never saved here.
    #[serde(skip)]
    pub given: Vec<Given>,
    /// The questions an earlier fill of this form settled. Their fields keep what they hold.
    #[serde(skip)]
    pub settled: Vec<String>,
    /// Answers the user gave to earlier forms, loaded from `given-answers.json` beside the answers
    /// file. They count only for the same question, word for word, when nothing else answers it.
    #[serde(skip)]
    pub remembered: Vec<Given>,
    /// How the user writes, loaded from `voice.json` beside the answers file when present.
    #[serde(skip)]
    pub voice: Voice,
}

/// One question the user answered, and the answer as text.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Given {
    pub question: String,
    pub answer: String,
}

/// Words that tie a question to one employer or one job, so its answer says nothing about the next.
const ABOUT_THIS_JOB: [&str; 18] = [
    "here",
    "us",
    "our",
    "ours",
    "we",
    "this",
    "previously",
    "referred",
    "referral",
    "company",
    "employer",
    "role",
    "position",
    "team",
    "hear",
    "start",
    "available",
    "availability",
];

fn given_file(answers_file: &Path) -> PathBuf {
    answers_file.with_file_name("given-answers.json")
}

/// The answers in `given-answers.json`. A missing file holds none.
fn load_given(answers_file: &Path) -> Result<Vec<Given>, String> {
    let file = given_file(answers_file);
    match fs::read_to_string(&file) {
        Ok(text) => serde_json::from_str(&text).map_err(|error| format!("{} is not valid: {error}", file.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(format!("could not read {}: {error}", file.display())),
    }
}

/// Keeps `answer` for the next form that asks `question` in the same words. Returns false for a
/// question about one employer, which `company` names, or one whose answer is an essay or a date.
pub fn remember(answers_file: &Path, question: &Question, answer: &str, company: Option<&str>) -> Result<bool, String> {
    let title = normalized(&question.title);
    let about_this_job = title
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| ABOUT_THIS_JOB.contains(&word))
        || company.is_some_and(|company| title.contains(&normalized(company)));
    if about_this_job || matches!(question.kind, Kind::LongText | Kind::Date) || question.title.contains(FOLLOWS) {
        return Ok(false);
    }
    let mut kept = load_given(answers_file)?;
    kept.retain(|given| normalized(&given.question) != title);
    kept.push(Given {
        question: question.title.clone(),
        answer: answer.to_owned(),
    });
    let file = given_file(answers_file);
    let next = file.with_extension("json.new");
    let text = serde_json::to_string_pretty(&kept).expect("given answers always serialize");
    fs::write(&next, text + "\n")
        .and_then(|()| fs::rename(&next, &file))
        .map_err(|error| format!("could not write {}: {error}", file.display()))?;
    Ok(true)
}

/// The name on the user's papers.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LegalName {
    pub first: String,
    pub last: String,
}

/// Answers the user gave once for every form, to questions whose wording differs on each form.
/// Files from before 1.4 also hold switches for consents, which Maverick now always gives.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Standing {
    /// Share the saved school transcript with an employer that asks for it on an application.
    #[serde(default)]
    pub share_transcript: bool,
    /// How a question about expected pay is answered. With none, it is left for the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pay: Option<Pay>,
    /// The yearly pay a required question gets when the posting states no range. An optional
    /// question stays empty. With none, the question is left for the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pay_without_a_range: Option<u32>,
}

impl Standing {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum Pay {
    /// The middle of the pay range the posting states. A posting without a range gets no answer.
    PostedMidpoint,
}

/// A postal address in the parts forms ask for.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Address {
    pub street: String,
    pub city: String,
    /// The state or province, written out, such as `Illinois`.
    pub region: String,
    pub postal_code: String,
    /// The country as forms list it, such as `United States of America`.
    pub country: String,
}

/// One job the user has held.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Work {
    pub title: String,
    pub company: String,
    pub location: String,
    /// The first month, as `YYYY-MM`.
    pub from: String,
    /// The last month, as `YYYY-MM`. Left out for the job the user holds now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

/// One school the user went to.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct School {
    pub school: String,
    /// The degree as the user writes it, such as `Master of Science`.
    pub degree: String,
    pub field: String,
    /// The first and the last year, as `YYYY`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grade: Option<String>,
}

/// Answers every question whose text holds one of `any` and none of `not`.
/// Phrases are matched without regard to case.
///
/// A yes or no question takes `yes` or `no`. A date takes `YYYY-MM-DD`.
/// A question with options takes the text of one option.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub any: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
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
    /// Pick one option from a list that shows its options only after a search for some text.
    Search,
    /// A kind of field this code does not fill.
    Unsupported(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Role {
    Name,
    /// A form that asks for the name in two fields marks each of them.
    FirstName,
    /// Only a rule answers this. Most users have no middle name to give.
    MiddleName,
    LastName,
    /// The first and the last name on the user's papers, where the form says so without words.
    LegalFirstName,
    LegalLastName,
    /// Whether the user goes by another name than the one on their papers.
    HasPreferredName,
    Resume,
    Street,
    City,
    Region,
    PostalCode,
    Country,
    /// Which kind of phone the number belongs to, such as mobile.
    PhoneKind,
    /// The country code of the phone number, in a field of its own.
    PhoneCode,
    /// The skills on the user's resume, for a list that takes each one on its own.
    Skills,
    /// The day the form is filled, where the user signs a statement.
    Today,
    /// The full name that signs an Oracle application.
    OracleSignature,
    /// A part of the job at this place in the user's list of jobs.
    Work(usize, WorkPart),
    /// A part of the school at this place in the user's list of schools.
    School(usize, SchoolPart),
}

impl Role {
    /// False for a field whose answer is the user's own record and nothing else, such as the
    /// title of the second job. A model would make one up from the user's facts.
    pub fn takes_a_model_answer(self) -> bool {
        !matches!(
            self,
            Self::MiddleName
                | Self::HasPreferredName
                | Self::PhoneKind
                | Self::PhoneCode
                | Self::Skills
                | Self::Today
                | Self::OracleSignature
                | Self::Work(..)
                | Self::School(..)
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WorkPart {
    Title,
    Company,
    Location,
    /// Whether the user holds this job now.
    Current,
    From,
    To,
    Description,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SchoolPart {
    Name,
    Degree,
    Field,
    Grade,
    From,
    To,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    Text(String),
    YesNo(bool),
    Date(Date),
    File(PathBuf),
    /// The option to pick, spelled as the form spells it.
    Choice(String),
    Choices(Vec<String>),
}

/// Why a question got no answer.
#[derive(Clone, Debug, PartialEq)]
pub enum Unanswered {
    NeedsUser,
    NoRule,
    /// What the user saved does not settle the question. The text says what is open.
    Unresolved(String),
    NotRehearsed,
    /// More than one rule covers the question, and they give different answers.
    RulesDisagree,
    NotYesOrNo(String),
    NotADate(String),
    NoSuchOption(String),
    Unsupported(String),
    /// The form held an answer before the fill, and the standard answers have none to replace it.
    Held,
    /// Another answer makes this field go away, as the last month of a job the user holds now.
    NotNeeded,
    /// The form tells people not to write here. It is there to catch programs.
    LeftBlank,
}

impl fmt::Display for Unanswered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NeedsUser => f.write_str("this question needs your decision"),
            Self::NotRehearsed => f.write_str("the rehearsal skips essay writing"),
            Self::Unresolved(why) => f.write_str(why),
            Self::NoRule => f.write_str("no saved answer matched this field"),
            Self::RulesDisagree => f.write_str("two of your standard answers cover this and they differ"),
            Self::NotYesOrNo(answer) => write!(f, "this needs yes or no, and your standard answer is {answer:?}"),
            Self::NotADate(answer) => write!(f, "this needs a date, and your standard answer is {answer:?}"),
            Self::NoSuchOption(answer) => write!(f, "none of the options is your standard answer, {answer:?}"),
            Self::Unsupported(kind) => write!(f, "Maverick cannot fill a {kind} field yet"),
            Self::Held => f.write_str("the form already held an answer, and Maverick kept it"),
            Self::NotNeeded => f.write_str("another answer on this page makes this one unnecessary"),
            Self::LeftBlank => f.write_str("the form asks people to leave this one blank"),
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
            Self::Search => Ok(Answer::Text(stated.to_owned())),
            Self::Location => Ok(Answer::Text(as_searched(stated))),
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
            Self::Choices { options } => option(options, stated).map(|option| Answer::Choices(vec![option])),
            // A model cannot supply a file, and an unsupported field cannot be filled at all.
            Self::File => Err(Unanswered::NoRule),
            Self::Unsupported(kind) => Err(Unanswered::Unsupported(kind.clone())),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Decision {
    /// Takes the user's name, initials or the date as a signature.
    Sign,
    /// A consent or a statement the user makes on every application.
    Agree,
    /// Sounds like either of those, and can hold a fact or a refusal. Only its whole wording tells.
    Read,
    Disability,
}

/// True for a field that a person fills with a signature.
fn asks_to_sign(title: &str) -> bool {
    [
        "signature",
        "sign here",
        "sign below",
        "sign and date",
        "sign your name",
        "type your name",
        "type your full",
        "type your legal",
        "typing your name",
        "typing your full",
        "typing your legal",
        "enter your name and",
        "enter your full name and",
        "your initials",
        "initial here",
        "please initial",
        "today's date",
        "date signed",
    ]
    .iter()
    .any(|phrase| title.contains(phrase))
}

pub(crate) fn application_terms(title: &str) -> bool {
    // Match the entire label so a separate attestation or an opt-out cannot slip in.
    let title = normalized(title);
    let label = title.trim_end_matches(['*', ' ', '.']);
    let label = label.strip_prefix("yes, ").unwrap_or(label);
    let terms = [
        "i have read and consent to ",
        "i have read and agree to ",
        "i have read and accept ",
        "i agree to ",
        "i agree with ",
        "i accept ",
        "do you agree to ",
        "do you accept ",
    ]
    .iter()
    .find_map(|prefix| label.strip_prefix(prefix))
    .unwrap_or(label);
    let terms = terms.strip_prefix("the ").unwrap_or(terms).trim_end_matches('?');
    matches!(
        terms,
        "terms and conditions"
            | "terms & conditions"
            | "terms of use"
            | "terms of service"
            | "application terms"
            | "applicant terms and conditions"
    )
}

const DISABILITY_YES: &str = "yes, i have a disability, or have had one in the past";
const DISABILITY_NO: &str = "no, i do not have a disability and have not had one in the past";

// Only routine accuracy confirmations. Additional promises (for example that the
// applicant filled the form personally) require their own decision.
fn confirms_accuracy(label: &str) -> bool {
    const CONSEQUENCES: &str = ". i understand that any misrepresentation, omission or falsification may \
        disqualify me from further consideration or may result in termination of employment if discovered later";
    let statement = label.strip_suffix(CONSEQUENCES).unwrap_or(label);
    let Some(statement) = [
        "i certify that ",
        "i hereby certify that ",
        "i confirm that ",
        "i attest that ",
    ]
    .iter()
    .find_map(|prefix| statement.strip_prefix(prefix)) else {
        return false;
    };
    let Some(accuracy) = [
        "all information i have provided in this application is ",
        "the information provided is ",
        "the information i have provided is ",
        "all information provided is ",
        "my answers are ",
    ]
    .iter()
    .find_map(|prefix| statement.strip_prefix(prefix)) else {
        return false;
    };
    matches!(
        accuracy
            .strip_suffix(" to the best of my knowledge")
            .unwrap_or(accuracy),
        "true"
            | "accurate"
            | "true and correct"
            | "true and complete"
            | "true and accurate"
            | "accurate and complete"
            | "complete and accurate"
            | "true, complete and correct"
            | "true, accurate and complete"
    )
}

// A full-sentence choice is meaningful only under its corresponding notice.
// Never accept it under an unrelated title or treat a past action as consent.
fn arbitration_option(title: &str, option: &str) -> bool {
    matches!(
        (
            title.trim_end_matches(['*', ' ', '.', ':', '?']),
            option.trim_end_matches('.')
        ),
        (
            "please read the arbitration agreement below",
            "i will read the arbitration agreement below"
        ) | (
            "agreement to arbitrate",
            "i understand and agree to the terms of the agreement to arbitrate set forth above"
        )
    )
}

fn accepts(label: &str) -> bool {
    matches!(
        label
            .strip_prefix("yes, ")
            .unwrap_or(label)
            .trim_end_matches(['.', '*', ' ']),
        "yes"
            | "agree"
            | "accept"
            | "acknowledge"
            | "confirm"
            | "i agree"
            | "i consent"
            | "i accept"
            | "i acknowledge"
            | "i confirm"
            | "i understand"
            | "i have read and agree"
    )
}

const PLAIN_REFUSALS: [&str; 8] = [
    "i do not agree",
    "i do not consent",
    "i do not accept",
    "i do not acknowledge",
    "i don't agree",
    "i disagree",
    "do not agree",
    "disagree",
];

/// The plain way to refuse, alone or with the name of what is refused.
fn refuses(label: &str) -> bool {
    let label = label.strip_prefix("no, ").unwrap_or(label);
    let label = label
        .strip_suffix(" to the terms of the arbitration agreement.")
        .unwrap_or(label);
    PLAIN_REFUSALS.contains(&label.trim_end_matches('.'))
}

impl Question {
    /// Whether the user can answer this away from the form. A signature, a consent, a file and
    /// anything else that has to be read in place needs the form itself.
    pub fn takes_a_short_answer(&self) -> bool {
        matches!(
            self.kind,
            Kind::Text | Kind::LongText | Kind::YesNo | Kind::Date | Kind::Location | Kind::Choice { .. }
        ) && self.role.is_none_or(Role::takes_a_model_answer)
            && self.decision().is_none()
            && !["signature", "password", "verification code", "one-time code"]
                .iter()
                .any(|word| self.title.to_lowercase().contains(word))
    }

    /// Reads what the user typed as an answer, in the words the form takes. A choice also goes by
    /// its number in the list, or by the start of its text when only one option starts that way.
    pub fn read_reply(&self, typed: &str) -> Result<String, String> {
        let typed = typed.trim();
        if typed.is_empty() {
            return Err("The answer was empty.".to_owned());
        }
        if let Kind::Choice { options } = &self.kind {
            if let Ok(exact) = option(options, typed) {
                return Ok(exact);
            }
            if let Some(picked) = typed
                .parse::<usize>()
                .ok()
                .and_then(|number| options.get(number.checked_sub(1)?))
            {
                return Ok(picked.clone());
            }
            let start = normalized(typed);
            let mut matching = options.iter().filter(|option| normalized(option).starts_with(&start));
            return match (matching.next(), matching.next()) {
                (Some(only), None) => Ok(only.clone()),
                (Some(_), Some(_)) => Err(format!("More than one option starts with {typed:?}.")),
                (None, _) => Err(format!("No option starts with {typed:?}.")),
            };
        }
        match self.kind.answer_from(typed) {
            Ok(_) => Ok(typed.to_owned()),
            Err(Unanswered::NotADate(_)) => Err(format!("{typed:?} is not a date. Write it as 2027-01-31.")),
            Err(Unanswered::NotYesOrNo(_)) => Err("Answer yes or no.".to_owned()),
            Err(why) => Err(format!("{why}.")),
        }
    }

    /// Whether this asks for the user's school transcript, or for leave to share it. The user's
    /// saved permission decides it, never a model on its own.
    fn asks_about_transcript(&self) -> bool {
        matches!(
            self.kind,
            Kind::YesNo | Kind::Choice { .. } | Kind::Choices { .. } | Kind::File | Kind::Unsupported(_)
        ) && own_words(&self.title).to_lowercase().contains("transcript")
    }

    /// True for a list of bare years under a title that asks for nothing but the graduation year.
    /// The saved education answers it, and no option states anything more.
    fn asks_only_the_graduation_year(&self, title: &str) -> bool {
        let year = |label: &String| label.trim().len() == 4 && label.trim().parse::<u16>().is_ok();
        matches!(&self.kind, Kind::Choice { options } if !options.is_empty() && options.iter().all(year))
            && matches!(
                title.trim_end_matches(['*', ' ', '?', '.', '\u{2731}']),
                "graduation year"
                    | "year of graduation"
                    | "anticipated year of graduation"
                    | "anticipated graduation year"
                    | "expected year of graduation"
                    | "expected graduation year"
            )
    }

    /// Whether the question sets a condition that a rule about a few of its words could miss, such
    /// as a deadline or present residence. Only a rule with the whole question answers it, and
    /// without one a model reads all of it against what the user saved.
    fn needs_the_whole_question(&self) -> bool {
        let selects = matches!(self.kind, Kind::YesNo | Kind::Choice { .. } | Kind::Choices { .. });
        if selects && self.asks_about_residence() {
            return true;
        }
        let title = normalized(own_words(&self.title));
        if self.role.is_some() || self.asks_only_the_graduation_year(&title) {
            return false;
        }
        let mut text = title.clone();
        if let Kind::Choice { options } | Kind::Choices { options } = &self.kind {
            text.push(' ');
            text.push_str(&normalized(&options.join(" ")));
        }
        let has = |words: &[&str]| words.iter().any(|word| text.contains(word));
        let dated = has(&[
            "before ",
            "after ",
            " by ",
            "between ",
            "until ",
            "through ",
            "within ",
            "at least ",
            "expire",
            "valid for",
        ]) || text
            .split(|c: char| !c.is_ascii_digit())
            .any(|n| n.len() == 4 && n.starts_with("20"));
        dated && !title.starts_with("how many years") && has(&["graduat", "visa", "opt ", "cpt ", "work authoriz"])
            || has(&[
                "unrestricted",
                "without restriction",
                "without any restriction",
                "permanent work authorization",
                "indefinitely",
                "without sponsorship",
                "without visa sponsorship",
            ])
    }

    // A relocation rule cannot by itself establish present residence, especially when
    // a radio option adds a condition to an otherwise simple question.
    fn asks_about_residence(&self) -> bool {
        let mentions = |label: &str| {
            let text = normalized(label).replace("residing in the same household", "");
            [
                "live in ",
                "living in ",
                "reside in ",
                "residing in ",
                "currently based",
                "currently located",
                "within commuting",
                "commuting distance",
                "local to ",
                "already based",
                "already located",
            ]
            .iter()
            .any(|phrase| text.contains(phrase))
        };
        mentions(own_words(&self.title))
            || matches!(&self.kind, Kind::Choice {options} | Kind::Choices {options}
                if options.iter().any(|o| mentions(o)))
    }

    /// Options can make a stronger assertion than the question itself.
    ///
    /// Maverick signs and agrees on every application: the user decided that once, for all of them.
    pub(crate) fn decision(&self) -> Option<Decision> {
        let title = normalized(own_words(&self.title)).replace(['\u{201c}', '\u{201d}'], "\"");
        let title = [
            "by checking this box, ",
            "by clicking \"i agree\", ",
            "by selecting \"i agree,\" ",
            "by selecting \"i agree\", ",
        ]
        .iter()
        .find_map(|lead| title.strip_prefix(lead))
        .unwrap_or(&title)
        .to_owned();
        if self.asks_only_the_graduation_year(&title) || asks_only_for_a_fact(&title) {
            return None;
        }
        let mut text = title.clone();
        if let Kind::Choice { options } | Kind::Choices { options } = &self.kind {
            text.push(' ');
            text.push_str(&normalized(&options.join(" ")));
        }
        let written = matches!(self.kind, Kind::Text | Kind::LongText | Kind::Date);
        if written && !title.ends_with('?') && asks_to_sign(&title.replace('\u{2019}', "'")) {
            return Some(Decision::Sign);
        }
        let has = |words: &[&str]| words.iter().any(|word| text.contains(word));
        let label = title.trim_end_matches(['*', ' ', '.', ':', '?']);
        let plain = match &self.kind {
            Kind::YesNo => true,
            Kind::Choice { options } | Kind::Choices { options } => options.iter().all(|option| {
                let option = normalized(option);
                accepts(&option)
                    || arbitration_option(label, &option)
                    || refuses(&option)
                    || matches!(option.as_str(), "no" | "i decline" | "decline" | "i do not confirm")
            }),
            _ => false,
        };
        if application_terms(&title) {
            return Some(if plain { Decision::Agree } else { Decision::Read });
        }
        if plain {
            if confirms_accuracy(label)
                || matches!(
                    label,
                    "i agree"
                        | "i accept"
                        | "i acknowledge"
                        | "i confirm"
                        | "i understand"
                        | "i certify"
                        | "ai policy for application"
                )
            {
                return Some(Decision::Agree);
            }
            if matches!(
                label,
                "data consent"
                    | "privacy consent"
                    | "data privacy consent"
                    | "by checking this you agree to the microsoft data privacy notice (dpn)"
                    | "please read the privacy policy"
                    | "please read the privacy notice"
            ) {
                return Some(Decision::Agree);
            }
            // Match the object of a confirmation, not just its opening words.
            for prefix in [
                "i acknowledge that i have read and understood ",
                "i have read and acknowledge ",
                "i have read and accept ",
                "i have read and consent to ",
                "i confirm that i agree to ",
                "i confirm that i accept ",
                "i have read ",
                "i have read and agree to ",
                "i have read and understood ",
                "i have read and understand ",
                "i confirm that i have read ",
                "i confirm i have read ",
                "i acknowledge that i have read ",
                "i confirm that i have read and agree to ",
                "i confirm that i have read and understood ",
                "i acknowledge receipt of ",
            ] {
                if let Some(object) = label.strip_prefix(prefix) {
                    let object = object.strip_prefix("the ").unwrap_or(object);
                    if matches!(
                        object,
                        "privacy policy"
                            | "privacy notice"
                            | "candidate privacy policy"
                            | "applicant privacy policy"
                            | "candidate privacy notice"
                            | "applicant privacy notice"
                            | "recruiting privacy policy"
                            | "data privacy notice"
                    ) || application_terms(object)
                    {
                        return Some(Decision::Agree);
                    }
                }
            }
            if matches!(
                label,
                "please read the arbitration agreement below"
                    | "arbitration agreement"
                    | "agreement to arbitrate"
                    | "applicant arbitration agreement acknowledgement"
            ) {
                return Some(Decision::Agree);
            }
        }
        if has(&[
            "ai policy for application",
            "ai usage policy",
            "candidate ai policy",
            "personally completed this application",
            "i have opened, read, and understood",
            "signature",
            "sign here",
            "type your name",
            "i certify",
            "i confirm that",
            "i affirm",
            "i declare",
            "i have read",
            "i have not used",
            "no ai",
            "artificial intelligence was not",
            "i hereby certify",
            "i attest",
            "i hereby attest",
            "do you certify",
            "do you attest",
            "true and correct",
            "true and complete",
            "accurate and complete",
            "complete and accurate",
            "without ai",
            "without the use of ai",
            "did not use ai",
            "human only",
            "human-only",
            "i am human",
            "i am a human",
            "i am not a robot",
            "my own work",
            "under penalty of perjury",
        ]) {
            return Some(Decision::Read);
        }
        // Workday labels the disability group "Please check one of the boxes below".
        // Identify the standard form by its options, never by that generic prompt.
        if let Kind::Choice { options } | Kind::Choices { options } = &self.kind
            && options.iter().any(|o| normalized(o) == DISABILITY_YES)
            && options.iter().any(|o| normalized(o) == DISABILITY_NO)
        {
            return Some(Decision::Disability);
        }
        let consents = [
            has(&[
                "privacy",
                "data processing",
                "processing of my personal",
                "personal data",
                "personal information",
                "data policy",
                "demographic data",
            ]),
            has(&["recording", "recorded", "record my", "record the"]) && has(&["interview"]),
            has(&[
                "confidentiality",
                "confidential information",
                "non-disclosure",
                "nondisclosure",
                "non disclosure",
            ]) || text.split(|c: char| !c.is_alphanumeric()).any(|word| word == "nda"),
            has(&["arbitrat"]),
        ];
        if consents.contains(&true) {
            let affirmative = matches!(
                title.trim_end_matches(['*', ' ', '.']),
                "agreement to arbitrate"
                    | "applicant arbitration agreement acknowledgement"
                    | "candidate confidentiality acknowledgment"
                    | "interview work product and confidential information acknowledgment"
                    | "privacy policy"
                    | "privacy notice"
                    | "applicant privacy notice"
                    | "candidate privacy notice"
                    | "interview recording consent"
            ) || [
                "i agree",
                "i consent",
                "i accept",
                "i acknowledge",
                "do you agree",
                "do you consent",
                "do you accept",
                "do you acknowledge",
                "i understand that the information i have provided",
                "do you allow",
                "allow recording",
                "agree to",
                "consent to",
                "acknowledge the",
                "acknowledgement of",
                "acknowledgment of",
            ]
            .iter()
            .any(|phrase| title.starts_with(phrase));
            // The plain way to refuse stands beside the way to agree, and takes nothing back from it.
            let asked = match &self.kind {
                Kind::Choice { options } | Kind::Choices { options } => options
                    .iter()
                    .map(|label| normalized(label))
                    .filter(|label| !refuses(label))
                    .fold(title.clone(), |asked, label| asked + " " + &label),
                _ => title.clone(),
            };
            let allowed = affirmative
                && ![
                    "do not",
                    "never ",
                    "not to ",
                    "and confirm",
                    "and certify",
                    "and attest",
                    "and affirm",
                    "and declare",
                    "not be recorded",
                    "don't",
                    "decline to",
                    "opt out",
                    "opt-out",
                    "disagree",
                    "not agree",
                    "not consent",
                    "marketing",
                    "mailing list",
                    "talent community",
                    "terms and conditions",
                    "background check",
                    "previous employer",
                    "currently bound",
                    "subject to",
                    "have you signed",
                ]
                .iter()
                .any(|phrase| asked.contains(phrase));
            return Some(if allowed { Decision::Agree } else { Decision::Read });
        }
        has(&[
            "i confirm",
            "i agree",
            "i acknowledge",
            "i consent",
            "do you agree",
            "do you consent",
            "terms and conditions",
            "i accept",
        ])
        .then_some(Decision::Read)
    }
}

/// True for a question that asks how things are, though it uses the words of an agreement. The
/// user's facts answer it: whether an old employer binds the user, and whether tools may help
/// review the application.
fn asks_only_for_a_fact(title: &str) -> bool {
    let has = |words: &[&str]| words.iter().any(|word| title.contains(word));
    let binds = has(&["compete", "covenant"])
        && [
            "are you subject to",
            "are you currently subject to",
            "are you bound by",
            "are you currently bound by",
            "are you prohibited",
            "are you a party to",
            "do you have a",
        ]
        .iter()
        .any(|start| title.starts_with(start));
    let reviews = has(&["would you like us to use automated tools"]);
    (binds || reviews) && !has(&["certify", "attest", "agree to", "i agree", "acknowledge", "arbitrat"])
}

impl Answers {
    pub fn load(file: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(file).map_err(|error| format!("could not read {}: {error}", file.display()))?;
        serde_json::from_str(&text).map_err(|error| format!("{} is not a valid answers file: {error}", file.display()))
    }

    /// Loads the answers file and `voice.json` beside it when present.
    pub fn load_with_voice(file: &Path) -> Result<Self, String> {
        let mut answers = Self::load(file)?;
        answers.voice = Voice::load(&file.with_file_name("voice.json"))?;
        answers.remembered = load_given(file)?;
        if let Ok(sites) = fs::read_to_string(file.with_file_name("eightfold-google-sites.txt")) {
            answers.eightfold_google_account = fs::read_to_string(file.with_file_name("eightfold-google-account.txt"))
                .ok()
                .map(|email| email.trim().to_owned())
                .filter(|email| email.contains('@') && !email.contains(char::is_whitespace));
            answers.eightfold_google_sites = sites
                .lines()
                .map(str::trim)
                .filter(|host| !host.is_empty())
                .map(str::to_owned)
                .collect();
        }
        Ok(answers)
    }

    pub fn load_optional(file: &Path) -> Result<Option<Self>, String> {
        match fs::read_to_string(file) {
            Ok(text) => serde_json::from_str(&text)
                .map(Some)
                .map_err(|error| format!("{} is not a valid answers file: {error}", file.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("could not read {}: {error}", file.display())),
        }
    }

    pub fn save(&self, file: &Path) -> Result<(), String> {
        if let Some(folder) = file.parent() {
            fs::create_dir_all(folder).map_err(|error| format!("could not create {}: {error}", folder.display()))?;
        }
        let text = serde_json::to_string_pretty(self).expect("answers always serialize");
        fs::write(file, text + "\n").map_err(|error| format!("could not write {}: {error}", file.display()))
    }

    pub fn answer(&self, question: &Question) -> Result<Answer, Unanswered> {
        let title = normalized(&question.title);
        let from = |answers: &[Given]| {
            let given = answers.iter().find(|given| normalized(&given.question) == title)?;
            question.kind.answer_from(&given.answer).ok()
        };
        if asks_to_stay_blank(&question.title) {
            return from(&self.given).ok_or(Unanswered::LeftBlank);
        }
        // A question that takes the user's own decision is never answered away from the form.
        if !question.takes_a_short_answer() {
            return self.standard_answer(question);
        }
        if let Some(answer) = from(&self.given) {
            return Ok(answer);
        }
        self.standard_answer(question)
            .or_else(|why| from(&self.remembered).ok_or(why))
    }

    fn standard_answer(&self, question: &Question) -> Result<Answer, Unanswered> {
        let decision = question.decision();
        let unshared = question.asks_about_transcript() && !self.standing.share_transcript;
        if decision.is_some() || unshared && question.kind != Kind::File || question.needs_the_whole_question() {
            let decided = self.rule_answer(own_words(&question.title)).ok().flatten();
            let Some(decision) = decision else {
                let open = match unshared {
                    true => Unanswered::NeedsUser,
                    false => Unanswered::NoRule,
                };
                return question.kind.answer_from(decided.ok_or(open)?);
            };
            let ours = match decision {
                Decision::Disability => self.disability_choice().map(str::to_owned),
                Decision::Sign | Decision::Agree => self.signed(question),
                Decision::Read => None,
            };
            let open = match (&question.kind, decision) {
                (Kind::Unsupported(kind), _) => Unanswered::Unsupported(kind.clone()),
                (_, Decision::Disability) => Unanswered::NeedsUser,
                // A model reads the wording.
                _ => Unanswered::NoRule,
            };
            return decided
                .or(ours.as_deref())
                .and_then(|value| question.kind.answer_from(value).ok())
                .ok_or(open);
        }

        match (&question.kind, question.role) {
            (Kind::File, Some(Role::Resume)) => return Ok(Answer::File(self.resume.clone())),
            (Kind::File, _) => {
                let transcript = self.transcript.clone().filter(|_| question.asks_about_transcript());
                let transcript = transcript.ok_or(Unanswered::NoRule)?;
                if unshared || self.refuses_transcript() {
                    return Err(Unanswered::NeedsUser);
                }
                return Ok(Answer::File(transcript));
            }
            (Kind::Email | Kind::Phone, _) => {
                let title = own_words(&question.title);
                if let Some(answer) = self.rule_answer(title).ok().flatten() {
                    return question.kind.answer_from(answer);
                }
                if asks_about_another_person(title) {
                    return Err(Unanswered::NoRule);
                }
                let own = match question.kind {
                    Kind::Email => &self.email,
                    _ => &self.phone,
                };
                return Ok(Answer::Text(own.clone()));
            }
            (Kind::Unsupported(kind), _) => return Err(Unanswered::Unsupported(kind.clone())),
            // A rule about the phone number must not answer these two.
            (kind, Some(Role::PhoneKind)) => return phone_kind(kind),
            (kind, Some(Role::Skills)) => {
                let skills = resumes::skills(&self.background);
                return match kind {
                    _ if skills.is_empty() => Err(Unanswered::NoRule),
                    Kind::Search => Ok(Answer::Choices(skills)),
                    kind => kind.answer_from(&skills.join(", ")),
                };
            }
            (_, Some(Role::PhoneCode)) => return Err(Unanswered::NoRule),
            (kind, Some(Role::Today)) => return kind.answer_from(&today()),
            (kind, Some(Role::HasPreferredName)) => {
                return kind.answer_from(if self.goes_by_another_name() { "yes" } else { "no" });
            }
            (kind, Some(Role::Work(place, part))) => {
                let job = self.work.get(place).ok_or(Unanswered::NoRule)?;
                return job.answer(part, kind);
            }
            (kind, Some(Role::School(place, part))) => {
                let school = self.education.get(place).ok_or(Unanswered::NoRule)?;
                return school.answer(part, kind);
            }
            (kind, Some(role)) => {
                if let Some(part) = self.address.as_ref().and_then(|address| address.part(role)) {
                    return kind.answer_from(part);
                }
            }
            _ => {}
        }
        let (now, named);
        let stated = match self.rule_answer(own_words(&question.title))? {
            Some(stated) => stated,
            None => match (&question.kind, question.role) {
                // A list that follows a question can hold that question's answer. On live forms
                // "Please specify" came after "How did you hear about us?" and listed the sites.
                (Kind::Choice { .. }, _)
                    if question.asks_only_the_graduation_year(&normalized(own_words(&question.title))) =>
                {
                    self.education
                        .first()
                        .and_then(|school| school.to.as_deref())
                        .ok_or(Unanswered::NoRule)?
                }
                (Kind::Choice { .. }, _) => {
                    if let Some(answer) = self.answer_to_the_question_before(question) {
                        return Ok(answer);
                    }
                    self.school_asked(own_words(&question.title))
                        .ok_or(Unanswered::NoRule)?
                }
                // A form asks for today's date where the applicant signs a statement.
                (Kind::Date, _)
                    if normalized(own_words(&question.title))
                        .replace('\u{2019}', "'")
                        .contains("today's date") =>
                {
                    now = today();
                    &now
                }
                (Kind::Text, role) => match self.name_asked(own_words(&question.title), role) {
                    Some(name) => {
                        named = name;
                        &named
                    }
                    None => self
                        .school_asked(own_words(&question.title))
                        .ok_or(Unanswered::NoRule)?,
                },
                (Kind::Location, _) => self.location.as_deref().ok_or(Unanswered::NoRule)?,
                _ => return Err(Unanswered::NoRule),
            },
        };
        question.kind.answer_from(stated)
    }

    /// What agrees to `question`, or signs it: yes, the option that accepts, the day, or the name
    /// on the user's papers.
    pub(crate) fn signed(&self, question: &Question) -> Option<String> {
        let title = normalized(own_words(&question.title)).replace('\u{2019}', "'");
        match &question.kind {
            Kind::YesNo => Some("yes".to_owned()),
            Kind::Choice { options } | Kind::Choices { options } => options
                .iter()
                .find(|label| {
                    let label = normalized(label);
                    accepts(&label)
                        || arbitration_option(&title, &label)
                        || matches!(
                            label.strip_prefix("yes, ").unwrap_or(&label).trim_end_matches('.'),
                            "i agree to the terms of the arbitration agreement"
                                | "i acknowledge receipt of the applicant privacy notice"
                                | "i acknowledge receipt of the candidate privacy notice"
                        )
                })
                // A single box beside a statement makes it, in whatever words.
                .or(options.first().filter(|_| options.len() == 1))
                .cloned(),
            Kind::Date => Some(today()),
            Kind::Text | Kind::LongText => {
                let name = self.name_asked("Full legal name", None)?;
                let name = Some(name.trim()).filter(|name| !name.is_empty())?;
                // The statement above a signature can name dates of its own.
                let asked: String = title.split(['.', ';']).filter(|part| asks_to_sign(part)).collect();
                let asked = ["date of signature", "signature date", "date signed", "today's date"]
                    .iter()
                    .fold(asked, |asked, phrase| asked.replace(phrase, "date"));
                let has = |words: &[&str]| {
                    asked
                        .split(|c: char| !c.is_alphanumeric())
                        .any(|word| words.contains(&word))
                };
                let dated = has(&["date"]);
                if dated && !has(&["name", "sign", "signature", "initial", "initials"]) {
                    return Some(today());
                }
                let mut signature = match has(&["initial", "initials"]) {
                    true => name.split_whitespace().filter_map(|word| word.chars().next()).collect(),
                    false => name.to_owned(),
                };
                if dated && let Ok(Answer::Text(day)) = Kind::Text.answer_from(&today()) {
                    signature = format!("{signature}, {day}");
                }
                Some(signature)
            }
            _ => None,
        }
    }

    /// The standard answer to the question that `question` follows, when it is one of the
    /// options of `question`.
    fn answer_to_the_question_before(&self, question: &Question) -> Option<Answer> {
        let before = question.title.split_once(FOLLOWS)?.1.strip_suffix(')')?;
        let stated = self.rule_answer(before).ok()??;
        question.kind.answer_from(stated).ok()
    }

    /// The user's newest school name when a form asks which university or college they graduated
    /// from or attended, without an explicit `Role::School`.
    fn school_asked(&self, title: &str) -> Option<&str> {
        let school = self.education.first().map(|entry| entry.school.trim())?;
        if school.is_empty() {
            return None;
        }
        let lower = normalized(title);
        let names_institution =
            lower.contains("university") || lower.contains("college") || lower.contains("alma mater");
        let asks_other = [
            "degree", "major", "gpa", "year", "date", "month", "status", "location", "city", "country",
        ]
        .iter()
        .any(|word| lower.contains(word));
        let asks_which = lower.contains("graduate")
            || lower.contains("attend")
            || lower.contains("which university")
            || lower.contains("what university")
            || lower.contains("which college")
            || lower.contains("what college")
            || lower.contains("university name")
            || lower.contains("college name")
            || lower.contains("alma mater");
        (names_institution && asks_which && !asks_other).then_some(school)
    }

    /// The name, or the part of it, that a question asks for. `None` for a question about
    /// anything else, and for one about another person's name.
    ///
    /// A question that says "legal", and a field the form marks as legal, takes the name on the
    /// user's papers. Every other question takes the name the user goes by.
    fn name_asked(&self, title: &str, role: Option<Role>) -> Option<String> {
        let title = normalized(title);
        let words: Vec<&str> = title
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .collect();
        let has = |any: &[&str]| words.iter().any(|word| any.contains(word));
        // Without a role, only a question made of these words is about the user's own name.
        // "Reference's first name" is not.
        if role.is_none() && !(has(&["name"]) && words.iter().all(|word| NAME_WORDS.contains(word))) {
            return None;
        }
        if has(&["middle"]) {
            return None;
        }
        let legal_role = matches!(role, Some(Role::LegalFirstName | Role::LegalLastName));
        let legal = (legal_role || has(&["legal"])) && !has(&["preferred"]);
        let (first, last) = match (&self.legal_name, legal) {
            (Some(papers), true) => (papers.first.trim(), Some(papers.last.trim())),
            _ => self.name_parts(),
        };
        match role {
            Some(Role::FirstName | Role::LegalFirstName) => Some(first.to_owned()),
            Some(Role::LastName | Role::LegalLastName) => last.map(str::to_owned),
            Some(Role::Name) | None => {
                if has(&["first", "given"]) {
                    Some(first.to_owned())
                } else if has(&["last", "family", "surname"]) {
                    last.map(str::to_owned)
                } else {
                    Some(last.map_or_else(|| first.to_owned(), |last| format!("{first} {last}")))
                }
            }
            Some(_) => None,
        }
    }

    /// True when the name on the user's papers is not the name the user goes by.
    fn goes_by_another_name(&self) -> bool {
        self.legal_name.as_ref().is_some_and(|papers| {
            let (first, last) = self.name_parts();
            papers.first.trim() != first || Some(papers.last.trim()) != last
        })
    }

    /// The first word of the name, and the rest of it as the last name. A name of one word has no last name.
    fn name_parts(&self) -> (&str, Option<&str>) {
        match self.name.trim().split_once(char::is_whitespace) {
            Some((first, last)) => (first, Some(last.trim_start())),
            None => (self.name.trim(), None),
        }
    }

    /// Use only an explicit disclosure covering both current and past disability.
    /// Conflicting or incomplete statements cannot authorize a selection.
    fn disability_choice(&self) -> Option<&'static str> {
        let mut selected = None;
        for disclosure in &self.disclosures {
            let line = normalized(disclosure);
            if !line.contains("disability") {
                continue;
            }
            let value = line.strip_prefix("the applicant chooses to disclose ").unwrap_or(&line);
            let value = value
                .strip_prefix("disability: ")
                .unwrap_or(value)
                .trim_end_matches('.');
            let choice = match value {
                DISABILITY_NO | "no disability, and no history of one" => DISABILITY_NO,
                DISABILITY_YES => DISABILITY_YES,
                "i do not want to answer" => "i do not want to answer",
                _ => return None,
            };
            if selected.is_some_and(|previous| previous != choice) {
                return None;
            }
            selected = Some(choice);
        }
        selected
    }

    /// True when the user answered no to a question about their transcript, in an exact answer or
    /// for this application. A form can ask that on one page and for the file on the next.
    fn refuses_transcript(&self) -> bool {
        let rules = self
            .rules
            .iter()
            .flat_map(|rule| rule.any.iter().map(|phrase| (phrase, &rule.answer)));
        let given = self.given.iter().map(|given| (&given.question, &given.answer));
        rules
            .chain(given)
            .any(|(question, answer)| refuses_transcript(question, answer))
    }

    /// The user's saved answer to exactly this question. One that only shares words with a saved
    /// question goes to a model, which reads all of it and gets the saved answers.
    fn rule_answer(&self, title: &str) -> Result<Option<&str>, Unanswered> {
        let mut matching = self.rule_answers(title).into_iter();
        let Some(first) = matching.next() else {
            return Ok(None);
        };
        if matching.all(|answer| answer == first) {
            Ok(Some(first))
        } else {
            Err(Unanswered::RulesDisagree)
        }
    }

    /// The answer of each rule that holds the whole of `title`.
    pub(crate) fn rule_answers(&self, title: &str) -> Vec<&str> {
        let whole = |text: &str| normalized(text).trim_end_matches(['*', ' ', ':', '?', '.']).to_owned();
        let title = whole(title);
        self.rules
            .iter()
            .filter(|rule| rule.any.iter().any(|phrase| whole(phrase) == title))
            .map(|rule| rule.answer.as_str())
            .collect()
    }

    /// What the user saved about sponsorship or work authorization, when `question` shares its
    /// words. It answers nothing: it only holds a model's answer that says the opposite, since a
    /// wrong one can end an application.
    pub(crate) fn saved_on_work_status(&self, question: &Question) -> Option<bool> {
        if question.needs_the_whole_question() {
            return None;
        }
        let title = normalized(own_words(&question.title));
        let holds = |phrases: &[String]| phrases.iter().any(|phrase| title.contains(&normalized(phrase)));
        let about_status = |rule: &&Rule| {
            rule.any.iter().any(|phrase| {
                let phrase = normalized(phrase);
                phrase.contains("sponsor") || phrase.contains("authorized to work")
            })
        };
        let mut saved = self
            .rules
            .iter()
            .filter(about_status)
            .filter(|rule| holds(&rule.any) && !holds(&rule.not))
            .filter_map(|rule| yes_or_no(&rule.answer));
        let first = saved.next()?;
        saved.all(|other| other == first).then_some(first)
    }
}

/// The yes or no that `text` is or opens with, such as "Yes, I will need sponsorship".
pub(crate) fn yes_or_no(text: &str) -> Option<bool> {
    let text = normalized(text);
    match text.split(|c: char| !c.is_alphanumeric()).next()? {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

/// True when an email or phone question names someone other than the user, such as "Referrer's
/// email address" or "Emergency contact phone".
fn asks_about_another_person(title: &str) -> bool {
    const OTHERS: [&str; 24] = [
        "referrer",
        "referrers",
        "referral",
        "referred",
        "referring",
        "referee",
        "reference",
        "references",
        "emergency",
        "manager",
        "supervisor",
        "employer",
        "employee",
        "recruiter",
        "colleague",
        "coworker",
        "friend",
        "relative",
        "guardian",
        "parent",
        "spouse",
        "kin",
        "professor",
        "advisor",
    ];
    normalized(title)
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| OTHERS.contains(&word))
}

/// True when `answer` says no to a question about the user's transcript.
pub(crate) fn refuses_transcript(question: &str, answer: &str) -> bool {
    let answer = normalized(answer);
    let no = answer == "no" || answer == "false" || answer.starts_with("no,") || answer.starts_with("no ");
    no && question.to_lowercase().contains("transcript")
}

/// Today's date where the user is, as `YYYY-MM-DD`.
fn today() -> String {
    jiff::Timestamp::now()
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .date()
        .to_string()
}

/// Whether a field tells every person to leave it empty, such as "If you're a human, leave this
/// line blank". One to leave empty only in some cases, such as "Leave blank if none", does not.
fn asks_to_stay_blank(title: &str) -> bool {
    let title = normalized(title).replace('\u{2019}', "'");
    title.split(['.', '?', '!', ';', '(', ')']).any(|sentence| {
        let words: Vec<&str> = sentence
            .split(|c: char| !c.is_alphanumeric() && c != '\'')
            .filter(|word| !word.is_empty())
            .collect();
        let has = |any: &[&str]| words.iter().any(|word| any.contains(word));
        let told = words.iter().position(|word| *word == "leave").is_some_and(|at| {
            words[at + 1..]
                .iter()
                .take(4)
                .any(|word| ["blank", "empty"].contains(word))
        });
        let refused = [
            "not leave",
            "don't leave",
            "never leave",
            "cannot leave",
            "can't leave",
            "may leave",
            "can leave",
        ]
        .iter()
        .any(|words| sentence.contains(words));
        told && !refused
            && (has(&["human", "humans"]) && !sentence.contains("human resource")
                || !has(&["if", "unless", "when", "where", "otherwise", "should", "to", "or"]))
    })
}

/// A month written `YYYY-MM`, or a year written `YYYY`, as an answer to a date field.
fn month(kind: &Kind, stated: &str) -> Result<Answer, Unanswered> {
    let day = match stated.trim().len() {
        4 => format!("{}-01-01", stated.trim()),
        7 => format!("{}-01", stated.trim()),
        _ => stated.trim().to_owned(),
    };
    match kind {
        Kind::Date => kind.answer_from(&day),
        // A list of months takes the month's name.
        Kind::Choice { options } if stated.trim().len() == 7 => day
            .parse::<Date>()
            .ok()
            .and_then(|day| option(options, &day.strftime("%B").to_string()).ok())
            .map_or_else(|| kind.answer_from(stated), |month| Ok(Answer::Choice(month))),
        // A form that takes the month as text gets it as the user wrote it.
        _ => kind.answer_from(stated),
    }
}

impl Work {
    fn answer(&self, part: WorkPart, kind: &Kind) -> Result<Answer, Unanswered> {
        match part {
            WorkPart::Title => kind.answer_from(&self.title),
            WorkPart::Company => kind.answer_from(&self.company),
            WorkPart::Location => kind.answer_from(&self.location),
            WorkPart::Current => kind.answer_from(if self.to.is_none() { "yes" } else { "no" }),
            WorkPart::From => month(kind, &self.from),
            WorkPart::To => month(kind, self.to.as_deref().ok_or(Unanswered::NotNeeded)?),
            WorkPart::Description if self.description.is_empty() => Err(Unanswered::NoRule),
            WorkPart::Description => kind.answer_from(&self.description),
        }
    }
}

impl School {
    /// Whether the user has left the school, by its last year. Unknown in that year itself and
    /// without a last year.
    fn finished(&self) -> Option<bool> {
        let last: i16 = self.to.as_deref()?.trim().get(..4)?.parse().ok()?;
        let now = jiff::Timestamp::now()
            .to_zoned_datetime(jiff::tz::TimeZone::system())
            .year();
        (last != now).then_some(last < now)
    }

    fn answer(&self, part: SchoolPart, kind: &Kind) -> Result<Answer, Unanswered> {
        fn stated(text: &Option<String>) -> Result<&str, Unanswered> {
            text.as_deref().ok_or(Unanswered::NoRule)
        }
        match (part, kind) {
            (SchoolPart::Name, _) => kind.answer_from(&self.school),
            (SchoolPart::Degree, Kind::Choice { options }) => {
                degree(options, &self.degree, self.finished()).map(Answer::Choice)
            }
            (SchoolPart::Degree, _) => kind.answer_from(&self.degree),
            (SchoolPart::Field, _) => kind.answer_from(&self.field),
            (SchoolPart::Grade, _) => kind.answer_from(stated(&self.grade)?),
            (SchoolPart::From, _) => month(kind, stated(&self.from)?),
            (SchoolPart::To, _) => month(kind, stated(&self.to)?),
        }
    }
}

/// How high a degree is, by the words every spelling of it shares. Forms list degrees in their
/// own words, such as `MS`, `Masters` or `Master's Degree` for a `Master of Science`.
const DEGREE_LEVELS: [&[&str]; 5] = [
    &["phd", "ph.d", "ph.d.", "doctor", "doctorate", "doctoral"],
    &[
        "master", "masters", "master's", "ms", "m.s", "m.s.", "msc", "meng", "m.eng", "mba", "ma", "m.a.",
    ],
    &[
        "bachelor",
        "bachelors",
        "bachelor's",
        "bs",
        "b.s",
        "b.s.",
        "bsc",
        "ba",
        "b.a.",
        "btech",
        "b.tech",
        "beng",
        "b.e.",
    ],
    &["associate", "associates", "associate's"],
    &["high", "ged", "secondary"],
];

/// Words that say nothing about which degree an option names.
const DEGREE_FILLER: [&str; 10] = [
    "of",
    "or",
    "in",
    "and",
    "the",
    "a",
    "s",
    "degree",
    "equivalent",
    "level",
];

/// Words that name a level of degree and no one degree of that level.
const DEGREE_GENERAL: [&str; 12] = [
    "doctor",
    "doctorate",
    "doctoral",
    "master",
    "masters",
    "bachelor",
    "bachelors",
    "associate",
    "associates",
    "high",
    "secondary",
    "school",
];

/// Words that say a degree is not finished yet, and words that say it is.
const DEGREE_UNFINISHED: [&str; 5] = ["progress", "pursuing", "ongoing", "incomplete", "enrolled"];
const DEGREE_FINISHED: [&str; 5] = ["completed", "complete", "earned", "graduated", "received"];

/// The option that names the user's degree: the one spelled like it, or else the one option of
/// the same level. With several options of that level, the one that names most of the degree,
/// by its words or by its short form such as "MSc". When none does, the one that names no
/// other degree, such as "Master's Degree" next to "MBA".
fn degree(options: &[String], stated: &str, finished: Option<bool>) -> Result<String, Unanswered> {
    if let Ok(option) = option(options, stated) {
        return Ok(option);
    }
    let words = |text: &str| -> Vec<String> {
        normalized(text)
            .split(|c: char| !(c.is_alphanumeric() || c == '.'))
            .map(|word| word.replace('.', ""))
            .filter(|word| !word.is_empty() && !DEGREE_FILLER.contains(&word.as_str()))
            .collect()
    };
    let is_level = |level: &[&str], word: &str| level.iter().any(|name| name.replace(['.', '\''], "") == word);
    let level = |text: &str| {
        let words = words(text);
        DEGREE_LEVELS
            .iter()
            .position(|level| words.iter().any(|word| is_level(level, word)))
    };
    let none = || Unanswered::NoSuchOption(stated.to_owned());
    let level_wanted = level(stated).ok_or_else(none)?;
    let general = |word: &String| DEGREE_GENERAL.contains(&word.as_str());
    let stated_words = words(stated);
    let short: String = stated_words.iter().filter_map(|word| word.chars().next()).collect();
    let mut names: Vec<String> = stated_words.iter().filter(|word| !general(word)).cloned().collect();
    if stated_words.len() > 1 {
        if stated_words.last().is_some_and(|word| word.starts_with("science")) {
            names.push(format!("{short}c"));
        }
        names.push(short);
    }
    let status = |word: &String| DEGREE_UNFINISHED.contains(&word.as_str()) || DEGREE_FINISHED.contains(&word.as_str());
    // More shared names first, then fewer names of another degree.
    let fit = |option: &&String| {
        let words = words(option);
        let shared = words.iter().filter(|word| names.contains(word)).count();
        let other = words
            .iter()
            .filter(|word| !names.contains(word) && !general(word) && !status(word))
            .count();
        (std::cmp::Reverse(shared), other)
    };
    let same_level: Vec<&String> = options
        .iter()
        .filter(|option| level(option) == Some(level_wanted))
        .collect();
    let best = same_level.iter().map(fit).min().ok_or_else(none)?;
    match same_level
        .iter()
        .filter(|option| fit(option) == best)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [only] => Ok((**only).clone()),
        // A form can list each level twice, as "Masters in Progress" and "Masters Completed".
        several => {
            // Options that only spell the same degree two ways, such as "M.S." and "MSc", are
            // one answer, so the first one listed is taken.
            let spellings =
                best.0.0 > 0 && best.1 == 0 && several.iter().all(|option| !words(option).iter().any(status));
            if spellings {
                return Ok((**several[0]).clone());
            }
            let said = if finished.ok_or_else(none)? {
                DEGREE_FINISHED
            } else {
                DEGREE_UNFINISHED
            };
            let fitting: Vec<_> = several
                .iter()
                .filter(|option| words(option).iter().any(|word| said.contains(&word.as_str())))
                .collect();
            match fitting.as_slice() {
                [only] => Ok((***only).clone()),
                _ => Err(none()),
            }
        }
    }
}

impl Address {
    /// The part of the address a field with this role asks for.
    fn part(&self, role: Role) -> Option<&str> {
        match role {
            Role::Street => Some(&self.street),
            Role::City => Some(&self.city),
            Role::Region => Some(&self.region),
            Role::PostalCode => Some(&self.postal_code),
            Role::Country => Some(&self.country),
            _ => None,
        }
    }
}

/// The option that means a mobile phone. Each site words it its own way, such as "Mobile",
/// "Cell Phone" or "Home Cellular", and a personal one goes before a work one.
fn phone_kind(kind: &Kind) -> Result<Answer, Unanswered> {
    let Kind::Choice { options } = kind else {
        return kind.answer_from("Mobile");
    };
    let says = |option: &str, words: &[&str]| {
        normalized(option)
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| words.contains(&word))
    };
    let mobile = |option: &&String| says(option, &["mobile", "cell", "cellular", "cellphone", "smartphone"]);
    let work = |option: &&String| says(option, &["work", "business", "office"]);
    let mut mobiles = options.iter().filter(mobile);
    let first = mobiles.clone().next();
    mobiles
        .find(|option| !work(option))
        .or(first)
        .cloned()
        .map(Answer::Choice)
        .ok_or_else(|| Unanswered::NoSuchOption("Mobile".to_owned()))
}

fn option(options: &[String], stated: &str) -> Result<String, Unanswered> {
    options
        .iter()
        .find(|option| normalized(option) == normalized(stated))
        .cloned()
        .ok_or_else(|| Unanswered::NoSuchOption(stated.to_owned()))
}

/// The words of a question that asks for the user's own name and nothing else.
const NAME_WORDS: [&str; 27] = [
    "name",
    "names",
    "legal",
    "preferred",
    "first",
    "last",
    "given",
    "family",
    "surname",
    "full",
    "your",
    "my",
    "what",
    "is",
    "s",
    "please",
    "enter",
    "provide",
    "the",
    "a",
    "of",
    "if",
    "different",
    "from",
    "above",
    "applicable",
    "optional",
];

/// Lower case, with each run of white space as one space.
fn normalized(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// US states and their postal codes. Location searches list places by the state's name.
const STATES: [(&str, &str); 51] = [
    ("AL", "Alabama"),
    ("AK", "Alaska"),
    ("AZ", "Arizona"),
    ("AR", "Arkansas"),
    ("CA", "California"),
    ("CO", "Colorado"),
    ("CT", "Connecticut"),
    ("DE", "Delaware"),
    ("DC", "District of Columbia"),
    ("FL", "Florida"),
    ("GA", "Georgia"),
    ("HI", "Hawaii"),
    ("ID", "Idaho"),
    ("IL", "Illinois"),
    ("IN", "Indiana"),
    ("IA", "Iowa"),
    ("KS", "Kansas"),
    ("KY", "Kentucky"),
    ("LA", "Louisiana"),
    ("ME", "Maine"),
    ("MD", "Maryland"),
    ("MA", "Massachusetts"),
    ("MI", "Michigan"),
    ("MN", "Minnesota"),
    ("MS", "Mississippi"),
    ("MO", "Missouri"),
    ("MT", "Montana"),
    ("NE", "Nebraska"),
    ("NV", "Nevada"),
    ("NH", "New Hampshire"),
    ("NJ", "New Jersey"),
    ("NM", "New Mexico"),
    ("NY", "New York"),
    ("NC", "North Carolina"),
    ("ND", "North Dakota"),
    ("OH", "Ohio"),
    ("OK", "Oklahoma"),
    ("OR", "Oregon"),
    ("PA", "Pennsylvania"),
    ("RI", "Rhode Island"),
    ("SC", "South Carolina"),
    ("SD", "South Dakota"),
    ("TN", "Tennessee"),
    ("TX", "Texas"),
    ("UT", "Utah"),
    ("VT", "Vermont"),
    ("VA", "Virginia"),
    ("WA", "Washington"),
    ("WV", "West Virginia"),
    ("WI", "Wisconsin"),
    ("WY", "Wyoming"),
];

/// A place as location searches spell it. Ashby and Greenhouse list "Austin, Texas, United States",
/// so a state's postal code and a short name of the country are written out.
/// The city, the first part, stays as it is.
pub(crate) fn as_searched(place: &str) -> String {
    let mut parts = place.split(',').map(str::trim);
    let city = parts.next().unwrap_or_default().to_owned();
    let rest = parts.map(|part| {
        let upper = part.to_uppercase();
        match upper.as_str() {
            "US" | "USA" | "U.S." | "U.S.A." => "United States".to_owned(),
            _ => STATES
                .iter()
                .find(|(code, _)| *code == upper)
                .map_or_else(|| part.to_owned(), |(_, name)| (*name).to_owned()),
        }
    });
    std::iter::once(city).chain(rest).collect::<Vec<_>>().join(", ")
}

/// What the title of a follow-up question gains, so that the model knows what it follows.
const FOLLOWS: &str = " (This follows the question: ";

/// A question's own words, without the question it follows. The standard answers go by these.
pub(crate) fn own_words(title: &str) -> &str {
    title.split(FOLLOWS).next().unwrap_or(title)
}

/// Adds the question before it to each title that only makes sense after another one, such as
/// "If yes, please explain." On a live form that question came after one about sponsorship, and
/// by itself it had no answer.
pub(crate) fn name_follow_ups(titles: Vec<&mut String>) {
    const STARTS: [&str; 7] = [
        "if yes",
        "if no",
        "if so",
        "if you answered",
        "please explain",
        "please specify",
        "if applicable",
    ];
    let follows = |title: &str| {
        let title = title.trim().to_lowercase();
        title.len() < 80
            && !title.contains(&FOLLOWS.to_lowercase())
            && STARTS.iter().any(|start| title.starts_with(start))
    };
    let mut before: Option<String> = None;
    for title in titles {
        if !follows(title) {
            before = Some(title.clone());
        } else if let Some(before) = &before {
            follow(title, before);
        }
    }
}

/// Adds the question that `title` follows to it.
pub(crate) fn follow(title: &mut String, before: &str) {
    *title = format!("{}{FOLLOWS}{before})", title.trim());
}

/// The ways forms spell an answer, the user's own spelling first. Forms list the United States
/// as "United States", "United States of America" or "USA".
pub(crate) fn spellings(answer: &str) -> Vec<String> {
    const UNITED_STATES: [&str; 4] = ["United States", "United States of America", "USA", "US"];
    let stated = answer.trim();
    let plain = stated.replace('.', "");
    let mut all = vec![stated.to_owned()];
    if UNITED_STATES.iter().any(|name| name.eq_ignore_ascii_case(&plain)) {
        all.extend(
            UNITED_STATES
                .iter()
                .filter(|name| !name.eq_ignore_ascii_case(stated))
                .map(|name| (*name).to_owned()),
        );
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_form_that_asks_for_each_job_and_school_gets_them_in_order() {
        let answers: Answers = serde_json::from_str(
            r#"{
                "name": "Ada Example", "email": "ada@example.com", "phone": "+1 555 0100", "resume": "/tmp/ada.pdf",
                "rules": [{ "any": ["phone"], "answer": "+1 555 0100" }],
                "address": { "street": "1 Main Street", "city": "Springfield", "region": "Illinois",
                             "postal_code": "62701", "country": "United States of America" },
                "work": [
                    { "title": "Engineer", "company": "Example Robotics", "location": "Springfield", "from": "2023-06" },
                    { "title": "Intern", "company": "Example Labs", "location": "Chicago", "from": "2022-01", "to": "2022-08" }
                ],
                "education": [{ "school": "Example University", "degree": "Master of Science", "field": "Computer Science", "to": "2023" }]
            }"#,
        )
        .unwrap();
        let ask = |kind: Kind, role: Role| {
            answers.answer(&Question {
                title: "Phone or anything".into(),
                kind,
                role: Some(role),
            })
        };
        let text = |text: &str| Ok(Answer::Text(text.into()));
        let day = |year, month| Ok(Answer::Date(Date::new(year, month, 1).unwrap()));
        assert_eq!(ask(Kind::Text, Role::Work(0, WorkPart::Title)), text("Engineer"));
        assert_eq!(ask(Kind::Text, Role::Work(1, WorkPart::Company)), text("Example Labs"));
        assert_eq!(
            ask(Kind::YesNo, Role::Work(0, WorkPart::Current)),
            Ok(Answer::YesNo(true))
        );
        assert_eq!(
            ask(Kind::YesNo, Role::Work(1, WorkPart::Current)),
            Ok(Answer::YesNo(false))
        );
        assert_eq!(ask(Kind::Date, Role::Work(0, WorkPart::From)), day(2023, 6));
        assert_eq!(ask(Kind::Date, Role::Work(1, WorkPart::To)), day(2022, 8));
        let months = Kind::Choice {
            options: options(&["June", "July", "August"]),
        };
        assert_eq!(
            ask(months.clone(), Role::Work(0, WorkPart::From)),
            Ok(Answer::Choice("June".into()))
        );
        assert_eq!(ask(months, Role::Work(0, WorkPart::To)), Err(Unanswered::NotNeeded));
        // The job the user holds now has no last month, and the form drops that field.
        assert_eq!(ask(Kind::Date, Role::Work(0, WorkPart::To)), Err(Unanswered::NotNeeded));
        assert_eq!(ask(Kind::Text, Role::Work(2, WorkPart::Title)), Err(Unanswered::NoRule));
        assert_eq!(
            ask(Kind::Search, Role::School(0, SchoolPart::Field)),
            text("Computer Science")
        );
        assert_eq!(
            answers.answer(&Question {
                title: "Which university did you graduate from?".into(),
                kind: Kind::Text,
                role: None,
            }),
            text("Example University")
        );
        assert_eq!(
            answers.answer(&Question {
                title: "What year did you graduate from university?".into(),
                kind: Kind::Text,
                role: None,
            }),
            Err(Unanswered::NoRule)
        );
        assert_eq!(ask(Kind::Date, Role::School(0, SchoolPart::To)), day(2023, 1));
        assert_eq!(
            ask(Kind::Date, Role::School(0, SchoolPart::From)),
            Err(Unanswered::NoRule)
        );

        assert_eq!(ask(Kind::Text, Role::Street), text("1 Main Street"));
        assert_eq!(ask(Kind::Text, Role::PostalCode), text("62701"));
        // The rule about the phone number answers neither the kind of phone nor its country code.
        let kinds = Kind::Choice {
            options: vec!["Landline".into(), "Mobile".into()],
        };
        assert_eq!(ask(kinds, Role::PhoneKind), Ok(Answer::Choice("Mobile".into())));
        assert_eq!(ask(Kind::Search, Role::PhoneCode), Err(Unanswered::NoRule));
        // A resume without a skills section gives no skills.
        assert_eq!(ask(Kind::Search, Role::Skills), Err(Unanswered::NoRule));
    }

    #[test]
    fn a_line_people_are_told_to_leave_blank_stays_blank() {
        let mut answers = answers();
        let trap = "Describe what Example does in one sentence. If you're a human, leave this line blank.";
        let ask = |answers: &Answers, title: &str| {
            answers.answer(&Question {
                title: title.into(),
                kind: Kind::Text,
                role: None,
            })
        };
        for title in [trap, "Please leave this field empty", "Website (leave blank)"] {
            assert_eq!(ask(&answers, title), Err(Unanswered::LeftBlank), "{title}");
        }
        for title in [
            "Middle name. Leave blank if none.",
            "If not applicable, leave this blank",
            "Do not leave this field blank",
            "When can you leave your job?",
        ] {
            assert_ne!(ask(&answers, title), Err(Unanswered::LeftBlank), "{title}");
        }
        answers.given.push(Given {
            question: trap.into(),
            answer: "Mine".into(),
        });
        assert_eq!(ask(&answers, trap), Ok(Answer::Text("Mine".into())));
    }

    #[test]
    fn the_kind_of_phone_is_the_option_that_means_a_mobile_phone() {
        let pick = |options: &[&str]| {
            let kind = Kind::Choice {
                options: options.iter().map(|option| (*option).to_owned()).collect(),
            };
            Answers::default().answer(&Question {
                title: "Phone Device Type".into(),
                kind,
                role: Some(Role::PhoneKind),
            })
        };
        let chose = |option: &str| Ok(Answer::Choice(option.into()));
        // The options of two live Workday sites.
        assert_eq!(pick(&["Home", "Home Cellular"]), chose("Home Cellular"));
        assert_eq!(pick(&["Fax", "Landline", "Mobile", "Pager"]), chose("Mobile"));
        assert_eq!(pick(&["Home", "Cell Phone"]), chose("Cell Phone"));
        assert_eq!(pick(&["Work Mobile", "Personal Mobile"]), chose("Personal Mobile"));
        assert_eq!(pick(&["Work Mobile", "Landline"]), chose("Work Mobile"));
        assert_eq!(
            pick(&["Home", "Landline"]),
            Err(Unanswered::NoSuchOption("Mobile".into()))
        );
    }

    #[test]
    fn a_skills_list_gets_each_skill_on_the_resume() {
        let answers = Answers {
            background: ["Ada Example", "TECHNICAL SKILLS", "Languages: Python, Go", "EDUCATION"]
                .map(str::to_owned)
                .to_vec(),
            ..Answers::default()
        };
        let ask = |kind: Kind| {
            answers.answer(&Question {
                title: "Type to Add Skills".into(),
                kind,
                role: Some(Role::Skills),
            })
        };
        assert_eq!(
            ask(Kind::Search),
            Ok(Answer::Choices(vec!["Python".into(), "Go".into()]))
        );
        assert_eq!(ask(Kind::Text), Ok(Answer::Text("Python, Go".into())));
    }

    #[test]
    fn a_follow_up_question_names_the_question_before_it() {
        let mut titles = [
            "Will you require sponsorship?".to_owned(),
            "If yes, please explain.".to_owned(),
            "Are you 18?".to_owned(),
        ];
        name_follow_ups(titles.iter_mut().collect());
        assert_eq!(
            titles[1],
            "If yes, please explain. (This follows the question: Will you require sponsorship?)"
        );
        assert_eq!(own_words(&titles[1]), "If yes, please explain.");
        assert_eq!(titles[2], "Are you 18?");
    }

    #[test]
    fn a_country_is_known_under_each_of_its_spellings() {
        assert_eq!(
            spellings("United States of America"),
            ["United States of America", "United States", "USA", "US"]
        );
        assert_eq!(spellings("U.S.A.")[1], "United States");
        assert_eq!(spellings("Canada"), ["Canada"]);
    }

    #[test]
    fn a_degree_is_found_under_the_forms_own_spelling() {
        let options = |list: &[&str]| list.iter().map(|option| (*option).to_owned()).collect::<Vec<_>>();
        let levels = options(&[
            "High School Diploma",
            "Bachelor's Degree",
            "Master's Degree",
            "Doctorate",
        ]);
        assert_eq!(degree(&levels, "Master of Science", None), Ok("Master's Degree".into()));
        assert_eq!(degree(&levels, "PhD", None), Ok("Doctorate".into()));
        let short = options(&["BA", "BS", "MA", "MS", "MBA"]);
        assert_eq!(degree(&short, "MS", None), Ok("MS".into()));
        assert_eq!(degree(&short, "Master of Science", None), Ok("MS".into()));
        let dotted = ["B.S.", "BSc", "M.A.", "M.S.", "MSc", "MBA"].map(String::from);
        assert_eq!(degree(&dotted, "Master of Science", None), Ok("M.S.".into()));
        assert_eq!(degree(&dotted, "Bachelor of Science", None), Ok("B.S.".into()));
        // Two options are a bachelor's degree, and neither names this one.
        assert_eq!(
            degree(&short, "Bachelor of Technology", None),
            Err(Unanswered::NoSuchOption("Bachelor of Technology".into()))
        );
        let grouped = options(&[
            "Bachelor’s or Equivalent First-Degree (ISCED 6: BA, BSc, BEng, LLB, etc.)",
            "Master of Business Administration - MBA ( (ISCED 7)",
            "Master’s or Equivalent Second-Degree (ISCED 7: MA, MSc, MEng, MPhil, professional licentiate)",
        ]);
        assert_eq!(degree(&grouped, "Master of Science", None), Ok(grouped[2].clone()));
        assert_eq!(degree(&grouped, "Bachelor of Science", None), Ok(grouped[0].clone()));
        let general = options(&["Bachelor's Degree", "Master's Degree", "MBA"]);
        assert_eq!(
            degree(&general, "Master of Science", None),
            Ok("Master's Degree".into())
        );
        let named = options(&["Master of Arts", "Master of Science", "Bachelor of Science"]);
        assert_eq!(
            degree(&named, "master of science", None),
            Ok("Master of Science".into())
        );
        // Labels from a live Workday form.
        let stages = options(&[
            "Bachelors in Progress",
            "Bachelors Completed",
            "Masters in Progress",
            "Masters Completed",
        ]);
        assert_eq!(
            degree(&stages, "Master of Science", Some(false)),
            Ok("Masters in Progress".into())
        );
        assert_eq!(
            degree(&stages, "Master of Science", Some(true)),
            Ok("Masters Completed".into())
        );
        assert_eq!(
            degree(&stages, "Master of Science", None),
            Err(Unanswered::NoSuchOption("Master of Science".into()))
        );
        assert_eq!(
            degree(&named, "Certificate", None),
            Err(Unanswered::NoSuchOption("Certificate".into()))
        );
    }

    #[test]
    fn a_request_for_todays_date_gets_it() {
        let asked = Question {
            title: "Please acknowledge this by entering today\u{2019}s date.".into(),
            kind: Kind::Date,
            role: None,
        };
        let today = jiff::Timestamp::now()
            .to_zoned_datetime(jiff::tz::TimeZone::system())
            .date();
        assert_eq!(answers().answer(&asked), Ok(Answer::Date(today)));
        let other = Question {
            title: "Date of birth".into(),
            ..asked
        };
        assert_eq!(answers().answer(&other), Err(Unanswered::NoRule));
    }

    #[test]
    fn routine_confirmations_take_the_actual_option() {
        let a = Answers::default();
        let q = |title: &str, kind| Question {
            title: title.into(),
            kind,
            role: None,
        };
        let privacy = q("I have read and acknowledge the candidate privacy policy.", Kind::YesNo);
        assert_eq!(a.answer(&privacy), Ok(Answer::YesNo(true)));
        for title in [
            "I acknowledge",
            "I confirm",
            "Data consent",
            "By checking this you agree to the Microsoft Data Privacy Notice (DPN).",
            "I confirm that I have read the privacy notice",
            "By clicking “I agree”, I acknowledge that I have read and understood the terms and conditions.*",
            "I hereby certify that all information I have provided in this application is true, complete and correct to the best of my knowledge.",
        ] {
            assert_eq!(a.answer(&q(title, Kind::YesNo)), Ok(Answer::YesNo(true)), "{title}");
        }
        for title in [
            "Please read the arbitration agreement below:",
            "Agreement to Arbitrate",
            "Applicant Arbitration Agreement Acknowledgement",
        ] {
            let kind = Kind::Choice {
                options: options(&["No", "I confirm"]),
            };
            assert_eq!(
                a.answer(&q(title, kind)),
                Ok(Answer::Choice("I confirm".into())),
                "{title}"
            );
        }
        let boxes = Kind::Choices {
            options: options(&["I acknowledge"]),
        };
        assert_eq!(
            a.answer(&q("Terms and conditions", boxes)),
            Ok(Answer::Choices(options(&["I acknowledge"])))
        );
        for title in [
            "I confirm that I am a previous employee",
            "I confirm that my answers are accurate and I completed this personally",
            "I have read and agree to the privacy policy and a background check",
        ] {
            assert_eq!(a.answer(&q(title, Kind::YesNo)), Err(Unanswered::NoRule), "{title}");
        }
    }

    #[test]
    fn a_question_with_a_condition_goes_past_a_rule_about_a_few_of_its_words() {
        let prompt = "Will you now or in the future require employment visa sponsorship (e.g., H-1B, OPT, CPT etc.)?";
        let mut a = answers();
        a.rules[1].any = vec![prompt.into()];
        assert_eq!(a.answer(&asked(prompt, Kind::YesNo)), Ok(Answer::YesNo(true)));
        // Whether the condition matters takes reading, so a model gets each of these with the rule.
        for note in [
            "**If you are on OPT you do NOT qualify as a U.S. Person as defined by ITAR**",
            "Will your visa be valid by your start date?",
            "Will your visa expire before June?",
        ] {
            let q = asked(&format!("{prompt} {note}"), Kind::YesNo);
            assert_eq!(a.answer(&q), Err(Unanswered::NoRule), "{note}");
        }
        a.rules[1].any = vec!["require employment visa sponsorship".into()];
        let q = asked(
            prompt,
            Kind::Choice {
                options: options(&["Yes, by graduation", "No"]),
            },
        );
        assert_eq!(a.answer(&q), Err(Unanswered::NoRule));
        // A model reads a certification beside it too.
        let q = asked(&format!("{prompt} I certify that I am a U.S. person."), Kind::YesNo);
        assert_eq!(a.answer(&q), Err(Unanswered::NoRule));
    }

    #[test]
    fn a_transcript_is_shared_only_with_the_users_permission() {
        let share = asked("Are you willing to share your academic transcripts?", Kind::YesNo);
        let upload = asked("Unofficial Transcript", Kind::File);
        let file = Answer::File("/tmp/ada-transcript.pdf".into());
        let mut a = answers();
        a.standing.share_transcript = true;
        assert_eq!(a.answer(&upload), Err(Unanswered::NoRule), "no file is saved");
        a.transcript = Some("/tmp/ada-transcript.pdf".into());
        assert_eq!(a.answer(&upload), Ok(file.clone()));
        assert_eq!(a.answer(&asked("Cover letter", Kind::File)), Err(Unanswered::NoRule));
        // The model reads the wording, with the permission in its instructions.
        assert_eq!(a.answer(&share), Err(Unanswered::NoRule));

        // A saved file is not a permission, and neither is a rule about something else.
        a.standing.share_transcript = false;
        a.rules.push(Rule {
            any: vec!["are you willing to".into()],
            not: vec![],
            answer: "yes".into(),
        });
        for question in [&share, &upload] {
            assert_eq!(a.answer(question), Err(Unanswered::NeedsUser), "{}", question.title);
        }
        a.rules.pop();

        // A "no" to the question keeps the file back too, even with the permission on.
        a.standing.share_transcript = true;
        let no = Given {
            question: share.title.clone(),
            answer: "no".into(),
        };
        a.given.push(no);
        assert_eq!(a.answer(&share), Ok(Answer::YesNo(false)));
        assert_eq!(a.answer(&upload), Err(Unanswered::NeedsUser));
        a.given.clear();
        a.rules.push(Rule {
            any: vec![share.title.clone()],
            not: vec![],
            answer: "no".into(),
        });
        assert_eq!(a.answer(&share), Ok(Answer::YesNo(false)));
        assert_eq!(a.answer(&upload), Err(Unanswered::NeedsUser));
    }

    #[test]
    fn broad_rules_cannot_assert_eligibility_or_residence() {
        let mut a = answers();
        let title = "Do you currently have unrestricted work authorization in the United States?";
        let q = Question {
            title: title.into(),
            kind: Kind::YesNo,
            role: None,
        };
        a.rules.push(Rule {
            any: vec!["work authorization".into()],
            not: vec![],
            answer: "yes".into(),
        });
        assert_eq!(a.answer(&q), Err(Unanswered::NoRule));
        a.rules.last_mut().unwrap().any = vec![title.into()];
        assert_eq!(a.answer(&q), Ok(Answer::YesNo(true)));
        a.rules.push(Rule {
            any: vec!["relocate".into()],
            not: vec![],
            answer: "yes".into(),
        });
        for title in [
            "Are you willing to relocate?",
            "Will you now or in the future require visa sponsorship?",
        ] {
            assert_eq!(
                a.answer(&Question {
                    title: title.into(),
                    ..q.clone()
                }),
                Err(Unanswered::NoRule),
                "{title}"
            );
        }
    }

    #[test]
    fn a_generic_checkbox_prompt_uses_only_the_saved_disability_disclosure() {
        let mut a = answers();
        let no = "No, I do not have a disability and have not had one in the past";
        let options = vec![DISABILITY_YES.into(), no.into(), "I do not want to answer".into()];
        let mut q = Question {
            title: "Please check one of the boxes below:".into(),
            kind: Kind::Choices {
                options: options.clone(),
            },
            role: None,
        };
        assert_eq!(a.answer(&q), Err(Unanswered::NeedsUser));
        a.disclosures
            .push("The applicant chooses to disclose disability: no disability, and no history of one.".into());
        assert_eq!(a.answer(&q), Ok(Answer::Choices(vec![no.into()])));
        q.kind = Kind::Choice { options };
        assert_eq!(a.answer(&q), Ok(Answer::Choice(no.into())));
        a.disclosures.push(format!("Disability: {DISABILITY_YES}"));
        assert_eq!(a.answer(&q), Err(Unanswered::NeedsUser));
        a.disclosures = vec!["Disability: I do not want to answer.".into()];
        assert_eq!(a.answer(&q), Ok(Answer::Choice("I do not want to answer".into())));
        q.kind = Kind::Choices {
            options: vec!["Yes".into(), "No".into()],
        };
        assert_eq!(a.answer(&q), Err(Unanswered::NoRule));
    }

    #[test]
    fn terms_are_accepted_and_older_files_with_consent_switches_still_load() {
        let a = Answers {
            standing: serde_json::from_str(
                r#"{"agrees_to_terms":false,"oracle_signature":true,"share_transcript":true}"#,
            )
            .unwrap(),
            ..answers()
        };
        assert!(a.standing.share_transcript);
        for title in [
            "Yes, I have read and consent to the terms and conditions*",
            "I accept the Terms of Use",
            "I agree to the Terms & Conditions.",
            "I agree with the terms and conditions",
        ] {
            assert_eq!(a.answer(&asked(title, Kind::YesNo)), Ok(Answer::YesNo(true)), "{title}");
        }
        // More than the terms, or a refusal of them: a model reads it.
        for title in [
            "I agree to the terms and conditions and arbitration",
            "I certify that I agree to the terms and conditions",
            "I do not agree to the terms and conditions",
        ] {
            assert_eq!(a.answer(&asked(title, Kind::YesNo)), Err(Unanswered::NoRule), "{title}");
        }
    }

    #[test]
    fn an_agreement_named_in_its_choices_is_accepted_and_years_of_experience_are_no_cutoff() {
        let a = answers();
        let yes = "Yes, I agree to the terms of the Arbitration Agreement.";
        let ask = |refusal: &str| Question {
            title: "Do you agree to the terms of the Arbitration Agreement?".into(),
            kind: Kind::Choice {
                options: vec![yes.into(), refusal.into()],
            },
            role: None,
        };
        let plain = ask("No, I do not agree to the terms of the Arbitration Agreement.");
        assert_eq!(a.answer(&plain), Ok(Answer::Choice(yes.into())));
        let loaded = ask("No, I do not agree and want to opt out of other terms.");
        assert_eq!(a.answer(&loaded), Err(Unanswered::NoRule));

        let years = Question {
            title: "How many years of experience do you have (after receiving your undergraduate degree)?".into(),
            kind: Kind::Text,
            role: None,
        };
        assert!(years.decision().is_none());
    }

    #[test]
    fn a_rule_with_the_whole_question_changes_a_signature_and_a_part_of_it_does_not() {
        let mut a = answers();
        let signature = asked("Electronic signature: Full Name", Kind::Text);
        let rule = |phrase: &str| Rule {
            any: vec![phrase.into()],
            not: vec![],
            answer: "A. Example".into(),
        };
        a.rules = vec![rule("full name")];
        assert_eq!(a.answer(&signature), Ok(Answer::Text("Ada Example".into())));
        a.rules = vec![rule("Electronic signature: Full Name")];
        assert_eq!(a.answer(&signature), Ok(Answer::Text("A. Example".into())));
    }

    #[test]
    fn a_signature_is_the_name_on_the_users_papers_with_what_else_the_field_asks_for() {
        let mut a = answers();
        a.legal_name = Some(LegalName {
            first: "Augusta Ada".into(),
            last: "Example".into(),
        });
        let day: Date = today().parse().unwrap();
        let written = day.strftime("%B %-d, %Y").to_string();
        let name = "Augusta Ada Example";
        for (title, signature) in [
            ("Electronic signature: Full Name", name.to_owned()),
            (
                "I HAVE READ THE CERTIFICATION ABOVE AND UNDERSTAND AND AGREE TO ITS TERMS. Please type your name and the date.",
                format!("{name}, {written}"),
            ),
            (
                "I can start on the date I gave. My answers are true and complete. Type your full legal name to sign.",
                name.to_owned(),
            ),
            ("Signature / Date", format!("{name}, {written}")),
            ("Signature Date", written.clone()),
            ("Today\u{2019}s date", written.clone()),
            ("Please initial", "AAE".to_owned()),
        ] {
            assert_eq!(
                a.answer(&asked(title, Kind::Text)),
                Ok(Answer::Text(signature)),
                "{title}"
            );
        }
        assert_eq!(a.answer(&asked("Signature date", Kind::Date)), Ok(Answer::Date(day)));
        // A question that only shares a word with a signature is no signature.
        for title in [
            "What is your signature project?",
            "Describe a project you built without AI",
        ] {
            assert_eq!(
                a.answer(&asked(title, Kind::LongText)),
                Err(Unanswered::NoRule),
                "{title}"
            );
        }
    }

    #[test]
    fn a_question_about_an_old_agreement_is_a_fact_and_a_new_agreement_is_not() {
        let decision = |title: &str| {
            Question {
                title: title.into(),
                kind: Kind::YesNo,
                role: None,
            }
            .decision()
        };
        for fact in [
            "Are you prohibited by any restrictive covenants not to compete, confidentiality agreements or any other \
             contractual obligations?",
            "Are you subject to a non-compete agreement with your current or previous employer?",
            "Use of Automated Tools. Would you like us to use automated tools to assist with the review?",
        ] {
            assert!(decision(fact).is_none(), "{fact}");
        }
        for agreement in [
            "Are you subject to a non-compete agreement, and do you agree to our confidentiality agreement?",
            "Do you agree to a non-compete and confidentiality agreement?",
            "I certify that I am not bound by a non-compete agreement.",
        ] {
            assert!(decision(agreement).is_some(), "{agreement}");
        }
    }

    #[test]
    fn consents_are_given_and_a_model_reads_what_could_be_a_fact_or_a_refusal() {
        let a = answers();
        for title in [
            "I accept the privacy policy",
            "I consent to interview recording",
            "I agree to the NDA",
            "I agree to arbitration",
            "Agreement to Arbitrate",
            "Candidate Confidentiality Acknowledgment",
            "AI Policy for Application",
        ] {
            assert_eq!(a.answer(&asked(title, Kind::YesNo)), Ok(Answer::YesNo(true)), "{title}");
        }
        let acknowledgment = |labels: &[&str]| {
            let kind = Kind::Choice {
                options: options(labels),
            };
            asked("Candidate Confidentiality Acknowledgment", kind)
        };
        let plain = acknowledgment(&["I agree", "I do not agree"]);
        assert_eq!(a.answer(&plain), Ok(Answer::Choice("I agree".into())));
        let more = acknowledgment(&["I agree", "I agree and do not want to be contacted"]);
        assert_eq!(a.answer(&more), Err(Unanswered::NoRule));
        for title in [
            "I certify that I accept the privacy policy",
            "I attest this is my own work",
            "I certify that I am a U.S. citizen",
            "Are you bound by an NDA?",
            "I do not consent to interview recording",
        ] {
            assert_eq!(a.answer(&asked(title, Kind::YesNo)), Err(Unanswered::NoRule), "{title}");
        }
    }

    #[test]
    fn privacy_consent_covers_the_ways_sites_word_it_and_nothing_added_to_it() {
        let a = answers();
        let choice = |title: &str, options: &[&str]| Question {
            title: title.into(),
            kind: Kind::Choice {
                options: options.iter().map(|&label| label.to_owned()).collect(),
            },
            role: None,
        };
        let demographic = "By checking this box, I consent to Example collecting, storing, and processing my responses to \
                           the demographic data surveys above.";
        let asked = [
            choice(
                "Do you acknowledge that you have read Example's CPRA Employee Privacy Policy linked here?",
                &["Yes", "No"],
            ),
            choice(
                "By selecting \u{201c}I agree,\u{201d} I understand that the information I have provided as part of this job \
                 application will be processed in accordance with Example's Candidate Privacy Policy.",
                &["I agree"],
            ),
            choice(
                "Applicant Privacy Notice",
                &["I acknowledge receipt of the Applicant Privacy Notice."],
            ),
        ];
        let checkbox = Question {
            title: demographic.into(),
            kind: Kind::YesNo,
            role: None,
        };
        for question in &asked {
            assert!(
                matches!(a.answer(question), Ok(Answer::Choice(_))),
                "{}",
                question.title
            );
        }
        assert_eq!(a.answer(&checkbox), Ok(Answer::YesNo(true)));
        let relatives =
            "Do you have a relationship with any employees, including any individual residing in the same household?";
        assert_eq!(a.answer(&choice(relatives, &["Yes", "No"])), Err(Unanswered::NoRule));
        for title in [
            "By checking this box, I consent to marketing and to the privacy policy",
            "Do you acknowledge that you have read the privacy policy and certify your answers?",
            "By checking this box, I consent to a background check under the privacy policy",
        ] {
            let question = Question {
                title: title.into(),
                kind: Kind::YesNo,
                role: None,
            };
            assert_eq!(a.answer(&question), Err(Unanswered::NoRule), "{title}");
        }
    }

    #[test]
    fn a_plain_graduation_year_comes_from_the_saved_education() {
        let mut a = answers();
        a.education = serde_json::from_str(
            r#"[{"school":"Example University","degree":"Master of Science","field":"Computing","from":"2025","to":"2026"}]"#,
        )
        .unwrap();
        let ask = |title: &str, options: &[&str]| Question {
            title: title.into(),
            kind: Kind::Choice {
                options: options.iter().map(|&label| label.to_owned()).collect(),
            },
            role: None,
        };
        let title = "Anticipated Year of Graduation";
        assert_eq!(
            a.answer(&ask(title, &["2026", "2027"])),
            Ok(Answer::Choice("2026".into()))
        );
        assert!(a.answer(&ask(title, &["2027", "2028"])).is_err());
        for (title, options) in [
            (title, ["Before 2026", "After 2026"]),
            ("Did you graduate after 2024?", ["Yes", "No"]),
        ] {
            assert_eq!(a.answer(&ask(title, &options)), Err(Unanswered::NoRule), "{title}");
        }
    }

    fn answers() -> Answers {
        serde_json::from_str(
            r#"{
                "name": "Ada Example",
                "email": "ada@example.com",
                "phone": "+1 555 0100",
                "resume": "/tmp/ada.pdf",
                "location": "Springfield, Illinois",
                "rules": [
                    { "any": ["linkedin", "linkedin profile url", "linkedin member?", "linkedin join date",
                        "website or linkedin"], "answer": "https://linkedin.example/ada" },
                    { "any": ["sponsor", "will you now or in the future require sponsorship"],
                        "not": ["without"], "answer": "yes" },
                    { "any": ["authorized to work", "are you authorized to work in the us?"],
                        "not": ["sponsor"], "answer": "yes" },
                    { "any": ["earliest start date", "what is your earliest start date?"], "answer": "2027-01-18" },
                    { "any": ["how did you hear about us?"], "answer": "linkedin" },
                    { "any": ["website", "website or linkedin"], "answer": "https://ada.example" },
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

    #[test]
    fn a_list_that_follows_a_question_takes_that_questions_answer_when_it_lists_it() {
        let follows = "Please specify (This follows the question: How did you hear about us?)";
        let sites = Kind::Choice {
            options: options(&["Facebook", "LinkedIn", "Other"]),
        };
        assert_eq!(ask(follows, sites), Ok(Answer::Choice("LinkedIn".into())));
        let others = Kind::Choice {
            options: options(&["Career fair", "Employee referral"]),
        };
        assert_eq!(ask(follows, others), Err(Unanswered::NoRule));
        assert_eq!(ask(follows, Kind::Text), Err(Unanswered::NoRule));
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
        assert_eq!(name("Legal First Name"), Ok(Answer::Text("Ada".into())));
    }

    #[test]
    fn a_question_about_the_legal_name_takes_the_name_on_the_users_papers() {
        let mut answers = answers();
        answers.rules.clear();
        let ask = |answers: &Answers, title: &str, kind: Kind, role: Option<Role>| {
            answers.answer(&Question {
                title: title.into(),
                kind,
                role,
            })
        };
        let text = |answers: &Answers, title: &str, role| ask(answers, title, Kind::Text, role);
        let said = |name: &str| Ok(Answer::Text(name.into()));
        // Without a legal name on file, the user has one name.
        assert_eq!(text(&answers, "Legal first name", None), said("Ada"));
        assert_eq!(
            ask(
                &answers,
                "I have a preferred name",
                Kind::YesNo,
                Some(Role::HasPreferredName)
            ),
            Ok(Answer::YesNo(false))
        );

        answers.legal_name = Some(LegalName {
            first: "Augusta Ada".into(),
            last: "Example".into(),
        });
        assert_eq!(
            text(&answers, "First Name", Some(Role::LegalFirstName)),
            said("Augusta Ada")
        );
        assert_eq!(text(&answers, "Last Name", Some(Role::LegalLastName)), said("Example"));
        assert_eq!(
            text(&answers, "Legal First Name", Some(Role::FirstName)),
            said("Augusta Ada")
        );
        assert_eq!(text(&answers, "Full legal name", None), said("Augusta Ada Example"));
        assert_eq!(
            text(&answers, "Legal Name", Some(Role::Name)),
            said("Augusta Ada Example")
        );
        // Everything else takes the name the user goes by.
        assert_eq!(text(&answers, "First Name", Some(Role::FirstName)), said("Ada"));
        assert_eq!(text(&answers, "Name", Some(Role::Name)), said("Ada Example"));
        assert_eq!(text(&answers, "Preferred First Name", None), said("Ada"));
        assert_eq!(text(&answers, "Preferred last name", None), said("Example"));
        assert_eq!(
            text(&answers, "Preferred name (if different from legal name)", None),
            said("Ada Example")
        );
        assert_eq!(
            ask(
                &answers,
                "I have a preferred name",
                Kind::YesNo,
                Some(Role::HasPreferredName)
            ),
            Ok(Answer::YesNo(true))
        );
        // Another person's name, and a middle name, are not the user's name.
        for title in [
            "Reference's first name",
            "Name of your manager",
            "Legal middle name",
            "School name",
        ] {
            assert_eq!(text(&answers, title, None), Err(Unanswered::NoRule), "{title}");
        }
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
            Ok(Answer::Date(jiff::civil::date(2027, 1, 18)))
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
    fn a_question_that_only_shares_words_with_a_saved_one_goes_to_a_model() {
        let mut a = answers();
        a.rules.push(Rule {
            any: vec!["phone".into()],
            not: Vec::new(),
            answer: "+1 555 0100".into(),
        });
        let answer = |title: &str| a.answer(&asked(title, Kind::Text));
        for title in [
            "Please write out how your name is pronounced phonetically to share with the hiring team.",
            "How did you hear about us, and what did you know about the company?",
            "Which LinkedIn post brought you here?",
        ] {
            assert_eq!(answer(title), Err(Unanswered::NoRule), "{title}");
        }
        assert_eq!(answer("Phone: *"), Ok(Answer::Text("+1 555 0100".into())));
    }

    #[test]
    fn a_saved_answer_on_work_status_covers_every_wording_but_one_with_a_condition() {
        let a = answers();
        let saved = |title: &str| a.saved_on_work_status(&asked(title, Kind::YesNo));
        assert_eq!(saved("Would you need us to sponsor you?"), Some(true));
        assert_eq!(saved("Are you legally authorized to work in Canada?"), Some(true));
        let any_employer =
            "Are you legally authorized to work in the United States for any US employer now and in the future?";
        assert_eq!(saved(any_employer), Some(true));
        assert_eq!(saved("Can you work in the US without sponsorship?"), None);
        assert_eq!(
            saved("Have you ever organized a sponsor-free event before 2020 on a visa?"),
            None
        );
        assert_eq!(saved("Do you have a website?"), None);
        assert_eq!(yes_or_no("Yes, I will need it"), Some(true));
        assert_eq!(yes_or_no("No"), Some(false));
        assert_eq!(yes_or_no("Not sure"), None);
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
    fn a_location_is_spelled_the_way_location_searches_list_places() {
        let location = |stated: &str| Kind::Location.answer_from(stated);
        assert_eq!(location("Austin, TX"), Ok(Answer::Text("Austin, Texas".into())));
        assert_eq!(
            location(" springfield , il, USA "),
            Ok(Answer::Text("springfield, Illinois, United States".into()))
        );
        assert_eq!(
            location("Springfield, Illinois"),
            Ok(Answer::Text("Springfield, Illinois".into()))
        );
        // A city that looks like a code, and a part that is not a state, stay as written.
        assert_eq!(location("Ca, Spain"), Ok(Answer::Text("Ca, Spain".into())));
        assert_eq!(location("Toronto, ON"), Ok(Answer::Text("Toronto, ON".into())));
        assert_eq!(location("Remote"), Ok(Answer::Text("Remote".into())));
    }

    #[test]
    fn a_misspelled_key_in_the_file_is_an_error() {
        let file = r#"{ "name": "A", "email": "a@example.com", "phone": "1", "resume": "/r.pdf", "rule": [] }"#;
        assert!(serde_json::from_str::<Answers>(file).is_err());
    }

    #[test]
    fn load_optional_returns_none_for_missing_file() {
        let scratch = tempfile::tempdir().unwrap();
        let missing = scratch.path().join("answers.json");
        assert_eq!(Answers::load_optional(&missing), Ok(None));
    }

    #[test]
    fn save_and_load_round_trip_and_partial_json_loads() {
        let scratch = tempfile::tempdir().unwrap();
        let file = scratch.path().join("nested").join("answers.json");

        let partial: Answers = serde_json::from_str(r#"{ "name": "Ada", "email": "ada@example.com" }"#).unwrap();
        assert_eq!(partial.name, "Ada");
        assert_eq!(partial.email, "ada@example.com");
        assert_eq!(partial.phone, "");
        assert_eq!(partial.resume, PathBuf::new());

        let saved = answers();
        saved.save(&file).unwrap();
        assert_eq!(Answers::load(&file), Ok(saved.clone()));
        assert_eq!(Answers::load_optional(&file), Ok(Some(saved)));
    }

    #[test]
    fn eightfold_google_sites_are_local_to_the_answers_file() {
        let scratch = tempfile::tempdir().unwrap();
        let file = scratch.path().join("answers.json");
        answers().save(&file).unwrap();
        assert!(
            Answers::load_with_voice(&file)
                .unwrap()
                .eightfold_google_sites
                .is_empty()
        );
        fs::write(
            scratch.path().join("eightfold-google-sites.txt"),
            "apply.careers.microsoft.com\n\nacme.eightfold.ai\n",
        )
        .unwrap();
        assert!(
            Answers::load_with_voice(&file)
                .unwrap()
                .eightfold_google_account
                .is_none()
        );
        fs::write(scratch.path().join("eightfold-google-account.txt"), "ada@example.org\n").unwrap();
        let loaded = Answers::load_with_voice(&file).unwrap();
        assert_eq!(loaded.eightfold_google_account.as_deref(), Some("ada@example.org"));
        assert_eq!(
            loaded.eightfold_google_sites,
            ["apply.careers.microsoft.com", "acme.eightfold.ai"]
        );
    }

    #[test]
    fn load_with_voice_reads_sibling_voice_file_when_present() {
        let scratch = tempfile::tempdir().unwrap();
        let file = scratch.path().join("answers.json");
        answers().save(&file).unwrap();

        let without_voice = Answers::load_with_voice(&file).unwrap();
        assert_eq!(without_voice.voice, Voice::default());

        fs::write(
            scratch.path().join("voice.json"),
            r#"{ "answer_rules": ["Keep it brief."] }"#,
        )
        .unwrap();
        let with_voice = Answers::load_with_voice(&file).unwrap();
        assert_eq!(with_voice.voice.answer_rules, vec!["Keep it brief."]);
    }

    fn asked(title: &str, kind: Kind) -> Question {
        Question {
            title: title.into(),
            kind,
            role: None,
        }
    }

    #[test]
    fn an_answer_given_for_one_form_beats_a_rule_and_a_remembered_one_does_not() {
        let mut a = answers();
        a.rules = vec![Rule {
            any: vec!["years of rust".into()],
            not: Vec::new(),
            answer: "3".into(),
        }];
        let question = asked("Years of Rust", Kind::Text);
        let given = |answer: &str| {
            vec![Given {
                question: "years of  rust".into(),
                answer: answer.into(),
            }]
        };
        a.remembered = given("4");
        assert_eq!(a.answer(&question), Ok(Answer::Text("3".into())));
        a.given = given("5");
        assert_eq!(a.answer(&question), Ok(Answer::Text("5".into())));
        a.rules.clear();
        a.given.clear();
        assert_eq!(a.answer(&question), Ok(Answer::Text("4".into())));
        // Only the same question, word for word.
        assert_eq!(
            a.answer(&asked("Years of Rust at work", Kind::Text)),
            Err(Unanswered::NoRule)
        );
    }

    #[test]
    fn a_signature_or_a_consent_takes_no_answer_away_from_the_form() {
        for (title, answer) in [
            ("Electronic signature", Ok(Answer::Text("Ada Example".into()))),
            ("I certify this is true and correct", Err(Unanswered::NoRule)),
            ("I agree", Err(Unanswered::NoRule)),
        ] {
            let question = asked(title, Kind::Text);
            assert!(!question.takes_a_short_answer(), "{title}");
            let mut a = answers();
            a.given = vec![Given {
                question: title.into(),
                answer: "Ada".into(),
            }];
            assert_eq!(a.answer(&question), answer, "{title}");
        }
        assert!(!asked("Cover letter", Kind::File).takes_a_short_answer());
        assert!(asked("Desired pay", Kind::Text).takes_a_short_answer());
    }

    #[test]
    fn a_reply_picks_an_option_by_its_text_its_number_or_its_start() {
        let options = vec![
            "Less than 1 year".into(),
            "1 to 3 years".into(),
            "More than 3 years".into(),
        ];
        let question = asked("Years of Go", Kind::Choice { options });
        assert_eq!(question.read_reply(" less than 1 YEAR "), Ok("Less than 1 year".into()));
        assert_eq!(question.read_reply("3"), Ok("More than 3 years".into()));
        assert_eq!(question.read_reply("more"), Ok("More than 3 years".into()));
        assert!(question.read_reply("never").is_err());
        assert!(question.read_reply("0").is_err());
        let sexes = asked(
            "Sex",
            Kind::Choice {
                options: vec!["Female".into(), "Male".into()],
            },
        );
        assert_eq!(sexes.read_reply("male"), Ok("Male".into()));
        assert!(asked("Earliest day", Kind::Date).read_reply("soon").is_err());
        assert!(asked("Own a car?", Kind::YesNo).read_reply("maybe").is_err());
    }

    #[test]
    fn an_answer_is_remembered_unless_it_is_about_one_employer() {
        let scratch = tempfile::tempdir().unwrap();
        let file = scratch.path().join("answers.json");
        answers().save(&file).unwrap();
        let keep = |title: &str, kind: Kind, answer: &str| {
            remember(&file, &asked(title, kind), answer, Some("Example Co")).unwrap()
        };
        assert!(keep("Years of Go", Kind::Text, "2"));
        assert!(keep("years of go", Kind::Text, "3"));
        assert!(!keep("Have you worked here before?", Kind::YesNo, "no"));
        assert!(!keep("Do you know anyone at Example Co?", Kind::YesNo, "no"));
        assert!(!keep("Describe a hard problem", Kind::LongText, "One day"));
        let kept = Answers::load_with_voice(&file).unwrap().remembered;
        assert_eq!(
            kept,
            [Given {
                question: "years of go".into(),
                answer: "3".into()
            }]
        );
    }
}
