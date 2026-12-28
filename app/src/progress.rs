//! A run in the apply queue, drawn as cells: one cell for each field of its form, and one cell
//! for each run in the queue.

use gpui_kit::{App, BorderStyle, Bounds, Hsla, IntoElement, Styled as _, canvas, outline, point, px, size};
use maverick_core::apply::{FieldResult, Outcome, Source};

use crate::motion::{self, ease};
use crate::ui::{Palette, Signal};
use maverick_core::queue::{Run, Step};

/// What one field of a filled form is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Field {
    /// A required field that waits on the user.
    Yours,
    /// Filled from the user's standard answers.
    Answered,
    /// Filled by a model, so the user should check it.
    Model,
    /// Left as it was, and nothing waits on it.
    Left,
}

pub fn field(outcome: &Outcome) -> Field {
    match &outcome.result {
        _ if outcome.is_open() => Field::Yours,
        FieldResult::Filled {
            by: Source::StandardAnswer,
            ..
        } => Field::Answered,
        FieldResult::Filled { .. } => Field::Model,
        FieldResult::Left(_) | FieldResult::Failed(_) => Field::Left,
    }
}

/// How many fields show each second while a report comes in.
const REVEAL_RATE: f32 = 30.0;
/// The cells that stand in for a form Maverick has not reported on yet.
const UNKNOWN_FIELDS: usize = 14;
pub const STRIP_HEIGHT: f32 = 9.0;

/// How many of `fields` show, `age` seconds after the report came in.
fn revealed(fields: usize, age: f32) -> usize {
    ((age * REVEAL_RATE) as usize).min(fields)
}

/// The run's form as a strip of cells, `age` seconds after the run reached its step. Fields show
/// one after another once the fill reports. A submitted form turns to the done color from the left.
/// Until there is a report, a mark runs along cells that stand for fields not yet known.
pub fn form_strip(run: &Run, age: f32, cx: &App) -> impl IntoElement + use<> {
    let palette = Palette::of(cx);
    let fields: Vec<Field> = run
        .report
        .iter()
        .flat_map(|report| report.outcomes.iter().map(field))
        .collect();
    let step = run.step.clone();
    let time = motion::now();
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let width = f32::from(bounds.size.width);
            let count = if fields.is_empty() {
                UNKNOWN_FIELDS
            } else {
                fields.len()
            };
            // Cells shrink so a long form still fits the row.
            let pitch = (width / count as f32).floor().clamp(4.0, 9.0);
            let side = (pitch - 2.0).max(2.0);
            let shown = ((width / pitch) as usize).min(count);
            let top = ((STRIP_HEIGHT - side) / 2.0).round();
            let faint = palette.ink.opacity(0.13);
            if fields.is_empty() {
                // The mark goes there and back, eight cells a second.
                let lap = 2 * shown.saturating_sub(1).max(1);
                let at = (time * 8.0) as usize % lap;
                let at = if at < shown { at } else { lap - at };
                for ix in 0..shown {
                    let color = if ix == at { palette.ink.opacity(0.9) } else { faint };
                    motion::cell(bounds.origin, (ix as f32 * pitch, top), side, color, window);
                }
                return;
            }
            let (seen, swept) = match step {
                Step::Applied | Step::Submitting => (shown, ease(age / 0.5)),
                _ => (revealed(shown, age), 0.0),
            };
            for (ix, field) in fields.iter().take(shown).enumerate() {
                let color = if ix >= seen {
                    faint
                } else if *field != Field::Left && (ix as f32 + 1.0) / shown as f32 <= swept {
                    palette.signal(Signal::Done)
                } else {
                    tone(*field, time, &palette)
                };
                motion::cell(bounds.origin, (ix as f32 * pitch, top), side, color, window);
            }
            if seen < shown {
                let reach = side / 2.0 + 3.0;
                let center = (seen as f32 * pitch + side / 2.0, top + side / 2.0);
                motion::corners(bounds.origin, center, (reach, reach), 3.0, palette.ink, window);
            }
        },
    )
    .w_full()
    .h(px(STRIP_HEIGHT))
}

fn tone(field: Field, time: f32, palette: &Palette) -> Hsla {
    match field {
        Field::Yours => palette.signal(Signal::Yours).opacity(0.7 + 0.3 * (time * 5.0).sin()),
        Field::Answered => palette.ink.opacity(0.85),
        Field::Model => palette.signal(Signal::Model),
        Field::Left => palette.ink.opacity(0.24),
    }
}

/// What one run in the queue is, for its cell in the queue line.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Slot {
    Waiting,
    Working,
    Yours,
    Applied,
    Failed,
}

