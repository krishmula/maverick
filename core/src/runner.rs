//! Applies to the approved postings: runs the queue, fills the forms and records what was sent.
//!
//! One task on tokio, the `Actor`, owns all of it. The window holds a `Runner`, sends it commands
//! and draws the snapshots that come back. It never changes the queue itself.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};

use crate::answers::{Answers, Given};
use crate::application_answers::Draft;
use crate::apply::{self, FillError, Report, Sent, System};
use crate::auto;
use crate::bridge::{self, Bridge, BridgeError, BrowserState, BrowserTab, ConnectionId, Tab, Unloaded};
use crate::eightfold;
use crate::jobs::{Activity, ActivityKind, Application, Decision, Failure, Stage};
use crate::limits::Limits;
use crate::page::Page;
use crate::platform::{address_of, application_key};
use crate::queue::{self, Queue, Step};
use crate::store::Store;

/// An application that was submitted since Maverick started.
#[derive(Clone, Debug, PartialEq)]
pub struct Applied {
    pub title: String,
    /// The posting's address.
    pub address: String,
    /// Why the local database could not record it, when it could not.
    pub not_saved: Option<String>,
}

/// How often a filled form is checked for a submission. The watch lasts as long as the tab, and
/// checks a fifth as often once the tab has waited a while.
const SUBMIT_CHECK_GAP: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 2000 });
const SUBMIT_SLOW_AFTER: Duration = Duration::from_secs(10 * 60);
/// How many entries of the activity log are held.
const ACTIVITY_HELD: usize = 2000;

/// What the window asks the runner to do.
#[derive(Debug)]
pub enum Command {
    /// Puts an approved posting in the queue. `auto_company` comes from `authorized`, read when
    /// the posting was approved: turning Auto-apply on later must not cover it.
    Enqueue {
        title: String,
        address: String,
        auto_company: Option<String>,
    },
    /// Takes a posting out of the queue if it has not started.
    Withdraw(String),
    Skip(String),
    /// Let Maverick finish.
    Finish(String),
    /// Opens the form again for review when its tab is gone.
    Reopen(String),
    /// Puts the saved answers back into the open tab.
    Restore(String),
    /// The user's answer to the question a form waits for.
    Answer {
        address: String,
        question: String,
        typed: String,
    },
    /// Records an application the user marked submitted.
    MarkSubmitted {
        title: String,
        address: String,
    },
    /// Narrows what Auto-apply may submit. `None` revokes all of it.
    Restrict(Option<auto::Scope>),
    SetOpenTabs(usize),
    SetParallel(usize),
    SetIdleMinutes(usize),
    Log(Activity),
}

/// Where everything stood after the runner handled a command or some news.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub queue: Queue,
    /// Oldest first.
    pub applied: Vec<Applied>,
    /// The activity log, the newest first.
    pub activity: Arc<Vec<Activity>>,
    /// How many commands it covers.
    handled: u64,
}

impl Snapshot {
    /// Shows `entry` at the top of the activity log.
    pub fn log(&mut self, entry: Activity) {
        add_entry(&mut self.activity, entry);
    }
}

fn add_entry(activity: &mut Arc<Vec<Activity>>, entry: Activity) {
    let activity = Arc::make_mut(activity);
    activity.insert(0, entry);
    activity.truncate(ACTIVITY_HELD);
}

/// The window's end of the runner. The runner stops when this is dropped.
pub struct Runner {
    commands: mpsc::UnboundedSender<Command>,
    sent: u64,
    shown: watch::Receiver<Arc<Snapshot>>,
}

impl Runner {
    pub fn start(bridge: Arc<Bridge>, tasks: Handle, answers_file: Option<PathBuf>, database: Option<PathBuf>) -> Self {
        let (actor, inbox) = Actor::new(bridge, tasks, answers_file, database);
        Self::run(actor, inbox)
    }

    fn run(actor: Actor, inbox: Inbox) -> Self {
        let (commands, received) = mpsc::unbounded_channel();
        let shown = actor.shown.subscribe();
        actor.tasks.clone().spawn(actor.run(received, inbox));
        Self {
            commands,
            sent: 0,
            shown,
        }
    }

    pub fn send(&mut self, command: Command) {
        self.sent += 1;
        // The receiver goes away only when the runner stopped, which `subscribe` reports.
        let _ = self.commands.send(command);
    }

    /// The newest snapshot, or none while the runner still has a command to handle. The window
    /// shows its own changes at once, and an older snapshot would take them back for a moment.
    pub fn snapshot(&self) -> Option<Arc<Snapshot>> {
        let shown = self.shown.borrow();
        (shown.handled == self.sent).then(|| shown.clone())
    }

    /// Wakes for each new snapshot, and fails once the runner stopped.
    pub fn subscribe(&self) -> watch::Receiver<Arc<Snapshot>> {
        self.shown.clone()
    }
}

/// The company Auto-apply may submit this posting for, when it covers the posting now.
pub fn authorized(database: Option<&Path>, address: &str, company: &str) -> Option<String> {
    database
        .filter(|db| auto::is_on(db) && auto::Scope::load(db).covers(address, company))
        .map(|_| company.to_owned())
}

/// News from the tasks the actor started.
#[derive(Debug)]
enum Event {
    Progress {
        address: String,
        progress: Progress,
    },
    FillEnded {
        address: String,
        title: String,
        /// The outer error says why the task itself stopped.
        ended: Result<Result<Filled, Stopped>, String>,
        restoring: bool,
        keep_for_review: bool,
    },
    /// A press of Submit on a form that was filled before.
    Pressed {
        address: String,
        title: String,
        sent: Result<Sent, String>,
    },
    /// `confirmed` says the site showed the application went through. Otherwise the user marked it submitted.
    Recorded {
        applied: Applied,
        confirmed: bool,
    },
    /// The watch on a tab ended: with the application recorded, or, as an error, with the address
    /// of the posting whose tab is gone. None when the watch itself stopped.
    WatchEnded {
        tab: (ConnectionId, i32),
        watched: Option<Result<Applied, String>>,
    },
}

/// What wakes the actor, besides commands.
struct Inbox {
    events: mpsc::UnboundedReceiver<Event>,
    states: watch::Receiver<BrowserState>,
}

struct Actor {
    bridge: Arc<Bridge>,
    tasks: Handle,
    answers_file: Option<PathBuf>,
    database: Option<PathBuf>,
    events: mpsc::UnboundedSender<Event>,
    shown: watch::Sender<Arc<Snapshot>>,
    handled: u64,
    queue: Queue,
    applied: Vec<Applied>,
    /// The activity log, the newest first.
    activity: Arc<Vec<Activity>>,
    /// Keeps each entry of the activity log in the local database, in the order they came.
    keeper: Option<mpsc::UnboundedSender<Activity>>,
    /// The tabs a watch for a submission follows now, so one tab never gets two.
    watching: HashSet<(ConnectionId, i32)>,
    /// Whether each started run may still press Submit, by posting address. A decision taken
    /// back while the form fills turns it off, so the form waits for the user instead.
    may_submit: HashMap<String, Arc<AtomicBool>>,
    /// Approved postings with no application recorded, as they stood when Maverick started, by
    /// the address of their form. An open tab on one of these forms gets watched again.
    unwatched: HashMap<String, (String, String)>,
    /// The postings whose form the extension unloaded, by address, until Maverick fills it again.
    unloaded: HashMap<String, Unloaded>,
    /// The Eightfold forms that stopped at a sign-in, by posting address, until Maverick goes on
    /// with them.
    sign_ins: HashMap<String, SignInWait>,
    idle_minutes: usize,
    state: BrowserState,
    /// Whether a run asks the application system if the posting is still open before it opens a
    /// tab. Tests turn it off, since the question goes to the system's servers.
    asks_if_closed: bool,
}

