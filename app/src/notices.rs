//! Decides what to tell the user about the queue: which notifications show, which one rings, and
//! when one goes away. It holds no macOS code. `notify` shows what it asks for.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use maverick_core::answers::{Kind, Question};

use maverick_core::queue::{Run, Step};

/// The least time between two waiting forms that ring. The forms between them show silently.
const RING_GAP: Duration = Duration::from_secs(5 * 60);
/// How long a form waits before its one reminder. Forms left for an hour were never finished.
const REMIND_AFTER: Duration = Duration::from_secs(45 * 60);
/// How long the queue rests before a run counts as over.
const REST: Duration = Duration::from_secs(60);

/// Where a click on a notification goes.
#[derive(Clone, Debug, PartialEq)]
pub enum Opens {
    /// The posting's form in Chrome, or the posting in the Jobs tab once no tab holds it.
    Form(String),
    Jobs,
    Posts,
    Settings,
}

/// What the user can do in the notification itself.
#[derive(Clone, Debug, PartialEq)]
pub enum Offer {
    /// Press Submit on a form that is ready.
    Submit,
    /// Pick one answer to `question`, each on its own button.
    Choose { question: String, answers: Vec<String> },
    /// Type the answer to `question`.
    Type { question: String, hint: &'static str },
}

/// What one notification says.
#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    /// A later notice with the same name replaces this one.
    pub name: String,
    pub title: String,
    pub body: String,
    /// Whether it makes a sound. Only what waits on the user does.
    pub rings: bool,
    pub opens: Opens,
    pub offer: Option<Offer>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    Show(Notice),
    /// Takes the notice with this name off the screen and out of Notification Center.
    Clear(String),
}

/// A form that waits on the user.
struct Waiting {
    since: Instant,
    /// What its notice says, so that a new reason shows and the same one does not show again.
    said: Ask,
    reminded: bool,
}

/// The parts of a waiting form's notice that depend on what it waits for.
#[derive(Clone, PartialEq)]
struct Ask {
    heading: &'static str,
    body: String,
    offer: Option<Offer>,
}

/// How a posting's application ended without the user.
enum Ended {
    Applied(String),
    Failed(String, String),
}

/// What the user was told about the queue so far.
#[derive(Default)]
pub struct Notices {
    waiting: HashMap<String, Waiting>,
    /// The step each posting was last seen at.
    steps: HashMap<String, Step>,
    /// What ended since the last summary.
    ended: Vec<Ended>,
    last_ring: Option<Instant>,
    /// Since when nothing is being filled.
    resting: Option<Instant>,
    summaries: u64,
}

const REMINDER: &str = "reminder";

fn form_name(address: &str) -> String {
    format!("form {address}")
}

/// The most answers that go on buttons, and the longest one that fits on a button.
const MOST_BUTTONS: usize = 4;
const LONGEST_BUTTON: usize = 40;
/// The most options a notice lists. A longer list is easier to read in the form.
const MOST_LISTED: usize = 9;

/// What a run that waits on the user asks for.
fn asks(run: &Run) -> Option<Ask> {
    // An application whose tab is gone waits in Needs You until the user opens it again.
    if run.recoverable && run.tab.is_none() {
        return None;
    }
    match &run.step {
        Step::Ready => Some(Ask {
            heading: "Ready to submit",
            body: "Every required field is answered. Click to review it, or submit it from here.".to_owned(),
            offer: Some(Offer::Submit),
        }),
        Step::NeedsYou(why) => Some(match run.question() {
            Some(question) => asked(run, question),
            None => Ask {
                heading: "Needs you",
                body: why.clone(),
                offer: None,
            },
        }),
        _ => None,
    }
}

