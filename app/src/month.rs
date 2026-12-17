//! The last days as a strip of cells, one for each day, brighter for more applications.

use gpui_kit::{BorderStyle, Bounds, IntoElement, Styled as _, canvas, outline, point, px, size};

use crate::motion::{self, ease};
use crate::ui::{Palette, Signal};

/// How strongly each day's cell is lit, from 0 for a day with nothing to 1 for the best day.
/// A day with one application still shows clearly.
pub fn levels(counts: &[u32]) -> Vec<f32> {
    let most = counts.iter().copied().max().unwrap_or(0);
    counts
        .iter()
        .map(|count| match count {
            0 => 0.0,
            count => 0.35 + 0.65 * *count as f32 / most as f32,
        })
        .collect()
}

const PITCH: f32 = 13.0;
const SIDE: f32 = 10.0;

/// The days, oldest at the left, `age` seconds after the counts came in. The cells show from the
/// left, and corner marks sit on today.
pub fn strip(counts: &[u32], age: f32, palette: Palette) -> impl IntoElement + use<> {
    let levels = levels(counts);
    let width = levels.len() as f32 * PITCH + 6.0;
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let shown = (ease(age / 0.9) * levels.len() as f32).ceil() as usize;
            let done = palette.signal(Signal::Done);
            for (ix, level) in levels.iter().enumerate().take(shown) {
                let (left, top) = (3.0 + ix as f32 * PITCH, 5.0);
                if *level > 0.0 {
                    motion::cell(bounds.origin, (left, top), SIDE, done.opacity(*level), window);
                } else {
                    window.paint_quad(outline(
                        Bounds::new(
                            point(bounds.origin.x + px(left), bounds.origin.y + px(top)),
                            size(px(SIDE), px(SIDE)),
                        ),
                        palette.ink.opacity(0.16),
                        BorderStyle::Solid,
                    ));
                }
            }
            if shown == levels.len() && !levels.is_empty() {
                let center = (3.0 + (levels.len() - 1) as f32 * PITCH + SIDE / 2.0, 5.0 + SIDE / 2.0);
                motion::corners(bounds.origin, center, (8.0, 8.0), 3.0, palette.ink, window);
            }
        },
    )
    .flex_none()
    .w(px(width))
    .h(px(20.))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_best_day_is_fully_lit_an_empty_day_is_dark_and_one_application_still_shows() {
        let lit = levels(&[0, 4, 8, 1]);
        assert_eq!((lit[0], lit[2]), (0.0, 1.0));
        assert!(0.35 < lit[3] && lit[3] < lit[1] && lit[1] < 1.0, "{lit:?}");
        assert_eq!(levels(&[0, 0]), [0.0, 0.0]);
        assert_eq!(levels(&[]), Vec::<f32>::new());
    }
}
