//! Fitness, the first part of the Life tab: weight, body measurements and the week's workouts.
//!
//! There is one place to put a number in: the dial. It holds the metric the user picked, starts at
//! the last value, and takes digits and arrow keys without a click. The page shows one day at a
//! time. What the user logs goes on that day, and the numbers read as of that day.

mod body;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Instant;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, Entity, FocusHandle, FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent,
    ParentElement as _, PathBuilder, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    TestSupportExt as _, Window, canvas, div, point, px, relative,
};
use jiff::civil::{Date, Weekday};
use jiff::{ToSpan as _, ZonedDateTime};
use maverick_core::fitness::{self, Log, Metric, Part, Planned};
use maverick_core::store::{Store, StoreError};

use crate::ui::{self, Palette, Signal};
use crate::{editing, motion};

/// Past this many points the line is drawn without a mark on each.
const MOST_MARKS: usize = 45;
/// The side of one cell of the pixel body, with its gap: in a small window, and where there is room.
const SMALL_CELL: f32 = 6.0;
const LARGE_CELL: f32 = 9.0;
/// The window that has room for the large body.
const ROOMY: (f32, f32) = (1000.0, 860.0);
/// How much taller the body is than the chart beside it, which has the dial above it.
const ABOVE_CHART: f32 = 130.0;
/// The widest a part's label gets, so it stays by the body.
const LABEL_WIDTH: f32 = 124.0;
/// Where each part's label stands beside the body, from the top down.
const LEFT: [Part; 4] = [Part::Neck, Part::Chest, Part::Waist, Part::Thigh];
const RIGHT: [Part; 4] = [Part::Shoulders, Part::Arm, Part::Hips, Part::Calf];
/// Workouts to pick from before the user has named their own.
const STARTERS: [&str; 6] = ["Push", "Pull", "Legs", "Upper", "Lower", "Run"];
const MOST_CHOICES: usize = 8;

/// How far back the chart goes.
#[derive(Clone, Copy, PartialEq)]
enum Range {
    Month,
    Quarter,
    Year,
}

impl Range {
    const ALL: [Self; 3] = [Self::Month, Self::Quarter, Self::Year];

    fn days(self) -> i32 {
        match self {
            Self::Month => 30,
            Self::Quarter => 90,
            Self::Year => 365,
        }
    }
}

/// The last value logged, so the user can take it back.
struct Logged {
    metric: Metric,
    day: Date,
    before: Option<f64>,
    now: Option<f64>,
    at: Instant,
}

pub struct Fitness {
    database: Option<PathBuf>,
    log: Log,
    /// The day on the page.
    day: Date,
    /// Whether the page was left on today, so it moves along when a new day starts.
    on_today: bool,
    range: Range,
    /// The side of a cell of the body in this window.
    cell: f32,
    /// What the dial holds.
    metric: Metric,
    /// The number typed or nudged on the dial and not logged yet. Empty when the user has not touched it.
    draft: String,
    last: Option<Logged>,
    /// The weekday being planned, Monday is 0, while the user plans the week.
    planning: Option<usize>,
    /// A workout that is not among the choices.
    other: Entity<InputState>,
    /// When the planned weekday's workout starts.
    time: Entity<InputState>,
    problem: Option<String>,
    focus: FocusHandle,
    _typing: [Subscription; 2],
}

fn today() -> Date {
    ZonedDateTime::now().date()
}

/// The Monday to Sunday that `day` falls in.
fn week_of(day: Date) -> [Date; 7] {
    let since_monday = i64::from(day.weekday().to_monday_zero_offset());
    std::array::from_fn(|ix| day.saturating_add((ix as i64 - since_monday).days()))
}

/// A number as short as it can be, such as `34.25` or `181`.
fn figure(value: f64) -> String {
    ((value * 100.0).round() / 100.0).to_string()
}

/// A change with its sign, such as `−1.2`, `+0.5` or `no change`.
fn change(from: f64, to: f64) -> String {
    let by = ((to - from) * 100.0).round() / 100.0;
    if by == 0.0 {
        "no change".to_owned()
    } else {
        format!("{}{}", if by < 0.0 { "\u{2212}" } else { "+" }, by.abs())
    }
}

/// The whole numbers the chart runs between, at least 2 apart.
fn bounds(points: &[(Date, f64)]) -> (f64, f64) {
    let low = points.iter().map(|(_, value)| *value).fold(f64::INFINITY, f64::min);
    let high = points.iter().map(|(_, value)| *value).fold(f64::NEG_INFINITY, f64::max);
    let (low, high) = (low.floor(), high.ceil());
    if high - low < 2.0 {
        (low - 1.0, high + 1.0)
    } else {
        (low, high)
    }
}

/// What `draft` becomes when `key` is typed after it. The decimal point comes by itself when the
/// number would be too high without one, so `1814` reads as 181.4.
fn typed_after(draft: &str, key: char, metric: Metric) -> String {
    let mut next = draft.to_owned();
    match key {
        '.' if draft.is_empty() || draft.contains('.') => {}
        '.' => next.push('.'),
        _ => {
            let decimals = draft.split_once('.').map_or(0, |(_, decimals)| decimals.len());
            if decimals < 2 {
                next.push(key);
            }
            if !next.contains('.') && next.parse::<f64>().is_ok_and(|value| value > metric.limits().1) {
                next.insert(next.len() - 1, '.');
            }
        }
    }
    next
}

