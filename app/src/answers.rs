//! The personal details editor: reads and writes every field of `answers.json`.

use std::path::PathBuf;

use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Div, ElementId, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    PathPromptOptions, Render, Role, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    TestSupportExt as _, Window, div, px,
};
use maverick_core::answers::{Address, Answers, LegalName, Pay, Rule, School, Standing, Work};

use crate::resumes::Library;
use crate::ui::{self, Palette, Signal};

struct WorkRow {
    id: usize,
    title: Entity<InputState>,
    company: Entity<InputState>,
    location: Entity<InputState>,
    from: Entity<InputState>,
    to: Entity<InputState>,
    description: Entity<TextareaState>,
}

impl WorkRow {
    fn new(id: usize, work: Option<&Work>, window: &mut Window, cx: &mut Context<AnswersEditor>) -> Self {
        let title = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("Senior Software Engineer");
            if let Some(work) = work {
                input.set_value(work.title.clone(), window, cx);
            }
            input
        });
        let company = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("Example Co");
            if let Some(work) = work {
                input.set_value(work.company.clone(), window, cx);
            }
            input
        });
        let location = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("San Francisco, CA");
            if let Some(work) = work {
                input.set_value(work.location.clone(), window, cx);
            }
            input
        });
        let from = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("2023-06");
            if let Some(work) = work {
                input.set_value(work.from.clone(), window, cx);
            }
            input
        });
        let to = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("Present (leave blank)");
            if let Some(to) = work.and_then(|work| work.to.clone()) {
                input.set_value(to, window, cx);
            }
            input
        });
        let description = cx.new(|cx| {
            let mut input = TextareaState::new(window, cx)
                .auto_grow(2, 6)
                .placeholder("Key responsibilities and impact");
            if let Some(work) = work {
                input.set_value(work.description.clone(), window, cx);
            }
            input
        });
        Self {
            id,
            title,
            company,
            location,
            from,
            to,
            description,
        }
    }

    fn to_work(&self, cx: &App) -> Option<Work> {
        let title = self.title.read(cx).value().trim().to_owned();
        let company = self.company.read(cx).value().trim().to_owned();
        if title.is_empty() && company.is_empty() {
            return None;
        }
        Some(Work {
            title,
            company,
            location: self.location.read(cx).value().trim().to_owned(),
            from: self.from.read(cx).value().trim().to_owned(),
            to: non_empty(self.to.read(cx).value().as_ref()),
            description: self.description.read(cx).value().trim().to_owned(),
        })
    }
}

struct SchoolRow {
    id: usize,
    school: Entity<InputState>,
    degree: Entity<InputState>,
    field: Entity<InputState>,
    from: Entity<InputState>,
    to: Entity<InputState>,
    grade: Entity<InputState>,
}

impl SchoolRow {
    fn new(id: usize, school: Option<&School>, window: &mut Window, cx: &mut Context<AnswersEditor>) -> Self {
        let name = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("University of Illinois");
            if let Some(school) = school {
                input.set_value(school.school.clone(), window, cx);
            }
            input
        });
        let degree = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("Bachelor of Science");
            if let Some(school) = school {
                input.set_value(school.degree.clone(), window, cx);
            }
            input
        });
        let field = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("Computer Science");
            if let Some(school) = school {
                input.set_value(school.field.clone(), window, cx);
            }
            input
        });
        let from = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("2018");
            if let Some(from) = school.and_then(|school| school.from.clone()) {
                input.set_value(from, window, cx);
            }
            input
        });
        let to = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("2022");
            if let Some(to) = school.and_then(|school| school.to.clone()) {
                input.set_value(to, window, cx);
            }
            input
        });
        let grade = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("3.9");
            if let Some(grade) = school.and_then(|school| school.grade.clone()) {
                input.set_value(grade, window, cx);
            }
            input
        });
        Self {
            id,
            school: name,
            degree,
            field,
            from,
            to,
            grade,
        }
    }

    fn to_school(&self, cx: &App) -> Option<School> {
        let school = self.school.read(cx).value().trim().to_owned();
        let degree = self.degree.read(cx).value().trim().to_owned();
        if school.is_empty() && degree.is_empty() {
            return None;
        }
        Some(School {
            school,
            degree,
            field: self.field.read(cx).value().trim().to_owned(),
            from: non_empty(self.from.read(cx).value().as_ref()),
            to: non_empty(self.to.read(cx).value().as_ref()),
            grade: non_empty(self.grade.read(cx).value().as_ref()),
        })
    }
}

struct RuleRow {
    id: usize,
    any: Entity<TextareaState>,
    not: Entity<TextareaState>,
    answer: Entity<InputState>,
}

impl RuleRow {
    fn new(id: usize, rule: Option<&Rule>, window: &mut Window, cx: &mut Context<AnswersEditor>) -> Self {
        let any = cx.new(|cx| {
            let mut input = TextareaState::new(window, cx)
                .auto_grow(2, 6)
                .placeholder("One match phrase per line");
            if let Some(rule) = rule {
                input.set_value(rule.any.join("\n"), window, cx);
            }
            input
        });
        let not = cx.new(|cx| {
            let mut input = TextareaState::new(window, cx)
                .auto_grow(2, 6)
                .placeholder("Optional exclusions, one per line");
            if let Some(rule) = rule {
                input.set_value(rule.not.join("\n"), window, cx);
            }
            input
        });
        let answer = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("https://linkedin.com/in/ada");
            if let Some(rule) = rule {
                input.set_value(rule.answer.clone(), window, cx);
            }
            input
        });
        Self { id, any, not, answer }
    }

    fn to_rule(&self, cx: &App) -> Option<Rule> {
        let any = parse_lines(self.any.read(cx).value().as_ref());
        let answer = self.answer.read(cx).value().trim().to_owned();
        if any.is_empty() || answer.is_empty() {
            return None;
        }
        Some(Rule {
            any,
            not: parse_lines(self.not.read(cx).value().as_ref()),
            answer,
        })
    }
}

