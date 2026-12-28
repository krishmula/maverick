//! The list of questions an application asks, made from two sources: what the application system
//! says about its form, and what the page shows. A question that only one of them has still counts.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde::Deserialize;

use crate::answers::{self, Answer, Answers, Kind, Question, Unanswered};
use crate::apply::{self, End, Enter, Field, FieldResult, FillError, Form, Outcome, Problem, Report, during};
use crate::generic::{self, ScannedField, Snapshot};
use crate::page::Page;

/// How often one fill looks at the page again for questions that its answers brought up.
const MOST_LOOKS: usize = 8;
/// The longest list a model is shown. A list of universities is longer.
const MOST_OPTIONS: usize = 300;
const LOOK_GAP: Duration = Duration::from_millis(350);

/// An application system that describes its own form.
pub(crate) trait Describes: Enter {
    /// Reads the description again, for a system whose description is the page itself.
    async fn described_now(&self, _page: &Page) -> Result<Option<Vec<Field>>, FillError> {
        Ok(None)
    }

    /// Whether the system's own code answers this one after the fill.
    fn answers_later(&self, _path: &str) -> bool {
        false
    }

    /// Whether the description leaves out what a list offers, so that the page's list has to be opened.
    fn leaves_out_options(&self, _path: &str) -> bool {
        false
    }

    /// Whether a field is voluntary self-identification, answered only from the user's disclosures.
    fn is_voluntary(&self, _path: &str) -> bool {
        false
    }
}

/// For questions that only the page has.
struct PageAlone;

impl Enter for PageAlone {
    async fn enter(&self, _page: &Page, _field: &Field, _answer: &Answer) -> Result<String, Problem> {
        Err(Problem::NotNeeded)
    }
}

impl Describes for PageAlone {}

/// Enters the questions a system describes its own way, and the others through the page's controls.
struct Merged<'a, S> {
    system: &'a S,
    page_only: HashMap<String, ScannedField>,
}

impl<S: Describes> Enter for Merged<'_, S> {
    async fn enter(&self, page: &Page, field: &Field, answer: &Answer) -> Result<String, Problem> {
        match self.page_only.get(&field.path) {
            Some(control) => generic::enter_control(page, control, field, answer).await,
            None => self.system.enter(page, field, answer).await,
        }
    }
}

/// One question on the merged list.
struct Listed {
    field: Field,
    /// The page's control, when only the page has the question.
    page_only: Option<ScannedField>,
}

/// Fills an application and reports on every question it asks, those the system's description
/// leaves out included.
pub(crate) async fn fill(
    page: &Page,
    answers: &Answers,
    form: Form,
    system: &impl Describes,
) -> Result<Report, FillError> {
    let mut whole = Report::empty();
    extend(page, answers, form, system, &mut whole).await?;
    Ok(whole)
}

/// Answers what the page asks and `whole` does not list yet, such as a question that came up
/// after the fill.
pub(crate) async fn catch_up(page: &Page, answers: &Answers, whole: &mut Report) -> Result<(), FillError> {
    // What the user typed into the tab stays.
    let snapshot = generic::scan_page(page).await?;
    let held: Vec<Field> = merge(&[], &snapshot, whole)
        .into_iter()
        .map(|listed| listed.field)
        .filter(|field| field.held)
        .collect();
    whole.outcomes.extend(held.into_iter().map(|field| Outcome {
        path: field.path,
        title: field.question.title.clone(),
        question: Some(field.question),
        required: field.required,
        result: FieldResult::Left(Unanswered::Held),
    }));
    let form = Form {
        job: String::new(),
        description: String::new(),
        fields: Vec::new(),
    };
    extend(page, answers, form, &PageAlone, whole).await
}