impl Actor {
    fn new(
        bridge: Arc<Bridge>,
        tasks: Handle,
        answers_file: Option<PathBuf>,
        database: Option<PathBuf>,
    ) -> (Self, Inbox) {
        let limits = database.as_deref().map(Limits::load).unwrap_or_default();
        let mut queue = Queue::new(saved_parallel(database.as_deref()), limits.open_tabs);
        if let Some(file) = database.clone() {
            let mut edits = bridge.application_edits();
            // Serialize edits so an older keystroke can never replace a newer one.
            tasks.spawn(async move {
                while let Some((id, edit)) = edits.recv().await {
                    let file = file.clone();
                    let saved = tokio::task::spawn_blocking(move || Store::open(&file)?.save_edit(id, &edit)).await;
                    if let Ok(Err(error)) = saved {
                        eprintln!("maverick: could not save an application edit: {error}");
                    }
                }
            });
        }
        let activity = database
            .as_deref()
            .and_then(|database| Store::open(database).ok()?.activity(ACTIVITY_HELD).ok())
            .unwrap_or_default();
        let keeper = database.clone().map(|database| {
            let (keeper, mut kept) = mpsc::unbounded_channel::<Activity>();
            tasks.spawn(async move {
                while let Some(entry) = kept.recv().await {
                    let database = database.clone();
                    let written = tokio::task::spawn_blocking(move || {
                        Store::open(&database).and_then(|mut store| store.record_activity(&entry))
                    })
                    .await;
                    if let Ok(Err(error)) = written {
                        eprintln!("maverick: could not keep an activity entry: {error}");
                    }
                }
            });
            keeper
        });
        let unwatched = database.as_deref().map(unsubmitted).unwrap_or_default();
        if let Some(addresses) = database
            .as_deref()
            .and_then(|path| Store::open(path).ok()?.draft_addresses().ok())
        {
            for address in addresses {
                if let Some((title, _)) = form_key(&address).and_then(|key| unwatched.get(&key)) {
                    queue.adopt(queue::Run {
                        auto_company: None,
                        system: None,
                        recoverable: true,
                        address,
                        title: title.clone(),
                        tab: None,
                        asked: None,
                        given: Vec::new(),
                        report: None,
                        step: Step::NeedsYou(REOPEN.into()),
                    });
                }
            }
        }
        let mut states = bridge.subscribe();
        let state = states.borrow_and_update().clone();
        let (events, received) = mpsc::unbounded_channel();
        let activity = Arc::new(activity);
        let shown = watch::Sender::new(Arc::new(Snapshot {
            queue: queue.clone(),
            applied: Vec::new(),
            activity: activity.clone(),
            handled: 0,
        }));
        let mut actor = Self {
            bridge,
            tasks,
            answers_file,
            idle_minutes: saved_idle_minutes(database.as_deref()),
            database,
            events,
            shown,
            handled: 0,
            queue,
            applied: Vec::new(),
            activity,
            keeper,
            watching: HashSet::new(),
            may_submit: HashMap::new(),
            unwatched,
            unloaded: HashMap::new(),
            sign_ins: HashMap::new(),
            state,
            asks_if_closed: true,
        };
        actor.watch_again();
        actor.publish();
        (
            actor,
            Inbox {
                events: received,
                states,
            },
        )
    }

    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>, mut inbox: Inbox) {
        loop {
            tokio::select! {
                // The user's word comes first: it can take back the leave to submit.
                biased;
                command = commands.recv() => {
                    let Some(command) = command else { return };
                    self.obey(command);
                    self.handled += 1;
                }
                Some(event) = inbox.events.recv() => self.follow(event),
                Ok(()) = inbox.states.changed() => {
                    let state = inbox.states.borrow_and_update().clone();
                    self.set_state(state);
                }
            }
            self.publish();
        }
    }

    /// Sends a snapshot when something in it changed. Chrome reports its tabs far more often than
    /// the queue changes.
    fn publish(&self) {
        self.shown.send_if_modified(|shown| {
            let same = shown.handled == self.handled
                && Arc::ptr_eq(&shown.activity, &self.activity)
                && shown.applied == self.applied
                && shown.queue == self.queue;
            if !same {
                *shown = Arc::new(Snapshot {
                    queue: self.queue.clone(),
                    applied: self.applied.clone(),
                    activity: self.activity.clone(),
                    handled: self.handled,
                });
            }
            !same
        });
    }

    fn obey(&mut self, command: Command) {
        match command {
            Command::Enqueue {
                title,
                address,
                auto_company,
            } => self.enqueue(title, address, auto_company),
            Command::Withdraw(address) => self.withdraw(&address),
            Command::Skip(address) => self.skip_application(&address),
            Command::Finish(address) => self.finish(&address),
            Command::Reopen(address) => self.reopen(&address),
            Command::Restore(address) => self.restore_tab(&address),
            Command::Answer {
                address,
                question,
                typed,
            } => self.answer(&address, &question, &typed),
            Command::MarkSubmitted { title, address } => self.record_submitted(title, address, false),
            Command::Restrict(scope) => self.restrict_auto_apply(scope.as_ref()),
            Command::SetOpenTabs(open_tabs) => {
                self.queue.set_open_tabs(open_tabs);
                self.pump();
            }
            Command::SetParallel(parallel) => self.set_parallel(parallel),
            Command::SetIdleMinutes(minutes) => self.set_idle_minutes(minutes),
            Command::Log(entry) => self.log(entry),
        }
    }

    fn follow(&mut self, event: Event) {
        match event {
            Event::Progress { address, progress } => self.note_progress(&address, progress),
            Event::FillEnded {
                address,
                title,
                ended,
                restoring,
                keep_for_review,
            } => self.end_fill(address, title, ended, restoring, keep_for_review),
            Event::Pressed { address, title, sent } => self.end_press(address, title, sent),
            Event::Recorded { applied, confirmed } => self.note_applied(applied, confirmed),
            Event::WatchEnded { tab, watched } => {
                self.watching.remove(&tab);
                match watched {
                    Some(Ok(applied)) => self.note_applied(applied, true),
                    Some(Err(address)) => self.note_closed(&address),
                    None => {}
                }
            }
        }
    }

    /// Adds an entry to the activity log and keeps it in the local database.
    fn log(&mut self, entry: Activity) {
        if let Some(keeper) = &self.keeper {
            // The receiver goes away only with the runtime.
            let _ = keeper.send(entry.clone());
        }
        add_entry(&mut self.activity, entry);
    }

    /// Logs where a queued posting's run is now, when the step is worth an entry.
    fn log_step(&mut self, address: &str) {
        let Some(run) = self.queue.get(address) else {
            return;
        };
        if let Some((kind, what)) = queue::logged(&run.step, run.report.as_ref()) {
            let entry = Activity::now(address, &run.title, kind, what);
            self.log(entry);
        }
    }

    /// Waits for the user to submit the form in `tab`, then records the application.
    fn watch_for_submit(&mut self, system: System, tab: Tab, title: String, address: String) {
        let watched_tab = (tab.connection, tab.tab.id);
        if !self.watching.insert(watched_tab) {
            return;
        }
        let (bridge, database) = (self.bridge.clone(), self.database.clone());
        let events = self.events.clone();
        let followed = self.tasks.spawn(async move {
            // The extension cannot look inside the pages of the other systems, so their tab's
            // address and title have to say it.
            let watched = if !system.extension_reads() {
                submitted_by_tab(&bridge, tab.connection, tab.tab.id, &tab.tab.url, &tab.tab.title).await
            } else {
                let confirmation = system.submitted();
                submitted(
                    &bridge,
                    tab.connection,
                    tab.tab.id,
                    confirmation,
                    SUBMIT_CHECK_GAP,
                    SUBMIT_SLOW_AFTER,
                )
                .await
            };
            match watched {
                Watched::Submitted => Ok(applied(database, title, address).await),
                Watched::Gone => Err(address),
            }
        });
        self.tasks.spawn(async move {
            let watched = followed.await.ok();
            let _ = events.send(Event::WatchEnded {
                tab: watched_tab,
                watched,
            });
        });
    }

    /// Closing a tab leaves the application available to reopen for review.
    fn note_closed(&mut self, address: &str) {
        if let Some(run) = self.queue.get_mut(address)
            && matches!(run.step, Step::Ready | Step::NeedsYou(_))
        {
            self.unloaded.remove(address);
            self.sign_ins.remove(address);
            run.step = Step::NeedsYou(REOPEN.into());
            run.recoverable = true;
            run.tab = None;
            run.report = None;
            run.asked = None;
            if let Some(key) = form_key(address) {
                self.unwatched.insert(key, (run.title.clone(), address.to_owned()));
            }
            self.log_step(address);
        }
        self.pump();
    }

    /// `confirmed` says the site showed the application went through. Otherwise the user marked it submitted.
    fn note_applied(&mut self, applied: Applied, confirmed: bool) {
        // The tab's watch and Maverick's own Submit can both see one application go through.
        let seen = self.applied.iter().any(|before| before.address == applied.address);
        if seen
            && self
                .queue
                .get(&applied.address)
                .is_some_and(|run| run.step == Step::Applied)
        {
            return;
        }
        self.forget_tab_answers(&applied.address);
        self.sign_ins.remove(&applied.address);
        if let Some(run) = self.queue.get_mut(&applied.address) {
            run.step = Step::Applied;
            run.tab = None;
        }
        let what = if confirmed {
            "The site confirmed the application, and Maverick recorded it."
        } else {
            "You marked it submitted."
        };
        let entry = Activity::now(&applied.address, &applied.title, ActivityKind::Applied, what);
        let entry = match &applied.not_saved {
            Some(why) => entry.with_detail(format!("The local database could not record it: {why}")),
            None => entry,
        };
        self.log(entry);
        // The user can mark a posting submitted while the tab watch still runs.
        if !self.applied.iter().any(|before| before.address == applied.address) {
            self.applied.push(applied);
        }
        self.pump();
    }

    /// Records a submitted application: one the system confirmed, or one the user marks
    /// submitted, such as on a site Maverick cannot fill.
    fn record_submitted(&mut self, title: String, address: String, confirmed: bool) {
        let (database, events) = (self.database.clone(), self.events.clone());
        self.tasks.spawn(async move {
            let applied = applied(database, title, address).await;
            let _ = events.send(Event::Recorded { applied, confirmed });
        });
    }

    /// A later opt-in must never authorize a previously queued application.
    fn enqueue(&mut self, title: String, address: String, auto_company: Option<String>) {
        let fresh = self
            .queue
            .get(&address)
            .is_none_or(|run| matches!(run.step, Step::Failed(..)));
        self.queue.add(title, address.clone());
        if fresh && let Some(run) = self.queue.get_mut(&address) {
            run.auto_company = auto_company;
        }
        self.pump();
    }

    /// Narrow permissions for queued and active forms, leaving explicit handbacks alone.
    fn restrict_auto_apply(&mut self, scope: Option<&auto::Scope>) {
        let revoked: Vec<_> = self
            .queue
            .runs()
            .iter()
            .filter(|run| {
                run.auto_company
                    .as_ref()
                    .is_some_and(|company| !scope.is_some_and(|s| s.covers(&run.address, company)))
            })
            .map(|run| run.address.clone())
            .collect();
        for address in revoked {
            self.queue.get_mut(&address).unwrap().auto_company = None;
            if let Some(flag) = self.may_submit.get(&address) {
                flag.store(false, Ordering::SeqCst);
            }
        }
    }

    /// Takes a posting out of the queue if it has not started.
    fn withdraw(&mut self, address: &str) {
        self.queue.withdraw(address);
        // A form waiting on a sign-in keeps its tab, but Maverick no longer goes on with it.
        self.sign_ins.remove(address);
        if let Some(may_submit) = self.may_submit.remove(address) {
            may_submit.store(false, Ordering::SeqCst);
        }
    }

    fn forget_tab_answers(&self, address: &str) {
        if let Some(tab) = self.queue.get(address).and_then(|run| run.tab.clone()) {
            let bridge = self.bridge.clone();
            self.tasks.spawn(async move {
                let _ = bridge
                    .request(tab.connection, &bridge::Command::ForgetAnswers { tab_id: tab.tab.id })
                    .await;
            });
        }
    }

    fn skip_application(&mut self, address: &str) {
        self.withdraw(address);
        self.forget_tab_answers(address);
        self.queue.skip(address);
        if let Some(key) = form_key(address) {
            self.unwatched.remove(&key);
        }
    }

    /// Sets how many forms fill at once. The number is kept next to the database.
    fn set_parallel(&mut self, parallel: usize) {
        self.queue.set_parallel(parallel);
        if let Some(file) = parallel_file(self.database.as_deref())
            && let Err(error) = std::fs::write(&file, self.queue.parallel().to_string())
        {
            eprintln!("maverick: could not save {}: {error}", file.display());
        }
        self.pump();
    }

    fn set_idle_minutes(&mut self, minutes: usize) {
        self.idle_minutes = minutes;
        for connection in self.bridge.connections() {
            let bridge = self.bridge.clone();
            self.tasks.spawn(async move {
                let _ = bridge
                    .request(connection, &bridge::Command::SetTimeout { minutes })
                    .await;
            });
        }
    }

    /// Opens the form again for review, in a tab the user sees, when its own tab is gone.
    fn reopen(&mut self, address: &str) {
        let Some(run) = self.queue.get(address) else { return };
        if run.tab.is_none() && matches!(run.step, Step::NeedsYou(_) | Step::Ready) && self.is_connected() {
            let title = run.title.clone();
            if let Some(key) = form_key(address) {
                self.unwatched.remove(&key);
            }
            self.queue.get_mut(address).unwrap().step = Step::Opening;
            let target = Target::Posting {
                address: address.to_owned(),
                restore: true,
            };
            self.run_fill(address.to_owned(), title, target, false);
        }
    }

    /// A browser may reopen a blank form or keep all of its state. Leave the live
    /// form alone until the user explicitly asks to restore the saved answers.
    fn restore_tab(&mut self, address: &str) {
        let Some(run) = self.queue.get(address) else { return };
        let (true, Some(tab), Step::NeedsYou(_)) = (run.recoverable, run.tab.clone(), &run.step) else {
            return;
        };
        let BrowserState::Connected { tabs } = &self.state else {
            return;
        };
        if !tabs.iter().any(|current| {
            current.connection == tab.connection
                && current.tab.id == tab.tab.id
                && form_key(&current.tab.url) == form_key(address)
        }) {
            return;
        }
        if self.unloaded.remove(address).is_some() {
            self.refill(address, Refill::Review);
            return;
        }
        let title = run.title.clone();
        self.queue.get_mut(address).unwrap().step = Step::Filling;
        self.run_fill(address.to_owned(), title, Target::Restore(tab), false);
    }

    /// Fills the form of an unloaded tab again, in that tab and from its first page.
    fn refill(&mut self, address: &str, refill: Refill) {
        let Some(run) = self.queue.get_mut(address) else {
            return;
        };
        let Some(tab) = run.tab.clone() else { return };
        run.step = Step::Filling;
        run.asked = None;
        run.recoverable = refill == Refill::Review;
        let title = run.title.clone();
        let target = Target::Unloaded {
            tab,
            address: address.to_owned(),
            given: run.given.clone(),
            refill,
        };
        self.run_fill(address.to_owned(), title, target, false);
    }

    /// Notes which waiting forms the extension unloaded, and fills each one again once its tab
    /// is back because the user opened it.
    fn follow_unloaded(&mut self) {
        let BrowserState::Connected { tabs } = &self.state else {
            return;
        };
        let mut back = Vec::new();
        for run in self.queue.runs() {
            let (Some(tab), Step::Ready | Step::NeedsYou(_)) = (&run.tab, &run.step) else {
                continue;
            };
            let listed = tabs
                .iter()
                .find(|listed| listed.connection == tab.connection && listed.tab.id == tab.tab.id);
            match listed.map(|listed| listed.tab.unloaded) {
                Some(Some(unloaded)) => {
                    self.unloaded.insert(run.address.clone(), unloaded);
                }
                Some(None) if self.unloaded.contains_key(&run.address) => back.push(run.address.clone()),
                _ => {}
            }
        }
        for address in back {
            self.unloaded.remove(&address);
            self.refill(&address, Refill::Review);
        }
    }

    /// Starts queued runs while slots are free. Runs wait while Chrome is not connected.
    fn pump(&mut self) {
        if !self.is_connected() {
            return;
        }
        for address in self.queue.start_next() {
            self.start_run(address);
        }
    }

    fn start_run(&mut self, address: String) {
        let title = self
            .queue
            .get(&address)
            .map(|run| run.title.clone())
            .unwrap_or_default();
        let target = Target::Posting {
            address: address.clone(),
            restore: false,
        };
        let ask_if_closed = self.asks_if_closed;
        self.run_fill(address, title, target, ask_if_closed);
    }

    /// Hands a form that waits on the user back to Maverick, once the user did what it needed.
    /// A form Maverick filled to the end gets its Submit pressed, and the site decides. A form with
    /// something left, as at a sign-in wall or after the model could not be asked, is filled from
    /// where the tab is, and submitted when nothing in it is left for the user.
    fn finish(&mut self, address: &str) {
        let Some(run) = self.queue.get(address) else {
            return;
        };
        let (Some(mut tab), true) = (run.tab.clone(), run.can_finish()) else {
            return;
        };
        let Some(system) = run.system() else {
            return;
        };
        let filled = system != System::Eightfold
            && run.report.as_ref().is_some_and(|report| match report.end {
                apply::End::Stopped(_) | apply::End::MaybeSent(_) => false,
                apply::End::Page => !report.is_unfinished(),
                apply::End::Review | apply::End::Sent => true,
            });
        // A form of one page describes its questions without what the tab holds, and the user may
        // have changed an answer there.
        let settled = match &run.report {
            Some(report) if report.end == apply::End::Page => {
                report.outcomes.iter().map(|outcome| outcome.title.clone()).collect()
            }
            _ => Vec::new(),
        };
        let title = run.title.clone();
        self.sign_ins.remove(address);
        let entry = Activity::now(
            address,
            &title,
            ActivityKind::Decided,
            "You handed the form back to Maverick.",
        );
        self.log(entry);
        self.queue.get_mut(address).unwrap().auto_company = None;
        if let Some(unloaded) = self.unloaded.remove(address) {
            // Some edits cannot be saved, so a form the user changed is not sent without a look.
            let refill = match unloaded {
                Unloaded::Untouched => Refill::Submit,
                Unloaded::Visited => Refill::Review,
            };
            self.refill(address, refill);
            return;
        }
        if !filled {
            if tab.tab.url.is_empty() {
                tab.tab.url = address.to_owned();
            }
            if let Some(run) = self.queue.get_mut(address) {
                run.recoverable = false;
                run.step = Step::Filling;
            }
            self.run_fill(address.to_owned(), title, Target::HandedBack { tab, settled }, false);
            return;
        }
        if let Some(run) = self.queue.get_mut(address) {
            run.step = Step::Submitting;
            run.asked = None;
        }
        self.log_step(address);
        let may_submit = Arc::new(AtomicBool::new(true));
        self.may_submit.insert(address.to_owned(), may_submit.clone());
        let pressed = self
            .tasks
            .spawn(submit_in_tab(self.bridge.clone(), system, tab, may_submit));
        let (address, events) = (address.to_owned(), self.events.clone());
        self.tasks.spawn(async move {
            let sent = pressed.await.unwrap_or_else(|stopped| Err(stopped.to_string()));
            let _ = events.send(Event::Pressed { address, title, sent });
        });
    }

    fn end_press(&mut self, address: String, title: String, sent: Result<Sent, String>) {
        match sent {
            Ok(Sent::Confirmed) => {
                if let Some(run) = self.queue.get_mut(&address) {
                    run.tab = None;
                }
                self.record_submitted(title, address, true);
            }
            Ok(Sent::Unconfirmed(why)) | Err(why) => {
                if let Some(run) = self.queue.get_mut(&address) {
                    run.step = Step::NeedsYou(why);
                }
                self.log_step(&address);
            }
        }
    }

    /// Takes the user's answer to the question a form waits for. Once every question has one,
    /// Maverick enters them, and submits the form only if it could submit it before.
    fn answer(&mut self, address: &str, asked: &str, typed: &str) {
        let Some(run) = self.queue.get_mut(address) else {
            return;
        };
        // An answer to a question the form no longer waits for comes from an old notification.
        let Some(question) = run.question().filter(|question| question.title == asked).cloned() else {
            return;
        };
        let title = run.title.clone();
        let Some(waits) = run.asked.as_mut() else {
            return;
        };
        let answer = match question.read_reply(typed) {
            Ok(answer) => answer,
            Err(problem) => {
                waits.problem = Some(problem);
                return;
            }
        };
        waits.open.remove(0);
        waits.problem = None;
        waits.given.push(Given {
            question: question.title.clone(),
            answer: answer.clone(),
        });
        let done = waits.open.is_empty();
        let company = title.rsplit_once(" at ").map(|(_, company)| company);
        let kept = self.answers_file.as_deref().map_or(Ok(false), |file| {
            crate::answers::remember(file, &question, &answer, company)
        });
        let what = match kept {
            Ok(true) => "You answered a question from a notification. Maverick keeps the answer for other forms.",
            Ok(false) => "You answered a question from a notification. The answer is for this form only.",
            Err(error) => {
                eprintln!("maverick: could not keep an answer: {error}");
                "You answered a question from a notification. Maverick could not keep it for other forms."
            }
        };
        let entry = Activity::now(address, &title, ActivityKind::Decided, what)
            .with_detail(format!("{}: {answer}", question.title));
        self.log(entry);
        if done {
            self.enter_answers(address, title);
        }
    }

    /// Fills the open form again with the answers the user gave, leaving what it holds alone.
    fn enter_answers(&mut self, address: &str, title: String) {
        let Some(run) = self.queue.get_mut(address) else {
            return;
        };
        let (Some(tab), Some(asked)) = (run.tab.clone(), run.asked.take()) else {
            return;
        };
        run.given.extend(asked.given);
        if let Some(unloaded) = self.unloaded.remove(address) {
            let refill = match unloaded {
                Unloaded::Untouched if run.auto_company.is_some() => Refill::Submit,
                _ => Refill::Review,
            };
            self.refill(address, refill);
            return;
        }
        let settled = run.report.as_ref().map(Report::settled).unwrap_or_default();
        run.step = Step::Filling;
        let target = Target::Answered {
            tab,
            given: run.given.clone(),
            settled,
        };
        self.run_fill(address.to_owned(), title, target, false);
    }

    /// Fills the form at `target` for the queued posting at `address`, and follows the run to its end.
    /// Recovery can reopen a tab or reuse a browser-restored tab. Neither authorizes submission.
    fn run_fill(&mut self, address: String, title: String, target: Target, ask_if_closed: bool) {
        let restoring = matches!(
            target,
            Target::Restore(_)
                | Target::Posting { restore: true, .. }
                | Target::Unloaded {
                    refill: Refill::Review,
                    ..
                }
        );
        let handed_back = matches!(
            target,
            Target::HandedBack { .. }
                | Target::Unloaded {
                    refill: Refill::Submit,
                    ..
                }
        );
        // Only the first fill of a posting may end without the user. Every other one has their tab.
        let keep_for_review = !matches!(target, Target::Posting { restore: false, .. });
        let may_submit = Arc::new(AtomicBool::new(
            !restoring && (handed_back || self.queue.get(&address).is_some_and(|run| run.auto_company.is_some())),
        ));
        self.may_submit.insert(address.clone(), may_submit.clone());
        let filled = self.tasks.spawn(fill_form(
            self.bridge.clone(),
            target,
            self.answers_file.clone(),
            may_submit,
            self.database.clone().map(|db| (db, address.clone(), restoring)),
            ask_if_closed,
            {
                let (events, address) = (self.events.clone(), address.clone());
                move |progress| {
                    let address = address.clone();
                    let _ = events.send(Event::Progress { address, progress });
                }
            },
        ));
        let events = self.events.clone();
        self.tasks.spawn(async move {
            let ended = filled.await.map_err(|stopped| stopped.to_string());
            let _ = events.send(Event::FillEnded {
                address,
                title,
                ended,
                restoring,
                keep_for_review,
            });
        });
    }

    fn note_progress(&mut self, address: &str, progress: Progress) {
        let Some(run) = self.queue.get_mut(address) else {
            return;
        };
        let step = match progress {
            Progress::Opened(tab) => {
                run.tab = Some(tab);
                return;
            }
            Progress::Filling => Step::Filling,
            Progress::Submitting(System::Eightfold) => {
                run.step = Step::Submitting;
                let entry = Activity::now(
                    address,
                    &run.title,
                    ActivityKind::Filled,
                    "Maverick started checking the Eightfold form before submission.",
                );
                self.log(entry);
                return;
            }
            Progress::Pressed => {
                let entry = Activity::now(address, &run.title, ActivityKind::Submitted, "Maverick pressed Submit.");
                self.log(entry);
                return;
            }
            Progress::Submitting(_) => Step::Submitting,
        };
        if run.step != step {
            run.step = step;
            self.log_step(address);
        }
    }

    /// Keeps what did not go in at the first try, so that Stats can name a question that keeps failing.
    fn keep_first_try_failures(&self, address: &str, filled: &Filled) {
        let failures = filled.report.first_try_failures.clone();
        let Some(database) = self.database.clone().filter(|_| !failures.is_empty()) else {
            return;
        };
        let (address, system) = (address.to_owned(), filled.system.name());
        self.tasks.spawn_blocking(move || {
            let kept = Store::open(&database).and_then(|mut store| {
                store.record_first_try_failures(jiff::Timestamp::now(), &address, system, &failures)
            });
            if let Err(error) = kept {
                eprintln!("maverick: could not keep the first tries that failed: {error}");
            }
        });
    }

    fn end_fill(
        &mut self,
        address: String,
        title: String,
        ended: Result<Result<Filled, Stopped>, String>,
        restoring: bool,
        keep_for_review: bool,
    ) {
        // Never unload a form that may have been sent.
        let may_unload = match &ended {
            Ok(Ok(fill)) => fill.sent.is_none() && !matches!(fill.report.end, apply::End::MaybeSent(_)),
            Ok(Err(stop)) => stop.needs_you || restoring,
            Err(_) => false,
        };
        // A sign-in page holds nothing to fill again.
        let refill = matches!(ended, Ok(Ok(_)));
        self.sign_ins.remove(&address);
        let watch = match ended {
            Ok(Ok(filled)) => {
                if filled.system == System::Eightfold {
                    self.go_on_beside(&address, &filled.tab);
                }
                self.keep_first_try_failures(&address, &filled);
                let (what, detail) = queue::filled(&filled.report);
                self.log(Activity::now(&address, &title, ActivityKind::Filled, what).with_detail(detail));
                if let Some(run) = self.queue.get_mut(&address) {
                    run.step = queue::after_fill(&filled.report, filled.sent.as_ref());
                    // After a press of Submit, only the page says what is left.
                    let open = match filled.sent {
                        None => filled.report.open_questions(),
                        Some(_) => Vec::new(),
                    };
                    run.asked = (!open.is_empty()).then(|| queue::Asked {
                        open,
                        given: Vec::new(),
                        problem: None,
                    });
                    run.report = Some(filled.report);
                    run.recoverable = false;
                    run.system = Some(filled.system);
                }
                // A confirmed submit is logged once it is recorded.
                if filled.sent != Some(Sent::Confirmed) {
                    self.log_step(&address);
                }
                if filled.sent == Some(Sent::Confirmed) {
                    if let Some(run) = self.queue.get_mut(&address) {
                        run.tab = None;
                    }
                    self.record_submitted(title.clone(), address.clone(), true);
                }
                Some((filled.system, filled.tab))
            }
            Ok(Err(stopped)) => {
                let run = self.queue.get_mut(&address);
                let tab = run.as_ref().and_then(|run| run.tab.clone());
                if stopped.sign_in
                    && self.may_submit.contains_key(&address)
                    && !restoring
                    && System::of(&address) == Some(System::Eightfold)
                    && let Some(wait) = tab.as_ref().and_then(|tab| SignInWait::new(tab, &address))
                {
                    let mut wait = wait;
                    // Google can open before the fill reports the sign-in to the queue.
                    if let BrowserState::Connected { tabs } = &self.state
                        && let Some(current) = tabs.iter().find(|t| (t.connection, t.tab.id) == wait.tab)
                    {
                        wait.sees(&current.tab.url);
                    }
                    self.sign_ins.insert(address.clone(), wait);
                }
                if let Some(run) = run {
                    run.step = if stopped.needs_you || keep_for_review {
                        Step::NeedsYou(stopped.reason)
                    } else {
                        Step::Failed(stopped.failure, stopped.reason)
                    };
                }
                self.log_step(&address);
                // At a sign-in wall the user can still apply in the tab.
                System::of(&address).zip(tab)
            }
            Err(stopped) => {
                let run = self.queue.get_mut(&address);
                let tab = run.as_ref().and_then(|run| run.tab.clone()).filter(|_| keep_for_review);
                if let Some(run) = run {
                    run.step = match keep_for_review {
                        true => Step::NeedsYou(stopped),
                        false => Step::Failed(Failure::Failed, stopped),
                    };
                }
                self.log_step(&address);
                System::of(&address).zip(tab)
            }
        };
        let waits = self
            .queue
            .get(&address)
            .is_some_and(|run| matches!(run.step, Step::Ready | Step::NeedsYou(_)));
        if let Some((system, tab)) = watch.filter(|_| waits) {
            if may_unload {
                let bridge = self.bridge.clone();
                let command = bridge::Command::WaitForInput {
                    tab_id: tab.tab.id,
                    minutes: self.idle_minutes,
                    refill,
                };
                let connection = tab.connection;
                self.tasks.spawn(async move {
                    let _ = bridge.request(connection, &command).await;
                });
            }
            self.watch_for_submit(system, tab, title, address);
        }
        self.pump();
    }

    fn is_connected(&self) -> bool {
        matches!(self.state, BrowserState::Connected { .. })
    }

    /// Goes on with each form that waits on a sign-in once its tab is back on the form after
    /// leaving it, as a sign-in does.
    fn follow_sign_ins(&mut self) {
        let BrowserState::Connected { tabs } = &self.state else {
            return;
        };
        let mut back = Vec::new();
        for (address, wait) in &mut self.sign_ins {
            let listed = tabs
                .iter()
                .find(|listed| (listed.connection, listed.tab.id) == wait.tab && listed.tab.unloaded.is_none());
            if let Some(listed) = listed
                && wait.sees(&listed.tab.url)
            {
                back.push(address.clone());
            }
        }
        for address in back {
            self.go_on_after_sign_in(&address);
        }
    }

    /// Goes on with the other forms on the site that wait on a sign-in, now that a form there
    /// opened for Maverick: the site's sign-in holds for each tab in the browser. A tab away from
    /// its form, as in the middle of a sign-in, is left alone.
    fn go_on_beside(&mut self, address: &str, tab: &Tab) {
        let sites: Vec<&str> = [tab.tab.url.as_str(), address]
            .into_iter()
            .filter_map(|at| eightfold::posting_on_any_site(at).map(|(site, _)| site))
            .collect();
        let beside: Vec<String> = self
            .sign_ins
            .iter()
            .filter(|(other, wait)| {
                other.as_str() != address
                    && wait.tab.0 == tab.connection
                    && !wait.left
                    && wait.sites.iter().any(|site| sites.contains(&site.as_str()))
            })
            .map(|(other, _)| other.clone())
            .collect();
        for other in beside {
            self.go_on_after_sign_in(&other);
        }
    }

    fn go_on_after_sign_in(&mut self, address: &str) {
        let Some(wait) = self.sign_ins.remove(address) else {
            return;
        };
        if self.unloaded.contains_key(address) || !self.may_submit.contains_key(address) {
            return;
        }
        let Some(run) = self.queue.get_mut(address) else {
            return;
        };
        let Some(tab) = run
            .tab
            .clone()
            .filter(|tab| (tab.connection, tab.tab.id) == wait.tab && matches!(run.step, Step::NeedsYou(_)))
        else {
            return;
        };
        run.step = Step::Filling;
        run.recoverable = false;
        let title = run.title.clone();
        self.log(Activity::now(
            address,
            &title,
            ActivityKind::Opened,
            "Maverick checked the application again after sign-in.",
        ));
        self.run_fill(address.to_owned(), title, Target::SignedIn(tab), false);
    }

    fn set_state(&mut self, state: BrowserState) {
        self.state = state;
        self.watch_again();
        self.follow_unloaded();
        self.follow_sign_ins();
        self.pump();
    }

    /// Watches again each open tab on the form of an approved posting that a run before a
    /// restart left for the user, so a submit there is still recorded.
    fn watch_again(&mut self) {
        let BrowserState::Connected { tabs } = &self.state else {
            return;
        };
        let found: Vec<(Tab, String)> = tabs
            .iter()
            .filter_map(|tab| Some((tab.clone(), form_key(&tab.tab.url)?)))
            .filter(|(_, key)| self.unwatched.contains_key(key))
            .collect();
        for (tab, key) in found {
            let Some((title, address)) = self.unwatched.remove(&key) else {
                continue;
            };
            let Some(system) = System::of(&address) else {
                continue;
            };
            let why = "Maverick restarted while this form was open. Submit it in the tab, and Maverick records it.";
            let adopted = if let Some(run) = self.queue.get_mut(&address) {
                if run.tab.is_some() || !matches!(run.step, Step::NeedsYou(_)) {
                    continue;
                }
                run.tab = Some(tab.clone());
                run.step = Step::NeedsYou(
                    "Review the open tab. If the browser lost your progress, choose Restore answers.".into(),
                );
                true
            } else {
                self.queue.adopt(queue::Run {
                    auto_company: None,
                    system: None,
                    recoverable: false,
                    title: title.clone(),
                    address: address.clone(),
                    step: Step::NeedsYou(why.to_owned()),
                    tab: Some(tab.clone()),
                    report: None,
                    asked: None,
                    given: Vec::new(),
                })
            };
            if adopted {
                // Rebind edits to a tab left open across a Maverick restart.
                // Do not overwrite anything already in that live form.
                if let Some(database) = self.database.clone() {
                    let held = tab.clone();
                    let posting = address.clone();
                    let bridge = self.bridge.clone();
                    self.tasks.spawn(async move {
                        let id = tokio::task::spawn_blocking(move || Store::open(&database)?.draft_id(&posting)).await;
                        if let Ok(Ok(draft_id)) = id {
                            let command = bridge::Command::TrackAnswers {
                                tab_id: held.tab.id,
                                draft_id,
                                edits: Vec::new(),
                            };
                            let _ = bridge.request(held.connection, &command).await;
                        }
                    });
                }
                self.log_step(&address);
                self.watch_for_submit(system, tab, title, address);
            }
        }
    }
}