pub struct AnswersEditor {
    answers_file: Option<PathBuf>,
    library: Entity<Library>,
    /// The last saved or loaded state on disk.
    answers: Answers,
    draft_resume: PathBuf,
    draft_transcript: Option<PathBuf>,
    draft_standing: Standing,
    dirty: bool,
    populating: bool,
    name: Entity<InputState>,
    legal_first: Entity<InputState>,
    legal_last: Entity<InputState>,
    email: Entity<InputState>,
    phone: Entity<InputState>,
    location: Entity<InputState>,
    target: Entity<TextareaState>,
    street: Entity<InputState>,
    city: Entity<InputState>,
    region: Entity<InputState>,
    postal_code: Entity<InputState>,
    country: Entity<InputState>,
    pay_fallback: Entity<InputState>,
    work_rows: Vec<WorkRow>,
    school_rows: Vec<SchoolRow>,
    facts: Entity<TextareaState>,
    background: Entity<TextareaState>,
    disclosures: Entity<TextareaState>,
    rule_rows: Vec<RuleRow>,
    next_row_id: usize,
    status: Option<(Signal, String)>,
    _subscriptions: Vec<Subscription>,
}

impl AnswersEditor {
    pub fn new(
        answers_file: Option<PathBuf>,
        database: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let library = Library::shared(database, cx);
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Ada Example"));
        let legal_first = cx.new(|cx| InputState::new(window, cx).placeholder("Optional legal first name"));
        let legal_last = cx.new(|cx| InputState::new(window, cx).placeholder("Optional legal last name"));
        let email = cx.new(|cx| InputState::new(window, cx).placeholder("ada@example.com"));
        let phone = cx.new(|cx| InputState::new(window, cx).placeholder("+1 555 0100"));
        let location = cx.new(|cx| InputState::new(window, cx).placeholder("San Francisco, CA"));
        let target = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 6)
                .placeholder("One role or focus per line (e.g. Backend Engineer)")
        });
        let street = cx.new(|cx| InputState::new(window, cx).placeholder("123 Main St"));
        let city = cx.new(|cx| InputState::new(window, cx).placeholder("San Francisco"));
        let region = cx.new(|cx| InputState::new(window, cx).placeholder("California"));
        let postal_code = cx.new(|cx| InputState::new(window, cx).placeholder("94105"));
        let country = cx.new(|cx| InputState::new(window, cx).placeholder("United States of America"));
        let pay_fallback = cx.new(|cx| InputState::new(window, cx).placeholder("180000"));
        let facts = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(3, 10)
                .placeholder("One fact per line (work authorization, visa sponsorship, GitHub/LinkedIn URLs)")
        });
        let background = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(4, 12)
                .placeholder("Resume text, one line per entry, used for scoring and essay questions")
        });
        let disclosures = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(3, 8)
                .placeholder("One statement per line (gender, ethnicity, veteran status, disability)")
        });

        let mut _subscriptions = vec![cx.observe(&library, |_, _, cx| cx.notify())];
        for input in [
            &name,
            &legal_first,
            &legal_last,
            &email,
            &phone,
            &location,
            &street,
            &city,
            &region,
            &postal_code,
            &country,
            &pay_fallback,
        ] {
            _subscriptions.push(
                cx.subscribe_in(input, window, |this, _, event: &InputEvent, _, cx| match event {
                    InputEvent::Change if !this.populating => {
                        this.dirty = true;
                    }
                    InputEvent::PressEnter { .. } => {
                        this.save(cx);
                    }
                    _ => {}
                }),
            );
        }
        for textarea in [&target, &facts, &background, &disclosures] {
            _subscriptions.push(cx.observe(textarea, |this, _, _| {
                if !this.populating {
                    this.dirty = true;
                }
            }));
        }

        let mut editor = Self {
            answers_file,
            library,
            answers: Answers::default(),
            draft_resume: PathBuf::new(),
            draft_transcript: None,
            draft_standing: Standing::default(),
            dirty: false,
            populating: false,
            name,
            legal_first,
            legal_last,
            email,
            phone,
            location,
            target,
            street,
            city,
            region,
            postal_code,
            country,
            pay_fallback,
            work_rows: Vec::new(),
            school_rows: Vec::new(),
            facts,
            background,
            disclosures,
            rule_rows: Vec::new(),
            next_row_id: 0,
            status: None,
            _subscriptions,
        };
        editor.refresh(window, cx);
        editor
    }

    /// Reads `answers.json` from disk and populates every input in the editor.
    /// Keeps unsaved edits intact if the user has already started changing fields.
    pub fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dirty {
            return;
        }
        let Some(path) = &self.answers_file else {
            return;
        };
        match Answers::load_optional(path) {
            Ok(Some(loaded)) => {
                self.answers = loaded;
                self.status = None;
            }
            Ok(None) => {
                self.answers = Answers::default();
                self.status = None;
            }
            Err(error) => {
                self.status = Some((Signal::Failed, error));
                cx.notify();
                return;
            }
        }
        self.populate_inputs(window, cx);
        cx.notify();
    }

    /// Saves pending edits when the user leaves Setup without clicking Save first.
    pub fn save_if_dirty(&mut self, cx: &mut Context<Self>) {
        if self.dirty {
            self.save(cx);
        }
    }

    fn populate_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.populating = true;
        self.draft_resume = self.answers.resume.clone();
        self.draft_transcript = self.answers.transcript.clone();
        self.draft_standing = self.answers.standing;
        let name = self.answers.name.clone();
        let legal_first = self
            .answers
            .legal_name
            .as_ref()
            .map(|legal| legal.first.clone())
            .unwrap_or_default();
        let legal_last = self
            .answers
            .legal_name
            .as_ref()
            .map(|legal| legal.last.clone())
            .unwrap_or_default();
        let email = self.answers.email.clone();
        let phone = self.answers.phone.clone();
        let location = self.answers.location.clone().unwrap_or_default();
        let target = self.answers.target.join("\n");
        let (street, city, region, postal_code, country) = match &self.answers.address {
            Some(address) => (
                address.street.clone(),
                address.city.clone(),
                address.region.clone(),
                address.postal_code.clone(),
                address.country.clone(),
            ),
            None => (
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
            ),
        };
        let pay_fallback = self
            .answers
            .standing
            .pay_without_a_range
            .map(|pay| pay.to_string())
            .unwrap_or_default();
        let facts = self.answers.facts.join("\n");
        let background = self.answers.background.join("\n");
        let disclosures = self.answers.disclosures.join("\n");

        self.name.update(cx, |input, cx| input.set_value(name, window, cx));
        self.legal_first
            .update(cx, |input, cx| input.set_value(legal_first, window, cx));
        self.legal_last
            .update(cx, |input, cx| input.set_value(legal_last, window, cx));
        self.email.update(cx, |input, cx| input.set_value(email, window, cx));
        self.phone.update(cx, |input, cx| input.set_value(phone, window, cx));
        self.location
            .update(cx, |input, cx| input.set_value(location, window, cx));
        self.target.update(cx, |input, cx| input.set_value(target, window, cx));
        self.street.update(cx, |input, cx| input.set_value(street, window, cx));
        self.city.update(cx, |input, cx| input.set_value(city, window, cx));
        self.region.update(cx, |input, cx| input.set_value(region, window, cx));
        self.postal_code
            .update(cx, |input, cx| input.set_value(postal_code, window, cx));
        self.country
            .update(cx, |input, cx| input.set_value(country, window, cx));
        self.pay_fallback
            .update(cx, |input, cx| input.set_value(pay_fallback, window, cx));
        self.facts.update(cx, |input, cx| input.set_value(facts, window, cx));
        self.background
            .update(cx, |input, cx| input.set_value(background, window, cx));
        self.disclosures
            .update(cx, |input, cx| input.set_value(disclosures, window, cx));

        let work = self.answers.work.clone();
        self.work_rows = work
            .iter()
            .map(|entry| {
                let id = self.alloc_row_id();
                WorkRow::new(id, Some(entry), window, cx)
            })
            .collect();

        let education = self.answers.education.clone();
        self.school_rows = education
            .iter()
            .map(|entry| {
                let id = self.alloc_row_id();
                SchoolRow::new(id, Some(entry), window, cx)
            })
            .collect();

        let rules = self.answers.rules.clone();
        self.rule_rows = rules
            .iter()
            .map(|entry| {
                let id = self.alloc_row_id();
                RuleRow::new(id, Some(entry), window, cx)
            })
            .collect();
        self.populating = false;
        self.dirty = false;
    }

    fn alloc_row_id(&mut self) -> usize {
        let id = self.next_row_id;
        self.next_row_id += 1;
        id
    }

    /// True when the saved or loaded answers have both a name and an email.
    pub fn is_ready(&self) -> bool {
        !self.answers.name.trim().is_empty() && !self.answers.email.trim().is_empty()
    }

    /// The resume path currently chosen in the editor, or the first resume in the library as a fallback.
    fn display_resume(&self, cx: &App) -> Option<PathBuf> {
        if !self.draft_resume.as_os_str().is_empty() {
            return Some(self.draft_resume.clone());
        }
        self.library
            .read(cx)
            .resumes()
            .first()
            .map(|resume| resume.file().to_owned())
    }

    fn build_answers(&self, cx: &Context<Self>) -> Result<Answers, String> {
        let pay_without_a_range = parse_optional_pay(self.pay_fallback.read(cx).value().as_ref())?;

        let mut candidate = self.answers.clone();
        candidate.name = self.name.read(cx).value().trim().to_owned();
        let legal_first = self.legal_first.read(cx).value().trim().to_owned();
        let legal_last = self.legal_last.read(cx).value().trim().to_owned();
        candidate.legal_name = if legal_first.is_empty() && legal_last.is_empty() {
            None
        } else {
            Some(LegalName {
                first: legal_first,
                last: legal_last,
            })
        };
        candidate.email = self.email.read(cx).value().trim().to_owned();
        candidate.phone = self.phone.read(cx).value().trim().to_owned();
        candidate.location = non_empty(self.location.read(cx).value().as_ref());
        candidate.target = parse_lines(self.target.read(cx).value().as_ref());

        candidate.resume = if !self.draft_resume.as_os_str().is_empty() {
            self.draft_resume.clone()
        } else {
            self.display_resume(cx).unwrap_or_default()
        };
        candidate.transcript = self.draft_transcript.clone();

        let street = self.street.read(cx).value().trim().to_owned();
        let city = self.city.read(cx).value().trim().to_owned();
        let region = self.region.read(cx).value().trim().to_owned();
        let postal_code = self.postal_code.read(cx).value().trim().to_owned();
        let country = self.country.read(cx).value().trim().to_owned();
        candidate.address = if street.is_empty()
            && city.is_empty()
            && region.is_empty()
            && postal_code.is_empty()
            && country.is_empty()
        {
            None
        } else {
            Some(Address {
                street,
                city,
                region,
                postal_code,
                country,
            })
        };

        candidate.standing = self.draft_standing;
        candidate.standing.pay_without_a_range = pay_without_a_range;
        candidate.work = self.work_rows.iter().filter_map(|row| row.to_work(cx)).collect();
        candidate.education = self.school_rows.iter().filter_map(|row| row.to_school(cx)).collect();
        candidate.facts = parse_lines(self.facts.read(cx).value().as_ref());
        candidate.background = parse_lines(self.background.read(cx).value().as_ref());
        candidate.disclosures = parse_lines(self.disclosures.read(cx).value().as_ref());
        candidate.rules = self.rule_rows.iter().filter_map(|row| row.to_rule(cx)).collect();
        Ok(candidate)
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let candidate = match self.build_answers(cx) {
            Ok(candidate) => candidate,
            Err(error) => {
                self.status = Some((Signal::Failed, error));
                cx.notify();
                return;
            }
        };
        let Some(path) = &self.answers_file else {
            self.status = Some((
                Signal::Failed,
                "This system has no application data directory.".to_owned(),
            ));
            cx.notify();
            return;
        };
        match candidate.save(path) {
            Ok(()) => {
                self.draft_resume = candidate.resume.clone();
                self.draft_transcript = candidate.transcript.clone();
                self.answers = candidate;
                self.dirty = false;
                self.status = Some((Signal::Done, "Saved.".to_owned()));
            }
            Err(error) => self.status = Some((Signal::Failed, error)),
        }
        cx.notify();
    }

    fn pick_resume(&mut self, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose your resume PDF".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update(cx, |this, cx| {
                this.draft_resume = path;
                this.dirty = true;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn pick_transcript(&mut self, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose your school transcript".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update(cx, |this, cx| {
                this.draft_transcript = Some(path);
                this.dirty = true;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn clear_transcript(&mut self, cx: &mut Context<Self>) {
        self.draft_transcript = None;
        self.dirty = true;
        cx.notify();
    }

    fn add_work(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.alloc_row_id();
        self.work_rows.push(WorkRow::new(id, None, window, cx));
        self.dirty = true;
        cx.notify();
    }

    fn remove_work(&mut self, id: usize, cx: &mut Context<Self>) {
        self.work_rows.retain(|row| row.id != id);
        self.dirty = true;
        cx.notify();
    }

    fn add_school(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.alloc_row_id();
        self.school_rows.push(SchoolRow::new(id, None, window, cx));
        self.dirty = true;
        cx.notify();
    }

    fn remove_school(&mut self, id: usize, cx: &mut Context<Self>) {
        self.school_rows.retain(|row| row.id != id);
        self.dirty = true;
        cx.notify();
    }

    fn add_rule(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.alloc_row_id();
        self.rule_rows.push(RuleRow::new(id, None, window, cx));
        self.dirty = true;
        cx.notify();
    }

    fn remove_rule(&mut self, id: usize, cx: &mut Context<Self>) {
        self.rule_rows.retain(|row| row.id != id);
        self.dirty = true;
        cx.notify();
    }

    fn open_file(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.answers_file.clone() else {
            self.status = Some((
                Signal::Failed,
                "This system has no application data directory.".to_owned(),
            ));
            cx.notify();
            return;
        };
        if !path.exists() {
            let candidate = match self.build_answers(cx) {
                Ok(candidate) => candidate,
                Err(error) => {
                    self.status = Some((Signal::Failed, error));
                    cx.notify();
                    return;
                }
            };
            if let Err(error) = candidate.save(&path) {
                self.status = Some((Signal::Failed, error));
                cx.notify();
                return;
            }
            self.answers = candidate;
            self.dirty = false;
        }
        cx.reveal_path(&path);
    }

    fn field_row(
        &self,
        label: &'static str,
        id: impl Into<ElementId>,
        aria: impl Into<SharedString>,
        input: &Entity<InputState>,
        palette: &Palette,
    ) -> Div {
        h_flex()
            .gap(px(12.))
            .py(px(6.))
            .border_b_1()
            .border_color(palette.line)
            .child(ui::caps(label).w(px(130.)).flex_none().text_color(palette.muted))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .max_w(px(460.))
                    .child(Input::new(input).id(id).aria_label(aria)),
            )
    }

    fn textarea_field(
        &self,
        label: &'static str,
        hint: &'static str,
        id: &'static str,
        aria: &'static str,
        state: &Entity<TextareaState>,
        palette: &Palette,
    ) -> Div {
        v_flex()
            .gap(px(6.))
            .py(px(8.))
            .border_b_1()
            .border_color(palette.line)
            .child(
                h_flex()
                    .justify_between()
                    .gap(px(8.))
                    .child(ui::caps(label).text_color(palette.muted))
                    .child(ui::caps(hint).text_color(palette.faint)),
            )
            .child(
                div()
                    .id(id)
                    .test_support()
                    .w_full()
                    .max_w(px(620.))
                    .child(Textarea::new(state).accessibility_id(id).aria_label(aria)),
            )
    }

    fn action_bar(&self, save_id: &'static str, show_status: bool, palette: &Palette, cx: &mut Context<Self>) -> Div {
        h_flex()
            .gap(px(10.))
            .py(px(6.))
            .child(
                ui::button(save_id, "Save", ui::primary_face("save", None, palette))
                    .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
            )
            .when(show_status, |row| {
                row.child(
                    ui::button(
                        "answers-open-file",
                        "Open answers.json",
                        ui::quiet_face("open answers.json", palette),
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.open_file(cx))),
                )
                .children(self.status.as_ref().map(|(signal, message)| {
                    h_flex()
                        .id("answers-status")
                        .test_support()
                        .role(Role::Label)
                        .aria_label(message.clone())
                        .gap(px(6.))
                        .child(ui::square(palette.signal(*signal)))
                        .child(ui::serif(message.clone()).text_color(palette.signal(*signal)))
                }))
            })
    }

    fn basics_section(&self, palette: &Palette) -> Div {
        v_flex()
            .gap(px(2.))
            .child(section_heading("basics", None, false, palette))
            .child(self.field_row("full name", "answers-name", "Name", &self.name, palette))
            .child(self.field_row(
                "legal first name",
                "answers-legal-first",
                "Legal first name",
                &self.legal_first,
                palette,
            ))
            .child(self.field_row(
                "legal last name",
                "answers-legal-last",
                "Legal last name",
                &self.legal_last,
                palette,
            ))
            .child(self.field_row("email", "answers-email", "Email", &self.email, palette))
            .child(self.field_row("phone", "answers-phone", "Phone", &self.phone, palette))
            .child(self.field_row("location", "answers-location", "Location", &self.location, palette))
            .child(self.textarea_field(
                "target roles",
                "one role per line",
                "answers-target",
                "Target roles",
                &self.target,
                palette,
            ))
    }

    fn files_section(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let resume = self.display_resume(cx);
        let resume_text = match &resume {
            Some(path) => path.display().to_string(),
            None => "No resume selected".to_owned(),
        };
        let resume_color = if resume.is_some() { palette.ink } else { palette.faint };

        let transcript_text = match &self.draft_transcript {
            Some(path) => path.display().to_string(),
            None => "No transcript selected".to_owned(),
        };
        let transcript_color = if self.draft_transcript.is_some() {
            palette.ink
        } else {
            palette.faint
        };

        v_flex()
            .gap(px(2.))
            .child(section_heading("files", None, true, palette))
            .child(
                h_flex()
                    .gap(px(12.))
                    .py(px(6.))
                    .border_b_1()
                    .border_color(palette.line)
                    .child(ui::caps("resume").w(px(130.)).flex_none().text_color(palette.muted))
                    .child(
                        div()
                            .id("answers-resume")
                            .test_support()
                            .role(Role::Label)
                            .aria_label(resume_text.clone())
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(resume_color)
                            .child(SharedString::from(resume_text)),
                    )
                    .child(
                        ui::button(
                            "answers-pick-resume",
                            "Pick resume",
                            ui::quiet_face("pick resume", palette),
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.pick_resume(cx))),
                    ),
            )
            .child(
                h_flex()
                    .gap(px(12.))
                    .py(px(6.))
                    .border_b_1()
                    .border_color(palette.line)
                    .child(ui::caps("transcript").w(px(130.)).flex_none().text_color(palette.muted))
                    .child(
                        div()
                            .id("answers-transcript")
                            .test_support()
                            .role(Role::Label)
                            .aria_label(transcript_text.clone())
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(transcript_color)
                            .child(SharedString::from(transcript_text)),
                    )
                    .child(
                        ui::button(
                            "answers-pick-transcript",
                            "Pick transcript",
                            ui::quiet_face("pick transcript", palette),
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.pick_transcript(cx))),
                    )
                    .children(self.draft_transcript.is_some().then(|| {
                        ui::button(
                            "answers-clear-transcript",
                            "Clear transcript",
                            ui::quiet_face("clear", palette),
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.clear_transcript(cx)))
                    })),
            )
    }

    fn address_section(&self, palette: &Palette) -> Div {
        v_flex()
            .gap(px(2.))
            .child(section_heading(
                "mailing address",
                Some("Leave all five blank if you do not want Maverick to fill postal addresses."),
                true,
                palette,
            ))
            .child(self.field_row("street", "answers-street", "Street", &self.street, palette))
            .child(self.field_row("city", "answers-city", "City", &self.city, palette))
            .child(self.field_row(
                "state / region",
                "answers-region",
                "State or region",
                &self.region,
                palette,
            ))
            .child(self.field_row(
                "postal code",
                "answers-postal-code",
                "Postal code",
                &self.postal_code,
                palette,
            ))
            .child(self.field_row("country", "answers-country", "Country", &self.country, palette))
    }

    fn standing_section(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let midpoint = matches!(self.draft_standing.pay, Some(Pay::PostedMidpoint));

        v_flex()
            .gap(px(8.))
            .child(section_heading(
                "standing choices",
                Some(
                    "These choices apply to every application. Certifications and other signatures stay in Needs You.",
                ),
                true,
                palette,
            ))
            .child(toggle_row(
                "answers-terms",
                "Accept application and account terms and conditions",
                self.draft_standing.agrees_to_terms,
                palette,
                cx.listener(|this, _, _, cx| {
                    this.draft_standing.agrees_to_terms = !this.draft_standing.agrees_to_terms;
                    this.dirty = true;
                    cx.notify();
                }),
            ))
            .child(toggle_row(
                "answers-privacy",
                "Accept privacy notices and personal data processing",
                self.draft_standing.privacy,
                palette,
                cx.listener(|this, _, _, cx| {
                    this.draft_standing.privacy = !this.draft_standing.privacy;
                    this.dirty = true;
                    cx.notify();
                }),
            ))
            .child(toggle_row(
                "answers-interview_recording",
                "Allow interview recording",
                self.draft_standing.interview_recording,
                palette,
                cx.listener(|this, _, _, cx| {
                    this.draft_standing.interview_recording = !this.draft_standing.interview_recording;
                    this.dirty = true;
                    cx.notify();
                }),
            ))
            .child(toggle_row(
                "answers-confidentiality",
                "Accept confidentiality and non-disclosure agreements",
                self.draft_standing.confidentiality,
                palette,
                cx.listener(|this, _, _, cx| {
                    this.draft_standing.confidentiality = !this.draft_standing.confidentiality;
                    this.dirty = true;
                    cx.notify();
                }),
            ))
            .child(toggle_row(
                "answers-arbitration",
                "Accept arbitration agreements",
                self.draft_standing.arbitration,
                palette,
                cx.listener(|this, _, _, cx| {
                    this.draft_standing.arbitration = !this.draft_standing.arbitration;
                    this.dirty = true;
                    cx.notify();
                }),
            ))
            .child(toggle_row(
                "answers-future-contact",
                "Let companies contact you about other jobs",
                self.draft_standing.future_contact,
                palette,
                cx.listener(|this, _, _, cx| {
                    this.draft_standing.future_contact = !this.draft_standing.future_contact;
                    this.dirty = true;
                    cx.notify();
                }),
            ))
            .child(toggle_row(
                "answers-oracle-signature",
                "Sign Oracle applications with your full legal name",
                self.draft_standing.oracle_signature,
                palette,
                cx.listener(|this, _, _, cx| {
                    this.draft_standing.oracle_signature = !this.draft_standing.oracle_signature;
                    this.dirty = true;
                    cx.notify();
                }),
            ))
            .child(toggle_row(
                "answers-pay-midpoint",
                "Answer expected pay with the posted midpoint",
                midpoint,
                palette,
                cx.listener(|this, _, _, cx| {
                    this.draft_standing.pay = match this.draft_standing.pay {
                        Some(Pay::PostedMidpoint) => None,
                        None => Some(Pay::PostedMidpoint),
                    };
                    this.dirty = true;
                    cx.notify();
                }),
            ))
            .child(self.field_row(
                "fallback pay",
                "answers-pay-fallback",
                "Fallback yearly pay when no range is posted",
                &self.pay_fallback,
                palette,
            ))
    }

    fn work_section(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let rows = self.work_rows.iter().enumerate().map(|(ix, row)| {
            let row_id = row.id;
            v_flex()
                .gap(px(6.))
                .p(px(10.))
                .border_1()
                .border_color(palette.line)
                .bg(palette.surface)
                .max_w(px(620.))
                .child(
                    h_flex()
                        .justify_between()
                        .child(ui::caps(format!("job {}", ix + 1)).text_color(palette.muted))
                        .child(
                            ui::button(
                                format!("answers-work-{ix}-remove"),
                                format!("Remove job {}", ix + 1),
                                ui::quiet_face("remove", palette),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| this.remove_work(row_id, cx))),
                        ),
                )
                .child(
                    h_flex()
                        .gap(px(10.))
                        .child(compact_input(
                            "title",
                            format!("answers-work-{ix}-title"),
                            format!("Job {} title", ix + 1),
                            &row.title,
                            palette,
                        ))
                        .child(compact_input(
                            "company",
                            format!("answers-work-{ix}-company"),
                            format!("Job {} company", ix + 1),
                            &row.company,
                            palette,
                        )),
                )
                .child(
                    h_flex()
                        .gap(px(10.))
                        .child(compact_input(
                            "location",
                            format!("answers-work-{ix}-location"),
                            format!("Job {} location", ix + 1),
                            &row.location,
                            palette,
                        ))
                        .child(compact_input(
                            "from (yyyy-mm)",
                            format!("answers-work-{ix}-from"),
                            format!("Job {} start month", ix + 1),
                            &row.from,
                            palette,
                        ))
                        .child(compact_input(
                            "to (yyyy-mm)",
                            format!("answers-work-{ix}-to"),
                            format!("Job {} end month", ix + 1),
                            &row.to,
                            palette,
                        )),
                )
                .child(
                    v_flex()
                        .gap(px(4.))
                        .child(ui::caps("description").text_color(palette.muted))
                        .child(
                            div()
                                .id(SharedString::from(format!("answers-work-{ix}-description")))
                                .test_support()
                                .child(
                                    Textarea::new(&row.description)
                                        .accessibility_id(format!("answers-work-{ix}-description"))
                                        .aria_label(format!("Job {} description", ix + 1)),
                                ),
                        ),
                )
        });

        v_flex()
            .gap(px(8.))
            .child(section_heading(
                "work history",
                Some("Newest job first. Blank rows are skipped on save."),
                true,
                palette,
            ))
            .children(rows)
            .child(
                div().child(
                    ui::button("answers-add-work", "Add job", ui::quiet_face("+ add job", palette))
                        .on_click(cx.listener(|this, _, window, cx| this.add_work(window, cx))),
                ),
            )
    }

    fn education_section(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let rows = self.school_rows.iter().enumerate().map(|(ix, row)| {
            let row_id = row.id;
            v_flex()
                .gap(px(6.))
                .p(px(10.))
                .border_1()
                .border_color(palette.line)
                .bg(palette.surface)
                .max_w(px(620.))
                .child(
                    h_flex()
                        .justify_between()
                        .child(ui::caps(format!("school {}", ix + 1)).text_color(palette.muted))
                        .child(
                            ui::button(
                                format!("answers-school-{ix}-remove"),
                                format!("Remove school {}", ix + 1),
                                ui::quiet_face("remove", palette),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| this.remove_school(row_id, cx))),
                        ),
                )
                .child(
                    h_flex()
                        .gap(px(10.))
                        .child(compact_input(
                            "school",
                            format!("answers-school-{ix}-school"),
                            format!("School {} name", ix + 1),
                            &row.school,
                            palette,
                        ))
                        .child(compact_input(
                            "degree",
                            format!("answers-school-{ix}-degree"),
                            format!("School {} degree", ix + 1),
                            &row.degree,
                            palette,
                        )),
                )
                .child(
                    h_flex()
                        .gap(px(10.))
                        .child(compact_input(
                            "field",
                            format!("answers-school-{ix}-field"),
                            format!("School {} field", ix + 1),
                            &row.field,
                            palette,
                        ))
                        .child(compact_input(
                            "from (yyyy)",
                            format!("answers-school-{ix}-from"),
                            format!("School {} start year", ix + 1),
                            &row.from,
                            palette,
                        ))
                        .child(compact_input(
                            "to (yyyy)",
                            format!("answers-school-{ix}-to"),
                            format!("School {} end year", ix + 1),
                            &row.to,
                            palette,
                        ))
                        .child(compact_input(
                            "grade / gpa",
                            format!("answers-school-{ix}-grade"),
                            format!("School {} grade", ix + 1),
                            &row.grade,
                            palette,
                        )),
                )
        });

        v_flex()
            .gap(px(8.))
            .child(section_heading(
                "education",
                Some("Newest school first. Blank rows are skipped on save."),
                true,
                palette,
            ))
            .children(rows)
            .child(
                div().child(
                    ui::button(
                        "answers-add-school",
                        "Add school",
                        ui::quiet_face("+ add school", palette),
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.add_school(window, cx))),
                ),
            )
    }

    fn notes_section(&self, palette: &Palette) -> Div {
        v_flex()
            .gap(px(4.))
            .child(section_heading(
                "facts, background & disclosures",
                Some("One entry per line. Empty lines are ignored."),
                true,
                palette,
            ))
            .child(self.textarea_field(
                "facts",
                "one fact per line",
                "answers-facts",
                "Facts",
                &self.facts,
                palette,
            ))
            .child(self.textarea_field(
                "background",
                "resume text, one line per entry",
                "answers-background",
                "Background",
                &self.background,
                palette,
            ))
            .child(self.textarea_field(
                "voluntary disclosures",
                "one statement per line",
                "answers-disclosures",
                "Voluntary disclosures",
                &self.disclosures,
                palette,
            ))
    }

    fn rules_section(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let rows = self.rule_rows.iter().enumerate().map(|(ix, row)| {
            let row_id = row.id;
            v_flex()
                .gap(px(6.))
                .p(px(10.))
                .border_1()
                .border_color(palette.line)
                .bg(palette.surface)
                .max_w(px(620.))
                .child(
                    h_flex()
                        .justify_between()
                        .child(ui::caps(format!("rule {}", ix + 1)).text_color(palette.muted))
                        .child(
                            ui::button(
                                format!("answers-rule-{ix}-remove"),
                                format!("Remove rule {}", ix + 1),
                                ui::quiet_face("remove", palette),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| this.remove_rule(row_id, cx))),
                        ),
                )
                .child(
                    h_flex()
                        .gap(px(10.))
                        .items_start()
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(4.))
                                .child(ui::caps("match phrases (one per line)").text_color(palette.faint))
                                .child(div().id(format!("answers-rule-{ix}-any")).test_support().child(
                                    Textarea::new(&row.any).aria_label(format!("Rule {} match phrases", ix + 1)),
                                )),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(4.))
                                .child(ui::caps("exclude phrases (one per line)").text_color(palette.faint))
                                .child(div().id(format!("answers-rule-{ix}-not")).test_support().child(
                                    Textarea::new(&row.not).aria_label(format!("Rule {} exclude phrases", ix + 1)),
                                )),
                        ),
                )
                .child(compact_input(
                    "answer",
                    format!("answers-rule-{ix}-answer"),
                    format!("Rule {} answer", ix + 1),
                    &row.answer,
                    palette,
                ))
        });

        v_flex()
            .gap(px(8.))
            .child(section_heading(
                "fixed rules",
                Some("Answers any question matching at least one phrase and none of the exclusions."),
                true,
                palette,
            ))
            .children(rows)
            .child(
                div().child(
                    ui::button("answers-add-rule", "Add rule", ui::quiet_face("+ add rule", palette))
                        .on_click(cx.listener(|this, _, window, cx| this.add_rule(window, cx))),
                ),
            )
    }
}