/// How far the four buttons beside the dial move it.
fn steps(metric: Metric) -> [(&'static str, f64); 4] {
    match metric {
        Metric::Weight => [("\u{2212}1", -1.0), ("\u{2212}.1", -0.1), ("+.1", 0.1), ("+1", 1.0)],
        Metric::Around(_) => [("\u{2212}1", -1.0), ("\u{2212}.25", -0.25), ("+.25", 0.25), ("+1", 1.0)],
    }
}

/// The metric `by` places from `metric`: weight first, then the body from the neck down, and around.
fn beside(metric: Metric, by: isize) -> Metric {
    let all: Vec<Metric> = std::iter::once(Metric::Weight)
        .chain(Part::ALL.map(Metric::Around))
        .collect();
    let at = all.iter().position(|other| *other == metric).unwrap_or(0) as isize;
    all[(at + by).rem_euclid(all.len() as isize) as usize]
}

impl Fitness {
    pub fn new(database: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let other = editing::line("Something else", "", window, cx);
        let time = editing::line("any time", "", window, cx);
        let _typing = [
            cx.subscribe_in(&other, window, |this, other, event: &InputEvent, window, cx| {
                let name = editing::typed(other, cx);
                if matches!(event, InputEvent::PressEnter { .. }) && !name.is_empty() {
                    this.choose(Some(name), window, cx);
                }
            }),
            cx.subscribe_in(&time, window, |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    this.save_time(cx);
                }
            }),
        ];
        Self {
            database,
            log: Log::default(),
            day: today(),
            on_today: true,
            range: Range::Quarter,
            cell: SMALL_CELL,
            metric: Metric::Weight,
            draft: String::new(),
            last: None,
            planning: None,
            other,
            time,
            problem: None,
            focus: cx.focus_handle(),
            _typing,
        }
    }

    /// Reads the log again when the user comes to the tab, and readies the dial for typing.
    /// A number typed but not logged stays.
    pub fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reload();
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn reload(&mut self) {
        let Some(database) = &self.database else {
            return;
        };
        match Store::open(database).and_then(|store| store.fitness_log()) {
            Ok(log) => {
                self.log = log;
                self.problem = None;
            }
            Err(error) => self.problem = Some(format!("Could not read your fitness log: {error}")),
        }
    }

    /// Writes a change, then reads the log again. Returns whether the change was saved.
    fn change(&mut self, change: impl FnOnce(&mut Store) -> Result<(), StoreError>, cx: &mut Context<Self>) -> bool {
        cx.notify();
        let Some(database) = &self.database else {
            self.problem = Some("This system has no application data directory, so nothing is saved.".to_owned());
            return false;
        };
        if let Err(error) = Store::open(database).and_then(|mut store| change(&mut store)) {
            self.problem = Some(format!("Could not save your fitness log: {error}"));
            return false;
        }
        self.reload();
        true
    }

    /// The last value of `metric` up to the day on the page.
    fn latest(&self, metric: Metric) -> Option<(Date, f64)> {
        let (on, value) = self.log.values(metric).range(..=self.day).next_back()?;
        Some((*on, *value))
    }

    fn on_day(&self, metric: Metric) -> Option<f64> {
        self.log.values(metric).get(&self.day).copied()
    }

    /// What Enter would log: the typed number, or else the last one when the day has none yet.
    fn ready(&self) -> Option<f64> {
        if !self.draft.is_empty() {
            return self.metric.parse(&self.draft).ok();
        }
        match self.on_day(self.metric) {
            Some(_) => None,
            None => self.latest(self.metric).map(|(_, value)| value),
        }
    }

    /// Puts `value` on the day for the metric on the dial.
    fn log_value(&mut self, value: Option<f64>, cx: &mut Context<Self>) -> bool {
        let (metric, day, before) = (self.metric, self.day, self.on_day(self.metric));
        if !self.change(|store| store.log_metric(day, metric, value), cx) {
            return false;
        }
        self.draft.clear();
        self.last = Some(Logged {
            metric,
            day,
            before,
            now: value,
            at: Instant::now(),
        });
        true
    }

    /// Enter: logs what the dial shows. After a body part comes the next one, down to the calf.
    fn enter(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        let logged = match self.ready() {
            Some(value) => self.log_value(Some(value), cx),
            None => self.settle(cx),
        };
        if logged && self.metric != Metric::Weight {
            self.metric = beside(self.metric, 1);
        }
    }

    /// Logs a number that was typed before the user goes elsewhere. Returns false, and says why,
    /// when it cannot be logged.
    fn settle(&mut self, cx: &mut Context<Self>) -> bool {
        if self.draft.is_empty() {
            return true;
        }
        match self.metric.parse(&self.draft) {
            Ok(value) => self.log_value(Some(value), cx),
            Err(problem) => {
                self.problem = Some(problem);
                cx.notify();
                false
            }
        }
    }

    fn undo(&mut self, cx: &mut Context<Self>) {
        let Some(last) = self.last.take() else {
            return;
        };
        if self.change(|store| store.log_metric(last.day, last.metric, last.before), cx) {
            self.metric = last.metric;
            self.day = last.day;
            self.on_today = self.day == today();
            self.draft.clear();
        } else {
            self.last = Some(last);
        }
    }

    fn nudge(&mut self, by: f64, cx: &mut Context<Self>) {
        let from = self
            .metric
            .parse(&self.draft)
            .ok()
            .or(self.latest(self.metric).map(|(_, value)| value));
        if let Some(from) = from {
            let (low, high) = self.metric.limits();
            self.draft = figure((from + by).clamp(low, high));
            self.problem = None;
            cx.notify();
        }
    }

    fn pick(&mut self, metric: Metric, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window, cx);
        if self.settle(cx) {
            self.metric = metric;
            cx.notify();
        }
    }

    /// Shows another day, up to today.
    fn go(&mut self, day: Date, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window, cx);
        if self.settle(cx) {
            let today = today();
            self.day = day.min(today);
            self.on_today = self.day == today;
            cx.notify();
        }
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // A workout's name and time have their own inputs.
        if !self.focus.is_focused(window) {
            return;
        }
        let modifiers = event.keystroke.modifiers;
        let [_, (_, down), (_, up), _] = steps(self.metric);
        match event.keystroke.key.as_str() {
            "z" if modifiers.platform => self.undo(cx),
            _ if modifiers.platform || modifiers.control || modifiers.alt => return,
            "up" => self.nudge(if modifiers.shift { 1.0 } else { up }, cx),
            "down" => self.nudge(if modifiers.shift { -1.0 } else { down }, cx),
            "left" => self.pick(beside(self.metric, -1), window, cx),
            "right" => self.pick(beside(self.metric, 1), window, cx),
            "enter" => self.enter(cx),
            "backspace" => {
                self.draft.pop();
                self.problem = None;
            }
            "escape" if self.draft.is_empty() => self.metric = Metric::Weight,
            "escape" => {
                self.draft.clear();
                self.problem = None;
            }
            key => match key.chars().next() {
                Some(typed) if key.len() == 1 && (typed.is_ascii_digit() || typed == '.') => {
                    self.draft = typed_after(&self.draft, typed, self.metric);
                    self.problem = None;
                }
                _ => return,
            },
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn planned(&self, day: Date) -> Option<&Planned> {
        self.log.plan[day.weekday().to_monday_zero_offset() as usize].as_ref()
    }

    /// The workouts to pick from: the planned ones, then the ones done lately, then some to start with.
    fn choices(&self) -> Vec<String> {
        let planned = self.log.plan.iter().flatten().map(|plan| plan.name.as_str());
        let done = self.log.done.values().rev().map(String::as_str);
        let mut seen = BTreeSet::new();
        let own: Vec<_> = planned
            .chain(done)
            .filter(|name| seen.insert(name.to_lowercase()))
            .take(MOST_CHOICES)
            .map(str::to_owned)
            .collect();
        let missing = STARTERS.len().saturating_sub(own.len());
        let starters = STARTERS.iter().filter(|name| !seen.contains(&name.to_lowercase()));
        let starters: Vec<_> = starters.take(missing).map(|name| (*name).to_owned()).collect();
        own.into_iter().chain(starters).collect()
    }

    /// Marks the planned workout of `day` done, or takes the mark back.
    fn tick(&mut self, day: Date, cx: &mut Context<Self>) {
        let name = match self.log.done.get(&day) {
            Some(_) => None,
            None => self.planned(day).map(|plan| plan.name.clone()),
        };
        self.change(|store| store.log_workout(day, name.as_deref()), cx);
    }

    /// Takes a picked workout: as the plan for the weekday being planned, or as done on the day.
    /// `None` is a rest day.
    fn choose(&mut self, name: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let saved = if let Some(weekday) = self.planning {
            let at = match fitness::time_of_day(&editing::typed(&self.time, cx)) {
                Ok(at) => at,
                Err(problem) => {
                    self.problem = Some(problem);
                    cx.notify();
                    return;
                }
            };
            let mut week = self.log.plan.clone();
            week[weekday] = name.map(|name| Planned { name, at });
            self.change(|store| store.save_workout_plan(&week), cx)
        } else {
            let day = self.day;
            self.change(|store| store.log_workout(day, name.as_deref()), cx)
        };
        if saved {
            self.other.update(cx, |input, cx| input.set_value("", window, cx));
            self.focus.focus(window, cx);
            // On to the next day, so a week is a pick for each day.
            if let Some(weekday) = self.planning.filter(|weekday| *weekday < 6) {
                self.plan(weekday + 1, window, cx);
            }
        }
    }

    /// Plans `weekday` next. A weekday without a workout takes over the time of the one before it.
    fn plan(&mut self, weekday: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.planning = Some(weekday);
        if let Some(plan) = &self.log.plan[weekday] {
            let at = plan.at.map(clock).unwrap_or_default();
            self.time.update(cx, |input, cx| input.set_value(at, window, cx));
        }
        cx.notify();
    }

    /// Moves the workout of the weekday being planned to the typed time.
    fn save_time(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(weekday) = self.planning else {
            return true;
        };
        let at = match fitness::time_of_day(&editing::typed(&self.time, cx)) {
            Ok(at) => at,
            Err(problem) => {
                self.problem = Some(problem);
                cx.notify();
                return false;
            }
        };
        let mut week = self.log.plan.clone();
        match &mut week[weekday] {
            Some(plan) if plan.at != at => plan.at = at,
            _ => return true,
        }
        self.change(|store| store.save_workout_plan(&week), cx)
    }

    fn head(&self, today: Date, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let week = week_of(self.day);
        let step = |id: &'static str, name: &'static str, face: &'static str, by: i64, cx: &mut Context<Self>| {
            ui::button(id, name, ui::quiet_face(face, palette))
                .on_click(
                    cx.listener(move |this, _, window, cx| this.go(this.day.saturating_add(by.days()), window, cx)),
                )
                .into_any_element()
        };
        let (from, to) = (week[0], week[6]);
        let mut said = if from.month() == to.month() {
            format!("{} \u{2013} {}", from.strftime("%b %-d"), to.day())
        } else {
            format!("{} \u{2013} {}", from.strftime("%b %-d"), to.strftime("%b %-d"))
        };
        if to.year() != today.year() && from.year() != today.year() {
            said += &format!(", {}", to.year());
        }
        h_flex()
            .flex_none()
            .w_full()
            .max_w(px(1060.))
            .px(px(24.))
            .h(px(68.))
            .gap(px(8.))
            .child(ui::serif("Fitness").text_size(px(30.)).line_height(px(36.)))
            .child(div().flex_1())
            .children((self.day != today).then(|| {
                ui::button("day-today", "Go to today", ui::quiet_face("today", palette))
                    .on_click(cx.listener(|this, _, window, cx| this.go(self::today(), window, cx)))
            }))
            .child(step("week-before", "Week before", "‹", -7, cx))
            .child(
                div()
                    .min_w(px(110.))
                    .text_center()
                    .child(ui::caps(said).text_color(palette.ink)),
            )
            .child(if to < today {
                step("week-after", "Week after", "›", 7, cx)
            } else {
                ui::boxed("›", palette.faint)
                    .px(px(7.))
                    .py(px(2.))
                    .opacity(0.4)
                    .into_any_element()
            })
    }

    fn week_panel(&self, today: Date, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let week = week_of(self.day);
        let planned = self.log.plan.iter().flatten().count();
        let done = week.iter().filter(|day| self.log.done.contains_key(day)).count();
        let title = match (self.planning, planned) {
            (Some(_), _) => "Every week".to_owned(),
            (None, 0) => format!("Workouts · {done} done"),
            (None, _) => format!("Workouts · {done} done · {planned} planned"),
        };
        let plan = if self.planning.is_some() {
            ui::button("plan-done", "Done planning", ui::primary_face("done", None, palette))
                .on_click(cx.listener(|this, _, window, cx| {
                    if this.save_time(cx) {
                        this.planning = None;
                        this.problem = None;
                        this.focus.focus(window, cx);
                        cx.notify();
                    }
                }))
                .into_any_element()
        } else {
            let face = if planned == 0 {
                ui::primary_face("plan your week", None, palette)
            } else {
                ui::quiet_face("change plan", palette)
            };
            ui::button("plan-week", "Plan your week", face)
                .on_click(cx.listener(|this, _, window, cx| {
                    let first = this.log.plan.iter().all(Option::is_none);
                    let today = this.day.weekday().to_monday_zero_offset() as usize;
                    this.plan(if first { 0 } else { today }, window, cx);
                }))
                .into_any_element()
        };
        let days = week
            .into_iter()
            .enumerate()
            .map(|(ix, day)| self.day_tile(ix, day, today, palette, cx));
        panel(palette)
            .flex_none()
            .child(heading(&title, palette).child(plan))
            .child(
                h_flex()
                    .items_stretch()
                    .border_t_1()
                    .border_b_1()
                    .border_color(palette.line)
                    .children(days),
            )
            .child(self.picker(today, palette, cx))
    }

    /// One day of the week. A click shows the day, and its box marks the workout done.
    fn day_tile(&self, ix: usize, day: Date, today: Date, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let planning = self.planning.is_some();
        let done = self.log.done.get(&day).filter(|_| !planning);
        let planned = self.planned(day);
        let chosen = self.planning.map_or(day == self.day, |weekday| weekday == ix);
        let name = done.or(planned.map(|plan| &plan.name));
        let said = name.map_or("Rest", String::as_str).to_owned();
        let missed = done.is_none() && day < today && !planning;
        let color = match name {
            Some(_) if missed => palette.muted,
            Some(_) => palette.ink,
            None => palette.faint,
        };
        let weekday = day.strftime("%a").to_string();
        let filled = palette.signal(Signal::Done);
        let hover = palette.ink;
        let tick = (!planning && day <= today && name.is_some()).then(|| {
            let face = div()
                .size(px(16.))
                .border_1()
                .border_color(if done.is_some() { filled } else { palette.muted })
                .when(done.is_some(), |tick| tick.bg(filled))
                .hover(move |tick| tick.border_color(hover));
            let state = if done.is_some() { "done" } else { "not done" };
            ui::button(("workout-done", ix), format!("{weekday} {said} {state}"), face)
                .on_click(cx.listener(move |this, _, _, cx| this.tick(day, cx)))
        });
        let at = planned.and_then(|plan| plan.at).filter(|_| done.is_none()).map(clock);
        let weight = self.log.weights.get(&day).filter(|_| !planning);
        let top = if planning {
            weekday.clone()
        } else {
            format!("{weekday} {}", day.day())
        };
        let accent = palette.accent;
        let live = planning || day <= today;
        let tile = v_flex()
            .relative()
            .flex_1()
            .min_w_0()
            .h(px(94.))
            .px(px(11.))
            .py(px(10.))
            .when(ix > 0, |tile| tile.border_l_1().border_color(palette.line))
            .when(chosen, |tile| tile.bg(accent).children(ui::brackets(palette.ink)))
            .when(live, |tile| tile.hover(move |tile| tile.bg(accent)))
            .child(
                h_flex()
                    .h(px(16.))
                    .justify_between()
                    .child(ui::caps(top).text_color(if day == today && !planning {
                        palette.ink
                    } else {
                        palette.muted
                    }))
                    .children(tick),
            )
            .child(ui::serif(said).mt(px(8.)).truncate().text_color(color))
            .child(div().flex_1())
            .child(
                ui::caps(match (weight, at) {
                    (Some(weight), _) => format!("{} lb", figure(*weight)),
                    (None, Some(at)) => at,
                    (None, None) => String::new(),
                })
                .truncate()
                .text_color(palette.muted),
            );
        if !live {
            return tile.into_any_element();
        }
        let label = if planning {
            format!("Plan {}", weekday_name(ix))
        } else {
            format!("Show {}", day.strftime("%A, %b %-d"))
        };
        ui::button(("day", ix), label, tile)
            .on_click(cx.listener(move |this, _, window, cx| {
                if this.planning.is_none() {
                    this.go(day, window, cx);
                } else if this.save_time(cx) {
                    this.plan(ix, window, cx);
                }
            }))
            .into_any_element()
    }

    /// The workouts to pick from, for the day on the page or for the weekday being planned.
    fn picker(&self, today: Date, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let current = match self.planning {
            Some(weekday) => self.log.plan[weekday].as_ref().map(|plan| &plan.name),
            None => self.log.done.get(&self.day),
        };
        let asked = match self.planning {
            Some(weekday) => format!("Every {} at", weekday_name(weekday)),
            None if self.day == today => "What did you do today?".to_owned(),
            None => format!("What did you do on {}?", self.day.strftime("%A")),
        };
        let planning = self.planning.is_some();
        let lit = if planning {
            palette.ink
        } else {
            palette.signal(Signal::Done)
        };
        let choice = |on: bool, text: &str| {
            let (ink, accent) = (palette.ink, palette.accent);
            ui::caps(text)
                .flex_none()
                .px(px(10.))
                .py(px(5.))
                .rounded(px(2.))
                .border_1()
                .border_color(if on { lit } else { palette.line })
                .text_color(if on { lit } else { palette.ink })
                .when(on, |face| face.bg(accent))
                .hover(move |face| face.border_color(ink.opacity(0.65)).bg(accent))
        };
        let names = self.choices();
        let picks = names.into_iter().enumerate().map(|(ix, name)| {
            let on = current.is_some_and(|current| current.eq_ignore_ascii_case(&name));
            ui::button(("workout", ix), name.clone(), choice(on, &name))
                .on_click(cx.listener(move |this, _, window, cx| {
                    // A second click on a done workout takes it back.
                    let name = (planning || !on).then(|| name.clone());
                    this.choose(name, window, cx);
                }))
                .into_any_element()
        });
        let picks: Vec<_> = picks.collect();
        h_flex()
            .flex_wrap()
            .gap(px(6.))
            .px(px(18.))
            .py(px(10.))
            .child(ui::serif(asked).mr(px(8.)))
            .when(planning, |row| {
                row.child(
                    div()
                        .w(px(94.))
                        .mr(px(8.))
                        .child(Input::new(&self.time).id("plan-time").aria_label("Time of day")),
                )
            })
            .children(picks)
            .when(planning, |row| {
                row.child(
                    ui::button("workout-rest", "Rest", choice(current.is_none(), "Rest"))
                        .on_click(cx.listener(|this, _, window, cx| this.choose(None, window, cx))),
                )
            })
            .child(
                div().w(px(150.)).child(
                    Input::new(&self.other)
                        .id("workout-other")
                        .aria_label("Another workout"),
                ),
            )
    }

    /// The values the chart covers, oldest first, up to the day on the page.
    fn points(&self) -> Vec<(Date, f64)> {
        let from = self.day.saturating_sub(i64::from(self.range.days() - 1).days());
        self.log
            .values(self.metric)
            .range(from..=self.day)
            .map(|(on, value)| (*on, *value))
            .collect()
    }

    /// The one place a number goes in, with how the metric has moved below it.
    fn dial_panel(&self, today: Date, focused: bool, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let metric = self.metric;
        let unit = metric.unit();
        let ranges = h_flex().gap(px(2.)).children(Range::ALL.map(|range| {
            let days = range.days();
            ui::button(
                SharedString::from(format!("range-{days}")),
                format!("Last {days} days"),
                ui::tab_face(format!("{days} d"), self.range == range, palette),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.range = range;
                cx.notify();
            }))
        }));
        let on = if self.day == today {
            "today".to_owned()
        } else {
            self.day.strftime("%a, %b %-d").to_string()
        };
        let title = h_flex()
            .gap(px(8.))
            .children((metric != Metric::Weight).then(|| {
                ui::button("dial-weight", "Back to weight", ui::quiet_face("‹ weight", palette))
                    .on_click(cx.listener(|this, _, window, cx| this.pick(Metric::Weight, window, cx)))
            }))
            .child(ui::caps(format!("{} · {on}", metric.name())).text_color(palette.ink));

        let latest = self.latest(metric);
        let kept = self.on_day(metric);
        let (shown, color) = match (&*self.draft, latest) {
            ("", None) => ("--".to_owned(), palette.faint),
            // The last value waits there until the day has its own.
            ("", Some((_, value))) => (
                self.landing(metric, value),
                if kept.is_some() { palette.ink } else { palette.faint },
            ),
            (draft, _) => (draft.to_owned(), palette.ink),
        };
        let caret = focused && motion::now().fract() < 0.6;
        let points = self.points();
        let before = self.log.values(metric).range(..self.day).next_back();
        let against = if self.draft.is_empty() {
            kept
        } else {
            metric.parse(&self.draft).ok()
        };
        let note = match (against, before) {
            (Some(now), Some((on, value))) => format!("{} since {}", change(*value, now), on.strftime("%b %-d")),
            (None, Some((on, _))) => format!("on {}", on.strftime("%b %-d")),
            (_, None) => String::new(),
        };
        let number = h_flex()
            .id("dial")
            .test_support()
            .role(gpui_kit::Role::Label)
            .aria_label(format!("{} {shown} {unit}", metric.name()))
            .items_end()
            .gap(px(4.))
            .h(px(60.))
            .child(
                div()
                    .font_family(ui::DOTS)
                    .font_weight(FontWeight::BLACK)
                    .text_size(px(60.))
                    .line_height(px(60.))
                    .text_color(color)
                    .child(shown),
            )
            .child(
                div()
                    .mb(px(7.))
                    .w(px(4.))
                    .h(px(42.))
                    .when(caret, |line| line.bg(palette.signal(Signal::Yours))),
            )
            .child(
                v_flex()
                    .ml(px(6.))
                    .pb(px(7.))
                    .child(ui::caps(unit))
                    .child(ui::caps(note).text_color(palette.muted)),
            );

        let nudges = h_flex()
            .gap(px(4.))
            .children(steps(metric).into_iter().enumerate().map(|(ix, (face, by))| {
                let name = format!("{} {}", if by < 0.0 { "Less" } else { "More" }, by.abs());
                ui::button(
                    ("nudge", ix),
                    name,
                    ui::quiet_face(face, palette).min_w(px(36.)).py(px(5.)).text_center(),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.focus.focus(window, cx);
                    this.nudge(by, cx);
                }))
            }));
        let act = match (self.ready(), kept) {
            (Some(value), _) => {
                let said = format!("Log {}", figure(value));
                ui::button("log", said.clone(), ui::primary_face(said, Some("↵"), palette))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.focus.focus(window, cx);
                        this.enter(cx);
                    }))
                    .into_any_element()
            }
            (None, Some(_)) if self.draft.is_empty() => h_flex()
                .gap(px(10.))
                .child(ui::caps("logged").text_color(palette.signal(Signal::Done)))
                .child(
                    ui::button("remove", "Remove this value", ui::quiet_face("remove", palette)).on_click(cx.listener(
                        |this, _, window, cx| {
                            this.focus.focus(window, cx);
                            this.log_value(None, cx);
                        },
                    )),
                )
                .into_any_element(),
            _ => div().into_any_element(),
        };
        let below = match &self.last {
            Some(last) => {
                let said = match last.now {
                    Some(value) => format!("{} {} logged", last.metric.name(), figure(value)),
                    None => format!("{} removed", last.metric.name()),
                };
                h_flex()
                    .gap(px(10.))
                    .child(ui::caps(said).text_color(palette.muted))
                    .child(
                        ui::button("undo", "Undo", ui::quiet_face("undo ⌘Z", palette)).on_click(cx.listener(
                            |this, _, window, cx| {
                                this.focus.focus(window, cx);
                                this.undo(cx);
                            },
                        )),
                    )
            }
            None => h_flex().child(ui::caps("just type · ↑ ↓ to nudge").text_color(palette.muted)),
        };
        panel(palette).child(heading_with(title).child(ranges)).child(
            v_flex()
                .px(px(18.))
                .pb(px(14.))
                .gap(px(10.))
                .child(number)
                .child(h_flex().h(px(28.)).justify_between().child(nudges).child(act))
                .child(below.h(px(22.)))
                .child(div().h(px(2.)))
                .child(self.chart(&points, palette)),
        )
    }

    /// `value` as text. Its figures run for a moment right after it was logged.
    fn landing(&self, metric: Metric, value: f64) -> String {
        let settled = figure(value);
        match &self.last {
            Some(last) if last.metric == metric && last.day == self.day && last.now == Some(value) => {
                ui::landing_figures(&settled, last.at.elapsed().as_secs_f32())
            }
            _ => settled,
        }
    }

    fn body_height(&self) -> f32 {
        self.cell * body::ROWS as f32
    }

    fn plot_height(&self) -> f32 {
        self.body_height() - ABOVE_CHART
    }

    fn chart(&self, points: &[(Date, f64)], palette: &Palette) -> AnyElement {
        if points.is_empty() {
            return v_flex()
                .h(px(self.plot_height() + 20.))
                .justify_center()
                .child(
                    ui::serif(format!(
                        "No {} logged in these {} days.",
                        self.metric.name(),
                        self.range.days()
                    ))
                    .text_color(palette.muted),
                )
                .into_any_element();
        }
        let days = self.range.days();
        let start = self.day.saturating_sub(i64::from(days - 1).days());
        let (low, high) = bounds(points);
        let at = |(on, value): &(Date, f64)| {
            let across = (*on - start).get_days() as f32 / (days - 1) as f32;
            (across, ((high - value) / (high - low)) as f32)
        };
        let places: Vec<(f32, f32)> = points.iter().map(at).collect();
        let ink = palette.ink;
        let line = {
            let places = places.clone();
            canvas(
                |_, _, _| (),
                move |bounds, (), window, _| {
                    let mut path = PathBuilder::stroke(px(2.));
                    for (ix, (across, down)) in places.iter().enumerate() {
                        let to = point(
                            bounds.origin.x + bounds.size.width * *across,
                            bounds.origin.y + bounds.size.height * *down,
                        );
                        if ix == 0 {
                            path.move_to(to);
                        } else {
                            path.line_to(to);
                        }
                    }
                    if places.len() > 1
                        && let Ok(path) = path.build()
                    {
                        window.paint_path(path, ink.opacity(0.55));
                    }
                },
            )
            .absolute()
            .size_full()
        };
        let last = points.len() - 1;
        let marked = points.len() <= MOST_MARKS;
        // Each value answers the pointer over the whole height of the chart.
        let hits = points
            .iter()
            .zip(places)
            .enumerate()
            .map(|(ix, ((on, value), (across, down)))| {
                let said = format!(
                    "{} · {} {}",
                    on.strftime("%a, %b %-d"),
                    figure(*value),
                    self.metric.unit()
                );
                let said = SharedString::from(said);
                let tip = said.clone();
                let group = SharedString::from(format!("logged-{ix}"));
                div()
                    .id(("logged", ix))
                    .test_support()
                    .role(gpui_kit::Role::Label)
                    .aria_label(said)
                    .group(group.clone())
                    .absolute()
                    .top_0()
                    .left(relative(across))
                    .ml(px(-8.))
                    .w(px(16.))
                    .h_full()
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .child(
                        div()
                            .absolute()
                            .top(relative(down))
                            .left(px(4.))
                            .mt(px(-4.))
                            .size(px(8.))
                            .when(marked || ix == last, |mark| mark.bg(ink))
                            .group_hover(group, move |mark| mark.bg(ink)),
                    )
            });
        let rule = || div().absolute().left_0().w_full().h(px(1.)).bg(palette.line);
        let label = |text: String| ui::caps(text).text_color(palette.muted);
        v_flex()
            .gap(px(6.))
            .child(
                h_flex()
                    .items_stretch()
                    .gap(px(12.))
                    .h(px(self.plot_height()))
                    .child(
                        v_flex()
                            .flex_none()
                            .w(px(28.))
                            .items_end()
                            .justify_between()
                            .child(label(figure(high)).mt(px(-7.)))
                            .child(label(figure(low)).mb(px(-7.))),
                    )
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .mr(px(8.))
                            .child(rule().top_0())
                            .child(rule().bottom_0())
                            .child(line)
                            .children(hits),
                    ),
            )
            .child(
                h_flex()
                    .justify_between()
                    .pl(px(40.))
                    .pr(px(8.))
                    .child(label(start.strftime("%b %-d").to_string()))
                    .child(label(self.day.strftime("%b %-d").to_string())),
            )
            .into_any_element()
    }

    /// The body, with every part's last measurement beside it. A click on either puts it on the dial.
    fn body_panel(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let picked = match self.metric {
            Metric::Weight => None,
            Metric::Around(part) => Some(part),
        };
        let start = match picked {
            None => ui::button(
                "measure",
                "Measure from the neck down",
                ui::quiet_face("measure all", palette),
            )
            .on_click(cx.listener(|this, _, window, cx| this.pick(Metric::Around(Part::Neck), window, cx)))
            .into_any_element(),
            Some(part) => {
                let place = Part::ALL.iter().position(|other| *other == part).unwrap_or(0) + 1;
                ui::caps(format!("{place} of {}", Part::ALL.len()))
                    .text_color(palette.muted)
                    .into_any_element()
            }
        };
        let column = |parts: [Part; 4], cx: &mut Context<Self>| {
            v_flex()
                .flex_1()
                .min_w_0()
                .max_w(px(LABEL_WIDTH))
                .h(px(self.body_height()))
                .children(parts.map(|part| self.part_label(part, picked == Some(part), palette, cx)))
        };
        let left = column(LEFT, cx);
        let right = column(RIGHT, cx);
        panel(palette)
            .child(heading("Measurements · inches", palette).child(start))
            .child(
                h_flex()
                    .relative()
                    .flex_1()
                    .justify_center()
                    .px(px(10.))
                    .pb(px(14.))
                    .child(left)
                    .child(self.figure(picked, palette, cx))
                    .child(right),
            )
    }

    fn part_label(&self, part: Part, picked: bool, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let metric = Metric::Around(part);
        let before = self.log.values(metric).range(..self.day).next_back();
        let now = self.on_day(metric);
        let (value, note) = match (now, before) {
            (Some(now), Some((_, before))) => (self.landing(metric, now), change(*before, now)),
            (Some(now), None) => (self.landing(metric, now), "first".to_owned()),
            (None, Some((on, value))) => (figure(*value), on.strftime("%b %-d").to_string()),
            (None, None) => ("--".to_owned(), String::new()),
        };
        let accent = palette.accent;
        let face = v_flex()
            .relative()
            .flex_1()
            .justify_center()
            .px(px(8.))
            .when(picked, |face| face.bg(accent).children(ui::brackets(palette.ink)))
            .hover(move |face| face.bg(accent))
            .child(ui::caps(part.as_str()).text_color(if picked { palette.ink } else { palette.muted }))
            .child(
                h_flex()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(px(15.))
                            .line_height(px(20.))
                            .text_color(if now.is_some() { palette.ink } else { palette.muted })
                            .child(value.clone()),
                    )
                    // Measured on the day on the page.
                    .children(now.map(|_| ui::square(palette.signal(Signal::Done)))),
            )
            .child(ui::caps(note).truncate().text_color(palette.faint));
        ui::button(
            SharedString::from(format!("part-{}", part.as_str())),
            format!("{} {value}", capitalized(part.as_str())),
            face,
        )
        .on_click(cx.listener(move |this, _, window, cx| this.pick(metric, window, cx)))
        .into_any_element()
    }

    fn figure(&self, picked: Option<Part>, palette: &Palette, cx: &mut Context<Self>) -> Div {
        // The lines to the labels reach a little past the body on both sides.
        const REACH: f32 = 14.0;
        let (cell, height) = (self.cell, self.body_height());
        let ink = palette.ink;
        let yours = palette.signal(Signal::Yours);
        let line = palette.muted.opacity(0.5);
        let shade = |part: Option<Part>| match part {
            Some(part) if picked == Some(part) => yours,
            Some(part) if self.on_day(Metric::Around(part)).is_some() => ink.opacity(0.85),
            Some(_) => ink.opacity(0.38),
            None => ink.opacity(0.16),
        };
        let cells: Vec<_> = body::cells()
            .map(|(column, row, part)| (column, row, shade(part)))
            .collect();
        let width = cell * body::COLUMNS as f32;
        let drawing = canvas(
            |_, _, _| (),
            move |bounds, (), window, _| {
                for (parts, from_right) in [(LEFT, false), (RIGHT, true)] {
                    for (ix, part) in parts.into_iter().enumerate() {
                        let (column, row) = body::anchor(part, from_right);
                        let label = height * (ix as f32 + 0.5) / parts.len() as f32;
                        let (edge, bend, to) = if from_right {
                            (width + 2.0 * REACH, width + REACH + 5.0, REACH + column * cell)
                        } else {
                            (0.0, REACH - 5.0, REACH + column * cell)
                        };
                        let at = |x: f32, y: f32| point(bounds.origin.x + px(x), bounds.origin.y + px(y));
                        let mut path = PathBuilder::stroke(px(1.));
                        path.move_to(at(edge, label));
                        path.line_to(at(bend, label));
                        path.line_to(at(bend, row * cell));
                        path.line_to(at(to, row * cell));
                        if let Ok(path) = path.build() {
                            window.paint_path(path, if picked == Some(part) { yours } else { line });
                        }
                    }
                }
                for (column, row, color) in &cells {
                    let place = (REACH + *column as f32 * cell, *row as f32 * cell);
                    motion::cell(bounds.origin, place, cell - 1.0, *color, window);
                }
            },
        )
        .absolute()
        .size_full();
        let hits = Part::ALL.into_iter().enumerate().flat_map(|(ix, part)| {
            body::runs(part)
                .into_iter()
                .enumerate()
                .map(move |(run, (column, row, length))| (ix * 100 + run, part, column, row, length))
        });
        let hits: Vec<_> = hits
            .map(|(id, part, column, row, length)| {
                let face = div()
                    .absolute()
                    .left(px(REACH + column as f32 * cell))
                    .top(px(row as f32 * cell))
                    .w(px(length as f32 * cell))
                    .h(px(cell));
                ui::button(("body", id), capitalized(part.as_str()), face)
                    .on_click(cx.listener(move |this, _, window, cx| this.pick(Metric::Around(part), window, cx)))
                    .into_any_element()
            })
            .collect();
        div()
            .relative()
            .flex_none()
            .w(px(width + 2.0 * REACH))
            .h(px(height))
            .child(drawing)
            .children(hits)
    }
}

