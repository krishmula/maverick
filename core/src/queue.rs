//! The apply queue: approved postings, filled several at once, each in its own Chrome tab.

use crate::answers::{Given, Question};
use crate::apply::{End, FieldResult, Report, Sent, Source, System};
use crate::bridge::Tab;
use crate::jobs::{ActivityKind, Failure};

/// How many forms fill at once unless the user picks another number.
pub const DEFAULT_PARALLEL: usize = 3;
pub const MOST_PARALLEL: usize = 8;

/// Where one queued application is.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// Waiting for a free slot.
    Queued,
    /// Opening a tab and loading the form.
    Opening,
    /// Answering the form.
    Filling,
    /// Nothing in the form was left for the user, and Maverick pressed Submit.
    Submitting,
    /// The tab waits on the user: required fields left, a sign-in wall, an email to verify,
    /// or a system Maverick cannot fill. The text says which.
    NeedsYou(String),
    /// Every required field is answered. The user reviews and clicks Submit.
    Ready,
    /// The application system confirmed a submission.
    Applied,
    /// Maverick could not apply. The text says why.
    Failed(Failure, String),
}

impl Step {
    /// True while the run holds one of the parallel slots.
    pub fn is_running(&self) -> bool {
        matches!(self, Self::Opening | Self::Filling | Self::Submitting)
    }

    /// The short word a list row shows.
    pub fn word(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Opening => "opening",
            Self::Filling => "filling",
            Self::Submitting => "submitting",
            Self::NeedsYou(_) => "needs you",
            Self::Ready => "ready to submit",
            Self::Applied => "applied",
            Self::Failed(..) => "failed",
        }
    }
}

/// Where a finished fill leaves a run. `sent` says what a press of Submit led to, when Maverick
/// pressed it.
pub fn after_fill(report: &Report, sent: Option<&Sent>) -> Step {
    match sent {
        // The step turns to `Applied` once the application is recorded.
        Some(Sent::Confirmed) => return Step::Submitting,
        Some(Sent::Unconfirmed(why)) => return Step::NeedsYou(why.clone()),
        None => {}
    }
    match &report.end {
        // The form's own checks let every page through.
        End::Review => return report.held_for_the_user().map_or(Step::Ready, Step::NeedsYou),
        End::Sent => return Step::Submitting,
        End::MaybeSent(why) => return Step::NeedsYou(why.clone()),
        End::Stopped(why) => {
            return Step::NeedsYou(match report.without_the_model() {
                Some(away) => format!("{why} {away}"),
                None => why.clone(),
            });
        }
        End::Page => {}
    }
    // The count of open fields alone would read as if the user had no answer to them.
    if let Some(away) = report.without_the_model() {
        return Step::NeedsYou(away);
    }
    match report.outcomes.iter().filter(|outcome| outcome.is_open()).count() {
        0 => report.held_for_the_user().map_or(Step::Ready, Step::NeedsYou),
        1 => Step::NeedsYou("1 required field needs your answer.".into()),
        open => Step::NeedsYou(format!("{open} required fields need your answer.")),
    }
}

/// What a run reaching `step` adds to the activity log. A step on the way, such as opening
/// the tab, adds nothing, and a recorded submit is logged where it is recorded.
pub fn logged(step: &Step, report: Option<&Report>) -> Option<(ActivityKind, String)> {
    match step {
        Step::Queued | Step::Opening | Step::Applied => None,
        Step::Filling => Some((ActivityKind::Opened, "Opened the form in a background tab.".into())),
        Step::Submitting => Some((
            ActivityKind::Submitted,
            "Nothing was left for you, so Maverick pressed Submit.".into(),
        )),
        Step::NeedsYou(why) => Some((ActivityKind::Waits, why.clone())),
        Step::Ready => Some((ActivityKind::Waits, ready(report))),
        Step::Failed(_, why) => Some((ActivityKind::Failed, why.clone())),
    }
}