impl Render for AnswersEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Palette::of(cx);
        v_flex()
            .id("answers-editor")
            .gap(px(10.))
            .child(
                h_flex()
                    .justify_between()
                    .child(ui::caps("your details").text_color(palette.muted))
                    .child(ui::caps("saved to answers.json").text_color(palette.faint)),
            )
            .child(
                ui::serif("Maverick uses these details to score postings and fill applications.")
                    .text_color(palette.muted)
                    .max_w(px(620.)),
            )
            .child(self.action_bar("answers-save", true, &palette, cx))
            .child(self.basics_section(&palette))
            .child(self.files_section(&palette, cx))
            .child(self.address_section(&palette))
            .child(self.standing_section(&palette, cx))
            .child(self.work_section(&palette, cx))
            .child(self.education_section(&palette, cx))
            .child(self.notes_section(&palette))
            .child(self.rules_section(&palette, cx))
            .child(
                div()
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(palette.line)
                    .child(self.action_bar("answers-save-bottom", false, &palette, cx)),
            )
    }
}

fn section_heading(title: &'static str, hint: Option<&'static str>, rule: bool, palette: &Palette) -> Div {
    let base = v_flex()
        .gap(px(4.))
        .when(rule, |section| {
            section.pt(px(12.)).mt(px(4.)).border_t_1().border_color(palette.line)
        })
        .child(ui::caps(title).text_color(palette.ink));
    match hint {
        Some(hint) => base.child(ui::serif(hint).text_color(palette.muted).max_w(px(620.))),
        None => base,
    }
}

