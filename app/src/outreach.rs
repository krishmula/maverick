//! LinkedIn outreach: who to reach at each posting's company, the hiring posts worth a note, and the
//! drafts for both. The Jobs tab shows a posting's people and drafts on its card; the Posts tab
//! shows the hiring posts in four sections: found, drafted, sent and rejected.
//!
//! Approving a draft types it into LinkedIn in the user's Chrome and stops. The user clicks Send.
//! While the app is open, checks run every hour and the hiring-post sweep every two hours.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, ClipboardItem, Context, Entity, EventEmitter, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task,
    TestSupportExt as _, Window, div, px,
};
use jiff::Timestamp;
use maverick_core::bridge::{Bridge, BrowserState};
use maverick_core::email::{self, EmailRecord, EmailStatus, LookupTarget};
use maverick_core::jobs::{HiringPost, Outreach, Posting, Stage};
use maverick_core::linkedin::{self, Connection, Person, PosterCheck, Slot};
use maverick_core::mail;
use maverick_core::outreach::{self, About, Added, Check, Draft, EmailDraftTarget, ScorerPeople, Verdict};
use maverick_core::paste;
use maverick_core::platform::address_of;
use maverick_core::score::Profile;
use maverick_core::store::Store;
use tokio::runtime::Handle;

use crate::board::Search;
use crate::browser::Browser;
use crate::countdown;
use crate::motion;
use crate::ui::{self, Palette, Signal};

/// The wait after launch before the first outreach run, after the funnel's first pass.
const FIRST_RUN: Duration = Duration::from_secs(5 * 60);
const BETWEEN_RUNS: Duration = Duration::from_secs(60 * 60);
/// The sweep runs on every second run, so every two hours.
const SWEEP_EVERY: u32 = 2;

/// What the Posts tab asks of the rest of the window.
pub enum PostsEvent {
    /// A post's apply link was added to the Jobs tab, so its lists are out of date.
    JobAdded,
    /// The user wants to see this posting in the Jobs tab, by its address.
    ShowJob(String),
}

impl EventEmitter<PostsEvent> for OutreachView {}

/// A draft with what it is about, as one line.
#[derive(Clone, Debug)]
pub struct DraftRow {
    pub draft: Draft,
    pub about: String,
    pub company: String,
    pub posting_address: Option<String>,
    pub score: Option<u8>,
}

/// A slot as a sentence names it.
fn slot_name(slot: Slot) -> &'static str {
    match slot {
        Slot::Note => "connection note",
        Slot::Message => "message",
        Slot::InMail => "InMail",
        Slot::Email => "email",
    }
}

/// The slot a draft is in, as its card labels it.
pub fn slot_label(draft: &Draft) -> String {
    match draft.slot {
        Slot::Note => format!("connection note · {} chars", draft.text.chars().count()),
        Slot::Message => "message".to_owned(),
        Slot::InMail => format!("inmail · subject: {}", draft.subject.as_deref().unwrap_or("none")),
        Slot::Email => format!("email · subject: {}", draft.subject.as_deref().unwrap_or("none")),
    }
}

/// The color a check's verdict shows in: people found, a lookup still to do, or no one.
pub fn verdict_signal(verdict: Verdict) -> Signal {
    match verdict {
        Verdict::Connection | Verdict::TeamMember | Verdict::HiringManager => Signal::Done,
        Verdict::Deferred => Signal::Yours,
        Verdict::Cold => Signal::Failed,
    }
}

/// One person as a line: name, title and connection degree.
pub fn person_line(person: &Person) -> String {
    let mut line = person.name.clone();
    if !person.title.is_empty() {
        line.push_str(", ");
        line.push_str(&person.title);
    }
    if let Some(degree) = &person.degree {
        line.push_str(" · ");
        line.push_str(degree);
    }
    line
}

/// Where a draft stands, as a card or a job's row says it.
pub fn draft_state(status: Outreach) -> (Signal, &'static str) {
    match status {
        Outreach::Drafted => (Signal::Model, "drafted"),
        Outreach::Typed => (Signal::Yours, "typed, click send in chrome"),
        Outreach::Sent => (Signal::Done, "sent"),
        Outreach::Replied => (Signal::Done, "replied"),
        Outreach::Skipped | Outreach::NotStarted => (Signal::Failed, "skipped"),
    }
}

/// Where a hiring post without a draft in Maverick stands.
pub fn post_state(status: Outreach) -> (Signal, &'static str) {
    match status {
        Outreach::NotStarted => (Signal::Yours, "no draft"),
        Outreach::Drafted | Outreach::Typed => (Signal::Model, "drafted elsewhere"),
        Outreach::Sent => (Signal::Done, "sent"),
        Outreach::Replied => (Signal::Done, "replied"),
        Outreach::Skipped => (Signal::Failed, "rejected"),
    }
}

/// Where a hiring post's author works, read from their headline, and whether that is the hiring company.
fn works_at(headline: Option<&str>, company: &str) -> (String, bool) {
    let Some(headline) = headline.filter(|headline| !headline.trim().is_empty()) else {
        return ("works at: not read yet".into(), false);
    };
    let employers = linkedin::headline_employers(headline);
    if employers.is_empty() {
        // No employer named, so the headline itself is the best clue, such as "Technical Recruiter".
        return (format!("works at: none named · {headline}"), false);
    }
    let there = linkedin::poster_check(headline, company) == PosterCheck::WorksThere;
    (format!("works at {}", employers.join(", ")), there)
}

/// A link as the user reads it: without its scheme or `www.`.
fn shown_address(link: &str) -> String {
    let bare = link.split_once("://").map_or(link, |(_, rest)| rest);
    bare.strip_prefix("www.").unwrap_or(bare).to_owned()
}

/// Which hiring posts the Posts tab lists. A post with a draft in Maverick is where its draft is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PostsSection {
    /// Posts with no draft yet: the queue the user drafts from or rejects.
    Found,
    /// Posts with a note drafted or typed, waiting on the user's approval or Send.
    Drafted,
    /// Posts whose note went out, and those that got a reply.
    Sent,
    /// Posts the user or the sweep rejected. They can be restored.
    Rejected,
}

impl PostsSection {
    const ALL: [Self; 4] = [Self::Found, Self::Drafted, Self::Sent, Self::Rejected];

    pub fn of(status: Outreach) -> Self {
        match status {
            Outreach::NotStarted => Self::Found,
            Outreach::Drafted | Outreach::Typed => Self::Drafted,
            Outreach::Sent | Outreach::Replied => Self::Sent,
            Outreach::Skipped => Self::Rejected,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Found => "found",
            Self::Drafted => "drafted",
            Self::Sent => "sent",
            Self::Rejected => "rejected",
        }
    }

    /// The heading over the posts in this section that have no draft in Maverick, when drafts come first.
    fn without_a_draft(self) -> &'static str {
        match self {
            Self::Found => "found, no draft",
            Self::Drafted => "drafted outside maverick",
            Self::Sent => "sent outside maverick",
            Self::Rejected => "rejected before a draft",
        }
    }

    fn empty(self) -> &'static str {
        match self {
            Self::Found => {
                "Nothing new. Every two hours the sweep reads LinkedIn for hiring posts and drafts a note for \
                 the ones that fit. Paste a post's link above to add one yourself."
            }
            Self::Drafted => "No drafts waiting. Draft a note from a found post.",
            Self::Sent => "No notes sent yet. A note lands here once you mark it sent.",
            Self::Rejected => "Nothing rejected. A post you reject lands here, out of the queue.",
        }
    }
}

/// A draft this many seconds old or newer types in when it is first shown.
const FRESH_DRAFT_SECS: i64 = 20;

/// How many scheduled runs from now the next sweep is, when `run` runs have gone before.
fn runs_until_sweep(run: u32) -> u32 {
    match run % SWEEP_EVERY {
        0 => 1,
        past => SWEEP_EVERY - past + 1,
    }
}

/// The most hiring posts without a draft that one section lists.
const FOUND_SHOWN: usize = 100;

/// Reads the checks, the drafts with the postings and posts they are about, and the hiring posts
/// with no draft, newest first.
fn rows(store: &Store, found_at: &mut Vec<Timestamp>) -> (Vec<Check>, Vec<DraftRow>, Vec<HiringPost>) {
    let postings: Vec<Posting> = store.postings().unwrap_or_default();
    let posts: Vec<HiringPost> = store.hiring_posts().unwrap_or_default();
    *found_at = posts.iter().map(|post| post.found_at).collect();
    let posting_of = |link: &str| postings.iter().find(|posting| posting.link == link);
    let checks = store.checks().unwrap_or_default();
    let drafts: Vec<DraftRow> = store
        .drafts()
        .unwrap_or_default()
        .into_iter()
        .map(|draft| {
            let (about, company, posting_address, score) = match &draft.about {
                About::Posting(link) => match posting_of(link) {
                    Some(posting) => (
                        format!("{} at {}", posting.title, posting.company),
                        posting.company.clone(),
                        posting.address.clone(),
                        posting.score,
                    ),
                    None => (link.clone(), String::new(), None, None),
                },
                About::Post(link) => match posts.iter().find(|post| &post.post_link == link) {
                    Some(post) => (
                        format!("{} at {} · post", post.role, post.company),
                        post.company.clone(),
                        None,
                        Some(post.score),
                    ),
                    None => (link.clone(), String::new(), None, None),
                },
            };
            DraftRow {
                draft,
                about,
                company,
                posting_address,
                score,
            }
        })
        .collect();
    let drafted: HashSet<&str> = drafts
        .iter()
        .filter_map(|row| match &row.draft.about {
            About::Post(link) => Some(link.as_str()),
            About::Posting(_) => None,
        })
        .collect();
    let found = posts
        .iter()
        .filter(|post| !drafted.contains(post.post_link.as_str()))
        .cloned()
        .collect();
    (checks, drafts, found)
}

/// A row that can have work of its own: a posting's check on the left, or a draft on the right.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RowKey {
    /// One person a posting's check found: the posting's link and the person's profile address.
    Person(String, String),
    /// One person a posting's scorer note names: the posting's link and the person's name.
    Named(String, String),
    Draft(i64),
    /// A hiring post with no draft, by its link.
    Post(String),
    /// Drafting an email to a person about a posting or post: `(about link, recipient email)`.
    EmailDraft(String, String),
    /// The box that adds a post by its link.
    Add,
    /// Adding a hiring post's apply link to the Jobs tab, by the post's link.
    Job(String),
}

/// Extra context needed to draft an email right from an `email_badge`.
#[derive(Clone, Debug)]
struct EmailDraftContext {
    about: About,
    headline: String,
    team: Option<String>,
}

/// Where a person at a posting came from, which says how a draft to them is made.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Source {
    /// The posting's outreach check, which always found a profile to draft to.
    Check,
    /// The scorer's outreach note. A person it gives no profile link for is looked up when drafted to.
    Scorer,
}

/// What a row's own work is doing or did, shown on that row.
#[derive(Clone, Debug, PartialEq)]
pub enum RowState {
    /// Running, such as "drafting…". The row's button is disabled meanwhile.
    Working(String),
    Done(String),
    Failed(String),
}

/// What a row's work leaves behind: what to say, and a draft to outline.
#[derive(Debug)]
pub struct Finished {
    pub said: String,
    pub draft: Option<i64>,
}

impl Finished {
    fn said(said: impl Into<String>) -> Self {
        Self {
            said: said.into(),
            draft: None,
        }
    }
}