/// The activity log's entry for a filled form: one sentence with the counts, and one line per
/// field on how it was answered.
pub(crate) fn filled(report: &Report) -> (String, String) {
    let count =
        |holds: fn(&FieldResult) -> bool| report.outcomes.iter().filter(|outcome| holds(&outcome.result)).count();
    let parts = [
        (
            count(|result| {
                matches!(
                    result,
                    FieldResult::Filled {
                        by: Source::StandardAnswer,
                        ..
                    }
                )
            }),
            "from your answers",
        ),
        (
            count(|result| {
                matches!(
                    result,
                    FieldResult::Filled {
                        by: Source::Model { .. },
                        ..
                    }
                )
            }),
            "from the model",
        ),
        (
            count(|result| {
                matches!(
                    result,
                    FieldResult::Filled {
                        by: Source::Draft { .. },
                        ..
                    }
                )
            }),
            "drafted",
        ),
        (count(|result| matches!(result, FieldResult::Left(_))), "left for you"),
        (
            count(|result| matches!(result, FieldResult::Failed(_))),
            "could not be entered",
        ),
    ];
    let said: Vec<String> = parts
        .iter()
        .filter(|(number, _)| *number > 0)
        .map(|(number, how)| format!("{number} {how}"))
        .collect();
    let fields = report.outcomes.len();
    let what = match said.is_empty() {
        true => "Filled the form. It had no fields Maverick could read.".to_owned(),
        false => format!(
            "Filled the form's {fields} {}: {}.",
            if fields == 1 { "field" } else { "fields" },
            said.join(", ")
        ),
    };
    let detail = report
        .outcomes
        .iter()
        .map(|outcome| {
            let title = outcome.title.lines().next().unwrap_or_default().trim();
            let how = match &outcome.result {
                FieldResult::Filled {
                    shown,
                    by: Source::StandardAnswer,
                } => format!("{}, from your answers", short(shown)),
                FieldResult::Filled {
                    shown,
                    by: Source::Model { basis },
                } => {
                    format!("{}, from the model, based on: {}", short(shown), short(basis))
                }
                FieldResult::Filled {
                    by: Source::Draft { .. },
                    ..
                } => "drafted by the model".to_owned(),
                FieldResult::Left(why) if outcome.required => format!("left for you (required): {why}"),
                FieldResult::Left(why) => format!("left for you: {why}"),
                FieldResult::Failed(why) => format!("could not be entered: {why}"),
            };
            let first = report
                .first_try_failures
                .iter()
                .find(|first| first.title == outcome.title);
            match (first, &outcome.result) {
                (Some(first), result) if !matches!(result, FieldResult::Failed(_)) => {
                    format!("{title}: {how}. The first try failed: {}", short(&first.problem))
                }
                _ => format!("{title}: {how}"),
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    (what, detail)
}

/// The start of a long text, on one line.
fn short(text: &str) -> String {
    const MOST: usize = 90;
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(MOST) {
        Some((cut, _)) => format!("{}...", &line[..cut]),
        None => line,
    }
}

/// What a form that is ready for the user's Submit still asks of the user.
pub fn ready(report: Option<&Report>) -> String {
    match report.and_then(Report::held_for_the_user) {
        Some(why) => format!("Every required field is answered. {why} Review it and click Submit."),
        None => "Every required field is answered. Review it and click Submit.".to_owned(),
    }
}

/// The questions a form waits for, when the user can answer all of them from a notification.
#[derive(Clone, Debug, PartialEq)]
pub struct Asked {
    /// Not answered yet. The first one is the one Maverick asks now.
    pub open: Vec<Question>,
    pub given: Vec<Given>,
    /// Why the last answer did not fit.
    pub problem: Option<String>,
}

/// One approved posting in the queue.
#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    /// Set only if Auto-apply covered this company when the posting was approved.
    pub auto_company: Option<String>,
    pub title: String,
    /// The posting's own address, or the link it was found by when Maverick cannot fill it.
    pub address: String,
    pub step: Step,
    /// The tab the run opened, once it has one.
    pub tab: Option<Tab>,
    pub report: Option<Report>,
    /// Can be reconstructed after the tab or Maverick closed.
    pub recoverable: bool,
    /// Set while the form waits for nothing but short answers.
    pub asked: Option<Asked>,
    /// Every answer the user gave away from the form, so a later fill enters them again.
    pub given: Vec<Given>,
    /// The system whose form the fill ended on. A company page can hand off to one, such as Greenhouse.
    pub system: Option<System>,
}

impl Run {
    pub fn can_finish(&self) -> bool {
        self.tab.is_some()
            && matches!(self.step, Step::Ready | Step::NeedsYou(_))
            && !(self.system() == Some(System::Eightfold)
                && self
                    .report
                    .as_ref()
                    .is_some_and(|report| matches!(report.end, End::MaybeSent(_))))
    }

    /// The question Maverick asks now.
    pub fn question(&self) -> Option<&Question> {
        self.asked
            .as_ref()
            .filter(|_| matches!(self.step, Step::NeedsYou(_)))?
            .open
            .first()
    }

    /// The system that can press this form's Submit.
    pub fn system(&self) -> Option<System> {
        self.system.or_else(|| System::of(&self.address))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Queue {
    runs: Vec<Run>,
    parallel: usize,
    /// The most tabs open at once, as `Limits::open_tabs` says.
    open_tabs: usize,
}

impl Queue {
    pub fn new(parallel: usize, open_tabs: usize) -> Self {
        Self {
            runs: Vec::new(),
            parallel: parallel.clamp(1, MOST_PARALLEL),
            open_tabs,
        }
    }

    pub fn set_open_tabs(&mut self, open_tabs: usize) {
        self.open_tabs = open_tabs;
    }

    pub fn parallel(&self) -> usize {
        self.parallel
    }

    pub fn set_parallel(&mut self, parallel: usize) {
        self.parallel = parallel.clamp(1, MOST_PARALLEL);
    }

    /// Adds a posting at the end. A posting already in the queue stays where it is,
    /// unless its last run failed, in which case it waits for another try.
    pub fn add(&mut self, title: String, address: String) {
        match self.runs.iter_mut().find(|run| run.address == address) {
            Some(run) if matches!(run.step, Step::Failed(..)) => {
                run.step = Step::Queued;
                run.report = None;
                run.asked = None;
            }
            Some(_) => {}
            None => self.runs.push(Run {
                auto_company: None,
                title,
                address,
                step: Step::Queued,
                tab: None,
                report: None,
                recoverable: false,
                asked: None,
                given: Vec::new(),
                system: None,
            }),
        }
    }

    /// Takes in a run that was under way before Maverick restarted, unless the posting is in
    /// the queue already. Returns whether it was taken in.
    pub fn adopt(&mut self, run: Run) -> bool {
        if self.get(&run.address).is_some() {
            return false;
        }
        self.runs.push(run);
        true
    }

    /// Takes a posting out while it still waits. One that started stays, since its tab is open.
    pub fn withdraw(&mut self, address: &str) {
        self.runs
            .retain(|run| !(run.address == address && run.step == Step::Queued));
    }

    pub fn skip(&mut self, address: &str) {
        self.runs.retain(|run| run.address != address || run.step.is_running());
    }

    /// How many forms could open now.
    fn free(&self) -> usize {
        self.parallel.min(self.open_tabs).saturating_sub(self.running())
    }

    /// How many more postings could start right away, past those already in line.
    pub fn room(&self) -> usize {
        let in_line = self.runs.iter().filter(|run| run.step == Step::Queued).count();
        self.free().saturating_sub(in_line)
    }

    /// Start as many fills as the active limits allow. Needs You uses no slot.
    pub fn start_next(&mut self) -> Vec<String> {
        let mut free = self.free();
        let mut started = Vec::new();
        for run in &mut self.runs {
            if free == 0 {
                break;
            }
            if run.step == Step::Queued {
                run.step = Step::Opening;
                started.push(run.address.clone());
                free -= 1;
            }
        }
        started
    }

    pub fn waiting_on_you(&self) -> usize {
        self.runs
            .iter()
            .filter(|run| matches!(run.step, Step::Ready | Step::NeedsYou(_)))
            .count()
    }

    pub fn running(&self) -> usize {
        self.runs.iter().filter(|run| run.step.is_running()).count()
    }

    pub fn get(&self, address: &str) -> Option<&Run> {
        self.runs.iter().find(|run| run.address == address)
    }

    pub fn get_mut(&mut self, address: &str) -> Option<&mut Run> {
        self.runs.iter_mut().find(|run| run.address == address)
    }

    pub fn runs(&self) -> &[Run] {
        &self.runs
    }
}

#[cfg(test)]
mod tests {
    use crate::answers::Unanswered;
    use crate::apply::{FieldResult, Outcome, Source};

    use super::*;

    fn after_fill_alone(report: &Report) -> Step {
        after_fill(report, None)
    }

    /// The open fields alone would read as if the user had no saved answer to them.
    #[test]
    fn a_form_filled_without_the_model_says_so() {
        for end in [
            End::Page,
            End::Stopped("Workday did not take \"My Information\".".into()),
        ] {
            let report = Report {
                outcomes: vec![Outcome {
                    path: String::new(),
                    title: "Will you need sponsorship?".into(),
                    question: None,
                    required: true,
                    result: FieldResult::Left(Unanswered::NoRule),
                }],
                model_problem: Some("You've hit your 5-hour limit".into()),
                first_try_failures: Vec::new(),
                note: None,
                end,
            };
            let Step::NeedsYou(why) = after_fill_alone(&report) else {
                panic!("the form waits");
            };
            assert!(
                why.contains("5-hour limit") && why.contains("Let Maverick finish"),
                "{why}"
            );
        }
    }

    #[test]
    fn a_company_page_that_led_to_greenhouse_is_submitted_as_greenhouse() {
        let mut queue = Queue::new(1, 8);
        let address = "https://careers.example.com/jobs/42";
        queue.add("Engineer at Example Co".into(), address.into());
        assert_eq!(queue.get(address).unwrap().system(), Some(System::Generic));
        queue.get_mut(address).unwrap().system = Some(System::Greenhouse);
        assert_eq!(queue.get(address).unwrap().system(), Some(System::Greenhouse));
    }

    #[test]
    fn a_press_of_submit_decides_the_step_whatever_the_report_says() {
        let report = Report {
            outcomes: Vec::new(),
            model_problem: None,
            first_try_failures: Vec::new(),
            note: None,
            end: End::Page,
        };
        assert_eq!(after_fill(&report, Some(&Sent::Confirmed)), Step::Submitting);
        assert_eq!(
            after_fill(&report, Some(&Sent::Unconfirmed("Greenhouse asks for a code.".into()))),
            Step::NeedsYou("Greenhouse asks for a code.".into())
        );
    }

    #[test]
    fn the_queue_starts_no_more_runs_than_the_parallel_limit() {
        let mut queue = Queue::new(2, 8);
        for id in ["a", "b", "c", "d"] {
            queue.add(format!("Job {id}"), id.into());
        }
        queue.add("Job a again".into(), "a".into());
        assert_eq!(queue.runs().len(), 4);

        assert_eq!(queue.start_next(), ["a", "b"]);
        assert!(queue.start_next().is_empty());
        queue.get_mut("a").unwrap().step = Step::Filling;
        assert!(queue.start_next().is_empty());

        queue.get_mut("b").unwrap().step = Step::Failed(Failure::Failed, "the page did not load".into());
        assert_eq!(queue.start_next(), ["c"]);

        queue.withdraw("d");
        queue.withdraw("a");
        let left: Vec<&str> = queue.runs().iter().map(|run| run.address.as_str()).collect();
        assert_eq!(left, ["a", "b", "c"]);

        // A failed run goes back in line when the posting is approved again.
        queue.set_parallel(3);
        queue.add("Job b".into(), "b".into());
        assert_eq!(queue.start_next(), ["b"]);
        queue.set_parallel(0);
        assert_eq!(queue.parallel(), 1);
    }

    #[test]
    fn waiting_forms_never_hold_up_the_queue() {
        let mut queue = Queue::new(3, 8);
        for id in 0..50 {
            queue.add(format!("Job {id}"), id.to_string());
        }
        for id in 0..50 {
            queue.start_next();
            assert_eq!(queue.running(), 3.min(50 - id));
            let run = queue.get_mut(&id.to_string()).unwrap();
            assert_eq!(run.step, Step::Opening);
            run.step = if id % 2 == 0 {
                Step::Ready
            } else {
                Step::NeedsYou("Sign in".into())
            };
        }
        assert_eq!(queue.running(), 0);
        assert_eq!(queue.room(), 3);
        assert_eq!(queue.waiting_on_you(), 50);
    }

    #[test]
    fn a_form_of_several_pages_is_ready_only_at_its_last_page() {
        let left = Outcome {
            path: String::new(),
            title: "Country".into(),
            question: None,
            required: true,
            result: FieldResult::Left(Unanswered::Held),
        };
        let report = |end| Report {
            outcomes: vec![left.clone()],
            model_problem: None,
            first_try_failures: Vec::new(),
            note: None,
            end,
        };
        // An answer the form held already leaves nothing for the user to do.
        assert_eq!(after_fill_alone(&report(End::Page)), Step::Ready);
        assert_eq!(after_fill_alone(&report(End::Review)), Step::Ready);
        // A press on the way sent the application, so it goes on to be recorded.
        assert_eq!(after_fill_alone(&report(End::Sent)), Step::Submitting);
        assert_eq!(
            after_fill_alone(&report(End::Stopped("Workday did not take My Experience.".into()))),
            Step::NeedsYou("Workday did not take My Experience.".into())
        );
    }

    #[test]
    fn a_fill_with_required_fields_left_needs_the_user() {
        let outcome = |required: bool, result: FieldResult| Outcome {
            path: String::new(),
            title: "Field".into(),
            question: None,
            required,
            result,
        };
        let filled = || FieldResult::Filled {
            shown: "Ada".into(),
            by: Source::StandardAnswer,
        };
        let left = || FieldResult::Left(Unanswered::NoRule);
        let report = |outcomes| Report {
            outcomes,
            model_problem: None,
            first_try_failures: Vec::new(),
            note: None,
            end: crate::apply::End::Page,
        };
        assert_eq!(
            after_fill_alone(&report(vec![outcome(true, filled()), outcome(false, left())])),
            Step::Ready
        );
        assert_eq!(
            after_fill_alone(&report(vec![
                outcome(true, left()),
                outcome(true, FieldResult::Failed("the field stayed empty".into())),
            ])),
            Step::NeedsYou("2 required fields need your answer.".into())
        );
    }
}
