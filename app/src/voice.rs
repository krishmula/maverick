//! The outreach and application voice editor: reads and writes `voice.json`.

use std::path::PathBuf;

use gpui_kit::component::input::{InputState, TextareaState};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::{
    App, Context, Div, Entity, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use maverick_core::linkedin::Slot;
use maverick_core::voice::{AnswerExample, Example, Voice};

use crate::editing::{self, Entry, Mark, Saving, line, lines_of, non_empty, text, typed, written};
use crate::ui::{self, Palette};

/// The kinds of message, with what an example of each teaches Maverick.
const SLOTS: [(Slot, &str, &str); 4] = [
    (
        Slot::Note,
        "connection note",
        "The short text sent with a connection request. New notes copy only your notes.",
    ),
    (
        Slot::Message,
        "message",
        "A LinkedIn message to someone you know. Messages, InMails and emails all copy it.",
    ),
    (
        Slot::InMail,
        "inmail",
        "A LinkedIn InMail to someone outside your network. Messages, InMails and emails all copy it.",
    ),
    (
        Slot::Email,
        "email",
        "An email to someone about a job. Messages, InMails and emails all copy it.",
    ),
];

/// Rules to start from, for a user who has written few.
const MESSAGE_RULES: &[&str] = &[
    "Keep it under 80 words.",
    "End on one question.",
    "Name the job I am writing about.",
    "No exclamation marks.",
    "Skip buzzwords.",
];
const ESSAY_RULES: &[&str] = &[
    "Keep answers under 100 words.",
    "Open with a concrete example.",
    "Use short, plain sentences.",
    "Skip buzzwords.",
];

/// Which part of the voice shows.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Part {
    Messages,
    Essays,
}

struct ExampleRow {
    id: usize,
    slot: Slot,
    about: Entity<InputState>,
    subject: Entity<InputState>,
    text: Entity<TextareaState>,
}

impl ExampleRow {
    fn new(id: usize, example: &Example, window: &mut Window, cx: &mut App) -> Self {
        let about = example.about.as_deref().unwrap_or_default();
        let subject = example.subject.as_deref().unwrap_or_default();
        Self {
            id,
            slot: example.slot,
            about: line("A recruiter; got a reply", about, window, cx),
            subject: line("Applied: Backend Engineer", subject, window, cx),
            text: text("Paste a message you sent", (4, 12), &example.text, window, cx),
        }
    }

    /// The example as typed, even when it is not enough to save.
    fn typed(&self, cx: &App) -> Example {
        Example {
            slot: self.slot,
            about: non_empty(typed(&self.about, cx)),
            subject: non_empty(typed(&self.subject, cx)),
            text: written(&self.text, cx),
        }
    }

    fn missing(&self, cx: &App) -> Option<&'static str> {
        let example = self.typed(cx);
        let started = example.about.is_some() || example.subject.is_some();
        (started && example.text.is_empty()).then_some("needs the message")
    }
}

struct AnswerRow {
    id: usize,
    question: Entity<InputState>,
    answer: Entity<TextareaState>,
}

impl AnswerRow {
    fn new(id: usize, example: Option<&AnswerExample>, window: &mut Window, cx: &mut App) -> Self {
        let (question, answer) = example.map_or(("", ""), |example| (&example.question, &example.answer));
        Self {
            id,
            question: line("Why do you want to work here?", question, window, cx),
            answer: text("Paste an answer you wrote", (4, 12), answer, window, cx),
        }
    }

    fn typed(&self, cx: &App) -> AnswerExample {
        AnswerExample {
            question: typed(&self.question, cx),
            answer: written(&self.answer, cx),
        }
    }
}

pub struct VoiceEditor {
    file: Option<PathBuf>,
    part: Part,
    rules: Entity<TextareaState>,
    examples: Vec<ExampleRow>,
    answer_rules: Entity<TextareaState>,
    answers: Vec<AnswerRow>,
    /// The example whose fields show.
    open: Option<usize>,
    next_id: usize,
    /// What the fields held when they last matched the file. Any difference is an unsaved change.
    untouched: Voice,
    saved: bool,
    load_failed: bool,
    problem: Option<String>,
}

impl VoiceEditor {
    pub fn new(file: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut editor = Self {
            file,
            part: Part::Messages,
            rules: text("End on one ask.", (4, 12), "", window, cx),
            examples: Vec::new(),
            answer_rules: text("Keep answers under 100 words.", (4, 12), "", window, cx),
            answers: Vec::new(),
            open: None,
            next_id: 0,
            untouched: Voice::default(),
            saved: false,
            load_failed: false,
            problem: None,
        };
        editor.reload(window, cx);
        editor
    }

