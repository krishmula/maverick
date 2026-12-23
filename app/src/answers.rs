//! The answers editor: reads and writes every field of `answers.json`, one part at a time.

use std::path::PathBuf;

use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Context, Div, Entity, InteractiveElement as _, IntoElement, ParentElement as _, PathPromptOptions, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use maverick_core::answers::{Address, Answers, LegalName, Pay, Rule, School, Standing, Work};

use crate::editing::{self, Entry, Mark, Saving, line, lines_of, non_empty, text, typed, written};
use crate::resumes::Library;
use crate::ui::{self, Palette};

/// Facts most forms ask about, for a user who has written few.
const FACTS: &[&str] = &[
    "I am authorized to work in the United States.",
    "I do not need visa sponsorship, now or later.",
    "I need visa sponsorship.",
    "I am at least 18 years old.",
    "I am willing to relocate.",
    "I can start two weeks after an offer.",
];

/// The disability form takes only these statements, so the user picks one instead of typing it.
const DISABILITY: &[&str] = &[
    "Disability: No, I do not have a disability and have not had one in the past",
    "Disability: Yes, I have a disability, or have had one in the past",
    "Disability: I do not want to answer",
];

/// Which part of the answers shows.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Part {
    You,
    Experience,
    Search,
    Permissions,
    Questions,
}

impl Part {
    const ALL: [Self; 5] = [
        Self::You,
        Self::Experience,
        Self::Search,
        Self::Permissions,
        Self::Questions,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::You => "you",
            Self::Experience => "experience",
            Self::Search => "job search",
            Self::Permissions => "permissions",
            Self::Questions => "questions",
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::You => "answers-part-you",
            Self::Experience => "answers-part-experience",
            Self::Search => "answers-part-search",
            Self::Permissions => "answers-part-permissions",
            Self::Questions => "answers-part-questions",
        }
    }
}

/// Something Maverick may agree to for the user on every form.
struct Permission {
    id: &'static str,
    title: &'static str,
    says: &'static str,
    of: fn(&mut Standing) -> &mut bool,
}

const PERMISSIONS: [Permission; 8] = [
    Permission {
        id: "answers-terms",
        title: "Terms and conditions",
        says: "Routine terms for the application, or for an account on the employer's site.",
        of: |standing| &mut standing.agrees_to_terms,
    },
    Permission {
        id: "answers-privacy",
        title: "Privacy notices",
        says: "The employer may process your personal data for the application.",
        of: |standing| &mut standing.privacy,
    },
    Permission {
        id: "answers-interview_recording",
        title: "Interview recording",
        says: "The employer may record your interviews.",
        of: |standing| &mut standing.interview_recording,
    },
    Permission {
        id: "answers-confidentiality",
        title: "Confidentiality agreements",
        says: "You keep what you learn from the employer private.",
        of: |standing| &mut standing.confidentiality,
    },
    Permission {
        id: "answers-arbitration",
        title: "Arbitration agreements",
        says: "You settle disputes with the employer through an arbitrator instead of a court.",
        of: |standing| &mut standing.arbitration,
    },
    Permission {
        id: "answers-future-contact",
        title: "Contact about other jobs",
        says: "The employer may write to you about its other openings.",
        of: |standing| &mut standing.future_contact,
    },
    Permission {
        id: "answers-share-transcript",
        title: "School transcript",
        says: "Maverick uploads your transcript and agrees to share it when an employer asks.",
        of: |standing| &mut standing.share_transcript,
    },
    Permission {
        id: "answers-oracle-signature",
        title: "Signature on Oracle applications",
        says: "Maverick signs with your full legal name on sites that run on Oracle.",
        of: |standing| &mut standing.oracle_signature,
    },
];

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
    fn new(id: usize, work: &Work, window: &mut Window, cx: &mut App) -> Self {
        let to = work.to.as_deref().unwrap_or_default();
        Self {
            id,
            title: line("Senior Software Engineer", &work.title, window, cx),
            company: line("Example Co", &work.company, window, cx),
            location: line("San Francisco, CA", &work.location, window, cx),
            from: line("2023-06", &work.from, window, cx),
            to: line("Still here", to, window, cx),
            description: text(
                "What you did and what came of it",
                (3, 10),
                &work.description,
                window,
                cx,
            ),
        }
    }

    /// The job as typed, even when it is not enough to save.
    fn typed(&self, cx: &App) -> Work {
        Work {
            title: typed(&self.title, cx),
            company: typed(&self.company, cx),
            location: typed(&self.location, cx),
            from: typed(&self.from, cx),
            to: non_empty(typed(&self.to, cx)),
            description: written(&self.description, cx),
        }
    }

    fn missing(&self, cx: &App) -> Option<&'static str> {
        let work = self.typed(cx);
        (work != Work::default() && !can_save_work(&work)).then_some("needs a title")
    }
}

fn can_save_work(work: &Work) -> bool {
    !work.title.is_empty() || !work.company.is_empty()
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
    fn new(id: usize, school: &School, window: &mut Window, cx: &mut App) -> Self {
        let or_blank = |text: &Option<String>| text.clone().unwrap_or_default();
        Self {
            id,
            school: line("University of Illinois", &school.school, window, cx),
            degree: line("Bachelor of Science", &school.degree, window, cx),
            field: line("Computer Science", &school.field, window, cx),
            from: line("2018", &or_blank(&school.from), window, cx),
            to: line("2022", &or_blank(&school.to), window, cx),
            grade: line("3.9", &or_blank(&school.grade), window, cx),
        }
    }

    /// The school as typed, even when it is not enough to save.
    fn typed(&self, cx: &App) -> School {
        School {
            school: typed(&self.school, cx),
            degree: typed(&self.degree, cx),
            field: typed(&self.field, cx),
            from: non_empty(typed(&self.from, cx)),
            to: non_empty(typed(&self.to, cx)),
            grade: non_empty(typed(&self.grade, cx)),
        }
    }

    fn missing(&self, cx: &App) -> Option<&'static str> {
        let school = self.typed(cx);
        (school != School::default() && !can_save_school(&school)).then_some("needs a school")
    }
}

