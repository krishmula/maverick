//! The parts the Answers and Voice editors share: tabs, labelled fields, lists that open one
//! entry at a time, lines to add with a click, and the bar that says what is saved.

use std::path::Path;

use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClickEvent, Div, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Role, SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, Window,
    div, px,
};

use crate::ui::{self, Palette, Signal};

/// The widest a form gets, so lines stay short enough to read.
pub const FORM_WIDTH: f32 = 640.;

/// Lines to add with a click are for a list that is just starting.
const STARTING: usize = 5;

/// A one-line input that starts with `value`.
pub fn line(placeholder: &'static str, value: &str, window: &mut Window, cx: &mut App) -> Entity<InputState> {
    let value = value.to_owned();
    cx.new(|cx| {
        let mut input = InputState::new(window, cx).placeholder(placeholder);
        if !value.is_empty() {
            input.set_value(value, window, cx);
        }
        input
    })
}

/// An input that grows with its text, from the first to the second number of rows.
pub fn text(
    placeholder: &'static str,
    rows: (usize, usize),
    value: &str,
    window: &mut Window,
    cx: &mut App,
) -> Entity<TextareaState> {
    let value = value.to_owned();
    cx.new(|cx| {
        let mut input = TextareaState::new(window, cx)
            .auto_grow(rows.0, rows.1)
            .placeholder(placeholder);
        if !value.is_empty() {
            input.set_value(value, window, cx);
        }
        input
    })
}

pub fn typed(input: &Entity<InputState>, cx: &App) -> String {
    input.read(cx).value().trim().to_owned()
}

pub fn written(input: &Entity<TextareaState>, cx: &App) -> String {
    input.read(cx).value().trim().to_owned()
}

/// The lines of `text` that hold something.
pub fn lines_of(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

pub fn non_empty(text: String) -> Option<String> {
    (!text.is_empty()).then_some(text)
}

/// What a tab's square says about the part behind it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mark {
    Empty,
    Filled,
    /// Something in it waits for the user.
    Needed,
}

/// One tab of an editor.
pub fn tab(name: &str, count: Option<usize>, mark: Mark, active: bool, palette: &Palette) -> Div {
    let ink = palette.ink;
    let accent = palette.accent;
    let face = h_flex()
        .flex_none()
        .gap(px(7.))
        .px(px(9.))
        .py(px(5.))
        .rounded(px(2.))
        .border_1()
        .child(ui::square(match mark {
            Mark::Empty => palette.line,
            Mark::Filled => palette.signal(Signal::Done),
            Mark::Needed => palette.signal(Signal::Yours),
        }))
        .child(ui::caps(name).font_weight(if active {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::MEDIUM
        }))
        .children(count.map(|count| ui::caps(count.to_string()).text_color(palette.faint)));
    if active {
        face.border_color(palette.line).bg(accent).text_color(ink)
    } else {
        face.border_color(gpui_kit::transparent_black())
            .text_color(palette.muted)
            .hover(move |face| face.text_color(ink).bg(accent.opacity(0.6)))
    }
}

/// An editor: its tabs, the open part, which scrolls, and the save bar, which stays in view.
pub fn layout(tabs: Vec<AnyElement>, body: impl IntoElement, bar: Div, palette: &Palette) -> Div {
    v_flex()
        .size_full()
        .child(
            h_flex()
                .flex_none()
                .flex_wrap()
                .gap(px(4.))
                .px(px(28.))
                .py(px(12.))
                .border_b_1()
                .border_color(palette.line)
                .children(tabs),
        )
        .child(div().flex_1().min_h_0().child(body))
        .child(bar)
}

/// A titled group of fields, with what it is for in one or two sentences.
pub fn group(title: &'static str, says: impl Into<SharedString>, palette: &Palette) -> Div {
    let says = says.into();
    v_flex().w_full().max_w(px(FORM_WIDTH)).gap(px(12.)).child(
        v_flex()
            .gap(px(3.))
            .child(
                ui::serif(title)
                    .text_size(px(18.))
                    .line_height(px(24.))
                    .text_color(palette.ink),
            )
            .when(!says.is_empty(), |head| {
                head.child(ui::serif(says).text_color(palette.muted))
            }),
    )
}

/// A label over what it names. `needed` marks one Maverick cannot apply without.
pub fn labelled(label: &str, needed: bool, palette: &Palette, holds: impl IntoElement) -> Div {
    v_flex()
        .flex_1()
        .min_w_0()
        .gap(px(5.))
        .child(
            h_flex()
                .gap(px(8.))
                .child(ui::caps(label).text_color(palette.muted))
                .children(needed.then(|| ui::caps("needed").text_color(palette.signal(Signal::Yours)))),
        )
        .child(holds)
}

/// A one-line field under its label. `aria` is what a screen reader calls it.
pub fn field(
    label: &str,
    id: impl Into<SharedString>,
    aria: impl Into<SharedString>,
    input: &Entity<InputState>,
    palette: &Palette,
) -> Div {
    labelled(
        label,
        false,
        palette,
        Input::new(input).id(id.into()).aria_label(aria.into()),
    )
}

