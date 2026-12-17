//! A block Mav proposes, drawn in its place between the day's events.

use gpui_kit::{App, BorderStyle, Bounds, IntoElement, Styled as _, canvas, fill, outline, point, px, size};
use jiff::ZonedDateTime;
use maverick_core::calendar::{Event, Span};

use crate::motion::{self, current, ease, grain};
use crate::ui::{Palette, Signal};

/// One day as the strip shows it. Times are hours of the day, such as 13.5 for 1:30 PM.
#[derive(Clone, Debug, PartialEq)]
pub struct Day {
    /// The hours the strip runs from and to.
    pub first: f32,
    pub last: f32,
    /// The busy events that day, clipped to it.
    pub busy: Vec<(f32, f32)>,
    pub block: (f32, f32),
}

/// The day of a block from `start` to `end`, with the busy `events` that fall on it. The strip
/// covers 8 AM to 8 PM, and more when the block lies outside that.
pub fn day(events: &[Event], start: &ZonedDateTime, end: &ZonedDateTime) -> Day {
    let hour = |at: &ZonedDateTime| f32::from(at.hour()) + f32::from(at.minute()) / 60.0;
    let date = start.date();
    let clip = |from: &ZonedDateTime, to: &ZonedDateTime| {
        if to.date() < date || from.date() > date {
            return None;
        }
        let begins = if from.date() < date { 0.0 } else { hour(from) };
        let ends = if to.date() > date { 24.0 } else { hour(to) };
        (ends > begins).then_some((begins, ends))
    };
    let block = clip(start, end).unwrap_or((hour(start), hour(start)));
    let busy = events
        .iter()
        .filter(|event| event.busy)
        .filter_map(|event| match &event.span {
            Span::At(from, to) => clip(
                &from.with_time_zone(start.time_zone().clone()),
                &to.with_time_zone(start.time_zone().clone()),
            ),
            // An all-day event takes no hours.
            Span::Days(..) => None,
        })
        .collect();
    Day {
        first: block.0.floor().min(8.0),
        last: block.1.ceil().max(20.0),
        busy,
        block,
    }
}

/// Where a proposed block stands, which decides how it is drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Standing {
    /// Mav proposed it, and the user has not answered.
    Proposed,
    Adding,
    /// On the calendar.
    Added,
    Failed,
    Skipped,
}

pub const HEIGHT: f32 = 36.0;
const BAR: f32 = 16.0;