    /// Reads `voice.json` again, unless that would drop unsaved changes.
    pub fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.has_unsaved(cx) {
            self.reload(window, cx);
        }
    }

    /// Fills every field from `voice.json`, whatever the fields held.
    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.saved = false;
        let Some(file) = self.file.clone() else {
            return;
        };
        match Voice::load(&file) {
            Ok(voice) => {
                self.load_failed = false;
                self.problem = None;
                self.fill_fields(&voice, window, cx);
            }
            Err(error) => {
                self.load_failed = true;
                self.problem = Some(error);
            }
        }
        cx.notify();
    }

    fn fill_fields(&mut self, voice: &Voice, window: &mut Window, cx: &mut Context<Self>) {
        for (input, rules) in [(&self.rules, &voice.rules), (&self.answer_rules, &voice.answer_rules)] {
            input.update(cx, |input, cx| input.set_value(rules.join("\n"), window, cx));
        }
        self.open = None;
        self.examples = voice
            .examples
            .iter()
            .map(|example| ExampleRow::new(self.alloc_id(), example, window, cx))
            .collect();
        self.answers = voice
            .answers
            .iter()
            .map(|example| AnswerRow::new(self.alloc_id(), Some(example), window, cx))
            .collect();
        self.untouched = self.typed_voice(cx);
    }

    fn alloc_id(&mut self) -> usize {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// The voice the fields hold now. An example without its text is left out.
    fn typed_voice(&self, cx: &App) -> Voice {
        Voice {
            rules: lines_of(&written(&self.rules, cx)),
            examples: self
                .examples
                .iter()
                .map(|row| row.typed(cx))
                .filter(|example| !example.text.is_empty())
                .collect(),
            answer_rules: lines_of(&written(&self.answer_rules, cx)),
            answers: self
                .answers
                .iter()
                .map(|row| row.typed(cx))
                .filter(|example| !example.question.is_empty() || !example.answer.is_empty())
                .collect(),
        }
    }

    /// True while the fields hold something the file does not.
    pub fn has_unsaved(&self, cx: &App) -> bool {
        self.typed_voice(cx) != self.untouched || self.unfinished(cx) > 0
    }

    fn unfinished(&self, cx: &App) -> usize {
        self.examples.iter().filter(|row| row.missing(cx).is_some()).count()
    }

    fn saving(&self, cx: &App) -> Saving {
        if let Some(problem) = &self.problem {
            Saving::Failed(problem.clone())
        } else if self.typed_voice(cx) != self.untouched {
            Saving::Unsaved
        } else if self.unfinished(cx) > 0 {
            Saving::Unfinished(self.unfinished(cx))
        } else if self.saved {
            Saving::Saved
        } else {
            Saving::Untouched
        }
    }

    pub fn save(&mut self, cx: &mut Context<Self>) {
        self.problem = self.try_save(cx).err();
        self.saved = self.problem.is_none();
        cx.notify();
    }

    fn try_save(&mut self, cx: &App) -> Result<(), String> {
        if self.load_failed {
            return Err("Fix or remove the unreadable voice.json before saving.".to_owned());
        }
        let file = self
            .file
            .as_deref()
            .ok_or("This system has no application data directory.")?;
        let voice = self.typed_voice(cx);
        voice.save(file)?;
        self.untouched = voice;
        Ok(())
    }

    fn toggle_open(&mut self, id: usize, cx: &mut Context<Self>) {
        self.open = (self.open != Some(id)).then_some(id);
        cx.notify();
    }

    fn example_form(&self, row: &ExampleRow, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let id = row.id;
        let kinds = SLOTS.into_iter().map(|(slot, label, _)| {
            ui::button(
                SharedString::from(format!("voice-slot-{id}-{label}")),
                format!("Set message kind to {label}"),
                ui::tab_face(label, row.slot == slot, palette),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(row) = this.examples.iter_mut().find(|row| row.id == id) {
                    row.slot = slot;
                    cx.notify();
                }
            }))
        });
        let teaches = SLOTS
            .into_iter()
            .find(|(slot, ..)| *slot == row.slot)
            .map_or("", |(.., teaches)| teaches);
        v_flex()
            .child(
                v_flex()
                    .gap(px(5.))
                    .child(h_flex().flex_wrap().gap(px(4.)).children(kinds))
                    .child(ui::serif(teaches).text_size(px(13.)).text_color(palette.muted)),
            )
            .children(matches!(row.slot, Slot::InMail | Slot::Email).then(|| {
                editing::side_by_side().child(editing::field(
                    "subject",
                    format!("voice-subject-{id}"),
                    "Subject",
                    &row.subject,
                    palette,
                ))
            }))
            .child(
                editing::labelled(
                    "what you sent",
                    false,
                    palette,
                    editing::area(format!("voice-text-{id}"), "Message", &row.text),
                )
                .flex_none(),
            )
            .child(editing::side_by_side().child(editing::field(
                "who it went to and how it went, optional",
                format!("voice-about-{id}"),
                "Who it went to",
                &row.about,
                palette,
            )))
            .child(
                ui::button(
                    SharedString::from(format!("voice-remove-example-{id}")),
                    "Remove message example",
                    ui::quiet_face("remove this message", palette).self_start(),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.examples.retain(|row| row.id != id);
                    cx.notify();
                })),
            )
    }

    fn answer_form(&self, row: &AnswerRow, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let id = row.id;
        v_flex()
            .child(editing::side_by_side().child(editing::field(
                "the question",
                format!("voice-question-{id}"),
                "Question",
                &row.question,
                palette,
            )))
            .child(
                editing::labelled(
                    "your answer",
                    false,
                    palette,
                    editing::area(format!("voice-answer-{id}"), "Your answer", &row.answer),
                )
                .flex_none(),
            )
            .child(
                ui::button(
                    SharedString::from(format!("voice-remove-answer-{id}")),
                    "Remove answer example",
                    ui::quiet_face("remove this answer", palette).self_start(),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.answers.retain(|row| row.id != id);
                    cx.notify();
                })),
            )
    }

    fn messages(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let rows = self
            .examples
            .iter()
            .map(|row| {
                let example = row.typed(cx);
                let id = row.id;
                let kind = SLOTS
                    .into_iter()
                    .find(|(slot, ..)| *slot == example.slot)
                    .map_or("", |(_, label, _)| label);
                let detail = match &example.about {
                    Some(about) => format!("{kind} · {about}"),
                    None => kind.to_owned(),
                };
                let form = (self.open == Some(id)).then(|| self.example_form(row, palette, cx));
                editing::entry(
                    format!("voice-example-{id}"),
                    Entry {
                        title: on_one_line(&example.text),
                        detail,
                        missing: row.missing(cx),
                    },
                    form,
                    palette,
                    cx.listener(move |this, _, _, cx| this.toggle_open(id, cx)),
                )
            })
            .collect();
        let examples = editing::group(
            "Messages you sent",
            "Paste a few you liked. Drafts copy their greeting, length, wording and sign-off.",
            palette,
        )
        .child(editing::entries(
            rows,
            "No messages yet. One or two are enough for drafts to start sounding like you.",
            palette,
        ))
        .child(
            ui::button(
                "voice-add-example",
                "Add message example",
                ui::quiet_face("+ add a message", palette).self_start(),
            )
            .on_click(cx.listener(|this, _, window, cx| {
                let id = this.alloc_id();
                let blank = Example {
                    slot: Slot::Message,
                    about: None,
                    subject: None,
                    text: String::new(),
                };
                this.examples.push(ExampleRow::new(id, &blank, window, cx));
                this.open = Some(id);
                cx.notify();
            })),
        );
        let rules = rules_group(
            "Rules for every message",
            "What a draft must always or never do, one rule per line.",
            ("voice-rules", "voice-rule", MESSAGE_RULES),
            &self.rules,
            palette,
            cx,
        );
        v_flex().gap(px(30.)).child(examples).child(rules)
    }

    fn essays(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let rows = self
            .answers
            .iter()
            .map(|row| {
                let example = row.typed(cx);
                let id = row.id;
                let form = (self.open == Some(id)).then(|| self.answer_form(row, palette, cx));
                editing::entry(
                    format!("voice-essay-{id}"),
                    Entry {
                        title: example.question,
                        detail: on_one_line(&example.answer),
                        missing: None,
                    },
                    form,
                    palette,
                    cx.listener(move |this, _, _, cx| this.toggle_open(id, cx)),
                )
            })
            .collect();
        let examples = editing::group(
            "Answers you wrote",
            "Paste a question from an application and the answer you gave. Drafts copy your tone, length and phrasing.",
            palette,
        )
        .child(editing::entries(
            rows,
            "No answers yet. One or two are enough for essays to start sounding like you.",
            palette,
        ))
        .child(
            ui::button(
                "voice-add-answer",
                "Add answer example",
                ui::quiet_face("+ add an answer", palette).self_start(),
            )
            .on_click(cx.listener(|this, _, window, cx| {
                let id = this.alloc_id();
                this.answers.push(AnswerRow::new(id, None, window, cx));
                this.open = Some(id);
                cx.notify();
            })),
        );
        let rules = rules_group(
            "Rules for every essay",
            "What an answer must always or never do, one rule per line.",
            ("voice-essay-rules", "voice-essay-rule", ESSAY_RULES),
            &self.answer_rules,
            palette,
            cx,
        );
        v_flex().gap(px(30.)).child(examples).child(rules)
    }
}