/// What a posting's form and any tab on it have in common: the form's own address.
fn form_key(address: &str) -> Option<String> {
    let system = System::of(address)?;
    match system {
        System::Generic => system.posting_address(address),
        _ => system.form_address(address).or_else(|| system.posting_address(address)),
    }
}

/// An Eightfold form that stopped at a sign-in, and where its tab has been since.
#[derive(Debug)]
struct SignInWait {
    tab: (ConnectionId, i32),
    pid: String,
    /// The sites the form showed on: its Eightfold address and the employer's own name for it.
    sites: Vec<String>,
    /// The tab left the form since the sign-in stopped it, as for the site's sign-in page.
    left: bool,
}

impl SignInWait {
    fn new(tab: &Tab, address: &str) -> Option<Self> {
        let (site, pid) = eightfold::posting_on_any_site(address)?;
        let mut sites = vec![site.to_owned()];
        if let Some((shown, same)) = eightfold::posting_on_any_site(&tab.tab.url)
            && same == pid
            && shown != site
        {
            sites.push(shown.to_owned());
        }
        Some(Self {
            tab: (tab.connection, tab.tab.id),
            pid: pid.to_owned(),
            sites,
            left: false,
        })
    }

    /// Follows the tab to `url`, and says whether it came back to the form after leaving it.
    /// Before it leaves, a site the form shows on is learned; once it left, only a known site counts.
    fn sees(&mut self, url: &str) -> bool {
        let on = eightfold::posting_on_any_site(url)
            .filter(|(_, pid)| *pid == self.pid)
            .map(|(site, _)| site);
        match on {
            Some(site) if self.left => self.sites.iter().any(|known| known == site),
            Some(site) => {
                if !self.sites.iter().any(|known| known == site) {
                    self.sites.push(site.to_owned());
                }
                false
            }
            None => {
                self.left = true;
                false
            }
        }
    }
}

/// The approved postings with no application recorded, by `form_key`, with the name an
/// application is recorded under and the posting's address.
fn unsubmitted(database: &Path) -> HashMap<String, (String, String)> {
    let Ok(store) = Store::open(database) else {
        return HashMap::new();
    };
    let (Ok(postings), Ok(decisions), Ok(applications)) = (store.postings(), store.decisions(), store.applications())
    else {
        return HashMap::new();
    };
    let applied: HashSet<_> = applications
        .iter()
        .filter_map(|sent| sent.link.as_deref())
        .map(application_key)
        .collect();
    let failures = store.failures().unwrap_or_default();
    postings
        .iter()
        .filter(|posting| !failures.contains_key(&posting.link))
        .filter(|posting| posting.stage != Stage::Applied && decisions.get(&posting.link) == Some(&Decision::Approved))
        .filter_map(|posting| {
            let address = address_of(posting);
            if applied.contains(&application_key(&address)) || applied.contains(&application_key(&posting.link)) {
                return None;
            }
            let title = format!("{} at {}", posting.title, posting.company);
            Some((form_key(&address)?, (title, address)))
        })
        .collect()
}

const REOPEN: &str = "Open the application to restore your answers and review it. Maverick will not submit it.";

/// Where the form to fill is.
enum Target {
    /// Let Maverick finish after the user completed the missing answers.
    HandedBack {
        tab: Tab,
        /// The questions an earlier fill read. A field that holds something keeps it.
        settled: Vec<String>,
    },
    Restore(Tab),
    /// The tab of a form that stopped at a sign-in, now signed in. It stays where it is.
    SignedIn(Tab),
    /// Enter the answers the user gave away from the form. Its tab stays where it is.
    Answered {
        tab: Tab,
        given: Vec<Given>,
        settled: Vec<String>,
    },
    /// A tab the extension unloaded, which holds nothing any more.
    Unloaded {
        tab: Tab,
        address: String,
        given: Vec<Given>,
        refill: Refill,
    },
    /// A new tab. Reopen for review in the foreground, with submission disabled.
    Posting {
        address: String,
        restore: bool,
    },
}

/// What happens to an unloaded form once Maverick filled it again.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Refill {
    /// The user looks it over. Maverick does not submit it.
    Review,
    /// Maverick submits it when nothing is left for the user.
    Submit,
}

