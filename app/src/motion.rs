//! What the moving parts share: one clock, one easing curve, the slow current and the corner marks.
//!
//! An animation shows a number or a state the app already holds. It runs once when that changes,
//! then rests. Only the current keeps moving.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Instant;

use gpui_kit::{
    App, Bounds, Font, FontWeight, Hsla, Pixels, Point, SharedString, TextAlign, TextRun, Window, fill, font, point,
    px, size,
};

use crate::ui::MONO;

/// Seconds since the app started. The parts that drift read this, so they drift together.
pub fn now() -> f32 {
    static STARTED: OnceLock<Instant> = OnceLock::new();
    STARTED.get_or_init(Instant::now).elapsed().as_secs_f32()
}

/// Fast at first, then settling. Below 0 it stays at 0 and above 1 it stays at 1.
pub fn ease(progress: f32) -> f32 {
    1.0 - (1.0 - progress.clamp(0.0, 1.0)).powi(3)
}

/// A fixed, uneven number from 0 up to 1 for a place on a grid, so a texture does not flicker.
pub fn grain(column: i32, row: i32) -> f32 {
    let mut mixed = (column as u32).wrapping_mul(0x9E37_79B1) ^ (row as u32).wrapping_mul(0x85EB_CA6B);
    mixed ^= mixed >> 15;
    mixed = mixed.wrapping_mul(0x2C1B_3C6D);
    mixed ^= mixed >> 13;
    (mixed >> 8) as f32 / (1u32 << 24) as f32
}

/// How strong the current is at a cell, from 0 to 1. Most of the water is still.
pub fn current(column: f32, row: f32, time: f32) -> f32 {
    let wave = 0.5
        + 0.25 * (column * 0.11 + time * 0.35 + 1.3 * (row * 0.19 - time * 0.22).sin()).sin()
        + 0.25 * (row * 0.27 - time * 0.3 + 1.7 * (column * 0.06 + time * 0.18).sin()).sin();
    let rise = ((wave - 0.52) / (0.9 - 0.52)).clamp(0.0, 1.0);
    rise * rise * (3.0 - 2.0 * rise)
}

/// Paints one square cell with its top left corner at `(x, y)` from `origin`.
pub fn cell(origin: Point<Pixels>, (x, y): (f32, f32), side: f32, color: Hsla, window: &mut Window) {
    window.paint_quad(fill(
        Bounds::new(point(origin.x + px(x), origin.y + px(y)), size(px(side), px(side))),
        color,
    ));
}

/// Paints four corner marks around a center `(x, y)` from `origin`, each `arm` long and `reach` away.
pub fn corners(
    origin: Point<Pixels>,
    (x, y): (f32, f32),
    (reach_x, reach_y): (f32, f32),
    arm: f32,
    color: Hsla,
    window: &mut Window,
) {
    let at = |x: f32, y: f32| point(origin.x + px(x), origin.y + px(y));
    for (dx, dy) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
        let (corner_x, corner_y) = (x + dx * reach_x, y + dy * reach_y);
        let across = Bounds::new(
            at(corner_x.min(corner_x - dx * arm), corner_y - 0.5),
            size(px(arm), px(1.0)),
        );
        let down = Bounds::new(
            at(corner_x - 0.5, corner_y.min(corner_y - dy * arm)),
            size(px(1.0), px(arm)),
        );
        window.paint_quad(fill(across, color));
        window.paint_quad(fill(down, color));
    }
}

/// How long a square beats after its thing was heard from.
const BEAT: f32 = 0.8;

/// How far the ring of a beat has spread, and how strong it still is, `age` seconds after it began.
/// `None` once the beat is over.
fn beat_ring(age: f32) -> Option<(f32, f32)> {
    (0.0..BEAT)
        .contains(&age)
        .then(|| (5.0 * ease(age / BEAT), 1.0 - age / BEAT))
}