/// Fills what `whole` does not list yet, looking at the page again until nothing new shows.
async fn extend(
    page: &Page,
    answers: &Answers,
    mut form: Form,
    system: &impl Describes,
    whole: &mut Report,
) -> Result<(), FillError> {
    let mut origin = None;
    for look in 0..MOST_LOOKS {
        let mut snapshot = match generic::scan_page(page).await {
            Ok(snapshot) => snapshot,
            Err(FillError::Interrupted { during, error }) if error.ends_the_work() => {
                return Err(FillError::Interrupted { during, error });
            }
            // The described questions can still go in. Without the page, nothing shows that they are all.
            Err(_) => {
                form.fields.retain(|field| !lists(whole, field));
                let step = apply::fill_form(page, answers, form, system).await?;
                generic::merge_report(whole, step);
                whole.end = End::Stopped(
                    "Maverick could not read the page to check that it saw every question. Check the form in the tab."
                        .into(),
                );
                return Ok(());
            }
        };
        let key = (snapshot.document_id.clone(), snapshot.url.clone());
        if origin.as_ref().is_some_and(|first| first != &key) {
            return Err(FillError::Changed(
                "The application changed while Maverick was reading its questions.".into(),
            ));
        }
        origin = Some(key);
        if look > 0 {
            if snapshot.sign_in || snapshot.captcha || snapshot.closed {
                return Ok(());
            }
            if let Some(fields) = system.described_now(page).await? {
                form.fields = fields;
            }
        }
        form.fields.retain(|field| !system.answers_later(&field.path));
        let mut fresh = merge(&form.fields, &snapshot, whole);
        fresh.retain(|listed| !system.answers_later(&listed.field.path));
        if fresh.is_empty() {
            fresh = not_showing(page, &form.fields, whole).await?;
        }
        if fresh.is_empty() {
            note_required(&snapshot, whole);
            stop_at_unfamiliar(&snapshot, answers, whole);
            return Ok(());
        }
        let voluntary = |listed: &mut Listed| answers.disclosures.is_empty() && system.is_voluntary(&listed.field.path);
        whole.leave(fresh.extract_if(.., voluntary).map(|listed| listed.field).collect());

        read_options(page, system, &mut snapshot, &mut fresh).await?;
        let mut page_only = HashMap::new();
        let mut fields = Vec::new();
        for listed in fresh {
            if let Some(control) = listed.page_only {
                page_only.insert(listed.field.path.clone(), control);
            }
            fields.push(listed.field);
        }
        if fields.is_empty() {
            continue;
        }
        let step = Form {
            job: form.job.clone(),
            description: form.description.clone(),
            fields,
        };
        let step = apply::fill_form(page, answers, step, &Merged { system, page_only }).await?;
        generic::merge_report(whole, step);
        tokio::time::sleep(LOOK_GAP).await;
    }
    whole.end = End::Stopped("New questions kept appearing. Check the new fields in the tab.".into());
    Ok(())
}

/// Reads the options of the lists that only the page knows, so that an answer is one they offer.
async fn read_options(
    page: &Page,
    system: &impl Describes,
    snapshot: &mut Snapshot,
    fresh: &mut [Listed],
) -> Result<(), FillError> {
    let unsaid: Vec<(usize, String)> = fresh
        .iter()
        .enumerate()
        .filter(|(_, listed)| listed.page_only.is_none() && system.leaves_out_options(&listed.field.path))
        .filter_map(|(at, listed)| Some((at, snapshot.control(&listed.field)?.id.clone())))
        .collect();
    let asked: HashSet<String> = fresh
        .iter()
        .filter_map(|listed| Some(listed.page_only.as_ref()?.id.clone()))
        .chain(unsaid.iter().map(|(_, id)| id.clone()))
        .collect();
    let lists: Vec<&mut ScannedField> = snapshot
        .fields
        .iter_mut()
        .filter(|control| asked.contains(&control.id))
        .collect();
    generic::probe_comboboxes(page, lists).await?;
    for (at, id) in unsaid {
        if let Some(read) = snapshot.fields.iter().find(|read| read.id == id)
            && !read.options.is_empty()
        {
            let question = &mut fresh[at].field.question;
            question.kind = generic::infer_kind(read, question.role);
        }
    }
    for listed in fresh {
        if let Some(control) = &mut listed.page_only
            && let Some(read) = snapshot.fields.iter().find(|read| read.id == control.id)
            && read.options != control.options
        {
            control.options = read.options.clone();
            listed.field.question.kind = generic::infer_kind(control, listed.field.question.role);
        }
    }
    Ok(())
}