fn can_save_school(school: &School) -> bool {
    !school.school.is_empty() || !school.degree.is_empty()
}

struct RuleRow {
    id: usize,
    any: Entity<TextareaState>,
    not: Entity<TextareaState>,
    answer: Entity<InputState>,
    /// The exceptions show once the user asks for them, or when there are some.
    excepts: bool,
}

impl RuleRow {
    fn new(id: usize, rule: &Rule, window: &mut Window, cx: &mut App) -> Self {
        Self {
            id,
            any: text("linkedin profile", (2, 6), &rule.any.join("\n"), window, cx),
            not: text("company linkedin", (2, 6), &rule.not.join("\n"), window, cx),
            answer: line("https://linkedin.com/in/ada", &rule.answer, window, cx),
            excepts: !rule.not.is_empty(),
        }
    }

    /// The rule as typed, even when it is not enough to save.
    fn typed(&self, cx: &App) -> Rule {
        Rule {
            any: lines_of(&written(&self.any, cx)),
            not: lines_of(&written(&self.not, cx)),
            answer: typed(&self.answer, cx),
        }
    }

    fn missing(&self, cx: &App) -> Option<&'static str> {
        let rule = self.typed(cx);
        if rule == Rule::default() {
            None
        } else if rule.any.is_empty() {
            Some("needs a question")
        } else {
            rule.answer.is_empty().then_some("needs an answer")
        }
    }
}

