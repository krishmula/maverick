//! The resume library: the Resumes panel in Settings, and the picks the Jobs tab makes from it.

use std::collections::HashMap;
use std::path::PathBuf;

use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, Entity, FontWeight, Global, InteractiveElement as _, IntoElement,
    ParentElement as _, PathPromptOptions, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    TestSupportExt as _, Window, div, px,
};
use maverick_core::answers::Answers;
use maverick_core::resumes::Resume;
use maverick_core::score::VARIANTS;
use maverick_core::store::{Store, StoreError};

use crate::ui::{self, Palette, Signal};

/// The resumes the user keeps and the resume picked for each posting, read from the database.
pub struct Library {
    database: Option<PathBuf>,
    resumes: Vec<Resume>,
    /// The resume picked for each posting, by posting address.
    picks: HashMap<String, i64>,
    problem: Option<String>,
}

struct Shared(Entity<Library>);

impl Global for Shared {}

impl Library {
    /// The one library of the app, made on first use.
    pub fn shared(database: Option<PathBuf>, cx: &mut App) -> Entity<Self> {
        if let Some(Shared(library)) = cx.try_global::<Shared>() {
            return library.clone();
        }
        let library = cx.new(|_| {
            let mut library = Self {
                database,
                resumes: Vec::new(),
                picks: HashMap::new(),
                problem: None,
            };
            library.reload();
            library
        });
        cx.set_global(Shared(library.clone()));
        library
    }

    pub fn resumes(&self) -> &[Resume] {
        &self.resumes
    }

    pub fn picked(&self, address: &str) -> Option<i64> {
        self.picks.get(address).copied()
    }

    /// The resume the answers file names, which the library always holds.
    fn answers_resume(&self) -> Option<PathBuf> {
        let answers = self.database.as_ref()?.with_file_name("answers.json");
        Answers::load(&answers).ok().map(|answers| answers.resume)
    }

    fn reload(&mut self) {
        let Some(database) = &self.database else {
            return;
        };
        let answers_resume = self.answers_resume();
        let read = Store::open(database).and_then(|mut store| {
            if let Some(path) = &answers_resume {
                store.keep_answers_resume(path)?;
            }
            Ok((store.resumes()?, store.resume_picks()?))
        });
        match read {
            Ok((resumes, picks)) => {
                self.resumes = resumes;
                self.picks = picks;
            }
            Err(error) => self.problem = Some(format!("Could not read your resumes: {error}")),
        }
    }

    /// Writes a change, then reads the library again.
    fn change(&mut self, change: impl FnOnce(&mut Store) -> Result<(), StoreError>, cx: &mut Context<Self>) {
        let Some(database) = &self.database else {
            return;
        };
        self.problem = Store::open(database)
            .and_then(|mut store| change(&mut store))
            .err()
            .map(|error| format!("Could not save the change to your resumes: {error}"));
        self.reload();
        cx.notify();
    }

    /// Picks the resume an application to the posting at `address` sends. `None` lets Maverick choose.
    /// The error says why the pick was not saved.
    pub fn pick(&mut self, address: &str, id: Option<i64>, cx: &mut Context<Self>) -> Result<(), String> {
        let database = self
            .database
            .as_ref()
            .ok_or("This system has no application data directory.")?;
        let saved = Store::open(database)
            .and_then(|store| store.pick_resume(address, id))
            .map_err(|error| format!("The resume pick was not saved: {error}"));
        self.reload();
        cx.notify();
        saved
    }

    /// Asks the user for resume files and adds them.
    fn add(&mut self, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Add".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            this.update(cx, |this, cx| {
                this.change(|store| paths.iter().try_for_each(|path| store.add_resume(path)), cx);
            })
            .ok();
        })
        .detach();
    }

    #[cfg(test)]
    pub fn add_paths(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        self.change(|store| paths.iter().try_for_each(|path| store.add_resume(path)), cx);
    }

    fn row(
        &self,
        index: usize,
        resume: &Resume,
        from_answers: bool,
        palette: &Palette,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let id = resume.id;
        let default = ui::button(
            ("resume-default", index),
            format!(
                "{} {}",
                resume.name,
                if resume.is_default {
                    "is the default"
                } else {
                    "make default"
                }
            ),
            h_flex()
                .gap(px(6.))
                .child(radio(resume.is_default, palette))
                .child(ui::caps("default").text_color(if resume.is_default { palette.ink } else { palette.muted })),
        )
        .on_click(cx.listener(move |this, _, _, cx| this.change(|store| store.set_default_resume(id), cx)));
        let variants = VARIANTS.iter().map(|variant| {
            let on = resume.variants.iter().any(|marked| marked == variant);
            let face = if on {
                ui::boxed(*variant, palette.ink)
                    .font_weight(FontWeight::SEMIBOLD)
                    .bg(palette.accent)
            } else {
                ui::boxed(*variant, palette.faint)
            };
            ui::button(
                SharedString::from(format!("resume-{index}-variant-{variant}")),
                format!("{} for {variant} {}", resume.name, if on { "on" } else { "off" }),
                face,
            )
            .on_click(
                cx.listener(move |this, _, _, cx| this.change(|store| store.toggle_resume_variant(id, variant), cx)),
            )
        });
        // The answers file names this resume, so it stays while the answers file names it.
        let remove = if from_answers {
            ui::caps("from your answers file")
                .text_color(palette.faint)
                .into_any_element()
        } else {
            ui::button(
                ("resume-remove", index),
                format!("Remove {}", resume.name),
                ui::quiet_face("remove", palette),
            )
            .tip("Take it out of Maverick. The file stays where it is.")
            .on_click(cx.listener(move |this, _, _, cx| this.change(|store| store.remove_resume(id), cx)))
            .into_any_element()
        };
        v_flex()
            .id(("resume", index))
            .test_support()
            .aria_label(resume.name.clone())
            .gap(px(8.))
            .px(px(14.))
            .py(px(12.))
            .border_1()
            .border_color(palette.line)
            .bg(palette.surface)
            .child(
                h_flex()
                    .gap(px(10.))
                    .child(ui::square(if resume.is_missing() {
                        palette.signal(Signal::Failed)
                    } else {
                        palette.signal(Signal::Done)
                    }))
                    .child(ui::serif(resume.name.clone()).text_color(palette.ink))
                    .children(
                        resume
                            .is_missing()
                            .then(|| ui::chip(Signal::Failed, "file missing", palette)),
                    )
                    .child(div().flex_1())
                    .child(default)
                    .child(remove),
            )
            .child(
                ui::caps(resume.path.display().to_string())
                    .text_color(palette.faint)
                    .truncate(),
            )
            .child(
                h_flex()
                    .gap(px(4.))
                    .flex_wrap()
                    .child(ui::caps("for").text_color(palette.muted).mr(px(4.)))
                    .children(variants),
            )
            .into_any_element()
    }
}

