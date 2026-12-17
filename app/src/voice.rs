//! The outreach and application voice editor: reads and writes `voice.json`.

use std::path::PathBuf;

use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, Div, Entity, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _, Window, div, px,
};
use maverick_core::linkedin::Slot;
use maverick_core::voice::{AnswerExample, Example, Voice};

use crate::ui::{self, Palette, Signal};

const SLOTS: [(Slot, &str); 3] = [
    (Slot::Note, "note"),
    (Slot::Message, "message"),
    (Slot::InMail, "inmail"),
];

struct ExampleRow {
    id: usize,
    slot: Slot,
    about: Entity<InputState>,
    subject: Entity<InputState>,
    text: Entity<TextareaState>,
}

impl ExampleRow {
    fn new(id: usize, example: Option<&Example>, window: &mut Window, cx: &mut Context<VoiceEditor>) -> Self {
        let slot = example.map_or(Slot::Note, |example| example.slot);
        let about = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("Who it went to, e.g. a recruiter; got a reply");
            if let Some(about) = example.and_then(|example| example.about.as_deref()) {
                input.set_value(about.to_owned(), window, cx);
            }
            input
        });
        let subject = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("InMail subject (optional)");
            if let Some(subject) = example.and_then(|example| example.subject.as_deref()) {
                input.set_value(subject.to_owned(), window, cx);
            }
            input
        });
        let text = cx.new(|cx| {
            let mut input = TextareaState::new(window, cx)
                .auto_grow(2, 8)
                .placeholder("Message text you wrote and sent");
            if let Some(example) = example {
                input.set_value(example.text.clone(), window, cx);
            }
            input
        });
        Self {
            id,
            slot,
            about,
            subject,
            text,
        }
    }

    fn to_example(&self, cx: &App) -> Option<Example> {
        let text = self.text.read(cx).value().trim().to_owned();
        if text.is_empty() {
            return None;
        }
        Some(Example {
            slot: self.slot,
            about: non_empty(self.about.read(cx).value().as_ref()),
            subject: non_empty(self.subject.read(cx).value().as_ref()),
            text,
        })
    }
}

struct AnswerRow {
    id: usize,
    question: Entity<InputState>,
    answer: Entity<TextareaState>,
}

impl AnswerRow {
    fn new(id: usize, example: Option<&AnswerExample>, window: &mut Window, cx: &mut Context<VoiceEditor>) -> Self {
        let question = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("Why do you want to work here?");
            if let Some(example) = example {
                input.set_value(example.question.clone(), window, cx);
            }
            input
        });
        let answer = cx.new(|cx| {
            let mut input = TextareaState::new(window, cx)
                .auto_grow(2, 8)
                .placeholder("Your answer in your own words");
            if let Some(example) = example {
                input.set_value(example.answer.clone(), window, cx);
            }
            input
        });
        Self { id, question, answer }
    }

    fn to_answer(&self, cx: &App) -> Option<AnswerExample> {
        let question = self.question.read(cx).value().trim().to_owned();
        let answer = self.answer.read(cx).value().trim().to_owned();
        if question.is_empty() && answer.is_empty() {
            return None;
        }
        Some(AnswerExample { question, answer })
    }
}