/// The described questions the page does not show. One that another answer would bring up is noted
/// as not needed. One that is required, or is on the page after all, is returned to be filled.
async fn not_showing(page: &Page, described: &[Field], whole: &mut Report) -> Result<Vec<Listed>, FillError> {
    let missing: Vec<Field> = described.iter().filter(|field| !lists(whole, field)).cloned().collect();
    if missing.is_empty() {
        return Ok(Vec::new());
    }
    let paths: Vec<String> = missing.iter().map(|field| field.path.clone()).collect();
    let present = page
        .evaluate(&format!(
            r#"(() => {{
                const plain = (name) => name.replace(/\[\]$/, "").replaceAll("_", "-");
                const drawn = new Set([...document.querySelectorAll("[id], [name], [data-field-path]")]
                    .filter((el) => el.getClientRects().length && getComputedStyle(el).visibility !== "hidden")
                    .flatMap((el) => [el.id, el.getAttribute("name"), el.dataset.fieldPath])
                    .filter(Boolean).map(plain));
                return {}.map((path) => drawn.has(plain(path)));
            }})()"#,
            serde_json::to_string(&paths).expect("paths are plain text"),
        ))
        .await
        .map_err(during("looking for the questions the page does not show"))?;
    let present = Vec::<bool>::deserialize(present).map_err(|error| FillError::UnexpectedForm(error.to_string()))?;
    let mut fresh = Vec::new();
    for (field, present) in missing.into_iter().zip(present) {
        if present || field.required {
            fresh.push(Listed { field, page_only: None });
        } else {
            whole.outcomes.push(Outcome {
                path: field.path,
                title: field.question.title.clone(),
                question: Some(field.question),
                required: false,
                result: FieldResult::Left(Unanswered::NotNeeded),
            });
        }
    }
    Ok(fresh)
}

fn lists(report: &Report, field: &Field) -> bool {
    report
        .outcomes
        .iter()
        .any(|outcome| outcome.path == field.path && !field.path.is_empty())
}

/// An answer can make another question required, such as a consent to keep the survey's answers.
fn note_required(snapshot: &Snapshot, whole: &mut Report) {
    let known: Vec<(&str, &str)> = whole
        .outcomes
        .iter()
        .map(|outcome| (outcome.path.as_str(), outcome.title.as_str()))
        .collect();
    for (found, control) in pair(&known, snapshot).into_iter().zip(&snapshot.fields) {
        if let Some(at) = found {
            whole.outcomes[at].required |= control.required;
        }
    }
}

/// Leaves the form to the user when the page asks something Maverick has no way to answer. A user
/// who hands the form back has seen the question.
fn stop_at_unfamiliar(snapshot: &Snapshot, answers: &Answers, whole: &mut Report) {
    if answers.handed_back {
        return;
    }
    let names = unfamiliar(snapshot, whole);
    for one in &snapshot.unfamiliar {
        if names.contains(&one.label) {
            let kind = Kind::Unsupported(one.control.clone());
            whole.outcomes.push(Outcome {
                path: one.id.clone(),
                title: one.label.clone(),
                question: Some(Question {
                    title: one.label.clone(),
                    kind,
                    role: None,
                }),
                required: false,
                result: FieldResult::Left(Unanswered::Unsupported(one.control.clone())),
            });
        }
    }
    if whole.end == End::Page
        && let Some(reason) = unlisted_reason(&names)
    {
        whole.end = End::Stopped(reason);
    }
}

fn unfamiliar(snapshot: &Snapshot, report: &Report) -> Vec<String> {
    snapshot
        .unfamiliar
        .iter()
        .filter(|one| {
            !report
                .outcomes
                .iter()
                .any(|outcome| outcome.path != one.id && same_words(&outcome.title, &one.label))
        })
        .map(|one| one.label.clone())
        .collect()
}

/// The questions on the page that the report says nothing about, by name.
pub(crate) fn unlisted(snapshot: &Snapshot, report: &Report, handed_back: bool) -> Vec<String> {
    let known: Vec<(&str, &str)> = report
        .outcomes
        .iter()
        .map(|outcome| (outcome.path.as_str(), outcome.title.as_str()))
        .collect();
    let found = pair(&known, snapshot);
    let mut names: Vec<String> = found
        .iter()
        .zip(&snapshot.fields)
        .filter(|(one, control)| one.is_none() && !is_elsewhere(control, &found, snapshot))
        .map(|(_, control)| title_of(control))
        .collect();
    if !handed_back {
        names.extend(unfamiliar(snapshot, report));
    }
    names
}

