//! The Jobs tab: the postings that wait on the user's Approve or Skip, the people to reach at each,
//! and the applications already sent.
//!
//! Decisions are kept in the local database, apart from the postings a sheet sync rewrites.
//! They never go to the sheet. Approving a posting puts it in the apply queue, which fills
//! several forms at once.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::time::Instant;

use crate::browser::Browser;
use crate::figure;
use crate::main_view::header;
use crate::motion;
use crate::outreach::{OutreachView, draft_state, person_line, verdict_signal};
use crate::progress;
use crate::report;
use crate::resumes::Library;
use crate::ui::{self, Palette, Signal};
use crate::verdict::Verdict;
use gpui_kit::base::actions::Confirm;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::list::{List, ListDelegate, ListEvent, ListItem, ListState};
use gpui_kit::component::{IndexPath, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Div, ElementId, Entity, FocusHandle, Focusable as _,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _, Window, div, px, relative,
};
use jiff::Timestamp;
use maverick_core::apply::{self, System};
use maverick_core::auto;
use maverick_core::jobs::{
    Activity, ActivityKind, Application, ApplicationStatus, Decision, Failure, Outreach, Posting, Sponsorship, Stage,
};
use maverick_core::linkedin::Person;
use maverick_core::outreach::Check;
use maverick_core::paste::{self, Added};
use maverick_core::platform::{Platform, address_of, application_key};
use maverick_core::queue::{Run, Step};
use maverick_core::resumes::{self, Reason};
use maverick_core::score::{self, APPLY_READY, Breakdown, Profile, REVIEW_SCORE, RequirementItem};
use maverick_core::store::Store;
use serde::{Deserialize, Serialize};

/// A posting on the board.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// The posting's link, which its decision is kept under.
    pub link: String,
    pub company: String,
    pub title: String,
    pub score: Option<u8>,
    pub variant: Option<String>,
    /// What scoring flagged, blockers included.
    pub flags: Option<String>,
    /// What scoring said about the fit.
    pub notes: Option<String>,
    pub sponsorship: Sponsorship,
    pub location: Option<String>,
    pub found_at: Timestamp,
    pub source: String,
    /// The posting's own address when Maverick knows it, otherwise the link it was found by.
    pub address: String,
    /// Scoring found nothing that blocks an application.
    pub apply_ready: bool,
    pub decision: Option<Decision>,
}

impl Entry {
    /// The application system the posting is on, as the user knows it.
    pub fn system(&self) -> &'static str {
        Platform::of(&self.address).name()
    }

    /// Scoring found something that blocks an application, such as no sponsorship.
    pub fn is_blocked(&self) -> bool {
        !self.apply_ready
            && (self.sponsorship == Sponsorship::NoSponsorship
                || self
                    .flags
                    .as_deref()
                    .is_some_and(|flags| flags.to_lowercase().contains("blocking:")))
    }

    /// The name an application is recorded under.
    pub fn role(&self) -> String {
        format!("{} at {}", self.title, self.company)
    }
}

/// Scoring found nothing that blocks an application. Muse worded the rest of that verdict differently.
fn is_apply_ready(notes: &str) -> bool {
    notes.starts_with(APPLY_READY) || notes.starts_with("Apply-ready")
}

/// What the board shows: the postings and the applications.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BoardData {
    pub entries: Vec<Entry>,
    pub applications: Vec<Application>,
    /// Why Maverick could not apply to an approved posting, with what it said, by posting link.
    pub failures: HashMap<String, (Failure, String)>,
}

impl BoardData {
    /// The postings still in play, plus any the user decided, without those already applied to.
    pub fn new(postings: &[Posting], applications: Vec<Application>, decisions: &HashMap<String, Decision>) -> Self {
        let applied: HashSet<_> = applications
            .iter()
            .filter_map(|sent| sent.link.as_deref())
            .map(application_key)
            .collect();
        let mut entries: Vec<Entry> = postings
            .iter()
            .filter(|posting| {
                posting.stage != Stage::Applied
                    && (matches!(posting.stage, Stage::Found | Stage::Review) || decisions.contains_key(&posting.link))
            })
            .map(|posting| Entry {
                link: posting.link.clone(),
                company: posting.company.clone(),
                title: posting.title.clone(),
                score: posting.score,
                variant: posting.variant.clone(),
                flags: posting.flags.clone(),
                notes: posting.notes.clone(),
                sponsorship: posting.sponsorship.unwrap_or(Sponsorship::Unknown),
                location: posting.location.clone(),
                found_at: posting.found_at,
                source: posting.source.clone(),
                address: address_of(posting),
                apply_ready: posting.notes.as_deref().is_some_and(is_apply_ready),
                decision: decisions.get(&posting.link).copied(),
            })
            .filter(|entry| {
                !applied.contains(&application_key(&entry.address)) && !applied.contains(&application_key(&entry.link))
            })
            .collect();
        // Two links can lead to one posting. A decided one stands for it, so its decision shows.
        entries.sort_by_key(|entry| entry.decision.is_none());
        let mut seen = HashSet::new();
        entries.retain(|entry| seen.insert(application_key(&entry.address)));
        Self {
            entries,
            applications,
            failures: HashMap::new(),
        }
    }
}

/// How the pending postings are ordered.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Order {
    /// The most recently found first.
    Latest,
    /// Apply-ready first, then the best score once age is taken off.
    TopScore,
    /// Postings with someone to reach first, then as by top score.
    Outreach,
}

impl Order {
    const ALL: [Order; 3] = [Order::Latest, Order::TopScore, Order::Outreach];

    fn id(self) -> &'static str {
        match self {
            Order::Latest => "sort-latest",
            Order::TopScore => "sort-score",
            Order::Outreach => "sort-outreach",
        }
    }

    fn word(self) -> &'static str {
        match self {
            Order::Latest => "latest",
            Order::TopScore => "top score",
            Order::Outreach => "outreach",
        }
    }
}

/// How the applications are ordered.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SubmittedOrder {
    /// The most recently applied first.
    Latest,
    Company,
}

/// Days a posting keeps its full score before it starts to drop in the top score order.
const FRESH_DAYS: i64 = 3;

/// The score a posting ranks by in the top score order: one point less for each day past
/// `FRESH_DAYS` since Maverick found it, so a slightly better old posting falls below a newer one.
fn ranked_score(entry: &Entry, now: Timestamp) -> Option<i64> {
    let days = now.duration_since(entry.found_at).as_hours() / 24;
    entry.score.map(|score| i64::from(score) - (days - FRESH_DAYS).max(0))
}

/// Puts the entries in `order` as of `now`. `reachable` holds the links of postings with someone to reach.
/// Decided entries always come after the pending ones.
pub fn sort(entries: &mut [Entry], order: Order, reachable: &HashSet<String>, now: Timestamp) {
    let top_score = |a: &Entry, b: &Entry| {
        b.apply_ready
            .cmp(&a.apply_ready)
            .then(ranked_score(b, now).cmp(&ranked_score(a, now)))
            .then(b.found_at.cmp(&a.found_at))
    };
    entries.sort_by(|a, b| {
        let pending_first = a.decision.is_some().cmp(&b.decision.is_some());
        pending_first.then_with(|| match order {
            Order::TopScore => top_score(a, b),
            Order::Latest => b.found_at.cmp(&a.found_at).then(b.score.cmp(&a.score)),
            Order::Outreach => reachable
                .contains(&b.link)
                .cmp(&reachable.contains(&a.link))
                .then_with(|| top_score(a, b)),
        })
    });
}

/// The company an application was sent to. Maverick records its own as "title at company".
pub fn company_of(sent: &Application) -> String {
    let role = sent.role.as_deref().unwrap_or_default();
    let ours = sent.sheet_row.is_none();
    match role.rsplit_once(" at ") {
        Some((_, company)) if ours => company.to_owned(),
        _ => role.to_owned(),
    }
}

pub fn sort_submitted(applications: &mut [Application], order: SubmittedOrder) {
    match order {
        SubmittedOrder::Latest => applications.sort_by_key(|sent| std::cmp::Reverse(sent.applied_on)),
        SubmittedOrder::Company => applications
            .sort_by_cached_key(|sent| (company_of(sent).to_lowercase(), std::cmp::Reverse(sent.applied_on))),
    }
}

/// Which companies the pending list shows.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct CompanyFilter {
    /// Companies kept out of the list, as their postings name them. They stay hidden after a restart.
    pub hidden: BTreeSet<String>,
    /// The one company the list shows, until the user shows all again.
    #[serde(skip)]
    pub only: Option<String>,
}

impl CompanyFilter {
    pub fn shows(&self, company: &str) -> bool {
        let same = |name: &String| name.trim().eq_ignore_ascii_case(company.trim());
        match &self.only {
            Some(only) => same(only),
            None => !self.hides(company),
        }
    }

    pub fn hides(&self, company: &str) -> bool {
        self.hidden
            .iter()
            .any(|name| name.trim().eq_ignore_ascii_case(company.trim()))
    }

    pub fn is_active(&self) -> bool {
        self.only.is_some() || !self.hidden.is_empty()
    }

    /// The filter saved in `file`, or none when there is no file or it cannot be read.
    pub fn load(file: Option<&std::path::Path>) -> Self {
        file.and_then(|file| std::fs::read(file).ok())
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default()
    }

    fn save(&self, file: &std::path::Path) -> std::io::Result<()> {
        let data = serde_json::to_vec_pretty(self).expect("the company filter serializes");
        std::fs::write(file, data)
    }
}

/// What the search box asks for. Commas separate alternatives, and every word of one
/// alternative must appear in a posting's company, title, location or application system.
/// "amazon, apple ml" finds Amazon postings and Apple postings that mention ML.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Search(Vec<Vec<String>>);

impl Search {
    pub fn new(text: &str) -> Self {
        Self(
            text.split(',')
                .map(|alternative| {
                    alternative
                        .split_whitespace()
                        .map(str::to_lowercase)
                        .collect::<Vec<_>>()
                })
                .filter(|words| !words.is_empty())
                .collect(),
        )
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn finds(&self, text: &str) -> bool {
        let text = text.to_lowercase();
        self.is_empty() || self.0.iter().any(|words| words.iter().all(|word| text.contains(word)))
    }

    pub fn finds_entry(&self, entry: &Entry) -> bool {
        let location = entry.location.as_deref().unwrap_or_default();
        self.finds(&format!(
            "{} {} {location} {}",
            entry.company,
            entry.title,
            entry.system()
        ))
    }

    pub fn finds_application(&self, sent: &Application) -> bool {
        let role = sent.role.as_deref().unwrap_or_default();
        let host = sent.link.as_deref().map(host_of).unwrap_or_default();
        self.finds(&format!("{role} {host}"))
    }
}

/// Which list the board shows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Section {
    Pending,
    /// Postings set aside for Run queue, and those Maverick is applying to.
    Queue,
    NeedsYou,
    /// Approved postings Maverick could not apply to.
    Errors,
    Submitted,
}

pub struct Rows {
    browser: Entity<Browser>,
    outreach: Entity<OutreachView>,
    section: Section,
    /// The pending postings the company filter and the search show.
    entries: Vec<Entry>,
    /// The pending postings the company filter or the search keeps out.
    filtered_out: Vec<Entry>,
    /// The applications the search shows.
    submitted: Vec<Application>,
    /// The applications the search keeps out.
    submitted_out: Vec<Application>,
    search: Search,
    selected: Option<IndexPath>,
    /// The postings marked to decide together, by link.
    marked: BTreeSet<String>,
    /// The addresses of the postings the apply queue is working on or waits on the user for.
    active: HashMap<String, Section>,
    /// Why Maverick could not apply to an approved posting, with what it said, by posting link.
    failures: HashMap<String, (Failure, String)>,
    /// The one kind of failure Errors shows, until the user shows them all again.
    failure_filter: Option<Failure>,
    /// When each posting got its score in this run, by link, so the score can be seen to land.
    scored: HashMap<String, Instant>,
    /// When each run reached the step it is at, so its form strip plays once.
    stepped: motion::Seen,
}

impl Rows {
    /// Notes the postings in `next` that had no score until now. A first load notes nothing.
    fn note_new_scores(&mut self, next: &[Entry]) {
        self.scored.retain(|_, at| at.elapsed().as_secs_f32() < ui::SCORE_LANDS);
        let unscored: HashSet<&str> = self
            .all()
            .filter(|entry| entry.score.is_none())
            .map(|entry| entry.link.as_str())
            .collect();
        let landed: Vec<String> = next
            .iter()
            .filter(|entry| entry.score.is_some() && unscored.contains(entry.link.as_str()))
            .map(|entry| entry.link.clone())
            .collect();
        let now = Instant::now();
        self.scored.extend(landed.into_iter().map(|link| (link, now)));
    }

    /// The seconds since the posting at `link` got its score, while that score is still landing.
    fn score_age(&self, link: &str) -> Option<f32> {
        let age = self.scored.get(link)?.elapsed().as_secs_f32();
        (age < ui::SCORE_LANDS).then_some(age)
    }

    /// Every posting on the board, shown or filtered out.
    fn all(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter().chain(&self.filtered_out)
    }

    /// Splits the postings again into those `filter` and the search show and those they keep out,
    /// and the applications into those the search shows and the rest. A search looks past `filter`,
    /// since typing a company's name asks for it even when it is hidden.
    fn refilter(&mut self, filter: &CompanyFilter) {
        let mut all = std::mem::take(&mut self.entries);
        all.append(&mut self.filtered_out);
        let search = &self.search;
        let section = match self.section {
            Section::Submitted => Section::Pending,
            section => section,
        };
        (self.entries, self.filtered_out) = all.into_iter().partition(|entry| {
            (!search.is_empty() || filter.shows(&entry.company))
                && search.finds_entry(entry)
                && self.section_of(entry) == section
                && (section != Section::Errors
                    || self.failure_filter.is_none()
                    || self.failures.get(&entry.link).map(|(failure, _)| *failure) == self.failure_filter)
        });
        let mut sent = std::mem::take(&mut self.submitted);
        sent.append(&mut self.submitted_out);
        (self.submitted, self.submitted_out) = sent.into_iter().partition(|sent| search.finds_application(sent));
    }

    fn shown(&self) -> usize {
        match self.section {
            Section::Submitted => self.submitted.len(),
            _ => self.entries.len(),
        }
    }

    /// The list a posting belongs in: the queue while it is set aside or being applied to,
    /// Needs You for input or review, Errors on failure, and Pending otherwise.
    fn section_of(&self, entry: &Entry) -> Section {
        match entry.decision {
            Some(Decision::Queued) => Section::Queue,
            Some(Decision::Approved) if self.active.contains_key(&entry.address) => self.active[&entry.address],
            Some(Decision::Approved) if self.failures.contains_key(&entry.link) => Section::Errors,
            _ => Section::Pending,
        }
    }

    /// How many postings each list holds, those the search and the company filter keep out included.
    fn count(&self, section: Section) -> usize {
        self.all()
            .filter(|entry| self.section_of(entry) == section)
            .filter(|entry| section != Section::Pending || entry.decision.is_none())
            .count()
    }

    /// Marks the selected posting, or unmarks it when it was marked.
    fn toggle_mark(&mut self) {
        let Some(link) = self.selected_entry().map(|entry| entry.link.clone()) else {
            return;
        };
        if !self.marked.remove(&link) {
            self.marked.insert(link);
        }
    }

    fn selected_entry(&self) -> Option<&Entry> {
        (self.section != Section::Submitted)
            .then(|| self.entries.get(self.selected?.row))
            .flatten()
    }

    fn selected_application(&self) -> Option<&Application> {
        (self.section == Section::Submitted)
            .then(|| self.submitted.get(self.selected?.row))
            .flatten()
    }

    /// The link of the selected posting or application.
    fn selected_link(&self) -> Option<String> {
        match self.section {
            Section::Submitted => self.selected_application()?.link.clone(),
            _ => Some(self.selected_entry()?.link.clone()),
        }
    }

    /// The row that shows the posting or application at `link`.
    fn row_of(&self, link: &str) -> Option<usize> {
        match self.section {
            Section::Submitted => self
                .submitted
                .iter()
                .position(|sent| sent.link.as_deref() == Some(link)),
            _ => self.entries.iter().position(|entry| entry.link == link),
        }
    }
}

pub(crate) fn board_row_id(row: usize) -> ElementId {
    ElementId::NamedInteger("board-row".into(), row as u64)
}

/// The badge for what a posting says about visa sponsorship.
fn sponsorship_chip(sponsorship: Sponsorship, palette: &Palette) -> Div {
    match sponsorship {
        Sponsorship::Sponsors => ui::chip(Signal::Done, "sponsors", palette),
        Sponsorship::NoSponsorship => ui::chip(Signal::Failed, "no sponsorship", palette),
        Sponsorship::Unknown => ui::boxed("sponsorship unknown", palette.faint),
    }
}

/// Where a queued posting is, in the signal that says whose move it is.
fn step_chip(step: &Step, palette: &Palette) -> Div {
    match step {
        Step::Queued | Step::Opening | Step::Filling | Step::Submitting => ui::boxed(step.word(), palette.muted),
        Step::NeedsYou(_) | Step::Ready => ui::chip(Signal::Yours, step.word(), palette),
        Step::Applied => ui::chip(Signal::Done, step.word(), palette),
        Step::Failed(..) => ui::chip(Signal::Failed, step.word(), palette),
    }
}

/// The card's line on whom to reach: the people found and not yet `messaged`, or why there is no one.
fn reach_line(check: Option<&Check>, messaged: impl Fn(&Person) -> bool, palette: &Palette) -> Div {
    let Some(check) = check else {
        return ui::caps("outreach not checked yet")
            .truncate()
            .text_color(palette.faint);
    };
    let all: Vec<&Person> = check.all_people().collect();
    let Some(first) = all.first().copied().filter(|_| check.verdict.found_people()) else {
        let said = match check.verdict {
            maverick_core::outreach::Verdict::Deferred => "outreach: lookup deferred",
            _ => "outreach: no one, apply cold",
        };
        return ui::caps(said).truncate().text_color(palette.faint);
    };
    let fresh: Vec<&Person> = all.into_iter().filter(|person| !messaged(person)).collect();
    let Some(next) = fresh.first() else {
        return ui::caps(format!("already messaged {}", person_line(first)))
            .truncate()
            .text_color(palette.faint);
    };
    let more = match fresh.len() {
        1 => String::new(),
        count => format!("  +{}", count - 1),
    };
    h_flex()
        .min_w_0()
        .gap(px(7.))
        .child(ui::square(palette.signal(verdict_signal(check.verdict))))
        .child(
            ui::caps(format!("reach {}{more}", person_line(next)))
                .truncate()
                .text_color(palette.muted),
        )
}

fn decision_chip(decision: Decision, palette: &Palette) -> Div {
    match decision {
        Decision::Approved => ui::chip(Signal::Done, "approved", palette),
        Decision::Skipped => ui::boxed("skipped", palette.faint),
        Decision::Queued => ui::boxed("queued", palette.muted),
    }
}

/// Whether the user can mark a posting submitted: nothing is filling it and no submit is recorded.
fn can_mark_submitted(run: Option<&Step>) -> bool {
    !matches!(
        run,
        Some(Step::Opening | Step::Filling | Step::Submitting | Step::Applied)
    )
}

impl ListDelegate for Rows {
    type Item = ListItem;

    fn items_count(&self, _section: usize, _: &App) -> usize {
        self.shown()
    }