impl Render for VoiceEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Palette::of(cx);
        let tabs = [
            (Part::Messages, "voice-part-messages", "messages to people"),
            (Part::Essays, "voice-part-essays", "application essays"),
        ]
        .into_iter()
        .map(|(part, id, name)| {
            let (examples, rules) = match part {
                Part::Messages => (self.examples.len(), &self.rules),
                Part::Essays => (self.answers.len(), &self.answer_rules),
            };
            let mark = if part == Part::Messages && self.unfinished(cx) > 0 {
                Mark::Needed
            } else if examples > 0 || !written(rules, cx).is_empty() {
                Mark::Filled
            } else {
                Mark::Empty
            };
            let count = (examples > 0).then_some(examples);
            let face = editing::tab(name, count, mark, part == self.part, &palette);
            ui::button(id, format!("Show {name}"), face)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.part = part;
                    cx.notify();
                }))
                .into_any_element()
        })
        .collect();
        let body = match self.part {
            Part::Messages => self.messages(&palette, cx),
            Part::Essays => self.essays(&palette, cx),
        };
        let bar = editing::save_bar(
            "voice",
            &self.saving(cx),
            self.has_unsaved(cx),
            self.file.as_deref(),
            &palette,
            cx.listener(|this, _, window, cx| this.reload(window, cx)),
            cx.listener(|this, _, _, cx| this.save(cx)),
        );
        // Each part keeps its own place when the user comes back to it.
        let body = div()
            .id(("voice-editor", self.part as usize))
            .size_full()
            .overflow_y_scroll()
            .px(px(28.))
            .py(px(20.))
            .child(body);
        editing::layout(tabs, body, bar, &palette)
    }
}