pub fn slot(step: &Step) -> Slot {
    match step {
        Step::Queued => Slot::Waiting,
        Step::Opening | Step::Filling | Step::Submitting => Slot::Working,
        Step::NeedsYou(_) | Step::Ready => Slot::Yours,
        Step::Applied => Slot::Applied,
        Step::Failed(..) => Slot::Failed,
    }
}

const SLOT_PITCH: f32 = 14.0;
const SLOT_SIDE: f32 = 8.0;
/// The most runs the queue line draws. The counts beside it cover the rest.
const MOST_SLOTS: usize = 32;

/// The queue as a line of cells, one for each run in the order they go. A run Maverick is working
/// on pulses inside corner marks.
pub fn queue_line(runs: &[Run], cx: &App) -> impl IntoElement + use<> {
    let palette = Palette::of(cx);
    let slots: Vec<Slot> = runs.iter().take(MOST_SLOTS).map(|run| slot(&run.step)).collect();
    let time = motion::now();
    let width = slots.len() as f32 * SLOT_PITCH;
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let top = ((f32::from(bounds.size.height) - SLOT_SIDE) / 2.0).round();
            for (ix, slot) in slots.iter().enumerate() {
                let left = ix as f32 * SLOT_PITCH + 3.0;
                let color = match slot {
                    Slot::Waiting => {
                        window.paint_quad(outline(
                            Bounds::new(
                                point(bounds.origin.x + px(left), bounds.origin.y + px(top)),
                                size(px(SLOT_SIDE), px(SLOT_SIDE)),
                            ),
                            palette.ink.opacity(0.32),
                            BorderStyle::Solid,
                        ));
                        continue;
                    }
                    Slot::Working => {
                        let center = (left + SLOT_SIDE / 2.0, top + SLOT_SIDE / 2.0);
                        motion::corners(bounds.origin, center, (7.0, 7.0), 3.0, palette.ink, window);
                        palette.ink.opacity(0.6 + 0.4 * (time * 6.0 + ix as f32).sin())
                    }
                    Slot::Yours => palette.signal(Signal::Yours),
                    Slot::Applied => palette.signal(Signal::Done),
                    Slot::Failed => palette.signal(Signal::Failed),
                };
                motion::cell(bounds.origin, (left, top), SLOT_SIDE, color, window);
            }
        },
    )
    .flex_none()
    .w(px(width + 6.0))
    .h(px(16.))
}

#[cfg(test)]
mod tests {
    use super::*;
    use maverick_core::answers::Unanswered;
    use maverick_core::jobs::Failure;

    fn outcome(required: bool, result: FieldResult) -> Outcome {
        Outcome {
            path: String::new(),
            title: "Work authorization".into(),
            question: None,
            required,
            result,
        }
    }

    fn filled(by: Source) -> FieldResult {
        FieldResult::Filled {
            shown: "Yes".into(),
            by,
        }
    }

    #[test]
    fn each_field_shows_who_answered_it_and_whether_it_waits_on_the_user() {
        let model = Source::Model { basis: "a fact".into() };
        let draft = Source::Draft {
            basis: "the resume".into(),
        };
        assert_eq!(field(&outcome(true, filled(Source::StandardAnswer))), Field::Answered);
        assert_eq!(field(&outcome(true, filled(model))), Field::Model);
        assert_eq!(field(&outcome(false, filled(draft))), Field::Model);
        assert_eq!(
            field(&outcome(true, FieldResult::Left(Unanswered::NoRule))),
            Field::Yours
        );
        assert_eq!(
            field(&outcome(true, FieldResult::Failed("no such option".into()))),
            Field::Yours
        );
        // An optional field left alone, or one the form already held, waits on no one.
        assert_eq!(
            field(&outcome(false, FieldResult::Left(Unanswered::NoRule))),
            Field::Left
        );
        assert_eq!(field(&outcome(true, FieldResult::Left(Unanswered::Held))), Field::Left);
    }

    #[test]
    fn fields_show_one_after_another_and_never_more_than_the_form_has() {
        assert_eq!(revealed(22, 0.0), 0);
        assert!(revealed(22, 0.2) > 0 && revealed(22, 0.2) < 22);
        assert_eq!(revealed(22, 5.0), 22);
    }

    #[test]
    fn a_run_s_cell_follows_its_step() {
        assert_eq!(slot(&Step::Queued), Slot::Waiting);
        assert_eq!(slot(&Step::Filling), Slot::Working);
        assert_eq!(slot(&Step::Ready), Slot::Yours);
        assert_eq!(slot(&Step::NeedsYou("Sign in.".into())), Slot::Yours);
        assert_eq!(slot(&Step::Applied), Slot::Applied);
        assert_eq!(
            slot(&Step::Failed(Failure::Closed, "The posting closed.".into())),
            Slot::Failed
        );
    }
}