fn asked(run: &Run, question: &Question) -> Ask {
    let asked = run.asked.as_ref();
    let (given, open) = asked.map_or((0, 1), |asked| (asked.given.len(), asked.open.len()));
    let mut lines: Vec<String> = asked.and_then(|asked| asked.problem.clone()).into_iter().collect();
    lines.push(match given + open {
        1 => question.title.clone(),
        all => format!("{} of {all}: {}", given + 1, question.title),
    });
    let title = question.title.clone();
    let typed = |hint| Offer::Type {
        question: title.clone(),
        hint,
    };
    let offer = match &question.kind {
        Kind::YesNo => Offer::Choose {
            question: title.clone(),
            answers: vec!["Yes".to_owned(), "No".to_owned()],
        },
        Kind::Choice { options }
            if options.len() <= MOST_BUTTONS
                && options.iter().all(|option| option.chars().count() <= LONGEST_BUTTON) =>
        {
            Offer::Choose {
                question: title.clone(),
                answers: options.clone(),
            }
        }
        Kind::Choice { options } if options.len() <= MOST_LISTED => {
            lines.extend(
                options
                    .iter()
                    .enumerate()
                    .map(|(at, option)| format!("{}. {option}", at + 1)),
            );
            typed("The number of an answer")
        }
        Kind::Choice { options } => {
            lines.push(format!(
                "The form lists {} answers. Type the start of one.",
                options.len()
            ));
            typed("The start of an answer")
        }
        Kind::Date => typed("2027-01-31"),
        _ => typed("Your answer"),
    };
    Ask {
        heading: "Needs you",
        body: lines.join("\n"),
        offer: Some(offer),
    }
}

impl Notices {
    /// Compares the queue with what the user was told, and returns what to change.
    pub fn follow(&mut self, runs: &[Run], now: Instant) -> Vec<Change> {
        let mut changes = Vec::new();
        for run in runs {
            let ask = asks(run);
            let before = self.steps.insert(run.address.clone(), run.step.clone());
            // The user knows how a form they finished or closed themselves ended.
            let by_the_user = matches!(before, Some(Step::Ready | Step::NeedsYou(_)));
            if before.as_ref() != Some(&run.step) && !by_the_user {
                let ended = match &run.step {
                    Step::Applied => Some(Ended::Applied(run.title.clone())),
                    Step::Failed(_, why) => Some(Ended::Failed(run.title.clone(), why.clone())),
                    _ => None,
                };
                if ended.is_some() {
                    self.ended.extend(ended);
                    self.resting = None;
                }
            }
            match ask {
                Some(ask) => self.ask(run, ask, now, &mut changes),
                None => {
                    if self.waiting.remove(&run.address).is_some() {
                        changes.push(Change::Clear(form_name(&run.address)));
                        if !self.waiting.values().any(|waiting| waiting.reminded) {
                            changes.push(Change::Clear(REMINDER.to_owned()));
                        }
                    }
                }
            }
        }
        changes.extend(self.remind(runs, now).map(Change::Show));
        changes.extend(self.sum_up(runs, now).map(Change::Show));
        changes
    }

    fn ask(&mut self, run: &Run, said: Ask, now: Instant, changes: &mut Vec<Change>) {
        let known = self.waiting.get_mut(&run.address);
        if known.as_ref().is_some_and(|waiting| waiting.said == said) {
            return;
        }
        // The next question comes right after the user answered one, so it needs no sound.
        let rings = known.is_none()
            && self
                .last_ring
                .is_none_or(|last| now.saturating_duration_since(last) >= RING_GAP);
        if rings {
            self.last_ring = Some(now);
        }
        changes.push(Change::Show(Notice {
            name: form_name(&run.address),
            title: format!("{}: {}", said.heading, run.title),
            body: said.body.clone(),
            rings,
            opens: Opens::Form(run.address.clone()),
            offer: said.offer.clone(),
        }));
        match known {
            Some(waiting) => waiting.said = said,
            None => {
                self.waiting.insert(
                    run.address.clone(),
                    Waiting {
                        since: now,
                        said,
                        reminded: false,
                    },
                );
            }
        }
    }

