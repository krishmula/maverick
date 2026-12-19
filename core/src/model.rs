//! Asks a Claude model to answer form questions from the user's facts.
//!
//! It runs the provider the user chose for form filling under Connections (see `providers`).

use std::fmt::Write as _;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::answers::{Kind, Pay, Question, Standing};
use crate::providers::{self, Job};
use crate::voice::Voice;

const INSTRUCTIONS: &str = "You fill in a job application for the applicant described in the facts. \
Answer each question only from the facts. If the facts do not settle a question, the answer is null. \
Never guess, and never invent experience, skills, dates or numbers. \
The job description says only what the job itself requires. Use it for a question that asks whether \
the applicant meets a requirement of the job, such as its minimum years of experience: \
compare the requirement with the facts. Such a question is not a certification. \
Always answer null for open-ended essay questions and for a signature the applicant types. \
Answer a question about gender, race or ethnicity, veteran status or disability only when a fact says \
what the applicant chooses to disclose about it. Otherwise the answer is null. \
A yes or no question takes exactly yes or no. A date takes YYYY-MM-DD. \
A question with options takes the exact text of one option. \
A location takes a city and state as a person would type them into a search box. \
Any other question takes the shortest direct answer, with no explanation. \
In basis, name the fact you used in one short sentence.";

const REQUIRED: &str = "The request says which questions the form requires. Every other question is \
optional. Where a fact says to give something only when it is required, an optional question about it \
takes null. A required question that asks for a detail only in case something is true of the applicant, \
such as the name of the employee who referred them, takes N/A when no fact says that it is true.";

const NO_TERMS: &str = "Always answer null for agreements, acknowledgments and certifications.";
const AGREES_TO_TERMS: &str = "The applicant agrees to every form's terms. Where a question only asks the \
applicant to agree to or acknowledge terms and conditions, a privacy notice, the handling of the \
application's data, or a statement that the application is true and complete, give the answer that agrees, \
and write 'standing yes to terms' as the basis. \
This does not cover a statement about the applicant's own circumstances, such as having no agreement \
with a former employer or no relative at the company, and it does not cover an offer to join a \
talent community or a mailing list: only the facts settle those.";

const NO_PAY: &str = "Always answer null for pay or salary expectations.";
const PAY_IS_POSTED_MIDPOINT: &str = "For a question about expected pay or salary, find the pay range the job \
description states for this job and answer its midpoint: half of the sum of its two ends, as a plain \
whole number without a currency sign, in the unit the range uses, such as 150000 for a range per year \
and 55 for a range per hour. Where the question has options, pick the option that holds the midpoint. \
In basis, quote the range.";
const NO_RANGE: &str = "If the description states no pay range, or states several and does not say \
which one applies to this applicant,";

/// The instructions for factual questions, with what the user decided once for every form.
fn instructions(standing: Standing) -> String {
    let terms = if standing.agrees_to_terms {
        AGREES_TO_TERMS
    } else {
        NO_TERMS
    };
    let pay = match (standing.pay, standing.pay_without_a_range) {
        (Some(Pay::PostedMidpoint), Some(yearly)) => format!(
            "{PAY_IS_POSTED_MIDPOINT} {NO_RANGE} a required question takes {yearly} US dollars per year, with \
             'pay without a posted range' as the basis. An optional question takes null, and so does a \
             question that asks for the pay in another currency."
        ),
        (Some(Pay::PostedMidpoint), None) => format!("{PAY_IS_POSTED_MIDPOINT} {NO_RANGE} the answer is null."),
        (None, _) => NO_PAY.to_owned(),
    };
    format!("{INSTRUCTIONS} {REQUIRED} {terms} {pay}")
}

/// What the model said about one question.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelAnswer {
    /// `None` when the facts do not settle the question.
    pub answer: Option<String>,
    /// The fact the model says it used.
    pub basis: String,
}

const ESSAY_INSTRUCTIONS: &str = "You draft answers to the written questions on a job application, \
for the applicant described by the resume and the facts. Write in the first person, as the applicant, \
in plain direct prose. \
Use only what the resume, the facts and any example answers say. Never invent experience, employers, \
projects, tools or numbers. \
Answer with what the applicant has done, never by listing options they have not used or announcing what \
you will not claim. No meta-honesty or disclaimers such as 'so I won't claim', 'to be transparent', \
'to be upfront', 'based on my background' or 'my resume does not'. Put any scope limits or omissions \
in basis, never in answer. \
Match the length to the question: 2 to 4 direct sentences for a specific question, up to 120 words \
only when the question asks for a full story, unless the question asks for another length. \
Connect the answer to the role only when the question asks why the applicant wants the job or how \
their background fits it. \
No em dashes or en dashes, no bullet lists, no greeting, no sign-off, no placeholders and no generic \
filler such as 'excited to', 'resonates with' or 'not just X, but Y'. \
When application answers the applicant wrote are given, match their tone, length and plain wording, \
and reuse their phrasing for a project or fact when it fits, without copying details specific to \
another company. The applicant's rules for application answers come before these instructions where \
they differ. \
Answer null when the resume and facts do not cover the specific experience, tool or platform the \
question asks about, or when the field asks no specific question, such as 'Additional information' \
or 'Cover letter'. \
In basis, name the part of the resume or facts you used, and anything omitted, in one short sentence.";