pub struct AnswersEditor {
    answers_file: Option<PathBuf>,
    library: Entity<Library>,
    /// The last saved or loaded state on disk.
    answers: Answers,
    /// What the fields held when they last matched the file. Any difference is an unsaved change.
    untouched: Result<Answers, String>,
    /// The file on disk could not be read, so saving would lose what it holds.
    unreadable: bool,
    problem: Option<String>,
    saved: bool,
    part: Part,
    /// The job, school or exact answer whose fields show.
    open: Option<usize>,
    draft_resume: PathBuf,
    draft_transcript: Option<PathBuf>,
    draft_standing: Standing,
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
        let name = line("Ada Example", "", window, cx);
        let legal_first = line("Augusta", "", window, cx);
        let legal_last = line("Example", "", window, cx);
        let email = line("ada@example.com", "", window, cx);
        let phone = line("+1 555 0100", "", window, cx);
        let location = line("San Francisco, CA", "", window, cx);
        let street = line("123 Main St", "", window, cx);
        let city = line("San Francisco", "", window, cx);
        let region = line("California", "", window, cx);
        let postal_code = line("94105", "", window, cx);
        let country = line("United States of America", "", window, cx);
        let pay_fallback = line("180000", "", window, cx);
        let target = text("Senior backend engineer", (3, 8), "", window, cx);
        let facts = text("My GitHub is github.com/ada", (5, 16), "", window, cx);
        let background = text("Paste your resume here", (5, 16), "", window, cx);
        let disclosures = text("Veteran status: not a veteran", (3, 8), "", window, cx);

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
            _subscriptions.push(cx.subscribe(input, |this, _, event: &InputEvent, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.save(cx);
                }
            }));
        }

        let mut editor = Self {
            answers_file,
            library,
            answers: Answers::default(),
            untouched: Ok(Answers::default()),
            unreadable: false,
            problem: None,
            saved: false,
            part: Part::You,
            open: None,
            draft_resume: PathBuf::new(),
            draft_transcript: None,
            draft_standing: Standing::default(),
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
            _subscriptions,
        };
        editor.reload(window, cx);
        editor
    }

    /// Reads `answers.json` again, unless that would drop unsaved changes.
    pub fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.has_unsaved(cx) {
            self.reload(window, cx);
        }
    }

    /// Fills every field from `answers.json`, whatever the fields held.
    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.saved = false;
        let Some(path) = &self.answers_file else {
            return;
        };
        match Answers::load_optional(path) {
            Ok(loaded) => {
                self.answers = loaded.unwrap_or_default();
                self.unreadable = false;
                self.problem = None;
                self.fill_fields(window, cx);
            }
            Err(error) => {
                self.unreadable = true;
                self.problem = Some(error);
            }
        }
        cx.notify();
    }

    /// Saves pending edits when the user leaves Setup without clicking Save first.
    pub fn save_if_dirty(&mut self, cx: &mut Context<Self>) {
        if self.has_unsaved(cx) {
            self.save(cx);
        }
    }

    /// True while the fields hold something the file does not.
    pub fn has_unsaved(&self, cx: &App) -> bool {
        self.typed_answers(cx) != self.untouched || self.unfinished(cx) > 0
    }

    /// How many jobs, schools and exact answers miss something they need to be saved.
    fn unfinished(&self, cx: &App) -> usize {
        self.unfinished_experience(cx) + self.unfinished_rules(cx)
    }

    fn unfinished_experience(&self, cx: &App) -> usize {
        let work = self.work_rows.iter().filter(|row| row.missing(cx).is_some()).count();
        let schools = self.school_rows.iter().filter(|row| row.missing(cx).is_some()).count();
        work + schools
    }

    fn unfinished_rules(&self, cx: &App) -> usize {
        self.rule_rows.iter().filter(|row| row.missing(cx).is_some()).count()
    }

    fn saving(&self, cx: &App) -> Saving {
        if let Some(problem) = &self.problem {
            Saving::Failed(problem.clone())
        } else if self.typed_answers(cx) != self.untouched {
            Saving::Unsaved
        } else if self.unfinished(cx) > 0 {
            Saving::Unfinished(self.unfinished(cx))
        } else if self.saved {
            Saving::Saved
        } else {
            Saving::Untouched
        }
    }

    fn fill_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let answers = self.answers.clone();
        self.draft_resume = answers.resume;
        self.draft_transcript = answers.transcript;
        self.draft_standing = answers.standing;
        let legal = answers.legal_name.unwrap_or_default();
        let address = answers.address.unwrap_or_default();
        let pay = answers.standing.pay_without_a_range;
        for (input, value) in [
            (&self.name, answers.name),
            (&self.legal_first, legal.first),
            (&self.legal_last, legal.last),
            (&self.email, answers.email),
            (&self.phone, answers.phone),
            (&self.location, answers.location.unwrap_or_default()),
            (&self.street, address.street),
            (&self.city, address.city),
            (&self.region, address.region),
            (&self.postal_code, address.postal_code),
            (&self.country, address.country),
            (&self.pay_fallback, pay.map(|pay| pay.to_string()).unwrap_or_default()),
        ] {
            input.update(cx, |input, cx| input.set_value(value, window, cx));
        }
        for (input, lines) in [
            (&self.target, answers.target),
            (&self.facts, answers.facts),
            (&self.background, answers.background),
            (&self.disclosures, answers.disclosures),
        ] {
            input.update(cx, |input, cx| input.set_value(lines.join("\n"), window, cx));
        }
        self.open = None;
        self.work_rows = answers
            .work
            .iter()
            .map(|work| WorkRow::new(self.next_id(), work, window, cx))
            .collect();
        self.school_rows = answers
            .education
            .iter()
            .map(|school| SchoolRow::new(self.next_id(), school, window, cx))
            .collect();
        self.rule_rows = answers
            .rules
            .iter()
            .map(|rule| RuleRow::new(self.next_id(), rule, window, cx))
            .collect();
        self.untouched = self.typed_answers(cx);
    }

    fn next_id(&mut self) -> usize {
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

    /// The answers the fields hold now.
    fn typed_answers(&self, cx: &App) -> Result<Answers, String> {
        let legal_name = LegalName {
            first: typed(&self.legal_first, cx),
            last: typed(&self.legal_last, cx),
        };
        let address = Address {
            street: typed(&self.street, cx),
            city: typed(&self.city, cx),
            region: typed(&self.region, cx),
            postal_code: typed(&self.postal_code, cx),
            country: typed(&self.country, cx),
        };
        Ok(Answers {
            name: typed(&self.name, cx),
            legal_name: (legal_name != LegalName::default()).then_some(legal_name),
            email: typed(&self.email, cx),
            phone: typed(&self.phone, cx),
            resume: self.draft_resume.clone(),
            transcript: self.draft_transcript.clone(),
            location: non_empty(typed(&self.location, cx)),
            address: (address != Address::default()).then_some(address),
            work: self
                .work_rows
                .iter()
                .map(|row| row.typed(cx))
                .filter(can_save_work)
                .collect(),
            education: self
                .school_rows
                .iter()
                .map(|row| row.typed(cx))
                .filter(can_save_school)
                .collect(),
            rules: self
                .rule_rows
                .iter()
                .map(|row| row.typed(cx))
                .filter(|rule| !rule.any.is_empty() && !rule.answer.is_empty())
                .collect(),
            facts: lines_of(&written(&self.facts, cx)),
            background: lines_of(&written(&self.background, cx)),
            disclosures: lines_of(&written(&self.disclosures, cx)),
            target: lines_of(&written(&self.target, cx)),
            standing: Standing {
                pay_without_a_range: parse_optional_pay(&typed(&self.pay_fallback, cx))?,
                ..self.draft_standing
            },
            ..self.answers.clone()
        })
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        self.saved = false;
        self.problem = self.try_save(cx).err();
        self.saved = self.problem.is_none();
        cx.notify();
    }

    fn try_save(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let path = self
            .answers_file
            .clone()
            .ok_or("This system has no application data directory.")?;
        // Another program may have fixed or changed the file since it could not be read.
        if self.unreadable {
            Answers::load_optional(&path).map_err(|error| format!("Nothing was saved, to keep your file: {error}"))?;
            return Err("Your file can be read again. Press discard to load it, then make your changes.".to_owned());
        }
        let mut answers = self.typed_answers(cx).inspect_err(|_| self.part = Part::Search)?;
        answers.resume = self.display_resume(cx).unwrap_or_default();
        answers.save(&path)?;
        self.draft_resume = answers.resume.clone();
        self.answers = answers;
        self.untouched = self.typed_answers(cx);
        Ok(())
    }

    /// Asks for one file and hands it to `chosen`.
    fn pick_file(
        &mut self,
        prompt: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
        chosen: fn(&mut Self, PathBuf, &mut Window, &mut Context<Self>),
    ) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(prompt.into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update_in(cx, |this, window, cx| {
                chosen(this, path, window, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Reads the resume's text into the background. Text the user has stays unless they asked for this.
    fn read_resume(&mut self, asked: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(resume) = self.display_resume(cx) else {
            return;
        };
        let read = cx
            .background_executor()
            .spawn(async move { maverick_core::resumes::text_lines(&resume) });
        cx.spawn_in(window, async move |this, cx| {
            let read = read.await;
            this.update_in(cx, |this, window, cx| {
                match read {
                    Ok(lines) if asked || written(&this.background, cx).is_empty() => {
                        this.background
                            .update(cx, |input, cx| input.set_value(lines.join("\n"), window, cx));
                    }
                    Err(error) if asked => this.problem = Some(error),
                    _ => {}
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn toggle_open(&mut self, id: usize, cx: &mut Context<Self>) {
        self.open = (self.open != Some(id)).then_some(id);
        cx.notify();
    }

    fn mark(&self, part: Part, cx: &App) -> Mark {
        let empty = |input: &Entity<TextareaState>| written(input, cx).is_empty();
        let filled = match part {
            Part::You => {
                let needs = [&self.name, &self.email, &self.phone]
                    .into_iter()
                    .any(|input| typed(input, cx).is_empty());
                if needs || self.display_resume(cx).is_none() {
                    return Mark::Needed;
                }
                true
            }
            Part::Experience => {
                if self.unfinished_experience(cx) > 0 {
                    return Mark::Needed;
                }
                !self.work_rows.is_empty() || !self.school_rows.is_empty() || !empty(&self.background)
            }
            Part::Search => !empty(&self.target) || self.draft_standing.pay.is_some(),
            Part::Permissions => {
                let mut standing = self.draft_standing;
                PERMISSIONS.iter().any(|permission| *(permission.of)(&mut standing))
            }
            Part::Questions => {
                if self.unfinished_rules(cx) > 0 {
                    return Mark::Needed;
                }
                !self.rule_rows.is_empty() || !empty(&self.facts) || !empty(&self.disclosures)
            }
        };
        if filled { Mark::Filled } else { Mark::Empty }
    }

    fn you(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let needed = |input: &Entity<InputState>| typed(input, cx).is_empty();
        let (no_name, no_email, no_phone) = (needed(&self.name), needed(&self.email), needed(&self.phone));
        let must = |label: &'static str, id: &'static str, aria: &'static str, input: &Entity<InputState>, needed| {
            let input = gpui_kit::component::input::Input::new(input)
                .id(SharedString::from(id))
                .aria_label(aria);
            editing::labelled(label, needed, palette, input)
        };
        let contact = editing::group("Contact", "Every application asks for these.", palette)
            .child(
                editing::side_by_side()
                    .child(must("full name", "answers-name", "Name", &self.name, no_name))
                    .child(must("email", "answers-email", "Email", &self.email, no_email)),
            )
            .child(
                editing::side_by_side()
                    .child(must("phone", "answers-phone", "Phone", &self.phone, no_phone))
                    .child(editing::field(
                        "where you live",
                        "answers-location",
                        "Location",
                        &self.location,
                        palette,
                    )),
            );

        let resume = self.display_resume(cx);
        let row = || {
            h_flex()
                .w_full()
                .gap(px(8.))
                .px(px(10.))
                .py(px(6.))
                .border_1()
                .border_color(palette.line)
        };
        let files = editing::group(
            "Files",
            "The resume Maverick sends by default. Keep other versions in Settings, under resumes.",
            palette,
        )
        .child(
            editing::labelled(
                "resume",
                resume.is_none(),
                palette,
                row()
                    .child(editing::file_name(
                        "answers-resume",
                        resume.as_deref(),
                        "No resume yet",
                        palette,
                    ))
                    .child(
                        ui::button(
                            "answers-pick-resume",
                            "Pick resume",
                            ui::quiet_face(if resume.is_some() { "change" } else { "choose a pdf" }, palette),
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.pick_file("Choose your resume PDF", window, cx, |this, path, window, cx| {
                                this.draft_resume = path;
                                this.read_resume(false, window, cx);
                            });
                        })),
                    ),
            )
            .flex_none(),
        )
        .child(
            editing::labelled(
                "transcript, sent only when your permissions allow it",
                false,
                palette,
                row()
                    .child(editing::file_name(
                        "answers-transcript",
                        self.draft_transcript.as_deref(),
                        "No transcript",
                        palette,
                    ))
                    .children(self.draft_transcript.is_some().then(|| {
                        ui::button(
                            "answers-clear-transcript",
                            "Clear transcript",
                            ui::quiet_face("remove", palette),
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.draft_transcript = None;
                            cx.notify();
                        }))
                    }))
                    .child(
                        ui::button(
                            "answers-pick-transcript",
                            "Pick transcript",
                            ui::quiet_face(
                                if self.draft_transcript.is_some() {
                                    "change"
                                } else {
                                    "choose a file"
                                },
                                palette,
                            ),
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.pick_file("Choose your school transcript", window, cx, |this, path, _, _| {
                                this.draft_transcript = Some(path);
                            });
                        })),
                    ),
            )
            .flex_none(),
        );

        let legal = editing::group(
            "Legal name",
            "Only if your ID shows another name. Forms that ask for a legal name get this one.",
            palette,
        )
        .child(
            editing::side_by_side()
                .child(editing::field(
                    "first",
                    "answers-legal-first",
                    "Legal first name",
                    &self.legal_first,
                    palette,
                ))
                .child(editing::field(
                    "last",
                    "answers-legal-last",
                    "Legal last name",
                    &self.legal_last,
                    palette,
                )),
        );

        let address = editing::group(
            "Mailing address",
            "Optional. Used only on forms that ask for your address.",
            palette,
        )
        .child(editing::side_by_side().child(editing::field(
            "street",
            "answers-street",
            "Street",
            &self.street,
            palette,
        )))
        .child(
            editing::side_by_side()
                .child(editing::field("city", "answers-city", "City", &self.city, palette))
                .child(editing::field(
                    "state, written out",
                    "answers-region",
                    "State or region",
                    &self.region,
                    palette,
                )),
        )
        .child(
            editing::side_by_side()
                .child(editing::field(
                    "postal code",
                    "answers-postal-code",
                    "Postal code",
                    &self.postal_code,
                    palette,
                ))
                .child(editing::field(
                    "country",
                    "answers-country",
                    "Country",
                    &self.country,
                    palette,
                )),
        );
        v_flex()
            .gap(px(30.))
            .child(contact)
            .child(files)
            .child(legal)
            .child(address)
    }

    fn work_form(&self, ix: usize, row: &WorkRow, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let row_id = row.id;
        let part = |label: &str, part: &str, aria: &str, input: &Entity<InputState>| {
            editing::field(
                label,
                format!("answers-work-{ix}-{part}"),
                format!("Job {} {aria}", ix + 1),
                input,
                palette,
            )
        };
        v_flex()
            .child(
                editing::side_by_side()
                    .child(part("title", "title", "title", &row.title))
                    .child(part("company", "company", "company", &row.company)),
            )
            .child(
                editing::side_by_side()
                    .child(part("location", "location", "location", &row.location))
                    .child(part("started, year-month", "from", "start month", &row.from))
                    .child(part("ended, year-month", "to", "end month", &row.to)),
            )
            .child(
                editing::labelled(
                    "what you did",
                    false,
                    palette,
                    editing::area(
                        format!("answers-work-{ix}-description"),
                        format!("Job {} description", ix + 1),
                        &row.description,
                    ),
                )
                .flex_none(),
            )
            .child(
                remove(format!("answers-work-{ix}-remove"), "remove this job", palette).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.work_rows.retain(|row| row.id != row_id);
                        cx.notify();
                    },
                )),
            )
    }

    fn school_form(&self, ix: usize, row: &SchoolRow, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let row_id = row.id;
        let part = |label: &str, part: &str, aria: &str, input: &Entity<InputState>| {
            editing::field(
                label,
                format!("answers-school-{ix}-{part}"),
                format!("School {} {aria}", ix + 1),
                input,
                palette,
            )
        };
        v_flex()
            .child(editing::side_by_side().child(part("school", "school", "name", &row.school)))
            .child(
                editing::side_by_side()
                    .child(part("degree", "degree", "degree", &row.degree))
                    .child(part("field of study", "field", "field", &row.field)),
            )
            .child(
                editing::side_by_side()
                    .child(part("first year", "from", "start year", &row.from))
                    .child(part("last year", "to", "end year", &row.to))
                    .child(part("gpa", "grade", "grade", &row.grade)),
            )
            .child(
                remove(format!("answers-school-{ix}-remove"), "remove this school", palette).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.school_rows.retain(|row| row.id != row_id);
                        cx.notify();
                    },
                )),
            )
    }

    fn experience(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let jobs = self
            .work_rows
            .iter()
            .enumerate()
            .map(|(ix, row)| {
                let work = row.typed(cx);
                let row_id = row.id;
                let title = if work.title.is_empty() {
                    work.company.clone()
                } else {
                    work.title
                };
                let dates = if work.from.is_empty() {
                    String::new()
                } else {
                    format!("{} to {}", work.from, work.to.as_deref().unwrap_or("now"))
                };
                let form = (self.open == Some(row_id)).then(|| self.work_form(ix, row, palette, cx));
                editing::entry(
                    format!("answers-work-{ix}"),
                    Entry {
                        title,
                        detail: joined([work.company, work.location, dates]),
                        missing: row.missing(cx),
                    },
                    form,
                    palette,
                    cx.listener(move |this, _, _, cx| this.toggle_open(row_id, cx)),
                )
            })
            .collect();
        let work = editing::group(
            "Work history",
            "Newest first. Forms that ask for each job take them from here, in this order.",
            palette,
        )
        .child(editing::entries(jobs, "No jobs yet.", palette))
        .child(
            add("answers-add-work", "Add job", "+ add a job", palette).on_click(cx.listener(|this, _, window, cx| {
                let id = this.next_id();
                this.work_rows.push(WorkRow::new(id, &Work::default(), window, cx));
                this.open = Some(id);
                cx.notify();
            })),
        );

        let schools = self
            .school_rows
            .iter()
            .enumerate()
            .map(|(ix, row)| {
                let school = row.typed(cx);
                let row_id = row.id;
                let title = if school.school.is_empty() {
                    school.degree.clone()
                } else {
                    school.school
                };
                let form = (self.open == Some(row_id)).then(|| self.school_form(ix, row, palette, cx));
                editing::entry(
                    format!("answers-school-{ix}"),
                    Entry {
                        title,
                        detail: joined([school.degree, school.field, school.to.unwrap_or_default()]),
                        missing: row.missing(cx),
                    },
                    form,
                    palette,
                    cx.listener(move |this, _, _, cx| this.toggle_open(row_id, cx)),
                )
            })
            .collect();
        let education = editing::group("Education", "Newest first.", palette)
            .child(editing::entries(schools, "No schools yet.", palette))
            .child(
                add("answers-add-school", "Add school", "+ add a school", palette).on_click(cx.listener(
                    |this, _, window, cx| {
                        let id = this.next_id();
                        this.school_rows
                            .push(SchoolRow::new(id, &School::default(), window, cx));
                        this.open = Some(id);
                        cx.notify();
                    },
                )),
            );

        let background = editing::group(
            "Resume as text",
            "What Maverick reads to score jobs and to write essay answers.",
            palette,
        )
        .child(editing::area("answers-background", "Background", &self.background))
        .children(self.display_resume(cx).is_some().then(|| {
            add(
                "answers-read-resume",
                "Copy the text from my resume",
                "copy it from my resume",
                palette,
            )
            .on_click(cx.listener(|this, _, window, cx| this.read_resume(true, window, cx)))
        }));
        v_flex().gap(px(30.)).child(work).child(education).child(background)
    }

    fn search(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let roles = editing::group(
            "Jobs you want",
            "Titles, levels or kinds of work, one per line. Maverick scores each posting against these.",
            palette,
        )
        .child(editing::area("answers-target", "Target roles", &self.target));

        let midpoint = self.draft_standing.pay.is_some();
        let pick = |pay: Option<Pay>| {
            cx.listener(move |this: &mut Self, _: &gpui_kit::ClickEvent, _: &mut Window, cx| {
                this.draft_standing.pay = pay;
                cx.notify();
            })
        };
        // A number that cannot be saved stays in view, whichever choice holds.
        let shows_fallback = midpoint || self.typed_answers(cx).is_err();
        let pay = editing::group("Expected pay", "When a form asks what you want to earn:", palette)
            .child(
                v_flex()
                    .gap(px(4.))
                    .child(editing::choice(
                        "answers-pay-me",
                        "Leave the question to me",
                        !midpoint,
                        palette,
                        pick(None),
                    ))
                    .child(editing::choice(
                        "answers-pay-midpoint",
                        "Answer with the middle of the posted pay range",
                        midpoint,
                        palette,
                        pick(Some(Pay::PostedMidpoint)),
                    )),
            )
            .children(shows_fallback.then(|| {
                div().max_w(px(320.)).child(editing::field(
                    "when no range is posted, usd a year",
                    "answers-pay-fallback",
                    "Fallback yearly pay when no range is posted",
                    &self.pay_fallback,
                    palette,
                ))
            }));
        v_flex().gap(px(30.)).child(roles).child(pay)
    }

    fn permissions(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let mut standing = self.draft_standing;
        let rows = PERMISSIONS.iter().map(|permission| {
            let on = *(permission.of)(&mut standing);
            editing::switch_row(
                permission.id,
                permission.title,
                permission.says,
                on,
                palette,
                cx.listener(|this, _, _, cx| {
                    let allowed = (permission.of)(&mut this.draft_standing);
                    *allowed = !*allowed;
                    cx.notify();
                }),
            )
        });
        editing::group(
            "What Maverick may agree to for you",
            "On: Maverick agrees on every application. Off: it leaves the question to you.",
            palette,
        )
        .child(
            v_flex()
                .w_full()
                .border_t_1()
                .border_color(palette.line)
                .children(rows.collect::<Vec<_>>()),
        )
        .child(
            ui::serif("Other signatures and certifications are always yours to answer.")
                .text_size(px(13.))
                .text_color(palette.muted),
        )
    }

    fn rule_form(&self, ix: usize, row: &RuleRow, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let row_id = row.id;
        let form = v_flex()
            .child(
                editing::labelled(
                    "when a question says any of these, one per line",
                    false,
                    palette,
                    editing::area(
                        format!("answers-rule-{ix}-any"),
                        format!("Exact answer {} phrases", ix + 1),
                        &row.any,
                    ),
                )
                .flex_none(),
            )
            .child(editing::side_by_side().child(editing::field(
                "answer with",
                format!("answers-rule-{ix}-answer"),
                format!("Exact answer {}", ix + 1),
                &row.answer,
                palette,
            )))
            .child(
                ui::serif(
                    "Yes-or-no questions take yes or no. Dates look like 2027-01-15. For a list, type the option as \
                     the form shows it.",
                )
                .text_size(px(13.))
                .text_color(palette.muted),
            );
        let form = if row.excepts {
            form.child(
                editing::labelled(
                    "unless it also says any of these",
                    false,
                    palette,
                    editing::area(
                        format!("answers-rule-{ix}-not"),
                        format!("Exact answer {} exceptions", ix + 1),
                        &row.not,
                    ),
                )
                .flex_none(),
            )
        } else {
            form.child(
                add(
                    format!("answers-rule-{ix}-except"),
                    "Add an exception",
                    "+ add an exception",
                    palette,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(row) = this.rule_rows.iter_mut().find(|row| row.id == row_id) {
                        row.excepts = true;
                    }
                    cx.notify();
                })),
            )
        };
        form.child(
            remove(format!("answers-rule-{ix}-remove"), "remove this answer", palette).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.rule_rows.retain(|row| row.id != row_id);
                    cx.notify();
                },
            )),
        )
    }

    fn questions(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let count = |input: &Entity<TextareaState>| lines_of(&written(input, cx)).len();
        let facts = editing::group(
            "Facts about you",
            "One per line. Maverick answers everyday questions from these, such as work authorization, notice period \
             or links.",
            palette,
        )
        .child(editing::area("answers-facts", "Facts", &self.facts))
        .child(ui::caps(editing::counted(count(&self.facts), "fact", "facts")).text_color(palette.faint))
        .children(editing::starters("answers-fact", FACTS, &self.facts, palette, cx));

        let says_disability = written(&self.disclosures, cx).to_lowercase().contains("disability");
        let voluntary = editing::group(
            "Voluntary questions",
            "Gender, ethnicity, veteran status and disability, one per line. Leave this empty and Maverick leaves \
             those questions alone.",
            palette,
        )
        .child(editing::area(
            "answers-disclosures",
            "Voluntary disclosures",
            &self.disclosures,
        ))
        .when(!says_disability, |group| {
            group.children(editing::starters(
                "answers-disability",
                DISABILITY,
                &self.disclosures,
                palette,
                cx,
            ))
        });

        let rows = self
            .rule_rows
            .iter()
            .enumerate()
            .map(|(ix, row)| {
                let rule = row.typed(cx);
                let row_id = row.id;
                let form = (self.open == Some(row_id)).then(|| self.rule_form(ix, row, palette, cx));
                editing::entry(
                    format!("answers-rule-{ix}"),
                    Entry {
                        title: rule.any.join(" / "),
                        detail: rule.answer,
                        missing: row.missing(cx),
                    },
                    form,
                    palette,
                    cx.listener(move |this, _, _, cx| this.toggle_open(row_id, cx)),
                )
            })
            .collect();
        let exact = editing::group(
            "Exact answers",
            "For a question that should always get the same answer. These win over your facts. To answer an agreement \
             or a signature, type the whole question.",
            palette,
        )
        .child(editing::entries(rows, "No exact answers yet.", palette))
        .child(
            add("answers-add-rule", "Add exact answer", "+ add an exact answer", palette).on_click(cx.listener(
                |this, _, window, cx| {
                    let id = this.next_id();
                    this.rule_rows.push(RuleRow::new(id, &Rule::default(), window, cx));
                    this.open = Some(id);
                    cx.notify();
                },
            )),
        );
        v_flex().gap(px(30.)).child(facts).child(voluntary).child(exact)
    }
}