    fn render_item(&mut self, ix: IndexPath, _: &mut Window, cx: &mut Context<ListState<Self>>) -> Option<ListItem> {
        let palette = Palette::of(cx);
        let selected = self.selected == Some(ix);
        let row = match self.section {
            Section::Pending | Section::Queue | Section::NeedsYou | Section::Errors => {
                let entry = self.entries.get(ix.row)?;
                let run = self.browser.read(cx).queue().get(&entry.address).cloned();
                let tone = match (entry.decision, entry.score) {
                    _ if selected => palette.ink,
                    (Some(_), _) => palette.muted,
                    (None, Some(score)) if score < 60 => palette.muted,
                    _ => palette.ink.opacity(0.9),
                };
                let company_tone = if selected { palette.ink } else { palette.muted };
                let mut more = vec![entry.found_at.strftime("%b %-d").to_string()];
                more.extend(entry.location.clone());
                let outreach = self.outreach.read(cx);
                let messaged = |person: &Person| {
                    person
                        .profile_url
                        .as_deref()
                        .is_some_and(|profile| outreach.messaged_row(profile).is_some())
                };
                let reach = reach_line(outreach.check(&entry.link), messaged, &palette);
                let draft = outreach.draft_status(&entry.link).map(|status| {
                    let (signal, word) = draft_state(status);
                    let word = if status == Outreach::Typed { "typed" } else { word };
                    ui::chip(signal, format!("note {word}"), &palette)
                });
                let marked = self.marked.contains(&entry.link);
                h_flex()
                    .gap_3()
                    .child(
                        div()
                            .flex_none()
                            .w(px(6.))
                            .children(marked.then(|| ui::square(palette.signal(Signal::Yours)))),
                    )
                    .child(
                        ui::score_landing(entry.score, 19., self.score_age(&entry.link))
                            .w(px(30.))
                            .text_color(tone),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(ui::serif(entry.title.clone()).truncate().text_color(tone))
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .gap(px(7.))
                                    .py(px(2.))
                                    .child(
                                        ui::caps(&entry.company)
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .truncate()
                                            .text_color(company_tone),
                                    )
                                    .child(ui::caps("on").flex_none().text_color(palette.faint))
                                    .child(ui::caps(entry.system()).flex_none().text_color(palette.muted)),
                            )
                            // While Maverick applies, the form's fields take the place of the date line.
                            .child(
                                match run.as_ref().filter(|run| run.step.is_running() || run.report.is_some()) {
                                    Some(run) => {
                                        let fields = run.report.as_ref().map_or(0, |report| report.outcomes.len());
                                        let age = self.stepped.since(&format!(
                                            "{} {} {fields}",
                                            run.address,
                                            run.step.word()
                                        ));
                                        div()
                                            .h(px(15.))
                                            .flex()
                                            .items_center()
                                            .child(progress::form_strip(run, age, cx))
                                            .into_any_element()
                                    }
                                    None => ui::caps(more.join(" · "))
                                        .truncate()
                                        .text_color(palette.faint)
                                        .into_any_element(),
                                },
                            )
                            .child(reach),
                    )
                    .children(draft)
                    .children(
                        entry
                            .apply_ready
                            .then(|| ui::chip(Signal::Yours, "apply-ready", &palette)),
                    )
                    .child(sponsorship_chip(entry.sponsorship, &palette))
                    .children(match (&run, entry.decision) {
                        (_, Some(Decision::Approved)) if self.section == Section::Errors => self
                            .failures
                            .get(&entry.link)
                            .map(|(failure, _)| ui::chip(Signal::Failed, failure.label(), &palette)),
                        // The open button says it is the user's turn.
                        (Some(run), Some(Decision::Approved)) => {
                            (!matches!(run.step, Step::NeedsYou(_))).then(|| step_chip(&run.step, &palette))
                        }
                        (_, decision) => decision.map(|decision| decision_chip(decision, &palette)),
                    })
                    .children(
                        run.as_ref()
                            .filter(|_| entry.decision == Some(Decision::Approved))
                            .and_then(|run| tab_button(run, ix, &palette, cx)),
                    )
            }
            Section::Submitted => {
                let sent = self.submitted.get(ix.row)?;
                let tone = if selected {
                    palette.ink
                } else {
                    palette.ink.opacity(0.9)
                };
                h_flex()
                    .gap_3()
                    .child(
                        ui::caps(sent.applied_on.strftime("%b %-d").to_string())
                            .w(px(58.))
                            .text_color(palette.muted),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                ui::serif(sent.role.clone().unwrap_or_else(|| "(no company in the sheet)".into()))
                                    .truncate()
                                    .text_color(tone),
                            )
                            .child(
                                ui::caps(sent.link.as_deref().map(host_of).unwrap_or_default())
                                    .truncate()
                                    .text_color(palette.faint),
                            ),
                    )
                    .children(
                        (sent.status == ApplicationStatus::Rejected)
                            .then(|| ui::chip(Signal::Failed, "rejected", &palette)),
                    )
            }
        };
        Some(ui::row(board_row_id(ix.row), selected, row, &palette))
    }

    fn render_empty(&mut self, _: &mut Window, cx: &mut Context<ListState<Self>>) -> impl IntoElement {
        let searching = !self.search.is_empty();
        let message = match self.section {
            Section::Pending if searching && !self.filtered_out.is_empty() => "No posting matches the search.",
            Section::Pending if !self.filtered_out.is_empty() => "The company filter hides every posting.",
            Section::Pending => "Nothing waits on a decision. New postings arrive with the hourly check.",
            Section::Queue if searching && !self.filtered_out.is_empty() => {
                "No posting in the queue matches the search."
            }
            Section::NeedsYou if searching => "No posting matches the search.",
            Section::NeedsYou => "No applications need your input or review.",
            Section::Queue => "The queue is empty. Add to queue sets a posting aside for Run queue.",
            Section::Errors if self.failure_filter.is_some() => "No posting failed this way.",
            Section::Errors => "Maverick applied to every posting you approved, or is still at it.",
            Section::Submitted if searching && !self.submitted_out.is_empty() => "No application matches the search.",
            Section::Submitted => "No applications are recorded yet.",
        };
        ui::serif(message).p_4().text_color(Palette::of(cx).muted)
    }

    fn set_selected_index(&mut self, ix: Option<IndexPath>, _: &mut Window, cx: &mut Context<ListState<Self>>) {
        self.selected = ix;
        cx.notify();
    }

    /// Command-click marks or unmarks a posting.
    fn confirm(&mut self, secondary: bool, _: &mut Window, cx: &mut Context<ListState<Self>>) {
        if secondary {
            self.toggle_mark();
            cx.notify();
        }
    }
}

/// What adding a pasted job is doing.
enum Adding {
    Working,
    /// What it came to.
    Said(Signal, String),
}

pub struct Board {
    browser: Entity<Browser>,
    outreach: Entity<OutreachView>,
    database: Option<PathBuf>,
    list: Entity<ListState<Rows>>,
    order: Order,
    submitted_order: SubmittedOrder,
    filter: CompanyFilter,
    /// The search box over both lists.
    search: Entity<InputState>,
    /// The box a job's link is pasted into to add it.
    adder: Entity<InputState>,
    /// What adding a pasted job is doing, or what it came to.
    adding: Option<Adding>,
    /// Where the hidden companies are saved.
    filter_file: Option<PathBuf>,
    /// Each set of decisions made in this run, newest last, with the decision each replaced.
    made: Vec<Vec<(String, Option<Decision>)>>,
    /// Why the last decision could not be saved.
    problem: Option<String>,
    focus: FocusHandle,
    /// How many of the applications sent in this run the board has moved to Submitted.
    moved: usize,
    /// The address last copied, so its button can say so.
    copied: Option<String>,
    resumes: Entity<Library>,
    /// Parsed JD breakdowns (Requirements and The Work) by posting link.
    breakdowns: HashMap<String, Breakdown>,
    /// Posting links whose Requirements section is currently collapsed.
    collapsed_requirements: HashSet<String>,
    /// Posting links whose The Work section is currently collapsed.
    collapsed_work: HashSet<String>,
    /// Posting links currently running an on-demand JD breakdown.
    analyzing_jd: HashSet<String>,
    /// Why an on-demand JD breakdown failed, by posting link.
    analyze_error: HashMap<String, String>,
    /// When the posting in the pane came on show, so its fit figure grows once.
    grown: figure::Shown,
    _subscriptions: Vec<Subscription>,
}