pub struct VoiceEditor {
    file: Option<PathBuf>,
    rules: Entity<TextareaState>,
    examples: Vec<ExampleRow>,
    answer_rules: Entity<TextareaState>,
    answers: Vec<AnswerRow>,
    next_id: usize,
    dirty: bool,
    saved: bool,
    load_failed: bool,
    problem: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl VoiceEditor {
    pub fn new(file: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let rules = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(3, 10)
                .placeholder("One rule per line, e.g. End on one ask.")
        });
        let answer_rules = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(3, 10)
                .placeholder("One rule per line, e.g. Keep answers under 100 words.")
        });
        let mut editor = Self {
            file,
            rules,
            examples: Vec::new(),
            answer_rules,
            answers: Vec::new(),
            next_id: 0,
            dirty: false,
            saved: false,
            load_failed: false,
            problem: None,
            _subscriptions: Vec::new(),
        };
        editor.watch_text(&editor.rules.clone(), window, cx);
        editor.watch_text(&editor.answer_rules.clone(), window, cx);
        editor.refresh(window, cx);
        editor
    }

    pub fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dirty {
            return;
        }
        let Some(file) = self.file.clone() else {
            return;
        };
        match Voice::load(&file) {
            Ok(voice) => {
                self.load_failed = false;
                self.problem = None;
                self.populate(&voice, window, cx);
            }
            Err(error) => {
                self.load_failed = true;
                self.problem = Some(error);
            }
        }
        self.dirty = false;
        cx.notify();
    }

    fn populate(&mut self, voice: &Voice, window: &mut Window, cx: &mut Context<Self>) {
        self.rules
            .update(cx, |input, cx| input.set_value(voice.rules.join("\n"), window, cx));
        self.answer_rules.update(cx, |input, cx| {
            input.set_value(voice.answer_rules.join("\n"), window, cx)
        });
        self.examples.clear();
        for example in &voice.examples {
            let id = self.alloc_id();
            let row = ExampleRow::new(id, Some(example), window, cx);
            self.watch_example(&row, window, cx);
            self.examples.push(row);
        }
        self.answers.clear();
        for example in &voice.answers {
            let id = self.alloc_id();
            let row = AnswerRow::new(id, Some(example), window, cx);
            self.watch_answer(&row, window, cx);
            self.answers.push(row);
        }
    }

    fn alloc_id(&mut self) -> usize {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn watch_input(&mut self, input: &Entity<InputState>, window: &mut Window, cx: &mut Context<Self>) {
        self._subscriptions
            .push(cx.subscribe_in(input, window, |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.mark_dirty(cx);
                }
            }));
    }

    fn watch_text(&mut self, input: &Entity<TextareaState>, window: &mut Window, cx: &mut Context<Self>) {
        self._subscriptions
            .push(cx.subscribe_in(input, window, |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.mark_dirty(cx);
                }
            }));
    }

    fn watch_example(&mut self, row: &ExampleRow, window: &mut Window, cx: &mut Context<Self>) {
        self.watch_input(&row.about, window, cx);
        self.watch_input(&row.subject, window, cx);
        self.watch_text(&row.text, window, cx);
    }

    fn watch_answer(&mut self, row: &AnswerRow, window: &mut Window, cx: &mut Context<Self>) {
        self.watch_input(&row.question, window, cx);
        self.watch_text(&row.answer, window, cx);
    }

    fn mark_dirty(&mut self, cx: &mut Context<Self>) {
        self.dirty = true;
        self.saved = false;
        cx.notify();
    }

    fn add_example(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.alloc_id();
        let row = ExampleRow::new(id, None, window, cx);
        self.watch_example(&row, window, cx);
        self.examples.push(row);
        self.mark_dirty(cx);
    }

    fn remove_example(&mut self, id: usize, cx: &mut Context<Self>) {
        self.examples.retain(|row| row.id != id);
        self.mark_dirty(cx);
    }

    fn set_slot(&mut self, id: usize, slot: Slot, cx: &mut Context<Self>) {
        if let Some(row) = self.examples.iter_mut().find(|row| row.id == id) {
            row.slot = slot;
            self.mark_dirty(cx);
        }
    }

    fn add_answer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.alloc_id();
        let row = AnswerRow::new(id, None, window, cx);
        self.watch_answer(&row, window, cx);
        self.answers.push(row);
        self.mark_dirty(cx);
    }

    fn remove_answer(&mut self, id: usize, cx: &mut Context<Self>) {
        self.answers.retain(|row| row.id != id);
        self.mark_dirty(cx);
    }

    fn collect(&self, cx: &App) -> Voice {
        Voice {
            rules: lines_of(self.rules.read(cx).value().as_ref()),
            examples: self.examples.iter().filter_map(|row| row.to_example(cx)).collect(),
            answer_rules: lines_of(self.answer_rules.read(cx).value().as_ref()),
            answers: self.answers.iter().filter_map(|row| row.to_answer(cx)).collect(),
        }
    }

    pub fn save(&mut self, cx: &mut Context<Self>) {
        if self.load_failed {
            self.saved = false;
            self.problem = Some("Fix or remove the unreadable voice.json before saving.".to_owned());
            cx.notify();
            return;
        }
        let Some(file) = self.file.clone() else {
            self.problem = Some("This system has no application data directory.".to_owned());
            cx.notify();
            return;
        };
        let voice = self.collect(cx);
        match voice.save(&file) {
            Ok(()) => {
                self.dirty = false;
                self.saved = true;
                self.problem = None;
            }
            Err(error) => {
                self.saved = false;
                self.problem = Some(error);
            }
        }
        cx.notify();
    }

    fn example_card(&self, row: &ExampleRow, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let id = row.id;
        let chips = SLOTS.into_iter().map(|(slot, label)| {
            let active = row.slot == slot;
            let face = if active {
                ui::primary_face(label, None, palette)
            } else {
                ui::quiet_face(label, palette)
            };
            ui::button(
                SharedString::from(format!("voice-slot-{id}-{label}")),
                format!("Set message kind to {label}"),
                face,
            )
            .on_click(cx.listener(move |this, _, _, cx| this.set_slot(id, slot, cx)))
        });
        v_flex()
            .gap(px(8.))
            .p(px(12.))
            .rounded(px(2.))
            .border_1()
            .border_color(palette.line)
            .bg(palette.surface)
            .child(
                h_flex()
                    .justify_between()
                    .gap(px(8.))
                    .child(h_flex().gap(px(6.)).children(chips))
                    .child(
                        ui::button(
                            SharedString::from(format!("voice-remove-example-{id}")),
                            "Remove message example",
                            ui::quiet_face("remove", palette),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| this.remove_example(id, cx))),
                    ),
            )
            .child(Input::new(&row.about).id(SharedString::from(format!("voice-about-{id}"))))
            .children(
                (row.slot == Slot::InMail)
                    .then(|| Input::new(&row.subject).id(SharedString::from(format!("voice-subject-{id}")))),
            )
            .child(Textarea::new(&row.text))
    }

    fn answer_card(&self, row: &AnswerRow, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let id = row.id;
        v_flex()
            .gap(px(8.))
            .p(px(12.))
            .rounded(px(2.))
            .border_1()
            .border_color(palette.line)
            .bg(palette.surface)
            .child(
                h_flex()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&row.question).id(SharedString::from(format!("voice-question-{id}")))),
                    )
                    .child(
                        ui::button(
                            SharedString::from(format!("voice-remove-answer-{id}")),
                            "Remove answer example",
                            ui::quiet_face("remove", palette),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| this.remove_answer(id, cx))),
                    ),
            )
            .child(Textarea::new(&row.answer))
    }
}