impl Render for AnswersEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Palette::of(cx);
        let tabs = Part::ALL
            .into_iter()
            .map(|part| {
                let face = editing::tab(part.name(), None, self.mark(part, cx), part == self.part, &palette);
                ui::button(part.id(), format!("Show {}", part.name()), face)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.part = part;
                        cx.notify();
                    }))
                    .into_any_element()
            })
            .collect();
        let body = match self.part {
            Part::You => self.you(&palette, cx),
            Part::Experience => self.experience(&palette, cx),
            Part::Search => self.search(&palette, cx),
            Part::Permissions => self.permissions(&palette, cx),
            Part::Questions => self.questions(&palette, cx),
        };
        let bar = editing::save_bar(
            "answers",
            &self.saving(cx),
            self.has_unsaved(cx),
            self.answers_file.as_deref(),
            &palette,
            cx.listener(|this, _, window, cx| this.reload(window, cx)),
            cx.listener(|this, _, _, cx| this.save(cx)),
        );
        // Each part keeps its own place when the user comes back to it.
        let body = div()
            .id(("answers-editor", self.part as usize))
            .size_full()
            .overflow_y_scroll()
            .px(px(28.))
            .py(px(20.))
            .child(body);
        editing::layout(tabs, body, bar, &palette)
    }
}