/// A form that was filled and now waits for the user to submit it.
#[derive(Debug)]
struct Filled {
    report: Report,
    /// What a press of Submit led to, when Maverick pressed it.
    sent: Option<Sent>,
    system: System,
    tab: Tab,
}

/// How a watch on a tab for a submission ended.
#[derive(Debug, PartialEq)]
enum Watched {
    /// The tab showed the system's confirmation.
    Submitted,
    /// The tab closed or Chrome went away.
    Gone,
}

/// Watches the application tab through Chrome's tab list (which needs no host permissions)
/// until its URL or title changes to a confirmation page, or the tab closes.
async fn submitted_by_tab(
    bridge: &Bridge,
    connection: ConnectionId,
    tab_id: i32,
    initial_url: &str,
    initial_title: &str,
) -> Watched {
    let mut states = bridge.subscribe();
    let mut seen_tab = false;
    loop {
        let outcome = match &*states.borrow_and_update() {
            BrowserState::Connected { tabs } => {
                match tabs
                    .iter()
                    .find(|held| held.connection == connection && held.tab.id == tab_id)
                {
                    Some(current) => {
                        seen_tab = true;
                        if crate::generic::confirms_application(
                            initial_url,
                            initial_title,
                            &current.tab.url,
                            &current.tab.title,
                        ) || crate::lever::is_receipt(initial_url, &current.tab.url)
                        {
                            Some(Watched::Submitted)
                        } else {
                            None
                        }
                    }
                    None if seen_tab => Some(Watched::Gone),
                    None => None,
                }
            }
            BrowserState::Disconnected => Some(Watched::Gone),
        };
        if let Some(watched) = outcome {
            return watched;
        }
        if states.changed().await.is_err() {
            return Watched::Gone;
        }
    }
}

/// Watches the tab until it shows the element at `confirmation`, which an application system
/// shows after a submission, or the tab goes away. After `slow_after`, it checks a fifth as often.
async fn submitted(
    bridge: &Bridge,
    connection: ConnectionId,
    tab_id: i32,
    confirmation: &str,
    gap: Duration,
    slow_after: Duration,
) -> Watched {
    let check = bridge::Command::HasElement {
        tab_id,
        selector: confirmation.to_owned(),
    };
    let slow_from = tokio::time::Instant::now() + slow_after;
    loop {
        let slow = tokio::time::Instant::now() >= slow_from;
        tokio::time::sleep(if slow { gap * 5 } else { gap }).await;
        match bridge.request(connection, &check).await {
            Ok(shown) if shown == true => return Watched::Submitted,
            // A slow answer says nothing about the page.
            Ok(_) | Err(BridgeError::Timeout) => {}
            Err(_) => return Watched::Gone,
        }
    }
}

/// The fact that says where the user applied before, read from the database beside the answers.
async fn applied_before(answers_file: &Path) -> Option<String> {
    let database = answers_file.with_file_name("maverick.db");
    let read = move || apply::applied_before(&Store::open(&database).ok()?.applications().ok()?);
    tokio::task::spawn_blocking(read).await.ok().flatten()
}

/// The answers an application to `address` sends: the resume the user picked, else the one for the
/// posting's variant, else the default, with what the form says about the user's work read from it.
async fn answers_for(answers_file: &Path, address: &str, answers: Answers) -> Result<Answers, String> {
    let database = answers_file.with_file_name("maverick.db");
    if !database.is_file() {
        return Ok(answers);
    }
    let address = address.to_owned();
    tokio::task::spawn_blocking(move || crate::resumes::answers_for(&database, &address, answers))
        .await
        .map_err(|error| error.to_string())?
}

/// Which resume a fill sends when the application already has a draft.
#[derive(Clone, Copy)]
enum ResumeChoice {
    /// The one its posting's pane shows now: the form starts empty.
    Current,
    /// The one the user picked for the posting, else the draft's. A different default resume must
    /// not change an application already in progress.
    PickedOrSaved,
    /// The draft's, which the open form holds.
    Saved,
}

/// Opens the draft of the application to `posting`. The answers that come back speak from the resume
/// the application sends. `own` is the answers file as the user wrote it, and `answers` is the same
/// with the resume chosen for the posting at `address`.
fn open_draft(
    database: &Path,
    posting: &str,
    address: &str,
    own: Answers,
    mut answers: Answers,
    choice: ResumeChoice,
    restoring: bool,
) -> Result<(Draft, Answers), String> {
    let said = |error| format!("Could not open saved application answers: {error}");
    let current = match choice {
        ResumeChoice::Current => true,
        ResumeChoice::PickedOrSaved => Store::open(database)
            .and_then(|store| store.picked_resume(address))
            .map_err(said)?
            .is_some(),
        ResumeChoice::Saved => false,
    };
    if current {
        Draft::use_resume(database, posting, &answers.resume).map_err(said)?;
    }
    let chosen = answers.resume.clone();
    let draft = Draft::load(database, posting, &mut answers, restoring).map_err(said)?;
    if answers.resume != chosen {
        // The background and the work descriptions come from the file the application sends.
        let sent = crate::resumes::with_resume(own, answers.resume.clone())?;
        answers = Answers {
            background: sent.background,
            work: sent.work,
            ..answers
        };
    }
    Ok((draft, answers))
}

/// Records an application the system confirmed.
async fn applied(database: Option<PathBuf>, title: String, address: String) -> Applied {
    let (role, link) = (title.clone(), address.clone());
    let saved = tokio::task::spawn_blocking(move || record_applied(database.as_deref(), &role, &link)).await;
    let not_saved = match saved {
        Ok(Ok(())) => None,
        Ok(Err(reason)) => Some(reason),
        Err(stopped) => Some(stopped.to_string()),
    };
    Applied {
        title,
        address,
        not_saved,
    }
}

pub const IDLE_MINUTES: [usize; 5] = [5, 15, 30, 60, 0];

pub fn saved_idle_minutes(database: Option<&Path>) -> usize {
    database
        .and_then(|path| std::fs::read_to_string(path.with_file_name("needs-you-minutes")).ok())
        .and_then(|text| text.trim().parse().ok())
        .filter(|value| IDLE_MINUTES.contains(value))
        .unwrap_or(15)
}

/// Keeps how long a form in Needs You waits before the extension unloads it.
pub fn save_idle_minutes(database: &Path, minutes: usize) -> std::io::Result<()> {
    std::fs::write(database.with_file_name("needs-you-minutes"), minutes.to_string())
}

/// Where the number of parallel fills is kept.
fn parallel_file(database: Option<&Path>) -> Option<PathBuf> {
    Some(database?.parent()?.join("parallel-applies"))
}

/// The number of parallel fills the user picked, or the default.
fn saved_parallel(database: Option<&Path>) -> usize {
    parallel_file(database)
        .and_then(|file| std::fs::read_to_string(file).ok())
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(queue::DEFAULT_PARALLEL)
}

/// Marks the posting applied in the local database and adds the application.
pub fn record_applied(database: Option<&Path>, role: &str, address: &str) -> Result<(), String> {
    let database = database.ok_or("This system has no application data directory.")?;
    let said = |error: crate::store::StoreError| error.to_string();
    let mut store = Store::open(database).map_err(said)?;
    let own = application_key(address);
    let links: Vec<String> = store
        .postings()
        .map_err(said)?
        .into_iter()
        .filter(|posting| application_key(&address_of(posting)) == own || application_key(&posting.link) == own)
        .map(|posting| posting.link)
        .collect();
    store
        .record_application(&links, &Application::submitted_today(role, address))
        .map_err(said)
}

/// What a fill reports while it runs.
#[derive(Debug)]
enum Progress {
    /// Chrome opened the tab the form goes into.
    Opened(Tab),
    /// The form loaded and the answers are going in.
    Filling,
    Submitting(System),
    Pressed,
}

/// Why a fill ended without filling the form.
#[derive(Debug, PartialEq)]
struct Stopped {
    reason: String,
    /// The tab waits on the user, as at a sign-in wall. Otherwise the fill failed.
    needs_you: bool,
    /// Why the fill failed, when it did.
    failure: Failure,
    /// The form waits for the user to sign in.
    sign_in: bool,
}

impl From<String> for Stopped {
    fn from(reason: String) -> Self {
        Self {
            reason,
            needs_you: false,
            failure: Failure::Failed,
            sign_in: false,
        }
    }
}

impl From<&str> for Stopped {
    fn from(reason: &str) -> Self {
        reason.to_owned().into()
    }
}

/// Held by the fill whose tab is forward for its submit.
static SUBMIT_TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Presses Submit on the form in `tab`, with the tab forward, and says what the page showed.
async fn submit_in_tab(
    bridge: Arc<Bridge>,
    system: System,
    tab: Tab,
    may_submit: Arc<AtomicBool>,
) -> Result<Sent, String> {
    let _turn = SUBMIT_TURN.lock().await;
    let forward = bridge::Command::ActivateTab {
        tab_id: tab.tab.id,
        window_id: tab.tab.window_id,
    };
    bridge
        .request(tab.connection, &forward)
        .await
        .map_err(|error| error.to_string())?;
    let page = Page::attach(bridge.clone(), &tab)
        .await
        .map_err(|error| error.to_string())?;
    let sent = system
        .submit_if_approved(&page, &may_submit)
        .await
        .unwrap_or_else(|error| {
            Sent::Unconfirmed(format!(
                "{error} Look at the tab before you do anything else: the application may have gone through."
            ))
        });
    if sent == Sent::Confirmed {
        let _ = page.send("Page.close", serde_json::json!({})).await;
    }
    let _ = page.detach().await;
    Ok(sent)
}