/// The square that marks a connection, with a ring that spreads from it when the connection was
/// heard from `age` seconds ago.
pub fn beat(color: Hsla, age: f32) -> impl gpui_kit::IntoElement + use<> {
    use gpui_kit::Styled as _;
    gpui_kit::canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            cell(bounds.origin, (0.0, 0.0), 6.0, color, window);
            if let Some((spread, strength)) = beat_ring(age) {
                window.paint_quad(gpui_kit::outline(
                    Bounds::new(
                        point(bounds.origin.x - px(spread), bounds.origin.y - px(spread)),
                        size(px(6.0 + 2.0 * spread), px(6.0 + 2.0 * spread)),
                    ),
                    color.opacity(strength),
                    gpui_kit::BorderStyle::Solid,
                ));
            }
        },
    )
    .flex_none()
    .size(px(6.))
}

/// How much of a draft of `length` characters shows `age` seconds after it came in.
pub fn typed(length: usize, age: f32) -> usize {
    ((age.max(0.0) * 140.0) as usize).min(length)
}

/// Paints a small mono label with its top left corner at `(x, y)` from `origin`.
pub fn text(origin: Point<Pixels>, (x, y): (f32, f32), text: &str, color: Hsla, window: &mut Window, cx: &mut App) {
    let run = TextRun {
        len: text.len(),
        font: Font {
            weight: FontWeight::MEDIUM,
            ..font(MONO)
        },
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let line = window
        .text_system()
        .shape_line(SharedString::from(text.to_owned()), px(10.5), &[run], None);
    line.paint(
        point(origin.x + px(x.round()), origin.y + px(y.round())),
        px(13.0),
        TextAlign::Left,
        None,
        window,
        cx,
    )
    .ok();
}

/// Remembers when each thing was first drawn, so its animation runs once and then rests.
#[derive(Default)]
pub struct Seen(RefCell<HashMap<String, Instant>>);

impl Seen {
    /// The most things remembered. Past it, the oldest half is forgotten.
    const MOST: usize = 256;

    /// The seconds since `key` was first asked about. A key not seen before starts from zero.
    pub fn since(&self, key: &str) -> f32 {
        let mut seen = self.0.borrow_mut();
        if let Some(at) = seen.get(key) {
            return at.elapsed().as_secs_f32();
        }
        if seen.len() >= Self::MOST {
            let mut ages: Vec<Instant> = seen.values().copied().collect();
            ages.sort_unstable();
            let keep_from = ages[ages.len() / 2];
            seen.retain(|_, at| *at >= keep_from);
        }
        seen.insert(key.to_owned(), Instant::now());
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thing_s_clock_starts_when_it_is_first_drawn_and_keeps_running() {
        let seen = Seen::default();
        assert_eq!(seen.since("form a filling"), 0.0);
        std::thread::sleep(std::time::Duration::from_millis(15));
        assert!(seen.since("form a filling") > 0.0);
        assert_eq!(seen.since("form a applied"), 0.0);
        for ix in 0..2 * Seen::MOST {
            seen.since(&format!("form {ix}"));
        }
        assert!(seen.0.borrow().len() <= Seen::MOST);
    }

    #[test]
    fn a_beat_spreads_and_fades_then_ends_and_a_draft_types_in_to_its_full_length() {
        let (early, late) = (beat_ring(0.1).unwrap(), beat_ring(0.6).unwrap());
        assert!(early.0 < late.0 && early.1 > late.1);
        assert_eq!(beat_ring(BEAT), None);
        assert_eq!(typed(300, 0.0), 0);
        assert!((1..300).contains(&typed(300, 1.0)));
        assert_eq!(typed(300, 60.0), 300);
    }

    #[test]
    fn easing_starts_at_zero_ends_at_one_and_never_goes_back() {
        assert_eq!((ease(-1.0), ease(0.0), ease(1.0), ease(3.0)), (0.0, 0.0, 1.0, 1.0));
        let steps: Vec<f32> = (0..=10).map(|step| ease(step as f32 / 10.0)).collect();
        assert!(steps.windows(2).all(|pair| pair[0] < pair[1]));
        // Most of the way there by the middle.
        assert!(ease(0.5) > 0.8);
    }

    #[test]
    fn grain_is_fixed_for_a_place_and_uneven_between_places() {
        assert_eq!(grain(3, 7), grain(3, 7));
        let values: Vec<f32> = (0..64).map(|ix| grain(ix % 8, ix / 8)).collect();
        assert!(values.iter().all(|value| (0.0..1.0).contains(value)));
        let low = values.iter().filter(|value| **value < 0.5).count();
        assert!((16..=48).contains(&low), "{low} of 64 are in the lower half");
    }
}