impl Render for VoiceEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Palette::of(cx);
        let status = if let Some(problem) = &self.problem {
            Some((problem.clone(), Signal::Failed))
        } else if self.saved {
            Some(("saved".to_owned(), Signal::Done))
        } else if self.dirty {
            Some(("unsaved changes".to_owned(), Signal::Yours))
        } else {
            None
        };
        let examples: Vec<Div> = self
            .examples
            .iter()
            .map(|row| self.example_card(row, &palette, cx))
            .collect();
        let answers: Vec<Div> = self
            .answers
            .iter()
            .map(|row| self.answer_card(row, &palette, cx))
            .collect();

        v_flex()
            .id("voice-editor")
            .max_w(px(660.))
            .gap(px(18.))
            .child(
                h_flex()
                    .justify_between()
                    .gap(px(12.))
                    .child(ui::caps("voice").text_color(palette.muted))
                    .child(
                        h_flex()
                            .gap(px(10.))
                            .children(status.map(|(text, signal)| {
                                div()
                                    .id("voice-status")
                                    .test_support()
                                    .aria_label(text.clone())
                                    .child(ui::caps(text).text_color(palette.signal(signal)))
                            }))
                            .child(
                                ui::button("voice-save", "Save voice", ui::primary_face("save", None, &palette))
                                    .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                            ),
                    ),
            )
            .child(
                ui::serif(
                    "Rules and past messages that make outreach drafts and application essays sound like you. \
                     Saved to voice.json.",
                )
                .text_color(palette.muted),
            )
            .child(
                v_flex()
                    .gap(px(6.))
                    .child(ui::caps("outreach message rules").text_color(palette.muted))
                    .child(Textarea::new(&self.rules)),
            )
            .child(
                v_flex()
                    .gap(px(8.))
                    .child(
                        h_flex()
                            .justify_between()
                            .child(ui::caps("sent message examples").text_color(palette.muted))
                            .child(
                                ui::button(
                                    "voice-add-example",
                                    "Add message example",
                                    ui::quiet_face("+ add example", &palette),
                                )
                                .on_click(cx.listener(|this, _, window, cx| this.add_example(window, cx))),
                            ),
                    )
                    .children(examples),
            )
            .child(
                v_flex()
                    .gap(px(6.))
                    .child(ui::caps("application essay rules").text_color(palette.muted))
                    .child(Textarea::new(&self.answer_rules)),
            )
            .child(
                v_flex()
                    .gap(px(8.))
                    .child(
                        h_flex()
                            .justify_between()
                            .child(ui::caps("application essay examples").text_color(palette.muted))
                            .child(
                                ui::button(
                                    "voice-add-answer",
                                    "Add answer example",
                                    ui::quiet_face("+ add answer", &palette),
                                )
                                .on_click(cx.listener(|this, _, window, cx| this.add_answer(window, cx))),
                            ),
                    )
                    .children(answers),
            )
    }
}