/// A time as the user reads it, such as `6:30 PM`.
fn clock(at: jiff::civil::Time) -> String {
    at.strftime("%-I:%M %p").to_string()
}

/// The name of a weekday counted from Monday, which is 0.
fn weekday_name(ix: usize) -> String {
    let weekday = Weekday::from_monday_zero_offset(ix as i8).expect("a week has seven days");
    format!("{weekday:?}")
}

fn capitalized(word: &str) -> String {
    word[..1].to_uppercase() + &word[1..]
}

fn panel(palette: &Palette) -> Div {
    v_flex()
        .flex_1()
        .min_w_0()
        .bg(palette.surface)
        .rounded(px(4.))
        .border_1()
        .border_color(palette.line)
}

fn heading(label: &str, palette: &Palette) -> Div {
    heading_with(ui::caps(label).min_w_0().truncate().text_color(palette.muted))
}

fn heading_with(title: Div) -> Div {
    h_flex()
        .flex_none()
        .justify_between()
        .gap(px(8.))
        .h(px(44.))
        .px(px(18.))
        .child(title)
}

impl Render for Fitness {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Palette::of(cx);
        let today = today();
        // A new day starts. A number typed before midnight stays with the day it was typed on.
        if self.on_today && self.draft.is_empty() {
            self.day = today;
        }
        let room = window.viewport_size();
        self.cell = if room.width >= px(ROOMY.0) && room.height >= px(ROOMY.1) {
            LARGE_CELL
        } else {
            SMALL_CELL
        };
        let focused = self.focus.is_focused(window);
        let problem = self.problem.clone().map(|problem| {
            div()
                .id("fitness-problem")
                .test_support()
                .role(gpui_kit::Role::Label)
                .aria_label(problem.clone())
                .child(ui::serif(problem).text_color(palette.signal(Signal::Failed)))
        });
        v_flex()
            .id("life")
            .size_full()
            .items_center()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .child(self.head(today, &palette, cx))
            .child(
                v_flex()
                    .id("fitness")
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .overflow_y_scroll()
                    .items_center()
                    .child(
                        v_flex()
                            .flex_none()
                            .w_full()
                            .max_w(px(1060.))
                            .px(px(24.))
                            .pb(px(20.))
                            .gap(px(14.))
                            .children(problem)
                            .child(self.week_panel(today, &palette, cx))
                            .child(
                                h_flex()
                                    .items_stretch()
                                    .gap(px(14.))
                                    .child(self.dial_panel(today, focused, &palette, cx))
                                    .child(self.body_panel(&palette, cx)),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AnyWindowHandle, AppContext as _, TestAppContext, WindowOptions};
    use jiff::civil::{date, time};

    use super::*;

    fn open(database: &std::path::Path, cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<Fitness>) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let database = database.to_owned();
        let (window, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Fitness::new(Some(database), window, cx))
            })
            .expect("the test window opens")
        });
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| view.open(window, cx))
        })
        .unwrap();
        (window, view)
    }

    fn act(window: AnyWindowHandle, cx: &mut TestAppContext, act: impl FnOnce(&mut Window, &mut gpui_kit::App)) {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            act(window, cx);
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
    }

    fn keys(window: AnyWindowHandle, keys: &str, cx: &mut TestAppContext) {
        for key in keys.split(' ') {
            act(window, cx, |window, cx| window.press(key, cx));
        }
    }

    fn click(window: AnyWindowHandle, id: impl Into<gpui_kit::ElementId>, cx: &mut TestAppContext) {
        let id = id.into();
        act(window, cx, |window, cx| window.click(id, cx));
    }

    fn write(window: AnyWindowHandle, id: &'static str, text: &str, cx: &mut TestAppContext) {
        act(window, cx, |window, cx| {
            window.click(id, cx);
            window.render_frame(cx);
            window.press("cmd-a", cx);
            window.input(text, cx);
        });
    }

    fn label(window: AnyWindowHandle, id: impl Into<gpui_kit::ElementId>, cx: &mut TestAppContext) -> Option<String> {
        let id = id.into();
        let mut label = None;
        act(window, cx, |window, _| {
            label = window
                .try_find(id)
                .map(|found| found.label().unwrap_or_default().to_owned());
        });
        label
    }

    #[test]
    fn a_week_runs_from_monday_to_sunday_across_months() {
        let week = week_of(date(2027, 1, 3));
        assert_eq!((week[0], week[6]), (date(2026, 12, 28), date(2027, 1, 3)));
        assert_eq!(week_of(week[0]), week);
    }

    #[test]
    fn changes_carry_a_sign_and_the_chart_never_goes_flat() {
        assert_eq!(change(182.0, 180.8), "\u{2212}1.2");
        assert_eq!(change(34.0, 34.25), "+0.25");
        assert_eq!(change(34.0, 34.0), "no change");
        let day = date(2026, 12, 26);
        assert_eq!(bounds(&[(day, 181.0)]), (180.0, 182.0));
        assert_eq!(bounds(&[(day, 181.4), (day, 185.2)]), (181.0, 186.0));
    }

    #[test]
    fn the_decimal_point_comes_by_itself() {
        let typed = |keys: &str, metric| {
            keys.chars()
                .fold(String::new(), |draft, key| typed_after(&draft, key, metric))
        };
        assert_eq!(typed("1814", Metric::Weight), "181.4");
        assert_eq!(typed("181.4", Metric::Weight), "181.4");
        assert_eq!(typed("18145678", Metric::Weight), "181.45");
        let waist = Metric::Around(Part::Waist);
        assert_eq!(typed("3375", waist), "33.75");
        assert_eq!(typed(".9..5", waist), "9.5");
    }

    #[test]
    fn the_metrics_run_from_weight_down_the_body_and_around() {
        assert_eq!(beside(Metric::Weight, 1), Metric::Around(Part::Neck));
        assert_eq!(beside(Metric::Around(Part::Calf), 1), Metric::Weight);
        assert_eq!(beside(Metric::Weight, -1), Metric::Around(Part::Calf));
    }

    #[gpui_kit::test]
    fn a_weight_takes_only_digits_and_enter(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let (window, view) = open(&database, cx);
        let weights = || Store::open(&database).unwrap().fitness_log().unwrap().weights;
        let now = cx.update(|cx| view.read(cx).day);

        assert_eq!(label(window, "log", cx), None, "nothing to log yet");
        keys(window, "1 8 1 4", cx);
        assert_eq!(label(window, "log", cx).as_deref(), Some("Log 181.4"));
        keys(window, "enter", cx);
        assert_eq!(weights(), BTreeMap::from([(now, 181.4)]));
        // The arrows start from the last value, and undo goes back to it.
        keys(window, "down down shift-up enter", cx);
        assert_eq!(weights(), BTreeMap::from([(now, 182.2)]));
        keys(window, "cmd-z", cx);
        assert_eq!(weights(), BTreeMap::from([(now, 181.4)]));
        click(window, "remove", cx);
        assert!(weights().is_empty());
        click(window, "undo", cx);
        assert_eq!(weights(), BTreeMap::from([(now, 181.4)]));
    }

    #[gpui_kit::test]
    fn a_typed_number_goes_on_the_day_it_was_typed_for(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let (window, view) = open(&database, cx);
        let weights = || Store::open(&database).unwrap().fitness_log().unwrap().weights;
        let now = cx.update(|cx| view.read(cx).day);
        let before = now.saturating_sub(7.days());

        click(window, "week-before", cx);
        keys(window, "1 8 2", cx);
        // Going elsewhere logs it.
        click(window, "day-today", cx);
        assert_eq!(weights(), BTreeMap::from([(before, 182.0)]));
        assert_eq!(cx.update(|cx| view.read(cx).day), now);
        // The last weight waits on the dial, and one key logs it for today.
        assert_eq!(label(window, "log", cx).as_deref(), Some("Log 182"));

        // Half a number stays where it is and says why.
        keys(window, "1 8", cx);
        click(window, "week-before", cx);
        assert!(label(window, "fitness-problem", cx).unwrap().contains("18"));
        assert_eq!(cx.update(|cx| view.read(cx).day), now);
        keys(window, "escape", cx);
        assert_eq!(label(window, "fitness-problem", cx), None);
        assert_eq!(weights(), BTreeMap::from([(before, 182.0)]));
    }

    #[gpui_kit::test]
    fn enter_walks_down_the_body(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let (window, view) = open(&database, cx);
        let now = cx.update(|cx| view.read(cx).day);

        click(window, "measure", cx);
        keys(window, "1 5 2 5 enter", cx);
        assert_eq!(cx.update(|cx| view.read(cx).metric), Metric::Around(Part::Shoulders));
        // A part is picked by its label or on the body itself, and one can be passed over.
        click(window, "part-waist", cx);
        keys(window, "3 3 7 5 right 3 9 enter", cx);
        click(window, ("body", 700usize), cx);
        keys(window, "1 5 enter", cx);
        assert_eq!(cx.update(|cx| view.read(cx).metric), Metric::Weight);
        let measured = Store::open(&database).unwrap().fitness_log().unwrap().measurements;
        let on = |inches| BTreeMap::from([(now, inches)]);
        assert_eq!(
            measured,
            BTreeMap::from([
                (Part::Neck, on(15.25)),
                (Part::Waist, on(33.75)),
                (Part::Hips, on(39.0)),
                (Part::Calf, on(15.0)),
            ])
        );
    }

    #[gpui_kit::test]
    fn a_week_is_planned_with_a_pick_for_each_day(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let (window, view) = open(&database, cx);
        let log = || Store::open(&database).unwrap().fitness_log().unwrap();
        let now = cx.update(|cx| view.read(cx).day);
        let monday = week_of(now)[0];
        let planned = |name: &str| {
            Some(Planned {
                name: name.into(),
                at: Some(time(18, 30, 0, 0)),
            })
        };

        click(window, "plan-week", cx);
        write(window, "plan-time", "6:30 pm", cx);
        // Push, then a rest day, then one that is not among the choices. The time carries over.
        click(window, ("workout", 0usize), cx);
        click(window, "workout-rest", cx);
        write(window, "workout-other", "Climbing", cx);
        keys(window, "enter", cx);
        assert_eq!(log().plan[..3], [planned("Push"), None, planned("Climbing")]);
        assert_eq!(cx.update(|cx| view.read(cx).planning), Some(3));

        // A time that makes no sense is not taken, and planning stays open.
        click(window, ("day", 0usize), cx);
        write(window, "plan-time", "evening", cx);
        click(window, "plan-done", cx);
        assert!(label(window, "fitness-problem", cx).unwrap().contains("evening"));
        write(window, "plan-time", "7 am", cx);
        click(window, "plan-done", cx);
        assert_eq!(log().plan[0].as_ref().unwrap().at, Some(time(7, 0, 0, 0)));

        // Monday is always this week and never still to come.
        assert_eq!(
            label(window, ("workout-done", 0usize), cx).as_deref(),
            Some("Mon Push not done")
        );
        click(window, ("workout-done", 0usize), cx);
        assert_eq!(log().done, BTreeMap::from([(monday, "Push".to_owned())]));
        click(window, ("workout-done", 0usize), cx);
        assert!(log().done.is_empty());

        // Something else than the plan, picked and taken back.
        click(window, ("day", 0usize), cx);
        click(window, ("workout", 1usize), cx);
        assert_eq!(log().done, BTreeMap::from([(monday, "Climbing".to_owned())]));
        click(window, ("workout", 1usize), cx);
        assert!(log().done.is_empty());
    }
}
