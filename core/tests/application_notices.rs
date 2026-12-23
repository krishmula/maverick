use maverick_core::answers::{Answer, Answers, Kind, Question, Unanswered};
use maverick_core::{ashby, greenhouse};
use serde_json::json;

#[test]
fn arbitration_uses_the_option_offered_for_each_step() {
    let read = "I will read the arbitration agreement below.";
    let agree = "I understand and agree to the terms of the Agreement to Arbitrate set forth above.";
    let notice = |title: &str, option: &str| {
        json!({"label":title,"required":true,"fields":[{
            "name":"question_1","type":"multi_value_single_select","values":[{"label":option}]
        }]})
    };
    let form = greenhouse::form(&json!({"title":"Engineer","questions":[
        notice("Please read the arbitration agreement below",read),
        notice("Agreement to Arbitrate",agree),
        notice("Agreement to Arbitrate",read),
        notice("Agreement to Arbitrate",&format!("{agree} I agree to a background check.")),
    ]}))
    .unwrap();
    let mut answers = Answers::default();
    answers.standing.agrees_to_terms = true;
    for field in &form.fields {
        assert_eq!(answers.answer(&field.question), Err(Unanswered::NeedsUser));
    }
    answers.standing.arbitration = true;
    for (field, expected) in form.fields.iter().zip([Some(read), Some(agree), None, None]) {
        assert_eq!(
            answers.answer(&field.question),
            expected.map(|s| Answer::Choice(s.into())).ok_or(Unanswered::NeedsUser)
        );
    }
}

#[test]
fn terms_do_not_claim_that_the_applicant_read_a_document_or_completed_the_form_personally() {
    let mut answers = Answers::default();
    answers.standing.agrees_to_terms = true;
    answers.standing.arbitration = true;
    let entry = |title: &str, option: &str| json!({"isRequired":true,"field":{"path":"question","type":"MultiValueSelect","title":title,"selectableValues":[{"label":option}]}});
    let form=ashby::form(&json!({"data":{"jobPosting":{"title":"Engineer","applicationForm":{"sections":[{"fieldEntries":[
        entry("Applicant Arbitration Agreement Acknowledgement","I acknowledge that I have opened, read, and understood the Arbitration Agreement."),
        entry("I further certify that I have personally completed this application.","I confirm I have read the above.")
    ]}]}}}})).unwrap();
    for field in form.fields {
        assert_eq!(answers.answer(&field.question), Err(Unanswered::NeedsUser));
    }
    let ai = Question {
        title: "AI Policy for Application".into(),
        kind: Kind::YesNo,
        role: None,
    };
    assert_eq!(answers.answer(&ai), Err(Unanswered::NeedsUser));
}

#[test]
fn acknowledgements_are_limited_to_the_reviewed_board_and_choice() {
    use maverick_core::answers::Rule;
    let option = "I acknowledge that I have opened, read, and understood the Arbitration Agreement.";
    let rule = |key: &str, answer: &str| Rule {
        any: vec![key.into()],
        not: vec![],
        answer: answer.into(),
    };
    let mut answers = Answers::default();
    answers.standing.arbitration = true;
    let ai = |board: &str| {
        let data = json!({"title":"Engineer","questions":[{"label":"AI Policy for Application",
            "fields":[{"name":"policy","type":"multi_value_single_select","values":[{"label":"Yes"},{"label":"No"}]}]}]});
        greenhouse::form_at(&format!("https://job-boards.greenhouse.io/{board}/jobs/123"), &data)
            .unwrap()
            .fields
            .remove(0)
            .question
    };
    let arb = |board: &str, label: &str| {
        let field = json!({"path":"notice","type":"MultiValueSelect","title":"Applicant Arbitration Agreement Acknowledgement","selectableValues":[{"label":label}]});
        let data = json!({"data":{"jobPosting":{"title":"Engineer","applicationForm":{"sections":[{"fieldEntries":[{"field":field}]}]}}}});
        ashby::form_at(
            &format!("https://jobs.ashbyhq.com/{board}/f763c6b3-5167-4a67-b691-4c3fa2c44156/application"),
            &data,
        )
        .unwrap()
        .fields
        .remove(0)
        .question
    };
    assert_eq!(answers.answer(&ai("anthropic")), Err(Unanswered::NeedsUser));
    assert_eq!(answers.answer(&arb("openai", option)), Err(Unanswered::NeedsUser));
    answers.rules = vec![
        rule("[Anthropic] AI Policy for Application", "yes"),
        rule("[OpenAI] Applicant Arbitration Agreement Acknowledgement", option),
    ];
    assert_eq!(answers.answer(&ai("anthropic")), Ok(Answer::YesNo(true)));
    assert_eq!(
        answers.answer(&arb("openai", option)),
        Ok(Answer::Choices(vec![option.into()]))
    );
    assert_eq!(answers.answer(&ai("other")), Err(Unanswered::NeedsUser));
    assert_eq!(answers.answer(&arb("other", option)), Err(Unanswered::NeedsUser));
    assert_eq!(
        answers.answer(&arb("openai", &format!("{option} I also consent to recording."))),
        Err(Unanswered::NeedsUser)
    );
    answers.standing.arbitration = false;
    assert_eq!(answers.answer(&arb("openai", option)), Err(Unanswered::NeedsUser));
}

#[test]
fn openai_read_acknowledgement_requires_the_same_statement_and_checkbox() {
    let title = "I certify that I personally completed this application.";
    let label = "I confirm I have read the above.";
    let question = |board: &str, statement: &str, option: &str| {
        let field = json!({"path":"notice","type":"MultiValueSelect","title":statement,
            "selectableValues":[{"label":option}]});
        let data = json!({"data":{"jobPosting":{"title":"Engineer","applicationForm":{
            "sections":[{"fieldEntries":[{"field":field}]}]}}}});
        ashby::form_at(
            &format!("https://jobs.ashbyhq.com/{board}/f763c6b3-5167-4a67-b691-4c3fa2c44156/application"),
            &data,
        )
        .unwrap()
        .fields
        .remove(0)
        .question
    };
    let mut answers = Answers::default();
    let reviewed = question("openai", title, label);
    assert_eq!(answers.answer(&reviewed), Err(Unanswered::NeedsUser));
    answers.rules.push(maverick_core::answers::Rule {
        any: vec![format!("[OpenAI] {title}")],
        not: vec![],
        answer: label.into(),
    });
    assert_eq!(answers.answer(&reviewed), Ok(Answer::Choices(vec![label.into()])));
    for other in [
        question("other", title, label),
        question("openai", &format!("{title} Additional terms."), label),
        question("openai", title, "I certify the above."),
    ] {
        assert_eq!(answers.answer(&other), Err(Unanswered::NeedsUser));
    }
}