impl Render for Library {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Palette::of(cx);
        let count = self.resumes.len();
        let empty = (count == 0).then(|| {
            ui::serif("Add a resume so Maverick has one to send.")
                .text_color(palette.muted)
                .max_w(px(620.))
        });
        let resumes: Vec<Resume> = self.resumes.clone();
        let answers_resume = self.answers_resume();
        let mut rows = Vec::with_capacity(count);
        for (index, resume) in resumes.iter().enumerate() {
            let from_answers = answers_resume.as_ref() == Some(&resume.path);
            rows.push(self.row(index, resume, from_answers, &palette, cx));
        }
        v_flex()
            .id("resumes-panel")
            .gap(px(12.))
            .child(
                h_flex()
                    .justify_between()
                    .child(ui::caps("resumes").text_color(palette.muted))
                    .child(ui::caps(format!("{count} kept")).text_color(palette.faint)),
            )
            .child(
                ui::serif(
                    "Each application sends the resume you pick on its posting in the Jobs tab. With no pick, it \
                     sends the resume marked for the variant scoring chose, else the default. What the form says \
                     about your jobs comes from the resume it sends.",
                )
                .text_color(palette.muted)
                .max_w(px(620.)),
            )
            .children(
                self.problem
                    .clone()
                    .map(|problem| ui::serif(problem).text_color(palette.signal(Signal::Failed))),
            )
            .children(empty)
            .children(rows)
            .child(
                div().child(
                    ui::button(
                        "add-resume",
                        "Add a resume",
                        ui::primary_face("+ add resume", None, &palette),
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.add(cx))),
                ),
            )
    }
}

fn radio(on: bool, palette: &Palette) -> gpui_kit::Div {
    let ring = div()
        .size(px(11.))
        .rounded_full()
        .border_1()
        .border_color(if on { palette.ink } else { palette.muted })
        .flex()
        .items_center()
        .justify_center();
    if on {
        ring.child(div().size(px(5.)).rounded_full().bg(palette.ink))
    } else {
        ring
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, TestAppContext, WindowOptions};
    use maverick_core::store::Store;

    use super::Library;

    #[gpui_kit::test]
    fn the_panel_sets_the_default_marks_variants_and_removes_resumes(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let paths = [scratch.path().join("Backend.pdf"), scratch.path().join("Agents.pdf")];
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let library = cx.update(|cx| Library::shared(Some(database.clone()), cx));
        library.update(cx, |library, cx| library.add_paths(&paths, cx));
        let (window, _) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |_, _| library.clone()).expect("the test window opens")
        });
        let saved = || {
            Store::open(&database)
                .unwrap()
                .resumes()
                .unwrap()
                .into_iter()
                .map(|resume| (resume.name, resume.is_default, resume.variants))
                .collect::<Vec<_>>()
        };
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            // Backend came first, so it is the default and shows first.
            assert_eq!(window.find(("resume", 0usize)).label(), Some("Backend"));
            assert_eq!(
                window.find(("resume-default", 1usize)).label(),
                Some("Agents make default")
            );
            window.click(("resume-default", 1usize), cx);
            window.render_frame(cx);
            // Agents is the default now, so it moves to the top.
            window.click("resume-0-variant-Agentic AI", cx);
            window.render_frame(cx);
            window.click(("resume-remove", 1usize), cx);
        })
        .unwrap();
        assert_eq!(saved(), [("Agents".into(), true, vec!["Agentic AI".to_owned()])]);
    }

    #[gpui_kit::test]
    fn the_answers_files_resume_is_the_default_and_cannot_be_removed(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let (general, infra) = (scratch.path().join("General.pdf"), scratch.path().join("Infra.pdf"));
        std::fs::write(
            scratch.path().join("answers.json"),
            serde_json::json!({ "name": "Ada Example", "email": "ada@example.com", "phone": "+1 555 0100", "resume": general })
                .to_string(),
        )
        .unwrap();
        // Infra went in first, before the library held the answers file's resume.
        Store::open(&database).unwrap().add_resume(&infra).unwrap();
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let library = cx.update(|cx| Library::shared(Some(database.clone()), cx));
        let (window, _) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |_, _| library.clone()).expect("the test window opens")
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find(("resume", 0usize)).label(), Some("General"));
            assert_eq!(
                window.find(("resume-default", 0usize)).label(),
                Some("General is the default")
            );
            assert!(window.try_find(("resume-remove", 0usize)).is_none());
            assert_eq!(window.find(("resume-remove", 1usize)).label(), Some("Remove Infra"));
        })
        .unwrap();
    }
}
