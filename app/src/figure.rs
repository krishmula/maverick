//! The fit figure: a posting's requirements drawn as a flower.
//!
//! Each petal is one requirement. A minimum one is long and a preferred one is short, and a petal
//! is lit from the base as far as its score. A requirement with little behind it shows as an outline.

use std::cell::RefCell;
use std::f32::consts::{PI, TAU};
use std::time::Instant;

use gpui_kit::{App, Hsla, IntoElement, Styled as _, canvas, px};
use maverick_core::score::Breakdown;

use crate::motion::{self, current, ease, grain};
use crate::ui::{Palette, Signal};

/// The petals fan over this much of a circle. The rest, at the bottom, is where the stem leaves.
const ARC: f32 = 300.0 * PI / 180.0;
const START: f32 = PI / 2.0 + (TAU - ARC) / 2.0;
const RADIUS: f32 = 32.0;
/// The distance from one cell to the next. A cell is one pixel smaller.
const PITCH: f32 = 3.0;
const STEM_ROWS: i32 = 12;
pub const WIDTH: f32 = 2.0 * RADIUS + 4.0;
pub const HEIGHT: f32 = RADIUS + 2.0 + STEM_ROWS as f32 * PITCH + 2.0;

/// One requirement, as the figure needs it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Petal {
    /// A minimum requirement. A preferred one is drawn shorter.
    pub long: bool,
    /// How much of the petal is lit, from 0 to 1.
    pub lit: f32,
}

/// The petals of a posting: its minimum requirements, then its preferred ones.
pub fn petals(breakdown: &Breakdown) -> Vec<Petal> {
    let petal = |long: bool| {
        move |item: &maverick_core::score::RequirementItem| Petal {
            long,
            lit: f32::from(item.score.min(100)) / 100.0,
        }
    };
    breakdown
        .minimum()
        .map(petal(true))
        .chain(breakdown.preferred().map(petal(false)))
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mark {
    /// Inside the lit part of a petal. `edge` cells are drawn a little stronger.
    Lit { edge: bool },
    /// The outline of the part that is not lit.
    Edge,
    /// A stray cell inside the part that is not lit.
    Ghost,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Cell {
    column: i32,
    row: i32,
    petal: usize,
    mark: Mark,
}

/// The cells of the flower, `grown` seconds after it started to grow. Columns and rows count from its center.
fn cells(petals: &[Petal], grown: f32) -> Vec<Cell> {
    if petals.is_empty() {
        return Vec::new();
    }
    let (span, core) = (ARC / petals.len() as f32, RADIUS * 0.12);
    let reach = (RADIUS / PITCH).ceil() as i32 + 1;
    let mut cells = Vec::new();
    for column in -reach..=reach {
        for row in -reach..=reach {
            let (x, y) = (column as f32 * PITCH, row as f32 * PITCH);
            let far = x.hypot(y);
            if far < core || far > RADIUS {
                continue;
            }
            let turn = (y.atan2(x) - START).rem_euclid(TAU);
            let ix = (turn / span) as usize;
            let Some(petal) = petals.get(ix) else {
                continue;
            };
            let full = RADIUS * if petal.long { 1.0 } else { 0.74 };
            let length = (full - core) * ease((grown - 0.2 - ix as f32 * 0.05) / 0.6);
            if length < PITCH {
                continue;
            }
            let along = (far - core) / length;
            if along > 1.0 {
                continue;
            }
            let off = (turn - (ix as f32 + 0.5) * span).abs();
            let half = span / 2.0 * 0.9 * (PI * along.powf(0.6)).sin().max(0.0).powf(0.7);
            if off > half {
                continue;
            }
            let edge = (half - off) * far < PITCH * 1.05 || (1.0 - along) * length < PITCH * 1.2;
            let mark = if along <= petal.lit {
                Mark::Lit { edge }
            } else if edge {
                Mark::Edge
            } else if grain(column, row) < 0.14 {
                Mark::Ghost
            } else {
                continue;
            };
            cells.push(Cell {
                column,
                row,
                petal: ix,
                mark,
            });
        }
    }
    cells
}

/// The flower for `petals`, `grown` seconds after it started to grow. `hue` is the posting's state,
/// or `None` for ink. With no petals yet, `reading` shows a core that pulses while the posting is read.
pub fn flower(
    petals: Vec<Petal>,
    hue: Option<Signal>,
    grown: f32,
    reading: bool,
    cx: &App,
) -> impl IntoElement + use<> {
    let palette = Palette::of(cx);
    let time = motion::now();
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let side = PITCH - 1.0;
            let center = (f32::from(bounds.size.width) / 2.0, RADIUS + 2.0);
            let place = |column: i32, row: i32| {
                (
                    (center.0 + column as f32 * PITCH - side / 2.0).round(),
                    (center.1 + row as f32 * PITCH - side / 2.0).round(),
                )
            };
            let tint = hue.map_or(palette.ink, |hue| palette.signal(hue));
            let stem = (STEM_ROWS as f32 * ease(grown / 0.4)) as i32;
            for row in 2..=stem {
                let flow = current(0.0, row as f32, time);
                motion::cell(
                    bounds.origin,
                    place(0, row),
                    side,
                    palette.ink.opacity(0.3 + 0.3 * flow),
                    window,
                );
            }
            for cell in cells(&petals, grown) {
                let flow = current(cell.column as f32 * 0.9, cell.row as f32 * 0.9, time);
                let color = match cell.mark {
                    Mark::Lit { edge } => Hsla {
                        l: tint.l + (1.0 - tint.l) * flow * 0.6,
                        a: (0.45 + 0.38 * grain(cell.column, cell.row) + 0.4 * flow + if edge { 0.2 } else { 0.0 })
                            .min(1.0),
                        ..tint
                    },
                    Mark::Edge => palette.ink.opacity(0.34),
                    Mark::Ghost => palette.ink.opacity(0.1),
                };
                motion::cell(bounds.origin, place(cell.column, cell.row), side, color, window);
            }
            let core = if reading && petals.is_empty() {
                tint.opacity(0.55 + 0.45 * (time * 5.0).sin())
            } else {
                tint
            };
            for column in -1..=1 {
                for row in -1..=1 {
                    motion::cell(bounds.origin, place(column, row), side, core, window);
                }
            }
        },
    )
    .flex_none()
    .w(px(WIDTH))
    .h(px(HEIGHT))
}