fn compact_input(
    label: &'static str,
    id: impl Into<ElementId>,
    aria: impl Into<SharedString>,
    input: &Entity<InputState>,
    palette: &Palette,
) -> Div {
    v_flex()
        .flex_1()
        .min_w_0()
        .gap(px(4.))
        .child(ui::caps(label).text_color(palette.muted))
        .child(Input::new(input).id(id).aria_label(aria))
}

fn toggle_row(
    id: &'static str,
    label: &'static str,
    on: bool,
    palette: &Palette,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let state = if on { "on" } else { "off" };
    div()
        .id(id)
        .test_support()
        .role(Role::Button)
        .aria_label(format!("{label}: {state}"))
        .cursor_pointer()
        .py(px(4.))
        .child(
            h_flex()
                .gap(px(8.))
                .child(checkbox(on, palette))
                .child(ui::serif(label).text_color(palette.ink)),
        )
        .on_click(on_click)
}

fn checkbox(on: bool, palette: &Palette) -> Div {
    let mark = div()
        .flex_none()
        .size(px(11.))
        .border_1()
        .border_color(if on { palette.ink } else { palette.muted });
    if on { mark.bg(palette.ink) } else { mark }
}

fn non_empty(text: &str) -> Option<String> {
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn parse_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn parse_optional_pay(text: &str) -> Result<Option<u32>, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let cleaned: String = trimmed
        .chars()
        .filter(|ch| !matches!(ch, '$' | ',' | ' ' | '\t'))
        .collect();
    cleaned
        .parse::<u32>()
        .map(Some)
        .map_err(|_| format!("Fallback yearly pay must be a whole number, got \"{trimmed}\"."))
}