impl Board {
    pub fn new(
        browser: Entity<Browser>,
        outreach: Entity<OutreachView>,
        data: BoardData,
        database: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let rows = Rows {
            browser: browser.clone(),
            outreach: outreach.clone(),
            section: Section::Pending,
            entries: Vec::new(),
            filtered_out: Vec::new(),
            submitted: Vec::new(),
            submitted_out: Vec::new(),
            search: Search::default(),
            selected: None,
            marked: BTreeSet::new(),
            active: HashMap::new(),
            failures: HashMap::new(),
            failure_filter: None,
            scored: HashMap::new(),
            stepped: motion::Seen::default(),
        };
        let list = cx.new(|cx| ListState::new(rows, window, cx));
        let resumes = Library::shared(database.clone(), cx);
        let search = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Search: amazon, apple")
                .clean_on_escape()
        });
        let adder = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Paste a job link to add it")
                .clean_on_escape()
        });
        let _subscriptions = vec![
            cx.subscribe_in(&adder, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.add_job(window, cx);
                }
            }),
            cx.subscribe_in(
                &search,
                window,
                |this, input, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => {
                        let text = input.read(cx).value();
                        this.set_search(Search::new(&text), window, cx);
                    }
                    // Enter hands the keys back to the list, so a and s decide the postings found.
                    InputEvent::PressEnter { .. } => this.focus(window, cx),
                    _ => {}
                },
            ),
            cx.subscribe(&list, |_, _, _: &ListEvent, cx| cx.notify()),
            cx.observe_in(&browser, window, |this, _, window, cx| {
                this.move_applied(window, cx);
                this.follow_runs(window, cx);
                this.auto_approve(window, cx);
            }),
            cx.observe(&resumes, |_, _, cx| cx.notify()),
            // A check or a draft changes what the cards say about outreach.
            cx.observe(&outreach, |this, _, cx| {
                this.list.update(cx, |_, cx| cx.notify());
                cx.notify();
            }),
        ];
        let filter_file = database
            .as_ref()
            .and_then(|database| Some(database.parent()?.join("company-filter.json")));
        let mut board = Self {
            resumes,
            filter: CompanyFilter::load(filter_file.as_deref()),
            search,
            adder,
            adding: None,
            filter_file,
            browser,
            outreach,
            database,
            list,
            order: Order::TopScore,
            submitted_order: SubmittedOrder::Latest,
            made: Vec::new(),
            problem: None,
            focus: cx.focus_handle(),
            moved: 0,
            copied: None,
            breakdowns: HashMap::new(),
            collapsed_requirements: HashSet::new(),
            collapsed_work: HashSet::new(),
            analyzing_jd: HashSet::new(),
            analyze_error: HashMap::new(),
            grown: figure::Shown::default(),
            _subscriptions,
        };
        board.replace(data, window, cx);
        board.follow_runs(window, cx);
        board
    }

    fn reload_breakdowns(&mut self) {
        let loaded = self
            .database
            .as_deref()
            .filter(|path| path.is_file())
            .and_then(|path| Store::open(path).ok())
            .and_then(|store| store.breakdowns().ok());
        if let Some(breakdowns) = loaded {
            self.breakdowns = breakdowns;
        }
    }

    fn toggle_requirements(&mut self, link: String, cx: &mut Context<Self>) {
        if !self.collapsed_requirements.remove(&link) {
            self.collapsed_requirements.insert(link);
        }
        cx.notify();
    }

    fn toggle_work(&mut self, link: String, cx: &mut Context<Self>) {
        if !self.collapsed_work.remove(&link) {
            self.collapsed_work.insert(link);
        }
        cx.notify();
    }

    fn analyze_jd(&mut self, entry: Entry, cx: &mut Context<Self>) {
        let Some(database) = self.database.clone() else {
            return;
        };
        let Some(answers) = self.browser.read(cx).answers_file() else {
            self.analyze_error
                .insert(entry.link, "No answers file is configured.".to_owned());
            cx.notify();
            return;
        };
        let profile = match Profile::load(&answers) {
            Ok(profile) => profile,
            Err(error) => {
                self.analyze_error
                    .insert(entry.link, format!("Could not load your resume profile: {error}"));
                cx.notify();
                return;
            }
        };
        if !self.analyzing_jd.insert(entry.link.clone()) {
            return;
        }
        self.analyze_error.remove(&entry.link);
        cx.notify();
        let link = entry.link.clone();
        let company = entry.company.clone();
        let title = entry.title.clone();
        let address = entry.address.clone();
        let location = entry.location.clone();
        let background = self.browser.read(cx).background();
        cx.spawn(async move |this, cx| {
            let result = background
                .spawn(async move {
                    score::analyze_posting(
                        &database,
                        &link,
                        &company,
                        &title,
                        &address,
                        location.as_deref(),
                        &profile,
                    )
                    .await
                })
                .await
                .unwrap_or_else(|error| Err(format!("the JD analysis task failed: {error}")));
            let _ = this.update(cx, |this, cx| {
                this.analyzing_jd.remove(&entry.link);
                match result {
                    Ok(breakdown) => {
                        this.breakdowns.insert(entry.link.clone(), breakdown);
                        this.collapsed_requirements.remove(&entry.link);
                        this.collapsed_work.remove(&entry.link);
                    }
                    Err(error) => {
                        this.analyze_error.insert(entry.link.clone(), error);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The posting's requirements as a flower, once its job description is parsed. While it is
    /// being parsed, only the core shows. The hue is the posting's state: orange while it waits on
    /// the user, pink when Maverick could not apply, and ink once the user decided.
    fn fit_figure(&self, entry: &Entry, failed: bool, cx: &App) -> Option<AnyElement> {
        let breakdown = self.breakdowns.get(&entry.link);
        let petals = breakdown.map(figure::petals).unwrap_or_default();
        let reading = self.analyzing_jd.contains(&entry.link);
        if petals.is_empty() && !reading {
            return None;
        }
        let says = match breakdown {
            Some(breakdown) if !petals.is_empty() => {
                let gaps = match breakdown.missing_minimum() {
                    0 => "no gaps".to_owned(),
                    1 => "1 gap".to_owned(),
                    gaps => format!("{gaps} gaps"),
                };
                format!(
                    "Fit: {} minimum, {} preferred, {gaps}",
                    breakdown.minimum().count(),
                    breakdown.preferred().count()
                )
            }
            _ => "Reading the job description".to_owned(),
        };
        let hue = match entry.decision {
            _ if failed => Some(Signal::Failed),
            None => Some(Signal::Yours),
            Some(_) => None,
        };
        // A posting whose requirements just came in grows its petals, like one just selected.
        let grown = self.grown.since(&format!("{} {}", entry.link, petals.len()));
        Some(
            div()
                .id("fit-figure")
                .test_support()
                .role(gpui_kit::Role::Label)
                .aria_label(says)
                .flex_none()
                .child(figure::flower(petals, hue, grown, reading, cx))
                .into_any_element(),
        )
    }

    /// Shows what the database holds now, keeping the section and the orders.
    pub fn replace(&mut self, data: BoardData, window: &mut Window, cx: &mut Context<Self>) {
        self.reload_breakdowns();
        let (order, submitted_order) = (self.order, self.submitted_order);
        let filter = self.filter.clone();
        let reachable = self.outreach.read(cx).reachable();
        self.list.update(cx, |list, cx| {
            let kept = list.delegate().selected_link();
            let rows = list.delegate_mut();
            rows.note_new_scores(&data.entries);
            rows.entries = data.entries;
            rows.filtered_out.clear();
            rows.failures = data.failures;
            rows.submitted = data.applications;
            rows.submitted_out.clear();
            rows.refilter(&filter);
            sort(&mut rows.entries, order, &reachable, Timestamp::now());
            sort_submitted(&mut rows.submitted, submitted_order);
            select_link(list, kept.as_deref(), 0, window, cx);
        });
        self.auto_approve(window, cx);
        cx.notify();
    }

    /// How many postings wait on a decision, those the company filter keeps out included.
    pub fn pending(&self, cx: &App) -> usize {
        let rows = self.list.read(cx).delegate();
        rows.all().filter(|entry| entry.decision.is_none()).count()
    }

    pub fn section_count(&self, section: Section, cx: &App) -> usize {
        self.list.read(cx).delegate().count(section)
    }

    pub fn application_dates<'a>(&self, cx: &'a App) -> impl Iterator<Item = jiff::civil::Date> + 'a {
        let rows = self.list.read(cx).delegate();
        rows.submitted
            .iter()
            .chain(&rows.submitted_out)
            .map(|app| app.applied_on)
    }

    pub fn open_section(&mut self, section: Section, window: &mut Window, cx: &mut Context<Self>) {
        self.search.update(cx, |input, cx| input.set_value("", window, cx));
        self.list.update(cx, |list, _| {
            let rows = list.delegate_mut();
            rows.search = Search::default();
            rows.failure_filter = None;
        });
        self.show(section, window, cx);
    }

    /// The selected posting, when the pending list shows.
    pub fn selected_entry<'a>(&self, cx: &'a App) -> Option<&'a Entry> {
        self.list.read(cx).delegate().selected_entry()
    }

    /// The best pending postings, without the one at `except`.
    pub fn best<'a>(&self, count: usize, except: Option<&str>, cx: &'a App) -> Vec<&'a Entry> {
        let mut pending: Vec<&Entry> = self
            .list
            .read(cx)
            .delegate()
            .all()
            .filter(|entry| entry.decision.is_none() && Some(entry.address.as_str()) != except)
            .collect();
        pending.sort_by_key(|entry| std::cmp::Reverse(entry.score));
        pending.truncate(count);
        pending
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        self.list.update(cx, |list, cx| list.focus(window, cx));
    }

    fn show(&mut self, section: Section, window: &mut Window, cx: &mut Context<Self>) {
        let (order, filter) = (self.order, self.filter.clone());
        let reachable = self.outreach.read(cx).reachable();
        self.list.update(cx, |list, cx| {
            let rows = list.delegate_mut();
            rows.section = section;
            rows.refilter(&filter);
            sort(&mut rows.entries, order, &reachable, Timestamp::now());
            select_row(list, 0, window, cx);
        });
        self.focus(window, cx);
        cx.notify();
    }

    /// Shows the errors of one kind, or all of them with `None`.
    fn filter_failures(&mut self, failure: Option<Failure>, window: &mut Window, cx: &mut Context<Self>) {
        self.list
            .update(cx, |list, _| list.delegate_mut().failure_filter = failure);
        self.regroup(window, cx);
    }

    fn set_order(&mut self, order: Order, window: &mut Window, cx: &mut Context<Self>) {
        self.order = order;
        let reachable = self.outreach.read(cx).reachable();
        self.list.update(cx, |list, cx| {
            sort(&mut list.delegate_mut().entries, order, &reachable, Timestamp::now());
            select_row(list, 0, window, cx);
        });
        cx.notify();
    }

    fn set_submitted_order(&mut self, order: SubmittedOrder, window: &mut Window, cx: &mut Context<Self>) {
        self.submitted_order = order;
        self.list.update(cx, |list, cx| {
            sort_submitted(&mut list.delegate_mut().submitted, order);
            select_row(list, 0, window, cx);
        });
        cx.notify();
    }

    /// Shows the postings `filter` lets through, keeping the selection at `row`, and saves the hidden companies.
    fn set_filter(&mut self, filter: CompanyFilter, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        if filter.hidden != self.filter.hidden
            && let Some(file) = &self.filter_file
        {
            self.problem = filter
                .save(file)
                .err()
                .map(|error| format!("The hidden companies were not saved: {error}"));
        }
        self.filter = filter;
        let (order, filter) = (self.order, self.filter.clone());
        let reachable = self.outreach.read(cx).reachable();
        self.list.update(cx, |list, cx| {
            let rows = list.delegate_mut();
            rows.refilter(&filter);
            sort(&mut rows.entries, order, &reachable, Timestamp::now());
            select_row(list, row, window, cx);
        });
        cx.notify();
    }

    /// Shows the postings and applications `search` finds, in the section on screen.
    fn set_search(&mut self, search: Search, window: &mut Window, cx: &mut Context<Self>) {
        let (order, submitted_order, filter) = (self.order, self.submitted_order, self.filter.clone());
        let reachable = self.outreach.read(cx).reachable();
        self.list.update(cx, |list, cx| {
            let rows = list.delegate_mut();
            rows.search = search;
            rows.refilter(&filter);
            sort(&mut rows.entries, order, &reachable, Timestamp::now());
            sort_submitted(&mut rows.submitted, submitted_order);
            select_row(list, 0, window, cx);
        });
        cx.notify();
    }

    /// Reads the lists again from the database, as after a job was added somewhere else.
    pub fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let lists = crate::schedule::stored_lists(self.database.as_deref());
        self.replace(lists.board, window, cx);
    }

    /// Adds the job whose link is in the add box: Maverick reads and scores it off the main
    /// thread, then selects it, so Approve applies to it like any other posting.
    fn add_job(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.adding, Some(Adding::Working)) {
            return;
        }
        let pasted = self.adder.read(cx).value().to_string();
        if let Err(why) = paste::pasted_job_link(&pasted) {
            self.adding = Some(Adding::Said(Signal::Failed, why));
            cx.notify();
            return;
        }
        let Some(database) = self.database.clone() else {
            self.adding = Some(Adding::Said(
                Signal::Failed,
                "This system has no application data directory.".into(),
            ));
            cx.notify();
            return;
        };
        let answers = self.browser.read(cx).answers_file();
        self.adding = Some(Adding::Working);
        cx.notify();
        let done = self.browser.read(cx).background().spawn(async move {
            let profile = answers.and_then(|answers| Profile::load_optional(&answers).ok().flatten());
            let added = paste::add_job(&database, profile.as_ref(), &pasted).await?;
            let lists = tokio::task::spawn_blocking(move || crate::schedule::stored_lists(Some(&database)))
                .await
                .map_err(|stopped| stopped.to_string())?;
            Ok::<_, String>((added, lists.board))
        });
        cx.spawn_in(window, async move |this, cx| {
            let outcome = done.await.unwrap_or_else(|stopped| Err(stopped.to_string()));
            this.update_in(cx, |this, window, cx| {
                this.adding = Some(match outcome {
                    Ok((added, data)) => {
                        this.adder.update(cx, |input, cx| input.set_value("", window, cx));
                        this.replace(data, window, cx);
                        let (posting, new) = match added {
                            Added::New(posting) => (posting, true),
                            Added::Known(posting) => (posting, false),
                        };
                        let role = format!("{} at {}", posting.title, posting.company);
                        let said = if posting.stage == Stage::Applied {
                            format!("You already applied to {role}.")
                        } else if !this.select_posting(&address_of(&posting), window, cx) {
                            format!("Maverick has {role}, but the Jobs tab does not list it.")
                        } else if new {
                            format!("Added {role}. Approve it to apply.")
                        } else {
                            format!("Maverick already had {role}; it is selected.")
                        };
                        Adding::Said(Signal::Done, said)
                    }
                    Err(why) => Adding::Said(Signal::Failed, why),
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Shows the list that holds the posting at `address` and selects it, with the search and the
    /// company filter set aside. False when the board does not list it.
    pub fn select_posting(&mut self, address: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.search.update(cx, |search, cx| search.set_value("", window, cx));
        let (order, filter) = (self.order, CompanyFilter::default());
        let reachable = self.outreach.read(cx).reachable();
        let shown = self.list.update(cx, |list, cx| {
            let rows = list.delegate_mut();
            let Some(section) = rows
                .all()
                .find(|entry| entry.address == address)
                .map(|entry| rows.section_of(entry))
            else {
                return false;
            };
            rows.section = section;
            rows.search = Search::default();
            rows.refilter(&filter);
            sort(&mut rows.entries, order, &reachable, Timestamp::now());
            let row = rows.entries.iter().position(|entry| entry.address == address);
            select_row(list, row.unwrap_or(0), window, cx);
            row.is_some()
        });
        cx.notify();
        shown
    }

    fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search.update(cx, |search, cx| search.focus(window, cx));
    }

    /// Keeps the selected posting's company out of the list. The selection lands on the next posting.
    fn hide_company(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let list = self.list.read(cx);
        let row = list.selected_index().map_or(0, |ix| ix.row);
        let Some(company) = list.delegate().selected_entry().map(|entry| entry.company.clone()) else {
            return;
        };
        let mut filter = self.filter.clone();
        filter.only = None;
        filter.hidden.insert(company);
        self.set_filter(filter, row, window, cx);
    }

    /// Shows only the selected posting's company.
    fn only_company(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(company) = self.selected_entry(cx).map(|entry| entry.company.clone()) else {
            return;
        };
        let filter = CompanyFilter {
            only: Some(company),
            ..self.filter.clone()
        };
        self.set_filter(filter, 0, window, cx);
    }

    /// Decides the marked postings, or the selected one when none is marked. The selection stays
    /// in place, so it lands on the next pending one.
    pub fn decide(&mut self, decision: Decision, window: &mut Window, cx: &mut Context<Self>) {
        let links = self.list.update(cx, |list, _| {
            let rows = list.delegate_mut();
            let mut links: Vec<String> = std::mem::take(&mut rows.marked).into_iter().collect();
            if links.is_empty() {
                links.extend(rows.selected_entry().map(|entry| entry.link.clone()));
            }
            links
        });
        self.decide_links(&links, decision, window, cx);
    }

    /// Approves every posting in the queue, as one set of decisions that undo takes back together.
    fn run_queue(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let links: Vec<String> = self
            .list
            .read(cx)
            .delegate()
            .all()
            .filter(|entry| entry.decision == Some(Decision::Queued))
            .map(|entry| entry.link.clone())
            .collect();
        self.decide_links(&links, Decision::Approved, window, cx);
    }

    /// The pending postings Auto-apply covers, new ones and then the backlog, each the best first.
    /// Both are empty while Auto-apply is off. A posting anyone decided before, even one taken
    /// back with undo, stays with the user.
    fn auto_apply_covers<'a>(&self, cx: &'a App) -> (Vec<&'a Entry>, Vec<&'a Entry>) {
        let Some((database, since)) = self
            .database
            .as_deref()
            .and_then(|database| Some((database, auto::on_since(database)?)))
        else {
            return Default::default();
        };
        let browser = self.browser.read(cx);
        let decided = browser.decided_before();
        let scope = auto::Scope::load(database);
        let mut covered: Vec<&Entry> = self
            .list
            .read(cx)
            .delegate()
            .all()
            .filter(|entry| {
                entry.decision.is_none()
                    && entry.score.is_some_and(|score| score >= scope.min_score)
                    && !entry.is_blocked()
                    && scope.covers(&entry.address, &entry.company)
                    && System::of(&entry.address).is_some()
                    && !self.filter.hides(&entry.company)
                    && browser.queue().get(&entry.address).is_none()
                    && !decided.contains(entry.address.as_str())
            })
            .collect();
        covered.sort_by_key(|entry| std::cmp::Reverse(entry.score));
        covered.into_iter().partition(|entry| entry.found_at >= since)
    }

    /// With Auto-apply on, approves the postings it covers, as many as can start right away: new
    /// ones first, then the backlog when the user started on it. The rest stay in Pending until a
    /// form is done, so nothing is lost when Maverick quits.
    fn auto_approve(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let room = self.browser.read(cx).room();
        if room == 0 {
            return;
        }
        let (mut covered, backlog) = self.auto_apply_covers(cx);
        if self.database.as_deref().is_some_and(auto::on_backlog) {
            covered.extend(backlog);
        }
        let links: Vec<String> = covered.iter().take(room).map(|entry| entry.link.clone()).collect();
        if links.is_empty() {
            return;
        }
        self.list.update(cx, |list, _| {
            let rows = list.delegate_mut();
            for entry in rows.entries.iter_mut().chain(&mut rows.filtered_out) {
                if links.contains(&entry.link) {
                    entry.decision = Some(Decision::Approved);
                }
            }
        });
        let saves = links
            .iter()
            .map(|link| (link.clone(), Some(Decision::Approved)))
            .collect();
        self.save(saves, cx);
        for link in &links {
            self.log_decision(link, "Auto-apply approved it.", cx);
            self.sync_queue(link, Some(Decision::Approved), cx);
        }
        self.follow_runs(window, cx);
        self.regroup(window, cx);
    }

    /// Starts applying to the backlog, or stops before the next posting in it.
    fn switch_backlog(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(database) = self.database.as_deref() else {
            return;
        };
        if let Err(error) = auto::set_on_backlog(database, on) {
            self.problem = Some(format!("Could not save the backlog choice: {error}"));
        }
        self.auto_approve(window, cx);
        cx.notify();
    }

    /// Records that the user submitted the selected posting's application themselves.
    fn mark_submitted(&mut self, cx: &mut Context<Self>) {
        let Some(entry) = self.selected_entry(cx).cloned() else {
            return;
        };
        let run = self
            .browser
            .read(cx)
            .queue()
            .get(&entry.address)
            .map(|run| run.step.clone());
        if !can_mark_submitted(run.as_ref()) {
            return;
        }
        // The posting leaves the queue first, so it cannot start, or submit, while the record is saved.
        self.browser.update(cx, |browser, cx| {
            browser.withdraw(&entry.address, cx);
            browser.mark_submitted(entry.role(), entry.address)
        });
    }

    fn decide_links(&mut self, links: &[String], decision: Decision, window: &mut Window, cx: &mut Context<Self>) {
        let order = self.order;
        let reachable = self.outreach.read(cx).reachable();
        let decided = self.list.update(cx, |list, cx| {
            let row = list.selected_index().map_or(0, |ix| ix.row);
            let rows = list.delegate_mut();
            let mut made = Vec::new();
            for entry in rows.entries.iter_mut().chain(&mut rows.filtered_out) {
                if links.contains(&entry.link) {
                    made.push((entry.link.clone(), entry.decision.replace(decision)));
                }
            }
            sort(&mut rows.entries, order, &reachable, Timestamp::now());
            select_row(list, row, window, cx);
            made
        });
        if !decided.is_empty() {
            let saves = decided.iter().map(|(link, _)| (link.clone(), Some(decision))).collect();
            self.save(saves, cx);
            for (link, before) in &decided {
                let what = match (before, decision) {
                    (Some(Decision::Queued), Decision::Approved) => "You ran the queue, which approved it.",
                    (_, Decision::Approved) => "You approved it.",
                    (_, Decision::Queued) => "You added it to the queue.",
                    (_, Decision::Skipped) => "You skipped it.",
                };
                self.log_decision(link, what, cx);
                // A new decision, another try included, sets the last failure aside.
                self.set_failure(link, None, cx);
                self.sync_queue(link, Some(decision), cx);
            }
            self.made.push(decided);
        }
        self.follow_runs(window, cx);
        cx.notify();
    }

    /// Keeps the lists in step with the apply queue: a posting moves to the queue while Maverick
    /// works on it, and to Errors when Maverick could not apply to it.
    fn follow_runs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (active, failed) = {
            let runs = self.browser.read(cx).queue().runs();
            let active = runs
                .iter()
                .filter(|run| !matches!(run.step, Step::Failed(..) | Step::Applied))
                .map(|run| {
                    let section = match run.step {
                        Step::NeedsYou(_) | Step::Ready => Section::NeedsYou,
                        _ => Section::Queue,
                    };
                    (run.address.clone(), section)
                })
                .collect::<HashMap<_, _>>();
            let failed = runs
                .iter()
                .filter_map(|run| match &run.step {
                    Step::Failed(failure, why) => Some((run.address.clone(), *failure, why.clone())),
                    _ => None,
                })
                .collect::<Vec<_>>();
            (active, failed)
        };
        let rows = self.list.read(cx).delegate();
        let news: Vec<(String, (Failure, String))> = failed
            .into_iter()
            .filter_map(|(address, failure, why)| {
                let entry = rows
                    .all()
                    .find(|entry| entry.address == address && entry.decision == Some(Decision::Approved))?;
                let said = (failure, why);
                (rows.failures.get(&entry.link) != Some(&said)).then(|| (entry.link.clone(), said))
            })
            .collect();
        let moved = rows.active != active || !news.is_empty();
        self.list.update(cx, |list, _| list.delegate_mut().active = active);
        for (link, said) in news {
            self.set_failure(&link, Some(said), cx);
        }
        if moved {
            self.regroup(window, cx);
        }
    }

    /// Sorts the postings into the lists again. The selected posting stays selected, and when it
    /// left the list the selection keeps its place.
    fn regroup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (order, filter) = (self.order, self.filter.clone());
        let reachable = self.outreach.read(cx).reachable();
        self.list.update(cx, |list, cx| {
            let row = list.selected_index().map_or(0, |ix| ix.row);
            let kept = list.delegate().selected_link();
            let rows = list.delegate_mut();
            rows.refilter(&filter);
            sort(&mut rows.entries, order, &reachable, Timestamp::now());
            select_link(list, kept.as_deref(), row, window, cx);
        });
        cx.notify();
    }

    /// Records why Maverick could not apply to the posting at `link`, or clears it with `None`.
    fn set_failure(&mut self, link: &str, failure: Option<(Failure, String)>, cx: &mut Context<Self>) {
        let changed = self.list.update(cx, |list, _| {
            let failures = &mut list.delegate_mut().failures;
            match &failure {
                Some(said) => failures.insert(link.to_owned(), said.clone()).as_ref() != Some(said),
                None => failures.remove(link).is_some(),
            }
        });
        if !changed {
            return;
        }
        let (database, link) = (self.database.clone(), link.to_owned());
        let saved = self.browser.read(cx).background().spawn_blocking(move || {
            let database = database.ok_or("this system has no application data directory")?;
            let mut store = Store::open(&database).map_err(|error| error.to_string())?;
            match failure {
                Some((failure, detail)) => store.record_failure(&link, failure, &detail),
                None => store.clear_failure(&link),
            }
            .map_err(|error| error.to_string())
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Err(reason)) = saved.await {
                this.update(cx, |this, cx| {
                    this.problem = Some(format!("The error was not saved: {reason}"));
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    /// Marks the selected posting, or unmarks it, and moves to the next one.
    fn toggle_mark(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.list.update(cx, |list, cx| {
            let row = list.selected_index().map_or(0, |ix| ix.row);
            list.delegate_mut().toggle_mark();
            select_row(list, row + 1, window, cx);
        });
        cx.notify();
    }

    /// Marks every posting the list shows that waits on a decision.
    fn mark_all(&mut self, cx: &mut Context<Self>) {
        self.list.update(cx, |list, cx| {
            let rows = list.delegate_mut();
            let pending: Vec<String> = rows
                .entries
                .iter()
                .filter(|entry| entry.decision.is_none())
                .map(|entry| entry.link.clone())
                .collect();
            rows.marked.extend(pending);
            cx.notify();
        });
        cx.notify();
    }

    fn clear_marks(&mut self, cx: &mut Context<Self>) {
        self.list.update(cx, |list, cx| {
            list.delegate_mut().marked.clear();
            cx.notify();
        });
        cx.notify();
    }

    fn marked(&self, cx: &App) -> usize {
        self.list.read(cx).delegate().marked.len()
    }

    /// Starts filling an approved posting Maverick can fill, and takes any other out while it waits.
    /// A posting on a site Maverick cannot fill opens nothing: the user applies there themselves.
    fn sync_queue(&mut self, link: &str, decision: Option<Decision>, cx: &mut Context<Self>) {
        let rows = self.list.read(cx).delegate();
        let Some(entry) = rows.all().find(|entry| entry.link == link) else {
            return;
        };
        let (role, address, company) = (entry.role(), entry.address.clone(), entry.company.clone());
        let fillable = System::of(&address).is_some();
        if decision == Some(Decision::Approved) && !fillable {
            let platform = Platform::of(&address).name();
            let said = format!("Maverick cannot fill {platform} forms yet. Apply on the site, then mark it submitted.");
            self.set_failure(link, Some((Failure::Unfillable, said.clone())), cx);
            let entry = Activity::now(&address, &role, ActivityKind::Failed, said);
            self.browser.update(cx, |browser, cx| browser.log(entry, cx));
        }
        self.browser.update(cx, |browser, cx| match decision {
            Some(Decision::Approved) if fillable => browser.enqueue(role, address, &company, cx),
            Some(Decision::Skipped) => browser.skip_application(&address, cx),
            _ => browser.withdraw(&address, cx),
        });
    }

    /// Everything the activity log holds for the posting at `address`, the oldest first, or
    /// nothing when it holds none.
    fn activity_section(&self, address: &str, palette: &Palette, cx: &App) -> Option<AnyElement> {
        let entries: Vec<&Activity> = self
            .browser
            .read(cx)
            .activity()
            .iter()
            .rev()
            .filter(|entry| entry.address == address)
            .collect();
        (!entries.is_empty()).then(|| {
            v_flex()
                .id("posting-activity")
                .test_support()
                .pb(px(14.))
                .child(
                    ui::caps("activity")
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .pb(px(8.))
                        .text_color(palette.muted),
                )
                .child(crate::activity::timeline(entries, None, palette))
                .into_any_element()
        })
    }

    /// The resumes to pick from for the posting, with the one its application sends marked.
    fn resume_section(&self, entry: &Entry, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let library = self.resumes.read(cx);
        let resumes = library.resumes().to_vec();
        let heading = ui::caps("resume")
            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
            .text_color(palette.muted);
        let section = v_flex()
            .id("posting-resume")
            .test_support()
            .gap(px(8.))
            .pb(px(14.))
            .mb(px(14.))
            .border_b_1()
            .border_color(palette.line);
        let Some(chosen) = resumes::pick(&resumes, library.picked(&entry.address), entry.variant.as_deref()) else {
            return section
                .child(heading)
                .child(
                    ui::serif("Add your resumes in Settings to pick one here.")
                        .text_size(px(13.5))
                        .text_color(palette.muted),
                )
                .into_any_element();
        };
        let (sent_id, reason) = (chosen.resume.id, chosen.reason);
        let why = match reason {
            Reason::Picked => "picked by you".to_owned(),
            Reason::Variant => format!("for {}", entry.variant.clone().unwrap_or_default()),
            Reason::Default => "default".to_owned(),
        };
        let chips = resumes.iter().enumerate().map(|(index, resume)| {
            let sent = resume.id == sent_id;
            let color = if resume.is_missing() {
                palette.signal(Signal::Failed)
            } else if sent {
                palette.ink
            } else {
                palette.muted
            };
            let face = ui::boxed(&resume.name, color).py(px(3.));
            let face = if sent {
                face.font_weight(gpui_kit::FontWeight::SEMIBOLD).bg(palette.accent)
            } else {
                let accent = palette.accent;
                face.hover(move |face| face.bg(accent))
            };
            // The picked resume, clicked again, goes back to the one Maverick would choose.
            let (pick, name) = if sent && reason == Reason::Picked {
                (None, format!("Stop picking {}", resume.name))
            } else {
                (Some(resume.id), format!("Send {}", resume.name))
            };
            let (address, link, resume_name) = (entry.address.clone(), entry.link.clone(), resume.name.clone());
            ui::button(("resume-pick", index), name, face)
                .tip(if pick.is_none() {
                    "Let Maverick choose the resume again."
                } else {
                    "Send this resume with the application."
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Err(problem) = this.resumes.update(cx, |library, cx| library.pick(&address, pick, cx)) {
                        this.problem = Some(problem);
                        cx.notify();
                        return;
                    }
                    let what = match pick {
                        Some(_) => format!("Picked the resume {resume_name}"),
                        None => "Let Maverick choose the resume".to_owned(),
                    };
                    this.log_decision(&link, &what, cx);
                }))
        });
        section
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(heading)
                    .child(ui::caps(why).text_color(palette.faint)),
            )
            .child(h_flex().gap(px(4.)).flex_wrap().children(chips))
            .children(profile_resume_note(&entry.address).map(|note| {
                ui::serif(note)
                    .text_size(px(13.5))
                    .text_color(palette.signal(Signal::Yours))
            }))
            .into_any_element()
    }

    /// Adds what the user did with the posting at `link` to the activity log.
    fn log_decision(&mut self, link: &str, what: &str, cx: &mut Context<Self>) {
        let Some(entry) = self.list.read(cx).delegate().all().find(|entry| entry.link == link) else {
            return;
        };
        let entry = Activity::now(&entry.address, &entry.role(), ActivityKind::Decided, what);
        self.browser.update(cx, |browser, cx| browser.log(entry, cx));
    }

    /// Brings the selected posting's tab forward, when the queue opened one.
    fn finish_run(&mut self, cx: &mut Context<Self>) {
        if let Some(entry) = self.list.read(cx).delegate().selected_entry().cloned() {
            self.browser.update(cx, |browser, _| browser.finish(&entry.address));
        }
    }

    fn show_tab(&mut self, cx: &mut Context<Self>) {
        if let Some(entry) = self.list.read(cx).delegate().selected_entry().cloned() {
            self.browser
                .update(cx, |browser, cx| browser.show_run(&entry.address, cx));
        }
    }

    /// Moves each posting whose application went through to the Submitted list.
    fn move_applied(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let applied = self.browser.read(cx).applied();
        let new: Vec<_> = applied[self.moved.min(applied.len())..].to_vec();
        self.moved = applied.len();
        if new.is_empty() {
            cx.notify();
            return;
        }
        let (submitted_order, filter) = (self.submitted_order, self.filter.clone());
        self.list.update(cx, |list, cx| {
            let row = list.selected_index().map_or(0, |ix| ix.row);
            let kept = list.delegate().selected_link();
            let rows = list.delegate_mut();
            for sent in new {
                rows.entries.retain(|entry| entry.address != sent.address);
                rows.filtered_out.retain(|entry| entry.address != sent.address);
                rows.submitted
                    .push(Application::submitted_today(&sent.title, &sent.address));
            }
            rows.refilter(&filter);
            sort_submitted(&mut rows.submitted, submitted_order);
            select_link(list, kept.as_deref(), row, window, cx);
        });
        cx.notify();
    }

    /// Takes back the last set of decisions and selects its first posting again.
    pub fn undo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(batch) = self.made.pop() else {
            return;
        };
        self.list.update(cx, |list, _| {
            let rows = list.delegate_mut();
            for entry in rows.entries.iter_mut().chain(&mut rows.filtered_out) {
                if let Some((_, before)) = batch.iter().find(|(link, _)| *link == entry.link) {
                    entry.decision = *before;
                }
            }
        });
        self.save(batch.clone(), cx);
        for (link, before) in &batch {
            let what = match before {
                None => "You pressed undo, so it is back in Pending.",
                Some(Decision::Approved) => "You pressed undo, so it is approved again.",
                Some(Decision::Queued) => "You pressed undo, so it is back in the queue.",
                Some(Decision::Skipped) => "You pressed undo, so it is skipped again.",
            };
            self.log_decision(link, what, cx);
            self.set_failure(link, None, cx);
            self.sync_queue(link, *before, cx);
        }
        self.follow_runs(window, cx);
        // The list that holds the first posting taken back shows, with that posting selected.
        let (order, filter) = (self.order, self.filter.clone());
        let reachable = self.outreach.read(cx).reachable();
        self.list.update(cx, |list, cx| {
            let rows = list.delegate_mut();
            let first = batch.first().map(|(link, _)| link);
            let restored = rows
                .all()
                .find(|entry| Some(&entry.link) == first)
                .map(|entry| rows.section_of(entry));
            if let Some(section) = restored {
                rows.section = section;
            }
            rows.refilter(&filter);
            sort(&mut rows.entries, order, &reachable, Timestamp::now());
            let row = rows
                .entries
                .iter()
                .position(|entry| Some(&entry.link) == first)
                .unwrap_or(0);
            select_row(list, row, window, cx);
        });
        cx.notify();
    }

    /// Writes decisions to the database off the main thread. A failure shows on the board.
    fn save(&mut self, decisions: Vec<(String, Option<Decision>)>, cx: &mut Context<Self>) {
        let database = self.database.clone();
        let saved = self.browser.read(cx).background().spawn_blocking(move || {
            let database = database.ok_or("this system has no application data directory")?;
            let mut store = Store::open(&database).map_err(|error| error.to_string())?;
            for (link, decision) in decisions {
                store.decide(&link, decision).map_err(|error| error.to_string())?;
            }
            Ok::<_, String>(())
        });
        cx.spawn(async move |this, cx| {
            let problem = match saved.await {
                Ok(Ok(())) => None,
                Ok(Err(reason)) => Some(format!("The decision was not saved: {reason}")),
                Err(stopped) => Some(format!("The decision was not saved: {stopped}")),
            };
            this.update(cx, |this, cx| {
                this.problem = problem;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The address of the selected posting or application.
    fn selected_address(&self, cx: &App) -> Option<String> {
        let rows = self.list.read(cx).delegate();
        match rows.selected_entry() {
            Some(entry) => Some(entry.address.clone()),
            None => rows.selected_application()?.link.clone(),
        }
    }

    /// Opens the selected posting in the default browser.
    fn open_selected(&mut self, cx: &mut Context<Self>) {
        if let Some(address) = self.selected_address(cx) {
            cx.open_url(&address);
        }
    }

    fn copy_selected(&mut self, cx: &mut Context<Self>) {
        if let Some(address) = self.selected_address(cx) {
            cx.write_to_clipboard(ClipboardItem::new_string(address.clone()));
            self.copied = Some(address);
            cx.notify();
        }
    }

    /// The buttons that open and copy the posting's address, and the address itself, which opens it too.
    fn link_bar(&self, address: &str, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let copied = self.copied.as_deref() == Some(address);
        let ink = palette.ink;
        let shown = address
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_start_matches("www.")
            .to_owned();
        h_flex()
            .flex_none()
            .gap_3()
            .px_4()
            .pb(px(12.))
            .border_b_1()
            .border_color(palette.line)
            .child(
                ui::button(
                    "open-posting",
                    "Open posting",
                    ui::quiet_face("open posting ↗  o", palette),
                )
                .tip("Open the posting in your browser.")
                .on_click(cx.listener(|this, _, _, cx| this.open_selected(cx))),
            )
            .child(
                ui::button(
                    "copy-link",
                    "Copy link",
                    ui::quiet_face(if copied { "copied" } else { "copy link" }, palette),
                )
                .on_click(cx.listener(|this, _, _, cx| this.copy_selected(cx))),
            )
            .child(
                ui::button(
                    "posting-address",
                    "Posting address",
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family(ui::MONO)
                        .text_size(px(12.))
                        .truncate()
                        .text_color(palette.muted)
                        .hover(move |face| face.text_color(ink))
                        .child(SharedString::from(shown)),
                )
                .tip(SharedString::from(address.to_owned()))
                .on_click(cx.listener(|this, _, _, cx| this.open_selected(cx))),
            )
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Letters typed into a draft, the search or the add box are text, not decisions.
        let typing = self.search.read(cx).focus_handle(cx).is_focused(window)
            || self.adder.read(cx).focus_handle(cx).is_focused(window);
        if self.outreach.read(cx).is_editing() || typing {
            return;
        }
        let modifiers = event.keystroke.modifiers;
        match event.keystroke.key.as_str() {
            "z" if modifiers.platform => self.undo(window, cx),
            "f" if modifiers.platform => self.focus_search(window, cx),
            "a" if modifiers.platform => self.mark_all(cx),
            _ if modifiers.modified() => return,
            "escape" if self.marked(cx) > 0 => self.clear_marks(cx),
            "x" => self.toggle_mark(window, cx),
            "/" => self.focus_search(window, cx),
            "a" => self.decide(Decision::Approved, window, cx),
            "q" => self.decide(Decision::Queued, window, cx),
            "s" => self.decide(Decision::Skipped, window, cx),
            "m" => self.mark_submitted(cx),
            "f" => self.finish_run(cx),
            "o" => self.open_selected(cx),
            "h" => self.hide_company(window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    /// The board's controls: which list, its order, and undo.
    /// The box a job's link is pasted into, its add button, and what the last add came to.
    fn add_box(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let button = match self.adding {
            Some(Adding::Working) => ui::boxed("reading the job…", palette.signal(Signal::Model)).into_any_element(),
            _ => ui::button("add-job", "Add the job", ui::primary_face("add", None, palette))
                .on_click(cx.listener(|this, _, window, cx| this.add_job(window, cx)))
                .into_any_element(),
        };
        let said = match &self.adding {
            Some(Adding::Said(signal, text)) => Some((*signal, text.clone())),
            _ => None,
        };
        v_flex()
            .flex_none()
            .gap(px(6.))
            .px(px(10.))
            .py(px(8.))
            .border_b_1()
            .border_color(palette.line)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.adder)
                                .id("job-adder")
                                .aria_label("Paste a job link to add it")
                                .cleanable(true),
                        ),
                    )
                    .child(button),
            )
            .children(said.map(|(signal, text)| {
                h_flex()
                    .id("job-added")
                    .test_support()
                    .role(gpui_kit::Role::Label)
                    .aria_label(text.clone())
                    .items_start()
                    .gap(px(8.))
                    .child(ui::square(palette.signal(signal)).mt(px(5.)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.))
                            .text_color(palette.signal(signal))
                            .child(SharedString::from(text)),
                    )
            }))
    }

    fn toolbar(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let rows = self.list.read(cx).delegate();
        let section = rows.section;
        let (pending, queued, needs_you, errors) = (
            rows.count(Section::Pending),
            rows.count(Section::Queue),
            rows.count(Section::NeedsYou),
            rows.count(Section::Errors),
        );
        let sent = rows.submitted.len();
        let failure_filter = rows.failure_filter;
        let failures_of = |failure: Failure| {
            rows.all()
                .filter(|entry| rows.section_of(entry) == Section::Errors)
                .filter(|entry| rows.failures.get(&entry.link).map(|(kind, _)| *kind) == Some(failure))
                .count()
        };
        let failure_counts: Vec<(Failure, usize)> = Failure::ALL
            .iter()
            .map(|&failure| (failure, failures_of(failure)))
            .filter(|(_, count)| *count > 0)
            .collect();
        let tab = |id: &'static str, name: String, word: String, chosen: bool| {
            ui::button(id, name, ui::tab_face(word, chosen, palette))
        };
        let choice = |id: &'static str, name: String, word: String, chosen: bool| {
            let ink = palette.ink;
            let face = ui::caps(word)
                .px(px(5.))
                .py(px(2.))
                .rounded(px(2.))
                .text_color(if chosen { palette.ink } else { palette.muted })
                .hover(move |face| face.text_color(ink));
            let face = if chosen {
                face.font_weight(gpui_kit::FontWeight::SEMIBOLD).bg(palette.accent)
            } else {
                face
            };
            ui::button(id, name, face)
        };
        let orders: Vec<AnyElement> = match section {
            // Errors are filtered by what went wrong in place of a sort.
            Section::Errors => std::iter::once((None, "all".to_owned(), "error-all".to_owned()))
                .chain(failure_counts.into_iter().map(|(failure, count)| {
                    (
                        Some(failure),
                        format!("{} {count}", failure.label()),
                        format!("error-{}", failure.as_str()),
                    )
                }))
                .map(|(failure, word, id)| {
                    choice_owned(id, format!("Show {word}"), word, failure_filter == failure, palette)
                        .on_click(cx.listener(move |this, _, window, cx| this.filter_failures(failure, window, cx)))
                        .into_any_element()
                })
                .collect(),
            Section::Pending | Section::Queue | Section::NeedsYou => Order::ALL
                .into_iter()
                .map(|order| {
                    let word = order.word();
                    choice(
                        order.id(),
                        format!("Sort by {word}"),
                        word.to_owned(),
                        self.order == order,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| this.set_order(order, window, cx)))
                    .into_any_element()
                })
                .collect(),
            Section::Submitted => [
                (SubmittedOrder::Latest, "sort-applied", "latest"),
                (SubmittedOrder::Company, "sort-company", "company a-z"),
            ]
            .into_iter()
            .map(|(order, id, word)| {
                choice(
                    id,
                    format!("Sort by {word}"),
                    word.to_owned(),
                    self.submitted_order == order,
                )
                .on_click(cx.listener(move |this, _, window, cx| this.set_submitted_order(order, window, cx)))
                .into_any_element()
            })
            .collect(),
        };
        h_flex()
            .flex_none()
            .flex_wrap()
            .gap_2()
            .items_center()
            .px(px(14.))
            .py(px(7.))
            .bg(palette.surface)
            .border_b_1()
            .border_color(palette.line)
            .child(
                tab(
                    "board-pending",
                    format!("Pending · {pending}"),
                    format!("pending {pending}"),
                    section == Section::Pending,
                )
                .on_click(cx.listener(|this, _, window, cx| this.show(Section::Pending, window, cx))),
            )
            .child(
                tab(
                    "board-queue",
                    format!("Queue · {queued}"),
                    format!("queue {queued}"),
                    section == Section::Queue,
                )
                .on_click(cx.listener(|this, _, window, cx| this.show(Section::Queue, window, cx))),
            )
            .child(
                tab(
                    "board-needs-you",
                    format!("Needs You · {needs_you}"),
                    format!("needs you {needs_you}"),
                    section == Section::NeedsYou,
                )
                .on_click(cx.listener(|this, _, window, cx| this.show(Section::NeedsYou, window, cx))),
            )
            .child(
                tab(
                    "board-errors",
                    format!("Errors · {errors}"),
                    format!("errors {errors}"),
                    section == Section::Errors,
                )
                .on_click(cx.listener(|this, _, window, cx| this.show(Section::Errors, window, cx))),
            )
            .child(
                tab(
                    "board-submitted",
                    format!("Submitted · {sent}"),
                    format!("submitted {sent}"),
                    section == Section::Submitted,
                )
                .on_click(cx.listener(|this, _, window, cx| this.show(Section::Submitted, window, cx))),
            )
            // The queue line takes only the room the toolbar has to spare.
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .justify_end()
                    .child(progress::queue_line(self.browser.read(cx).queue().runs(), cx)),
            )
            .children(self.queue_controls(palette, cx))
            .child(div().flex_none().w(px(1.)).h(px(16.)).mx(px(4.)).bg(palette.line))
            .child(ui::caps("sort").text_color(palette.faint))
            .children(orders)
            .children((!self.made.is_empty()).then(|| {
                ui::button("undo-decision", "Undo", ui::quiet_face("undo ⌘z", palette))
                    .on_click(cx.listener(|this, _, window, cx| this.undo(window, cx)))
            }))
    }

    /// How many postings are marked, with ways to decide them together.
    fn marked_strip(&self, palette: &Palette, cx: &mut Context<Self>) -> Option<Div> {
        let marked = self.marked(cx);
        if marked == 0 {
            return None;
        }
        let said = format!("{marked} marked");
        Some(
            h_flex()
                .flex_none()
                .gap_3()
                .px(px(14.))
                .py(px(6.))
                .bg(palette.surface)
                .border_b_1()
                .border_color(palette.line)
                .child(ui::square(palette.signal(Signal::Yours)))
                .child(
                    ui::caps(said.clone())
                        .id("marked-count")
                        .test_support()
                        .role(gpui_kit::Role::Label)
                        .aria_label(said)
                        .text_color(palette.ink),
                )
                .child(
                    ui::button(
                        "approve-marked",
                        format!("Approve {marked} marked"),
                        ui::primary_face(format!("approve {marked}"), Some("a"), palette),
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.decide(Decision::Approved, window, cx))),
                )
                .child(
                    ui::button(
                        "skip-marked",
                        format!("Skip {marked} marked"),
                        ui::quiet_face("skip  s", palette),
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.decide(Decision::Skipped, window, cx))),
                )
                .child(div().flex_1())
                .child(ui::caps("x marks · ⌘a marks all").text_color(palette.faint))
                .child(
                    ui::button("clear-marks", "Clear marks", ui::quiet_face("clear  esc", palette))
                        .on_click(cx.listener(|this, _, _, cx| this.clear_marks(cx))),
                ),
        )
    }

    /// The company filter in force, with a way to take back each part of it.
    fn filter_strip(&self, palette: &Palette, cx: &mut Context<Self>) -> Option<Div> {
        if !self.filter.is_active() {
            return None;
        }
        let rows = self.list.read(cx).delegate();
        let searching = !rows.search.is_empty();
        let out = rows
            .filtered_out
            .iter()
            .filter(|entry| entry.decision.is_none() && !self.filter.shows(&entry.company))
            .count();
        let unset = |id: ElementId, name: String, word: String, filter: CompanyFilter| {
            ui::button(id, name, ui::quiet_face(format!("{word} ×"), palette))
                .on_click(cx.listener(move |this, _, window, cx| this.set_filter(filter.clone(), 0, window, cx)))
                .into_any_element()
        };
        let parts: Vec<AnyElement> = match &self.filter.only {
            Some(only) => vec![unset(
                "company-only".into(),
                format!("Show all companies, not only {only}"),
                format!("only {only}"),
                CompanyFilter {
                    only: None,
                    ..self.filter.clone()
                },
            )],
            None => self
                .filter
                .hidden
                .iter()
                .enumerate()
                .map(|(ix, company)| {
                    let mut filter = self.filter.clone();
                    filter.hidden.remove(company);
                    unset(
                        ElementId::NamedInteger("unhide-company".into(), ix as u64),
                        format!("Show {company} again"),
                        company.clone(),
                        filter,
                    )
                })
                .collect(),
        };
        let label = if self.filter.only.is_some() {
            "showing"
        } else {
            "hiding"
        };
        Some(
            h_flex()
                .flex_none()
                .flex_wrap()
                .gap_2()
                .px(px(14.))
                .py(px(6.))
                .bg(palette.surface)
                .border_b_1()
                .border_color(palette.line)
                .child(ui::caps(label).text_color(palette.faint))
                .children(parts)
                .child(div().flex_1())
                .child({
                    let said = if searching {
                        "the search looks past this".to_owned()
                    } else {
                        format!("{out} pending hidden")
                    };
                    ui::caps(said.clone())
                        .id("filtered-out")
                        .test_support()
                        .role(gpui_kit::Role::Label)
                        .aria_label(said)
                        .text_color(palette.faint)
                })
                .children((self.filter.hidden.len() > 1 || self.filter.only.is_some()).then(|| {
                    ui::button(
                        "show-all-companies",
                        "Show all companies",
                        ui::quiet_face("show all", palette),
                    )
                    .on_click(
                        cx.listener(|this, _, window, cx| this.set_filter(CompanyFilter::default(), 0, window, cx)),
                    )
                })),
        )
    }

    /// The queue's counts, how many forms fill at once, and a way to start approvals from before.
    fn queue_controls(&self, palette: &Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let browser = self.browser.read(cx);
        let queue = browser.queue();
        let parallel = queue.parallel();
        let count = |pick: fn(&Step) -> bool| queue.runs().iter().filter(|run| pick(&run.step)).count();
        let (running, waiting) = (count(Step::is_running), count(|step| *step == Step::Queued));
        let mut controls = Vec::new();
        if !queue.runs().is_empty() {
            let status = format!("{running} running · {waiting} queued");
            controls.push(
                ui::caps(status.clone())
                    .id("queue-status")
                    .test_support()
                    .role(gpui_kit::Role::Label)
                    .aria_label(status)
                    .text_color(palette.muted)
                    .into_any_element(),
            );
        }
        let queued = self
            .list
            .read(cx)
            .delegate()
            .all()
            .filter(|entry| entry.decision == Some(Decision::Queued))
            .count();
        if queued > 0 {
            controls.push(
                ui::button(
                    "run-queue",
                    format!("Run queue · {queued}"),
                    ui::quiet_face(format!("run queue {queued}"), palette),
                )
                .tip("Fill every application in the queue. Auto-apply controls automatic submission.")
                .on_click(cx.listener(|this, _, window, cx| this.run_queue(window, cx)))
                .into_any_element(),
            );
        }
        let backlog = self.auto_apply_covers(cx).1.len();
        if backlog > 0 {
            let on = self.database.as_deref().is_some_and(auto::on_backlog);
            let (name, tip) = if on {
                (
                    "Stop backlog",
                    "Start no more postings from the backlog. Forms already open go on.",
                )
            } else {
                (
                    "Apply to backlog",
                    "Apply to every posting it covers that was found before you turned Auto-apply on, a few at a time.",
                )
            };
            controls.push(
                ui::button(
                    "apply-backlog",
                    format!("{name} · {backlog}"),
                    ui::quiet_face(format!("{} {backlog}", name.to_lowercase()), palette),
                )
                .tip(tip)
                .on_click(cx.listener(move |this, _, window, cx| this.switch_backlog(!on, window, cx)))
                .into_any_element(),
            );
        }
        let step = |id: &'static str, name: &'static str, word: &'static str, to: usize| {
            ui::button(id, name, ui::quiet_face(word, palette))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.browser.update(cx, |browser, cx| browser.set_parallel(to, cx));
                }))
                .into_any_element()
        };
        controls.push(step(
            "fewer-parallel",
            "Fill fewer at once",
            "-",
            parallel.saturating_sub(1),
        ));
        controls.push(
            ui::caps(format!("{parallel} at once"))
                .id("parallel")
                .test_support()
                .role(gpui_kit::Role::Label)
                .aria_label(format!("{parallel} at once"))
                .text_color(palette.muted)
                .into_any_element(),
        );
        controls.push(step("more-parallel", "Fill more at once", "+", parallel + 1));
        controls
    }

    /// The selected row in full, with the decision buttons for a posting.
    fn pane(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let rows = self.list.read(cx).delegate();
        if let Some(sent) = rows.selected_application() {
            let facts = [
                ("applied", sent.applied_on.strftime("%b %-d, %Y").to_string()),
                ("status", sent.status.as_str().to_owned()),
                ("address", sent.link.clone().unwrap_or_default()),
                ("notes", sent.notes.clone().unwrap_or_default()),
            ];
            let role = sent.role.clone().unwrap_or_else(|| "(no company in the sheet)".into());
            let link = sent.link.clone();
            let activity = link.as_deref().and_then(|link| {
                self.activity_section(
                    &apply::posting_address(link).unwrap_or_else(|| link.to_owned()),
                    palette,
                    cx,
                )
            });
            return v_flex()
                .size_full()
                .child(header("submitted", &role, None, palette))
                .children(link.map(|link| self.link_bar(&link, palette, cx)))
                .child(div().px_4().py_3().children(activity).child(ui::facts(&facts, palette)));
        }
        let Some(entry) = rows.selected_entry().cloned() else {
            return v_flex();
        };
        let could_not_apply = rows.failures.contains_key(&entry.link);
        let score_age = rows.score_age(&entry.link);
        let sponsorship = match entry.sponsorship {
            Sponsorship::Sponsors => "sponsors",
            Sponsorship::NoSponsorship => "no sponsorship",
            Sponsorship::Unknown => "unknown",
        };
        let facts = [
            ("location", entry.location.clone().unwrap_or_default()),
            ("visa", sponsorship.to_owned()),
            ("found", entry.found_at.strftime("%b %-d, %Y").to_string()),
            ("source", entry.source.clone()),
            ("address", entry.address.clone()),
        ];
        let run = match entry.decision {
            Some(Decision::Approved) => self.browser.read(cx).queue().get(&entry.address).cloned(),
            _ => None,
        };
        let fillable = System::of(&entry.address).is_some();
        let failure = rows
            .failures
            .get(&entry.link)
            .filter(|_| rows.section_of(&entry) == Section::Errors)
            .cloned();
        let note = match (&entry.decision, run.as_ref().map(|run| &run.step)) {
            _ if failure.is_some() && fillable => "approve to try again.",
            _ if failure.is_some() => "apply on the site, then mark it submitted.",
            (None | Some(Decision::Approved), None) if !fillable => "maverick can't fill this site.",
            (None, _) => "approve starts filling now.",
            (Some(Decision::Queued), _) => "waits for run queue.",
            (Some(Decision::Skipped), _) => "skipped.",
            (Some(Decision::Approved), None) => "approve again to apply.",
            (_, Some(Step::Queued)) => "waits for a free slot.",
            (_, Some(Step::Opening | Step::Filling)) if run.as_ref().is_some_and(|run| run.recoverable) => {
                "restoring answers for review. maverick will not submit."
            }
            (_, Some(Step::NeedsYou(_))) if run.as_ref().is_some_and(|run| run.tab.is_none()) => {
                "reopen to restore your answers."
            }
            (_, Some(Step::Opening | Step::Filling)) => "filling the application.",
            (_, Some(Step::Submitting)) => "submitting.",
            (_, Some(Step::NeedsYou(_) | Step::Ready)) => "your turn, then f hands it back.",
            (_, Some(Step::Applied)) => "applied.",
            (_, Some(Step::Failed(..))) => "nothing was submitted.",
        };
        let marked = rows.marked.len();
        let (word, name) = match run.as_ref().map(|run| &run.step) {
            _ if marked > 0 => (format!("approve {marked}"), format!("Approve {marked} marked")),
            _ if failure.is_some() && fillable => ("try again".into(), "Try again".into()),
            _ if failure.is_some() => (String::new(), String::new()),
            None if entry.decision == Some(Decision::Approved) && fillable => ("apply".into(), "Apply".into()),
            None if entry.decision == Some(Decision::Approved) => (String::new(), String::new()),
            None => ("approve".into(), "Approve".into()),
            Some(Step::Failed(..)) => ("try again".into(), "Try again".into()),
            Some(_) => (String::new(), String::new()),
        };
        let queueable = entry.decision.is_none() && run.is_none() && fillable;
        let markable = marked == 0 && can_mark_submitted(run.as_ref().map(|run| &run.step));
        let link = entry.link.clone();
        let reported = run.as_ref().is_some_and(|run| run.report.is_some());
        let verdict = Verdict::read(entry.notes.as_deref(), entry.flags.as_deref());
        let (scorer, outreach) = self.outreach.update(cx, |outreach, cx| {
            let scorer = (!reported)
                .then(|| outreach.scorer_section(&link, &verdict.outreach, palette, cx))
                .flatten();
            (
                scorer,
                outreach.posting_section(&link, verdict.team.as_deref(), palette, cx),
            )
        });
        let reviewable = marked == 0
            && run
                .as_ref()
                .is_some_and(|run| run.tab.is_some() && matches!(run.step, Step::NeedsYou(_) | Step::Ready));
        let primary = (!word.is_empty()).then(|| {
            ui::button("approve", name, ui::primary_face(word, Some("a"), palette))
                .on_click(cx.listener(|this, _, window, cx| this.decide(Decision::Approved, window, cx)))
        });
        let link_bar = self.link_bar(&entry.address, palette, cx);
        let company_actions = h_flex()
            .gap_2()
            .child(
                ui::button(
                    "hide-company",
                    format!("Hide {}", entry.company),
                    ui::quiet_face("hide  h", palette),
                )
                .tip("Keep this company's postings out of the list. It stays hidden after a restart.")
                .on_click(cx.listener(|this, _, window, cx| this.hide_company(window, cx))),
            )
            .children(self.filter.only.is_none().then(|| {
                ui::button(
                    "only-company",
                    format!("Only {}", entry.company),
                    ui::quiet_face("only", palette),
                )
                .tip("Show this company's postings alone.")
                .on_click(cx.listener(|this, _, window, cx| this.only_company(window, cx)))
            }));
        v_flex()
            .size_full()
            .child(posting_header(
                &entry,
                company_actions,
                self.fit_figure(&entry, could_not_apply, cx),
                score_age,
                palette,
            ))
            .child(link_bar)
            .children(match &failure {
                Some((failure, why)) => Some(failure_status(*failure, why, palette).into_any_element()),
                None => run.as_ref().map(|run| run_status(run, palette).into_any_element()),
            })
            .child(
                div()
                    .id("board-facts")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_4()
                    .py_3()
                    .child(match run.as_ref().and_then(|run| run.report.as_ref()) {
                        Some(report) => report::sections(report, palette),
                        None => verdict_view(&entry, palette),
                    })
                    .child(self.jd_sections(&entry, palette, cx))
                    .child(self.resume_section(&entry, palette, cx))
                    .children(scorer)
                    .child(outreach)
                    .children(self.activity_section(&entry.address, palette, cx))
                    .child(
                        ui::caps("details")
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .pb(px(8.))
                            .text_color(palette.muted),
                    )
                    .child(ui::facts(&facts, palette)),
            )
            .child(
                h_flex()
                    .flex_none()
                    .gap_3()
                    .flex_wrap()
                    .px_4()
                    .py(px(10.))
                    .min_h(px(46.))
                    .bg(palette.surface)
                    .border_t_1()
                    .border_color(palette.line)
                    .children(primary)
                    .children(
                        (reviewable && run.as_ref().is_some_and(|run| run.recoverable)).then(|| {
                            ui::button(
                                "restore-answers",
                                "Restore answers",
                                ui::quiet_face("restore answers", palette),
                            )
                            .tip("Refill this form with saved answers for review. This can replace text in the tab.")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(entry) = this.selected_entry(cx).cloned() {
                                    this.browser
                                        .update(cx, |browser, _| browser.restore_tab(&entry.address));
                                }
                            }))
                        }),
                    )
                    .children(reviewable.then(|| {
                        ui::button(
                            "finish-run",
                            "Let Maverick finish",
                            ui::quiet_face("let maverick finish  f", palette),
                        )
                        .tip(
                            "Do what the form needs from you first. Maverick then fills the rest and presses Submit, \
                                 and the site decides.",
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.finish_run(cx)))
                    }))
                    .children(queueable.then(|| {
                        let (word, name) = match marked {
                            0 => ("add to queue  q".to_owned(), "Add to queue".to_owned()),
                            marked => (format!("queue {marked}  q"), format!("Add {marked} marked to queue")),
                        };
                        ui::button("add-to-queue", name, ui::quiet_face(word, palette))
                            .tip("Save it for later. Run queue applies to every posting in the queue.")
                            .on_click(cx.listener(|this, _, window, cx| this.decide(Decision::Queued, window, cx)))
                    }))
                    .children(markable.then(|| {
                        ui::button(
                            "mark-submitted",
                            "Mark submitted",
                            ui::quiet_face("mark submitted  m", palette),
                        )
                        .tip("You submitted it yourself. Maverick records the application.")
                        .on_click(cx.listener(|this, _, _, cx| this.mark_submitted(cx)))
                    }))
                    .child(
                        ui::button("skip", "Skip", ui::quiet_face("skip  s", palette))
                            .on_click(cx.listener(|this, _, window, cx| this.decide(Decision::Skipped, window, cx))),
                    )
                    .child(
                        ui::serif(note)
                            .ml_auto()
                            .min_w_0()
                            .truncate()
                            .text_size(px(13.5))
                            .text_color(palette.muted),
                    ),
            )
    }

    /// Collapsible Requirements (Minimum and Preferred) and The Work sections, with a 0-100
    /// experience fit score on each item.
    fn jd_sections(&self, entry: &Entry, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let link = entry.link.clone();
        let breakdown = self.breakdowns.get(&link);
        let req_collapsed = self.collapsed_requirements.contains(&link);
        let work_collapsed = self.collapsed_work.contains(&link);
        let analyzing = self.analyzing_jd.contains(&link);
        let error = self.analyze_error.get(&link);

        let analyze_action: Option<AnyElement> = if analyzing {
            Some(
                ui::caps("analyzing jd…")
                    .text_color(palette.signal(Signal::Model))
                    .into_any_element(),
            )
        } else if self.database.is_some() {
            let label = if breakdown.is_some() {
                "re-analyze"
            } else {
                "analyze jd"
            };
            let entry_for_click = entry.clone();
            Some(
                ui::button(
                    SharedString::from(format!("analyze-jd-{link}")),
                    "Parse and score full job description",
                    ui::quiet_face(label, palette),
                )
                .tip("Parse Requirements and The Work from the full job description and score each item 0-100.")
                .on_click(cx.listener(move |this, _, _, cx| this.analyze_jd(entry_for_click.clone(), cx)))
                .into_any_element(),
            )
        } else {
            None
        };

        let req_count = breakdown.map_or(0, |b| b.requirements.len());
        let req_avg = breakdown.and_then(Breakdown::average_requirements);
        let missing_min = breakdown.map_or(0, Breakdown::missing_minimum);
        let req_link = link.clone();
        let req_toggle = ui::button(
            SharedString::from(format!("toggle-requirements-{link}")),
            if req_collapsed {
                "Expand Requirements"
            } else {
                "Collapse Requirements"
            },
            h_flex()
                .gap(px(6.))
                .child(
                    ui::caps(if req_collapsed {
                        "▸ requirements"
                    } else {
                        "▾ requirements"
                    })
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(palette.muted),
                )
                .children((req_count > 0).then(|| ui::boxed(req_count.to_string(), palette.faint)))
                .children(req_avg.map(|avg| ui::chip(fit_signal(avg), format!("avg {avg}"), palette)))
                .children((missing_min > 0).then(|| {
                    let word = if missing_min == 1 {
                        "1 gap".to_owned()
                    } else {
                        format!("{missing_min} gaps")
                    };
                    ui::chip(Signal::Failed, word, palette)
                })),
        )
        .on_click(cx.listener(move |this, _, _, cx| this.toggle_requirements(req_link.clone(), cx)));

        let req_body = (!req_collapsed).then(|| {
            let mut body = v_flex()
                .id(SharedString::from(format!("requirements-body-{link}")))
                .test_support()
                .gap(px(8.))
                .pt(px(6.));
            match breakdown {
                Some(b) if !b.requirements.is_empty() => {
                    let minimum: Vec<&RequirementItem> = b.minimum().collect();
                    let preferred: Vec<&RequirementItem> = b.preferred().collect();
                    if !minimum.is_empty() {
                        body = body.child(
                            v_flex()
                                .gap(px(6.))
                                .child(
                                    ui::caps("minimum")
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(palette.faint),
                                )
                                .children(minimum.iter().enumerate().map(|(ix, item)| {
                                    fit_item_row(
                                        format!("req-min-{link}-{ix}"),
                                        item.score,
                                        &item.text,
                                        item.note.as_deref(),
                                        palette,
                                    )
                                })),
                        );
                    }
                    if !preferred.is_empty() {
                        body = body.child(
                            v_flex()
                                .gap(px(6.))
                                .child(
                                    ui::caps("preferred")
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(palette.faint),
                                )
                                .children(preferred.iter().enumerate().map(|(ix, item)| {
                                    fit_item_row(
                                        format!("req-pref-{link}-{ix}"),
                                        item.score,
                                        &item.text,
                                        item.note.as_deref(),
                                        palette,
                                    )
                                })),
                        );
                    }
                }
                Some(_) => {
                    body = body.child(
                        ui::serif("No requirements listed in the posting.")
                            .text_size(px(13.))
                            .text_color(palette.faint),
                    );
                }
                None => {
                    body = body.child(
                        ui::serif("Not parsed yet. Click analyze jd to score every requirement against your resume.")
                            .text_size(px(13.))
                            .text_color(palette.faint),
                    );
                }
            }
            body
        });

        let work_count = breakdown.map_or(0, |b| b.work.len());
        let work_avg = breakdown.and_then(Breakdown::average_work);
        let work_link = link.clone();
        let work_toggle = ui::button(
            SharedString::from(format!("toggle-work-{link}")),
            if work_collapsed {
                "Expand The Work"
            } else {
                "Collapse The Work"
            },
            h_flex()
                .gap(px(6.))
                .child(
                    ui::caps(if work_collapsed { "▸ the work" } else { "▾ the work" })
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(palette.muted),
                )
                .children((work_count > 0).then(|| ui::boxed(work_count.to_string(), palette.faint)))
                .children(work_avg.map(|avg| ui::chip(fit_signal(avg), format!("avg {avg}"), palette))),
        )
        .on_click(cx.listener(move |this, _, _, cx| this.toggle_work(work_link.clone(), cx)));

        let work_body = (!work_collapsed).then(|| {
            let mut body = v_flex()
                .id(SharedString::from(format!("work-body-{link}")))
                .test_support()
                .gap(px(6.))
                .pt(px(6.));
            match breakdown {
                Some(b) if !b.work.is_empty() => {
                    body = body.children(b.work.iter().enumerate().map(|(ix, item)| {
                        fit_item_row(
                            format!("work-item-{link}-{ix}"),
                            item.score,
                            &item.text,
                            item.note.as_deref(),
                            palette,
                        )
                    }));
                }
                Some(_) => {
                    body = body.child(
                        ui::serif("No responsibilities or team work listed in the posting.")
                            .text_size(px(13.))
                            .text_color(palette.faint),
                    );
                }
                None => {
                    body = body.child(
                        ui::serif("Not parsed yet. Click analyze jd to parse what you'll do and score your fit.")
                            .text_size(px(13.))
                            .text_color(palette.faint),
                    );
                }
            }
            body
        });

        v_flex()
            .gap(px(10.))
            .pb(px(12.))
            .mb(px(12.))
            .border_b_1()
            .border_color(palette.line)
            .child(
                v_flex()
                    .gap(px(4.))
                    .pb(px(10.))
                    .border_b_1()
                    .border_color(palette.line)
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .child(req_toggle)
                            .child(div().flex_1())
                            .children(analyze_action),
                    )
                    .children(error.map(|why| {
                        div()
                            .text_size(px(12.))
                            .text_color(palette.signal(Signal::Failed))
                            .child(SharedString::from(why.clone()))
                    }))
                    .children(req_body),
            )
            .child(v_flex().gap(px(4.)).child(work_toggle).children(work_body))
    }
}

