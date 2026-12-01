//! The activity log: what Maverick and the user did with each posting, the newest first.

use gpui_kit::component::list::{List, ListDelegate, ListEvent, ListItem, ListState};
use gpui_kit::component::{IndexPath, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Div, ElementId, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div, px,
};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use maverick_core::jobs::{Activity, ActivityKind};

use crate::browser::Browser;
use crate::ui::{self, Palette, Signal};

/// The word and the signal an entry's kind shows with.
pub fn shown_kind(kind: ActivityKind) -> (&'static str, Option<Signal>) {
    match kind {
        ActivityKind::Decided => ("you", None),
        ActivityKind::Opened => ("opened", None),
        ActivityKind::Filled => ("filled", Some(Signal::Model)),
        ActivityKind::Submitted => ("pressed submit", Some(Signal::Model)),
        ActivityKind::Applied => ("applied", Some(Signal::Done)),
        ActivityKind::Waits => ("needs you", Some(Signal::Yours)),
        ActivityKind::Failed => ("failed", Some(Signal::Failed)),
    }
}

fn kind_chip(kind: ActivityKind, palette: &Palette) -> Div {
    match shown_kind(kind) {
        (word, Some(signal)) => ui::chip(signal, word, palette),
        (word, None) => ui::boxed(word, palette.muted),
    }
}

/// When, in the user's time zone, such as `Nov 26, 4:12 PM`.
pub fn when(at: Timestamp) -> String {
    at.to_zoned_datetime(TimeZone::system())
        .strftime("%b %-d, %-I:%M %p")
        .to_string()
}

/// Entries whose title, address, kind or text holds every word of the query, in any order.
pub fn matching(entries: &[Activity], query: &str) -> Vec<Activity> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    entries
        .iter()
        .filter(|entry| {
            let text = format!(
                "{} {} {} {} {}",
                entry.title,
                entry.address,
                shown_kind(entry.kind).0,
                entry.what,
                entry.detail
            )
            .to_lowercase();
            words.iter().all(|word| text.contains(word))
        })
        .cloned()
        .collect()
}

/// A posting's entries, the oldest first, with the time, the kind and what happened.
/// `selected` marks one of them.
pub fn timeline<'a>(
    entries: impl IntoIterator<Item = &'a Activity>,
    selected: Option<&Activity>,
    palette: &Palette,
) -> Div {
    v_flex().gap(px(8.)).children(entries.into_iter().map(|entry| {
        let tone = if selected == Some(entry) {
            palette.ink
        } else {
            palette.ink.opacity(0.85)
        };
        h_flex()
            .items_start()
            .gap_3()
            .child(
                ui::caps(when(entry.at))
                    .flex_none()
                    .w(px(130.))
                    .pt(px(2.))
                    .text_color(palette.faint),
            )
            .child(div().flex_none().w(px(114.)).child(kind_chip(entry.kind, palette)))
            .child(ui::serif(entry.what.clone()).flex_1().min_w_0().text_color(tone))
    }))
}

pub struct ActivityList {
    entries: Vec<Activity>,
    query: String,
    matches: Vec<Activity>,
    selected: Option<IndexPath>,
}

impl ActivityList {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            query: String::new(),
            matches: Vec::new(),
            selected: None,
        }
    }

    pub fn selected_entry(&self) -> Option<&Activity> {
        self.matches.get(self.selected?.row)
    }

    fn row_of(&self, entry: &Activity) -> Option<IndexPath> {
        self.matches.iter().position(|shown| shown == entry).map(IndexPath::new)
    }
}

impl ListDelegate for ActivityList {
    type Item = ListItem;

    fn items_count(&self, _section: usize, _: &App) -> usize {
        self.matches.len()
    }

    fn perform_search(&mut self, query: &str, _: &mut Window, _: &mut Context<ListState<Self>>) -> Task<()> {
        self.query = query.to_owned();
        self.matches = matching(&self.entries, &self.query);
        self.selected = None;
        Task::ready(())
    }

    fn render_item(&mut self, ix: IndexPath, _: &mut Window, cx: &mut Context<ListState<Self>>) -> Option<ListItem> {
        let entry = self.matches.get(ix.row)?;
        let palette = Palette::of(cx);
        let selected = self.selected == Some(ix);
        let tone = if selected {
            palette.ink
        } else {
            palette.ink.opacity(0.88)
        };
        let row = h_flex()
            .gap_3()
            .child(
                ui::caps(when(entry.at))
                    .flex_none()
                    .w(px(130.))
                    .text_color(palette.faint),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(ui::serif(entry.title.clone()).truncate().text_color(tone))
                    .child(ui::caps(entry.what.clone()).truncate().text_color(palette.muted)),
            )
            .child(kind_chip(entry.kind, &palette).flex_none());
        Some(ui::row(
            ElementId::NamedInteger("activity".into(), ix.row as u64),
            selected,
            row,
            &palette,
        ))
    }