/// Remembers when the thing on show changed, so a figure grows once for each thing and then rests.
#[derive(Default)]
pub struct Shown(RefCell<Option<(String, Instant)>>);

impl Shown {
    /// The seconds since `key` came on show. A new key starts from zero.
    pub fn since(&self, key: &str) -> f32 {
        let mut shown = self.0.borrow_mut();
        match shown.as_ref() {
            Some((held, at)) if held == key => at.elapsed().as_secs_f32(),
            _ => {
                *shown = Some((key.to_owned(), Instant::now()));
                0.0
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use maverick_core::score::{RequirementItem, RequirementKind};

    const GROWN: f32 = 60.0;

    fn lit(cells: &[Cell], petal: usize) -> usize {
        cells
            .iter()
            .filter(|cell| cell.petal == petal && matches!(cell.mark, Mark::Lit { .. }))
            .count()
    }

    fn reach(cells: &[Cell], petal: usize) -> f32 {
        cells
            .iter()
            .filter(|cell| cell.petal == petal)
            .map(|cell| (cell.column as f32).hypot(cell.row as f32))
            .fold(0.0, f32::max)
    }

    #[test]
    fn minimum_requirements_come_first_and_a_score_becomes_how_much_is_lit() {
        let item = |kind, score| RequirementItem {
            kind,
            text: "Rust in production".into(),
            score,
            note: None,
        };
        let breakdown = Breakdown {
            requirements: vec![
                item(RequirementKind::Preferred, 30),
                item(RequirementKind::Minimum, 90),
                item(RequirementKind::Minimum, 100),
            ],
            work: Vec::new(),
        };
        assert_eq!(
            petals(&breakdown),
            [
                Petal { long: true, lit: 0.9 },
                Petal { long: true, lit: 1.0 },
                Petal { long: false, lit: 0.3 },
            ]
        );
    }

    #[test]
    fn a_stronger_requirement_lights_more_of_its_petal_and_a_weak_one_keeps_its_outline() {
        let strong = Petal { long: true, lit: 1.0 };
        let weak = Petal { long: true, lit: 0.2 };
        let drawn = cells(&[strong, weak, strong, weak], GROWN);
        assert!(
            lit(&drawn, 0) > 3 * lit(&drawn, 1),
            "{} against {}",
            lit(&drawn, 0),
            lit(&drawn, 1)
        );
        // The weak petal is as long as the strong one: its outline shows what is missing.
        assert_eq!(reach(&drawn, 0).round(), reach(&drawn, 1).round());
        assert!(drawn.iter().any(|cell| cell.petal == 1 && cell.mark == Mark::Edge));
        assert!(!drawn.iter().any(|cell| cell.petal == 0 && cell.mark == Mark::Edge));
    }

    #[test]
    fn a_minimum_petal_reaches_farther_than_a_preferred_one() {
        let drawn = cells(
            &[Petal { long: true, lit: 1.0 }, Petal { long: false, lit: 1.0 }],
            GROWN,
        );
        assert!(reach(&drawn, 0) > reach(&drawn, 1) + 1.0);
    }

    #[test]
    fn the_flower_grows_from_nothing_and_a_posting_with_no_requirements_has_no_petals() {
        let all = [Petal { long: true, lit: 0.8 }; 6];
        assert_eq!(cells(&all, 0.0), []);
        let (half, full) = (cells(&all, 0.4).len(), cells(&all, GROWN).len());
        assert!(0 < half && half < full, "{half} then {full}");
        assert_eq!(cells(&[], GROWN), []);
    }

    #[test]
    fn a_figure_starts_growing_again_only_when_something_else_comes_on_show() {
        let shown = Shown::default();
        assert_eq!(shown.since("a"), 0.0);
        std::thread::sleep(std::time::Duration::from_millis(15));
        assert!(shown.since("a") > 0.0);
        assert_eq!(shown.since("b"), 0.0);
    }
}