#[cfg(test)]
mod tests {
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, Bounds, TestAppContext, WindowBounds, WindowOptions, point, px, size};
    use maverick_core::answers::{Address, Answers, LegalName, Pay, Rule, School, Standing, Work};

    use super::AnswersEditor;

    fn tall_window() -> WindowOptions {
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                point(px(0.), px(0.)),
                size(px(960.), px(3000.)),
            ))),
            ..WindowOptions::default()
        }
    }

    #[gpui_kit::test]
    fn missing_answers_file_renders_cleanly_without_error(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let answers_file = scratch.path().join("answers.json");
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let (window, editor) = cx.update(|cx| {
            gpui_kit::open_window(tall_window(), cx, |window, cx| {
                cx.new(|cx| AnswersEditor::new(Some(answers_file.clone()), None, window, cx))
            })
            .unwrap()
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(!editor.read(cx).is_ready());
            for id in [
                "answers-name",
                "answers-legal-first",
                "answers-legal-last",
                "answers-email",
                "answers-phone",
                "answers-location",
                "answers-target",
                "answers-pick-resume",
                "answers-pick-transcript",
                "answers-street",
                "answers-city",
                "answers-region",
                "answers-postal-code",
                "answers-country",
                "answers-terms",
                "answers-privacy",
                "answers-interview_recording",
                "answers-confidentiality",
                "answers-arbitration",
                "answers-future-contact",
                "answers-oracle-signature",
                "answers-pay-midpoint",
                "answers-pay-fallback",
                "answers-add-work",
                "answers-add-school",
                "answers-facts",
                "answers-background",
                "answers-disclosures",
                "answers-add-rule",
                "answers-save",
                "answers-open-file",
            ] {
                assert!(window.try_find(id).is_some(), "missing element {id}");
            }
            assert!(window.try_find("answers-clear-transcript").is_none());
            assert!(window.try_find("answers-status").is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn saving_round_trips_every_answers_field(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let answers_file = scratch.path().join("answers.json");
        let existing = Answers {
            resume: scratch.path().join("resume.pdf"),
            transcript: Some(scratch.path().join("transcript.pdf")),
            ..Answers::default()
        };
        existing.save(&answers_file).unwrap();

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let (window, editor) = cx.update(|cx| {
            gpui_kit::open_window(tall_window(), cx, |window, cx| {
                cx.new(|cx| AnswersEditor::new(Some(answers_file.clone()), None, window, cx))
            })
            .unwrap()
        });

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("answers-clear-transcript").is_some());

            // Basics & legal name
            window.click("answers-name", cx);
            window.input("Ada Example", cx);
            window.click("answers-legal-first", cx);
            window.input("Augusta", cx);
            window.click("answers-legal-last", cx);
            window.input("Lovelace", cx);
            window.click("answers-email", cx);
            window.input("ada@example.com", cx);
            window.click("answers-phone", cx);
            window.input("+1 555 0100", cx);
            window.click("answers-location", cx);
            window.input("San Francisco, CA", cx);
            window.click("answers-target", cx);
            window.input("Senior Engineer, Backend\nML Infra", cx);

            // Mailing address
            window.click("answers-street", cx);
            window.input("123 Main St", cx);
            window.click("answers-city", cx);
            window.input("San Francisco", cx);
            window.click("answers-region", cx);
            window.input("California", cx);
            window.click("answers-postal-code", cx);
            window.input("94105", cx);
            window.click("answers-country", cx);
            window.input("United States of America", cx);

            // Standing choices
            window.click("answers-terms", cx);
            window.click("answers-privacy", cx);
            window.click("answers-arbitration", cx);
            window.click("answers-future-contact", cx);
            window.click("answers-oracle-signature", cx);
            window.click("answers-pay-midpoint", cx);
            window.click("answers-pay-fallback", cx);
            window.input("$185,000", cx);

            // Work history (add two rows, leave second blank so it is skipped)
            window.click("answers-add-work", cx);
            window.click("answers-add-work", cx);
            window.render_frame(cx);
            window.click("answers-work-0-title", cx);
            window.input("Staff Engineer", cx);
            window.click("answers-work-0-company", cx);
            window.input("Example Co", cx);
            window.click("answers-work-0-location", cx);
            window.input("Austin, TX", cx);
            window.click("answers-work-0-from", cx);
            window.input("2024-01", cx);
            window.click("answers-work-0-description", cx);
            window.input("Built distributed systems.", cx);

            // Education
            window.click("answers-add-school", cx);
            window.render_frame(cx);
            window.click("answers-school-0-school", cx);
            window.input("University of Illinois", cx);
            window.click("answers-school-0-degree", cx);
            window.input("Bachelor of Science", cx);
            window.click("answers-school-0-field", cx);
            window.input("Computer Science", cx);
            window.click("answers-school-0-from", cx);
            window.input("2018", cx);
            window.click("answers-school-0-to", cx);
            window.input("2022", cx);
            window.click("answers-school-0-grade", cx);
            window.input("3.9", cx);

            // Facts, background & disclosures
            window.click("answers-facts", cx);
            window.input("Authorized to work in the US.\nNo sponsorship needed.", cx);
            window.click("answers-background", cx);
            window.input("Led storage engine rewrite.\nMentored 4 engineers.", cx);
            window.click("answers-disclosures", cx);
            window.input("Prefer not to disclose.", cx);

            // Fixed rules (including a phrase containing a comma)
            window.click("answers-add-rule", cx);
            window.render_frame(cx);
            window.click("answers-rule-0-any", cx);
            window.input("city, state\nprofile", cx);
            window.click("answers-rule-0-not", cx);
            window.input("github", cx);
            window.click("answers-rule-0-answer", cx);
            window.input("https://linkedin.example/ada", cx);

            window.click("answers-save", cx);
            window.render_frame(cx);
            assert!(editor.read(cx).is_ready());
            assert_eq!(window.find("answers-status").label(), Some("Saved."));
        })
        .unwrap();

        let expected = Answers {
            name: "Ada Example".into(),
            legal_name: Some(LegalName {
                first: "Augusta".into(),
                last: "Lovelace".into(),
            }),
            email: "ada@example.com".into(),
            phone: "+1 555 0100".into(),
            resume: existing.resume.clone(),
            transcript: existing.transcript.clone(),
            location: Some("San Francisco, CA".into()),
            address: Some(Address {
                street: "123 Main St".into(),
                city: "San Francisco".into(),
                region: "California".into(),
                postal_code: "94105".into(),
                country: "United States of America".into(),
            }),
            work: vec![Work {
                title: "Staff Engineer".into(),
                company: "Example Co".into(),
                location: "Austin, TX".into(),
                from: "2024-01".into(),
                to: None,
                description: "Built distributed systems.".into(),
            }],
            education: vec![School {
                school: "University of Illinois".into(),
                degree: "Bachelor of Science".into(),
                field: "Computer Science".into(),
                from: Some("2018".into()),
                to: Some("2022".into()),
                grade: Some("3.9".into()),
            }],
            rules: vec![Rule {
                any: vec!["city, state".into(), "profile".into()],
                not: vec!["github".into()],
                answer: "https://linkedin.example/ada".into(),
            }],
            facts: vec!["Authorized to work in the US.".into(), "No sponsorship needed.".into()],
            background: vec!["Led storage engine rewrite.".into(), "Mentored 4 engineers.".into()],
            disclosures: vec!["Prefer not to disclose.".into()],
            target: vec!["Senior Engineer, Backend".into(), "ML Infra".into()],
            standing: Standing {
                agrees_to_terms: true,
                privacy: true,
                arbitration: true,
                future_contact: true,
                oracle_signature: true,
                pay: Some(Pay::PostedMidpoint),
                pay_without_a_range: Some(185_000),
                ..Default::default()
            },
            handed_back: false,
            voice: Default::default(),
        };

        let saved = Answers::load(&answers_file).unwrap();
        assert_eq!(saved, expected);

        // Reload in a fresh editor and re-save without editing to verify load -> save fidelity.
        let (reloaded_window, _) = cx.update(|cx| {
            gpui_kit::open_window(tall_window(), cx, |window, cx| {
                cx.new(|cx| AnswersEditor::new(Some(answers_file.clone()), None, window, cx))
            })
            .unwrap()
        });
        cx.update_window(reloaded_window, |_, window, cx| {
            window.render_frame(cx);
            window.click("answers-save", cx);
            window.render_frame(cx);
            assert_eq!(window.find("answers-status").label(), Some("Saved."));
        })
        .unwrap();
        assert_eq!(Answers::load(&answers_file).unwrap(), expected);
    }

    #[gpui_kit::test]
    fn invalid_pay_fallback_shows_error_without_saving(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let answers_file = scratch.path().join("answers.json");
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let (window, _) = cx.update(|cx| {
            gpui_kit::open_window(tall_window(), cx, |window, cx| {
                cx.new(|cx| AnswersEditor::new(Some(answers_file.clone()), None, window, cx))
            })
            .unwrap()
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("answers-pay-fallback", cx);
            window.input("not-a-number", cx);
            window.click("answers-save", cx);
            window.render_frame(cx);
            let status_el = window.find("answers-status");
            let status = status_el.label().unwrap_or_default();
            assert!(status.contains("whole number"), "unexpected status: {status}");
        })
        .unwrap();
        assert!(!answers_file.exists());
    }

    #[gpui_kit::test]
    fn failed_save_does_not_mark_editor_ready(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        // A directory at the target file path forces Answers::save to fail.
        let answers_dir = scratch.path().join("answers.json");
        std::fs::create_dir(&answers_dir).unwrap();
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let (window, editor) = cx.update(|cx| {
            gpui_kit::open_window(tall_window(), cx, |window, cx| {
                cx.new(|cx| AnswersEditor::new(Some(answers_dir.clone()), None, window, cx))
            })
            .unwrap()
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("answers-name", cx);
            window.input("Ada Example", cx);
            window.click("answers-email", cx);
            window.input("ada@example.com", cx);
            window.click("answers-save", cx);
            window.render_frame(cx);
            assert!(!editor.read(cx).is_ready());
        })
        .unwrap();
    }
}
