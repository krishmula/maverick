//! The wait for the next sweep, drawn as a ring of cells that empties.

use std::time::{Duration, Instant};

use gpui_kit::{IntoElement, Styled as _, canvas, px};

use crate::motion;
use crate::ui::Palette;

/// A wait from when it was set until it is due.
#[derive(Clone, Copy, Debug)]
pub struct Wait {
    from: Instant,
    due: Instant,
}

impl Wait {
    /// A wait that starts now and lasts `wait`.
    pub fn lasting(wait: Duration) -> Self {
        let from = Instant::now();
        Self { from, due: from + wait }
    }

    /// How much of the wait is left, from 1 down to 0, and how long that is. `None` once it is due.
    pub fn left(&self) -> Option<(f32, Duration)> {
        let left = self.due.checked_duration_since(Instant::now())?;
        let whole = self.due.duration_since(self.from).as_secs_f32();
        (whole > 0.0 && !left.is_zero()).then(|| (left.as_secs_f32() / whole, left))
    }
}

/// How long is left, as the user reads it, such as "47 min" or "1 h 20 min".
pub fn said(left: Duration) -> String {
    let minutes = left.as_secs().div_ceil(60);
    match (minutes / 60, minutes % 60) {
        (0, 0 | 1) => "under a minute".to_owned(),
        (0, minutes) => format!("{minutes} min"),
        (hours, 0) => format!("{hours} h"),
        (hours, minutes) => format!("{hours} h {minutes} min"),
    }
}

const CELLS: usize = 12;
pub const RING: f32 = 26.0;

/// How many of the ring's cells are lit when `left` of the wait remains, from 0 to 1.
fn lit(left: f32) -> usize {
    ((left.clamp(0.0, 1.0) * CELLS as f32).ceil() as usize).min(CELLS)
}

/// A ring of cells for a wait with `left` of it remaining. The cells go dark clockwise from the top.
pub fn ring(left: f32, palette: Palette) -> impl IntoElement + use<> {
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let dark = CELLS - lit(left);
            for ix in 0..CELLS {
                let turn = ix as f32 / CELLS as f32 * std::f32::consts::TAU;
                let at = (
                    (RING / 2.0 + turn.sin() * 10.0 - 1.5).round(),
                    (RING / 2.0 - turn.cos() * 10.0 - 1.5).round(),
                );
                let color = palette.ink.opacity(if ix < dark { 0.14 } else { 0.85 });
                motion::cell(bounds.origin, at, 3.0, color, window);
            }
        },
    )
    .flex_none()
    .size(px(RING))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_runs_down_to_nothing_and_is_over_once_it_is_due() {
        let (left, time) = Wait::lasting(Duration::from_secs(600)).left().unwrap();
        assert!(left > 0.99 && time > Duration::from_secs(599));
        assert!(Wait::lasting(Duration::ZERO).left().is_none());
        let short = Wait::lasting(Duration::from_millis(10));
        std::thread::sleep(Duration::from_millis(20));
        assert!(short.left().is_none());
    }

    #[test]
    fn the_time_left_is_said_in_whole_minutes_and_hours() {
        let minutes = |minutes: u64| said(Duration::from_secs(minutes * 60));
        assert_eq!(said(Duration::from_secs(20)), "under a minute");
        assert_eq!(said(Duration::from_secs(61)), "2 min");
        assert_eq!(
            (minutes(47), minutes(60), minutes(80)),
            ("47 min".into(), "1 h".into(), "1 h 20 min".into())
        );
    }

    #[test]
    fn the_ring_is_full_at_the_start_and_keeps_one_cell_until_the_end() {
        assert_eq!((lit(1.0), lit(0.5), lit(0.01), lit(0.0)), (CELLS, CELLS / 2, 1, 0));
    }
}