fn lines_of(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn non_empty(text: &str) -> Option<String> {
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{TestAppContext, WindowOptions};

    use super::*;

    #[gpui_kit::test]
    fn voice_editor_loads_edits_and_saves(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let scratch = tempfile::tempdir().unwrap();
        let file = scratch.path().join("voice.json");
        let initial = Voice {
            rules: vec!["End on one ask.".into()],
            examples: vec![Example {
                slot: Slot::Note,
                about: Some("a recruiter".into()),
                subject: None,
                text: "Hi Bo, saw your post.".into(),
            }],
            answer_rules: vec!["Be direct.".into()],
            answers: vec![AnswerExample {
                question: "Why here?".into(),
                answer: "Because of the systems work.".into(),
            }],
        };
        initial.save(&file).unwrap();

        let (window, editor) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| VoiceEditor::new(Some(file.clone()), window, cx))
            })
            .unwrap()
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            editor.update(cx, |editor, cx| {
                editor.rules.update(cx, |input, cx| {
                    input.set_value("End on one ask.\nNo fluff.", window, cx);
                });
                editor.save(cx);
            });
            window.render_frame(cx);
            assert_eq!(window.find("voice-status").label(), Some("saved"));
        })
        .unwrap();

        let saved = Voice::load(&file).unwrap();
        assert_eq!(saved.rules, vec!["End on one ask.", "No fluff."]);
        assert_eq!(saved.examples, initial.examples);
        assert_eq!(saved.answer_rules, initial.answer_rules);
        assert_eq!(saved.answers, initial.answers);
    }

    #[gpui_kit::test]
    fn refresh_preserves_unsaved_edits_and_unreadable_file_blocks_save(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let scratch = tempfile::tempdir().unwrap();
        let file = scratch.path().join("voice.json");
        std::fs::write(&file, "{ not valid json").unwrap();

        let (window, editor) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| VoiceEditor::new(Some(file.clone()), window, cx))
            })
            .unwrap()
        });
        cx.update_window(window, |_, window, cx| {
            editor.update(cx, |editor, cx| {
                editor.save(cx);
                assert!(editor.load_failed);
            });
            // Broken file on disk must not be overwritten.
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "{ not valid json");

            // Once fixed on disk, refresh loads it, and subsequent unsaved edits survive refresh.
            Voice {
                rules: vec!["Original".into()],
                ..Voice::default()
            }
            .save(&file)
            .unwrap();
            editor.update(cx, |editor, cx| {
                editor.refresh(window, cx);
                assert!(!editor.load_failed);
                editor.rules.update(cx, |input, cx| {
                    input.set_value("Edited".to_owned(), window, cx);
                });
                editor.dirty = true;
                editor.refresh(window, cx);
                assert_eq!(editor.rules.read(cx).value().as_ref(), "Edited");
            });
        })
        .unwrap();
    }
}