    fn render_empty(&mut self, _: &mut Window, cx: &mut Context<ListState<Self>>) -> impl IntoElement {
        let said = if self.entries.is_empty() {
            "Nothing yet. What Maverick and you do with each posting shows here.".to_owned()
        } else {
            format!("No entry matches \"{}\".", self.query)
        };
        ui::serif(said).p_4().text_color(Palette::of(cx).muted)
    }

    fn set_selected_index(&mut self, ix: Option<IndexPath>, _: &mut Window, cx: &mut Context<ListState<Self>>) {
        self.selected = ix;
        cx.notify();
    }
}

/// The Activity tab: the log on the left, and the selected entry with its posting's timeline on the right.
pub struct ActivityView {
    browser: Entity<Browser>,
    list: Entity<ListState<ActivityList>>,
    _subscriptions: Vec<Subscription>,
}

impl ActivityView {
    pub fn new(browser: Entity<Browser>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let list = cx.new(|cx| ListState::new(ActivityList::new(), window, cx).searchable(true));
        let _subscriptions = vec![
            cx.observe_in(&browser, window, |this, _, window, cx| this.refresh(window, cx)),
            cx.subscribe(&list, |_, _, _: &ListEvent, cx| cx.notify()),
        ];
        let mut view = Self {
            browser,
            list,
            _subscriptions,
        };
        view.refresh(window, cx);
        view
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.list.update(cx, |list, cx| list.focus(window, cx));
    }

    /// Takes in new entries and keeps the selected entry selected.
    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let entries = self.browser.read(cx).activity();
        if self.list.read(cx).delegate().entries.first() == entries.first()
            && self.list.read(cx).delegate().entries.len() == entries.len()
        {
            return;
        }
        let entries = entries.to_vec();
        self.list.update(cx, |list, cx| {
            let kept = list.delegate().selected_entry().cloned();
            let rows = list.delegate_mut();
            rows.matches = matching(&entries, &rows.query);
            rows.entries = entries;
            let row = kept.and_then(|entry| list.delegate().row_of(&entry));
            list.set_selected_index(row, window, cx);
        });
        cx.notify();
    }

    fn pane(&self, palette: &Palette, cx: &App) -> AnyElement {
        let rows = self.list.read(cx).delegate();
        let Some(entry) = rows.selected_entry() else {
            return v_flex()
                .p_4()
                .child(
                    ui::serif("Pick an entry to see it in full, with everything else done with its posting.")
                        .text_color(palette.muted),
                )
                .into_any_element();
        };
        let posting: Vec<&Activity> = rows
            .entries
            .iter()
            .rev()
            .filter(|other| other.address == entry.address)
            .collect();
        v_flex()
            .id("activity-pane")
            .size_full()
            .overflow_y_scroll()
            .px_4()
            .py(px(14.))
            .gap_3()
            .child(
                h_flex()
                    .gap_3()
                    .child(kind_chip(entry.kind, palette))
                    .child(ui::caps(when(entry.at)).text_color(palette.faint)),
            )
            .child(
                ui::serif(entry.title.clone())
                    .text_size(px(17.))
                    .text_color(palette.ink),
            )
            .child(ui::selectable("activity-address", &entry.address))
            .child(ui::serif(entry.what.clone()).text_size(px(13.5)))
            .children((!entry.detail.is_empty()).then(|| {
                v_flex()
                    .gap(px(4.))
                    .child(
                        ui::caps("in full")
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(palette.muted),
                    )
                    .child(ui::selectable("activity-detail", &entry.detail))
            }))
            .child(
                ui::caps("this posting")
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .pt_2()
                    .text_color(palette.muted),
            )
            .child(timeline(posting, Some(entry), palette))
            .into_any_element()
    }
}

impl Render for ActivityView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Palette::of(cx);
        h_flex()
            .size_full()
            .items_start()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(List::new(&self.list).search_placeholder("search activity: stripe, failed")),
            )
            .child(
                div()
                    .flex_none()
                    .w(px(480.))
                    .h_full()
                    .border_l_1()
                    .border_color(palette.line)
                    .child(self.pane(&palette, cx)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(title: &str, kind: ActivityKind, what: &str) -> Activity {
        Activity::now("https://jobs.example.com/1", title, kind, what)
    }

    #[test]
    fn a_query_matches_every_word_in_the_title_the_kind_or_the_text() {
        let entries = [
            entry(
                "Engineer at Example Co",
                ActivityKind::Failed,
                "This posting is closed.",
            ),
            entry(
                "Designer at Sample Inc",
                ActivityKind::Waits,
                "1 required field needs your answer.",
            ),
        ];
        assert_eq!(matching(&entries, "example FAILED"), [entries[0].clone()]);
        assert_eq!(matching(&entries, "needs you"), [entries[1].clone()]);
        assert_eq!(matching(&entries, " "), entries);
        assert_eq!(matching(&entries, "payroll"), []);
    }
}