/// What the user reads when the page asks something that is not on the list.
pub(crate) fn unlisted_reason(names: &[String]) -> Option<String> {
    let shown: Vec<String> = names
        .iter()
        .take(3)
        .map(|name| match name.trim() {
            "" => "a question without words".to_owned(),
            name => format!("“{}”", name.chars().take(160).collect::<String>()),
        })
        .collect();
    let more = match names.len().saturating_sub(shown.len()) {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    (!shown.is_empty()).then(|| {
        format!(
            "The form asks something Maverick could not fill: {}{more}. Answer it in the tab.",
            shown.join(", ")
        )
    })
}

fn title_of(control: &ScannedField) -> String {
    if control.label.is_empty() {
        generic::humanize_name(&control.name)
    } else {
        control.label.clone()
    }
}

/// Whether a control belongs to another form than the application does, such as a newsletter's.
fn is_elsewhere(control: &ScannedField, found: &[Option<usize>], snapshot: &Snapshot) -> bool {
    let mut forms = found
        .iter()
        .zip(&snapshot.fields)
        .filter(|(one, _)| one.is_some())
        .map(|(_, known)| &known.form_id)
        .peekable();
    !control.form_id.is_empty() && forms.peek().is_some() && forms.all(|form| form != &control.form_id)
}

/// The questions the page shows and `whole` does not list, in the page's order. A described one keeps its own wording and takes the
/// page's options, and it is required if either side says so.
fn merge(described: &[Field], snapshot: &Snapshot, whole: &Report) -> Vec<Listed> {
    let described: Vec<&Field> = described.iter().filter(|field| !lists(whole, field)).collect();
    let known: Vec<(&str, &str)> = described
        .iter()
        .map(|field| (field.path.as_str(), field.question.title.as_str()))
        .chain(
            whole
                .outcomes
                .iter()
                .map(|outcome| (outcome.path.as_str(), outcome.title.as_str())),
        )
        .collect();
    let pairs = pair(&known, snapshot);
    let page_form = generic::build_form(snapshot, "", "", &HashMap::new());
    let mut taken = HashSet::new();
    let mut listed: Vec<Listed> = Vec::new();
    for ((found, control), seen) in pairs.iter().zip(&snapshot.fields).zip(page_form.fields) {
        let Some(at) = *found else {
            if is_elsewhere(control, &pairs, snapshot) {
                continue;
            }
            listed.push(Listed {
                field: Field {
                    path: stable_path(control, snapshot),
                    ..seen
                },
                page_only: Some(control.clone()),
            });
            continue;
        };
        // One described question can have several controls, such as a month and a year.
        if !taken.insert(at) {
            continue;
        }
        let Some(&field) = described.get(at) else {
            // An earlier look dealt with it.
            continue;
        };
        let mut field = field.clone();
        field.required |= control.required;
        if differs(&field.question.kind, control) {
            field.question.kind = generic::infer_kind(control, field.question.role);
        }
        listed.push(Listed { field, page_only: None });
    }
    name_follow_ups(&mut listed);
    listed
}

/// Whether the page offers other options than the description does.
fn differs(kind: &Kind, control: &ScannedField) -> bool {
    let plain = |options: &mut dyn Iterator<Item = &str>| -> HashSet<String> {
        options
            .map(generic::normalize)
            .filter(|option| !option.is_empty())
            .collect()
    };
    let shown = plain(&mut control.options.iter().map(|option| option.label.as_str()));
    let described = match kind {
        Kind::Choice { options } | Kind::Choices { options } => plain(&mut options.iter().map(String::as_str)),
        Kind::YesNo => plain(&mut ["yes", "no"].into_iter()),
        // The description names a long list, and the page holds all of it.
        Kind::Search => return control.widget == "select" && (1..=MOST_OPTIONS).contains(&control.options.len()),
        _ => return false,
    };
    !shown.is_empty() && shown != described
}

/// The page's own name for a control where it has one, because a scan's name ends with the document.
fn stable_path(control: &ScannedField, snapshot: &Snapshot) -> String {
    control
        .keys
        .iter()
        .find(|key| snapshot.fields.iter().filter(|other| other.keys.contains(key)).count() == 1)
        .unwrap_or(&control.id)
        .clone()
}

/// Tells a question such as "Additional details" apart by the question it follows.
fn name_follow_ups(listed: &mut [Listed]) {
    const BARE: [&str; 6] = [
        "additional details",
        "details",
        "please provide details",
        "explanation",
        "other",
        "if other",
    ];
    for at in 1..listed.len() {
        let title = generic::normalize(listed[at].field.question.title.trim_end_matches(['*', ':', '.', ' ']));
        let before = &listed[at - 1].field.question;
        if BARE.contains(&title.as_str())
            && matches!(before.kind, Kind::YesNo | Kind::Choice { .. } | Kind::Choices { .. })
        {
            let before = answers::own_words(&before.title).to_owned();
            answers::follow(&mut listed[at].field.question.title, &before);
        }
    }
    answers::name_follow_ups(
        listed
            .iter_mut()
            .map(|listed| &mut listed.field.question.title)
            .collect(),
    );
}

fn same_words(one: &str, other: &str) -> bool {
    let plain = |text: &str| generic::normalize(answers::own_words(text).trim_end_matches(['✱', '*', ' ', ':']));
    !one.trim().is_empty() && plain(one) == plain(other)
}

/// For each control on the page, the known question it belongs to: by the name the page gives the
/// control, then by wording that only one of each has. `known` holds each question's path and title.
fn pair(known: &[(&str, &str)], snapshot: &Snapshot) -> Vec<Option<usize>> {
    let plain = |name: &str| name.trim_end_matches("[]").replace('_', "-");
    let paths: Vec<String> = known.iter().map(|(path, _)| plain(path)).collect();
    let controls: Vec<(Vec<String>, &ScannedField)> = snapshot
        .fields
        .iter()
        .map(|control| (control.keys.iter().map(|key| plain(key)).collect(), control))
        .collect();
    let mut found = vec![None; controls.len()];
    let mut used = HashSet::new();
    let own = |at: usize, (_, control): &(Vec<String>, &ScannedField)| {
        !paths[at].is_empty()
            && (known[at].0 == control.id || paths[at] == plain(&control.html_id) || paths[at] == plain(&control.name))
    };
    let keyed =
        |at: usize, (keys, _): &(Vec<String>, &ScannedField)| !paths[at].is_empty() && keys.contains(&paths[at]);
    // Ashby's education history is one field on the page and several in its description.
    let part = |at: usize, (keys, _): &(Vec<String>, &ScannedField)| {
        keys.iter().any(|key| {
            paths[at]
                .strip_prefix(key.as_str())
                .is_some_and(|rest| rest.starts_with('-'))
        })
    };
    let worded = |at: usize, control: &ScannedField| same_words(known[at].1, &control.label);
    for strength in 0..4 {
        for (i, control) in controls.iter().enumerate() {
            if found[i].is_some() {
                continue;
            }
            let at = (0..known.len()).find(|&at| {
                !used.contains(&at)
                    && match strength {
                        0 => own(at, control),
                        1 => keyed(at, control) && worded(at, control.1),
                        2 => keyed(at, control),
                        _ => part(at, control) && worded(at, control.1),
                    }
            });
            if let Some(at) = at {
                used.insert(at);
                found[i] = Some(at);
            }
        }
    }
    for (i, control) in controls.iter().enumerate() {
        if found[i].is_none() {
            // A date is two lists under one wording. A control with a name of its own that no part
            // has, such as "Still Student?", is a question the description leaves out.
            let keys = &control.0;
            let named = keys
                .iter()
                .any(|own| keys.iter().any(|key| own.starts_with(&format!("{key}-"))));
            found[i] = (0..known.len())
                .find(|&at| part(at, control) && worded(at, control.1))
                .or_else(|| (0..known.len()).find(|&at| !named && part(at, control) && !used.contains(&at)))
                .or_else(|| {
                    let date = ["month", "year"].iter().any(|word| same_words(word, &control.1.label));
                    (0..known.len()).rfind(|&at| date && part(at, control))
                });
            used.extend(found[i]);
        }
    }
    for (i, (_, control)) in controls.iter().enumerate() {
        if found[i].is_some() {
            continue;
        }
        let alone = controls
            .iter()
            .enumerate()
            .filter(|(j, (_, other))| found[*j].is_none() && same_words(&other.label, &control.label))
            .count()
            == 1;
        let mut same = (0..known.len()).filter(|&at| !used.contains(&at) && worded(at, control));
        if let (true, Some(at), None) = (alone, same.next(), same.next()) {
            used.insert(at);
            found[i] = Some(at);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn asked(path: &str, title: &str, kind: Kind) -> Field {
        Field {
            path: path.into(),
            required: false,
            held: false,
            question: Question {
                title: title.into(),
                kind,
                role: None,
            },
        }
    }

    fn snapshot(fields: serde_json::Value) -> Snapshot {
        serde_json::from_value(json!({ "fields": fields })).unwrap()
    }

    #[test]
    fn a_school_question_the_description_leaves_out_is_not_taken_for_a_described_part() {
        let known = [("edu_history-school", "School"), ("edu_history-end", "End Date")];
        let page = snapshot(json!([
            {"id":"f1","widget":"combobox","label":"Education History","keys":["edu_history"]},
            {"id":"f2","widget":"select","label":"End Date","keys":["edu_history"]},
            {"id":"f3","widget":"select","label":"End Date","keys":["edu_history"]},
            {"id":"f4","widget":"checkbox","label":"Still Student?","keys":["edu_history","edu_history-current"]},
            {"id":"f5","widget":"select","label":"Country","keys":["edu_history"]},
        ]));
        assert_eq!(pair(&known, &page), [Some(0), Some(1), Some(1), None, None]);
    }

    #[test]
    fn the_list_joins_the_description_and_the_page() {
        let described = [
            asked("race", "Race", Kind::Text),
            asked(
                "q_1[]",
                "Tools",
                Kind::Choices {
                    options: vec!["Rust".into()],
                },
            ),
        ];
        let page = snapshot(json!([
            {"id":"f1","widget":"checkbox_group","label":"Which tools?","name":"q_1[]","keys":["q_1[]"],"required":true,
             "options":[{"label":"Rust"},{"label":"Go"}]},
            {"id":"f2","widget":"radio","label":"Do you drive?","options":[{"label":"Yes"},{"label":"No"}]},
            {"id":"f3","widget":"text","label":"Additional details","keys":["more"]},
        ]));
        let listed = merge(&described, &page, &Report::empty());
        let paths: Vec<_> = listed.iter().map(|one| one.field.path.as_str()).collect();
        assert_eq!(paths, ["q_1[]", "f2", "more"]);
        assert_eq!(listed[0].field.question.title, "Tools");
        assert!(listed[0].field.required);
        assert_eq!(
            listed[0].field.question.kind,
            Kind::Choices {
                options: vec!["Rust".into(), "Go".into()]
            }
        );
        assert!(listed[0].page_only.is_none() && listed[1].page_only.is_some());
        assert_eq!(
            listed[2].field.question.title,
            "Additional details (This follows the question: Do you drive?)"
        );
    }

    #[test]
    fn controls_that_share_a_name_belong_to_one_question_at_most() {
        let page = snapshot(json!([
            {"id":"f1","widget":"text","label":"City","keys":["row"]},
            {"id":"f2","widget":"text","label":"Country","keys":["row"]},
        ]));
        assert_eq!(pair(&[("row", "Country")], &page), [None, Some(0)]);
        let page = snapshot(json!([
            {"id":"f1","widget":"combobox","label":"School","keys":["edu"]},
            {"id":"f2","widget":"select","label":"Month","keys":["edu"]},
            {"id":"f3","widget":"select","label":"Year","keys":["edu"]},
        ]));
        let known = [("edu-school", "School"), ("edu-endDate", "Graduation date")];
        assert_eq!(pair(&known, &page), [Some(0), Some(1), Some(1)]);
    }

    #[test]
    fn a_question_missing_from_the_report_is_named() {
        let page: Snapshot = serde_json::from_value(json!({
            "fields": [{"id":"f1","widget":"text","label":"Name"}, {"id":"f2","widget":"text","label":"Veteran status"}],
            "unfamiliar": [{"id":"u1","label":"Rate yourself","control":"canvas"}],
        }))
        .unwrap();
        let mut report = Report::empty();
        report.leave(vec![asked("name", "Name", Kind::Text)]);
        assert_eq!(unlisted(&page, &report, false), ["Veteran status", "Rate yourself"]);
        assert_eq!(unlisted(&page, &report, true), ["Veteran status"]);
        report.leave(vec![asked("f2", "Veteran status", Kind::Text)]);
        let mut later = page.clone();
        later.fields[1].required = true;
        note_required(&later, &mut report);
        assert!(!report.outcomes[0].required && report.outcomes[1].required);
        stop_at_unfamiliar(&page, &Answers::default(), &mut report);
        assert!(matches!(&report.end, End::Stopped(why) if why.contains("“Rate yourself”")));
    }
}