pub struct OutreachView {
    browser: Entity<Browser>,
    background: Handle,
    database: Option<PathBuf>,
    answers: Option<PathBuf>,
    checks: Vec<Check>,
    /// The scorer notes read so far, by posting link.
    scorer: HashMap<String, ScorerPeople>,
    /// Scorer notes being read now, and why a read failed, by posting link.
    scorer_reads: HashMap<String, Option<String>>,
    drafts: Vec<DraftRow>,
    /// The hiring posts that have no draft, newest first.
    found: Vec<HiringPost>,
    /// Discovery times include posts that already have a draft.
    found_at: Vec<Timestamp>,
    /// What each hiring post's page showed when Maverick read it, by post link.
    readings: HashMap<String, linkedin::Post>,
    /// Every hiring post, by post link.
    posts: HashMap<String, HiringPost>,
    /// The hiring post open in the side pane, by its link.
    selected: Option<String>,
    /// The Jobs tab posting each post's apply link became, by post link.
    added_jobs: HashMap<String, String>,
    /// Each posting's `(company, address)` by posting link, for email lookups.
    posting_meta: HashMap<String, (String, Option<String>)>,
    /// Cached email lookups for every tracked person, keyed by `email::person_key`.
    emails: HashMap<String, EmailRecord>,
    /// The user's imported LinkedIn connections, for tiering connected teammates and company folks.
    connections: Vec<Connection>,
    /// Person keys whose email lookup is currently running.
    email_finding: HashSet<String>,
    /// Last email lookup failure by person key, cleared on retry or success.
    email_errors: HashMap<String, String>,
    /// Posting links whose bulk email lookup is currently running.
    posting_email_finding: HashSet<String>,
    /// The email address most recently copied to the clipboard, for brief button feedback.
    copied_email: Option<String>,
    section: PostsSection,
    /// The search box over every section, and what it asks for.
    search: Entity<InputState>,
    query: Search,
    /// The box a post's link is pasted into to add it.
    adder: Entity<InputState>,
    /// The draft open in the editor.
    editing: Option<i64>,
    editor: Entity<TextareaState>,
    /// The check-and-sweep run going now, if any.
    working: Option<String>,
    /// What the last check-and-sweep run left to say, and whether it worked.
    said: Option<(Signal, String)>,
    /// Each row's own work. Rows work independently, so a click on one never waits on another.
    row_states: HashMap<RowKey, RowState>,
    /// The draft a row's work just made or changed, outlined so the user sees where it went.
    outlined: Option<i64>,
    /// Chrome has one active tab, so drafts are typed one at a time; the rest wait their turn.
    typing: Arc<tokio::sync::Mutex<()>>,
    /// When each fresh draft was first shown, so it types in once.
    drafted: motion::Seen,
    /// The wait for the next scheduled sweep, so an empty Found section can show it running down.
    next_sweep: Option<countdown::Wait>,
    _schedule: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl OutreachView {
    pub fn new(
        browser: Entity<Browser>,
        answers: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let background = browser.read(cx).background();
        let database = browser.read(cx).database();
        let editor = cx.new(|cx| TextareaState::new(window, cx).auto_grow(3, 10));
        let search = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Search: stripe, openai")
                .clean_on_escape()
        });
        let adder = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Paste a LinkedIn post link to add it")
                .clean_on_escape()
        });
        let _subscriptions = vec![
            cx.subscribe_in(&search, window, |this, input, event: &InputEvent, _, cx| {
                if let InputEvent::Change = event {
                    this.query = Search::new(&input.read(cx).value());
                    cx.notify();
                }
            }),
            cx.subscribe_in(&adder, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.add_post(window, cx);
                }
            }),
        ];
        let mut view = Self {
            browser,
            background,
            database,
            answers,
            checks: Vec::new(),
            scorer: HashMap::new(),
            scorer_reads: HashMap::new(),
            drafts: Vec::new(),
            found: Vec::new(),
            found_at: Vec::new(),
            readings: HashMap::new(),
            posts: HashMap::new(),
            selected: None,
            added_jobs: HashMap::new(),
            posting_meta: HashMap::new(),
            emails: HashMap::new(),
            connections: Vec::new(),
            email_finding: HashSet::new(),
            email_errors: HashMap::new(),
            posting_email_finding: HashSet::new(),
            copied_email: None,
            section: PostsSection::Found,
            search,
            query: Search::default(),
            adder,
            editing: None,
            editor,
            working: None,
            said: None,
            row_states: HashMap::new(),
            outlined: None,
            typing: Arc::new(tokio::sync::Mutex::new(())),
            drafted: motion::Seen::default(),
            next_sweep: None,
            _schedule: None,
            _subscriptions,
        };
        view.reload();
        // Sync free local emails (Connections.csv + read hiring posts) once off the UI thread.
        if let Some(database) = view.database.clone() {
            let sync = view.background.spawn(async move {
                let store = Store::open(&database).ok()?;
                let added = store.sync_local_emails(Timestamp::now()).ok()?;
                (added > 0).then(|| store.person_emails().ok()).flatten()
            });
            cx.spawn_in(window, async move |this, cx| {
                if let Ok(Some(emails)) = sync.await {
                    this.update(cx, |this, cx| {
                        this.emails = emails;
                        cx.notify();
                    })
                    .ok();
                }
            })
            .detach();
        }
        // Drafts waiting on the user's approval or Send come first; with none, the queue of found posts.
        let drafted = view.drafts.iter().any(|row| {
            matches!(row.draft.about, About::Post(_)) && PostsSection::of(row.draft.status) == PostsSection::Drafted
        });
        if drafted {
            view.section = PostsSection::Drafted;
        }
        view
    }

    /// Hiring-post drafts waiting for the user's decision, for the bar.
    pub fn waiting(&self) -> usize {
        self.drafts
            .iter()
            .filter(|row| matches!(row.draft.about, About::Post(_)) && row.draft.status == Outreach::Drafted)
            .count()
    }

    /// The check for the posting at `link`, if one ran.
    pub fn check(&self, link: &str) -> Option<&Check> {
        self.checks.iter().find(|check| check.posting_link == link)
    }

    /// The links of the postings with someone to reach, found by a check or named in a scorer note.
    pub fn reachable(&self) -> HashSet<String> {
        let checked = self
            .checks
            .iter()
            .filter(|check| check.verdict.found_people())
            .map(|check| &check.posting_link);
        let named = self
            .scorer
            .values()
            .filter(|read| !read.people.is_empty())
            .map(|read| &read.posting_link);
        checked.chain(named).cloned().collect()
    }

    /// Where the newest live draft for the posting at `link` stands. A skipped one counts only when it is the only one.
    pub fn draft_status(&self, link: &str) -> Option<Outreach> {
        let about = About::Posting(link.to_owned());
        let mut drafts: Vec<&Draft> = self
            .drafts
            .iter()
            .map(|row| &row.draft)
            .filter(|draft| draft.about == about)
            .collect();
        drafts.sort_by_key(|draft| (draft.status != Outreach::Skipped, draft.id));
        drafts.last().map(|draft| draft.status)
    }

    /// True while a draft is open in the editor, so the keys typed there are not shortcuts.
    pub fn is_editing(&self) -> bool {
        self.editing.is_some()
    }

    pub fn reload(&mut self) {
        let store = self
            .database
            .as_deref()
            .filter(|path| path.is_file())
            .and_then(|path| Store::open(path).ok());
        if let Some(store) = store {
            (self.checks, self.drafts, self.found) = rows(&store, &mut self.found_at);
            self.readings = store.post_readings().unwrap_or_default();
            self.posts = store
                .hiring_posts()
                .unwrap_or_default()
                .into_iter()
                .map(|post| (post.post_link.clone(), post))
                .collect();
            self.posting_meta = store
                .postings()
                .unwrap_or_default()
                .into_iter()
                .map(|posting| (posting.link, (posting.company, posting.address)))
                .collect();
            self.emails = store.person_emails().unwrap_or_default();
            self.connections = store.connections().unwrap_or_default();
            self.scorer = store
                .scorer_people()
                .unwrap_or_default()
                .into_iter()
                .map(|read| (read.posting_link.clone(), read))
                .collect();
        }
    }

    fn bridge(&self, cx: &Context<Self>) -> Option<Arc<Bridge>> {
        let browser = self.browser.read(cx);
        matches!(browser.state(), BrowserState::Connected { .. }).then(|| browser.bridge())
    }

    fn profile(&self) -> Result<Profile, String> {
        let file = self
            .answers
            .as_deref()
            .ok_or("This system has no application data directory.")?;
        Profile::load(file)
    }

    /// Runs a check-and-sweep on the background runtime, then reloads and shows what it said at the
    /// top of the drafts. Only one runs at a time; its button is hidden meanwhile, and the schedule
    /// skips a turn while one runs.
    fn run(
        &mut self,
        doing: impl Into<String>,
        work: impl Future<Output = Result<String, String>> + Send + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.working.is_some() {
            return;
        }
        self.working = Some(doing.into());
        self.said = None;
        cx.notify();
        let done = self.background.spawn(work);
        cx.spawn_in(window, async move |this, cx| {
            let said = match done.await {
                Ok(Ok(line)) => (Signal::Done, line),
                Ok(Err(error)) => (Signal::Failed, error),
                Err(stopped) => (Signal::Failed, stopped.to_string()),
            };
            this.update(cx, |this, cx| {
                this.working = None;
                this.said = Some(said);
                this.reload();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// What `key`'s row is doing or did.
    #[cfg(test)]
    pub fn row_state(&self, key: &RowKey) -> Option<&RowState> {
        self.row_states.get(key)
    }

    fn row_failed(&mut self, key: RowKey, why: impl Into<String>, cx: &mut Context<Self>) {
        self.row_states.insert(key, RowState::Failed(why.into()));
        cx.notify();
    }

    /// Runs one row's work on the background runtime. The row shows `doing` at once and then what
    /// came of it. Rows run side by side; only the same row cannot start twice.
    pub fn run_row(
        &mut self,
        key: RowKey,
        doing: impl Into<String>,
        work: impl Future<Output = Result<Finished, String>> + Send + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.row_states.get(&key), Some(RowState::Working(_))) {
            return;
        }
        self.row_states.insert(key.clone(), RowState::Working(doing.into()));
        cx.notify();
        let done = self.background.spawn(work);
        cx.spawn_in(window, async move |this, cx| {
            let outcome = done.await.unwrap_or_else(|stopped| Err(stopped.to_string()));
            this.update(cx, |this, cx| {
                let (key, state) = match outcome {
                    Ok(finished) => {
                        if finished.draft.is_some() {
                            this.outlined = finished.draft;
                        }
                        // A post with a draft leaves the found list, so its draft's card says what happened.
                        let key = match (key, finished.draft) {
                            (RowKey::Post(post), Some(draft)) => {
                                this.row_states.remove(&RowKey::Post(post));
                                RowKey::Draft(draft)
                            }
                            (key, _) => key,
                        };
                        (key, RowState::Done(finished.said))
                    }
                    Err(why) => (key, RowState::Failed(why)),
                };
                this.row_states.insert(key, state);
                this.reload();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn database_or_fail(&mut self, cx: &mut Context<Self>) -> Option<PathBuf> {
        if self.database.is_none() {
            self.said = Some((Signal::Failed, "This system has no application data directory.".into()));
            cx.notify();
        }
        self.database.clone()
    }

    /// A disabled button face for a row whose work is running, in the model's color.
    fn pending(id: String, doing: &str, palette: &Palette) -> impl IntoElement + use<> {
        div()
            .id(SharedString::from(id))
            .test_support()
            .role(gpui_kit::Role::Button)
            .aria_label(doing.to_owned())
            .child(ui::boxed(doing, palette.signal(Signal::Model)))
    }

    /// The line under a row that says what its work came to.
    fn row_said(&self, key: &RowKey, id: String, palette: &Palette) -> Option<impl IntoElement + use<>> {
        let (signal, text) = match self.row_states.get(key)? {
            RowState::Working(_) => return None,
            RowState::Done(text) => (Signal::Done, text.clone()),
            RowState::Failed(text) => (Signal::Failed, text.clone()),
        };
        Some(
            h_flex()
                .id(SharedString::from(id))
                .test_support()
                .role(gpui_kit::Role::Label)
                .aria_label(text.clone())
                .w_full()
                .min_w_0()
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
                ),
        )
    }

    fn database_for(&mut self, key: &RowKey, cx: &mut Context<Self>) -> Option<PathBuf> {
        if self.database.is_none() {
            self.row_failed(key.clone(), "This system has no application data directory.", cx);
        }
        self.database.clone()
    }

    /// The user's profile from answers.json, or `None` after saying on the row why it could not be read.
    fn profile_for(&mut self, key: &RowKey, cx: &mut Context<Self>) -> Option<Profile> {
        match self.profile() {
            Ok(profile) => Some(profile),
            Err(error) => {
                self.row_failed(key.clone(), format!("Could not read your answers: {error}"), cx);
                None
            }
        }
    }

    /// Types an approved draft in the user's Chrome. It stops before Send.
    fn approve(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let key = RowKey::Draft(id);
        let Some(database) = self.database_for(&key, cx) else {
            return;
        };
        let Some(bridge) = self.bridge(cx) else {
            self.row_failed(key, "Chrome is not connected, so nothing was typed.", cx);
            return;
        };
        let typing = self.typing.clone();
        // The resume goes into a message or an InMail. Without an answers file, the draft is still typed.
        let answers_resume = match self.answers.as_deref().map(maverick_core::resumes::answers_resume) {
            Some(Err(error)) => {
                self.row_failed(key, format!("{error} Nothing was typed."), cx);
                return;
            }
            Some(Ok(resume)) => resume,
            None => None,
        };
        self.run_row(
            key,
            "typing in chrome…",
            async move {
                // Another draft may be typing; this one waits for the tab to be free.
                let _turn = typing.lock().await;
                let typed = outreach::type_approved(&database, bridge, id, answers_resume.as_deref()).await?;
                Ok(Finished::said(typed.said()))
            },
            window,
            cx,
        );
    }

    fn set_status(&mut self, id: i64, status: Outreach, cx: &mut Context<Self>) {
        let key = RowKey::Draft(id);
        let Some(database) = self.database_for(&key, cx) else {
            return;
        };
        let saved = Store::open(&database).and_then(|mut store| store.set_draft_status(id, status, Timestamp::now()));
        match saved {
            Ok(()) => {
                self.row_states.remove(&key);
            }
            Err(error) => self.row_failed(key, error.to_string(), cx),
        }
        self.reload();
        cx.notify();
    }

    /// Puts a skipped or typed draft back to waiting for approval. Nothing else changes.
    fn reset(&mut self, id: i64, cx: &mut Context<Self>) {
        let key = RowKey::Draft(id);
        let Some(database) = self.database_for(&key, cx) else {
            return;
        };
        let reset = Store::open(&database)
            .map_err(|error| error.to_string())
            .and_then(|store| store.reset_draft(id, Timestamp::now()));
        let state = match reset {
            Ok(()) => RowState::Done("Back to waiting for your approval.".into()),
            Err(why) => RowState::Failed(why),
        };
        self.row_states.insert(key, state);
        self.reload();
        cx.notify();
    }

    fn edit(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.drafts.iter().find(|row| row.draft.id == id) else {
            return;
        };
        let text = row.draft.text.clone();
        self.editor.update(cx, |editor, cx| editor.set_value(text, window, cx));
        self.editing = Some(id);
        cx.notify();
    }

    fn save_edit(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.editing else {
            return;
        };
        let key = RowKey::Draft(id);
        let Some(database) = self.database_for(&key, cx) else {
            return;
        };
        let Some(row) = self.drafts.iter().find(|row| row.draft.id == id) else {
            return;
        };
        let text = self.editor.read(cx).value().to_string();
        let state = match outreach::check_draft(&text, row.draft.slot) {
            Ok(text) => {
                self.editing = None;
                match Store::open(&database).and_then(|store| store.set_draft_text(id, &text, Timestamp::now())) {
                    Ok(()) => RowState::Done("Draft saved.".into()),
                    Err(error) => RowState::Failed(error.to_string()),
                }
            }
            Err(why) => RowState::Failed(format!("Not saved: {why}.")),
        };
        self.row_states.insert(key, state);
        self.reload();
        cx.notify();
    }

    /// Drafts a note to one person a posting's check found. Their row shows "drafting…", then where
    /// the draft went.
    fn draft_for(&mut self, posting_link: String, person: String, window: &mut Window, cx: &mut Context<Self>) {
        let key = RowKey::Person(posting_link.clone(), person.clone());
        let Some(database) = self.database_for(&key, cx) else {
            return;
        };
        let Some(profile) = self.profile_for(&key, cx) else {
            return;
        };
        self.run_row(
            key,
            "drafting…",
            async move {
                let draft = outreach::draft_for_check(&database, &profile, &posting_link, &person).await?;
                Ok(Finished {
                    said: format!(
                        "Drafted a {} to {}. It is below, outlined.",
                        slot_name(draft.slot),
                        draft.person
                    ),
                    draft: Some(draft.id),
                })
            },
            window,
            cx,
        );
    }

    /// Drafts a note to one person a posting's scorer note names. Their profile is looked up first
    /// when the note gives no link for them.
    fn draft_for_named(&mut self, posting_link: String, person: Person, window: &mut Window, cx: &mut Context<Self>) {
        let key = RowKey::Named(posting_link.clone(), person.name.clone());
        let Some(database) = self.database_for(&key, cx) else {
            return;
        };
        let Some(profile) = self.profile_for(&key, cx) else {
            return;
        };
        let bridge = self.bridge(cx);
        let doing = if person.profile_url.is_some() {
            "drafting…"
        } else {
            "finding profile…"
        };
        self.run_row(
            key,
            doing,
            async move {
                let draft =
                    outreach::draft_for_scorer(&database, &profile, bridge, &posting_link, &person.name).await?;
                Ok(Finished {
                    said: format!(
                        "Drafted a {} to {}. It is below, outlined.",
                        slot_name(draft.slot),
                        draft.person
                    ),
                    draft: Some(draft.id),
                })
            },
            window,
            cx,
        );
    }

    /// Reads the people in a posting's scorer note with the model, once per note, in the background.
    fn read_scorer_note(&mut self, link: &str, note: String, cx: &mut Context<Self>) {
        let Some(database) = self.database.clone() else {
            return;
        };
        self.scorer_reads.insert(link.to_owned(), None);
        let posting_link = link.to_owned();
        let done = self
            .background
            .spawn(async move { outreach::scorer_people(&database, &posting_link, &note).await });
        let link = link.to_owned();
        cx.spawn(async move |this, cx| {
            let outcome = done.await.unwrap_or_else(|stopped| Err(stopped.to_string()));
            this.update(cx, |this, cx| {
                match outcome {
                    Ok(_) => {
                        this.scorer_reads.remove(&link);
                        this.reload();
                    }
                    Err(why) => {
                        this.scorer_reads.insert(link, Some(why));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// What the scorer wrote about whom to reach, with a row for each person it names, which can be
    /// reached like the people a check finds. `None` when the scorer wrote nothing about it.
    pub fn scorer_section(
        &mut self,
        link: &str,
        note: &[String],
        palette: &Palette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if note.is_empty() {
            return None;
        }
        let joined = note.join("; ");
        let read = self.scorer.get(link).filter(|read| read.note == joined).cloned();
        let reading = self.scorer_reads.get(link).cloned();
        if read.is_none() && reading.is_none() {
            self.read_scorer_note(link, joined, cx);
        }
        let drafts: Vec<&DraftRow> = self
            .drafts
            .iter()
            .filter(|row| row.draft.about == About::Posting(link.to_owned()))
            .collect();
        let people: Vec<AnyElement> = read
            .iter()
            .flat_map(|read| &read.people)
            .map(|person| self.person_row(link, person, &drafts, Signal::Done, Source::Scorer, palette, cx))
            .collect();
        let state = match (&read, reading) {
            (Some(_), _) => None,
            (None, Some(Some(why))) => Some(
                div()
                    .text_size(px(12.))
                    .text_color(palette.signal(Signal::Failed))
                    .child(SharedString::from(format!(
                        "Could not read the people in this note: {why}"
                    ))),
            ),
            (None, _) => Some(
                div()
                    .text_size(px(12.))
                    .text_color(palette.signal(Signal::Model))
                    .child("reading the people in this note…"),
            ),
        };
        Some(
            v_flex()
                .id(SharedString::from(format!("scorer-{link}")))
                .gap(px(6.))
                .pb(px(12.))
                .mb(px(12.))
                .border_b_1()
                .border_color(palette.line)
                .child(
                    ui::caps("scorer's outreach note")
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(palette.muted),
                )
                .children(people)
                .children(note.iter().enumerate().map(|(ix, item)| {
                    div()
                        .text_size(px(12.))
                        .line_height(px(17.))
                        .text_color(palette.muted)
                        .child(ui::selectable(format!("scorer-outreach-{ix}"), item))
                }))
                .children(state)
                .into_any_element(),
        )
    }

    /// Rewrites a waiting draft as an InMail, or an InMail back as a connection note.
    fn switch_form(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let key = RowKey::Draft(id);
        let Some(database) = self.database_for(&key, cx) else {
            return;
        };
        let Some(profile) = self.profile_for(&key, cx) else {
            return;
        };
        self.run_row(
            key,
            "rewriting…",
            async move {
                let draft = outreach::redraft(&database, &profile, id).await?;
                Ok(Finished {
                    said: match draft.slot {
                        Slot::InMail => {
                            "Rewritten as an InMail. Read it before you approve; sending it uses a credit.".into()
                        }
                        _ => "Rewritten as a connection note.".into(),
                    },
                    draft: Some(draft.id),
                })
            },
            window,
            cx,
        );
    }

    /// Drafts a message to the author of a found hiring post. Maverick reads the post in Chrome
    /// when the store does not hold it.
    fn draft_post(&mut self, post_link: String, window: &mut Window, cx: &mut Context<Self>) {
        let key = RowKey::Post(post_link.clone());
        let Some(database) = self.database_for(&key, cx) else {
            return;
        };
        let Some(profile) = self.profile_for(&key, cx) else {
            return;
        };
        let bridge = self.bridge(cx);
        self.run_row(
            key,
            "reading and drafting…",
            async move {
                let made = outreach::draft_for_post(&database, &profile, bridge, &post_link).await?;
                let form = match made.draft.slot {
                    Slot::InMail => "an InMail",
                    Slot::Note => "a connection note",
                    Slot::Message => "a message",
                    Slot::Email => "an email",
                };
                let mut said = format!("Drafted {form} to {}.", made.draft.person);
                if let Some(why) = made.credits_unread {
                    said.push_str(&format!(
                        " Your InMail credits could not be read ({why}), so it is a connection note."
                    ));
                }
                Ok(Finished {
                    said,
                    draft: Some(made.draft.id),
                })
            },
            window,
            cx,
        );
    }

    /// Moves a hiring post with no draft to `outreach`: rejected out of the queue, or back into it.
    fn set_post(&mut self, link: String, outreach: Outreach, said: &str, cx: &mut Context<Self>) {
        let key = RowKey::Post(link.clone());
        let Some(database) = self.database_for(&key, cx) else {
            return;
        };
        let state = match Store::open(&database).and_then(|store| store.set_post_outreach(&link, outreach)) {
            Ok(()) => RowState::Done(said.to_owned()),
            Err(error) => RowState::Failed(error.to_string()),
        };
        self.row_states.insert(key, state);
        self.reload();
        cx.notify();
    }

    /// Adds the post whose link is in the add box: Maverick reads it in Chrome and keeps it as found.
    fn add_post(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let key = RowKey::Add;
        if matches!(self.row_states.get(&key), Some(RowState::Working(_))) {
            return;
        }
        let pasted = self.adder.read(cx).value().to_string();
        if let Err(why) = outreach::pasted_post_link(&pasted) {
            self.row_failed(key, why, cx);
            return;
        }
        let Some(database) = self.database_for(&key, cx) else {
            return;
        };
        let Some(profile) = self.profile_for(&key, cx) else {
            return;
        };
        let bridge = self.bridge(cx);
        self.row_states
            .insert(key.clone(), RowState::Working("reading the post…".into()));
        cx.notify();
        let done = self
            .background
            .spawn(async move { outreach::add_post(&database, &profile, bridge, &pasted).await });
        cx.spawn_in(window, async move |this, cx| {
            let outcome = done.await.unwrap_or_else(|stopped| Err(stopped.to_string()));
            this.update_in(cx, |this, window, cx| {
                let state = match outcome {
                    Ok(Added::New(post)) => {
                        this.adder.update(cx, |input, cx| input.set_value("", window, cx));
                        this.section = PostsSection::Found;
                        RowState::Done(format!(
                            "Added {} at {}, posted by {}. It is at the top of found.",
                            post.role, post.company, post.poster
                        ))
                    }
                    Ok(Added::Known(post)) => {
                        this.adder.update(cx, |input, cx| input.set_value("", window, cx));
                        this.reload();
                        let section = this.section_of(&post);
                        this.section = section;
                        RowState::Done(format!(
                            "Maverick already has this post ({} at {}), under {}.",
                            post.role,
                            post.company,
                            section.name()
                        ))
                    }
                    Err(why) => RowState::Failed(why),
                };
                this.row_states.insert(RowKey::Add, state);
                this.reload();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The section a hiring post is listed in: where its draft is, or where it stands without one.
    fn section_of(&self, post: &HiringPost) -> PostsSection {
        let about = About::Post(post.post_link.clone());
        let draft = self.drafts.iter().find(|row| row.draft.about == about);
        PostsSection::of(draft.map_or(post.outreach, |row| row.draft.status))
    }

    /// One outreach run: checks every posting that needs one, then, when `sweep`, the hiring posts.
    fn run_now(&mut self, sweep: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(database) = self.database_or_fail(cx) else {
            return;
        };
        let bridge = self.bridge(cx);
        let profile = self.profile();
        let doing = if sweep {
            "checking postings and sweeping hiring posts"
        } else {
            "checking postings"
        };
        self.run(
            doing,
            async move {
                let mut lines = vec![
                    outreach::check_postings(&database, bridge.clone(), &[])
                        .await?
                        .summary(),
                ];
                if sweep {
                    let bridge = bridge.ok_or("Chrome is not connected, so the hiring-post sweep did not run.")?;
                    let swept = outreach::sweep(&database, &profile?, bridge).await?;
                    if let Some(notice) = crate::notify::post_drafts(swept.drafted) {
                        crate::notify::post(notice);
                    }
                    lines.push(swept.summary());
                }
                Ok(lines.join("; "))
            },
            window,
            cx,
        );
    }

    /// Runs outreach a few minutes after launch and then hourly in daytime hours, sweeping every second time.
    pub fn start_schedule(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.next_sweep = Some(countdown::Wait::lasting(FIRST_RUN));
        self._schedule = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(FIRST_RUN).await;
            let mut run = 0u32;
            loop {
                let looked = this.update_in(cx, |this, window, cx| {
                    if maverick_core::funnel::in_hours(Timestamp::now()) {
                        let sweep = run.is_multiple_of(SWEEP_EVERY);
                        run += 1;
                        this.run_now(sweep, window, cx);
                    }
                    this.next_sweep = Some(countdown::Wait::lasting(BETWEEN_RUNS * runs_until_sweep(run)));
                });
                if looked.is_err() {
                    break;
                }
                cx.background_executor().timer(BETWEEN_RUNS).await;
            }
        }));
    }

    /// A posting's outreach on the Jobs tab: Hiring Manager, Team, and three LinkedIn reach-out
    /// tiers (connected on this team, not connected on this team, general people at the company),
    /// plus any drafts.
    pub fn posting_section(
        &self,
        link: &str,
        verdict_team: Option<&str>,
        palette: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let check = self.check(link);
        let team = check
            .and_then(|check| check.team.as_deref())
            .map(str::trim)
            .filter(|team| !team.is_empty())
            .or_else(|| verdict_team.map(str::trim).filter(|team| !team.is_empty()));
        let (company, posting_address) = self
            .posting_meta
            .get(link)
            .cloned()
            .unwrap_or_else(|| (String::new(), None));
        let tiers = outreach::reach_tiers(check, team, &company, &self.connections);
        let drafts: Vec<&DraftRow> = self
            .drafts
            .iter()
            .filter(|row| row.draft.about == About::Posting(link.to_owned()))
            .collect();
        let cards: Vec<AnyElement> = drafts
            .iter()
            .map(|row| self.draft_card(row, palette, cx).into_any_element())
            .collect();
        let missing_targets: Vec<LookupTarget> = tiers
            .all_people()
            .filter(|person| {
                !self
                    .email_for(person.profile_url.as_deref(), &person.name, &company)
                    .is_some_and(|record| record.status == EmailStatus::Verified && record.has_email())
            })
            .map(|person| LookupTarget {
                name: person.name.clone(),
                company: company.clone(),
                profile_url: person.profile_url.clone(),
                post_link: None,
                posting_address: posting_address.clone(),
                extra_text: None,
            })
            .collect();
        let bulk_email: Option<AnyElement> = if self.posting_email_finding.contains(link) {
            Some(Self::pending(format!("finding-emails-{link}"), "finding emails…", palette).into_any_element())
        } else if !missing_targets.is_empty() {
            let posting_link = link.to_owned();
            Some(
                ui::button(
                    SharedString::from(format!("find-emails-{link}")),
                    "Find emails for all people listed",
                    ui::quiet_face("find emails", palette),
                )
                .tip("Search Connections, Apollo/Hunter, LinkedIn Contact Info, GitHub, and company patterns.")
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.find_emails_for_posting(posting_link.clone(), missing_targets.clone(), window, cx)
                }))
                .into_any_element(),
            )
        } else {
            None
        };

        let status_header: AnyElement = match check {
            Some(check) => {
                let signal = verdict_signal(check.verdict);
                let label = match (check.verdict, &check.team) {
                    (Verdict::Deferred, Some(_)) => "team named, lookup deferred".to_owned(),
                    (verdict, _) => verdict.label().to_lowercase(),
                };
                h_flex()
                    .id(SharedString::from(format!("check-{link}")))
                    .test_support()
                    .role(gpui_kit::Role::Label)
                    .aria_label(check.summary())
                    .gap(px(6.))
                    .child(
                        ui::caps("outreach")
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(palette.muted),
                    )
                    .child(ui::chip(signal, label, palette))
                    .child(div().flex_1())
                    .children(bulk_email)
                    .into_any_element()
            }
            None => h_flex()
                .gap(px(6.))
                .child(
                    ui::caps("outreach")
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(palette.muted),
                )
                .child(ui::boxed("not checked yet", palette.faint))
                .child(div().flex_1())
                .children(bulk_email)
                .into_any_element(),
        };

        let hm_rows: Vec<AnyElement> = tiers
            .hiring_managers
            .iter()
            .map(|person| self.person_row(link, person, &drafts, Signal::Yours, Source::Check, palette, cx))
            .collect();
        let hiring_manager_section = v_flex()
            .id(SharedString::from(format!("hiring-manager-{link}")))
            .test_support()
            .role(gpui_kit::Role::Label)
            .aria_label(if tiers.hiring_managers.is_empty() {
                "Hiring manager: Unclear".to_owned()
            } else {
                format!(
                    "Hiring manager: {}",
                    tiers
                        .hiring_managers
                        .iter()
                        .map(|person| person.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })
            .gap(px(5.))
            .pb(px(10.))
            .border_b_1()
            .border_color(palette.line)
            .child(
                ui::caps("hiring manager")
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(palette.muted),
            )
            .children(if hm_rows.is_empty() {
                vec![
                    ui::serif("Unclear")
                        .text_size(px(13.5))
                        .text_color(palette.muted)
                        .into_any_element(),
                ]
            } else {
                hm_rows
            });

        let team_section = v_flex()
            .id(SharedString::from(format!("team-{link}")))
            .test_support()
            .role(gpui_kit::Role::Label)
            .aria_label(format!("Team: {}", team.unwrap_or("Unclear")))
            .gap(px(5.))
            .pb(px(10.))
            .border_b_1()
            .border_color(palette.line)
            .child(
                ui::caps("team")
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(palette.muted),
            )
            .child(match team {
                Some(team) => div()
                    .font_family(ui::SERIF)
                    .text_size(px(14.))
                    .line_height(px(20.))
                    .text_color(palette.ink)
                    .child(ui::selectable(format!("team-value-{link}"), team))
                    .into_any_element(),
                None => ui::serif("Unclear")
                    .text_size(px(13.5))
                    .text_color(palette.muted)
                    .into_any_element(),
            });

        let tier_block =
            |id: String, title: String, people: &[Person], signal: Signal, empty: String, cx: &mut Context<Self>| {
                let count = people.len();
                let rows: Vec<AnyElement> = people
                    .iter()
                    .map(|person| self.person_row(link, person, &drafts, signal, Source::Check, palette, cx))
                    .collect();
                let summary = if count == 0 {
                    format!("{title}: {empty}")
                } else {
                    format!("{title} ({count})")
                };
                v_flex()
                    .id(SharedString::from(id))
                    .test_support()
                    .role(gpui_kit::Role::Label)
                    .aria_label(summary)
                    .gap(px(5.))
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .child(
                                ui::caps(title)
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(palette.muted),
                            )
                            .children((count > 0).then(|| ui::boxed(count.to_string(), palette.faint))),
                    )
                    .children(if rows.is_empty() {
                        vec![
                            ui::serif(empty)
                                .text_size(px(13.))
                                .text_color(palette.faint)
                                .into_any_element(),
                        ]
                    } else {
                        rows
                    })
            };

        let team_connected_empty = if team.is_none() {
            "Team is unclear.".to_owned()
        } else {
            "None of your connections match this team.".to_owned()
        };
        let team_unconnected_empty = if team.is_none() {
            "Team is unclear.".to_owned()
        } else if check.is_none() {
            "Not checked yet. Checks run every hour, apply-ready postings first.".to_owned()
        } else {
            "No other team members found on LinkedIn.".to_owned()
        };
        let company_general_empty = if check.is_none() {
            "Not checked yet. Checks run every hour, apply-ready postings first.".to_owned()
        } else {
            "No other people found at this company.".to_owned()
        };

        let team_people_section = v_flex()
            .gap(px(10.))
            .pb(px(10.))
            .border_b_1()
            .border_color(palette.line)
            .child(
                ui::caps("people on this team")
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(palette.ink),
            )
            .child(tier_block(
                format!("tier-team-connected-{link}"),
                "tier 1 · connected on this team".to_owned(),
                &tiers.team_connected,
                Signal::Done,
                team_connected_empty,
                cx,
            ))
            .child(tier_block(
                format!("tier-team-unconnected-{link}"),
                "tier 2 · on this team (not connected)".to_owned(),
                &tiers.team_unconnected,
                Signal::Model,
                team_unconnected_empty,
                cx,
            ));

        let general_heading = if company.trim().is_empty() {
            "tier 3 · general people at this company".to_owned()
        } else {
            format!("tier 3 · general people at {}", company.to_lowercase())
        };
        let company_general_section = tier_block(
            format!("tier-company-general-{link}"),
            general_heading,
            &tiers.company_general,
            Signal::Model,
            company_general_empty,
            cx,
        );

        v_flex()
            .id(SharedString::from(format!("outreach-{link}")))
            .gap(px(10.))
            .pb(px(12.))
            .mb(px(12.))
            .border_b_1()
            .border_color(palette.line)
            .child(status_header)
            .child(hiring_manager_section)
            .child(team_section)
            .child(team_people_section)
            .child(company_general_section)
            .children(check.and_then(|check| check.note.as_ref()).map(|note| {
                div()
                    .text_size(px(11.))
                    .text_color(palette.faint)
                    .child(SharedString::from(note.clone()))
            }))
            .children(cards)
            .into_any_element()
    }

    /// The draft the person at `profile` was last messaged with, about anything.
    pub fn messaged_row(&self, profile: &str) -> Option<&DraftRow> {
        let profile = maverick_core::linkedin::profile_address(profile);
        self.drafts
            .iter()
            .filter(|row| matches!(row.draft.status, Outreach::Typed | Outreach::Sent | Outreach::Replied))
            .filter(|row| maverick_core::linkedin::profile_address(&row.draft.profile_url) == profile)
            .max_by_key(|row| row.draft.updated_at)
    }

    /// Looks up a cached email record for a person by LinkedIn profile URL or `(name, company)`.
    pub fn email_for(&self, profile_url: Option<&str>, name: &str, company: &str) -> Option<&EmailRecord> {
        if let Some(url) = profile_url.filter(|url| url.contains("/in/")) {
            let key = linkedin::profile_address(url);
            if let Some(record) = self.emails.get(&key) {
                return Some(record);
            }
        }
        let fallback = email::named_key(name, company);
        self.emails.get(&fallback)
    }

    fn copy_email(&mut self, address: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(address.clone()));
        self.copied_email = Some(address);
        cx.notify();
    }

    fn find_email(&mut self, target: LookupTarget, force: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(database) = self.database.clone() else {
            return;
        };
        let key = target.key();
        if !self.email_finding.insert(key.clone()) {
            return;
        }
        self.email_errors.remove(&key);
        let bridge = self.bridge(cx);
        cx.notify();
        let done = self
            .background
            .spawn(async move { email::find_email(&database, bridge, &target, force).await });
        cx.spawn_in(window, async move |this, cx| {
            let outcome = done.await.unwrap_or_else(|stopped| Err(stopped.to_string()));
            this.update(cx, |this, cx| {
                this.email_finding.remove(&key);
                match outcome {
                    Ok(record) => {
                        this.email_errors.remove(&key);
                        this.emails.insert(record.person_key.clone(), record);
                    }
                    Err(why) => {
                        this.email_errors.insert(key, why);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn find_emails_for_posting(
        &mut self,
        link: String,
        targets: Vec<LookupTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(database) = self.database.clone() else {
            return;
        };
        if targets.is_empty() || !self.posting_email_finding.insert(link.clone()) {
            return;
        }
        let bridge = self.bridge(cx);
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            for target in targets {
                let key = target.key();
                let _ = this.update(cx, |this, cx| {
                    this.email_finding.insert(key.clone());
                    this.email_errors.remove(&key);
                    cx.notify();
                });
                let db = database.clone();
                let br = bridge.clone();
                let work = this
                    .update(cx, |this, _| {
                        this.background
                            .spawn(async move { email::find_email(&db, br, &target, true).await })
                    })
                    .ok();
                let outcome = match work {
                    Some(handle) => handle.await.unwrap_or_else(|stopped| Err(stopped.to_string())),
                    None => break,
                };
                let _ = this.update(cx, |this, cx| {
                    this.email_finding.remove(&key);
                    match outcome {
                        Ok(record) => {
                            this.email_errors.remove(&key);
                            this.emails.insert(record.person_key.clone(), record);
                        }
                        Err(why) => {
                            this.email_errors.insert(key, why);
                        }
                    }
                    cx.notify();
                });
            }
            let _ = this.update(cx, |this, cx| {
                this.posting_email_finding.remove(&link);
                cx.notify();
            });
        })
        .detach();
    }

    fn draft_email(&mut self, target: EmailDraftTarget, window: &mut Window, cx: &mut Context<Self>) {
        let key = RowKey::EmailDraft(target.about.link().to_owned(), target.recipient_email.clone());
        let Some(database) = self.database_for(&key, cx) else {
            return;
        };
        let Some(profile) = self.profile_for(&key, cx) else {
            return;
        };
        let is_post = matches!(target.about, About::Post(_));
        self.run_row(
            key,
            "drafting email…",
            async move {
                let draft = outreach::draft_email(&database, &profile, &target).await?;
                Ok(Finished {
                    said: format!(
                        "Drafted an email to {} ({}). Review it below, then click Save to Gmail.",
                        draft.person,
                        draft.recipient_email.as_deref().unwrap_or("")
                    ),
                    draft: Some(draft.id),
                })
            },
            window,
            cx,
        );
        if is_post {
            self.section = PostsSection::Drafted;
        }
    }

    fn save_to_gmail(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let key = RowKey::Draft(id);
        let Some(database) = self.database_for(&key, cx) else {
            return;
        };
        let answers_resume = match self.answers.as_deref().map(maverick_core::resumes::answers_resume) {
            Some(Err(error)) => {
                self.row_failed(key, format!("{error} Nothing was saved to Gmail."), cx);
                return;
            }
            Some(Ok(resume)) => resume,
            None => None,
        };
        self.run_row(
            key,
            "saving to gmail…",
            async move {
                let saved = outreach::save_to_gmail(&database, id, answers_resume.as_deref()).await?;
                Ok(Finished::said(format!(
                    "Saved to Gmail drafts in {}. Open Gmail to review and click Send.",
                    saved.account
                )))
            },
            window,
            cx,
        );
    }

    /// Compact email display + click-to-copy + find/retry + draft-email control shared across Jobs and Posts tabs.
    fn email_badge(
        &self,
        id_prefix: String,
        target: LookupTarget,
        draft_context: Option<EmailDraftContext>,
        palette: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = target.key();
        if self.email_finding.contains(&key) {
            return Self::pending(format!("{id_prefix}-finding"), "finding email…", palette).into_any_element();
        }
        let email_error = self.email_errors.get(&key).cloned().map(|why| {
            div()
                .text_size(px(11.))
                .text_color(palette.signal(Signal::Failed))
                .child(SharedString::from(format!("Email search failed: {why}")))
        });
        let record = self.email_for(target.profile_url.as_deref(), &target.name, &target.company);
        match record {
            Some(record) if record.has_email() => {
                let address = record.email.clone().unwrap_or_default();
                let signal = match record.status {
                    EmailStatus::Verified => Signal::Done,
                    EmailStatus::Likely | EmailStatus::NotFound => Signal::Model,
                };
                let color = palette.signal(signal);
                let copied = self.copied_email.as_deref() == Some(address.as_str());
                let meta = if copied {
                    "copied".to_owned()
                } else {
                    format!("{} · {}", record.status.label(), record.source.label())
                };
                let tip = format!(
                    "{} via {}. Click to copy.",
                    match record.status {
                        EmailStatus::Verified => "Verified email",
                        EmailStatus::Likely => "Likely email (unverified)",
                        EmailStatus::NotFound => "No email",
                    },
                    record.source.label()
                );
                let face = div()
                    .flex_none()
                    .font_family(ui::MONO)
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_size(px(11.))
                    .line_height(px(15.))
                    .px(px(6.))
                    .py(px(1.))
                    .rounded(px(2.))
                    .border_1()
                    .border_color(color.opacity(0.65))
                    .bg(color.opacity(0.09))
                    .text_color(color)
                    .child(SharedString::from(address.clone()));
                let copy_addr = address.clone();
                let copy_btn = ui::button(
                    SharedString::from(format!("{id_prefix}-email")),
                    format!("Copy email {address}"),
                    face,
                )
                .tip(tip)
                .on_click(cx.listener(move |this, _, _, cx| this.copy_email(copy_addr.clone(), cx)));
                let retry = (record.status == EmailStatus::Likely).then(|| {
                    let target = target.clone();
                    ui::button(
                        SharedString::from(format!("{id_prefix}-retry-email")),
                        format!("Re-check email for {}", target.name),
                        ui::quiet_face("recheck", palette),
                    )
                    .tip("Search again (e.g. after adding an Apollo/Hunter key or connecting Chrome).")
                    .on_click(cx.listener(move |this, _, window, cx| this.find_email(target.clone(), true, window, cx)))
                });
                let email_draft_key = draft_context
                    .as_ref()
                    .map(|ctx| RowKey::EmailDraft(ctx.about.link().to_owned(), address.clone()));
                let draft_action: Option<AnyElement> = draft_context.map(|ctx| {
                    let existing = self.drafts.iter().find(|row| {
                        row.draft.slot == Slot::Email
                            && row.draft.about == ctx.about
                            && row.draft.recipient_email.as_deref() == Some(address.as_str())
                    });
                    if let Some(row) = existing {
                        let (sig, word) = match row.draft.status {
                            Outreach::Typed => (Signal::Yours, "in gmail"),
                            other => draft_state(other),
                        };
                        ui::chip(sig, format!("email {word}"), palette).into_any_element()
                    } else if let Some(RowState::Working(doing)) =
                        email_draft_key.as_ref().and_then(|key| self.row_states.get(key))
                    {
                        Self::pending(format!("{id_prefix}-drafting-email"), doing, palette).into_any_element()
                    } else {
                        let draft_target = EmailDraftTarget {
                            about: ctx.about,
                            person: target.name.clone(),
                            headline: ctx.headline,
                            profile_url: target.profile_url.clone(),
                            recipient_email: address.clone(),
                            team: ctx.team,
                        };
                        ui::button(
                            SharedString::from(format!("{id_prefix}-draft-email")),
                            format!("Draft email to {}", target.name),
                            ui::quiet_face("draft email", palette),
                        )
                        .tip("Write an outreach email draft in your voice; review it before saving to Gmail.")
                        .on_click(
                            cx.listener(move |this, _, window, cx| this.draft_email(draft_target.clone(), window, cx)),
                        )
                        .into_any_element()
                    }
                });
                let draft_said = email_draft_key
                    .as_ref()
                    .and_then(|key| self.row_said(key, format!("{id_prefix}-email-draft-said"), palette));
                v_flex()
                    .gap(px(4.))
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .flex_wrap()
                            .child(copy_btn)
                            .child(ui::caps(meta).text_color(if copied {
                                palette.signal(Signal::Done)
                            } else {
                                palette.faint
                            }))
                            .children(draft_action)
                            .children(retry),
                    )
                    .children(draft_said)
                    .children(email_error)
                    .into_any_element()
            }
            Some(record) if record.status == EmailStatus::NotFound => {
                let target_name = target.name.clone();
                v_flex()
                    .gap(px(4.))
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .child(ui::caps("no email found").text_color(palette.faint))
                            .child(
                                ui::button(
                                    SharedString::from(format!("{id_prefix}-retry-email")),
                                    format!("Retry email search for {target_name}"),
                                    ui::quiet_face("retry email", palette),
                                )
                                .tip("Try finding their email again.")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.find_email(target.clone(), true, window, cx)
                                })),
                            ),
                    )
                    .children(email_error)
                    .into_any_element()
            }
            _ => {
                let target_name = target.name.clone();
                v_flex()
                    .gap(px(4.))
                    .child(
                        ui::button(
                            SharedString::from(format!("{id_prefix}-find-email")),
                            format!("Find email for {target_name}"),
                            ui::quiet_face("find email", palette),
                        )
                        .tip("Search Connections, post text, Apollo/Hunter, LinkedIn Contact Info, GitHub, and company patterns.")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.find_email(target.clone(), false, window, cx)
                        })),
                    )
                    .children(email_error)
                    .into_any_element()
            }
        }
    }

    /// One person at a posting, with their own ways to reach them: a draft to them, or where their
    /// draft stands, their email, and their LinkedIn profile.
    #[expect(clippy::too_many_arguments, reason = "each is what one row shows")]
    fn person_row(
        &self,
        link: &str,
        person: &Person,
        drafts: &[&DraftRow],
        signal: Signal,
        source: Source,
        palette: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let line = h_flex().gap(px(8.)).child(ui::square(palette.signal(signal))).child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(palette.ink.opacity(0.9))
                .child(SharedString::from(person_line(person))),
        );
        let (company, posting_address) = self
            .posting_meta
            .get(link)
            .cloned()
            .unwrap_or_else(|| (String::new(), None));
        let email_target = LookupTarget {
            name: person.name.clone(),
            company,
            profile_url: person.profile_url.clone(),
            post_link: None,
            posting_address,
            extra_text: None,
        };
        let email_draft_ctx = EmailDraftContext {
            about: About::Posting(link.to_owned()),
            headline: person.title.clone(),
            team: self.check(link).and_then(|check| check.team.clone()),
        };
        let profile = person.profile_url.clone();
        let key = match (source, &profile) {
            (Source::Check, Some(profile)) => RowKey::Person(link.to_owned(), profile.clone()),
            (Source::Scorer, _) => RowKey::Named(link.to_owned(), person.name.clone()),
            (Source::Check, None) => {
                let badge = self.email_badge(
                    format!("person-email-{link}|named|{}", person.name),
                    email_target,
                    Some(email_draft_ctx),
                    palette,
                    cx,
                );
                return v_flex()
                    .gap(px(4.))
                    .child(line.child(ui::caps("no profile").flex_none().text_color(palette.faint)))
                    .child(div().pl(px(14.)).child(badge))
                    .into_any_element();
            }
        };
        let id = |what: &str| {
            SharedString::from(match &key {
                RowKey::Named(_, name) => format!("{what}-{link}|named|{name}"),
                _ => format!("{what}-{link}|{}", profile.as_deref().unwrap_or_default()),
            })
        };
        let draft = drafts
            .iter()
            .find(|row| row.draft.slot != Slot::Email && Some(&row.draft.profile_url) == profile.as_ref());
        let reach: AnyElement = match (self.row_states.get(&key), draft) {
            (Some(RowState::Working(doing)), _) => {
                Self::pending(id("draft").to_string(), doing, palette).into_any_element()
            }
            (_, Some(row)) => {
                let (signal, word) = draft_state(row.draft.status);
                let word = if row.draft.status == Outreach::Typed {
                    "typed"
                } else {
                    word
                };
                let form = match row.draft.slot {
                    Slot::InMail => "inmail",
                    Slot::Note => "note",
                    Slot::Message => "message",
                    Slot::Email => "email",
                };
                ui::chip(signal, format!("{form} {word}"), palette).into_any_element()
            }
            // Someone messaged about another posting or post is not messaged again.
            (_, None) if let Some(earlier) = profile.as_deref().and_then(|profile| self.messaged_row(profile)) => {
                let day = maverick_core::outreach::pacific_day(earlier.draft.updated_at).strftime("%b %-d");
                let said = format!("messaged {day}");
                div()
                    .id(id("messaged"))
                    .test_support()
                    .role(gpui_kit::Role::Label)
                    .aria_label(format!("{said}, about {}", earlier.about))
                    .flex_none()
                    .child(ui::chip(Signal::Done, said, palette))
                    .tooltip({
                        let tip = SharedString::from(format!(
                            "You messaged {} about {}. Maverick messages each person once.",
                            earlier.draft.person, earlier.about
                        ));
                        move |window, cx| gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                    })
                    .into_any_element()
            }
            (_, None) => {
                let first = person.degree.as_deref() == Some("1st");
                let (word, tip) = match (&profile, first) {
                    (None, _) => (
                        "find + draft",
                        "Look up their LinkedIn profile by name and company, one page load, then write a draft.",
                    ),
                    (Some(_), true) => ("draft message", "Write a message to this connection."),
                    (Some(_), false) => (
                        "draft",
                        "Write an InMail while a credit is free, otherwise a connection note.",
                    ),
                };
                let name = format!("Draft to {}", person.name);
                let posting = link.to_owned();
                let target = person.clone();
                ui::button(id("draft"), name, ui::quiet_face(word, palette))
                    .tip(tip)
                    .on_click(cx.listener(move |this, _, window, cx| match source {
                        Source::Check => {
                            let profile = target.profile_url.clone().unwrap_or_default();
                            this.draft_for(posting.clone(), profile, window, cx)
                        }
                        Source::Scorer => this.draft_for_named(posting.clone(), target.clone(), window, cx),
                    }))
                    .into_any_element()
            }
        };
        let said = self.row_said(&key, id("said").to_string(), palette);
        let open = profile.clone().map(|open| {
            ui::button(id("profile"), "Open profile", ui::quiet_face("profile ↗", palette))
                .tip("Open their LinkedIn profile in your browser.")
                .on_click(move |_, _, cx| cx.open_url(&open))
        });
        let email = self.email_badge(
            id("person-email").to_string(),
            email_target,
            Some(email_draft_ctx),
            palette,
            cx,
        );
        v_flex()
            .gap(px(4.))
            .child(line.child(reach).children(open))
            .child(div().pl(px(14.)).child(email))
            .children(said)
            .into_any_element()
    }

    /// The Posts tab: the hiring posts in one section at a time, the search over them, the box that
    /// adds one by its link, and the run that finds them.
    fn posts_column(&self, palette: &Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let section = self.section;
        let query = &self.query;
        let drafts: Vec<&DraftRow> = self
            .drafts
            .iter()
            .filter(|row| matches!(row.draft.about, About::Post(_)))
            .filter(|row| query.finds(&format!("{} {}", row.draft.person, row.about)))
            .collect();
        let found: Vec<&HiringPost> = self
            .found
            .iter()
            .filter(|post| {
                let works_at = self.headline(&post.post_link).unwrap_or_default();
                query.finds(&format!("{} {} {} {works_at}", post.company, post.role, post.poster))
            })
            .collect();
        let count = |shows: PostsSection| {
            drafts
                .iter()
                .filter(|row| PostsSection::of(row.draft.status) == shows)
                .count()
                + found
                    .iter()
                    .filter(|post| PostsSection::of(post.outreach) == shows)
                    .count()
        };
        let mut rows: Vec<&DraftRow> = drafts
            .iter()
            .copied()
            .filter(|row| PostsSection::of(row.draft.status) == section)
            .collect();
        match section {
            // Drafts waiting for approval come before those typed and waiting on Send.
            PostsSection::Drafted => rows.sort_by_key(|row| row.draft.status != Outreach::Drafted),
            _ => rows.sort_by_key(|row| std::cmp::Reverse(row.draft.updated_at)),
        }
        let counts = PostsSection::ALL.map(count);
        let found: Vec<&HiringPost> = found
            .iter()
            .copied()
            .filter(|post| PostsSection::of(post.outreach) == section)
            .collect();
        let cards: Vec<AnyElement> = rows
            .into_iter()
            .map(|row| self.draft_card(row, palette, cx).into_any_element())
            .collect();
        let empty = (cards.is_empty() && found.is_empty()).then(|| {
            let said = ui::serif(if query.is_empty() {
                section.empty()
            } else {
                "No post here matches the search. The counts above say where the matches are."
            })
            .text_color(palette.muted);
            // An empty Found section shows the wait for the next sweep running down.
            let wait = self
                .next_sweep
                .filter(|_| section == PostsSection::Found && query.is_empty())
                .and_then(|wait| wait.left());
            v_flex().gap(px(12.)).child(said).children(wait.map(|(left, time)| {
                let next = format!("Next sweep in {}", countdown::said(time));
                h_flex()
                    .id("next-sweep")
                    .test_support()
                    .role(gpui_kit::Role::Label)
                    .aria_label(next.clone())
                    .items_center()
                    .gap(px(10.))
                    .child(countdown::ring(left, *palette))
                    .child(ui::caps(next).text_color(palette.muted))
            }))
        });
        let run_now = ui::button(
            "run-outreach",
            "Check and sweep now",
            ui::quiet_face("check and sweep now", palette),
        )
        .on_click(cx.listener(|this, _, window, cx| this.run_now(true, window, cx)));
        let switches = PostsSection::ALL.into_iter().zip(counts).map(|(shows, n)| {
            let face = ui::tab_face(format!("{} {n}", shows.name()), section == shows, palette);
            let mut name = shows.name().to_owned();
            name[..1].make_ascii_uppercase();
            ui::button(
                SharedString::from(format!("posts-{}", shows.name())),
                format!("{name} · {n}"),
                face,
            )
            .on_click(cx.listener(move |this, _, _, cx| this.show_section(shows, cx)))
        });
        let adding = match self.row_states.get(&RowKey::Add) {
            Some(RowState::Working(doing)) => Self::pending("adding-post".into(), doing, palette).into_any_element(),
            _ => ui::button("add-post", "Add the post", ui::primary_face("add", None, palette))
                .on_click(cx.listener(|this, _, window, cx| this.add_post(window, cx)))
                .into_any_element(),
        };
        let found_heading = (!found.is_empty() && !cards.is_empty()).then(|| {
            let count = match found.len() {
                all if all > FOUND_SHOWN => format!("newest {FOUND_SHOWN} of {all}"),
                all => all.to_string(),
            };
            ui::caps(format!("{} · {count}", section.without_a_draft()))
                .pt(px(8.))
                .text_color(palette.muted)
        });
        let more = (cards.is_empty() && found.len() > FOUND_SHOWN).then(|| {
            ui::caps(format!(
                "newest {FOUND_SHOWN} of {}; search to find the rest",
                found.len()
            ))
            .text_color(palette.muted)
        });
        v_flex()
            .id("outreach-drafts")
            .size_full()
            .max_w(px(760.))
            .overflow_y_scroll()
            .px(px(20.))
            .py(px(16.))
            .gap(px(12.))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .pb(px(10.))
                    .border_b_1()
                    .border_color(palette.line)
                    .children(switches)
                    .child(div().flex_1())
                    .children(self.working.is_none().then_some(run_now)),
            )
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.search)
                                .id("post-search")
                                .aria_label("Search hiring posts")
                                .cleanable(true),
                        ),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.adder)
                                .id("post-link")
                                .aria_label("A LinkedIn post link to add"),
                        ),
                    )
                    .child(adding),
            )
            .children(self.row_said(&RowKey::Add, "said-add".into(), palette))
            .children(
                self.working
                    .clone()
                    .map(|working| ui::caps(working).text_color(palette.signal(Signal::Model))),
            )
            .children(self.said.clone().map(|(signal, text)| {
                h_flex()
                    .id("outreach-said")
                    .test_support()
                    .role(gpui_kit::Role::Label)
                    .aria_label(text.clone())
                    .items_start()
                    .gap(px(9.))
                    .child(ui::square(palette.signal(signal)).mt(px(6.)))
                    .child(ui::serif(text).flex_1().text_size(px(13.5)).text_color(palette.ink))
            }))
            .children(empty)
            .children(cards)
            .children(found_heading)
            .children(more)
            .children(
                found
                    .into_iter()
                    .take(FOUND_SHOWN)
                    .enumerate()
                    .map(|(at, post)| self.post_card(at, post, palette, cx))
                    .collect::<Vec<_>>(),
            )
    }

    /// The poster's headline on a hiring post Maverick has read.
    fn headline(&self, post_link: &str) -> Option<&str> {
        self.readings.get(post_link).map(|post| post.headline.as_str())
    }

    /// Opens the post in the side pane, or closes the pane when it already shows it.
    fn select_post(&mut self, post_link: &str, cx: &mut Context<Self>) {
        self.selected = match self.selected.as_deref() {
            Some(open) if open == post_link => None,
            _ => Some(post_link.to_owned()),
        };
        cx.notify();
    }

    /// The link the selected post gives to apply, when it gives one.
    fn apply_link_of(&self, post_link: &str) -> Option<String> {
        let reading = self.readings.get(post_link)?;
        let role = self.posts.get(post_link).map_or("", |post| post.role.as_str());
        linkedin::apply_link(&reading.text, &reading.links, role)
    }

    /// Adds the post's apply link to the Jobs tab, where approving it applies.
    fn add_job(&mut self, post_link: String, window: &mut Window, cx: &mut Context<Self>) {
        let key = RowKey::Job(post_link.clone());
        if matches!(self.row_states.get(&key), Some(RowState::Working(_))) {
            return;
        }
        let Some(link) = self.apply_link_of(&post_link) else {
            return;
        };
        let Some(database) = self.database_for(&key, cx) else {
            return;
        };
        let answers = self.answers.clone();
        self.row_states
            .insert(key.clone(), RowState::Working("reading the job…".into()));
        cx.notify();
        let done = self.background.spawn(async move {
            let profile = answers.and_then(|answers| Profile::load_optional(&answers).ok().flatten());
            paste::add_job(&database, profile.as_ref(), &link).await
        });
        cx.spawn_in(window, async move |this, cx| {
            let outcome = done.await.unwrap_or_else(|stopped| Err(stopped.to_string()));
            this.update(cx, |this, cx| {
                let state = match outcome {
                    Ok(added) => {
                        let (posting, new) = match added {
                            paste::Added::New(posting) => (posting, true),
                            paste::Added::Known(posting) => (posting, false),
                        };
                        let role = format!("{} at {}", posting.title, posting.company);
                        // The Jobs tab lists an applied posting under its applications, not as a posting.
                        if posting.stage != Stage::Applied {
                            this.added_jobs.insert(post_link.clone(), address_of(&posting));
                        }
                        cx.emit(PostsEvent::JobAdded);
                        RowState::Done(if posting.stage == Stage::Applied {
                            format!("You already applied to {role}. Tell the poster you did.")
                        } else if new {
                            format!("Added {role} to the Jobs tab. Approve it there to apply.")
                        } else {
                            format!("The Jobs tab already has {role}.")
                        })
                    }
                    Err(why) => RowState::Failed(why),
                };
                this.row_states.insert(RowKey::Job(post_link), state);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The selected hiring post in full: who posted it, what they do, the link to apply and the post itself.
    fn post_pane(&self, palette: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let link = self.selected.clone()?;
        let post = self.posts.get(&link);
        let reading = self.readings.get(&link);
        let poster = reading
            .map(|reading| reading.poster.clone())
            .or_else(|| post.map(|post| post.poster.clone()))?;
        let first_name = poster.split_whitespace().next().unwrap_or(&poster).to_owned();
        let close = ui::button("close-post", "Close the post", ui::quiet_face("close", palette)).on_click(cx.listener(
            |this, _, _, cx| {
                this.selected = None;
                cx.notify();
            },
        ));
        let open_url = |id: &str, name: String, face: &str, url: String| {
            ui::button(SharedString::from(id.to_owned()), name, ui::quiet_face(face, palette))
                .on_click(move |_, _, cx| cx.open_url(&url))
        };
        let profile = reading
            .and_then(|reading| reading.poster_url.clone())
            .map(|url| open_url("open-poster", format!("Open {poster}'s profile"), "profile ↗", url));
        let who = v_flex()
            .gap(px(4.))
            .child(
                h_flex()
                    .gap(px(6.))
                    .child(ui::boxed("post", palette.muted))
                    .children(
                        reading
                            .and_then(|reading| reading.degree.clone())
                            .map(|degree| ui::boxed(degree, palette.muted)),
                    )
                    .child(div().flex_1())
                    .child(close),
            )
            .child(
                div()
                    .id("post-poster")
                    .test_support()
                    .aria_label(poster.clone())
                    .font_family(ui::SERIF)
                    .text_size(px(24.))
                    .line_height(px(28.))
                    .text_color(palette.ink)
                    .child(SharedString::from(poster.clone())),
            )
            .children(
                reading
                    .map(|reading| reading.headline.clone())
                    .filter(|headline| !headline.is_empty())
                    .map(|headline| {
                        div()
                            .id("post-headline")
                            .test_support()
                            .aria_label(headline.clone())
                            .text_size(px(13.))
                            .text_color(palette.muted)
                            .child(ui::selectable("post-headline-text", &headline))
                    }),
            );
        let facts = post.map(|post| {
            ui::facts(
                &[
                    ("hiring for", format!("{} at {}", post.role, post.company)),
                    ("score", post.score.to_string()),
                    ("found", post.found_at.strftime("%b %-d, %Y").to_string()),
                ],
                palette,
            )
        });
        let apply = self.apply_section(&link, &first_name, palette, cx);
        let others: Vec<String> = reading.map_or_else(Vec::new, |reading| {
            let apply = self.apply_link_of(&link);
            reading
                .links
                .iter()
                .filter(|other| Some(*other) != apply.as_ref())
                .cloned()
                .collect()
        });
        let others = (!others.is_empty()).then(|| {
            v_flex()
                .gap(px(4.))
                .child(ui::caps("other links").text_color(palette.muted))
                .children(others.into_iter().enumerate().map(|(at, url)| {
                    ui::button(
                        SharedString::from(format!("post-link-{at}")),
                        format!("Open {url}"),
                        div()
                            .font_family(ui::MONO)
                            .text_size(px(12.))
                            .text_color(palette.ink)
                            .truncate()
                            .child(SharedString::from(shown_address(&url))),
                    )
                    .on_click(move |_, _, cx| cx.open_url(&url))
                }))
        });
        let text: AnyElement = match reading {
            Some(reading) => div()
                .id("post-text")
                .test_support()
                .aria_label(reading.text.clone())
                .font_family(ui::SERIF)
                .text_size(px(14.))
                .line_height(px(21.))
                .text_color(palette.ink)
                .child(ui::selectable("post-text-body", &reading.text))
                .into_any_element(),
            None => ui::serif("Maverick did not keep this post's text. Open the post to read it.")
                .text_size(px(13.))
                .text_color(palette.muted)
                .into_any_element(),
        };
        Some(
            v_flex()
                .id("post-pane")
                .test_support()
                .role(gpui_kit::Role::Region)
                .aria_label(format!("The post by {poster}"))
                .flex_none()
                .w(px(440.))
                .h_full()
                .overflow_y_scroll()
                .border_l_1()
                .border_color(palette.line)
                .px(px(18.))
                .py(px(16.))
                .gap(px(16.))
                .child(who)
                .child(h_flex().gap(px(8.)).children(profile).child(open_url(
                    "open-selected-post",
                    format!("Open the post by {poster}"),
                    "open post ↗",
                    link.clone(),
                )))
                .children(facts)
                .child(apply)
                .child(
                    v_flex()
                        .gap(px(6.))
                        .child(ui::caps("post").text_color(palette.muted))
                        .child(text),
                )
                .children(others)
                .into_any_element(),
        )
    }

    /// The link a post gives to apply, with what Maverick can do with it, or the referral to ask for.
    fn apply_section(&self, link: &str, first_name: &str, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let section = v_flex()
            .id("post-apply")
            .test_support()
            .gap(px(8.))
            .p(px(12.))
            .rounded(px(2.))
            .border_1()
            .border_color(palette.line)
            .bg(palette.surface);
        let Some(apply) = self.apply_link_of(link) else {
            let said = format!("The post gives no link to apply. Ask {first_name} for a referral instead.");
            return section
                .aria_label(said.clone())
                .child(ui::caps("no apply link").text_color(palette.muted))
                .child(ui::serif(said).text_size(px(13.)).text_color(palette.ink))
                .into_any_element();
        };
        let key = RowKey::Job(link.to_owned());
        let shown = self.added_jobs.get(link).cloned();
        let action: AnyElement = match (self.row_states.get(&key), shown) {
            (Some(RowState::Working(doing)), _) => {
                Self::pending("adding-job".into(), doing, palette).into_any_element()
            }
            (_, Some(address)) => ui::button(
                "show-job",
                "Show it in the Jobs tab",
                ui::primary_face("show in jobs", None, palette),
            )
            .on_click(cx.listener(move |_, _, _, cx| cx.emit(PostsEvent::ShowJob(address.clone()))))
            .into_any_element(),
            _ => {
                let post_link = link.to_owned();
                ui::button(
                    "add-job",
                    "Add the job to the Jobs tab",
                    ui::primary_face("add to jobs", None, palette),
                )
                .tip("Maverick reads the job and adds it to the Jobs tab, where approving it applies.")
                .on_click(cx.listener(move |this, _, window, cx| this.add_job(post_link.clone(), window, cx)))
                .into_any_element()
            }
        };
        let open = {
            let apply = apply.clone();
            ui::button("open-apply", "Open the apply link", ui::quiet_face("open ↗", palette))
                .on_click(move |_, _, cx| cx.open_url(&apply))
        };
        section
            .aria_label(format!("apply link {apply}"))
            .child(ui::caps("apply link").text_color(palette.signal(Signal::Done)))
            .child(
                div()
                    .font_family(ui::MONO)
                    .text_size(px(12.))
                    .text_color(palette.ink)
                    .child(ui::selectable("apply-link-text", &shown_address(&apply))),
            )
            .child(
                ui::serif(format!(
                    "Apply, then tell {first_name} you did. Or ask {first_name} for a referral first."
                ))
                .text_size(px(13.))
                .text_color(palette.muted),
            )
            .child(h_flex().gap(px(8.)).child(action).child(open))
            .children(self.row_said(&key, "said-job".into(), palette))
            .into_any_element()
    }

    pub fn open_section(&mut self, section: PostsSection, window: &mut Window, cx: &mut Context<Self>) {
        self.search.update(cx, |input, cx| input.set_value("", window, cx));
        self.query = Search::default();
        self.show_section(section, cx);
    }

    pub fn dashboard_counts(&self, since: Timestamp) -> (usize, Vec<&DraftRow>, usize) {
        let drafted = self
            .drafts
            .iter()
            .filter(|row| {
                matches!(row.draft.about, About::Post(_)) && PostsSection::of(row.draft.status) == PostsSection::Drafted
            })
            .count()
            + self
                .found
                .iter()
                .filter(|post| PostsSection::of(post.outreach) == PostsSection::Drafted)
                .count();
        let sent = self
            .drafts
            .iter()
            .filter(|row| {
                row.draft.slot != Slot::Email
                    && PostsSection::of(row.draft.status) == PostsSection::Sent
                    && row.draft.updated_at >= since
            })
            .collect();
        let found = self.found_at.iter().filter(|at| **at >= since).count();
        (drafted, sent, found)
    }

    fn show_section(&mut self, section: PostsSection, cx: &mut Context<Self>) {
        self.section = section;
        cx.notify();
    }

    /// A hiring post with no draft: who posted it, the role, why there is no draft, and the post.
    fn post_card(
        &self,
        at: usize,
        post: &HiringPost,
        palette: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let (signal, state) = post_state(post.outreach);
        let about = format!("{} at {}", post.role, post.company);
        let (works_at, works_there) = works_at(self.headline(&post.post_link), &post.company);
        let link = post.post_link.clone();
        let key = RowKey::Post(link.clone());
        let draft = match self.row_states.get(&key) {
            Some(RowState::Working(doing)) => {
                Some(Self::pending(format!("pending-post-{at}"), doing, palette).into_any_element())
            }
            // A post the tracker links to a search page has no author Maverick can find.
            _ if outreach::post_without_a_page(&link).is_some() => None,
            // Its note already went out from somewhere else, or the user rejected it.
            _ if matches!(
                PostsSection::of(post.outreach),
                PostsSection::Sent | PostsSection::Rejected
            ) =>
            {
                None
            }
            _ => {
                let link = link.clone();
                Some(
                    ui::button(
                        SharedString::from(format!("draft-post-{at}")),
                        format!("Draft a message to {}", post.poster),
                        ui::primary_face("draft", None, palette),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| this.draft_post(link.clone(), window, cx)))
                    .into_any_element(),
                )
            }
        };
        let busy = matches!(self.row_states.get(&key), Some(RowState::Working(_)));
        let decide = match PostsSection::of(post.outreach) {
            _ if busy => None,
            PostsSection::Found | PostsSection::Drafted => {
                let link = link.clone();
                Some(
                    ui::button(
                        SharedString::from(format!("reject-post-{at}")),
                        format!("Reject the post by {}", post.poster),
                        ui::quiet_face("reject", palette),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_post(link.clone(), Outreach::Skipped, "Rejected. It is under rejected.", cx)
                    }))
                    .into_any_element(),
                )
            }
            PostsSection::Rejected => {
                let link = link.clone();
                Some(
                    ui::button(
                        SharedString::from(format!("restore-post-{at}")),
                        format!("Restore the post by {}", post.poster),
                        ui::quiet_face("restore", palette),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_post(
                            link.clone(),
                            Outreach::NotStarted,
                            "Restored. It is back under found.",
                            cx,
                        )
                    }))
                    .into_any_element(),
                )
            }
            PostsSection::Sent => None,
        };
        let said = self.row_said(&key, format!("said-post-{at}"), palette);
        let selected = self.selected.as_deref() == Some(link.as_str());
        let select = link.clone();
        let reading = self.readings.get(&post.post_link);
        let email = self.email_badge(
            format!("post-{at}"),
            LookupTarget {
                name: post.poster.clone(),
                company: post.company.clone(),
                profile_url: reading.and_then(|post| post.poster_url.clone()),
                post_link: Some(post.post_link.clone()),
                posting_address: None,
                extra_text: None,
            },
            Some(EmailDraftContext {
                about: About::Post(post.post_link.clone()),
                headline: reading.map(|post| post.headline.clone()).unwrap_or_default(),
                team: None,
            }),
            palette,
            cx,
        );
        v_flex()
            .id(SharedString::from(format!("post-{at}")))
            .test_support()
            .role(gpui_kit::Role::Group)
            .aria_label(format!("{} · {about} · {state}", post.poster))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| this.select_post(&select, cx)))
            .gap(px(6.))
            .p(px(13.))
            .rounded(px(2.))
            .border_1()
            .border_color(if selected { palette.ink } else { palette.line })
            .bg(palette.surface)
            .child(
                h_flex()
                    .gap(px(10.))
                    .items_start()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(3.))
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .child(ui::chip(signal, state, palette))
                                    .child(ui::boxed(post.found_at.strftime("%b %-d").to_string(), palette.muted)),
                            )
                            .child(ui::serif(post.poster.clone()).text_color(palette.ink))
                            .child(
                                div()
                                    .id(SharedString::from(format!("post-{at}-works-at")))
                                    .test_support()
                                    .aria_label(works_at.clone())
                                    .text_size(px(12.))
                                    .text_color(if works_there {
                                        palette.ink.opacity(0.9)
                                    } else {
                                        palette.muted
                                    })
                                    .truncate()
                                    .child(SharedString::from(works_at)),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("post-{at}-hiring-for")))
                                    .test_support()
                                    .aria_label(format!("hiring for {about}"))
                                    .text_size(px(12.))
                                    .text_color(palette.muted)
                                    .truncate()
                                    .child(SharedString::from(format!("hiring for {about}"))),
                            )
                            .child(div().pt(px(2.)).child(email)),
                    )
                    .child(ui::score(Some(post.score), 22.).text_color(palette.muted)),
            )
            .children(post.notes.clone().map(|notes| {
                div()
                    .text_size(px(12.))
                    .text_color(palette.muted)
                    .child(SharedString::from(notes))
            }))
            .child(
                h_flex().gap(px(8.)).children(draft).children(decide).child(
                    ui::button(
                        SharedString::from(format!("open-found-post-{at}")),
                        format!("Open the post by {}", post.poster),
                        ui::quiet_face("open post", palette),
                    )
                    .on_click(move |_, _, cx| cx.open_url(&link)),
                ),
            )
            .children(said)
    }

    fn draft_card(&self, row: &DraftRow, palette: &Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let draft = &row.draft;
        let id = draft.id;
        // A hiring post's draft is rejected and restored; a posting's, on a Jobs card, skipped and reset.
        let for_post = matches!(draft.about, About::Post(_));
        let is_email = draft.slot == Slot::Email;
        let (signal, state) = match draft_state(draft.status) {
            (signal, "skipped") if for_post => (signal, "rejected"),
            (signal, _) if is_email && draft.status == Outreach::Typed => (signal, "in gmail drafts, click send"),
            state => state,
        };
        let slot = slot_label(draft);
        let editing = self.editing == Some(id);
        let body: AnyElement = if editing {
            v_flex()
                .gap(px(6.))
                .child(Textarea::new(&self.editor))
                .child(
                    h_flex()
                        .gap(px(8.))
                        .child(
                            ui::button("save-draft", "Save the draft", ui::primary_face("save", None, palette))
                                .on_click(cx.listener(|this, _, _, cx| this.save_edit(cx))),
                        )
                        .child(
                            ui::button("cancel-edit", "Cancel the edit", ui::quiet_face("cancel", palette)).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.editing = None;
                                    cx.notify();
                                }),
                            ),
                        ),
                )
                .into_any_element()
        } else {
            // A draft the model wrote a moment ago types in, in the model's color, then settles to ink.
            // The user's own edit of it changes nothing here: the clock runs from when it was written.
            let fresh = draft.status == Outreach::Drafted
                && Timestamp::now().duration_since(draft.created_at).as_secs() < FRESH_DRAFT_SECS;
            let length = draft.text.chars().count();
            let shown = if fresh {
                motion::typed(length, self.drafted.since(&id.to_string()))
            } else {
                length
            };
            let (text, tone) = if shown < length {
                (draft.text.chars().take(shown).collect(), palette.signal(Signal::Model))
            } else {
                (draft.text.clone(), palette.ink)
            };
            ui::serif(text).text_size(px(13.5)).text_color(tone).into_any_element()
        };
        let credit =
            match (draft.slot, draft.status) {
                (Slot::InMail, Outreach::Drafted) => Some(div().text_size(px(11.)).text_color(palette.muted).child(
                    "Sending an InMail uses one of your InMail credits, unless LinkedIn's window says Free message. \
                     Maverick fills the box and attaches your resume; you click Send.",
                )),
                (Slot::Email, Outreach::Drafted) => Some(div().text_size(px(11.)).text_color(palette.muted).child(
                    "Maverick creates a Gmail draft with your resume attached. Review it in Gmail and click Send.",
                )),
                _ => None,
            };
        let mut actions = h_flex().gap(px(8.)).flex_wrap();
        let quiet = |key: &str, name: String, text: &str| {
            ui::button(
                SharedString::from(format!("{key}-{id}")),
                name,
                ui::quiet_face(text, palette),
            )
        };
        let key = RowKey::Draft(id);
        let running = match self.row_states.get(&key) {
            Some(RowState::Working(doing)) => Some(doing.clone()),
            _ => None,
        };
        let busy = running.is_some();
        let reset = || {
            quiet(
                "reset",
                format!("Put the draft to {} back to waiting for approval", draft.person),
                "reset",
            )
            .on_click(cx.listener(move |this, _, _, cx| this.reset(id, cx)))
        };
        let reject = || {
            let (key, verb) = if for_post {
                ("reject", "Reject")
            } else {
                ("skip", "Skip")
            };
            quiet(
                key,
                format!("{verb} the draft to {}", draft.person),
                &verb.to_lowercase(),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.set_status(id, Outreach::Skipped, cx)))
        };
        match draft.status {
            _ if busy => {}
            Outreach::Drafted if !editing => {
                actions = actions
                    .children((!busy).then(|| {
                        if is_email {
                            ui::button(
                                SharedString::from(format!("save-gmail-{id}")),
                                format!("Save email draft to {} in Gmail", draft.person),
                                ui::primary_face("save to gmail", None, palette),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| this.save_to_gmail(id, window, cx)))
                            .into_any_element()
                        } else {
                            ui::button(
                                SharedString::from(format!("approve-{id}")),
                                format!("Approve and type the draft to {}", draft.person),
                                ui::primary_face("approve, type it", None, palette),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| this.approve(id, window, cx)))
                            .into_any_element()
                        }
                    }))
                    .child(
                        quiet("edit", format!("Edit the draft to {}", draft.person), "edit")
                            .on_click(cx.listener(move |this, _, window, cx| this.edit(id, window, cx))),
                    )
                    .child(reject())
                    .children(draft.slot.switched().filter(|_| !busy).map(|other| {
                        let (name, text) = match other {
                            Slot::InMail => (
                                format!("Rewrite the draft to {} as an InMail", draft.person),
                                "use InMail",
                            ),
                            _ => (
                                format!("Rewrite the draft to {} as a connection note", draft.person),
                                "use note",
                            ),
                        };
                        quiet("switch", name, text)
                            .on_click(cx.listener(move |this, _, window, cx| this.switch_form(id, window, cx)))
                    }));
            }
            Outreach::Typed => {
                if is_email {
                    let open_url = draft
                        .gmail_account
                        .as_deref()
                        .map(mail::gmail_drafts_url)
                        .unwrap_or_else(|| "https://mail.google.com/mail/#drafts".to_owned());
                    actions = actions.child(
                        ui::button(
                            SharedString::from(format!("open-gmail-{id}")),
                            format!("Open Gmail drafts for {}", draft.person),
                            ui::primary_face("open gmail ↗", None, palette),
                        )
                        .on_click(move |_, _, cx| cx.open_url(&open_url)),
                    );
                }
                actions = actions
                    .child(
                        quiet("sent", format!("Mark the note to {} sent", draft.person), "mark sent")
                            .on_click(cx.listener(move |this, _, _, cx| this.set_status(id, Outreach::Sent, cx))),
                    )
                    .children((!busy).then(|| {
                        if is_email {
                            quiet(
                                "resave-gmail",
                                format!("Save the email draft to {} to Gmail again", draft.person),
                                "save again",
                            )
                            .on_click(cx.listener(move |this, _, window, cx| this.save_to_gmail(id, window, cx)))
                            .into_any_element()
                        } else {
                            quiet(
                                "retype",
                                format!("Type the draft to {} again", draft.person),
                                "type again",
                            )
                            .on_click(cx.listener(move |this, _, window, cx| this.approve(id, window, cx)))
                            .into_any_element()
                        }
                    }))
                    .child(reset())
                    .children(for_post.then(reject));
            }
            Outreach::Skipped if for_post => {
                actions = actions.child(
                    quiet("restore", format!("Restore the draft to {}", draft.person), "restore")
                        .on_click(cx.listener(move |this, _, _, cx| this.reset(id, cx))),
                );
            }
            Outreach::Skipped => actions = actions.child(reset()),
            Outreach::Sent => {
                actions = actions.child(
                    quiet("replied", format!("Mark that {} replied", draft.person), "mark replied")
                        .on_click(cx.listener(move |this, _, _, cx| this.set_status(id, Outreach::Replied, cx))),
                );
            }
            _ => {}
        }
        if let Some(doing) = &running {
            actions = actions.child(Self::pending(format!("pending-{id}"), doing, palette));
        }
        let said = self.row_said(&key, format!("said-draft-{id}"), palette);
        let outlined = self.outlined == Some(id);
        let post_link = match &draft.about {
            About::Post(link) => Some(link.clone()),
            About::Posting(_) => None,
        };
        let selected = post_link.is_some() && self.selected == post_link;
        if let About::Post(link) = &draft.about {
            if is_email && outreach::post_without_a_page(link).is_none() {
                let has_linkedin = self
                    .drafts
                    .iter()
                    .any(|row| row.draft.slot != Slot::Email && row.draft.about == draft.about);
                if !has_linkedin {
                    let post_key = RowKey::Post(link.clone());
                    let linkedin_action: AnyElement = match self.row_states.get(&post_key) {
                        Some(RowState::Working(doing)) => {
                            Self::pending(format!("pending-linkedin-{id}"), doing, palette).into_any_element()
                        }
                        _ => {
                            let post_link = link.clone();
                            quiet(
                                "draft-linkedin",
                                format!("Draft a LinkedIn message to {}", draft.person),
                                "draft on linkedin",
                            )
                            .on_click(
                                cx.listener(move |this, _, window, cx| this.draft_post(post_link.clone(), window, cx)),
                            )
                            .into_any_element()
                        }
                    };
                    actions = actions.child(linkedin_action);
                }
            }
            let link = link.clone();
            actions = actions.child(
                quiet("open-post", format!("Open the post by {}", draft.person), "open post")
                    .on_click(move |_, _, cx| cx.open_url(&link)),
            );
        }
        let email: AnyElement = if is_email {
            if let Some(recipient) = draft.recipient_email.clone() {
                let color = palette.signal(Signal::Done);
                let copied = self.copied_email.as_deref() == Some(recipient.as_str());
                let face = div()
                    .flex_none()
                    .font_family(ui::MONO)
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_size(px(11.))
                    .line_height(px(15.))
                    .px(px(6.))
                    .py(px(1.))
                    .rounded(px(2.))
                    .border_1()
                    .border_color(color.opacity(0.65))
                    .bg(color.opacity(0.09))
                    .text_color(color)
                    .child(SharedString::from(format!("to {recipient}")));
                let copy_addr = recipient.clone();
                h_flex()
                    .gap(px(6.))
                    .child(
                        ui::button(
                            SharedString::from(format!("draft-{id}-recipient")),
                            format!("Copy email {recipient}"),
                            face,
                        )
                        .tip("Recipient email address. Click to copy.")
                        .on_click(cx.listener(move |this, _, _, cx| this.copy_email(copy_addr.clone(), cx))),
                    )
                    .children(copied.then(|| ui::caps("copied").text_color(palette.signal(Signal::Done))))
                    .into_any_element()
            } else {
                div().into_any_element()
            }
        } else {
            self.email_badge(
                format!("draft-{id}"),
                LookupTarget {
                    name: draft.person.clone(),
                    company: row.company.clone(),
                    profile_url: (!draft.profile_url.is_empty()).then(|| draft.profile_url.clone()),
                    post_link: match &draft.about {
                        About::Post(link) => Some(link.clone()),
                        About::Posting(_) => None,
                    },
                    posting_address: row.posting_address.clone(),
                    extra_text: None,
                },
                Some(EmailDraftContext {
                    about: draft.about.clone(),
                    headline: draft.headline.clone(),
                    team: match &draft.about {
                        About::Posting(link) => self.check(link).and_then(|check| check.team.clone()),
                        About::Post(_) => None,
                    },
                }),
                palette,
                cx,
            )
        };
        v_flex()
            .id(SharedString::from(format!("draft-{id}")))
            .test_support()
            .role(gpui_kit::Role::Group)
            .aria_label(format!("{} · {} · {}", draft.person, row.about, state))
            .relative()
            .gap(px(8.))
            .p(px(13.))
            .rounded(px(2.))
            .border_1()
            .border_color(if outlined {
                palette.signal(Signal::Model)
            } else if selected {
                palette.ink
            } else {
                palette.line
            })
            .when_some(post_link, |card, link| {
                card.cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| this.select_post(&link, cx)))
            })
            .bg(palette.surface)
            .children(
                (draft.status == Outreach::Drafted)
                    .then(|| ui::brackets(palette.signal(Signal::Model)))
                    .into_iter()
                    .flatten(),
            )
            .child(
                h_flex()
                    .gap(px(10.))
                    .items_start()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(3.))
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .child(ui::chip(signal, state, palette))
                                    .child(ui::boxed(slot, palette.muted)),
                            )
                            .child(ui::serif(draft.person.clone()).text_color(palette.ink))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(palette.muted)
                                    .truncate()
                                    .child(SharedString::from(row.about.clone())),
                            )
                            .child(div().pt(px(2.)).child(email)),
                    )
                    .child(ui::score(row.score, 22.).text_color(palette.muted)),
            )
            .child(body)
            .children(credit)
            .child(actions)
            .children(said)
    }
}