/// A text box that grows. `aria` is what a screen reader calls it.
pub fn area(
    id: impl Into<SharedString>,
    aria: impl Into<SharedString>,
    state: &Entity<TextareaState>,
) -> impl IntoElement {
    let id = id.into();
    div()
        .id(id.clone())
        .test_support()
        .w_full()
        .child(Textarea::new(state).accessibility_id(id).aria_label(aria.into()))
}

/// Fields side by side.
pub fn side_by_side() -> Div {
    h_flex().w_full().items_start().gap(px(12.))
}

/// How many lines a one-per-line box holds, such as `3 rules`.
pub fn counted(count: usize, one: &str, many: &str) -> String {
    match count {
        1 => format!("1 {one}"),
        count => format!("{count} {many}"),
    }
}

/// Lines the user can add to `state` with a click. They go away once the list is under way.
pub fn starters(
    id: &'static str,
    offered: &'static [&'static str],
    state: &Entity<TextareaState>,
    palette: &Palette,
    cx: &App,
) -> Option<Div> {
    let lines = lines_of(state.read(cx).value().as_ref());
    if lines.len() >= STARTING {
        return None;
    }
    let left: Vec<_> = offered
        .iter()
        .enumerate()
        .filter(|(_, offer)| !lines.iter().any(|line| line == *offer))
        .map(|(index, offer)| {
            let ink = palette.ink;
            let face = ui::serif(format!("+ {offer}"))
                .text_size(px(13.))
                .px(px(8.))
                .py(px(3.))
                .rounded(px(2.))
                .border_1()
                .border_color(palette.line)
                .text_color(palette.muted)
                .hover(move |face| face.text_color(ink).border_color(ink.opacity(0.65)));
            let state = state.clone();
            ui::button(
                SharedString::from(format!("{id}-{index}")),
                format!("Add: {offer}"),
                face,
            )
            .on_click(move |_, window, cx| {
                let mut lines = lines_of(state.read(cx).value().as_ref());
                lines.push((*offer).to_owned());
                state.update(cx, |state, cx| state.set_value(lines.join("\n"), window, cx));
            })
        })
        .collect();
    (!left.is_empty()).then(|| h_flex().w_full().flex_wrap().gap(px(6.)).children(left))
}

/// One entry of a list, such as a job, as it shows while closed.
pub struct Entry {
    /// What it is, such as `Staff Engineer`. Empty for a new entry.
    pub title: String,
    /// What tells it from the others, such as the company.
    pub detail: String,
    /// What is still missing, which keeps it from being used.
    pub missing: Option<&'static str>,
}

/// An entry's line in the list, and `form` under it while it is open.
pub fn entry(
    id: String,
    shows: Entry,
    form: Option<Div>,
    palette: &Palette,
    toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let open = form.is_some();
    let accent = palette.accent;
    let (title, color) = if shows.title.is_empty() {
        ("New".to_owned(), palette.muted)
    } else {
        (shows.title, palette.ink)
    };
    let name = format!("{} {title}", if open { "Close" } else { "Edit" });
    let head = h_flex()
        .w_full()
        .gap(px(12.))
        .px(px(12.))
        .py(px(9.))
        .hover(move |head| head.bg(accent))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(ui::serif(title).truncate().text_color(color))
                .when(!open && !shows.detail.is_empty(), |words| {
                    words.child(
                        ui::serif(shows.detail)
                            .truncate()
                            .text_size(px(13.))
                            .text_color(palette.muted),
                    )
                }),
        )
        .children(
            shows
                .missing
                .map(|missing| ui::caps(missing).flex_none().text_color(palette.signal(Signal::Yours))),
        )
        .child(
            ui::caps(if open { "close" } else { "edit" })
                .flex_none()
                .text_color(palette.faint),
        );
    v_flex()
        .w_full()
        .border_b_1()
        .border_color(palette.line)
        .when(open, |entry| entry.bg(palette.surface))
        .child(ui::button(SharedString::from(id), name, head).on_click(toggle))
        .children(form.map(|form| form.gap(px(12.)).px(px(12.)).pt(px(4.)).pb(px(12.))))
}

/// A list of entries, or `empty` while there are none.
pub fn entries(entries: Vec<Div>, empty: &'static str, palette: &Palette) -> Div {
    if entries.is_empty() {
        return div()
            .w_full()
            .p(px(14.))
            .border_1()
            .border_dashed()
            .border_color(palette.line)
            .child(ui::serif(empty).text_color(palette.muted));
    }
    v_flex()
        .w_full()
        .border_t_1()
        .border_color(palette.line)
        .children(entries)
}

/// Where the user's edits stand.
#[derive(Clone, Debug, PartialEq)]
pub enum Saving {
    /// Nothing was changed since the file was read.
    Untouched,
    Unsaved,
    /// Everything is saved but this many entries, which miss something.
    Unfinished(usize),
    Saved,
    Failed(String),
}