fn fit_signal(score: u8) -> Signal {
    if score >= maverick_core::score::APPLY_SCORE {
        Signal::Done
    } else if score >= REVIEW_SCORE {
        Signal::Model
    } else {
        Signal::Failed
    }
}

fn fit_item_row(id: String, score: u8, text: &str, note: Option<&str>, palette: &Palette) -> AnyElement {
    let signal = fit_signal(score);
    let badge = div()
        .flex_none()
        .w(px(34.))
        .mt(px(2.))
        .py(px(1.))
        .rounded(px(2.))
        .bg(palette.signal(signal).opacity(0.14))
        .font_family(ui::MONO)
        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
        .text_size(px(11.))
        .line_height(px(15.))
        .text_color(palette.signal(signal))
        .flex()
        .justify_center()
        .child(SharedString::from(score.to_string()));
    let content = v_flex()
        .flex_1()
        .min_w_0()
        .gap(px(2.))
        .child(
            div()
                .font_family(ui::SERIF)
                .text_size(px(13.5))
                .line_height(px(19.))
                .text_color(palette.ink.opacity(0.92))
                .child(ui::selectable(format!("{id}-text"), text)),
        )
        .children(note.map(|note| {
            div()
                .text_size(px(11.5))
                .line_height(px(16.))
                .text_color(palette.muted)
                .child(SharedString::from(note.to_owned()))
        }));
    h_flex()
        .id(SharedString::from(id))
        .test_support()
        .role(gpui_kit::Role::Label)
        .aria_label(format!("{score}/100: {text}"))
        .items_start()
        .gap(px(10.))
        .child(badge)
        .child(content)
        .into_any_element()
}