    /// One notice for all the forms that have waited long enough, once for each form.
    fn remind(&mut self, runs: &[Run], now: Instant) -> Option<Notice> {
        let late = |waiting: &Waiting| now.saturating_duration_since(waiting.since) >= REMIND_AFTER;
        if !self.waiting.values().any(|waiting| late(waiting) && !waiting.reminded) {
            return None;
        }
        for waiting in self.waiting.values_mut().filter(|waiting| late(waiting)) {
            waiting.reminded = true;
        }
        let late: Vec<&Run> = runs
            .iter()
            .filter(|run| self.waiting.get(&run.address).is_some_and(|waiting| waiting.reminded))
            .collect();
        let (title, body, opens, offer) = match late.as_slice() {
            [run] => {
                let ask = asks(run)?;
                (
                    format!("Still waits on you: {}", run.title),
                    ask.body,
                    Opens::Form(run.address.clone()),
                    ask.offer,
                )
            }
            runs => (
                format!("{} forms still wait on you", runs.len()),
                runs.iter().map(|run| run.title.as_str()).collect::<Vec<_>>().join("\n"),
                Opens::Jobs,
                None,
            ),
        };
        self.last_ring = Some(now);
        Some(Notice {
            name: REMINDER.to_owned(),
            title,
            body,
            rings: true,
            opens,
            offer,
        })
    }