/// The bar under an editor. `editor` starts the ids of its buttons, such as `answers`.
pub fn save_bar(
    editor: &'static str,
    saving: &Saving,
    unsaved: bool,
    file: Option<&Path>,
    palette: &Palette,
    discard: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    save: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let id = |part: &str| SharedString::from(format!("{editor}-{part}"));
    let (says, color) = match saving {
        Saving::Untouched => ("No changes to save".to_owned(), palette.faint),
        Saving::Unsaved => ("You have unsaved changes".to_owned(), palette.signal(Signal::Yours)),
        Saving::Unfinished(count) => (
            format!(
                "Not saved: {}",
                counted(*count, "unfinished entry", "unfinished entries")
            ),
            palette.signal(Signal::Yours),
        ),
        Saving::Saved => ("Saved".to_owned(), palette.signal(Signal::Done)),
        Saving::Failed(why) => (why.clone(), palette.signal(Signal::Failed)),
    };
    let file = file.filter(|file| file.exists()).map(Path::to_owned);
    h_flex()
        .flex_none()
        .w_full()
        .gap(px(12.))
        .px(px(28.))
        .py(px(10.))
        .border_t_1()
        .border_color(palette.line)
        .bg(palette.surface)
        .child(
            h_flex()
                .id(id("status"))
                .test_support()
                .role(Role::Label)
                .aria_label(says.clone())
                .flex_1()
                .min_w_0()
                .gap(px(8.))
                .child(ui::square(color))
                .child(ui::serif(says).flex_1().min_w_0().text_color(color)),
        )
        .children(file.map(|file| {
            ui::button(id("open-file"), "Show the file", ui::quiet_face("show file", palette))
                .tip("Shows the file these settings are saved in.")
                .on_click(move |_, _, cx| cx.reveal_path(&file))
        }))
        .children(unsaved.then(|| {
            ui::button(id("discard"), "Discard changes", ui::quiet_face("discard", palette))
                .tip("Goes back to what was last saved.")
                .on_click(discard)
        }))
        .child(
            ui::button(
                id("save"),
                "Save",
                if unsaved {
                    ui::primary_face("save", None, palette)
                } else {
                    ui::quiet_face("save", palette)
                },
            )
            .on_click(save),
        )
}

/// A yes-or-no choice: what it is, what it means, and a switch.
pub fn switch_row(
    id: &'static str,
    title: &'static str,
    says: &'static str,
    on: bool,
    palette: &Palette,
    toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let accent = palette.accent;
    let thumb = div()
        .size(px(12.))
        .bg(if on { palette.background } else { palette.muted });
    let track = h_flex()
        .flex_none()
        .w(px(32.))
        .h(px(18.))
        .px(px(2.))
        .rounded(px(2.))
        .border_1()
        .map(|track| {
            if on {
                track.justify_end().border_color(palette.ink).bg(palette.ink)
            } else {
                track.border_color(palette.muted)
            }
        })
        .child(thumb);
    let face = h_flex()
        .w_full()
        .gap(px(16.))
        .px(px(12.))
        .py(px(9.))
        .hover(move |face| face.bg(accent))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(ui::serif(title).text_color(palette.ink))
                .child(ui::serif(says).text_size(px(13.)).text_color(palette.muted)),
        )
        .child(track);
    div()
        .w_full()
        .border_b_1()
        .border_color(palette.line)
        .child(ui::button(id, format!("{title}: {}", if on { "on" } else { "off" }), face).on_click(toggle))
}

/// One of a few choices where only one holds.
pub fn choice(
    id: &'static str,
    title: &'static str,
    on: bool,
    palette: &Palette,
    pick: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let ring = h_flex()
        .flex_none()
        .size(px(13.))
        .justify_center()
        .rounded_full()
        .border_1()
        .border_color(if on { palette.ink } else { palette.muted })
        .children(on.then(|| div().size(px(7.)).rounded_full().bg(palette.ink)));
    let face = h_flex()
        .gap(px(9.))
        .py(px(3.))
        .child(ring)
        .child(ui::serif(title).text_color(if on { palette.ink } else { palette.muted }));
    ui::button(id, format!("{title}: {}", if on { "on" } else { "off" }), face).on_click(pick)
}

/// A file the user picked: its name, with the whole path under the pointer.
pub fn file_name(id: &'static str, path: Option<&Path>, none: &'static str, palette: &Palette) -> impl IntoElement {
    let whole = path.map_or_else(|| none.to_owned(), |path| path.display().to_string());
    let name = path
        .and_then(Path::file_name)
        .map_or_else(|| whole.clone(), |name| name.to_string_lossy().into_owned());
    let tip = whole.clone();
    div()
        .id(id)
        .test_support()
        .role(Role::Label)
        .aria_label(whole)
        .flex_1()
        .min_w_0()
        .child(
            ui::serif(name)
                .truncate()
                .text_color(if path.is_some() { palette.ink } else { palette.faint }),
        )
        .when(path.is_some(), |shown| {
            shown.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        })
}