impl Render for OutreachView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Palette::of(cx);
        let pane = self.post_pane(&palette, cx);
        h_flex()
            .size_full()
            .items_start()
            .child(div().flex_1().min_w_0().h_full().child(self.posts_column(&palette, cx)))
            .children(pane)
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{TestAppContext, WindowOptions};
    use maverick_core::jobs::{Posting, Stage};
    use maverick_core::linkedin::Person;

    use super::*;

    #[test]
    fn the_next_sweep_is_the_next_run_after_a_plain_run_and_two_runs_after_a_sweep() {
        assert_eq!([0, 1, 2, 3].map(runs_until_sweep), [1, 2, 1, 2]);
    }

    fn seeded(database: &std::path::Path) -> i64 {
        let mut store = Store::open(database).unwrap();
        let at: Timestamp = "2026-11-23T17:00:00Z".parse().unwrap();
        let posting = |link: &str, company: &str| Posting {
            link: link.into(),
            found_at: at,
            source: "Simplify".into(),
            company: company.into(),
            title: "Backend Engineer".into(),
            location: None,
            email_subject: None,
            stage: Stage::Review,
            score: Some(81),
            variant: Some("Backend/Infra".into()),
            flags: None,
            notes: None,
            address: None,
            sponsorship: None,
        };
        store
            .add_found(&[
                posting("https://simplify.jobs/p/1", "Example Co"),
                posting("https://simplify.jobs/p/2", "Sample Inc"),
            ])
            .unwrap();
        store
            .save_check(&Check {
                posting_link: "https://simplify.jobs/p/1".into(),
                verdict: Verdict::TeamMember,
                team: Some("Storage".into()),
                hiring_managers: Vec::new(),
                people: vec![Person {
                    name: "Bo Sample".into(),
                    title: "Storage Engineer".into(),
                    profile_url: Some("https://www.linkedin.com/in/bo-sample/".into()),
                    degree: Some("2nd".into()),
                }],
                lookup_deferred: false,
                note: None,
                checked_at: at,
            })
            .unwrap();
        store
            .save_check(&Check {
                posting_link: "https://simplify.jobs/p/2".into(),
                verdict: Verdict::Cold,
                team: None,
                hiring_managers: Vec::new(),
                people: Vec::new(),
                lookup_deferred: false,
                note: None,
                checked_at: at,
            })
            .unwrap();
        store
            .add_draft(&Draft {
                id: 0,
                about: About::Posting("https://simplify.jobs/p/1".into()),
                person: "Bo Sample".into(),
                headline: "Storage Engineer".into(),
                profile_url: "https://www.linkedin.com/in/bo-sample/".into(),
                slot: Slot::Note,
                subject: None,
                text: "Hi Bo, I applied to the backend role on Storage.".into(),
                status: Outreach::Drafted,
                created_at: at,
                updated_at: at,
                recipient_email: None,
                gmail_draft_id: None,
                gmail_account: None,
            })
            .unwrap()
            .unwrap()
    }

    #[test]
    fn each_draft_card_names_its_slot_and_an_inmail_its_subject() {
        let at: Timestamp = "2026-11-23T17:00:00Z".parse().unwrap();
        let mut draft = Draft {
            id: 1,
            about: About::Posting("https://simplify.jobs/p/1".into()),
            person: "Bo Sample".into(),
            headline: "Storage Engineer".into(),
            profile_url: "https://www.linkedin.com/in/bo-sample/".into(),
            slot: Slot::Note,
            subject: None,
            text: "Hi Bo.".into(),
            status: Outreach::Drafted,
            created_at: at,
            updated_at: at,
            recipient_email: None,
            gmail_draft_id: None,
            gmail_account: None,
        };
        assert_eq!(slot_label(&draft), "connection note · 6 chars");
        draft.slot = Slot::InMail;
        draft.subject = Some("The backend role on Storage".into());
        assert_eq!(slot_label(&draft), "inmail · subject: The backend role on Storage");
    }

    /// Postings' outreach sections, as their cards on the Jobs tab show them.
    struct Cards {
        outreach: Entity<OutreachView>,
        links: Vec<String>,
        /// The scorer's outreach note shown above each posting's section, in parts.
        scorer_note: Vec<String>,
    }

    impl Render for Cards {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let palette = Palette::of(cx);
            let links = self.links.clone();
            let sections: Vec<AnyElement> = links
                .iter()
                .flat_map(|link| {
                    self.outreach.update(cx, |outreach, cx| {
                        let scorer = outreach.scorer_section(link, &self.scorer_note, &palette, cx);
                        scorer
                            .into_iter()
                            .chain([outreach.posting_section(link, None, &palette, cx)])
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            v_flex().children(sections)
        }
    }

    /// The cards for `links` over the seeded database, with work running on a real runtime so rows can finish.
    fn opened(
        cx: &mut TestAppContext,
        database: &std::path::Path,
        runtime: &tokio::runtime::Runtime,
        links: &[&str],
        scorer_note: &[&str],
    ) -> (gpui_kit::AnyWindowHandle, Entity<OutreachView>) {
        cx.executor().allow_parking();
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let background = runtime.handle().clone();
        let database = database.to_owned();
        let browser = cx.update(|cx| {
            cx.new(|cx| Browser::new(Bridge::new(), background, Ok("/x".into()), None, Some(database), cx))
        });
        let links: Vec<String> = links.iter().map(|link| (*link).to_owned()).collect();
        let scorer_note: Vec<String> = scorer_note.iter().map(|part| (*part).to_owned()).collect();
        let (window, cards) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                let outreach = cx.new(|cx| OutreachView::new(browser, None, window, cx));
                cx.new(|cx| {
                    cx.observe(&outreach, |_, _, cx| cx.notify()).detach();
                    Cards {
                        outreach,
                        links,
                        scorer_note,
                    }
                })
            })
            .unwrap()
        });
        let outreach = cards.read_with(cx, |cards, _| cards.outreach.clone());
        (window, outreach)
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
    }

    /// Waits until `key`'s row has stopped working.
    fn settled(cx: &mut TestAppContext, view: &Entity<OutreachView>, key: &RowKey) -> RowState {
        for _ in 0..1000 {
            cx.run_until_parked();
            let state = view.read_with(cx, |view, _| view.row_state(key).cloned());
            match state {
                Some(RowState::Working(_)) | None => std::thread::sleep(Duration::from_millis(2)),
                Some(state) => return state,
            }
        }
        panic!("the row's work did not finish");
    }

    #[gpui_kit::test]
    fn each_person_in_the_scorer_note_can_be_reached_like_a_checked_one(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        seeded(&database);
        let note = "Team member found — Ann Named (SWE, linkedin.com/in/ann-named) and Cy Nolink (Recruiter)";
        // Read before, so the section shows its rows without asking the model.
        Store::open(&database)
            .unwrap()
            .save_scorer_people(
                &ScorerPeople {
                    posting_link: "https://simplify.jobs/p/1".into(),
                    note: note.into(),
                    people: vec![
                        Person {
                            name: "Ann Named".into(),
                            title: "SWE".into(),
                            profile_url: Some("https://www.linkedin.com/in/ann-named/".into()),
                            degree: None,
                        },
                        Person {
                            name: "Cy Nolink".into(),
                            title: "Recruiter".into(),
                            profile_url: None,
                            degree: None,
                        },
                    ],
                },
                "2026-11-23T17:00:00Z".parse().unwrap(),
            )
            .unwrap();
        let runtime = runtime();
        let (window, view) = opened(cx, &database, &runtime, &["https://simplify.jobs/p/1"], &[note]);
        let id = |what: &str, name: &str| SharedString::from(format!("{what}-https://simplify.jobs/p/1|named|{name}"));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find(id("draft", "Ann Named")).label(),
                Some("Draft to Ann Named")
            );
            assert_eq!(window.find(id("profile", "Ann Named")).label(), Some("Open profile"));
            // No link in the note: the draft looks the profile up first, and there is none to open yet.
            assert_eq!(
                window.find(id("draft", "Cy Nolink")).label(),
                Some("Draft to Cy Nolink")
            );
            assert!(window.try_find(id("profile", "Cy Nolink")).is_none());
        })
        .unwrap();
        assert!(
            view.read_with(cx, |view, _| view.reachable())
                .contains("https://simplify.jobs/p/1")
        );
    }

    #[gpui_kit::test]
    fn each_person_at_a_posting_can_be_reached_on_their_own(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        seeded(&database);
        let person = |name: &str, profile: Option<&str>, degree: &str| Person {
            name: name.into(),
            title: "Software Engineer".into(),
            profile_url: profile.map(Into::into),
            degree: Some(degree.into()),
        };
        // Bo Sample already has a draft about this posting. Di Other and Ed Nolink do not.
        Store::open(&database)
            .unwrap()
            .save_check(&Check {
                posting_link: "https://simplify.jobs/p/1".into(),
                verdict: Verdict::Connection,
                team: None,
                hiring_managers: Vec::new(),
                people: vec![
                    person("Bo Sample", Some("https://www.linkedin.com/in/bo-sample/"), "2nd"),
                    person("Di Other", Some("https://www.linkedin.com/in/di-other/"), "1st"),
                    person("Ed Nolink", None, "2nd"),
                ],
                lookup_deferred: false,
                note: None,
                checked_at: "2026-11-23T17:00:00Z".parse().unwrap(),
            })
            .unwrap();
        let runtime = runtime();
        let (window, _) = opened(cx, &database, &runtime, &["https://simplify.jobs/p/1"], &[]);
        let id = |what: &str, profile: &str| {
            SharedString::from(format!(
                "{what}-https://simplify.jobs/p/1|https://www.linkedin.com/in/{profile}/"
            ))
        };
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find(id("draft", "bo-sample")).is_none());
            assert_eq!(window.find(id("draft", "di-other")).label(), Some("Draft to Di Other"));
            for profile in ["bo-sample", "di-other"] {
                assert_eq!(window.find(id("profile", profile)).label(), Some("Open profile"));
            }
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn a_person_messaged_about_one_posting_is_not_offered_a_draft_at_another(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let id = seeded(&database);
        let mut store = Store::open(&database).unwrap();
        store
            .set_draft_status(id, Outreach::Sent, "2026-11-24T18:00:00Z".parse().unwrap())
            .unwrap();
        // The other posting names Bo too, under another form of the same profile link, and Cy.
        let bo = "https://linkedin.com/in/bo-sample?trk=people";
        store
            .save_check(&Check {
                posting_link: "https://simplify.jobs/p/2".into(),
                verdict: Verdict::TeamMember,
                team: None,
                hiring_managers: Vec::new(),
                people: vec![
                    Person {
                        name: "Bo Sample".into(),
                        title: "Storage Engineer".into(),
                        profile_url: Some(bo.into()),
                        degree: Some("2nd".into()),
                    },
                    Person {
                        name: "Cy Person".into(),
                        title: "Software Engineer".into(),
                        profile_url: Some("https://www.linkedin.com/in/cy-person/".into()),
                        degree: Some("2nd".into()),
                    },
                ],
                lookup_deferred: false,
                note: None,
                checked_at: "2026-11-24T19:00:00Z".parse().unwrap(),
            })
            .unwrap();
        let runtime = runtime();
        let (window, _) = opened(cx, &database, &runtime, &["https://simplify.jobs/p/2"], &[]);
        let id = |what: &str, profile: &str| SharedString::from(format!("{what}-https://simplify.jobs/p/2|{profile}"));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find(id("draft", bo)).is_none());
            assert_eq!(
                window.find(id("messaged", bo)).label(),
                Some("messaged Nov 24, about Backend Engineer at Example Co")
            );
            let cy = "https://www.linkedin.com/in/cy-person/";
            assert_eq!(window.find(id("draft", cy)).label(), Some("Draft to Cy Person"));
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn a_row_click_is_never_dropped_and_each_row_shows_its_own_work(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let id = seeded(&database);
        // Sample Inc now has an engineer with a profile and no draft yet, so its row offers one.
        Store::open(&database)
            .unwrap()
            .save_check(&Check {
                posting_link: "https://simplify.jobs/p/2".into(),
                verdict: Verdict::TeamMember,
                team: None,
                hiring_managers: Vec::new(),
                people: vec![Person {
                    name: "Cy Person".into(),
                    title: "Software Engineer".into(),
                    profile_url: Some("https://www.linkedin.com/in/cy-person/".into()),
                    degree: Some("2nd".into()),
                }],
                lookup_deferred: false,
                note: None,
                checked_at: "2026-11-23T17:00:00Z".parse().unwrap(),
            })
            .unwrap();
        let runtime = runtime();
        let (window, view) = opened(
            cx,
            &database,
            &runtime,
            &["https://simplify.jobs/p/1", "https://simplify.jobs/p/2"],
            &[],
        );
        let posting = RowKey::Person(
            "https://simplify.jobs/p/2".into(),
            "https://www.linkedin.com/in/cy-person/".into(),
        );
        let draft = RowKey::Draft(id);

        // A scheduled check is running. A click on a row still does something, and says so on the row:
        // here the answers file is missing, which used to fail at the top of the other column.
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, _| view.working = Some("checking postings".into()));
            window.render_frame(cx);
            window.click(
                "draft-https://simplify.jobs/p/2|https://www.linkedin.com/in/cy-person/",
                cx,
            );
            window.render_frame(cx);
            assert!(
                window
                    .find("said-https://simplify.jobs/p/2|https://www.linkedin.com/in/cy-person/")
                    .label()
                    .unwrap()
                    .starts_with("Could not read your answers")
            );
        })
        .unwrap();

        // Two rows work at once. Each shows its own disabled "…ing" button right away.
        let (finish_posting, posting_done) = tokio::sync::oneshot::channel::<Result<Finished, String>>();
        let (finish_draft, draft_done) = tokio::sync::oneshot::channel::<Result<Finished, String>>();
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.run_row(
                    posting.clone(),
                    "drafting…",
                    async move { posting_done.await.unwrap() },
                    window,
                    cx,
                );
                view.run_row(
                    draft.clone(),
                    "typing in chrome…",
                    async move { draft_done.await.unwrap() },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            assert_eq!(
                window
                    .find("draft-https://simplify.jobs/p/2|https://www.linkedin.com/in/cy-person/")
                    .label(),
                Some("drafting…")
            );
            assert_eq!(
                window.find(SharedString::from(format!("pending-{id}"))).label(),
                Some("typing in chrome…")
            );
            assert!(window.try_find(SharedString::from(format!("approve-{id}"))).is_none());
        })
        .unwrap();
        finish_draft
            .send(Err("the profile has no Message button".into()))
            .unwrap();
        assert_eq!(
            settled(cx, &view, &draft),
            RowState::Failed("the profile has no Message button".into())
        );
        // The other row is still drafting; the failure did not touch it.
        assert!(matches!(
            view.read_with(cx, |view, _| view.row_state(&posting).cloned()),
            Some(RowState::Working(_))
        ));
        finish_posting
            .send(Ok(Finished {
                said: "Drafted a connection note to Cy Person. It is below, outlined.".into(),
                draft: Some(id),
            }))
            .unwrap();
        settled(cx, &view, &posting);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window
                    .find("said-https://simplify.jobs/p/2|https://www.linkedin.com/in/cy-person/")
                    .label(),
                Some("Drafted a connection note to Cy Person. It is below, outlined.")
            );
            assert_eq!(
                window.find(SharedString::from(format!("said-draft-{id}"))).label(),
                Some("the profile has no Message button")
            );
            assert!(window.try_find(SharedString::from(format!("approve-{id}"))).is_some());
            assert_eq!(view.read(cx).outlined, Some(id));
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn a_skipped_or_typed_draft_resets_to_waiting_and_nothing_else_moves(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let id = seeded(&database);
        let runtime = runtime();
        let (window, view) = opened(cx, &database, &runtime, &["https://simplify.jobs/p/1"], &[]);
        let checks = || Store::open(&database).unwrap().checks().unwrap();
        let before = checks();
        let at: Timestamp = "2026-11-23T18:00:00Z".parse().unwrap();
        for status in [Outreach::Skipped, Outreach::Typed] {
            Store::open(&database)
                .unwrap()
                .set_draft_status(id, status, at)
                .unwrap();
            cx.update_window(window, |_, window, cx| {
                view.update(cx, |view, _| view.reload());
                window.render_frame(cx);
                window.click(SharedString::from(format!("reset-{id}")), cx);
                window.render_frame(cx);
                assert_eq!(
                    window.find(SharedString::from(format!("draft-{id}"))).label(),
                    Some("Bo Sample · Backend Engineer at Example Co · drafted")
                );
                assert_eq!(
                    window.find(SharedString::from(format!("said-draft-{id}"))).label(),
                    Some("Back to waiting for your approval.")
                );
                assert!(window.try_find(SharedString::from(format!("approve-{id}"))).is_some());
                assert_eq!(
                    view.read(cx).draft_status("https://simplify.jobs/p/1"),
                    Some(Outreach::Drafted)
                );
            })
            .unwrap();
            let draft = Store::open(&database).unwrap().draft(id).unwrap().unwrap();
            assert_eq!((draft.status, draft.slot), (Outreach::Drafted, Slot::Note));
            assert_eq!(draft.text, "Hi Bo, I applied to the backend role on Storage.");
        }
        assert_eq!(checks(), before);
        // A sent draft offers no reset.
        Store::open(&database)
            .unwrap()
            .set_draft_status(id, Outreach::Sent, at)
            .unwrap();
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, _| view.reload());
            window.render_frame(cx);
            assert!(window.try_find(SharedString::from(format!("reset-{id}"))).is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn a_card_shows_its_postings_check_and_draft_and_a_skip_decides_the_draft(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let id = seeded(&database);
        let runtime = runtime();
        let (window, view) = opened(
            cx,
            &database,
            &runtime,
            &["https://simplify.jobs/p/1", "https://simplify.jobs/p/2"],
            &[],
        );
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("check-https://simplify.jobs/p/1").label(),
                Some("Team member found: Bo Sample, Storage Engineer (2nd)")
            );
            assert_eq!(
                window.find("check-https://simplify.jobs/p/2").label(),
                Some("None, apply cold")
            );
            assert_eq!(
                window.find(SharedString::from(format!("draft-{id}"))).label(),
                Some("Bo Sample · Backend Engineer at Example Co · drafted")
            );
            // The draft exists, so the check offers no second one.
            assert!(window.try_find("draft-https://simplify.jobs/p/1").is_none());
            let outreach = view.read(cx);
            assert_eq!(
                outreach.reachable(),
                HashSet::from(["https://simplify.jobs/p/1".to_owned()])
            );
            assert_eq!(
                outreach.draft_status("https://simplify.jobs/p/1"),
                Some(Outreach::Drafted)
            );
            assert_eq!(outreach.draft_status("https://simplify.jobs/p/2"), None);
            // A posting's draft does not wait on the Posts tab.
            assert_eq!(outreach.waiting(), 0);

            view.update(cx, |view, cx| view.set_status(id, Outreach::Skipped, cx));
            window.render_frame(cx);
            assert_eq!(
                window.find(SharedString::from(format!("draft-{id}"))).label(),
                Some("Bo Sample · Backend Engineer at Example Co · skipped")
            );
            assert!(window.try_find(SharedString::from(format!("approve-{id}"))).is_none());
            assert_eq!(
                view.read(cx).draft_status("https://simplify.jobs/p/1"),
                Some(Outreach::Skipped)
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn the_posts_tab_sorts_posts_into_found_drafted_sent_and_rejected(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let posting_draft = seeded(&database);
        let at: Timestamp = "2026-11-23T17:00:00Z".parse().unwrap();
        let post_draft = Store::open(&database)
            .unwrap()
            .add_draft(&Draft {
                id: 0,
                about: About::Post("https://www.linkedin.com/feed/update/urn:li:activity:1/".into()),
                person: "Di Poster".into(),
                headline: "Engineering Manager".into(),
                profile_url: "https://www.linkedin.com/in/di-poster/".into(),
                slot: Slot::Note,
                subject: None,
                text: "Hi Di, I saw your post about the backend team.".into(),
                status: Outreach::Drafted,
                created_at: at,
                updated_at: at,
                recipient_email: None,
                gmail_draft_id: None,
                gmail_account: None,
            })
            .unwrap()
            .unwrap();
        let post = |link: &str, poster: &str, found_at: &str, outreach: Outreach, notes: &str| HiringPost {
            post_link: link.into(),
            role: "Backend Engineer".into(),
            found_at: found_at.parse().unwrap(),
            poster: poster.into(),
            company: "Example Co".into(),
            score: 72,
            variant: "Backend/Infra".into(),
            outreach,
            notes: Some(notes.into()),
        };
        let update = "https://www.linkedin.com/feed/update/urn:li:activity";
        let store = Store::open(&database).unwrap();
        for found in [
            post(
                &format!("{update}:1/"),
                "Di Poster",
                "2026-11-23T17:00:00Z",
                Outreach::Drafted,
                "72, Backend/Infra",
            ),
            post(
                &format!("{update}:2/"),
                "Ed Older",
                "2026-11-22T17:00:00Z",
                Outreach::Drafted,
                "Drafted in the sheet",
            ),
            post(
                &format!("{update}:3/"),
                "Fay Newer",
                "2026-11-23T19:00:00Z",
                Outreach::NotStarted,
                "Added by you",
            ),
            post(
                &format!("{update}:4/"),
                "Gus Skipped",
                "2026-11-23T20:00:00Z",
                Outreach::Skipped,
                "Skipped - senior roles only",
            ),
            HiringPost {
                company: "Zeta Labs".into(),
                ..post(
                    "https://www.linkedin.com/search/results/content/?keywords=hiring",
                    "Hal Searched",
                    "2026-11-21T17:00:00Z",
                    Outreach::NotStarted,
                    "From the tracker",
                )
            },
        ] {
            assert!(store.add_hiring_post(&found).unwrap());
        }
        let fay = maverick_core::linkedin::Post {
            poster: "Fay Newer".into(),
            poster_url: Some("https://www.linkedin.com/in/fay-newer/".into()),
            headline: "Engineering Manager at Example Co | Hiring".into(),
            degree: Some("2nd".into()),
            text: "My team is hiring a backend engineer.\nApply here:\nhttps://lnkd.in/gFay1".into(),
            complete: true,
            links: vec!["https://lnkd.in/gFay1".into()],
        };
        store.save_post_reading(&format!("{update}:3/"), &fay, at).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let background = runtime.handle().clone();
        let browser = cx.update(|cx| {
            cx.new(|cx| {
                Browser::new(
                    Bridge::new(),
                    background,
                    Ok("/x".into()),
                    None,
                    Some(database.clone()),
                    cx,
                )
            })
        });
        let (window, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| OutreachView::new(browser, None, window, cx))
            })
            .unwrap()
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let (drafted, sent, found) = view.read(cx).dashboard_counts(at);
            assert_eq!((drafted, sent.len(), found), (2, 0, 3));
            // A draft waits on the user, so the tab opens on drafted.
            assert_eq!(view.read(cx).waiting(), 1);
            let switches = ["found", "drafted", "sent", "rejected"].map(|name| {
                window
                    .find(SharedString::from(format!("posts-{name}")))
                    .label()
                    .map(str::to_owned)
            });
            assert_eq!(
                switches,
                ["Found · 2", "Drafted · 2", "Sent · 0", "Rejected · 1"].map(|label| Some(label.to_owned()))
            );
            assert!(
                window
                    .try_find(SharedString::from(format!("draft-{post_draft}")))
                    .is_some()
            );
            // A posting's draft stays on its Jobs card.
            assert!(
                window
                    .try_find(SharedString::from(format!("draft-{posting_draft}")))
                    .is_none()
            );
            assert!(window.try_find("check-https://simplify.jobs/p/1").is_none());
            assert!(
                window
                    .try_find(SharedString::from(format!("reject-{post_draft}")))
                    .is_some()
            );
            assert_eq!(
                window.find("post-0").label(),
                Some("Ed Older · Backend Engineer at Example Co · drafted elsewhere")
            );
            assert!(window.try_find("post-1").is_none());

            // Found lists the posts with no draft, newest first; a post the tracker links to a
            // search page offers no draft.
            window.click("posts-found", cx);
            window.render_frame(cx);
            assert_eq!(
                window.find("post-0").label(),
                Some("Fay Newer · Backend Engineer at Example Co · no draft")
            );
            assert!(window.try_find("draft-post-0").is_some());
            // The card names where the poster works apart from the company that is hiring.
            assert_eq!(window.find("post-0-works-at").label(), Some("works at Example Co"));
            assert_eq!(
                window.find("post-0-hiring-for").label(),
                Some("hiring for Backend Engineer at Example Co")
            );
            assert_eq!(
                window.find("post-1").label(),
                Some("Hal Searched · Backend Engineer at Zeta Labs · no draft")
            );
            assert_eq!(window.find("post-1-works-at").label(), Some("works at: not read yet"));
            assert!(window.try_find("draft-post-1").is_none());
            assert!(window.try_find("post-2").is_none());

            // A card opens its post in the side pane: the poster, their headline, the post and
            // the link it gives to apply.
            assert!(window.try_find("post-pane").is_none());
            window.click("post-0", cx);
            window.render_frame(cx);
            assert_eq!(window.find("post-pane").label(), Some("The post by Fay Newer"));
            assert_eq!(window.find("post-poster").label(), Some("Fay Newer"));
            assert_eq!(
                window.find("post-headline").label(),
                Some("Engineering Manager at Example Co | Hiring")
            );
            assert_eq!(
                window.find("post-text").label(),
                Some("My team is hiring a backend engineer.\nApply here:\nhttps://lnkd.in/gFay1")
            );
            assert_eq!(
                window.find("post-apply").label(),
                Some("apply link https://lnkd.in/gFay1")
            );
            assert!(window.try_find("add-job").is_some());
            assert!(window.try_find("open-poster").is_some());
            // A post Maverick never read has no text to show and no link, so the referral is the way in.
            window.click("post-1", cx);
            window.render_frame(cx);
            assert_eq!(window.find("post-pane").label(), Some("The post by Hal Searched"));
            assert!(window.try_find("post-text").is_none());
            assert_eq!(
                window.find("post-apply").label(),
                Some("The post gives no link to apply. Ask Hal for a referral instead.")
            );
            assert!(window.try_find("add-job").is_none());
            // A second click on the open card closes the pane, and so does close.
            window.click("post-1", cx);
            window.render_frame(cx);
            assert!(window.try_find("post-pane").is_none());
            window.click("post-0", cx);
            window.render_frame(cx);
            window.click("close-post", cx);
            window.render_frame(cx);
            assert!(window.try_find("post-pane").is_none());

            // A rejected post leaves the queue for rejected, and restore brings it back.
            window.click("reject-post-0", cx);
            window.render_frame(cx);
            assert_eq!(window.find("posts-found").label(), Some("Found · 1"));
            assert_eq!(window.find("posts-rejected").label(), Some("Rejected · 2"));
            assert_eq!(
                window.find("post-0").label(),
                Some("Hal Searched · Backend Engineer at Zeta Labs · no draft")
            );
            window.click("posts-rejected", cx);
            window.render_frame(cx);
            assert_eq!(
                window.find("post-0").label(),
                Some("Gus Skipped · Backend Engineer at Example Co · rejected")
            );
            assert_eq!(
                window.find("post-1").label(),
                Some("Fay Newer · Backend Engineer at Example Co · rejected")
            );
            assert!(window.try_find("draft-post-1").is_none());
            window.click("restore-post-1", cx);
            window.render_frame(cx);
            assert_eq!(window.find("posts-found").label(), Some("Found · 2"));
            assert!(window.try_find("post-1").is_none());

            // A search narrows every section and its count.
            view.update(cx, |view, cx| {
                view.query = Search::new("zeta");
                cx.notify();
            });
            window.click("posts-found", cx);
            window.render_frame(cx);
            assert_eq!(window.find("posts-found").label(), Some("Found · 1"));
            assert_eq!(window.find("posts-drafted").label(), Some("Drafted · 0"));
            assert_eq!(
                window.find("post-0").label(),
                Some("Hal Searched · Backend Engineer at Zeta Labs · no draft")
            );
            assert!(window.try_find("post-1").is_none());
        })
        .unwrap();
        let status = |link: &str| {
            Store::open(&database)
                .unwrap()
                .hiring_posts()
                .unwrap()
                .into_iter()
                .find(|post| post.post_link == link)
                .unwrap()
                .outreach
        };
        assert_eq!(status(&format!("{update}:3/")), Outreach::NotStarted);

        // Rejecting a draft moves it, and its post, to rejected; restore puts the draft back.
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.query = Search::default();
                view.show_section(PostsSection::Drafted, cx);
            });
            window.render_frame(cx);
            window.click(SharedString::from(format!("reject-{post_draft}")), cx);
            window.render_frame(cx);
            assert!(
                window
                    .try_find(SharedString::from(format!("draft-{post_draft}")))
                    .is_none()
            );
            window.click("posts-rejected", cx);
            window.render_frame(cx);
            assert_eq!(
                window.find(SharedString::from(format!("draft-{post_draft}"))).label(),
                Some("Di Poster · Backend Engineer at Example Co · post · rejected")
            );
            window.click(SharedString::from(format!("restore-{post_draft}")), cx);
            window.render_frame(cx);
            assert!(
                window
                    .try_find(SharedString::from(format!("draft-{post_draft}")))
                    .is_none()
            );
            assert_eq!(window.find("posts-drafted").label(), Some("Drafted · 2"));
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn a_note_marked_sent_leaves_drafted_for_sent(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let at: Timestamp = "2026-11-23T17:00:00Z".parse().unwrap();
        let update = "https://www.linkedin.com/feed/update/urn:li:activity";
        let store = Store::open(&database).unwrap();
        let post = |n: u8, poster: &str, outreach: Outreach| HiringPost {
            post_link: format!("{update}:{n}/"),
            role: "Backend Engineer".into(),
            found_at: at,
            poster: poster.into(),
            company: "Example Co".into(),
            score: 72,
            variant: "Backend/Infra".into(),
            outreach,
            notes: None,
        };
        // Di Poster has a draft in Maverick. Jo Sheet's note went out before Maverick, so only the sheet knows.
        for found in [
            post(1, "Di Poster", Outreach::Drafted),
            post(2, "Jo Sheet", Outreach::Sent),
        ] {
            assert!(store.add_hiring_post(&found).unwrap());
        }
        let id = store
            .add_draft(&Draft {
                id: 0,
                about: About::Post(format!("{update}:1/")),
                person: "Di Poster".into(),
                headline: "Engineering Manager".into(),
                profile_url: "https://www.linkedin.com/in/di-poster/".into(),
                slot: Slot::Note,
                subject: None,
                text: "Hi Di, I saw your post about the backend team.".into(),
                status: Outreach::Typed,
                created_at: at,
                updated_at: at,
                recipient_email: None,
                gmail_draft_id: None,
                gmail_account: None,
            })
            .unwrap()
            .unwrap();
        drop(store);
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let background = runtime.handle().clone();
        let browser = cx.update(|cx| {
            cx.new(|cx| Browser::new(Bridge::new(), background, Ok("/x".into()), None, Some(database), cx))
        });
        let (window, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| OutreachView::new(browser, None, window, cx))
            })
            .unwrap()
        });
        let card = SharedString::from(format!("draft-{id}"));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("posts-drafted").label(), Some("Drafted · 1"));
            assert_eq!(window.find("posts-sent").label(), Some("Sent · 1"));
            assert!(window.try_find(card.clone()).is_some());
            assert!(window.try_find("post-0").is_none());

            view.update(cx, |view, cx| view.set_status(id, Outreach::Sent, cx));
            window.render_frame(cx);
            assert_eq!(window.find("posts-drafted").label(), Some("Drafted · 0"));
            assert_eq!(window.find("posts-sent").label(), Some("Sent · 2"));
            assert!(window.try_find(card.clone()).is_none());

            view.update(cx, |view, cx| view.show_section(PostsSection::Sent, cx));
            window.render_frame(cx);
            assert_eq!(
                window.find(card.clone()).label(),
                Some("Di Poster · Backend Engineer at Example Co · post · sent")
            );
            assert_eq!(
                window.find("post-0").label(),
                Some("Jo Sheet · Backend Engineer at Example Co · sent")
            );
            // Its note is out, so the post offers no draft.
            assert!(window.try_find("draft-post-0").is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn emails_show_on_posts_and_people_rows_and_copy_to_clipboard(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let at: Timestamp = "2026-11-23T17:00:00Z".parse().unwrap();
        let store = Store::open(&database).unwrap();
        store
            .add_hiring_post(&HiringPost {
                post_link: "https://www.linkedin.com/posts/ada_hiring/".into(),
                role: "Systems Engineer".into(),
                found_at: at,
                poster: "Ada Lovelace".into(),
                company: "Analytical".into(),
                score: 90,
                variant: "Backend".into(),
                outreach: Outreach::NotStarted,
                notes: None,
            })
            .unwrap();
        store
            .save_post_reading(
                "https://www.linkedin.com/posts/ada_hiring/",
                &maverick_core::linkedin::Post {
                    poster: "Ada Lovelace".into(),
                    poster_url: Some("https://www.linkedin.com/in/ada-lovelace/".into()),
                    headline: "Staff Engineer at Analytical".into(),
                    degree: Some("2nd".into()),
                    text: "We are hiring! Email me at ada.lovelace@analytical.io.".into(),
                    complete: true,
                    links: Vec::new(),
                },
                at,
            )
            .unwrap();
        store.sync_local_emails(at).unwrap();
        store
            .add_hiring_post(&HiringPost {
                post_link: "https://www.linkedin.com/posts/bo_hiring/".into(),
                role: "Infra Engineer".into(),
                found_at: at,
                poster: "Bo NoEmail".into(),
                company: "QuietCo".into(),
                score: 82,
                variant: "Backend".into(),
                outreach: Outreach::NotStarted,
                notes: None,
            })
            .unwrap();
        drop(store);

        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let background = runtime.handle().clone();
        let browser = cx.update(|cx| {
            cx.new(|cx| Browser::new(Bridge::new(), background, Ok("/x".into()), None, Some(database), cx))
        });
        let (window, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| OutreachView::new(browser, None, window, cx))
            })
            .unwrap()
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            // Bo (newer id) has no email yet -> offers "find email"; Ada has an extracted email -> click copies it + offers "draft email".
            assert!(window.try_find("post-0-find-email").is_some());
            assert_eq!(
                window.find("post-1-email").label(),
                Some("Copy email ada.lovelace@analytical.io")
            );
            assert!(window.try_find("post-1-draft-email").is_some());
            view.update(cx, |view, cx| view.copy_email("ada.lovelace@analytical.io".into(), cx));
        })
        .unwrap();
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied.as_deref(), Some("ada.lovelace@analytical.io"));
    }

    #[gpui_kit::test]
    fn email_draft_cards_show_save_to_gmail_and_open_gmail_after_saving(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let at: Timestamp = "2026-12-03T18:00:00Z".parse().unwrap();
        let post_link = "https://www.linkedin.com/posts/ada_hiring/";
        let store = Store::open(&database).unwrap();
        store
            .add_hiring_post(&HiringPost {
                post_link: post_link.into(),
                role: "Systems Engineer".into(),
                found_at: at,
                poster: "Ada Lovelace".into(),
                company: "Analytical".into(),
                score: 90,
                variant: "Backend".into(),
                outreach: Outreach::Drafted,
                notes: None,
            })
            .unwrap();
        let id = store
            .add_draft(&Draft {
                id: 0,
                about: About::Post(post_link.into()),
                person: "Ada Lovelace".into(),
                headline: "Staff Engineer at Analytical".into(),
                profile_url: "https://www.linkedin.com/in/ada-lovelace/".into(),
                slot: Slot::Email,
                subject: Some("Systems Engineer role at Analytical".into()),
                text: "Hi Ada,\n\nI saw your post about the Systems Engineer role and attached my resume.".into(),
                status: Outreach::Drafted,
                created_at: at,
                updated_at: at,
                recipient_email: Some("ada.lovelace@analytical.io".into()),
                gmail_draft_id: None,
                gmail_account: None,
            })
            .unwrap()
            .unwrap();
        drop(store);

        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let background = runtime.handle().clone();
        let browser = cx.update(|cx| {
            cx.new(|cx| {
                Browser::new(
                    Bridge::new(),
                    background,
                    Ok("/x".into()),
                    None,
                    Some(database.clone()),
                    cx,
                )
            })
        });
        let (window, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| OutreachView::new(browser, None, window, cx))
            })
            .unwrap()
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window
                    .try_find(SharedString::from(format!("save-gmail-{id}")))
                    .is_some()
            );
            assert!(
                window
                    .try_find(SharedString::from(format!("draft-linkedin-{id}")))
                    .is_some()
            );
            assert!(window.try_find(SharedString::from(format!("approve-{id}"))).is_none());
            assert!(window.try_find(SharedString::from(format!("switch-{id}"))).is_none());

            let mut store = Store::open(&database).unwrap();
            store.save_gmail_draft(id, "r-99", "me@gmail.com", at).unwrap();
            drop(store);
            view.update(cx, |view, cx| {
                view.reload();
                cx.notify();
            });
            window.render_frame(cx);
            assert!(
                window
                    .try_find(SharedString::from(format!("open-gmail-{id}")))
                    .is_some()
            );
            assert!(
                window
                    .try_find(SharedString::from(format!("resave-gmail-{id}")))
                    .is_some()
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn posting_section_shows_hiring_manager_team_and_three_reach_out_tiers(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let _ = seeded(&database);
        let at: Timestamp = "2026-11-24T19:00:00Z".parse().unwrap();
        let mut store = Store::open(&database).unwrap();
        store
            .replace_connections(&[
                Connection {
                    first_name: "Ada".into(),
                    last_name: "Connected".into(),
                    profile_url: Some("https://www.linkedin.com/in/ada-connected/".into()),
                    email: None,
                    company: "Example Co".into(),
                    position: "Senior Storage Engineer".into(),
                    connected_on: None,
                },
                Connection {
                    first_name: "Ben".into(),
                    last_name: "General".into(),
                    profile_url: Some("https://www.linkedin.com/in/ben-general/".into()),
                    email: None,
                    company: "Example Co".into(),
                    position: "Staff Billing Engineer".into(),
                    connected_on: None,
                },
            ])
            .unwrap();
        store
            .save_check(&Check {
                posting_link: "https://simplify.jobs/p/1".into(),
                verdict: Verdict::Connection,
                team: Some("Storage".into()),
                hiring_managers: vec![Person {
                    name: "Pat Manager".into(),
                    title: "Engineering Manager, Storage".into(),
                    profile_url: Some("https://www.linkedin.com/in/pat-manager/".into()),
                    degree: Some("2nd".into()),
                }],
                people: vec![
                    Person {
                        name: "Cara Unconnected".into(),
                        title: "Software Engineer, Storage".into(),
                        profile_url: Some("https://www.linkedin.com/in/cara-unconnected/".into()),
                        degree: Some("2nd".into()),
                    },
                    Person {
                        name: "Dan Company".into(),
                        title: "Technical Recruiter".into(),
                        profile_url: Some("https://www.linkedin.com/in/dan-company/".into()),
                        degree: Some("3rd+".into()),
                    },
                ],
                lookup_deferred: false,
                note: None,
                checked_at: at,
            })
            .unwrap();
        drop(store);

        let runtime = runtime();
        let (window, _) = opened(
            cx,
            &database,
            &runtime,
            &["https://simplify.jobs/p/1", "https://simplify.jobs/p/2"],
            &[],
        );
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("hiring-manager-https://simplify.jobs/p/1").label(),
                Some("Hiring manager: Pat Manager")
            );
            assert_eq!(
                window.find("team-https://simplify.jobs/p/1").label(),
                Some("Team: Storage")
            );
            assert_eq!(
                window.find("tier-team-connected-https://simplify.jobs/p/1").label(),
                Some("tier 1 · connected on this team (1)")
            );
            assert_eq!(
                window.find("tier-team-unconnected-https://simplify.jobs/p/1").label(),
                Some("tier 2 · on this team (not connected) (1)")
            );
            assert_eq!(
                window.find("tier-company-general-https://simplify.jobs/p/1").label(),
                Some("tier 3 · general people at example co (2)")
            );

            assert_eq!(
                window.find("hiring-manager-https://simplify.jobs/p/2").label(),
                Some("Hiring manager: Unclear")
            );
            assert_eq!(
                window.find("team-https://simplify.jobs/p/2").label(),
                Some("Team: Unclear")
            );
        })
        .unwrap();
    }
}