/// A word in the toolbar that picks a list, an order or a filter.
fn choice_owned(id: String, name: String, word: String, chosen: bool, palette: &Palette) -> ui::Button {
    let ink = palette.ink;
    let face = ui::caps(word)
        .px(px(5.))
        .py(px(2.))
        .rounded(px(2.))
        .text_color(if chosen { palette.ink } else { palette.muted })
        .hover(move |face| face.text_color(ink));
    let face = if chosen {
        face.font_weight(gpui_kit::FontWeight::SEMIBOLD).bg(palette.accent)
    } else {
        face
    };
    ui::button(SharedString::from(id), name, face)
}

/// The part of an address a person recognizes a site by.
fn host_of(url: &str) -> &str {
    let Some((_, rest)) = url.split_once("://") else {
        return url;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    if host.is_empty() { url } else { host }
}

/// The company, its filter buttons and the application system above the posting's title, which can be copied.
fn posting_header(
    entry: &Entry,
    company_actions: Div,
    figure: Option<AnyElement>,
    score_age: Option<f32>,
    palette: &Palette,
) -> Div {
    h_flex()
        .flex_none()
        .items_end()
        .justify_between()
        .gap_4()
        .px_4()
        .pt(px(14.))
        .pb(px(10.))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(6.))
                .child(
                    h_flex()
                        .gap(px(10.))
                        .child(
                            div()
                                .min_w_0()
                                .font_family(ui::MONO)
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_size(px(13.))
                                .line_height(px(17.))
                                .text_color(palette.ink)
                                .child(ui::selectable("posting-company", &entry.company.to_uppercase())),
                        )
                        .child(ui::boxed(entry.system(), palette.muted))
                        .child(company_actions),
                )
                .child(
                    div()
                        .font_family(ui::SERIF)
                        .text_size(px(26.))
                        .line_height(px(30.))
                        .text_color(palette.ink)
                        .child(ui::selectable("posting-title", &entry.title)),
                ),
        )
        .child(
            h_flex()
                .flex_none()
                .items_end()
                .gap(px(14.))
                .children(figure)
                .child(ui::score_landing(entry.score, 54., score_age).text_color(palette.ink)),
        )
}