/// The rules box, with how many it holds and some to start from. `ids` names the box and the
/// rules offered.
fn rules_group(
    title: &'static str,
    says: &'static str,
    ids: (&'static str, &'static str, &'static [&'static str]),
    rules: &Entity<TextareaState>,
    palette: &Palette,
    cx: &App,
) -> Div {
    let (id, offer_id, offered) = ids;
    let count = lines_of(&written(rules, cx)).len();
    editing::group(title, says, palette)
        .child(editing::area(id, title, rules))
        .child(ui::caps(editing::counted(count, "rule", "rules")).text_color(palette.faint))
        .children(editing::starters(offer_id, offered, rules, palette, cx))
}

fn on_one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, TestAppContext, WindowOptions};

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
            assert_eq!(window.find("voice-status").label(), Some("Saved"));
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
                editor.refresh(window, cx);
                assert_eq!(editor.rules.read(cx).value().as_ref(), "Edited");
            });
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn an_offered_rule_is_added_with_a_click_and_not_offered_again(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let scratch = tempfile::tempdir().unwrap();
        let file = scratch.path().join("voice.json");
        let (window, _) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| VoiceEditor::new(Some(file.clone()), window, cx))
            })
            .unwrap()
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("voice-part-essays", cx);
            window.render_frame(cx);
            window.click("voice-essay-rule-1", cx);
            window.render_frame(cx);
            assert!(window.try_find("voice-essay-rule-1").is_none());
            assert_eq!(window.find("voice-status").label(), Some("You have unsaved changes"));
            window.click("voice-save", cx);
            window.render_frame(cx);
            assert_eq!(window.find("voice-status").label(), Some("Saved"));
        })
        .unwrap();
        let saved = Voice::load(&file).unwrap();
        assert_eq!(saved.answer_rules, vec![ESSAY_RULES[1]]);
        assert!(saved.rules.is_empty());
    }
}