async fn fill_form(
    bridge: Arc<Bridge>,
    target: Target,
    answers_file: Option<PathBuf>,
    may_submit: Arc<AtomicBool>,
    application: Option<(PathBuf, String, bool)>,
    ask_if_closed: bool,
    progress: impl Fn(Progress),
) -> Result<Filled, Stopped> {
    let said = |error: BridgeError| error.to_string();
    // A posting Maverick cannot fill, or one that is gone, opens no tab.
    if let Target::Posting { address, .. } = &target {
        let Some(system) = System::of(address) else {
            return Err(Stopped {
                reason: format!(
                    "Maverick cannot fill {} forms yet.",
                    crate::platform::Platform::of(address).name()
                ),
                needs_you: false,
                failure: Failure::Unfillable,
                sign_in: false,
            });
        };
        if ask_if_closed && system.is_closed(address).await {
            return Err(Stopped {
                reason: FillError::Closed.to_string(),
                needs_you: false,
                failure: Failure::Closed,
                sign_in: false,
            });
        }
    }
    let answers_file = answers_file.ok_or("This system has no application data directory.")?;
    // Read on every run, so an edit to the file counts at once.
    let mut answers = Answers::load_with_voice(&answers_file)?;
    let choice = match &target {
        Target::Posting { restore: false, .. } => ResumeChoice::Current,
        // The form keeps the file it holds, and the text has to match that file.
        Target::HandedBack { settled, .. } if !settled.is_empty() => ResumeChoice::Saved,
        Target::HandedBack { .. }
        | Target::SignedIn(_)
        | Target::Unloaded {
            refill: Refill::Submit, ..
        } => ResumeChoice::PickedOrSaved,
        Target::Posting { .. } | Target::Restore(_) | Target::Answered { .. } | Target::Unloaded { .. } => {
            ResumeChoice::Saved
        }
    };
    // A tab the user picked comes forward, so the user can watch the form fill and then review it.
    let handed_back = matches!(target, Target::HandedBack { .. });
    if let Target::HandedBack { settled, .. } = &target {
        answers.settled = settled.clone();
    }
    let (mut tab, form, source) = match target {
        Target::HandedBack { tab, .. } | Target::Restore(tab) => {
            let forward = bridge::Command::ActivateTab {
                tab_id: tab.tab.id,
                window_id: tab.tab.window_id,
            };
            bridge.request(tab.connection, &forward).await.map_err(said)?;
            let source = tab.tab.url.clone();
            (tab, None, source)
        }
        Target::Unloaded {
            tab, address, given, ..
        } => {
            answers.given = given;
            let form = System::of(&address)
                .and_then(|system| system.form_address(&address))
                .ok_or_else(|| format!("{address} is not a posting Maverick can fill"))?;
            (tab, Some(form), address)
        }
        Target::Answered { tab, given, settled } => {
            answers.given = given;
            answers.settled = settled;
            let source = tab.tab.url.clone();
            (tab, None, source)
        }
        // The user may be looking at another tab, so this one stays where it is.
        Target::SignedIn(tab) => {
            let source = tab.tab.url.clone();
            (tab, None, source)
        }
        Target::Posting { address, restore } => {
            let active = restore;
            let form = System::of(&address)
                .and_then(|system| system.form_address(&address))
                .ok_or_else(|| format!("{address} is not a posting Maverick can fill"))?;
            let connection = *bridge
                .connections()
                .first()
                .ok_or_else(|| said(BridgeError::NotConnected))?;
            // The tab starts empty, so the debugger is attached before the form loads.
            let blank = bridge::Command::OpenApplicationTab {
                url: "about:blank".into(),
                active,
            };
            let opened = bridge.request(connection, &blank).await.map_err(said)?;
            let number = |key: &str| {
                opened[key]
                    .as_i64()
                    .and_then(|number| i32::try_from(number).ok())
                    .ok_or("Chrome did not say which tab it opened.")
            };
            let tab = BrowserTab {
                id: number("id")?,
                window_id: number("windowId")?,
                title: String::new(),
                url: form.clone(),
                active,
                unloaded: None,
            };
            (Tab { connection, tab }, Some(form), address)
        }
    };
    progress(Progress::Opened(tab.clone()));
    let on = form.as_deref().unwrap_or(&tab.tab.url);
    let not_fillable = "This tab is not on a posting Maverick can fill.";
    let system = System::of(on).ok_or(not_fillable)?;
    // The posting is named by the address it was found at: a form on another host, as Greenhouse's
    // embedded one, says nothing of the company page that holds it.
    let address = System::of(&source)
        .and_then(|system| system.posting_address(&source))
        .or_else(|| system.posting_address(on))
        .ok_or(not_fillable)?;
    let approved_posting = application
        .as_ref()
        .map(|(_, posting, _)| posting.clone())
        .unwrap_or_else(|| address.clone());
    let restoring = application.as_ref().is_some_and(|(_, _, restoring)| *restoring);
    let own = answers.clone();
    let mut answers = if restoring {
        answers
    } else {
        answers_for(&answers_file, &address, answers).await?
    };
    let draft = if let Some((database, posting, restoring)) = application {
        let picked_at = address.clone();
        let (loaded, prepared) = tokio::task::spawn_blocking(move || {
            open_draft(&database, &posting, &picked_at, own, answers, choice, restoring)
        })
        .await
        .map_err(|error| error.to_string())??;
        answers = prepared;
        Some(loaded)
    } else {
        None
    };
    let mut page = Page::attach(bridge.clone(), &tab)
        .await
        .map_err(|error| error.to_string())?;
    page.draft = draft;
    if page
        .draft
        .as_ref()
        // The tab of a form handed back still holds the edits, and the user asked for the Submit.
        .is_some_and(|draft| draft.restoring || !handed_back && !draft.edits.is_empty())
    {
        may_submit.store(false, Ordering::SeqCst);
    }
    answers.handed_back = handed_back;
    answers.facts.extend(applied_before(&answers_file).await);
    let filled = match form {
        Some(form) => match page.navigate(&form).await {
            Ok(()) => {
                progress(Progress::Filling);
                system.fill_resolved(&page, &answers, &may_submit).await
            }
            Err(error) => Err(error.into()),
        },
        None if system == System::Eightfold
            && !eightfold::same_tab(&page, &approved_posting).await.unwrap_or(false) =>
        {
            Err(FillError::Changed(
                "Open the approved Eightfold application in this tab before continuing.".into(),
            ))
        }
        None => {
            let reentry = if system == System::Workday {
                page.evaluate("location.href")
                    .await
                    .ok()
                    .and_then(|value| value.as_str().and_then(|current| workday_reentry(current, &address)))
            } else {
                None
            };
            match reentry {
                Some(form) => match page.navigate(&form).await {
                    Ok(()) => {
                        progress(Progress::Filling);
                        system.fill_resolved(&page, &answers, &may_submit).await
                    }
                    Err(error) => Err(error.into()),
                },
                None => {
                    progress(Progress::Filling);
                    system.fill_resolved(&page, &answers, &may_submit).await
                }
            }
        }
    };
    let (resolved_system, mut report) = match filled {
        Ok((resolved, report)) => (resolved, Ok(report)),
        Err(error) => (system, Err(error)),
    };
    // Keep the tab's current URL and title fresh so confirmation watching compares against the
    // page Maverick stopped on.
    if let Ok(current) = page
        .evaluate(r#"({ url: location.href, title: document.title.replace(/^[\u2800-\u28ff] /, "") })"#)
        .await
    {
        if let Some(url) = current["url"].as_str().filter(|url| !url.is_empty()) {
            tab.tab.url = url.to_owned();
        }
        if let Some(title) = current["title"].as_str() {
            tab.tab.title = title.to_owned();
        }
    }
    // Maverick submits only a form in which nothing is left for the user, and only on systems it
    // is allowed to submit.
    let sent = match &mut report {
        Ok(report) if report.end == apply::End::Sent => Some(Sent::Confirmed),
        Ok(report)
            if resolved_system.auto_submits()
                && may_submit.load(Ordering::SeqCst)
                && report.held_for_the_user().is_none() =>
        {
            // A form in a background tab can sit on its submit until the tab shows, so the tab
            // comes forward for the press and the wait. One submit shows at a time.
            let _turn = SUBMIT_TURN.lock().await;
            // The user may have taken the approval back while this form waited for its turn.
            if may_submit.load(Ordering::SeqCst) {
                progress(Progress::Submitting(resolved_system));
                let forward = bridge::Command::ActivateTab {
                    tab_id: tab.tab.id,
                    window_id: tab.tab.window_id,
                };
                let _ = bridge.request(tab.connection, &forward).await;
                let mut submission = apply::Submission {
                    posting: Some(&approved_posting),
                    ..Default::default()
                };
                let sent = resolved_system.submit_tracked(&page, &answers, report, &may_submit, &mut submission).await.unwrap_or_else(|error| {
                    Sent::Unconfirmed(format!(
                        "{error} Look at the tab before you do anything else: the application may have gone through."
                    ))
                });
                if resolved_system == System::Eightfold {
                    for _ in 0..submission.presses {
                        progress(Progress::Pressed);
                    }
                    if submission.presses > 0
                        && !submission.rejected
                        && let Sent::Unconfirmed(why) = &sent
                    {
                        report.end = apply::End::MaybeSent(why.clone());
                    }
                }
                Some(sent)
            } else {
                None
            }
        }
        _ => None,
    };
    // A confirmed application's tab closes, so tabs do not pile up while the queue runs.
    if sent == Some(Sent::Confirmed) {
        let _ = page.send("Page.close", serde_json::json!({})).await;
    }
    // Chrome's debugging bar goes away with the detach, whether or not the fill worked.
    let draft = page.draft.take();
    let detached = page.detach().await;
    if sent.is_none()
        && report.is_ok()
        && let Some(draft) = draft
    {
        let has_edits = !draft.edits.is_empty();
        let track = bridge::Command::TrackAnswers {
            tab_id: tab.tab.id,
            draft_id: draft.id,
            edits: draft.edits,
        };
        let tracked = bridge.request(tab.connection, &track).await;
        if has_edits && !matches!(tracked, Ok(serde_json::Value::Bool(true))) {
            return Err("Some saved edits no longer match the form. Review your answers in the tab.".into());
        }
    }
    let report = report.map_err(|error| Stopped {
        sign_in: matches!(error, FillError::SignInNeeded { .. } | FillError::SignIn(_)),
        needs_you: matches!(
            error,
            FillError::SignInNeeded { .. } | FillError::SignIn(_) | FillError::Changed(_)
        ),
        failure: match error {
            FillError::Closed => Failure::Closed,
            _ => Failure::Failed,
        },
        reason: error.to_string(),
    })?;
    // A form that was submitted is done, whatever the detach said.
    if sent.is_none() {
        detached.map_err(|error| error.to_string())?;
    }
    Ok(Filled {
        report,
        sent,
        system: resolved_system,
        tab,
    })
}

/// When a Workday tab is on another page of the same employer's site (such as `/login` after
/// email verification), returns the posting's `/apply` address so Maverick can re-enter the flow.
fn workday_reentry(current: &str, address: &str) -> Option<String> {
    if System::configured(current).is_some() || current.contains("/jobTasks/completed/") {
        return None;
    }
    fn host(url: &str) -> Option<&str> {
        url.strip_prefix("https://")
            .and_then(|rest| rest.split('/').next())
            .filter(|host| !host.is_empty())
    }
    if host(current)?.eq_ignore_ascii_case(host(address)?) {
        System::Workday.form_address(address)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn idle_timeout_defaults_to_fifteen_and_persists_even_when_disabled() {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        assert_eq!(saved_idle_minutes(Some(&database)), 15);
        for minutes in [30, 0] {
            save_idle_minutes(&database, minutes).unwrap();
            assert_eq!(saved_idle_minutes(Some(&database)), minutes);
        }
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
    }

    /// Waits for a snapshot that `reached` accepts, as the window would.
    fn wait_for(runner: &Runner, what: &str, reached: impl Fn(&Snapshot) -> bool) -> Arc<Snapshot> {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(shown) = runner.snapshot().filter(|shown| reached(shown)) {
                return shown;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{what}: {:?}",
                runner.shown.borrow()
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn approve(runner: &mut Runner, title: &str, address: &str) {
        runner.send(Command::Enqueue {
            title: title.into(),
            address: address.into(),
            auto_company: None,
        });
    }

    /// Answers each page check from `answers`, in order, as the extension would.
    fn fake_chrome(socket: &Path, answers: Vec<Value>) -> std::thread::JoinHandle<Vec<Value>> {
        let mut chrome = UnixStream::connect(socket).unwrap();
        std::thread::spawn(move || {
            let mut asked = Vec::new();
            for answer in answers {
                let mut length = [0u8; 4];
                chrome.read_exact(&mut length).unwrap();
                let mut body = vec![0u8; u32::from_ne_bytes(length) as usize];
                chrome.read_exact(&mut body).unwrap();
                let request: Value = serde_json::from_slice(&body).unwrap();
                let mut reply = answer;
                reply["id"] = request["id"].clone();
                let reply = serde_json::to_vec(&reply).unwrap();
                chrome
                    .write_all(&u32::try_from(reply.len()).unwrap().to_ne_bytes())
                    .unwrap();
                chrome.write_all(&reply).unwrap();
                asked.push(request);
            }
            asked
        })
    }

    async fn watch(answers: Vec<Value>) -> (Watched, Vec<Value>) {
        let scratch = tempfile::tempdir().unwrap();
        let socket = scratch.path().join("bridge.sock");
        let bridge = Bridge::new();
        tokio::spawn(bridge.clone().serve(bridge::bind(&socket).unwrap()));
        let chrome = fake_chrome(&socket, answers);
        while bridge.connections().is_empty() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let connection = bridge.connections()[0];
        let gap = Duration::from_millis(5);
        let seen = submitted(&bridge, connection, 31, ".sent", gap, Duration::from_secs(5)).await;
        (seen, chrome.join().unwrap())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_watch_ends_when_the_confirmation_shows() {
        let no = json!({ "kind": "result", "value": false });
        let yes = json!({ "kind": "result", "value": true });
        let (seen, asked) = watch(vec![no.clone(), no, yes]).await;
        assert_eq!(seen, Watched::Submitted);
        assert_eq!(asked.len(), 3);
        assert_eq!(
            asked[0],
            json!({
                "id": asked[0]["id"],
                "method": "tabs.has",
                "tabId": 31,
                "selector": ".sent",
            })
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_watch_gives_up_when_the_tab_is_gone() {
        let no = json!({ "kind": "result", "value": false });
        let gone = json!({ "kind": "error", "message": "No tab with id: 31" });
        assert_eq!(watch(vec![no, gone]).await.0, Watched::Gone);
    }

    /// Stands in for Chrome: every new tab gets the next id, every page fails to load,
    /// and each tab the queue opens is counted until its debugger lets go.
    fn chrome_that_fails_to_load(socket: &Path) -> std::thread::JoinHandle<(usize, Vec<Value>)> {
        let mut chrome = UnixStream::connect(socket).unwrap();
        let send = |chrome: &mut UnixStream, message: Value| {
            let body = serde_json::to_vec(&message).unwrap();
            chrome
                .write_all(&u32::try_from(body.len()).unwrap().to_ne_bytes())
                .unwrap();
            chrome.write_all(&body).unwrap();
        };
        send(&mut chrome, json!({ "kind": "tabs", "tabs": [] }));
        std::thread::spawn(move || {
            chrome.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let (mut open, mut most, mut next_tab, mut opened) = (0, 0, 40, Vec::new());
            loop {
                let mut length = [0u8; 4];
                if chrome.read_exact(&mut length).is_err() {
                    return (most, opened);
                }
                let mut body = vec![0u8; u32::from_ne_bytes(length) as usize];
                chrome.read_exact(&mut body).unwrap();
                let request: Value = serde_json::from_slice(&body).unwrap();
                let value = match (request["method"].as_str(), request["command"].as_str()) {
                    (Some("tabs.createApplication"), _) => {
                        next_tab += 1;
                        if request["url"] == "about:blank" {
                            open += 1;
                            most = most.max(open);
                        }
                        opened.push(request.clone());
                        json!({ "id": next_tab, "windowId": 1 })
                    }
                    (_, Some("Page.navigate")) => json!({ "errorText": "net::ERR_NAME_NOT_RESOLVED" }),
                    (Some("debugger.detach"), _) => {
                        open -= 1;
                        Value::Null
                    }
                    _ => json!({}),
                };
                send(
                    &mut chrome,
                    json!({ "kind": "result", "id": request["id"], "value": value }),
                );
            }
        })
    }

    #[test]
    fn approved_postings_fill_in_background_tabs_no_more_at_once_than_the_limit() {
        let scratch = tempfile::tempdir().unwrap();
        let socket = scratch.path().join("bridge.sock");
        let answers = scratch.path().join("answers.json");
        let resume = scratch.path().join("ada.pdf");
        std::fs::write(&resume, b"%PDF").unwrap();
        let file = serde_json::json!({ "name": "Ada Example", "email": "ada@example.com", "phone": "+1 555 0100", "resume": resume });
        std::fs::write(&answers, file.to_string()).unwrap();
        let runtime = runtime();
        let bridge = Bridge::new();
        runtime.spawn(bridge.clone().serve(bridge::bind(&socket).unwrap()));
        let chrome = chrome_that_fails_to_load(&socket);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while bridge.connections().is_empty() {
            assert!(std::time::Instant::now() < deadline, "the stand-in Chrome connects");
            std::thread::sleep(Duration::from_millis(2));
        }
        let (mut actor, inbox) = Actor::new(bridge, runtime.handle().clone(), Some(answers), None);
        actor.asks_if_closed = false;
        let mut runner = Runner::run(actor, inbox);
        let ashby = |id: u8| format!("https://jobs.ashbyhq.com/example-co/0f3b8231-3a32-478a-b994-3441f4bb94{id:02}");
        let company = "https://careers.example.com/jobs/8";
        let elsewhere = "https://www.linkedin.com/jobs/view/7";
        runner.send(Command::SetParallel(2));
        for id in 1..=3 {
            approve(&mut runner, &format!("Engineer {id} at Example Co"), &ashby(id));
        }
        approve(&mut runner, "Engineer 8 at Example Co", company);
        approve(&mut runner, "Engineer 7 at Example Co", elsewhere);

        let ended = wait_for(&runner, "the queue drains", |shown| {
            let mut steps = shown.queue.runs().iter().map(|run| &run.step);
            steps.all(|step| !step.is_running() && *step != Step::Queued)
        });
        let steps: Vec<Step> = ended.queue.runs().iter().map(|run| run.step.clone()).collect();
        let failed = Step::Failed(
            Failure::Failed,
            "the page did not load: net::ERR_NAME_NOT_RESOLVED".into(),
        );
        // Company sites now open and try to fill through the general filler, just like Ashby.
        assert_eq!(steps[..4], [failed.clone(), failed.clone(), failed.clone(), failed]);
        assert_eq!(
            steps[4],
            Step::Failed(Failure::Unfillable, "Maverick cannot fill LinkedIn forms yet.".into())
        );
        // Each posting's end is in the activity log, with why it failed.
        let logged = &ended.activity;
        assert_eq!(logged.len(), 5, "{logged:?}");
        assert!(
            logged.iter().all(|entry| entry.kind == ActivityKind::Failed),
            "{logged:?}"
        );
        assert!(
            logged.iter().any(|entry| entry.address == elsewhere
                && entry.title == "Engineer 7 at Example Co"
                && entry.what == "Maverick cannot fill LinkedIn forms yet."),
            "{logged:?}"
        );
        drop(runtime);
        let (most, opened) = chrome.join().unwrap();
        assert_eq!(most, 2, "two forms at most were open at once");
        // LinkedIn opens no tab; the three Ashby postings and the company site each open one.
        assert_eq!(opened.len(), 4);
        assert!(opened.iter().all(|request| request["active"] == false), "{opened:?}");
        assert!(opened.iter().all(|request| request["url"] != elsewhere), "{opened:?}");
    }

    #[test]
    fn a_submitted_application_is_saved_under_the_posting_address() {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let address = "https://jobs.ashbyhq.com/example-co/0f3b8231-3a32-478a-b994-3441f4bb9455";
        record_applied(Some(&database), "Backend Engineer at Example Co", address).unwrap();
        let saved = Store::open(&database).unwrap().applications().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].link.as_deref(), Some(address));
        assert_eq!(saved[0].role.as_deref(), Some("Backend Engineer at Example Co"));
        assert!(record_applied(None, "x", address).is_err());
    }

    #[test]
    fn an_open_form_is_matched_to_its_posting_by_the_form_s_address() {
        // Ashby's form lives under the posting; a company page's Greenhouse posting fills in the embedded form.
        let ashby = "https://jobs.ashbyhq.com/example/1a2b3c4d-1111-4222-8333-444455556666";
        assert_eq!(form_key(ashby), form_key(&format!("{ashby}/application?utm_source=x")));
        assert_eq!(
            form_key("https://www.example.com/jobs/search?gh_jid=8411988"),
            form_key("https://job-boards.greenhouse.io/embed/job_app?for=example&token=8411988")
        );
        assert_ne!(
            form_key(ashby),
            form_key("https://jobs.ashbyhq.com/example/9f8e7d6c-1111-4222-8333-444455556666")
        );
        assert_eq!(
            form_key("https://www.example.com/careers?job=1&utm_source=x#top"),
            form_key("https://www.example.com/careers?job=1")
        );
        assert_eq!(form_key("https://www.linkedin.com/jobs/view/1"), None);
        assert_eq!(form_key("chrome://extensions/"), None);
    }

    #[test]
    fn generic_tab_watch_detects_confirmation_url_and_tab_close() {
        let scratch = tempfile::tempdir().unwrap();
        let socket = scratch.path().join("bridge.sock");
        let runtime = runtime();
        let bridge = Bridge::new();
        runtime.spawn(bridge.clone().serve(bridge::bind(&socket).unwrap()));
        let mut chrome = UnixStream::connect(&socket).unwrap();
        let send = |chrome: &mut UnixStream, message: Value| {
            let body = serde_json::to_vec(&message).unwrap();
            chrome
                .write_all(&u32::try_from(body.len()).unwrap().to_ne_bytes())
                .unwrap();
            chrome.write_all(&body).unwrap();
        };
        let initial_url = "https://careers.example.com/jobs/42/apply";
        let initial_title = "Apply - Backend Engineer";
        send(
            &mut chrome,
            json!({
                "kind": "tabs",
                "tabs": [{ "id": 41, "windowId": 1, "title": initial_title, "url": initial_url, "active": true }]
            }),
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while bridge.connections().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        let connection = bridge.connections()[0];
        let watcher = {
            let bridge = bridge.clone();
            runtime.spawn(async move { submitted_by_tab(&bridge, connection, 41, initial_url, initial_title).await })
        };
        std::thread::sleep(Duration::from_millis(20));
        send(
            &mut chrome,
            json!({
                "kind": "tabs",
                "tabs": [{
                    "id": 41,
                    "windowId": 1,
                    "title": "Thank you for applying",
                    "url": "https://careers.example.com/jobs/42/confirmation",
                    "active": true
                }]
            }),
        );
        assert_eq!(runtime.block_on(watcher).unwrap(), Watched::Submitted);

        // Closing the tab ends the watch with Watched::Gone.
        send(
            &mut chrome,
            json!({
                "kind": "tabs",
                "tabs": [{ "id": 41, "windowId": 1, "title": "Apply", "url": "https://careers.example.com/jobs/99", "active": true }]
            }),
        );
        std::thread::sleep(Duration::from_millis(20));
        let watcher = {
            let bridge = bridge.clone();
            runtime.spawn(async move {
                submitted_by_tab(&bridge, connection, 41, "https://careers.example.com/jobs/99", "Apply").await
            })
        };
        std::thread::sleep(Duration::from_millis(20));
        send(&mut chrome, json!({ "kind": "tabs", "tabs": [] }));
        assert_eq!(runtime.block_on(watcher).unwrap(), Watched::Gone);
    }

    #[test]
    fn only_approved_postings_without_an_application_are_watched_again() {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let ashby = |id: &str| format!("https://jobs.ashbyhq.com/example/{id}-1111-4222-8333-444455556666");
        let posting = |link: String, title: &str| crate::jobs::Posting {
            link,
            found_at: "2026-11-20T12:00:00Z".parse().unwrap(),
            source: "Simplify".into(),
            company: "Example Co".into(),
            title: title.into(),
            location: None,
            email_subject: None,
            stage: Stage::Review,
            score: None,
            variant: None,
            flags: None,
            notes: None,
            address: None,
            sponsorship: None,
        };
        let (open, sent, queued) = (ashby("1a2b3c4d"), ashby("9f8e7d6c"), ashby("0a0b0c0d"));
        let mut store = Store::open(&database).unwrap();
        store
            .add_found(&[
                posting(open.clone(), "Open"),
                posting(sent.clone(), "Sent"),
                posting(queued.clone(), "Queued"),
            ])
            .unwrap();
        store.decide(&open, Some(Decision::Approved)).unwrap();
        store.decide(&sent, Some(Decision::Approved)).unwrap();
        store.decide(&queued, Some(Decision::Queued)).unwrap();
        record_applied(Some(&database), "Sent at Example Co", &sent).unwrap();

        let watched = unsubmitted(&database);
        assert_eq!(
            watched.into_iter().collect::<Vec<_>>(),
            [(form_key(&open).unwrap(), ("Open at Example Co".to_owned(), open))]
        );
    }

    #[test]
    fn saved_application_without_a_tab_restarts_in_needs_you() {
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let address = "https://jobs.ashbyhq.com/example/1a2b3c4d-1111-4222-8333-444455556666";
        let mut store = Store::open(&database).unwrap();
        store
            .add_found(&[crate::jobs::Posting {
                link: address.into(),
                found_at: "2026-11-20T12:00:00Z".parse().unwrap(),
                source: "Simplify".into(),
                company: "Example Co".into(),
                title: "Engineer".into(),
                location: None,
                email_subject: None,
                stage: Stage::Review,
                score: None,
                variant: None,
                flags: None,
                notes: None,
                address: None,
                sponsorship: None,
            }])
            .unwrap();
        store.decide(address, Some(Decision::Approved)).unwrap();
        let draft = Draft::load(&database, address, &mut Answers::default(), false).unwrap();
        let runtime = runtime();
        let socket = scratch.path().join("edits.sock");
        let bridge = Bridge::new();
        runtime.spawn(bridge.clone().serve(bridge::bind(&socket).unwrap()));
        let (mut actor, _inbox) = Actor::new(bridge, runtime.handle().clone(), None, Some(database.clone()));
        // The extension forwards ordered edits, including an intentional clear.
        let mut chrome = UnixStream::connect(&socket).unwrap();
        for value in ["First", "Second", ""] {
            let message = json!({"kind":"edit","draftId":draft.id,"edit":{
                "field":"why","question":"Why us?","value":value,"edited":true
            }});
            let bytes = serde_json::to_vec(&message).unwrap();
            chrome.write_all(&(bytes.len() as u32).to_ne_bytes()).unwrap();
            chrome.write_all(&bytes).unwrap();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let stored = Draft::load(&database, address, &mut Answers::default(), true).unwrap();
            if stored.edits.first().is_some_and(|edit| edit.value == "") {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "the latest edit reaches SQLite");
            std::thread::sleep(Duration::from_millis(5));
        }
        let run = actor.queue.get(address).unwrap();
        assert!(matches!(run.step, Step::NeedsYou(_)));
        assert!(run.tab.is_none());
        actor.finish(address);
        assert_eq!(actor.queue.running(), 0);
        assert!(actor.queue.start_next().is_empty());
    }

    /// After a restart, an open tab on an approved posting's form is watched again, and a submit there is recorded.
    #[test]
    fn an_open_form_is_watched_again_after_a_restart() {
        let scratch = tempfile::tempdir().unwrap();
        let (socket, database) = (scratch.path().join("bridge.sock"), scratch.path().join("maverick.db"));
        let posting = "https://jobs.ashbyhq.com/example-co/0f3b8231-3a32-478a-b994-3441f4bb9455".to_owned();
        let mut store = Store::open(&database).unwrap();
        store
            .add_found(&[crate::jobs::Posting {
                link: posting.clone(),
                found_at: "2026-11-20T12:00:00Z".parse().unwrap(),
                source: "Simplify".into(),
                company: "Example Co".into(),
                title: "Backend Engineer".into(),
                location: None,
                email_subject: None,
                stage: Stage::Review,
                score: None,
                variant: None,
                flags: None,
                notes: None,
                address: None,
                sponsorship: None,
            }])
            .unwrap();
        store.decide(&posting, Some(Decision::Approved)).unwrap();

        let runtime = runtime();
        let bridge = Bridge::new();
        runtime.spawn(bridge.clone().serve(bridge::bind(&socket).unwrap()));
        let mut chrome = UnixStream::connect(&socket).unwrap();
        let send = |chrome: &mut UnixStream, message: Value| {
            let body = serde_json::to_vec(&message).unwrap();
            chrome
                .write_all(&u32::try_from(body.len()).unwrap().to_ne_bytes())
                .unwrap();
            chrome.write_all(&body).unwrap();
        };
        send(
            &mut chrome,
            json!({ "kind": "tabs", "tabs": [
            { "id": 21, "windowId": 5, "title": "Apply", "url": format!("{posting}/application"), "active": false },
        ] }),
        );
        // The form shows Ashby's confirmation at the second look.
        let chrome = std::thread::spawn(move || {
            chrome.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut looks = 0;
            loop {
                let mut length = [0u8; 4];
                if chrome.read_exact(&mut length).is_err() {
                    return looks;
                }
                let mut body = vec![0u8; u32::from_ne_bytes(length) as usize];
                chrome.read_exact(&mut body).unwrap();
                let request: Value = serde_json::from_slice(&body).unwrap();
                let value = if request["method"] == "ping" {
                    Value::Null
                } else {
                    looks += 1;
                    json!(looks >= 2)
                };
                send(
                    &mut chrome,
                    json!({ "kind": "result", "id": request["id"], "value": value }),
                );
            }
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while bridge.connections().is_empty() {
            assert!(std::time::Instant::now() < deadline, "the stand-in Chrome connects");
            std::thread::sleep(Duration::from_millis(2));
        }
        let runner = Runner::start(bridge, runtime.handle().clone(), None, Some(database.clone()));
        let ended = wait_for(&runner, "the submit is recorded", |shown| {
            shown.queue.get(&posting).is_some_and(|run| run.step == Step::Applied)
        });
        let logged: Vec<ActivityKind> = ended.activity.iter().rev().map(|entry| entry.kind).collect();
        assert_eq!(logged, [ActivityKind::Waits, ActivityKind::Applied]);
        let applied = Store::open(&database).unwrap().applications().unwrap();
        assert_eq!(applied.len(), 1);
        assert_eq!(applied[0].role.as_deref(), Some("Backend Engineer at Example Co"));
        drop(runtime);
        assert!(chrome.join().unwrap() >= 2);
    }

    #[tokio::test]
    async fn auto_apply_only_authorizes_new_covered_runs_and_revokes_active_ones() {
        let (mut actor, _inbox, _) = waiting_actor(None);
        let scratch = tempfile::tempdir().unwrap();
        let db = scratch.path().join("test.db");
        let first = "https://jobs.lever.co/example/1";
        let second = "https://jobs.lever.co/example/2";
        let third = "https://jobs.lever.co/example/3";
        let enqueue = |actor: &mut Actor, address: &str, company: &str| {
            actor.enqueue(
                "Engineer".into(),
                address.into(),
                authorized(Some(&db), address, company),
            );
        };
        enqueue(&mut actor, first, "Example");
        auto::set_on(&db, true).unwrap();
        enqueue(&mut actor, first, "Example");
        assert!(actor.queue.get(first).unwrap().auto_company.is_none());
        let mut scope = auto::Scope::default();
        scope.toggle_company("Excluded");
        scope.save(&db).unwrap();
        enqueue(&mut actor, second, "Excluded");
        assert!(actor.queue.get(second).unwrap().auto_company.is_none());
        enqueue(&mut actor, third, "Example");
        assert_eq!(actor.queue.get(third).unwrap().auto_company.as_deref(), Some("Example"));
        let flag = Arc::new(AtomicBool::new(true));
        actor.may_submit.insert(third.into(), flag.clone());
        scope.toggle_company("Example");
        actor.obey(Command::Restrict(Some(scope)));
        assert!(!flag.load(Ordering::SeqCst));
        assert!(actor.queue.get(third).unwrap().auto_company.is_none());
    }

    /// A decision taken back while its form fills keeps Maverick from pressing Submit on it.
    #[tokio::test]
    async fn taking_an_approval_back_stops_its_submit() {
        for take_back in [Command::Withdraw as fn(String) -> Command, Command::Skip] {
            let (mut actor, _inbox, address) = waiting_actor(None);
            let may_submit = Arc::new(AtomicBool::new(true));
            actor.may_submit.insert(address.clone(), may_submit.clone());
            actor.obey(take_back(address));
            assert!(!may_submit.load(Ordering::SeqCst));
        }
    }

    fn tab_at(id: i32, url: &str) -> Tab {
        Tab {
            connection: 1,
            tab: BrowserTab {
                id,
                window_id: 5,
                title: "Apply".into(),
                url: url.into(),
                active: false,
                unloaded: None,
            },
        }
    }

    /// An actor whose Eightfold forms, one per `(posting, tab)`, stopped at a sign-in. No Chrome is
    /// connected, so a form Maverick goes on with stops again without a tab to fill.
    fn signed_out_actor(postings: &[(&str, i32)]) -> (Actor, Inbox) {
        let (mut actor, inbox) = Actor::new(Bridge::new(), Handle::current(), None, None);
        for &(address, id) in postings {
            let form = eightfold::form_address(address).unwrap();
            actor.queue.adopt(queue::Run {
                recoverable: false,
                auto_company: None,
                title: format!("Engineer {id} at Acme"),
                address: address.into(),
                step: Step::Filling,
                tab: Some(tab_at(id, &form)),
                report: None,
                asked: None,
                given: Vec::new(),
                system: None,
            });
            actor
                .may_submit
                .insert(address.to_string(), Arc::new(AtomicBool::new(false)));
            stop_at_sign_in(&mut actor, address);
        }
        (actor, inbox)
    }

    fn stop_at_sign_in(actor: &mut Actor, address: &str) {
        let stopped = Stopped {
            reason: "Sign in in that tab.".into(),
            needs_you: true,
            failure: Failure::Failed,
            sign_in: true,
        };
        let title = actor.queue.get(address).unwrap().title.clone();
        actor.end_fill(address.into(), title, Ok(Err(stopped)), false, true);
        assert!(matches!(actor.queue.get(address).unwrap().step, Step::NeedsYou(_)));
    }

    /// Shows the actor Chrome's tabs, each at its address.
    fn tabs_at(actor: &mut Actor, tabs: &[(i32, &str)]) {
        let tabs = tabs.iter().map(|&(id, url)| tab_at(id, url)).collect();
        actor.set_state(BrowserState::Connected { tabs });
    }

    fn step_of(actor: &Actor, address: &str) -> Step {
        actor.queue.get(address).unwrap().step.clone()
    }

    /// Follows the news until no fill runs. A watch on a tab ends at once without Chrome, which
    /// says nothing about the forms here.
    async fn fills_end(actor: &mut Actor, inbox: &mut Inbox) {
        while actor.queue.runs().iter().any(|run| run.step.is_running()) {
            let event = tokio::time::timeout(Duration::from_secs(5), inbox.events.recv())
                .await
                .expect("the fill ends")
                .unwrap();
            if !matches!(event, Event::WatchEnded { .. }) {
                actor.follow(event);
            }
        }
    }

    #[tokio::test]
    async fn eightfold_google_already_open_when_the_fill_stops() {
        let job = "https://apply.careers.microsoft.com/careers/job/111";
        let (mut actor, mut inbox) = signed_out_actor(&[(job, 21)]);
        actor.sign_ins.clear();
        actor.queue.get_mut(job).unwrap().step = Step::Filling;
        tabs_at(&mut actor, &[(21, "https://accounts.google.com/signin")]);
        stop_at_sign_in(&mut actor, job);
        tabs_at(
            &mut actor,
            &[(21, "https://apply.careers.microsoft.com/careers/apply?pid=111")],
        );
        assert_eq!(step_of(&actor, job), Step::Filling);
        fills_end(&mut actor, &mut inbox).await;
    }

    /// The Acme form went on after the user signed in, without Let Maverick finish: the tab left
    /// the form for the site's sign-in, and came back on the employer's own name for the site.
    #[tokio::test]
    async fn eightfold_a_form_at_a_sign_in_goes_on_once_the_sign_in_brings_its_tab_back() {
        let acme = "https://acme.eightfold.ai/careers/job/111";
        let (mut actor, mut inbox) = signed_out_actor(&[(acme, 21)]);
        // The site sent the form on to its own name, and the user has not signed in yet.
        tabs_at(
            &mut actor,
            &[(21, "https://jobs.acme.com/careers/apply?pid=111&domain=acme.com")],
        );
        tabs_at(&mut actor, &[(21, "https://jobs.acme.com/careers/apply?pid=111#apply")]);
        assert!(matches!(step_of(&actor, acme), Step::NeedsYou(_)));
        for away in [
            "https://jobs.acme.com/candidate/login?next=%2Fcareers%2Fapply%3Fpid%3D111",
            "https://login.microsoftonline.com/common/oauth2/authorize",
            // Another posting, and the same number on another employer's site, are not this form.
            "https://jobs.acme.com/careers/apply?pid=222",
            "https://other.eightfold.ai/careers/apply?pid=111",
        ] {
            tabs_at(&mut actor, &[(21, away)]);
            assert!(matches!(step_of(&actor, acme), Step::NeedsYou(_)), "{away}");
        }
        // A sign-in in another tab says nothing about this one.
        tabs_at(
            &mut actor,
            &[
                (21, "https://jobs.acme.com/candidate/login"),
                (22, "https://jobs.acme.com/careers/apply?pid=111"),
            ],
        );
        assert!(matches!(step_of(&actor, acme), Step::NeedsYou(_)));

        tabs_at(&mut actor, &[(21, "https://jobs.acme.com/careers/apply?pid=111")]);
        assert_eq!(step_of(&actor, acme), Step::Filling);
        // Without Auto-apply, the approval never let Maverick press Submit, and going on does not either.
        assert!(!actor.may_submit[acme].load(Ordering::SeqCst));
        assert_eq!(
            actor.activity[0].what,
            "Maverick checked the application again after sign-in."
        );
        // Chrome reports the tab again while the form fills: one fill only.
        let entries = actor.activity.len();
        tabs_at(&mut actor, &[(21, "https://jobs.acme.com/careers/apply?pid=111")]);
        assert_eq!(actor.activity.len(), entries);
        fills_end(&mut actor, &mut inbox).await;
        assert!(matches!(step_of(&actor, acme), Step::NeedsYou(_)));
    }

    /// A sign-in that still asks for something, such as a code, stops the form again, and Maverick
    /// tries no more until the tab leaves the form and comes back.
    #[tokio::test]
    async fn eightfold_a_form_that_still_asks_for_a_sign_in_waits_for_another_one() {
        let acme = "https://acme.eightfold.ai/careers/job/111";
        let form = "https://acme.eightfold.ai/careers/apply?pid=111";
        let (mut actor, mut inbox) = signed_out_actor(&[(acme, 21)]);
        tabs_at(&mut actor, &[(21, "https://acme.eightfold.ai/candidate/login")]);
        tabs_at(&mut actor, &[(21, form)]);
        assert_eq!(step_of(&actor, acme), Step::Filling);
        fills_end(&mut actor, &mut inbox).await;
        actor.queue.get_mut(acme).unwrap().step = Step::Filling;
        stop_at_sign_in(&mut actor, acme);
        for _ in 0..3 {
            tabs_at(&mut actor, &[(21, form)]);
            assert!(matches!(step_of(&actor, acme), Step::NeedsYou(_)));
        }
        tabs_at(&mut actor, &[(21, "https://acme.eightfold.ai/candidate/verify")]);
        tabs_at(&mut actor, &[(21, form)]);
        assert_eq!(step_of(&actor, acme), Step::Filling);
        fills_end(&mut actor, &mut inbox).await;
    }

    /// A decision taken back, a skip, a closed tab or Let Maverick finish ends the wait for the sign-in.
    #[tokio::test]
    async fn eightfold_a_form_taken_back_does_not_go_on_after_the_sign_in() {
        let acme = "https://acme.eightfold.ai/careers/job/111";
        let form = "https://acme.eightfold.ai/careers/apply?pid=111";
        let comes_back = |actor: &mut Actor| {
            tabs_at(actor, &[(21, "https://acme.eightfold.ai/candidate/login")]);
            tabs_at(actor, &[(21, form)]);
        };
        let (mut actor, _inbox) = signed_out_actor(&[(acme, 21)]);
        actor.obey(Command::Withdraw(acme.into()));
        stop_at_sign_in(&mut actor, acme);
        comes_back(&mut actor);
        assert!(matches!(step_of(&actor, acme), Step::NeedsYou(_)));
        assert!(!actor.may_submit.contains_key(acme));

        let (mut actor, _inbox) = signed_out_actor(&[(acme, 21)]);
        actor.obey(Command::Skip(acme.into()));
        comes_back(&mut actor);
        assert!(actor.queue.get(acme).is_none());

        let (mut actor, _inbox) = signed_out_actor(&[(acme, 21)]);
        actor.note_closed(acme);
        comes_back(&mut actor);
        assert!(matches!(step_of(&actor, acme), Step::NeedsYou(_)));

        // The form moved to another tab: the wait was for the tab the user signs in from.
        let (mut actor, _inbox) = signed_out_actor(&[(acme, 21)]);
        actor.queue.get_mut(acme).unwrap().tab = Some(tab_at(30, form));
        comes_back(&mut actor);
        assert!(matches!(step_of(&actor, acme), Step::NeedsYou(_)));
    }

    /// Two Acme forms stopped at the sign-in. Once one form opened signed in, the other goes on
    /// in its own tab with the same sign-in. A form on another site, or one whose tab is in the
    /// middle of a sign-in, waits.
    #[tokio::test]
    async fn eightfold_one_sign_in_lets_the_other_forms_on_the_site_go_on() {
        let first = "https://acme.eightfold.ai/careers/job/111";
        let second = "https://acme.eightfold.ai/careers/job/222";
        let signing_in = "https://acme.eightfold.ai/careers/job/444";
        let elsewhere = "https://starbucks.eightfold.ai/careers/job/333";
        let (mut actor, mut inbox) = signed_out_actor(&[(first, 21), (second, 22), (signing_in, 24), (elsewhere, 23)]);
        let at = |pid: u32| format!("https://acme.eightfold.ai/careers/apply?pid={pid}");
        let tabs = |first: &str| {
            [
                (21, first.to_owned()),
                (22, at(222)),
                (24, "https://acme.eightfold.ai/candidate/login".to_owned()),
                (23, "https://starbucks.eightfold.ai/careers/apply?pid=333".to_owned()),
            ]
        };
        let show = |actor: &mut Actor, first: &str| {
            let tabs = tabs(first);
            let tabs: Vec<(i32, &str)> = tabs.iter().map(|(id, url)| (*id, url.as_str())).collect();
            tabs_at(actor, &tabs);
        };
        show(&mut actor, "https://acme.eightfold.ai/candidate/login");
        show(&mut actor, &at(111));
        assert_eq!(step_of(&actor, first), Step::Filling);
        for waits in [second, signing_in, elsewhere] {
            assert!(matches!(step_of(&actor, waits), Step::NeedsYou(_)), "{waits}");
        }
        // The first form's fill ends with the form read, signed in.
        fills_end(&mut actor, &mut inbox).await;
        actor.queue.get_mut(first).unwrap().step = Step::Filling;
        let filled = Filled {
            report: Report {
                outcomes: Vec::new(),
                model_problem: None,
                first_try_failures: Vec::new(),
                note: None,
                end: apply::End::Page,
            },
            sent: None,
            system: System::Eightfold,
            tab: tab_at(21, &at(111)),
        };
        let title = actor.queue.get(first).unwrap().title.clone();
        actor.end_fill(first.into(), title, Ok(Ok(filled)), false, true);
        assert_eq!(step_of(&actor, second), Step::Filling);
        assert!(!actor.may_submit[second].load(Ordering::SeqCst));
        for waits in [signing_in, elsewhere] {
            assert!(matches!(step_of(&actor, waits), Step::NeedsYou(_)), "{waits}");
        }
        fills_end(&mut actor, &mut inbox).await;
        // The tab in the middle of a sign-in goes on once it is back on its form.
        show(&mut actor, &at(111));
        tabs_at(&mut actor, &[(24, &at(444))]);
        assert_eq!(step_of(&actor, signing_in), Step::Filling);
        assert!(matches!(step_of(&actor, elsewhere), Step::NeedsYou(_)));
        fills_end(&mut actor, &mut inbox).await;
    }

    /// Auto-apply's leave to submit holds for a form that goes on after the sign-in, unless it was taken back.
    #[tokio::test]
    async fn eightfold_keeps_auto_apply_permission_after_sign_in() {
        let acme = "https://acme.eightfold.ai/careers/job/111";
        let form = "https://acme.eightfold.ai/careers/apply?pid=111";
        let (mut actor, mut inbox) = signed_out_actor(&[(acme, 21)]);
        actor.queue.get_mut(acme).unwrap().auto_company = Some("Acme".into());
        tabs_at(&mut actor, &[(21, "https://acme.eightfold.ai/candidate/login")]);
        tabs_at(&mut actor, &[(21, form)]);
        assert!(actor.may_submit[acme].load(Ordering::SeqCst));
        fills_end(&mut actor, &mut inbox).await;
    }

    /// An actor with one form in Needs You, which the test drives itself. No Chrome is connected.
    fn waiting_actor(report: Option<Report>) -> (Actor, Inbox, String) {
        let address = "https://jobs.ashbyhq.com/example-co/0f3b8231-3a32-478a-b994-3441f4bb9455".to_owned();
        let (mut actor, inbox) = Actor::new(Bridge::new(), Handle::current(), None, None);
        let tab = Tab {
            connection: 1,
            tab: BrowserTab {
                id: 21,
                window_id: 5,
                title: "Apply".into(),
                url: format!("{address}/application"),
                active: false,
                unloaded: None,
            },
        };
        actor.queue.adopt(queue::Run {
            recoverable: false,
            auto_company: None,
            title: "Backend Engineer at Example Co".into(),
            address: address.clone(),
            step: Step::NeedsYou("1 required field needs your answer.".into()),
            tab: Some(tab),
            report,
            asked: None,
            given: Vec::new(),
            system: None,
        });
        (actor, inbox, address)
    }

    #[tokio::test]
    async fn eightfold_rechecks_a_handed_back_form_and_never_repeats_an_uncertain_press() {
        for uncertain in [false, true] {
            let mut report = Report::empty();
            if uncertain {
                report.end = apply::End::MaybeSent("Check your email.".into());
            }
            let (mut actor, mut inbox, address) = waiting_actor(Some(report));
            actor.queue.get_mut(&address).unwrap().system = Some(System::Eightfold);
            actor.finish(&address);
            let step = &actor.queue.get(&address).unwrap().step;
            if uncertain {
                assert!(matches!(step, Step::NeedsYou(_)), "{step:?}");
            } else {
                assert_eq!(step, &Step::Filling);
            }
            let (_, logged) = settled(&mut actor, &mut inbox, &address).await;
            assert!(!logged.iter().any(|(kind, _)| *kind == ActivityKind::Submitted));
        }
    }

    #[tokio::test]
    async fn eightfold_does_not_log_a_click_when_checks_start() {
        let (mut actor, _, address) = waiting_actor(None);
        actor.queue.get_mut(&address).unwrap().system = Some(System::Eightfold);
        actor.note_progress(&address, Progress::Submitting(System::Eightfold));
        assert!(
            actor
                .activity
                .iter()
                .any(|entry| entry.what.contains("started checking"))
        );
        assert!(!actor.activity.iter().any(|entry| entry.kind == ActivityKind::Submitted));
    }

    /// Follows the news until the run at `address` rests.
    async fn settled(actor: &mut Actor, inbox: &mut Inbox, address: &str) -> (Step, Vec<(ActivityKind, String)>) {
        while actor.queue.get(address).unwrap().step.is_running() {
            let event = tokio::time::timeout(Duration::from_secs(5), inbox.events.recv())
                .await
                .expect("the hand-back ends");
            actor.follow(event.unwrap());
        }
        let logged = actor.activity.iter().rev();
        (
            actor.queue.get(address).unwrap().step.clone(),
            logged.map(|entry| (entry.kind, entry.what.clone())).collect(),
        )
    }

    /// Every question gets an answer before Maverick goes back to the form. A reply from a
    /// notification about an earlier question changes nothing.
    #[tokio::test]
    async fn answers_from_a_notification_go_into_the_form_once_all_are_given() {
        use crate::answers::{Kind, Question};
        let (mut actor, mut inbox, address) = waiting_actor(None);
        let question = |title: &str, kind: Kind| Question {
            title: title.into(),
            kind,
            role: None,
        };
        let scratch = tempfile::tempdir().unwrap();
        let answers = scratch.path().join("answers.json");
        std::fs::write(&answers, r#"{ "name": "Ada Example" }"#).unwrap();
        actor.answers_file = Some(answers.clone());
        actor.queue.get_mut(&address).unwrap().asked = Some(queue::Asked {
            open: vec![question("Own a car?", Kind::YesNo), question("Years of Go", Kind::Text)],
            given: Vec::new(),
            problem: None,
        });
        let reply = |actor: &mut Actor, asked: &str, typed: &str| {
            actor.answer(&address, asked, typed);
            actor.queue.get(&address).unwrap().clone()
        };
        assert_eq!(
            reply(&mut actor, "Own a car?", "maybe")
                .asked
                .unwrap()
                .problem
                .as_deref(),
            Some("Answer yes or no.")
        );
        let run = reply(&mut actor, "Own a car?", "Yes");
        assert_eq!(run.question().unwrap().title, "Years of Go");
        assert_eq!(run.asked.as_ref().unwrap().problem, None);
        assert_eq!(reply(&mut actor, "Own a car?", "No"), run);
        assert_eq!(reply(&mut actor, "Years of Go", "2").step, Step::Filling);
        // No Chrome is connected here, so the form stays with the user.
        let (step, logged) = settled(&mut actor, &mut inbox, &address).await;
        assert!(matches!(step, Step::NeedsYou(_)), "{step:?}");
        assert!(
            !logged.iter().any(|(kind, _)| *kind == ActivityKind::Submitted),
            "{logged:?}"
        );
        assert_eq!(Answers::load_with_voice(&answers).unwrap().remembered.len(), 2);
    }

    /// A form Maverick filled, handed back, gets its Submit pressed. When the press cannot happen,
    /// the form stays with the user and says why.
    #[tokio::test]
    async fn a_filled_form_handed_back_has_its_submit_pressed() {
        let filled = Report {
            outcomes: Vec::new(),
            model_problem: None,
            first_try_failures: Vec::new(),
            note: None,
            end: apply::End::Page,
        };
        let (mut actor, mut inbox, address) = waiting_actor(Some(filled));
        actor.finish(&address);
        let (step, logged) = settled(&mut actor, &mut inbox, &address).await;
        assert!(matches!(step, Step::NeedsYou(_)), "{step:?}");
        let kinds: Vec<ActivityKind> = logged.iter().map(|(kind, _)| *kind).collect();
        assert_eq!(
            kinds,
            [ActivityKind::Decided, ActivityKind::Submitted, ActivityKind::Waits]
        );
        assert_eq!(logged[0].1, "You handed the form back to Maverick.");
    }

    /// Submit was pressed on forms with empty required fields, after the model could not be asked.
    /// A form with something left is filled first.
    #[tokio::test]
    async fn an_unfinished_form_handed_back_is_filled_before_its_submit() {
        let open = apply::Outcome {
            path: String::new(),
            title: "Will you need sponsorship?".into(),
            question: None,
            required: true,
            result: apply::FieldResult::Left(crate::answers::Unanswered::NoRule),
        };
        for (outcomes, model_problem) in [(vec![open], None), (Vec::new(), Some("5-hour limit".to_owned()))] {
            let report = Report {
                outcomes,
                model_problem,
                first_try_failures: Vec::new(),
                note: None,
                end: apply::End::Page,
            };
            let (mut actor, mut inbox, address) = waiting_actor(Some(report));
            actor.finish(&address);
            assert_eq!(actor.queue.get(&address).unwrap().step, Step::Filling);
            assert!(actor.may_submit[&address].load(Ordering::SeqCst));
            let (_, logged) = settled(&mut actor, &mut inbox, &address).await;
            assert!(
                !logged.iter().any(|(kind, _)| *kind == ActivityKind::Submitted),
                "{logged:?}"
            );
        }
    }

    /// Opening an unloaded form fills it again in its own tab. Handing it back does too, and
    /// Maverick may submit it only when the user never had it in front.
    #[tokio::test]
    async fn an_unloaded_form_is_filled_again_before_anything_is_submitted() {
        let scratch = tempfile::tempdir().unwrap();
        let answers = scratch.path().join("answers.json");
        let resume = scratch.path().join("ada.pdf");
        std::fs::write(&resume, b"%PDF").unwrap();
        let file =
            json!({ "name": "Ada Example", "email": "ada@example.com", "phone": "+1 555 0100", "resume": resume });
        std::fs::write(&answers, file.to_string()).unwrap();
        for (unloaded, handed_back, may_submit) in [
            (Unloaded::Visited, false, false),
            (Unloaded::Untouched, false, false),
            (Unloaded::Visited, true, false),
            (Unloaded::Untouched, true, true),
        ] {
            let filled = Report {
                outcomes: Vec::new(),
                model_problem: None,
                first_try_failures: Vec::new(),
                note: None,
                end: apply::End::Page,
            };
            let (mut actor, mut inbox, address) = waiting_actor(Some(filled));
            actor.answers_file = Some(answers.clone());
            let mut tab = actor.queue.get(&address).unwrap().tab.clone().unwrap();
            tab.tab.unloaded = Some(unloaded);
            actor.set_state(BrowserState::Connected {
                tabs: vec![tab.clone()],
            });
            assert!(!actor.queue.get(&address).unwrap().step.is_running());
            if handed_back {
                actor.finish(&address);
            } else {
                tab.tab.unloaded = None;
                actor.set_state(BrowserState::Connected { tabs: vec![tab] });
            }
            // A press of Submit on the blank page would show as Submitting.
            assert_eq!(actor.queue.get(&address).unwrap().step, Step::Filling);
            assert_eq!(actor.may_submit[&address].load(Ordering::SeqCst), may_submit);
            assert!(actor.unloaded.is_empty());
            // No Chrome is connected here, so the form stays with the user.
            let (step, _) = settled(&mut actor, &mut inbox, &address).await;
            assert!(matches!(step, Step::NeedsYou(_)), "{step:?}");
        }
    }

    /// A form Maverick stopped short of, handed back, is filled from the tab. A fill that fails
    /// leaves it with the user, not in Errors, since its tab is still open.
    #[tokio::test]
    async fn a_form_maverick_stopped_short_of_is_filled_again_when_handed_back() {
        let (mut actor, mut inbox, address) = waiting_actor(None);
        actor.finish(&address);
        let (step, logged) = settled(&mut actor, &mut inbox, &address).await;
        assert!(matches!(step, Step::NeedsYou(_)), "{step:?}");
        assert_eq!(logged.first().map(|(kind, _)| *kind), Some(ActivityKind::Decided));
        assert!(
            !logged.iter().any(|(kind, _)| *kind == ActivityKind::Submitted),
            "{logged:?}"
        );
    }

    /// A Workday tab opened by the queue and handed back after stopping on a page or sign-in wall
    /// is recognized as the posting's form and attached to, even when the stored tab URL was empty.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_workday_form_handed_back_attaches_to_its_tab() {
        let scratch = tempfile::tempdir().unwrap();
        let socket = scratch.path().join("bridge.sock");
        let answers = scratch.path().join("answers.json");
        std::fs::write(
            &answers,
            r#"{ "name": "Ada Example", "email": "ada@example.com", "phone": "+1 555 0100", "resume": "/tmp/ada.pdf" }"#,
        )
        .unwrap();
        let bridge = Bridge::new();
        let listener = bridge::bind(&socket).unwrap();
        tokio::spawn(bridge.clone().serve(listener));
        // Fake Chrome answers tabs.activate, then fails debugger.attach
        // so we can see that fill_form recognized the Workday tab and got past System::of(on).
        let chrome = fake_chrome(
            &socket,
            vec![
                json!({ "kind": "result", "value": null }),
                json!({ "kind": "error", "message": "stopped at attach" }),
            ],
        );
        while bridge.connections().is_empty() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let connection = bridge.connections()[0];
        let address = "https://example-co.wd5.myworkdayjobs.com/careers/job/backend-engineer_r-1042".to_owned();
        let (mut actor, mut inbox) = Actor::new(bridge, Handle::current(), Some(answers), None);
        let tab = Tab {
            connection,
            tab: BrowserTab {
                id: 42,
                window_id: 5,
                title: String::new(),
                url: String::new(),
                active: false,
                unloaded: None,
            },
        };
        let stopped = Report {
            outcomes: Vec::new(),
            model_problem: None,
            first_try_failures: Vec::new(),
            note: None,
            end: apply::End::Stopped("Workday did not take My Experience.".into()),
        };
        actor.queue.adopt(queue::Run {
            recoverable: false,
            auto_company: None,
            title: "Backend Engineer at Example Co".into(),
            address: address.clone(),
            step: Step::NeedsYou("Workday did not take My Experience.".into()),
            tab: Some(tab),
            report: Some(stopped),
            asked: None,
            given: Vec::new(),
            system: None,
        });
        actor.finish(&address);
        let (step, logged) = settled(&mut actor, &mut inbox, &address).await;
        let asked = chrome.join().unwrap();
        let methods: Vec<&str> = asked.iter().filter_map(|req| req["method"].as_str()).collect();
        assert_eq!(methods, ["tabs.activate", "debugger.attach"]);
        assert!(
            matches!(&step, Step::NeedsYou(why) if why.contains("stopped at attach")),
            "{step:?}"
        );
        let kinds: Vec<ActivityKind> = logged.iter().map(|(kind, _)| *kind).collect();
        assert_eq!(kinds, [ActivityKind::Decided, ActivityKind::Waits]);
    }

    #[test]
    fn workday_reentry_returns_to_apply_from_login_pages_only() {
        let posting = "https://example-co.wd5.myworkdayjobs.com/careers/job/backend-engineer_r-1042";
        let apply = "https://example-co.wd5.myworkdayjobs.com/careers/job/backend-engineer_r-1042/apply";
        assert_eq!(
            workday_reentry("https://example-co.wd5.myworkdayjobs.com/en-US/Careers/login", posting).as_deref(),
            Some(apply)
        );
        assert_eq!(
            workday_reentry(
                "https://example-co.wd5.myworkdayjobs.com/en-US/Careers/userHome",
                posting
            )
            .as_deref(),
            Some(apply)
        );
        assert_eq!(
            workday_reentry(
                "https://example-co.wd5.myworkdayjobs.com/en-US/Careers/job/Remote/Backend-Engineer_R-1042/apply/applyManually",
                posting
            ),
            None
        );
        assert_eq!(
            workday_reentry(
                "https://example-co.wd5.myworkdayjobs.com/Careers/jobTasks/completed/application",
                posting
            ),
            None
        );
        assert_eq!(
            workday_reentry("https://other-co.wd5.myworkdayjobs.com/en-US/Careers/login", posting),
            None
        );
    }

    /// The tests that read a resume's text need pdftotext, which the CI machine does not have.
    fn no_pdftotext() -> bool {
        let missing = crate::providers::find_command("pdftotext").is_none();
        if missing {
            eprintln!("skipped: pdftotext is not installed");
        }
        missing
    }

    /// A one-line PDF that pdftotext can read.
    fn one_line_pdf(path: &Path, line: &str) {
        let text = format!("BT /F1 12 Tf 72 720 Td ({line}) Tj ET");
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_owned(),
            format!("<< /Length {} >>\nstream\n{text}\nendstream", text.len()),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        ];
        let (mut pdf, mut places) = ("%PDF-1.4\n".to_owned(), Vec::new());
        for (at, object) in objects.iter().enumerate() {
            places.push(pdf.len());
            pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", at + 1));
        }
        let start = pdf.len();
        pdf.push_str("xref\n0 6\n0000000000 65535 f \n");
        for place in places {
            pdf.push_str(&format!("{place:010} 00000 n \n"));
        }
        pdf.push_str(&format!(
            "trailer << /Size 6 /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n"
        ));
        std::fs::write(path, pdf).unwrap();
    }

    #[test]
    fn a_resume_picked_after_a_failed_try_is_the_one_sent() {
        if no_pdftotext() {
            return;
        }
        let scratch = tempfile::tempdir().unwrap();
        let (first, second) = (scratch.path().join("First.pdf"), scratch.path().join("Second.pdf"));
        one_line_pdf(&first, "Text of the first resume");
        one_line_pdf(&second, "Text of the second resume");
        let database = scratch.path().join("maverick.db");
        let store = Store::open(&database).unwrap();
        store.add_resume(&first).unwrap();
        store.add_resume(&second).unwrap();
        let answers = scratch.path().join("answers.json");
        let file =
            json!({ "name": "Ada Example", "email": "ada@example.com", "phone": "+1 555 0100", "resume": first });
        std::fs::write(&answers, file.to_string()).unwrap();

        let runtime = runtime();
        let bridge = Bridge::new();
        let socket = scratch.path().join("bridge.sock");
        runtime.spawn(bridge.clone().serve(bridge::bind(&socket).unwrap()));

        // The first page load fails and the second works. The form asks for a resume alone.
        let uploaded = Arc::new(std::sync::Mutex::new(None::<Value>));
        let seen = uploaded.clone();
        let mut chrome = UnixStream::connect(&socket).unwrap();
        std::thread::spawn(move || {
            let send = |chrome: &mut UnixStream, message: Value| {
                let body = serde_json::to_vec(&message).unwrap();
                let length = u32::try_from(body.len()).unwrap().to_ne_bytes();
                chrome.write_all(&length).and_then(|()| chrome.write_all(&body)).is_ok()
            };
            send(&mut chrome, json!({ "kind": "tabs", "tabs": [] }));
            let mut loads = 0;
            loop {
                let mut length = [0u8; 4];
                if chrome.read_exact(&mut length).is_err() {
                    return;
                }
                let mut body = vec![0u8; u32::from_ne_bytes(length) as usize];
                chrome.read_exact(&mut body).unwrap();
                let request: Value = serde_json::from_slice(&body).unwrap();
                let mut loaded = false;
                let value = match (
                    request["method"].as_str().unwrap(),
                    request["command"].as_str().unwrap_or_default(),
                ) {
                    ("tabs.createApplication", _) => json!({ "id": 41, "windowId": 1 }),
                    (_, "Page.navigate") => {
                        loads += 1;
                        loaded = loads > 1;
                        match loaded {
                            true => json!({}),
                            false => json!({ "errorText": "net::ERR_NAME_NOT_RESOLVED" }),
                        }
                    }
                    (_, "DOM.setFileInputFiles") => {
                        *seen.lock().unwrap() = Some(request["params"]["files"].clone());
                        return;
                    }
                    (_, "Runtime.evaluate") => {
                        let expression = request["params"]["expression"].as_str().unwrap();
                        if request["params"]["returnByValue"] != true {
                            json!({ "result": { "objectId": "input" } })
                        } else if expression == "location.href" {
                            json!({ "result": { "value": "https://jobs.ashbyhq.com/example-co/0f3b8231-3a32-478a-b994-3441f4bb9401/application" } })
                        } else if expression.contains("non-user-graphql") {
                            json!({ "result": { "value": { "data": { "jobPosting": {
                                "title": "Engineer", "locationName": null, "descriptionHtml": "",
                                "applicationForm": { "sections": [{ "fieldEntries": [{
                                    "field": { "path": "_systemfield_resume", "title": "Resume", "type": "File" },
                                    "isRequired": true
                                }] }] }
                            } } } } })
                        } else {
                            json!({ "result": { "value": true } })
                        }
                    }
                    _ => json!({}),
                };
                send(
                    &mut chrome,
                    json!({ "kind": "result", "id": request["id"], "value": value }),
                );
                if loaded {
                    let event = json!({ "kind": "event", "tabId": 41, "method": "Page.loadEventFired", "params": {} });
                    send(&mut chrome, event);
                }
            }
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while bridge.connections().is_empty() {
            assert!(std::time::Instant::now() < deadline, "the stand-in Chrome connects");
            std::thread::sleep(Duration::from_millis(2));
        }
        let (mut actor, inbox) = Actor::new(bridge, runtime.handle().clone(), Some(answers), Some(database.clone()));
        actor.asks_if_closed = false;
        let mut runner = Runner::run(actor, inbox);
        let address = "https://jobs.ashbyhq.com/example-co/0f3b8231-3a32-478a-b994-3441f4bb9401";
        approve(&mut runner, "Engineer at Example Co", address);
        wait_for(
            &runner,
            "the first try fails",
            |shown| matches!(&shown.queue.runs()[0].step, Step::Failed(_, why) if why.contains("did not load")),
        );

        // What a click on the second resume in the posting's pane saves.
        let picked = store
            .resumes()
            .unwrap()
            .into_iter()
            .find(|resume| resume.path == second)
            .unwrap();
        store.pick_resume(address, Some(picked.id)).unwrap();
        assert_eq!(crate::resumes::file_for(&database, address, &first).unwrap(), second);
        approve(&mut runner, "Engineer at Example Co", address);
        wait_for(&runner, "the second try uploads", |_| {
            uploaded.lock().unwrap().is_some()
        });
        assert_eq!(
            uploaded.lock().unwrap().clone().unwrap(),
            json!([second]),
            "the file uploaded"
        );
    }

    #[test]
    fn a_form_in_progress_changes_its_resume_only_for_the_users_pick() {
        if no_pdftotext() {
            return;
        }
        let scratch = tempfile::tempdir().unwrap();
        let (first, second) = (scratch.path().join("First.pdf"), scratch.path().join("Second.pdf"));
        one_line_pdf(&first, "Text of the first resume");
        one_line_pdf(&second, "Text of the second resume");
        let database = scratch.path().join("maverick.db");
        let store = Store::open(&database).unwrap();
        store.add_resume(&first).unwrap();
        store.add_resume(&second).unwrap();
        let address = "https://jobs.lever.co/example/1";
        let own = Answers {
            resume: first.clone(),
            background: vec!["Text of the first resume".into()],
            ..Default::default()
        };
        // `chosen` is the resume the posting would send now, as its pane shows it.
        let open = |chosen: &Path, choice| {
            let answers = crate::resumes::with_resume(own.clone(), chosen.to_owned()).unwrap();
            let (_, answers) = open_draft(&database, address, address, own.clone(), answers, choice, false).unwrap();
            (answers.resume, answers.background.join(" ").trim().to_owned())
        };
        let sends = |file: &Path, text: &str| (file.to_owned(), format!("Text of the {text} resume"));
        assert_eq!(open(&first, ResumeChoice::Current), sends(&first, "first"));
        // Only the default changed.
        assert_eq!(open(&second, ResumeChoice::PickedOrSaved), sends(&first, "first"));
        let id = store
            .resumes()
            .unwrap()
            .into_iter()
            .find(|resume| resume.path == second)
            .unwrap()
            .id;
        store.pick_resume(address, Some(id)).unwrap();
        // The open form holds the first file, so the text stays the first resume's.
        assert_eq!(open(&second, ResumeChoice::Saved), sends(&first, "first"));
        assert_eq!(open(&second, ResumeChoice::PickedOrSaved), sends(&second, "second"));
        assert_eq!(open(&first, ResumeChoice::Saved), sends(&second, "second"));
    }
}