/// What scoring said, in parts: the reason, then what blocks, what to watch and the team. Whom the
/// scorer said to reach shows in its own section, where each person can be reached.
fn verdict_view(entry: &Entry, palette: &Palette) -> Div {
    let verdict = Verdict::read(entry.notes.as_deref(), entry.flags.as_deref());
    let status = match (&entry.notes, entry.apply_ready) {
        (_, true) => ui::chip(Signal::Yours, "apply-ready", palette),
        (None, _) => ui::boxed("not scored", palette.faint),
        (Some(_), false) => ui::boxed("review", palette.muted),
    };
    let reading = |size: f32, line: f32| {
        div()
            .flex_1()
            .min_w_0()
            .font_family(ui::SERIF)
            .text_size(px(size))
            .line_height(px(line))
    };
    let points = |id: &'static str, label: &str, items: &[String], mark: gpui_kit::Hsla| {
        (!items.is_empty()).then(|| {
            v_flex()
                .gap(px(5.))
                .child(
                    ui::caps(label)
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(palette.muted),
                )
                .children(items.iter().enumerate().map(|(ix, item)| {
                    h_flex()
                        .items_start()
                        .gap(px(9.))
                        .child(ui::square(mark).mt(px(7.)))
                        .child(
                            reading(13.5, 19.)
                                .text_color(palette.ink.opacity(0.9))
                                .child(ui::selectable(format!("{id}-{ix}"), item)),
                        )
                }))
        })
    };
    v_flex()
        .gap(px(12.))
        .pb(px(14.))
        .mb(px(14.))
        .border_b_1()
        .border_color(palette.line)
        .child(
            h_flex()
                .gap(px(8.))
                .child(
                    ui::caps("verdict")
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(palette.muted),
                )
                .child(status)
                .children(entry.variant.clone().map(|variant| ui::boxed(variant, palette.muted))),
        )
        .children((!verdict.reason.is_empty()).then(|| {
            reading(15., 22.)
                .text_color(palette.ink)
                .child(ui::selectable("verdict-reason", &verdict.reason))
        }))
        .children(points(
            "blocking",
            "blocking",
            &verdict.blocking,
            palette.signal(Signal::Yours),
        ))
        .children(points("advisory", "watch for", &verdict.advisory, palette.muted))
}

/// Where a queued posting is, and the fill report's map once there is one.
/// Why Maverick could not apply to a posting in Errors.
fn failure_status(failure: Failure, why: &str, palette: &Palette) -> impl IntoElement + use<> {
    h_flex()
        .id("failure-status")
        .test_support()
        .role(gpui_kit::Role::Label)
        .aria_label(format!("{}: {why}", failure.label()))
        .flex_none()
        .items_start()
        .gap(px(9.))
        .px_4()
        .pb_3()
        .border_b_1()
        .border_color(palette.line)
        .child(ui::square(palette.signal(Signal::Failed)).mt(px(6.)))
        .child(ui::serif(capitalized(why)).flex_1().min_w_0().text_size(px(13.5)))
}

fn capitalized(text: &str) -> String {
    let mut letters = text.chars();
    letters
        .next()
        .map(|first| first.to_uppercase().chain(letters).collect())
        .unwrap_or_default()
}

/// The button on a posting's row that leads to the run's tab, when there is a tab to show or a form
/// to reopen. It also selects the posting, so the side pane matches the tab.
fn tab_button(run: &Run, ix: IndexPath, palette: &Palette, cx: &mut Context<ListState<Rows>>) -> Option<AnyElement> {
    let waits = matches!(run.step, Step::NeedsYou(_) | Step::Ready);
    let (name, word) = match (&run.tab, waits) {
        (Some(_), true) => ("Open application", "open application"),
        (None, true) => ("Reopen application", "reopen application"),
        (Some(_), false) => ("Show tab", "show tab"),
        (None, false) => return None,
    };
    // Loud only on the user's turn. While Maverick works, the tab is there to look at.
    let face = if waits {
        ui::primary_face(word, None, palette)
    } else {
        ui::quiet_face(word, palette)
    };
    let address = run.address.clone();
    Some(
        ui::button(("show-tab", ix.row), name, face.px(px(12.)).py(px(9.)))
            .on_click(cx.listener(move |list, _, window, cx| {
                list.set_selected_index(Some(ix), window, cx);
                cx.emit(ListEvent::Select(ix));
                let browser = list.delegate().browser.clone();
                browser.update(cx, |browser, cx| browser.show_run(&address, cx));
                cx.notify();
            }))
            .into_any_element(),
    )
}

fn run_status(run: &Run, palette: &Palette) -> impl IntoElement + use<> {
    let (signal, text) = match &run.step {
        Step::Queued => (None, "Queued. It starts when a slot is free.".to_owned()),
        Step::Opening => (None, "Opening the form in a background tab.".to_owned()),
        Step::Filling => (Some(Signal::Model), "Filling the form in a background tab.".to_owned()),
        Step::Submitting => (
            Some(Signal::Model),
            "Nothing was left for you, so Maverick pressed Submit.".to_owned(),
        ),
        Step::NeedsYou(why) => (Some(Signal::Yours), why.clone()),
        // The report says why Maverick would not submit this form itself, such as an unavailable model.
        Step::Ready => (Some(Signal::Yours), maverick_core::queue::ready(run.report.as_ref())),
        Step::Applied => (Some(Signal::Done), "Submitted and recorded.".to_owned()),
        Step::Failed(_, why) => (Some(Signal::Failed), why.clone()),
    };
    v_flex()
        .id("run-status")
        .test_support()
        .role(gpui_kit::Role::Label)
        .aria_label(format!("{}: {text}", run.step.word()))
        .flex_none()
        .gap_2()
        .px_4()
        .pb_3()
        .border_b_1()
        .border_color(palette.line)
        .child(
            h_flex()
                .items_start()
                .gap(px(9.))
                .child(ui::square(signal.map_or(palette.faint, |signal| palette.signal(signal))).mt(px(6.)))
                .child(ui::serif(text).flex_1().min_w_0().text_size(px(13.5))),
        )
        .children(run.report.as_ref().map(|report| report::form_map(report, palette)))
}

/// Selects `row`, or the last row when the list is shorter, and brings it into view.
fn select_row(list: &mut ListState<Rows>, row: usize, window: &mut Window, cx: &mut Context<ListState<Rows>>) {
    let shown = list.delegate().shown();
    let selected = (shown > 0).then(|| IndexPath::new(row.min(shown - 1)));
    list.set_selected_index(selected, window, cx);
    list.scroll_to_selected_item(window, cx);
    cx.notify();
}

/// Selects the posting or application at `link` wherever it is now, or `row` when the list no longer
/// shows it. A change in the background must not put a decision on another posting.
fn select_link(
    list: &mut ListState<Rows>,
    link: Option<&str>,
    row: usize,
    window: &mut Window,
    cx: &mut Context<ListState<Rows>>,
) {
    let row = link.and_then(|link| list.delegate().row_of(link)).unwrap_or(row);
    select_row(list, row, window, cx);
}

impl Render for Board {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Palette::of(cx);
        v_flex()
            .id("board")
            .size_full()
            .track_focus(&self.focus)
            .test_support()
            .on_key_down(cx.listener(Self::on_key))
            .child(self.toolbar(&palette, cx))
            .children(self.filter_strip(&palette, cx))
            .children(self.marked_strip(&palette, cx))
            .children(self.problem.clone().map(|problem| {
                h_flex()
                    .gap(px(9.))
                    .px(px(14.))
                    .py(px(7.))
                    .border_b_1()
                    .border_color(palette.line)
                    .child(ui::square(palette.signal(Signal::Failed)))
                    .child(ui::serif(SharedString::from(problem)).text_size(px(13.5)))
            }))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_start()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .border_r_1()
                            .border_color(palette.line)
                            .child(
                                div()
                                    .flex_none()
                                    .px(px(10.))
                                    .py(px(8.))
                                    .border_b_1()
                                    .border_color(palette.line)
                                    .child(
                                        Input::new(&self.search)
                                            .id("job-search")
                                            .aria_label("Search postings and applications")
                                            .cleanable(true),
                                    ),
                            )
                            .child(self.add_box(&palette, cx))
                            .child(
                                div()
                                    .id("board-list")
                                    .test_support()
                                    .flex_1()
                                    .min_h_0()
                                    // The list reports a click and Enter as the same event. Only Enter comes as this
                                    // action, so a click selects the posting and leaves Chrome alone.
                                    .capture_action(cx.listener(|this, _: &Confirm, _, cx| this.show_tab(cx)))
                                    .child(List::new(&self.list)),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(relative(0.52))
                            .max_w(px(620.))
                            .h_full()
                            .child(self.pane(&palette, cx)),
                    ),
            )
    }
}