/// Phrases that leak prompt-compliance voice into an application answer.
const META_HONESTY: [&str; 15] = [
    "won't claim",
    "will not claim",
    "cannot claim",
    "can't claim",
    "my resume",
    "the resume",
    "the facts",
    "based on my background",
    "my background does not",
    "to be transparent",
    "to be upfront",
    "to be completely honest",
    "full transparency",
    "i want to be honest",
    "i should be upfront",
];

const GREETINGS: [&str; 3] = ["dear ", "hi ", "hello "];
const SIGN_OFFS: [&str; 4] = ["best,", "sincerely,", "thanks,", "regards,"];

/// Makes an essay draft safe to type, or says why it needs a rewrite.
pub fn check_essay(text: &str) -> Result<String, String> {
    let mut text = text.trim().to_owned();
    for dash in ['\u{2014}', '\u{2013}'] {
        text = text.replace(&format!(" {dash} "), " - ").replace(dash, " - ");
    }
    let text = text
        .lines()
        .map(|line| {
            line.split(' ')
                .filter(|word| !word.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() {
        return Err("the draft is empty".into());
    }
    if text.contains(['[', ']', '{', '}']) {
        return Err("the draft has a placeholder in brackets".into());
    }
    if text
        .lines()
        .any(|line| line.starts_with("- ") || line.starts_with("* ") || line.starts_with("• "))
    {
        return Err("the draft uses a bullet list; write plain prose".into());
    }
    let normalized = text.to_lowercase().replace('\u{2019}', "'");
    if let Some(phrase) = META_HONESTY.iter().find(|phrase| normalized.contains(*phrase)) {
        return Err(format!(
            "the draft sounds like a disclaimer ({phrase:?}); state only what the applicant built or return null"
        ));
    }
    if let Some(first) = normalized.lines().next()
        && GREETINGS.iter().any(|greeting| first.starts_with(greeting))
    {
        return Err("the draft starts with a greeting".into());
    }
    if normalized
        .lines()
        .rev()
        .filter(|line| !line.is_empty())
        .take(2)
        .any(|line| SIGN_OFFS.iter().any(|sign_off| line.starts_with(sign_off)))
    {
        return Err("the draft ends with a sign-off".into());
    }
    Ok(text)
}

/// Answers factual `questions` in order, from the user's facts. `job` says which posting the form
/// belongs to, and `description` what that job requires. `required` says of each question whether
/// the form requires it.
pub async fn answer(
    facts: &[String],
    standing: Standing,
    job: &str,
    description: &str,
    questions: &[&Question],
    required: &[bool],
) -> Result<Vec<ModelAnswer>, String> {
    let mut asked = request(facts, job, questions);
    asked.push_str(&required_line(required));
    if !description.is_empty() {
        let _ = write!(asked, "\nThe job description:\n{description}\n");
    }
    ask(&instructions(standing), asked, questions.len()).await
}

fn draft_request(
    background: &[String],
    facts: &[String],
    voice: &Voice,
    job: &str,
    description: &str,
    questions: &[&Question],
) -> String {
    let mut asked = String::from("The applicant's resume:\n");
    for line in background {
        let _ = writeln!(asked, "{line}");
    }
    asked.push_str(&voice.told_for_answers());
    let _ = write!(
        asked,
        "\n{}\nThe job description:\n{description}\n",
        request(facts, job, questions)
    );
    asked
}

/// Drafts answers to essay `questions` in order, from the user's resume and voice.
/// Any draft that fails `check_essay` is asked for once more; if it still fails, it is left
/// unanswered for the user.
pub async fn draft(
    background: &[String],
    facts: &[String],
    voice: &Voice,
    job: &str,
    description: &str,
    questions: &[&Question],
) -> Result<Vec<ModelAnswer>, String> {
    let asked = draft_request(background, facts, voice, job, description, questions);
    let mut answers = ask(ESSAY_INSTRUCTIONS, asked, questions.len()).await?;
    let mut retry: Vec<(usize, String)> = Vec::new();
    for (index, entry) in answers.iter_mut().enumerate() {
        let Some(text) = entry.answer.as_deref() else { continue };
        match check_essay(text) {
            Ok(clean) => entry.answer = Some(clean),
            Err(problem) => retry.push((index, problem)),
        }
    }
    if retry.is_empty() {
        return Ok(answers);
    }
    let retry_questions: Vec<&Question> = retry.iter().map(|(index, _)| questions[*index]).collect();
    let mut retry_asked = draft_request(background, facts, voice, job, description, &retry_questions);
    retry_asked.push_str(
        "\nThe previous draft for each question below could not be used. Rewrite it cleanly, \
         or return null if the resume and facts do not cover it:\n",
    );
    for (slot, (_, problem)) in retry.iter().enumerate() {
        let _ = writeln!(retry_asked, "{}. {problem}", slot + 1);
    }
    match ask(ESSAY_INSTRUCTIONS, retry_asked, retry_questions.len()).await {
        Ok(retried) => {
            for ((index, _), mut revised) in retry.into_iter().zip(retried) {
                if let Some(text) = revised.answer.as_deref() {
                    match check_essay(text) {
                        Ok(clean) => revised.answer = Some(clean),
                        Err(problem) => {
                            revised.answer = None;
                            revised.basis = format!("draft rejected: {problem}");
                        }
                    }
                }
                answers[index] = revised;
            }
        }
        Err(_) => {
            for (index, problem) in retry {
                answers[index].answer = None;
                answers[index].basis = format!("draft rejected: {problem}");
            }
        }
    }
    Ok(answers)
}

async fn ask(instructions: &str, request: String, questions: usize) -> Result<Vec<ModelAnswer>, String> {
    let reply = providers::run(Job::Forms, instructions, request, &reply_schema()).await?;
    answers_in(&reply, questions)
}

fn request(facts: &[String], job: &str, questions: &[&Question]) -> String {
    let mut request = String::from("Facts about the applicant:\n");
    for fact in facts {
        let _ = writeln!(request, "- {fact}");
    }
    let _ = write!(request, "\nThe application is for: {job}\n\nQuestions:\n");
    for (index, question) in questions.iter().enumerate() {
        let kind = match &question.kind {
            Kind::YesNo => "yes or no".to_owned(),
            Kind::Date => "date".to_owned(),
            Kind::Location => "location".to_owned(),
            Kind::LongText => "long text".to_owned(),
            Kind::Choice { options } | Kind::Choices { options } => format!("one of {}", json!(options)),
            _ => "text".to_owned(),
        };
        let _ = writeln!(request, "{}. ({kind}) {}", index + 1, question.title);
    }
    request
}

/// The line that tells the model which of the numbered questions the form requires.
fn required_line(required: &[bool]) -> String {
    let numbers: Vec<String> = (1..)
        .zip(required)
        .filter(|(_, required)| **required)
        .map(|(number, _)| number.to_string())
        .collect();
    match numbers.is_empty() {
        true => "\nThe form requires none of these questions.\n".to_owned(),
        false => format!("\nThe form requires these questions: {}.\n", numbers.join(", ")),
    }
}

fn reply_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "answers": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "integer" },
                        "answer": { "type": ["string", "null"] },
                        "basis": { "type": "string" },
                    },
                    "required": ["id", "answer", "basis"],
                    "additionalProperties": false,
                },
            },
        },
        "required": ["answers"],
        "additionalProperties": false,
    })
}

