use maverick_core::answers::{Answer, Answers, Unanswered};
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
        notice("Agreement to Arbitrate",&format!("{agree} I agree to a background check.")),
    ]}))
    .unwrap();
    let answers = Answers::default();
    // A model reads the option that says more.
    assert_eq!(form.fields.len(), 3);
    for (field, expected) in form.fields.iter().zip([Some(read), Some(agree), None]) {
        assert_eq!(
            answers.answer(&field.question),
            expected.map(|s| Answer::Choice(s.into())).ok_or(Unanswered::NoRule)
        );
    }
}

#[test]
fn a_statement_with_an_option_of_its_own_words_waits_for_a_model_and_not_for_the_user() {
    let entry = |title: &str, option: &str| {
        json!({"isRequired":true,"field":{"path":"question","type":"MultiValueSelect","title":title,
            "selectableValues":[{"label":option}]}})
    };
    let form = ashby::form(&json!({"data":{"jobPosting":{"title":"Engineer","applicationForm":{"sections":[{"fieldEntries":[
        entry("Applicant Arbitration Agreement Acknowledgement","I acknowledge that I have opened, read, and understood the Arbitration Agreement."),
        entry("I further certify that I have personally completed this application.","I confirm I have read the above.")
    ]}]}}}}))
    .unwrap();
    assert_eq!(form.fields.len(), 2);
    for field in form.fields {
        assert_eq!(Answers::default().answer(&field.question), Err(Unanswered::NoRule));
    }
}