/// What the Jobs tab says on a posting whose site sends the resume on the user's profile there,
/// whichever one is picked.
fn profile_resume_note(address: &str) -> Option<&'static str> {
    match System::of(address)? {
        System::Amazon => Some("Amazon sends the resume on your Amazon profile, not the one picked here."),
        System::Icims => Some(
            "iCIMS sends the resume already on your iCIMS profile. Maverick uploads the one picked here only \
             when the profile has none.",
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{Bounds, TestAppContext, WindowBounds, WindowOptions, size};
    use jiff::civil::date;

    use super::*;

    const ASHBY: &str = "https://jobs.ashbyhq.com/example-co/0f3b8231-3a32-478a-b994-3441f4bb9401";
    const READY_ASHBY: &str = "https://jobs.ashbyhq.com/example-co/1a2b3c4d-1111-4222-8333-444455556666";
    const HIGH_ASHBY: &str = "https://jobs.ashbyhq.com/example-co/9f8e7d6c-1111-4222-8333-444455556666";

    fn posting(link: &str, title: &str, stage: Stage, score: Option<u8>, found: &str) -> Posting {
        Posting {
            link: link.into(),
            found_at: format!("2026-11-{found}T12:00:00Z").parse().unwrap(),
            source: "Simplify".into(),
            company: "Example Co".into(),
            title: title.into(),
            location: Some("Austin, TX".into()),
            email_subject: None,
            stage,
            score,
            variant: Some("Backend/Infra".into()),
            flags: None,
            notes: None,
            address: None,
            sponsorship: None,
        }
    }

    fn titles(entries: &[Entry]) -> Vec<&str> {
        entries.iter().map(|entry| entry.title.as_str()).collect()
    }

    fn sample() -> (Vec<Posting>, Vec<Application>) {
        let postings = vec![
            posting("https://simplify.jobs/p/1", "Middling", Stage::Review, Some(68), "10"),
            Posting {
                notes: Some(format!("{APPLY_READY} 77, Backend/Infra: fits")),
                sponsorship: Some(Sponsorship::Sponsors),
                address: Some(READY_ASHBY.into()),
                ..posting("https://simplify.jobs/p/2", "Ready", Stage::Review, Some(77), "08")
            },
            Posting {
                address: Some(HIGH_ASHBY.into()),
                ..posting(
                    "https://simplify.jobs/p/3",
                    "High but not ready",
                    Stage::Review,
                    Some(90),
                    "09",
                )
            },
            posting("https://simplify.jobs/p/4", "Unscored", Stage::Found, None, "12"),
            posting(
                "https://simplify.jobs/p/5",
                "Skipped by rules",
                Stage::Skipped,
                Some(30),
                "12",
            ),
            posting(
                "https://simplify.jobs/p/6",
                "Applied in the sheet",
                Stage::Applied,
                Some(85),
                "11",
            ),
            Posting {
                address: Some(format!("{ASHBY}?utm_source=x")),
                ..posting(
                    "https://simplify.jobs/p/7",
                    "Sent through Maverick",
                    Stage::Review,
                    Some(88),
                    "11",
                )
            },
            posting(
                "https://simplify.jobs/p/8",
                "Skipped but decided",
                Stage::Skipped,
                Some(55),
                "07",
            ),
        ];
        let sent = Application::submitted_today("Sent through Maverick at Example Co", &format!("{ASHBY}/application"));
        (postings, vec![sent])
    }

    #[test]
    fn workday_requisitions_match_across_notify_links_and_title_changes() {
        let wrapped = "https://links.notify.careers/CL0/https:%2F%2Fexample.wd5.myworkdayjobs.com%2FExternal%2Fjob%2FUS-CA%2FEngineer_JR12345/1/x";
        let direct = "https://example.wd5.myworkdayjobs.com/external/job/engineer_jr12345";
        let renamed = "https://example.wd5.myworkdayjobs.com/en-US/External/job/New-Title_JR12345/apply";
        let job = |link: &str| posting(link, "Engineer", Stage::Review, Some(90), "10");
        let mut rows = vec![job(wrapped), job(direct), job(renamed)];
        for different in [
            direct.replace("12345", "123456"),
            direct.replace("12345", "12345-1"),
            direct.replace("example", "another"),
            direct.replace("external", "internal"),
        ] {
            rows.push(job(&different));
        }
        let decisions = HashMap::from([(wrapped.to_owned(), Decision::Approved)]);
        let pending = BoardData::new(&rows, vec![], &decisions);
        assert_eq!(pending.entries.len(), 5);
        assert_eq!(pending.entries[0].link, wrapped);
        for link in [wrapped, direct, renamed] {
            let applied = BoardData::new(&rows, vec![Application::submitted_today("Engineer", link)], &decisions);
            assert_eq!(applied.entries.len(), 4);
            assert_eq!(
                applied.entries.iter().map(|entry| &entry.link).collect::<Vec<_>>(),
                rows[3..].iter().map(|row| &row.link).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn the_board_lists_postings_in_play_apply_ready_first_and_decided_ones_last() {
        let (postings, applications) = sample();
        let decisions = HashMap::from([
            ("https://simplify.jobs/p/3".to_owned(), Decision::Skipped),
            ("https://simplify.jobs/p/8".to_owned(), Decision::Approved),
        ]);
        let mut entries = BoardData::new(&postings, applications, &decisions).entries;

        let none = HashSet::new();
        let now = "2026-11-12T12:00:00Z".parse().unwrap();
        sort(&mut entries, Order::TopScore, &none, now);
        assert_eq!(
            titles(&entries),
            [
                "Ready",
                "Middling",
                "Unscored",
                "High but not ready",
                "Skipped but decided"
            ]
        );
        assert_eq!(entries[0].sponsorship, Sponsorship::Sponsors);
        assert_eq!(entries[1].sponsorship, Sponsorship::Unknown);
        assert_eq!(entries[0].system(), "Ashby");
        assert_eq!(entries[1].system(), "Simplify");

        sort(&mut entries, Order::Latest, &none, now);
        assert_eq!(
            titles(&entries),
            [
                "Unscored",
                "Middling",
                "Ready",
                "High but not ready",
                "Skipped but decided"
            ]
        );

        // Postings with someone to reach come first, each group by top score.
        let reachable = HashSet::from([
            "https://simplify.jobs/p/1".to_owned(),
            "https://simplify.jobs/p/4".to_owned(),
        ]);
        sort(&mut entries, Order::Outreach, &reachable, now);
        assert_eq!(
            titles(&entries),
            [
                "Middling",
                "Unscored",
                "Ready",
                "High but not ready",
                "Skipped but decided"
            ]
        );
    }

    #[test]
    fn top_score_lets_a_newer_posting_pass_a_slightly_better_old_one() {
        let postings = vec![
            posting("https://simplify.jobs/p/1", "Old 88", Stage::Review, Some(88), "19"),
            posting("https://simplify.jobs/p/2", "Recent 85", Stage::Review, Some(85), "27"),
            posting(
                "https://simplify.jobs/p/3",
                "Two days 90",
                Stage::Review,
                Some(90),
                "28",
            ),
            posting("https://simplify.jobs/p/4", "Today 87", Stage::Review, Some(87), "30"),
            posting("https://simplify.jobs/p/5", "Unscored", Stage::Found, None, "30"),
        ];
        let mut entries = BoardData::new(&postings, Vec::new(), &HashMap::new()).entries;

        let now = "2026-11-30T12:00:00Z".parse().unwrap();
        sort(&mut entries, Order::TopScore, &HashSet::new(), now);
        assert_eq!(
            titles(&entries),
            ["Two days 90", "Today 87", "Recent 85", "Old 88", "Unscored"]
        );
    }

    #[test]
    fn the_company_filter_hides_companies_or_shows_one_alone() {
        let mut filter = CompanyFilter::default();
        assert!(filter.shows("Amazon"));
        filter.hidden.insert("Amazon".into());
        assert!(!filter.shows("amazon "));
        assert!(filter.shows("Apple"));
        filter.only = Some("Apple".into());
        assert!(filter.shows("Apple"));
        assert!(!filter.shows("Google"));

        // Only the hidden companies outlast a restart.
        let scratch = tempfile::tempdir().unwrap();
        let file = scratch.path().join("company-filter.json");
        filter.save(&file).unwrap();
        let loaded = CompanyFilter::load(Some(&file));
        assert_eq!(loaded.hidden, filter.hidden);
        assert_eq!(loaded.only, None);
        assert_eq!(
            CompanyFilter::load(Some(&scratch.path().join("none.json"))),
            CompanyFilter::default()
        );
    }

    #[test]
    fn a_search_finds_any_alternative_and_every_word_of_one() {
        let (postings, applications) = sample();
        let entries = BoardData::new(&postings, applications.clone(), &HashMap::new()).entries;
        let found = |text: &str| {
            let search = Search::new(text);
            entries
                .iter()
                .filter(|entry| search.finds_entry(entry))
                .map(|entry| entry.title.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(found("").len(), entries.len());
        assert_eq!(found(" , ").len(), entries.len());
        assert_eq!(found("MIDDLING"), ["Middling"]);
        assert_eq!(found("ready, middling").len(), 3);
        assert_eq!(found("example ready not"), ["High but not ready"]);
        assert_eq!(found("austin simplify unscored"), ["Unscored"]);
        assert!(found("nowhere inc").is_empty());

        let sent = Application::submitted_today("Engineer at Example Co", "https://jobs.lever.co/example/1");
        assert!(Search::new("example co, apple").finds_application(&sent));
        assert!(Search::new("lever.co").finds_application(&sent));
        assert!(!Search::new("apple").finds_application(&sent));
    }

    #[test]
    fn applications_sort_by_date_or_by_company() {
        let sent = |row: Option<u32>, role: &str, day: i8| Application {
            sheet_row: row,
            role: Some(role.into()),
            link: None,
            applied_on: date(2026, 11, day),
            status: ApplicationStatus::Pending,
            notes: None,
        };
        let mut applications = vec![
            sent(Some(2), "Beta Labs", 3),
            sent(None, "Engineer at Zeta Inc", 9),
            sent(Some(3), "alpha corp", 5),
        ];
        sort_submitted(&mut applications, SubmittedOrder::Latest);
        let order = |applications: &[Application]| -> Vec<String> { applications.iter().map(company_of).collect() };
        assert_eq!(order(&applications), ["Zeta Inc", "alpha corp", "Beta Labs"]);
        sort_submitted(&mut applications, SubmittedOrder::Company);
        assert_eq!(order(&applications), ["alpha corp", "Beta Labs", "Zeta Inc"]);
    }

    fn wait_until(what: &str, reached: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !reached() {
            assert!(Instant::now() < deadline, "timed out waiting until {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[gpui_kit::test]
    fn a_resume_picked_on_the_posting_is_the_one_its_application_sends(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let (postings, _) = sample();
        let mut store = Store::open(&database).unwrap();
        store.add_found(&postings).unwrap();
        let file = |name: &str| {
            let path = scratch.path().join(format!("{name}.pdf"));
            std::fs::write(&path, b"%PDF").unwrap();
            path
        };
        let (general, infra, agents) = (file("General"), file("Infra"), file("Agents"));
        for path in [&general, &infra, &agents] {
            store.add_resume(path).unwrap();
        }
        let infra_id = store.resumes().unwrap()[2].id;
        store.toggle_resume_variant(infra_id, "Backend/Infra").unwrap();
        drop(store);
        let sent = || maverick_core::resumes::file_for(&database, READY_ASHBY, &general).unwrap();
        // Ready is a Backend/Infra posting, so the resume marked for that goes with no pick.
        assert_eq!(sent(), infra);

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let data = BoardData::new(&postings, Vec::new(), &HashMap::new());
        let background = runtime.handle().clone();
        let browser = cx.update(|cx| {
            cx.new(|cx| {
                Browser::new(
                    maverick_core::bridge::Bridge::new(),
                    background,
                    Err("none".into()),
                    None,
                    None,
                    cx,
                )
            })
        });
        let (window, _board) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Default::default(),
                    size(px(1000.), px(900.)),
                ))),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                let outreach = cx.new(|cx| OutreachView::new(browser.clone(), None, window, cx));
                cx.new(|cx| Board::new(browser.clone(), outreach, data, Some(database.clone()), window, cx))
            })
            .expect("the test window opens")
        });
        let label = |cx: &mut TestAppContext, index: usize| {
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window.find(("resume-pick", index)).label().map(str::to_owned)
            })
            .unwrap()
        };
        // The default comes first, then the rest by name: General, Agents, Infra.
        assert_eq!(label(cx, 1).as_deref(), Some("Send Agents"));
        cx.update_window(window, |_, window, cx| window.click(("resume-pick", 1usize), cx))
            .unwrap();
        assert_eq!(sent(), agents);
        assert_eq!(label(cx, 1).as_deref(), Some("Stop picking Agents"));

        // Clicking the picked resume again lets Maverick choose.
        cx.update_window(window, |_, window, cx| window.click(("resume-pick", 1usize), cx))
            .unwrap();
        assert_eq!(sent(), infra);

        // A resume the user deleted is sent from Maverick's copy.
        std::fs::remove_file(&infra).unwrap();
        let copy = sent();
        assert_ne!(copy, infra);
        assert_eq!(copy.file_name(), infra.file_name());

        // A resume whose copy is gone too stops the application instead of sending another.
        std::fs::remove_file(&copy).unwrap();
        let stopped = maverick_core::resumes::file_for(&database, READY_ASHBY, &general).unwrap_err();
        assert!(stopped.starts_with("The resume Infra is no longer at"), "{stopped}");
    }

    #[gpui_kit::test]
    fn keys_and_buttons_decide_postings_and_undo_takes_the_last_one_back(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let (postings, applications) = sample();
        let mut store = Store::open(&database).unwrap();
        store.add_found(&postings).unwrap();
        for sent in &applications {
            store.record_application(&[], sent).unwrap();
        }
        drop(store);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let data = BoardData::new(&postings, applications, &HashMap::new());
        let background = runtime.handle().clone();
        // Chrome is not connected, so approved postings wait in the queue.
        let browser = cx.update(|cx| {
            cx.new(|cx| {
                let bridge = maverick_core::bridge::Bridge::new();
                Browser::new(bridge, background, Err("none".into()), None, None, cx)
            })
        });
        let (window, board) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Default::default(),
                    size(px(1000.), px(640.)),
                ))),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                let outreach = cx.new(|cx| OutreachView::new(browser.clone(), None, window, cx));
                cx.new(|cx| Board::new(browser.clone(), outreach, data, Some(database.clone()), window, cx))
            })
            .expect("the test window opens")
        });
        let decisions = || Store::open(&database).unwrap().decisions().unwrap();
        let shown = |cx: &mut TestAppContext| {
            board.read_with(cx, |board, cx| {
                let rows = board.list.read(cx).delegate();
                let selected = rows.selected_entry().map(|entry| entry.title.clone());
                (titles(&rows.entries).join(", "), selected, board.pending(cx))
            })
        };

        assert_eq!(
            shown(cx),
            (
                "Ready, High but not ready, Middling, Unscored".into(),
                Some("Ready".into()),
                4
            )
        );
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("board-pending").label(), Some("Pending · 4"));
            board.update(cx, |board, cx| board.focus(window, cx));
            window.press("a", cx);
            window.press("s", cx);
        })
        .unwrap();
        wait_until("both decisions are saved", || decisions().len() == 2);
        assert_eq!(decisions()["https://simplify.jobs/p/2"], Decision::Approved);
        assert_eq!(decisions()["https://simplify.jobs/p/3"], Decision::Skipped);
        // The approved posting moves to the queue and the skipped one sinks below the pending
        // ones, so the selection lands on the next pending posting.
        assert_eq!(
            shown(cx),
            (
                "Middling, Unscored, High but not ready".into(),
                Some("Middling".into()),
                2
            )
        );
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("board-queue").label(), Some("Queue · 1"));
        })
        .unwrap();

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("undo-decision", cx);
            window.render_frame(cx);
            window.click("approve", cx);
            window.render_frame(cx);
            window.click("sort-latest", cx);
        })
        .unwrap();
        wait_until("the undo and the click are saved", || {
            decisions().get("https://simplify.jobs/p/3") == Some(&Decision::Approved)
        });
        assert_eq!(decisions().len(), 2);
        let queued: Vec<(String, Step)> = browser.read_with(cx, |browser, _| {
            let runs = browser.queue().runs();
            runs.iter().map(|run| (run.title.clone(), run.step.clone())).collect()
        });
        assert_eq!(
            queued,
            [
                ("Ready at Example Co".to_owned(), Step::Queued),
                ("High but not ready at Example Co".to_owned(), Step::Queued),
            ]
        );
        assert_eq!(shown(cx), ("Unscored, Middling".into(), Some("Unscored".into()), 2));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("board-queue", cx);
            window.render_frame(cx);
        })
        .unwrap();
        assert_eq!(
            shown(cx),
            ("High but not ready, Ready".into(), Some("High but not ready".into()), 2)
        );
        wait_until("the runner has caught up", || {
            browser.read_with(cx, |browser, _| browser.is_caught_up())
        });
        cx.run_until_parked();
        browser.update(cx, |browser, cx| {
            browser.set_run_step(0, Step::Ready, cx);
            browser.set_run_step(1, Step::NeedsYou("Sign in".into()), cx);
        });
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("board-queue").label(), Some("Queue · 0"));
            assert_eq!(window.find("board-needs-you").label(), Some("Needs You · 2"));
            window.click("board-needs-you", cx);
            window.render_frame(cx);
        })
        .unwrap();
        assert_eq!(shown(cx).0, "High but not ready, Ready");
        browser.update(cx, |browser, cx| browser.set_run_step(1, Step::Filling, cx));
        cx.run_until_parked();
        assert_eq!(shown(cx).0, "Ready");
        cx.update_window(window, |_, window, cx| {
            window.click("board-pending", cx);
            window.render_frame(cx);
        })
        .unwrap();

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("copy-link", cx);
            window.render_frame(cx);
            assert_eq!(window.find("copy-link").label(), Some("Copy link"));
        })
        .unwrap();
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied.as_deref(), Some("https://simplify.jobs/p/4"));

        cx.update_window(window, |_, window, cx| {
            window.click("board-submitted", cx);
            window.render_frame(cx);
            assert_eq!(window.find("board-submitted").label(), Some("Submitted · 1"));
            assert!(window.try_find("approve").is_none());
        })
        .unwrap();
    }

    #[test]
    fn a_submit_marks_the_posting_applied_when_it_was_found_by_another_link() {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let (postings, _) = sample();
        Store::open(&database).unwrap().add_found(&postings).unwrap();
        let address = format!("{READY_ASHBY}?utm_source=mail");
        maverick_core::runner::record_applied(Some(&database), "Ready at Example Co", &address).unwrap();
        let store = Store::open(&database).unwrap();
        let ready = store
            .postings()
            .unwrap()
            .into_iter()
            .find(|posting| posting.link == "https://simplify.jobs/p/2")
            .unwrap();
        assert_eq!(ready.stage, Stage::Applied);
    }

    #[gpui_kit::test]
    fn auto_apply_approves_only_new_ready_postings_it_covers_and_leaves_undone_ones(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let ready = |id: u8, company: &str, found: Timestamp| Posting {
            company: company.into(),
            found_at: found,
            notes: Some(format!("{APPLY_READY} 80, Backend/Infra: fits")),
            ..posting(
                &format!("https://jobs.lever.co/example/{id}"),
                "Engineer",
                Stage::Review,
                Some(80),
                "10",
            )
        };
        let (old, new) = (
            "2026-11-10T12:00:00Z".parse().unwrap(),
            Timestamp::now() + jiff::SignedDuration::from_mins(1),
        );
        let postings = vec![
            ready(1, "Example Co", old),
            ready(2, "Example Co", new),
            ready(3, "Left Out Co", new),
            Posting {
                notes: Some("Review - 80, Backend/Infra: fits".into()),
                flags: Some("Blocking: no sponsorship".into()),
                ..ready(4, "Example Co", new)
            },
            Posting {
                link: "https://www.amazon.jobs/en/jobs/5/engineer".into(),
                ..ready(5, "Amazon", new)
            },
            ready(6, "Example Co", new),
            Posting {
                score: Some(70),
                notes: Some("Review - 70, Backend/Infra: close".into()),
                ..ready(7, "Example Co", new)
            },
        ];
        let mut scope = auto::Scope::default();
        scope.toggle_company("Left Out Co");
        scope.save(&database).unwrap();
        Store::open(&database).unwrap().add_found(&postings).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let data = BoardData::new(&postings, Vec::new(), &HashMap::new());
        let background = runtime.handle().clone();
        let browser = cx.update(|cx| {
            cx.new(|cx| {
                let bridge = maverick_core::bridge::Bridge::new();
                Browser::new(bridge, background, Err("none".into()), None, Some(database.clone()), cx)
            })
        });
        let (window, board) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Default::default(),
                    size(px(1000.), px(640.)),
                ))),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                let outreach = cx.new(|cx| OutreachView::new(browser.clone(), None, window, cx));
                cx.new(|cx| Board::new(browser.clone(), outreach, data, Some(database.clone()), window, cx))
            })
            .expect("the test window opens")
        });
        let link = |id: u8| format!("https://jobs.lever.co/example/{id}");
        let decisions = || Store::open(&database).unwrap().decisions().unwrap();
        let show = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| {
                let data = BoardData::new(&postings, Vec::new(), &decisions());
                board.update(cx, |board, cx| board.replace(data, window, cx));
            })
            .unwrap();
            cx.run_until_parked();
        };
        browser.update(cx, |browser, cx| {
            // The user approved 6 and took it back.
            browser.log(
                Activity::now(&link(6), "Engineer", ActivityKind::Decided, "You pressed undo."),
                cx,
            );
            browser.connect();
        });

        show(cx);
        assert!(decisions().is_empty(), "nothing is approved while Auto-apply is off");

        auto::set_on(&database, true).unwrap();
        show(cx);
        wait_until("the new posting is approved", || !decisions().is_empty());
        show(cx);
        assert_eq!(decisions(), HashMap::from([(link(2), Decision::Approved)]));
        browser.read_with(cx, |browser, _| {
            assert_eq!(browser.queue().runs().len(), 1);
            assert_eq!(browser.queue().runs()[0].auto_company.as_deref(), Some("Example Co"));
        });

        // A lower score lets in the posting at 70, but never the blocked one.
        scope.step_min_score(false);
        scope.save(&database).unwrap();
        show(cx);
        wait_until("the posting at 70 is approved", || decisions().len() == 2);
        assert_eq!(decisions()[&link(7)], Decision::Approved);

        // The backlog waits for its button, which goes once the last of it is approved.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("apply-backlog").label(), Some("Apply to backlog · 1"));
            window.click("apply-backlog", cx);
            window.render_frame(cx);
            assert!(window.try_find("apply-backlog").is_none());
        })
        .unwrap();
        assert!(auto::on_backlog(&database));
        wait_until("the backlog is approved", || decisions().len() == 3);
        assert_eq!(decisions()[&link(1)], Decision::Approved);
    }

    #[gpui_kit::test]
    fn the_queue_waits_for_run_queue_and_a_site_maverick_cannot_fill_is_marked_submitted(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let (postings, applications) = sample();
        Store::open(&database).unwrap().add_found(&postings).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let data = BoardData::new(&postings, applications, &HashMap::new());
        let background = runtime.handle().clone();
        let browser = cx.update(|cx| {
            cx.new(|cx| {
                let bridge = maverick_core::bridge::Bridge::new();
                Browser::new(bridge, background, Err("none".into()), None, Some(database.clone()), cx)
            })
        });
        let (window, board) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Default::default(),
                    size(px(1000.), px(640.)),
                ))),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                let outreach = cx.new(|cx| OutreachView::new(browser.clone(), None, window, cx));
                cx.new(|cx| Board::new(browser.clone(), outreach, data, Some(database.clone()), window, cx))
            })
            .expect("the test window opens")
        });
        let decisions = || Store::open(&database).unwrap().decisions().unwrap();
        let runs = |cx: &mut TestAppContext| -> Vec<String> {
            browser.read_with(cx, |browser, _| {
                browser.queue().runs().iter().map(|run| run.address.clone()).collect()
            })
        };

        // q adds Ready and then High but not ready to the queue. Nothing opens yet.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            board.update(cx, |board, cx| board.focus(window, cx));
            window.press("q", cx);
            window.press("q", cx);
            window.render_frame(cx);
        })
        .unwrap();
        wait_until("both are queued", || decisions().len() == 2);
        assert!(decisions().values().all(|decision| *decision == Decision::Queued));
        assert!(runs(cx).is_empty());

        // Run queue starts both, as one set of decisions.
        cx.update_window(window, |_, window, cx| {
            assert_eq!(window.find("run-queue").label(), Some("Run queue · 2"));
            window.click("run-queue", cx);
            window.render_frame(cx);
            assert!(window.try_find("run-queue").is_none());
        })
        .unwrap();
        wait_until("both are approved", || {
            decisions().values().all(|decision| *decision == Decision::Approved)
        });
        assert_eq!(runs(cx), [READY_ASHBY, HIGH_ASHBY]);

        // Middling is on a site Maverick cannot fill. Approving it opens nothing and moves it to
        // Errors; the user applies on the site and marks it submitted.
        let selected = board.read_with(cx, |board, cx| {
            board.selected_entry(cx).map(|entry| entry.title.clone())
        });
        assert_eq!(selected.as_deref(), Some("Middling"));
        cx.update_window(window, |_, window, cx| {
            window.press("a", cx);
            window.render_frame(cx);
            assert_eq!(window.find("board-queue").label(), Some("Queue · 2"));
            assert_eq!(window.find("board-errors").label(), Some("Errors · 1"));
            window.click("board-errors", cx);
            window.render_frame(cx);
            assert_eq!(window.find("error-unfillable").label(), Some("Show can't fill site 1"));
            assert!(
                window
                    .find("failure-status")
                    .label()
                    .unwrap()
                    .starts_with("can't fill site: ")
            );
        })
        .unwrap();
        wait_until("the error is saved", || {
            Store::open(&database)
                .unwrap()
                .failures()
                .unwrap()
                .get("https://simplify.jobs/p/1")
                .is_some_and(|(failure, _)| *failure == Failure::Unfillable)
        });
        cx.update_window(window, |_, window, cx| {
            window.click("mark-submitted", cx);
        })
        .unwrap();
        assert_eq!(runs(cx).len(), 2);
        wait_until("the application is recorded", || {
            let store = Store::open(&database).unwrap();
            let applied = store.applications().unwrap();
            applied
                .iter()
                .any(|sent| sent.link.as_deref() == Some("https://simplify.jobs/p/1"))
                && store
                    .postings()
                    .unwrap()
                    .iter()
                    .any(|posting| posting.link == "https://simplify.jobs/p/1" && posting.stage == Stage::Applied)
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("board-submitted").label(), Some("Submitted · 1"));
        })
        .unwrap();

        // The activity log kept what the user did and what Maverick could not do, by posting.
        let said = |address: &str| -> Vec<String> {
            let mut said: Vec<String> = Store::open(&database)
                .unwrap()
                .activity(100)
                .unwrap()
                .into_iter()
                .filter(|entry| entry.address == address)
                .map(|entry| entry.what)
                .collect();
            said.reverse();
            said
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while said("https://simplify.jobs/p/1").len() < 3 {
            assert!(
                std::time::Instant::now() < deadline,
                "the log is kept: {:?}",
                said("https://simplify.jobs/p/1")
            );
            cx.run_until_parked();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            said("https://simplify.jobs/p/1"),
            [
                "You approved it.",
                "Maverick cannot fill Simplify forms yet. Apply on the site, then mark it submitted.",
                "You marked it submitted.",
            ]
        );
        assert_eq!(
            said(READY_ASHBY)[..2],
            ["You added it to the queue.", "You ran the queue, which approved it."]
        );
    }

    #[gpui_kit::test]
    fn marked_postings_are_approved_together_and_undone_together(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let (postings, applications) = sample();
        Store::open(&database).unwrap().add_found(&postings).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let data = BoardData::new(&postings, applications, &HashMap::new());
        let background = runtime.handle().clone();
        let browser = cx.update(|cx| {
            cx.new(|cx| {
                let bridge = maverick_core::bridge::Bridge::new();
                Browser::new(bridge, background, Err("none".into()), None, None, cx)
            })
        });
        let (window, board) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Default::default(),
                    size(px(1000.), px(640.)),
                ))),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                let outreach = cx.new(|cx| OutreachView::new(browser.clone(), None, window, cx));
                cx.new(|cx| Board::new(browser.clone(), outreach, data, Some(database.clone()), window, cx))
            })
            .expect("the test window opens")
        });
        let decisions = || Store::open(&database).unwrap().decisions().unwrap();
        let queued =
            |cx: &mut TestAppContext| -> usize { browser.read_with(cx, |browser, _| browser.queue().runs().len()) };

        // x marks the selected posting and moves on, so two presses mark Ready and the one after it.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            board.update(cx, |board, cx| board.focus(window, cx));
            window.press("x", cx);
            window.press("x", cx);
            window.render_frame(cx);
            assert_eq!(window.find("marked-count").label(), Some("2 marked"));
            window.click("approve-marked", cx);
            window.render_frame(cx);
            assert!(window.try_find("marked-count").is_none());
        })
        .unwrap();
        wait_until("both approvals are saved", || decisions().len() == 2);
        assert!(decisions().values().all(|decision| *decision == Decision::Approved));
        assert_eq!(queued(cx), 2);

        // Undo takes back the whole set.
        cx.update_window(window, |_, window, cx| {
            window.press("cmd-z", cx);
        })
        .unwrap();
        wait_until("the undo is saved", || decisions().is_empty());

        // Command-A marks every pending posting shown; escape clears the marks.
        cx.update_window(window, |_, window, cx| {
            window.press("cmd-a", cx);
            window.render_frame(cx);
            assert_eq!(window.find("marked-count").label(), Some("4 marked"));
            window.press("escape", cx);
            window.render_frame(cx);
            assert!(window.try_find("marked-count").is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn a_pasted_link_to_a_job_scoring_skipped_brings_it_back_selected(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let skipped = Posting {
            notes: Some("Skipped - title".into()),
            address: Some(ASHBY.into()),
            ..posting("https://simplify.jobs/p/9", "Set aside", Stage::Skipped, None, "20")
        };
        let postings = vec![
            posting(READY_ASHBY, "Ready", Stage::Review, Some(90), "10"),
            posting(HIGH_ASHBY, "High", Stage::Review, Some(80), "10"),
            skipped,
        ];
        Store::open(&database).unwrap().add_found(&postings).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let data = BoardData::new(&postings, Vec::new(), &HashMap::new());
        let background = runtime.handle().clone();
        let browser = cx.update(|cx| {
            cx.new(|cx| {
                let bridge = maverick_core::bridge::Bridge::new();
                Browser::new(bridge, background, Err("none".into()), None, None, cx)
            })
        });
        let (window, board) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Default::default(),
                    size(px(1000.), px(640.)),
                ))),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                let outreach = cx.new(|cx| OutreachView::new(browser.clone(), None, window, cx));
                cx.new(|cx| Board::new(browser.clone(), outreach, data, Some(database.clone()), window, cx))
            })
            .expect("the test window opens")
        });
        let said = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window
                    .try_find("job-added")
                    .and_then(|label| label.label().map(str::to_owned))
            })
            .unwrap()
        };

        // Text that is not a link is refused before anything is read.
        cx.update_window(window, |_, window, cx| {
            board.update(cx, |board, cx| {
                board
                    .adder
                    .update(cx, |input, cx| input.set_value("Set aside at Example Co", window, cx));
            });
            window.render_frame(cx);
            window.click("add-job", cx);
        })
        .unwrap();
        assert_eq!(
            said(cx).as_deref(),
            Some("That is not a link. Copy the job's address from the browser and paste it here.")
        );

        cx.update_window(window, |_, window, cx| {
            board.update(cx, |board, cx| {
                let pasted = format!("{ASHBY}/application?utm_source=friend");
                board.adder.update(cx, |input, cx| input.set_value(pasted, window, cx));
            });
            window.click("add-job", cx);
        })
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while said(cx).is_none_or(|text| text.starts_with("That is not")) {
            assert!(Instant::now() < deadline, "timed out waiting for the add");
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            said(cx).as_deref(),
            Some("Maverick already had Set aside at Example Co; it is selected.")
        );
        let selected = board.read_with(cx, |board, cx| {
            board.selected_entry(cx).map(|entry| entry.title.clone())
        });
        assert_eq!(selected.as_deref(), Some("Set aside"));
        let held = Store::open(&database).unwrap().postings().unwrap();
        assert_eq!(held.len(), 3);
        assert!(held.iter().all(|posting| posting.stage == Stage::Review));
        let pasted_box = board.read_with(cx, |board, cx| board.adder.read(cx).value().to_string());
        assert_eq!(pasted_box, "");
    }

    #[gpui_kit::test]
    fn hiding_a_company_takes_its_postings_out_until_it_is_shown_again(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let at = |company: &str, posting: Posting| Posting {
            company: company.into(),
            ..posting
        };
        let postings = vec![
            at(
                "Big Corp",
                posting("https://simplify.jobs/p/1", "Big one", Stage::Review, Some(90), "10"),
            ),
            at(
                "Big Corp",
                posting("https://simplify.jobs/p/2", "Big two", Stage::Review, Some(80), "10"),
            ),
            at(
                "Small Co",
                posting("https://simplify.jobs/p/3", "Small one", Stage::Review, Some(70), "10"),
            ),
            at(
                "Third Inc",
                posting("https://simplify.jobs/p/4", "Third one", Stage::Review, Some(60), "10"),
            ),
        ];
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let data = BoardData::new(&postings, Vec::new(), &HashMap::new());
        let background = runtime.handle().clone();
        let browser = cx.update(|cx| {
            cx.new(|cx| {
                let bridge = maverick_core::bridge::Bridge::new();
                Browser::new(bridge, background, Err("none".into()), None, None, cx)
            })
        });
        let open = |cx: &mut TestAppContext, data: BoardData| {
            cx.update(|cx| {
                let options = WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(1000.), px(640.)),
                    ))),
                    ..Default::default()
                };
                gpui_kit::open_window(options, cx, |window, cx| {
                    let outreach = cx.new(|cx| OutreachView::new(browser.clone(), None, window, cx));
                    cx.new(|cx| Board::new(browser.clone(), outreach, data, Some(database.clone()), window, cx))
                })
                .expect("the test window opens")
            })
        };
        let (window, board) = open(cx, data.clone());
        let shown = |cx: &mut TestAppContext, board: &Entity<Board>| {
            board.read_with(cx, |board, cx| {
                let rows = board.list.read(cx).delegate();
                let selected = rows.selected_entry().map(|entry| entry.title.clone());
                (titles(&rows.entries).join(", "), selected, board.pending(cx))
            })
        };

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            board.update(cx, |board, cx| board.focus(window, cx));
            window.press("h", cx);
            window.render_frame(cx);
            assert_eq!(window.find("filtered-out").label(), Some("2 pending hidden"));
        })
        .unwrap();
        assert_eq!(
            shown(cx, &board),
            ("Small one, Third one".into(), Some("Small one".into()), 4)
        );

        // The hidden company stays hidden in a new window, as after a restart.
        let (window, board) = open(cx, data);
        assert_eq!(
            shown(cx, &board),
            ("Small one, Third one".into(), Some("Small one".into()), 4)
        );
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("only-company", cx);
            window.render_frame(cx);
            assert_eq!(
                window.find("company-only").label(),
                Some("Show all companies, not only Small Co")
            );
        })
        .unwrap();
        assert_eq!(shown(cx, &board).0, "Small one");

        cx.update_window(window, |_, window, cx| {
            window.click("company-only", cx);
            window.render_frame(cx);
            window.click(ElementId::NamedInteger("unhide-company".into(), 0), cx);
            window.render_frame(cx);
            assert!(window.try_find("filtered-out").is_none());
        })
        .unwrap();
        assert_eq!(shown(cx, &board).0, "Big one, Big two, Small one, Third one");

        // The search narrows the list as the user types, and letters typed there decide nothing.
        cx.update_window(window, |_, window, cx| {
            board.update(cx, |board, cx| board.focus(window, cx));
            window.press("/", cx);
            window.input("small, third", cx);
            window.render_frame(cx);
        })
        .unwrap();
        assert_eq!(
            shown(cx, &board),
            ("Small one, Third one".into(), Some("Small one".into()), 4)
        );
        cx.update_window(window, |_, window, cx| {
            window.press("escape", cx);
            window.input("third inc a", cx);
            window.render_frame(cx);
        })
        .unwrap();
        assert_eq!(shown(cx, &board), ("Third one".into(), Some("Third one".into()), 4));
        cx.update_window(window, |_, window, cx| {
            window.press("enter", cx);
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| {
            window.press("s", cx);
            window.render_frame(cx);
        })
        .unwrap();
        assert_eq!(shown(cx, &board), ("Third one".into(), Some("Third one".into()), 3));
        cx.update_window(window, |_, window, cx| {
            window.press("cmd-f", cx);
            window.press("escape", cx);
            window.render_frame(cx);
        })
        .unwrap();
        assert_eq!(shown(cx, &board).0, "Big one, Big two, Small one, Third one");
        let saved = std::fs::read_to_string(scratch.path().join("company-filter.json")).unwrap();
        assert!(!saved.contains("Big Corp"), "{saved}");

        // A search looks past hidden companies, since typing a name asks for that company.
        cx.update_window(window, |_, window, cx| {
            board.update(cx, |board, cx| board.focus(window, cx));
            window.press("h", cx);
        })
        .unwrap();
        assert_eq!(shown(cx, &board).0, "Small one, Third one");
        cx.update_window(window, |_, window, cx| {
            window.press("/", cx);
            window.input("big two", cx);
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("filtered-out").label(), Some("the search looks past this"));
        })
        .unwrap();
        assert_eq!(shown(cx, &board).0, "Big two");
    }

    #[gpui_kit::test]
    fn requirements_and_the_work_show_itemized_scores_and_collapse_on_click(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let link = "https://job-boards.greenhouse.io/acme/jobs/1";
        let store = Store::open(&database).unwrap();
        store
            .save_breakdown(
                link,
                &Breakdown {
                    requirements: vec![
                        RequirementItem {
                            kind: maverick_core::score::RequirementKind::Minimum,
                            text: "Strong Rust and SQL experience".into(),
                            score: 90,
                            note: Some("Matches core stack".into()),
                        },
                        RequirementItem {
                            kind: maverick_core::score::RequirementKind::Minimum,
                            text: "5 years operating Kafka clusters".into(),
                            score: 25,
                            note: Some("Missing production Kafka".into()),
                        },
                        RequirementItem {
                            kind: maverick_core::score::RequirementKind::Preferred,
                            text: "Experience with GPUI".into(),
                            score: 80,
                            note: None,
                        },
                    ],
                    work: vec![maverick_core::score::FitItem {
                        text: "Build reliable backend ingestion pipelines".into(),
                        score: 85,
                        note: Some("Direct match".into()),
                    }],
                },
                "2026-12-01T12:00:00Z".parse().unwrap(),
            )
            .unwrap();
        drop(store);

        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let background = runtime.handle().clone();
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let browser = cx.update(|cx| {
            cx.new(|cx| {
                Browser::new(
                    maverick_core::bridge::Bridge::new(),
                    background,
                    Ok("/x".into()),
                    None,
                    Some(database.clone()),
                    cx,
                )
            })
        });
        let data = BoardData {
            entries: vec![Entry {
                link: link.into(),
                company: "Acme".into(),
                title: "Backend Engineer".into(),
                score: Some(82),
                variant: Some("Backend/Infra".into()),
                flags: None,
                notes: Some("Review - 82, Backend/Infra: good match.".into()),
                sponsorship: Sponsorship::Unknown,
                location: Some("Remote, US".into()),
                found_at: "2026-12-01T10:00:00Z".parse().unwrap(),
                source: "Board".into(),
                address: link.into(),
                apply_ready: false,
                decision: None,
            }],
            applications: Vec::new(),
            failures: HashMap::new(),
        };
        let (window, _board) = cx.update(|cx| {
            gpui_kit::open_window(gpui_kit::WindowOptions::default(), cx, |window, cx| {
                let outreach = cx.new(|cx| OutreachView::new(browser.clone(), None, window, cx));
                cx.new(|cx| Board::new(browser.clone(), outreach, data, Some(database.clone()), window, cx))
            })
            .unwrap()
        });

        let req_body_id = SharedString::from(format!("requirements-body-{link}"));
        let work_body_id = SharedString::from(format!("work-body-{link}"));
        let req_toggle_id = SharedString::from(format!("toggle-requirements-{link}"));
        let work_toggle_id = SharedString::from(format!("toggle-work-{link}"));

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find(req_body_id.clone()).is_some());
            assert!(window.try_find(work_body_id.clone()).is_some());
            // The header draws the same requirements as a flower.
            assert_eq!(
                window.find("fit-figure").label(),
                Some("Fit: 2 minimum, 1 preferred, 1 gap")
            );
            assert_eq!(
                window.find(SharedString::from(format!("req-min-{link}-0"))).label(),
                Some("90/100: Strong Rust and SQL experience")
            );
            assert_eq!(
                window.find(SharedString::from(format!("req-min-{link}-1"))).label(),
                Some("25/100: 5 years operating Kafka clusters")
            );
            assert_eq!(
                window.find(SharedString::from(format!("req-pref-{link}-0"))).label(),
                Some("80/100: Experience with GPUI")
            );
            assert_eq!(
                window.find(SharedString::from(format!("work-item-{link}-0"))).label(),
                Some("85/100: Build reliable backend ingestion pipelines")
            );

            window.click(req_toggle_id.clone(), cx);
            window.render_frame(cx);
            assert!(window.try_find(req_body_id.clone()).is_none());
            assert!(window.try_find(work_body_id.clone()).is_some());

            window.click(work_toggle_id.clone(), cx);
            window.click(req_toggle_id.clone(), cx);
            window.render_frame(cx);
            assert!(window.try_find(req_body_id.clone()).is_some());
            assert!(window.try_find(work_body_id.clone()).is_none());
        })
        .unwrap();
    }

    #[test]
    fn the_host_is_the_site_part_of_an_address() {
        assert_eq!(host_of("https://jobs.example.com/4821?ref=x"), "jobs.example.com");
        assert_eq!(host_of("chrome://extensions/"), "extensions");
        assert_eq!(host_of("about:blank"), "about:blank");
        assert_eq!(host_of("file:///Users/me/a.html"), "file:///Users/me/a.html");
    }

    /// Pending postings P90, P88, P70, P65 and P60, in that order, on lever.co.
    fn ranked_board(
        cx: &mut TestAppContext,
        scratch: &std::path::Path,
    ) -> (
        tokio::runtime::Runtime,
        gpui_kit::AnyWindowHandle,
        Entity<Board>,
        Entity<Browser>,
        Vec<Posting>,
    ) {
        cx.executor().allow_parking();
        let database = scratch.join("maverick.db");
        let found = Timestamp::now() + jiff::SignedDuration::from_mins(1);
        let postings: Vec<Posting> = [90u8, 88, 70, 65, 60]
            .into_iter()
            .map(|score| Posting {
                found_at: found,
                notes: Some(format!("Review - {score}, Backend/Infra: fits")),
                ..posting(
                    &format!("https://jobs.lever.co/example/{score}"),
                    &format!("P{score}"),
                    Stage::Review,
                    Some(score),
                    "10",
                )
            })
            .collect();
        Store::open(&database).unwrap().add_found(&postings).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let data = BoardData::new(&postings, Vec::new(), &HashMap::new());
        let background = runtime.handle().clone();
        let browser = cx.update(|cx| {
            cx.new(|cx| {
                let bridge = maverick_core::bridge::Bridge::new();
                Browser::new(bridge, background, Err("none".into()), None, Some(database.clone()), cx)
            })
        });
        let (window, board) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Default::default(),
                    size(px(1000.), px(900.)),
                ))),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                let outreach = cx.new(|cx| OutreachView::new(browser.clone(), None, window, cx));
                cx.new(|cx| Board::new(browser.clone(), outreach, data, Some(database.clone()), window, cx))
            })
            .expect("the test window opens")
        });
        (runtime, window, board, browser, postings)
    }

    fn selected_title(cx: &mut TestAppContext, board: &Entity<Board>) -> Option<String> {
        board.read_with(cx, |board, cx| {
            board.selected_entry(cx).map(|entry| entry.title.clone())
        })
    }

    fn select_and_draw(cx: &mut TestAppContext, window: gpui_kit::AnyWindowHandle, board: &Entity<Board>, row: usize) {
        cx.update_window(window, |_, window, cx| {
            let list = board.read(cx).list.clone();
            list.update(cx, |list, cx| select_row(list, row, window, cx));
            window.render_frame(cx);
        })
        .unwrap();
    }

    /// Opening a tab for a form that lost its own turns the run to `Opening`, so the step says
    /// whether the user was taken to Chrome.
    #[gpui_kit::test]
    fn a_click_on_a_posting_shows_it_and_only_the_button_or_enter_opens_its_tab(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let (_runtime, window, board, browser, _) = ranked_board(cx, scratch.path());
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            board.update(cx, |board, cx| board.focus(window, cx));
            window.press("a", cx);
            window.press("a", cx);
        })
        .unwrap();
        let wait_on_the_user = |cx: &mut TestAppContext| {
            browser.update(cx, |browser, cx| {
                for index in 0..2 {
                    browser.set_run_step(index, Step::NeedsYou("Sign in".into()), cx);
                }
            });
            cx.run_until_parked();
        };
        let opened = |cx: &mut TestAppContext| {
            browser.read_with(cx, |browser, _| {
                let runs = browser.queue().runs().iter();
                runs.filter(|run| run.step == Step::Opening)
                    .map(|run| run.title.clone())
                    .collect::<Vec<_>>()
            })
        };
        wait_on_the_user(cx);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("board-needs-you", cx);
            window.render_frame(cx);
        })
        .unwrap();
        // The button selects its own posting. Chrome is not connected yet, so the posting stays here
        // instead of moving to the queue.
        cx.update_window(window, |_, window, cx| window.click(("show-tab", 1usize), cx))
            .unwrap();
        assert_eq!(selected_title(cx, &board).as_deref(), Some("P88"));

        browser.update(cx, |browser, _| browser.connect());
        cx.update_window(window, |_, window, cx| {
            window.click_at("board-list", gpui_kit::point(px(100.), px(20.)), cx);
            window.render_frame(cx);
            assert_eq!(window.find(("show-tab", 0usize)).label(), Some("Reopen application"));
        })
        .unwrap();
        assert_eq!(selected_title(cx, &board).as_deref(), Some("P90"));
        assert!(opened(cx).is_empty(), "{:?}", opened(cx));

        cx.update_window(window, |_, window, cx| window.press("enter", cx))
            .unwrap();
        assert_eq!(opened(cx), ["P90 at Example Co"]);

        // The button opens its own posting, not the selected one.
        wait_on_the_user(cx);
        select_and_draw(cx, window, &board, 0);
        cx.update_window(window, |_, window, cx| window.click(("show-tab", 1usize), cx))
            .unwrap();
        assert_eq!(opened(cx), ["P88 at Example Co"]);
    }

    #[gpui_kit::test]
    fn a_refresh_keeps_the_selected_posting(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let (_runtime, window, board, _browser, postings) = ranked_board(cx, scratch.path());
        select_and_draw(cx, window, &board, 2);
        assert_eq!(selected_title(cx, &board).as_deref(), Some("P70"));
        cx.update_window(window, |_, window, cx| {
            let data = BoardData::new(&postings, Vec::new(), &HashMap::new());
            board.update(cx, |board, cx| board.replace(data, window, cx));
            window.render_frame(cx);
            board.update(cx, |board, cx| board.focus(window, cx));
            window.press("s", cx);
        })
        .unwrap();
        let database = scratch.path().join("maverick.db");
        let decisions = || Store::open(&database).unwrap().decisions().unwrap();
        wait_until("the decision is saved", || !decisions().is_empty());
        assert_eq!(
            decisions(),
            HashMap::from([("https://jobs.lever.co/example/70".to_owned(), Decision::Skipped)])
        );
    }

    #[gpui_kit::test]
    fn auto_apply_keeps_the_posting_the_user_reads_selected(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let (_runtime, window, board, browser, _) = ranked_board(cx, scratch.path());
        let database = scratch.path().join("maverick.db");
        select_and_draw(cx, window, &board, 2);
        assert_eq!(selected_title(cx, &board).as_deref(), Some("P70"));
        let scope = auto::Scope {
            min_score: 80,
            ..Default::default()
        };
        scope.save(&database).unwrap();
        auto::set_on(&database, true).unwrap();
        // Chrome connects, so the browser has room and tells the board.
        browser.update(cx, |browser, cx| {
            browser.connect();
            cx.notify();
        });
        cx.run_until_parked();
        let approved = browser.read_with(cx, |browser, _| browser.queue().runs().len());
        assert!(approved > 0, "Auto-apply approved a posting above the selected one");
        assert_eq!(
            selected_title(cx, &board).as_deref(),
            Some("P70"),
            "{approved} approved"
        );
    }
}