    /// What Maverick got done, once the queue has rested. Nothing when only the user's forms are left.
    fn sum_up(&mut self, runs: &[Run], now: Instant) -> Option<Notice> {
        if runs.iter().any(|run| run.step.is_running()) {
            self.resting = None;
            return None;
        }
        let since = *self.resting.get_or_insert(now);
        if self.ended.is_empty() || now.saturating_duration_since(since) < REST {
            return None;
        }
        let ended = std::mem::take(&mut self.ended);
        let queued = runs.iter().filter(|run| run.step == Step::Queued).count();
        let (title, mut body) = match (ended.as_slice(), self.waiting.len()) {
            ([Ended::Applied(title)], 0) => (
                format!("Applied: {title}"),
                "The application system confirmed it.".to_owned(),
            ),
            ([Ended::Failed(title, why)], 0) => {
                (format!("Not applied: {title}"), format!("Nothing was submitted. {why}"))
            }
            (ended, waiting) => {
                let applied: Vec<&str> = ended
                    .iter()
                    .filter_map(|ended| match ended {
                        Ended::Applied(title) => Some(title.as_str()),
                        Ended::Failed(..) => None,
                    })
                    .collect();
                let failed = ended.len() - applied.len();
                let mut parts = Vec::new();
                if !applied.is_empty() {
                    parts.push(format!("{} applied", applied.len()));
                }
                if waiting > 0 {
                    parts.push(format!("{waiting} {} you", if waiting == 1 { "needs" } else { "need" }));
                }
                if failed > 0 {
                    parts.push(format!("{failed} in Errors"));
                }
                (parts.join(", "), applied.join("\n"))
            }
        };
        if queued > 0 && !self.waiting.is_empty() {
            let postings = if queued == 1 { "posting waits" } else { "postings wait" };
            body = format!("{queued} more {postings} until you finish an open form.\n{body}");
        }
        self.summaries += 1;
        Some(Notice {
            name: format!("summary {}", self.summaries),
            title,
            body: body.trim_end().to_owned(),
            rings: false,
            opens: Opens::Jobs,
            offer: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use maverick_core::jobs::Failure;

    use super::*;

    fn run(name: &str, step: Step) -> Run {
        Run {
            auto_company: None,
            title: name.to_owned(),
            address: format!("https://jobs.example.com/{name}"),
            step,
            tab: None,
            report: None,
            asked: None,
            given: Vec::new(),
            system: None,
            recoverable: false,
        }
    }

    fn needs(why: &str) -> Step {
        Step::NeedsYou(why.to_owned())
    }

    fn shown(changes: Vec<Change>) -> Vec<(String, bool)> {
        changes
            .into_iter()
            .filter_map(|change| match change {
                Change::Show(notice) => Some((notice.title, notice.rings)),
                Change::Clear(_) => None,
            })
            .collect()
    }

    const MINUTE: Duration = Duration::from_secs(60);

    #[test]
    fn a_waiting_form_shows_once_and_clears_when_it_moves_on() {
        let (mut notices, start) = (Notices::default(), Instant::now());
        let waits = [run("A", needs("1 required field needs your answer."))];
        let first = notices.follow(&waits, start);
        assert_eq!(
            first,
            [Change::Show(Notice {
                name: "form https://jobs.example.com/A".into(),
                title: "Needs you: A".into(),
                body: "1 required field needs your answer.".into(),
                rings: true,
                opens: Opens::Form("https://jobs.example.com/A".into()),
                offer: None,
            })]
        );
        assert_eq!(notices.follow(&waits, start + MINUTE), []);
        let moved = notices.follow(&[run("A", Step::Submitting)], start + MINUTE);
        assert!(moved.contains(&Change::Clear("form https://jobs.example.com/A".into())));
    }

    #[test]
    fn an_application_whose_tab_is_gone_shows_nothing() {
        let (mut notices, start) = (Notices::default(), Instant::now());
        let mut waits = [run("A", needs("a"))];
        notices.follow(&waits, start);
        waits[0].recoverable = true;
        waits[0].step = needs("Open the application to restore your answers.");
        let closed = notices.follow(&waits, start + MINUTE);
        assert!(closed.contains(&Change::Clear("form https://jobs.example.com/A".into())));
        assert_eq!(shown(notices.follow(&waits, start + 60 * MINUTE)), []);
        // Saved applications come back after a restart without a notice each.
        assert_eq!(Notices::default().follow(&waits, start), []);
    }

    #[test]
    fn a_burst_of_waiting_forms_rings_once() {
        let (mut notices, start) = (Notices::default(), Instant::now());
        let mut runs = vec![run("A", needs("a")), run("B", Step::Ready)];
        assert_eq!(
            shown(notices.follow(&runs, start)),
            [("Needs you: A".into(), true), ("Ready to submit: B".into(), false)]
        );
        runs.push(run("C", needs("c")));
        assert_eq!(
            shown(notices.follow(&runs, start + 6 * MINUTE)),
            [("Needs you: C".into(), true)]
        );
    }

    #[test]
    fn forms_left_waiting_get_one_reminder_together() {
        let (mut notices, start) = (Notices::default(), Instant::now());
        let runs = [run("A", needs("a")), run("B", needs("b"))];
        notices.follow(&runs, start);
        assert_eq!(notices.follow(&runs, start + 44 * MINUTE), []);
        assert_eq!(
            shown(notices.follow(&runs, start + 45 * MINUTE)),
            [("2 forms still wait on you".into(), true)]
        );
        assert_eq!(notices.follow(&runs, start + 300 * MINUTE), []);
        let one_done = notices.follow(&[run("A", Step::Applied), run("B", needs("b"))], start + 301 * MINUTE);
        assert!(!one_done.contains(&Change::Clear("reminder".into())));
        let both_done = notices.follow(
            &[run("A", Step::Applied), run("B", Step::Applied)],
            start + 302 * MINUTE,
        );
        assert!(both_done.contains(&Change::Clear("reminder".into())));
    }

    #[test]
    fn a_run_ends_in_one_silent_summary() {
        let (mut notices, start) = (Notices::default(), Instant::now());
        let failed = || Step::Failed(Failure::Closed, "this posting is closed".into());
        assert_eq!(
            notices.follow(&[run("A", Step::Filling), run("B", Step::Filling)], start),
            []
        );
        let done = [
            run("A", Step::Applied),
            run("B", Step::Applied),
            run("C", failed()),
            run("D", needs("d")),
            run("E", Step::Queued),
        ];
        assert_eq!(shown(notices.follow(&done, start)), [("Needs you: D".into(), true)]);
        let Some(Change::Show(summary)) = notices.follow(&done, start + MINUTE).pop() else {
            panic!("the run is summed up")
        };
        assert_eq!(summary.title, "2 applied, 1 needs you, 1 in Errors");
        assert_eq!(
            summary.body,
            "1 more posting waits until you finish an open form.\nA\nB"
        );
        assert!(!summary.rings);
        assert_eq!(notices.follow(&done, start + 2 * MINUTE), []);
    }

    #[test]
    fn one_application_is_named_and_a_form_still_filling_holds_the_summary() {
        let (mut notices, start) = (Notices::default(), Instant::now());
        let filling = [run("A", Step::Applied), run("B", Step::Filling)];
        notices.follow(&filling, start);
        assert_eq!(notices.follow(&filling, start + 5 * MINUTE), []);
        let failed = [
            run("A", Step::Applied),
            run("B", Step::Failed(Failure::Failed, "x".into())),
        ];
        notices.follow(&failed, start + 6 * MINUTE);
        assert_eq!(
            shown(notices.follow(&failed, start + 7 * MINUTE)),
            [("1 applied, 1 in Errors".into(), false)]
        );
        let again = [run("C", Step::Applied)];
        notices.follow(&again, start + 8 * MINUTE);
        assert_eq!(
            shown(notices.follow(&again, start + 9 * MINUTE)),
            [("Applied: C".into(), false)]
        );
    }

    #[test]
    fn what_the_user_did_themselves_is_not_reported_back() {
        let (mut notices, start) = (Notices::default(), Instant::now());
        notices.follow(&[run("A", Step::Ready), run("B", needs("b"))], start);
        let done = [
            run("A", Step::Applied),
            run("B", Step::Failed(Failure::Failed, "The tab closed.".into())),
        ];
        notices.follow(&done, start + MINUTE);
        assert_eq!(notices.follow(&done, start + 3 * MINUTE), []);
    }

    fn asking(kinds: &[(&str, Kind)]) -> Run {
        let mut run = run("A", needs("required fields need your answer."));
        run.asked = Some(maverick_core::queue::Asked {
            open: kinds
                .iter()
                .map(|(title, kind)| Question {
                    title: (*title).to_owned(),
                    kind: kind.clone(),
                    role: None,
                })
                .collect(),
            given: Vec::new(),
            problem: None,
        });
        run
    }

    fn only(changes: Vec<Change>) -> Notice {
        match changes.as_slice() {
            [Change::Show(notice)] => notice.clone(),
            changes => panic!("one notice was due, not {changes:?}"),
        }
    }

    #[test]
    fn a_question_is_asked_in_the_notice_and_the_next_one_follows_silently() {
        let (mut notices, start) = (Notices::default(), Instant::now());
        let mut run = asking(&[("Own a car?", Kind::YesNo), ("Desired pay", Kind::Text)]);
        let first = only(notices.follow(std::slice::from_ref(&run), start));
        assert_eq!((first.body.as_str(), first.rings), ("1 of 2: Own a car?", true));
        assert_eq!(
            first.offer,
            Some(Offer::Choose {
                question: "Own a car?".into(),
                answers: vec!["Yes".into(), "No".into()]
            })
        );
        let asked = run.asked.as_mut().unwrap();
        asked.open.remove(0);
        asked.given.push(maverick_core::answers::Given {
            question: "Own a car?".into(),
            answer: "Yes".into(),
        });
        asked.problem = Some("The answer was empty.".into());
        let second = only(notices.follow(std::slice::from_ref(&run), start + 30 * MINUTE));
        assert_eq!(second.body, "The answer was empty.\n2 of 2: Desired pay");
        assert_eq!((second.name, second.rings), (first.name, false));
        assert!(matches!(second.offer, Some(Offer::Type { .. })));
    }

    #[test]
    fn a_short_list_gets_buttons_and_a_longer_one_gets_numbers() {
        let offer = |options: usize| {
            let options = (1..=options).map(|at| format!("Option {at}")).collect();
            let run = asking(&[("Pick", Kind::Choice { options })]);
            only(Notices::default().follow(&[run], Instant::now()))
        };
        assert!(matches!(offer(4).offer, Some(Offer::Choose { answers, .. }) if answers.len() == 4));
        let listed = offer(5);
        assert!(matches!(listed.offer, Some(Offer::Type { .. })));
        assert!(listed.body.ends_with("5. Option 5"));
        assert_eq!(
            offer(50).body,
            "Pick\nThe form lists 50 answers. Type the start of one."
        );
    }
}