/// Reads the model's answers out of the command's JSON, one per question, in question order.
/// A question the model skipped counts as unanswered.
fn answers_in(reply: &Value, questions: usize) -> Result<Vec<ModelAnswer>, String> {
    #[derive(Deserialize)]
    struct Given {
        id: usize,
        answer: Option<String>,
        basis: String,
    }
    let given: Vec<Given> = serde_json::from_value(reply["answers"].clone())
        .map_err(|error| format!("the model's reply was not in the agreed form: {error}"))?;
    let mut answers = vec![
        ModelAnswer {
            answer: None,
            basis: String::new(),
        };
        questions
    ];
    for given in given {
        if let Some(slot) = given.id.checked_sub(1).and_then(|index| answers.get_mut(index)) {
            *slot = ModelAnswer {
                answer: given.answer.filter(|answer| !answer.trim().is_empty()),
                basis: given.basis,
            };
        }
    }
    Ok(answers)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(title: &str, kind: Kind) -> Question {
        Question {
            title: title.into(),
            kind,
            role: None,
        }
    }

    #[test]
    fn the_request_lists_facts_the_job_and_each_question_with_its_kind() {
        let timezone = question("Are you in a US timezone?", Kind::YesNo);
        let status = question(
            "Work status?",
            Kind::Choice {
                options: vec!["Citizen".into(), "Needs \"sponsorship\"".into()],
            },
        );
        let country = question("What country are you based in?", Kind::Text);
        let request = request(
            &["Lives in Springfield, Illinois.".into(), "Citizen of Canada.".into()],
            "Backend Engineer at Example Co, Remote (US)",
            &[&timezone, &status, &country],
        );
        assert_eq!(
            request,
            "Facts about the applicant:\n\
             - Lives in Springfield, Illinois.\n\
             - Citizen of Canada.\n\
             \n\
             The application is for: Backend Engineer at Example Co, Remote (US)\n\
             \n\
             Questions:\n\
             1. (yes or no) Are you in a US timezone?\n\
             2. (one of [\"Citizen\",\"Needs \\\"sponsorship\\\"\"]) Work status?\n\
             3. (text) What country are you based in?\n"
        );
    }

    #[test]
    fn the_instructions_hold_back_terms_and_pay_until_the_user_decides_them() {
        let unset = instructions(Standing::default());
        assert!(unset.contains(NO_TERMS) && unset.contains(NO_PAY));
        let set = instructions(Standing {
            agrees_to_terms: true,
            pay: Some(Pay::PostedMidpoint),
            pay_without_a_range: None,
        });
        assert!(set.contains(AGREES_TO_TERMS) && set.contains(PAY_IS_POSTED_MIDPOINT));
        assert!(!set.contains(NO_TERMS) && !set.contains(NO_PAY));
        assert!(set.ends_with("the answer is null."));
        let with_fallback = instructions(Standing {
            pay_without_a_range: Some(90_000),
            ..Standing {
                agrees_to_terms: true,
                pay: Some(Pay::PostedMidpoint),
                pay_without_a_range: None,
            }
        });
        assert!(with_fallback.contains("a required question takes 90000 US dollars per year"));
        assert_eq!(
            required_line(&[true, false, true]),
            "\nThe form requires these questions: 1, 3.\n"
        );
    }

    #[test]
    fn answers_come_back_in_question_order_and_gaps_stay_unanswered() {
        let reply = json!({
            "answers": [
                { "id": 3, "answer": "United States", "basis": "Lives in Illinois." },
                { "id": 1, "answer": "yes", "basis": "Central time." },
                { "id": 2, "answer": null, "basis": "No fact covers pay." },
                { "id": 9, "answer": "stray", "basis": "" },
                { "id": 4, "answer": "  ", "basis": "blank" },
            ],
        });
        let answers = answers_in(&reply, 5).unwrap();
        let said: Vec<Option<&str>> = answers.iter().map(|answer| answer.answer.as_deref()).collect();
        assert_eq!(said, [Some("yes"), None, Some("United States"), None, None]);
        assert_eq!(answers[0].basis, "Central time.");
    }

    #[test]
    fn a_malformed_reply_is_an_error() {
        assert!(answers_in(&json!({ "is_error": false, "result": "plain text" }), 1).is_err());
    }

    #[test]
    fn check_essay_rejects_disclaimers_placeholders_bullets_and_greetings() {
        assert!(check_essay("I haven't shipped on Claude, Gemini or OpenAI, so I won't claim them.").is_err());
        assert!(check_essay("To be transparent, I have not used Kubernetes in production.").is_err());
        assert!(check_essay("Based on my resume, I built a search index.").is_err());
        assert!(check_essay("Based on my background, I built a search index.").is_err());
        assert!(check_essay("I built [project] in Rust.").is_err());
        assert!(check_essay("- Built a cache\n- Cut latency by 40%").is_err());
        assert!(check_essay("Hi team,\nI built a cache in Rust.").is_err());
        assert!(check_essay("I built a cache in Rust.\nThanks,\nAda").is_err());
    }

    #[test]
    fn check_essay_normalizes_dashes_and_keeps_plain_prose() {
        assert_eq!(
            check_essay("Open-source self-hosted — specifically Llama 3 on vLLM for document extraction.").unwrap(),
            "Open-source self-hosted - specifically Llama 3 on vLLM for document extraction."
        );
        assert_eq!(
            check_essay("I built a document extraction pipeline on self-hosted Llama 3 using vLLM.").unwrap(),
            "I built a document extraction pipeline on self-hosted Llama 3 using vLLM."
        );
    }

    #[test]
    fn draft_request_includes_application_voice_rules_and_examples() {
        let voice: Voice = serde_json::from_str(
            r#"{
                "answer_rules": ["Lead with what you built."],
                "answers": [
                    {"question": "Favorite project?", "answer": "A Rust job queue handling 50k jobs/min."}
                ]
            }"#,
        )
        .unwrap();
        let prompt = question("Which LLM platforms have you built with?", Kind::LongText);
        let asked = draft_request(
            &["Built self-hosted inference on vLLM.".into()],
            &["Lives in SF.".into()],
            &voice,
            "AI Engineer at Example Co",
            "Build LLM workflows.",
            &[&prompt],
        );
        assert!(asked.contains("The applicant's rules for application answers:\n- Lead with what you built."));
        assert!(asked.contains("Question: Favorite project?\nAnswer: A Rust job queue handling 50k jobs/min."));
    }
}