/// The day as a strip, `age` seconds after the block reached its standing. A proposed block is an
/// outline that pulses inside corner marks. A block added to the calendar fills in from the left.
pub fn strip(day: Day, standing: Standing, age: f32, cx: &App) -> impl IntoElement + use<> {
    let palette = Palette::of(cx);
    let time = motion::now();
    canvas(
        |_, _, _| (),
        move |bounds, (), window, cx| {
            let width = f32::from(bounds.size.width);
            let origin = bounds.origin;
            let across = |hour: f32| ((hour - day.first) / (day.last - day.first) * width).round();
            let rect = |left: f32, top: f32, wide: f32, tall: f32| {
                Bounds::new(point(origin.x + px(left), origin.y + px(top)), size(px(wide), px(tall)))
            };
            let top = 3.0;
            window.paint_quad(fill(rect(0.0, top + BAR + 2.0, width, 1.0), palette.ink.opacity(0.25)));
            let (first, last) = (day.first as i32, day.last as i32);
            for hour in first..=last {
                let x = across(hour as f32).min(width - 1.0);
                let tall = if hour % 3 == 0 { 5.0 } else { 3.0 };
                window.paint_quad(fill(rect(x, top + BAR + 2.0, 1.0, tall), palette.ink.opacity(0.25)));
                if hour % 3 == 0 && hour < last {
                    let said = match hour % 12 {
                        0 => "12".to_owned(),
                        hour => hour.to_string(),
                    };
                    motion::text(origin, (x + 3.0, top + BAR + 4.0), &said, palette.faint, window, cx);
                }
            }
            for (begins, ends) in &day.busy {
                let (left, right) = (across(*begins), across(*ends));
                window.paint_quad(fill(
                    rect(left, top, (right - left - 1.0).max(2.0), BAR),
                    palette.ink.opacity(0.14),
                ));
            }
            let (left, right) = (across(day.block.0), across(day.block.1));
            let wide = (right - left).max(6.0);
            let frame = rect(left, top, wide, BAR);
            let center = (left + wide / 2.0, top + BAR / 2.0);
            let marks = (wide / 2.0 + 4.0, BAR / 2.0 + 4.0);
            let cells = |shown: f32, tone: &dyn Fn(i32, i32) -> gpui_kit::Hsla, window: &mut gpui_kit::Window| {
                let columns = ((wide - 2.0) / 6.0).floor().max(1.0) as i32;
                for column in 0..columns {
                    if (column as f32 + 1.0) / columns as f32 > shown {
                        break;
                    }
                    for row in 0..2 {
                        let at = (left + 1.0 + column as f32 * 6.0, top + 2.0 + row as f32 * 7.0);
                        motion::cell(origin, at, 5.0, tone(column, row), window);
                    }
                }
            };
            match standing {
                Standing::Proposed => {
                    let model = palette.signal(Signal::Model);
                    window.paint_quad(fill(frame, model.opacity(0.12)));
                    window.paint_quad(outline(
                        frame,
                        model.opacity(0.65 + 0.35 * (time * 5.0).sin()),
                        BorderStyle::Solid,
                    ));
                    motion::corners(origin, center, marks, 4.0, palette.ink, window);
                }
                Standing::Adding => {
                    let ink = palette.ink;
                    cells(
                        1.0,
                        &|column, row| {
                            ink.opacity(0.25 + 0.6 * current(column as f32 * 6.0, row as f32 * 5.0, time * 6.0))
                        },
                        window,
                    );
                    window.paint_quad(outline(frame, ink.opacity(0.5), BorderStyle::Solid));
                }
                Standing::Added => {
                    let done = palette.signal(Signal::Done);
                    cells(
                        ease(age / 0.6),
                        &|column, row| done.opacity(0.6 + 0.4 * grain(column, row)),
                        window,
                    );
                    window.paint_quad(outline(frame, done, BorderStyle::Solid));
                }
                Standing::Failed => {
                    window.paint_quad(outline(frame, palette.signal(Signal::Failed), BorderStyle::Solid));
                }
                Standing::Skipped => {
                    window.paint_quad(outline(frame, palette.ink.opacity(0.3), BorderStyle::Solid));
                }
            }
        },
    )
    .w_full()
    .h(px(HEIGHT))
}

#[cfg(test)]
mod tests {
    use super::*;
    use maverick_core::calendar::Source;

    fn at(text: &str) -> ZonedDateTime {
        text.parse().unwrap()
    }

    fn event(span: Span, busy: bool) -> Event {
        Event {
            title: "Standup".into(),
            profile: "Work".into(),
            span,
            busy,
            source: Source::default(),
        }
    }

    #[test]
    fn the_strip_shows_the_block_between_that_day_s_busy_events() {
        let pacific = |hour: &str| at(&format!("2026-12-22T{hour}:00-08:00[America/Los_Angeles]"));
        let events = [
            event(Span::At(pacific("09:30"), pacific("10:00")), true),
            // Kept in another time zone: noon to one in Los Angeles.
            event(
                Span::At(
                    at("2026-12-22T15:00:00-05:00[America/New_York]"),
                    at("2026-12-22T16:00:00-05:00[America/New_York]"),
                ),
                true,
            ),
            // Marked free, on another day, and all day: none of these take hours on the strip.
            event(Span::At(pacific("14:00"), pacific("15:00")), false),
            event(
                Span::At(
                    at("2026-12-23T09:00:00-08:00[America/Los_Angeles]"),
                    at("2026-12-23T10:00:00-08:00[America/Los_Angeles]"),
                ),
                true,
            ),
            event(
                Span::Days("2026-12-22".parse().unwrap(), "2026-12-23".parse().unwrap()),
                true,
            ),
        ];
        assert_eq!(
            day(&events, &pacific("10:15"), &pacific("11:45")),
            Day {
                first: 8.0,
                last: 20.0,
                busy: vec![(9.5, 10.0), (12.0, 13.0)],
                block: (10.25, 11.75),
            }
        );
    }

    #[test]
    fn a_late_or_early_block_widens_the_strip_and_one_past_midnight_stops_at_the_day_s_end() {
        let pacific = |day: u8, hour: &str| at(&format!("2026-12-{day}T{hour}:00-08:00[America/Los_Angeles]"));
        let early = day(&[], &pacific(22, "06:30"), &pacific(22, "07:30"));
        assert_eq!((early.first, early.last), (6.0, 20.0));
        let late = day(&[], &pacific(22, "22:30"), &pacific(23, "00:30"));
        assert_eq!((late.first, late.last, late.block), (8.0, 24.0, (22.5, 24.0)));
    }
}