/// A quiet button under a list, at its natural width.
fn add(id: impl Into<SharedString>, name: &'static str, face: &'static str, palette: &Palette) -> ui::Button {
    ui::button(id.into(), name, ui::quiet_face(face, palette).self_start())
}

fn remove(id: String, name: &'static str, palette: &Palette) -> ui::Button {
    ui::button(SharedString::from(id), name, ui::quiet_face(name, palette).self_start())
}

/// The parts that say something, on one line.
fn joined<const N: usize>(parts: [String; N]) -> String {
    let said: Vec<String> = parts.into_iter().filter(|part| !part.is_empty()).collect();
    said.join(" · ")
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
        .map_err(|_| format!("Yearly pay must be a whole number, got \"{trimmed}\"."))
}

#[cfg(test)]
mod tests {
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        App, AppContext as _, Bounds, TestAppContext, Window, WindowBounds, WindowOptions, point, px, size,
    };
    use maverick_core::answers::{
        Address, Answer, Answers, Kind, LegalName, Pay, Question, Rule, School, Standing, Work,
    };

    use super::{AnswersEditor, DISABILITY};

    fn show(part: &str, window: &mut Window, cx: &mut App) {
        window.click(format!("answers-part-{part}"), cx);
        window.render_frame(cx);
    }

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
            for (part, ids) in [
                (
                    "you",
                    &[
                        "answers-name",
                        "answers-legal-first",
                        "answers-legal-last",
                        "answers-email",
                        "answers-phone",
                        "answers-location",
                        "answers-pick-resume",
                        "answers-pick-transcript",
                        "answers-street",
                        "answers-city",
                        "answers-region",
                        "answers-postal-code",
                        "answers-country",
                    ][..],
                ),
                (
                    "experience",
                    &["answers-add-work", "answers-add-school", "answers-background"],
                ),
                ("search", &["answers-target", "answers-pay-me", "answers-pay-midpoint"]),
                (
                    "permissions",
                    &[
                        "answers-terms",
                        "answers-privacy",
                        "answers-interview_recording",
                        "answers-confidentiality",
                        "answers-arbitration",
                        "answers-future-contact",
                        "answers-oracle-signature",
                    ],
                ),
                (
                    "questions",
                    &["answers-facts", "answers-disclosures", "answers-add-rule"],
                ),
            ] {
                show(part, window, cx);
                for id in ids {
                    assert!(window.try_find(*id).is_some(), "missing element {id}");
                }
                assert!(window.try_find("answers-save").is_some(), "{part} has no save button");
            }
            show("you", window, cx);
            assert!(window.try_find("answers-clear-transcript").is_none());
            assert_eq!(window.find("answers-status").label(), Some("No changes to save"));
            assert!(window.try_find("answers-discard").is_none());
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

            // Permissions
            show("permissions", window, cx);
            window.click("answers-terms", cx);
            window.click("answers-privacy", cx);
            window.click("answers-arbitration", cx);
            window.click("answers-future-contact", cx);
            window.click("answers-share-transcript", cx);
            window.click("answers-oracle-signature", cx);

            // Job search
            show("search", window, cx);
            window.click("answers-target", cx);
            window.input("Senior Engineer, Backend\nML Infra", cx);
            assert!(window.try_find("answers-pay-fallback").is_none());
            window.click("answers-pay-midpoint", cx);
            window.render_frame(cx);
            window.click("answers-pay-fallback", cx);
            window.input("$185,000", cx);

            // Work history (add two rows, leave the second blank so it is skipped)
            show("experience", window, cx);
            window.click("answers-add-work", cx);
            window.render_frame(cx);
            window.click("answers-add-work", cx);
            window.render_frame(cx);
            assert!(
                window.try_find("answers-work-0-title").is_none(),
                "one job is open at a time"
            );
            window.click("answers-work-0", cx);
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

            window.click("answers-background", cx);
            window.input("Led storage engine rewrite.\nMentored 4 engineers.", cx);

            // Facts & disclosures
            show("questions", window, cx);
            window.click("answers-facts", cx);
            window.input("Authorized to work in the US.\nNo sponsorship needed.", cx);
            window.click("answers-disclosures", cx);
            window.input("Prefer not to disclose.", cx);

            // Exact answers (including a phrase containing a comma)
            window.click("answers-add-rule", cx);
            window.render_frame(cx);
            window.click("answers-rule-0-any", cx);
            window.input("city, state\nprofile", cx);
            window.click("answers-rule-0-except", cx);
            window.render_frame(cx);
            window.click("answers-rule-0-not", cx);
            window.input("github", cx);
            window.click("answers-rule-0-answer", cx);
            window.input("https://linkedin.example/ada", cx);

            window.click("answers-save", cx);
            window.render_frame(cx);
            assert!(editor.read(cx).is_ready());
            assert_eq!(window.find("answers-status").label(), Some("Saved"));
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
                share_transcript: true,
                oracle_signature: true,
                pay: Some(Pay::PostedMidpoint),
                pay_without_a_range: Some(185_000),
                ..Default::default()
            },
            handed_back: false,
            given: Vec::new(),
            settled: Vec::new(),
            remembered: Vec::new(),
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
            assert_eq!(window.find("answers-status").label(), Some("Saved"));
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
            show("search", window, cx);
            window.click("answers-pay-midpoint", cx);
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

    fn open_editor(
        file: &std::path::Path,
        cx: &mut TestAppContext,
    ) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<AnswersEditor>) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
            gpui_kit::open_window(tall_window(), cx, |window, cx| {
                cx.new(|cx| AnswersEditor::new(Some(file.to_owned()), None, window, cx))
            })
            .unwrap()
        })
    }

    #[gpui_kit::test]
    fn an_edited_job_survives_a_refresh_and_discard_brings_the_saved_one_back(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let file = scratch.path().join("answers.json");
        Answers {
            work: vec![Work {
                title: "Engineer".into(),
                company: "Example Co".into(),
                ..Work::default()
            }],
            ..Answers::default()
        }
        .save(&file)
        .unwrap();
        let (window, editor) = open_editor(&file, cx);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            show("experience", window, cx);
            window.click("answers-work-0", cx);
            window.render_frame(cx);
            window.click("answers-work-0-location", cx);
            window.input("Austin, TX", cx);
            editor.update(cx, |editor, cx| editor.refresh(window, cx));
            window.render_frame(cx);
            assert_eq!(window.find("answers-status").label(), Some("You have unsaved changes"));
            assert_eq!(editor.read(cx).work_rows[0].typed(cx).location, "Austin, TX");

            window.click("answers-discard", cx);
            window.render_frame(cx);
            assert_eq!(editor.read(cx).work_rows[0].typed(cx).location, "");
            assert_eq!(window.find("answers-status").label(), Some("No changes to save"));
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn an_exact_answer_without_its_answer_is_reported_and_kept(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let file = scratch.path().join("answers.json");
        let (window, editor) = open_editor(&file, cx);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            show("questions", window, cx);
            window.click("answers-add-rule", cx);
            window.render_frame(cx);
            window.click("answers-rule-0-any", cx);
            window.input("notice period", cx);
            window.click("answers-save", cx);
            editor.update(cx, |editor, cx| editor.refresh(window, cx));
            window.render_frame(cx);
            assert_eq!(
                window.find("answers-status").label(),
                Some("Not saved: 1 unfinished entry")
            );
            assert_eq!(editor.read(cx).rule_rows[0].typed(cx).any, vec!["notice period"]);
        })
        .unwrap();
        assert!(Answers::load(&file).unwrap().rules.is_empty());
    }

    #[gpui_kit::test]
    fn an_unreadable_file_is_never_overwritten(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let file = scratch.path().join("answers.json");
        std::fs::write(&file, "{ not valid json").unwrap();
        let (window, _) = open_editor(&file, cx);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("answers-name", cx);
            window.input("Ada Example", cx);
            window.click("answers-save", cx);
        })
        .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{ not valid json");
    }

    #[gpui_kit::test]
    fn each_offered_disability_statement_answers_the_standard_form(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let options = [
            "Yes, I have a disability, or have had one in the past",
            "No, I do not have a disability and have not had one in the past",
            "I do not want to answer",
        ];
        let question = Question {
            title: "Please check one of the boxes below".into(),
            kind: Kind::Choice {
                options: options.map(str::to_owned).to_vec(),
            },
            role: None,
        };
        for (index, offered) in DISABILITY.iter().enumerate() {
            let file = scratch.path().join(format!("answers-{index}.json"));
            let (window, _) = open_editor(&file, cx);
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                show("questions", window, cx);
                window.click(format!("answers-disability-{index}"), cx);
                window.render_frame(cx);
                assert!(
                    window.try_find("answers-disability-0").is_none(),
                    "one statement is enough"
                );
                window.click("answers-save", cx);
            })
            .unwrap();
            let Ok(Answer::Choice(picked)) = Answers::load(&file).unwrap().answer(&question) else {
                panic!("{offered} answered nothing");
            };
            assert!(offered.ends_with(&picked), "{offered} picked {picked}");
        }
    }

    #[gpui_kit::test]
    fn a_resume_that_cannot_be_read_says_so_and_keeps_the_text(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let file = scratch.path().join("answers.json");
        let resume = scratch.path().join("resume.pdf");
        std::fs::write(&resume, "not a pdf").unwrap();
        Answers {
            resume,
            background: vec!["Led storage engine rewrite.".into()],
            ..Answers::default()
        }
        .save(&file)
        .unwrap();
        let (window, editor) = open_editor(&file, cx);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            show("experience", window, cx);
            window.click("answers-read-resume", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            let editor = editor.read(cx);
            assert!(editor.problem.is_some());
            assert_eq!(
                editor.typed_answers(cx).unwrap().background,
                vec!["Led storage engine rewrite."]
            );
        });
    }
}
