//! What the window knows about the browser. Views observe this and call its methods.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui_kit::{Context, Task};
use maverick_core::answers::{Answers, Given};
use maverick_core::application_answers::Draft;
use maverick_core::apply::{self, FillError, Report, Sent, System};
use maverick_core::bridge::{Bridge, BridgeError, BrowserState, BrowserTab, Command, ConnectionId, Tab, Unloaded};
use maverick_core::jobs::{Activity, ActivityKind, Application, Decision, Failure, Stage};
use maverick_core::limits::Limits;
use maverick_core::page::Page;
use maverick_core::platform::{address_of, application_key};
use maverick_core::store::Store;
use tokio::runtime::Handle;

use crate::queue::{self, Queue, Step};

#[derive(Clone, Debug, PartialEq)]
pub enum Latency {
    Measuring,
    Measured(Duration),
    Failed(String),
}

/// An application the user submitted in this run.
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
const SUBMIT_CHECK_GAP: Duration = Duration::from_secs(2);
const SUBMIT_SLOW_AFTER: Duration = Duration::from_secs(10 * 60);
/// How many entries of the activity log the window holds.
const ACTIVITY_SHOWN: usize = 2000;

pub struct Browser {
    bridge: Arc<Bridge>,
    background: Handle,
    extension_dir: Result<PathBuf, String>,
    answers_file: Option<PathBuf>,
    database: Option<PathBuf>,
    applied: Vec<Applied>,
    /// The activity log, the newest first.
    activity: Vec<Activity>,
    /// The tabs a watch for a submission follows now, so one tab never gets two.
    watching: std::collections::HashSet<(ConnectionId, i32)>,
    /// Whether each started run may still press Submit, by posting address. A decision taken
    /// back while the form fills turns it off, so the form waits for the user instead.
    may_submit: HashMap<String, Arc<AtomicBool>>,
    /// Approved postings with no application recorded, as they stood when Maverick started, by
    /// the address of their form. An open tab on one of these forms gets watched again.
    unwatched: HashMap<String, (String, String)>,
    /// Keeps each entry of the activity log in the local database, in the order they came.
    keeper: Option<tokio::sync::mpsc::UnboundedSender<Activity>>,
    /// The connections the last latency measurement covered.
    measured: Vec<ConnectionId>,
    measures: u64,
    extension_is_outdated: bool,
    queue: Queue,
    /// The postings whose form the extension unloaded, by address, until Maverick fills it again.
    unloaded: HashMap<String, Unloaded>,
    pub idle_minutes: usize,
    state: BrowserState,
    latency: Latency,
    failure: Option<String>,
    /// Whether a run asks the application system if the posting is still open before it opens a
    /// tab. Tests turn it off, since the question goes to the system's servers.
    asks_if_closed: bool,
    _watch: Task<()>,
}

impl Browser {
    pub fn new(
        bridge: Arc<Bridge>,
        background: Handle,
        extension_dir: Result<PathBuf, String>,
        answers_file: Option<PathBuf>,
        database: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut states = bridge.subscribe();
        let _watch = cx.spawn(async move |this, cx| {
            while states.changed().await.is_ok() {
                let state = states.borrow_and_update().clone();
                if this.update(cx, |this, cx| this.set_state(state, cx)).is_err() {
                    break;
                }
            }
        });
        let limits = database.as_deref().map(Limits::load).unwrap_or_default();
        let mut queue = Queue::new(saved_parallel(database.as_deref()), limits.open_tabs);
        if let Some(file) = database.clone() {
            let mut edits = bridge.application_edits();
            // Serialize edits so an older keystroke can never replace a newer one.
            background.spawn(async move {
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
            .and_then(|database| Store::open(database).ok()?.activity(ACTIVITY_SHOWN).ok())
            .unwrap_or_default();
        let keeper = database.clone().map(|database| {
            let (keeper, mut kept) = tokio::sync::mpsc::unbounded_channel::<Activity>();
            background.spawn(async move {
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
        let mut browser = Self {
            state: bridge.state(),
            bridge,
            background,
            extension_dir,
            idle_minutes: saved_idle_minutes(database.as_deref()),
            answers_file,
            database,
            applied: Vec::new(),
            activity,
            keeper,
            unwatched,
            may_submit: HashMap::new(),
            watching: std::collections::HashSet::new(),
            measured: Vec::new(),
            measures: 0,
            extension_is_outdated: false,
            queue,
            unloaded: HashMap::new(),
            latency: Latency::Measuring,
            failure: None,
            asks_if_closed: true,
            _watch,
        };
        if browser.is_connected() {
            browser.extension_is_outdated = browser.bridge.extension_is_outdated();
            browser.measured = browser.bridge.connections();
            browser.measure(cx);
        }
        browser.watch_again(cx);
        browser
    }

    pub fn state(&self) -> &BrowserState {
        &self.state
    }

    /// The folder to load into Chrome, or why the extension could not be set up.
    pub fn extension_dir(&self) -> Result<&Path, &str> {
        self.extension_dir.as_deref().map_err(String::as_str)
    }

    pub fn latency(&self) -> &Latency {
        &self.latency
    }

    /// Why the last tab switch failed, until one succeeds.
    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    pub fn measure(&mut self, cx: &mut Context<Self>) {
        self.latency = Latency::Measuring;
        self.measures += 1;
        let measure = self.measures;
        cx.notify();
        let bridge = self.bridge.clone();
        let pinged = self.background.spawn(async move { bridge.slowest_ping().await });
        cx.spawn(async move |this, cx| {
            let latency = match pinged.await {
                Ok(Ok(took)) => Latency::Measured(took),
                Ok(Err(error)) => Latency::Failed(error.to_string()),
                Err(error) => Latency::Failed(error.to_string()),
            };
            this.update(cx, |this, cx| {
                // An older measurement can finish last, for example one cut off by a reconnect.
                if this.measures == measure {
                    this.latency = latency;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    pub fn activate(&mut self, tab: &Tab, cx: &mut Context<Self>) {
        let bridge = self.bridge.clone();
        let connection = tab.connection;
        let command = Command::ActivateTab {
            tab_id: tab.tab.id,
            window_id: tab.tab.window_id,
        };
        let activated = self
            .background
            .spawn(async move { bridge.request(connection, &command).await });
        cx.spawn(async move |this, cx| {
            let failure = match activated.await {
                Ok(Ok(_)) => None,
                Ok(Err(error)) => Some(error.to_string()),
                Err(error) => Some(error.to_string()),
            };
            this.update(cx, |this, cx| {
                this.failure = failure;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The local database, where applications and Mav's chats are kept.
    pub fn database(&self) -> Option<PathBuf> {
        self.database.clone()
    }

    /// The link to Chrome, for work that drives a tab itself.
    pub fn bridge(&self) -> Arc<Bridge> {
        self.bridge.clone()
    }

    /// The user's standard answers file.
    pub fn answers_file(&self) -> Option<PathBuf> {
        self.answers_file.clone()
    }

    /// The tokio runtime that runs work off the main thread.
    pub fn background(&self) -> Handle {
        self.background.clone()
    }

    /// True when Chrome runs an older extension than this app ships and has not reloaded it.
    pub fn extension_is_outdated(&self) -> bool {
        self.extension_is_outdated
    }

    /// The applications the user submitted in this run, oldest first.
    pub fn applied(&self) -> &[Applied] {
        &self.applied
    }

    /// The activity log, the newest first.
    pub fn activity(&self) -> &[Activity] {
        &self.activity
    }

    /// Adds an entry to the activity log and keeps it in the local database.
    pub fn log(&mut self, entry: Activity, cx: &mut Context<Self>) {
        if let Some(keeper) = &self.keeper {
            // The receiver goes away only with the runtime.
            let _ = keeper.send(entry.clone());
        }
        self.activity.insert(0, entry);
        self.activity.truncate(ACTIVITY_SHOWN);
        cx.notify();
    }

    /// Logs where a queued posting's run is now, when the step is worth an entry.
    fn log_step(&mut self, address: &str, cx: &mut Context<Self>) {
        let Some(run) = self.queue.get(address) else {
            return;
        };
        if let Some((kind, what)) = queue::logged(&run.step, run.report.as_ref()) {
            let entry = Activity::now(address, &run.title, kind, what);
            self.log(entry, cx);
        }
    }

    /// Waits for the user to submit the form in `tab`, then records the application.
    fn watch_for_submit(&mut self, system: System, tab: Tab, title: String, address: String, cx: &mut Context<Self>) {
        let watched_tab = (tab.connection, tab.tab.id);
        if !self.watching.insert(watched_tab) {
            return;
        }
        let (bridge, database) = (self.bridge.clone(), self.database.clone());
        let recorded = self.background.spawn(async move {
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
        cx.spawn(async move |this, cx| {
            let watched = recorded.await;
            this.update(cx, |this, cx| {
                this.watching.remove(&watched_tab);
                match watched {
                    Ok(Ok(applied)) => this.note_applied(applied, true, cx),
                    Ok(Err(address)) => this.note_closed(&address, cx),
                    Err(_) => {}
                }
            })
            .ok();
        })
        .detach();
    }

    /// Closing a tab leaves the application available to reopen for review.
    fn note_closed(&mut self, address: &str, cx: &mut Context<Self>) {
        if let Some(run) = self.queue.get_mut(address)
            && matches!(run.step, Step::Ready | Step::NeedsYou(_))
        {
            self.unloaded.remove(address);
            run.step = Step::NeedsYou(REOPEN.into());
            run.recoverable = true;
            run.tab = None;
            run.report = None;
            run.asked = None;
            if let Some(key) = form_key(address) {
                self.unwatched.insert(key, (run.title.clone(), address.to_owned()));
            }
            self.log_step(address, cx);
        }
        self.pump(cx);
        cx.notify();
    }

    /// `confirmed` says the site showed the application went through. Otherwise the user marked it submitted.
    fn note_applied(&mut self, applied: Applied, confirmed: bool, cx: &mut Context<Self>) {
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
        self.log(entry, cx);
        // The user can mark a posting submitted while the tab watch still runs.
        if !self.applied.iter().any(|before| before.address == applied.address) {
            self.applied.push(applied);
        }
        self.pump(cx);
        cx.notify();
    }

    /// Records a submitted application: one the system confirmed, or one the user marks
    /// submitted, such as on a site Maverick cannot fill.
    pub fn record_submitted(&mut self, title: String, address: String, confirmed: bool, cx: &mut Context<Self>) {
        let recorded = self.background.spawn(applied(self.database.clone(), title, address));
        cx.spawn(async move |this, cx| {
            if let Ok(applied) = recorded.await {
                this.update(cx, |this, cx| this.note_applied(applied, confirmed, cx))
                    .ok();
            }
        })
        .detach();
    }

    #[cfg(test)]
    pub fn set_run_step(&mut self, index: usize, step: Step, cx: &mut Context<Self>) {
        let address = self.queue.runs()[index].address.clone();
        self.queue.get_mut(&address).unwrap().step = step;
        cx.notify();
    }

    /// The approved postings and where each one is.
    pub fn queue(&self) -> &Queue {
        &self.queue
    }

    /// A later opt-in must never authorize a previously queued application.
    pub fn enqueue(&mut self, title: String, address: String, company: &str, cx: &mut Context<Self>) {
        let fresh = self
            .queue
            .get(&address)
            .is_none_or(|run| matches!(run.step, Step::Failed(..)));
        self.queue.add(title, address.clone());
        if fresh && let Some(run) = self.queue.get_mut(&address) {
            run.auto_company = self
                .database
                .as_deref()
                .filter(|db| {
                    maverick_core::auto::is_on(db) && maverick_core::auto::Scope::load(db).covers(&address, company)
                })
                .map(|_| company.to_owned());
        }
        self.pump(cx);
        cx.notify();
    }

    /// Narrow permissions for queued and active forms, leaving explicit handbacks alone.
    pub fn restrict_auto_apply(&mut self, scope: Option<&maverick_core::auto::Scope>) {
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
    pub fn withdraw(&mut self, address: &str, cx: &mut Context<Self>) {
        self.queue.withdraw(address);
        if let Some(may_submit) = self.may_submit.remove(address) {
            may_submit.store(false, Ordering::SeqCst);
        }
        cx.notify();
    }

    fn forget_tab_answers(&self, address: &str) {
        if let Some(tab) = self.queue.get(address).and_then(|run| run.tab.clone()) {
            let bridge = self.bridge.clone();
            self.background.spawn(async move {
                let _ = bridge
                    .request(tab.connection, &Command::ForgetAnswers { tab_id: tab.tab.id })
                    .await;
            });
        }
    }

    pub fn skip_application(&mut self, address: &str, cx: &mut Context<Self>) {
        self.withdraw(address, cx);
        self.forget_tab_answers(address);
        self.queue.skip(address);
        if let Some(key) = form_key(address) {
            self.unwatched.remove(&key);
        }
    }

    /// How many forms fill at once. The number is kept next to the database.
    /// Sets how many tabs may be open at once, and starts what now fits.
    pub fn set_open_tabs(&mut self, open_tabs: usize, cx: &mut Context<Self>) {
        self.queue.set_open_tabs(open_tabs);
        self.pump(cx);
        cx.notify();
    }

    pub fn set_parallel(&mut self, parallel: usize, cx: &mut Context<Self>) {
        self.queue.set_parallel(parallel);
        if let Some(file) = parallel_file(self.database.as_deref())
            && let Err(error) = std::fs::write(&file, self.queue.parallel().to_string())
        {
            eprintln!("maverick: could not save {}: {error}", file.display());
        }
        self.pump(cx);
        cx.notify();
    }

    pub fn set_idle_minutes(&mut self, minutes: usize, cx: &mut Context<Self>) {
        if let Some(database) = &self.database
            && let Err(error) = std::fs::write(database.with_file_name("needs-you-minutes"), minutes.to_string())
        {
            self.failure = Some(error.to_string());
            cx.notify();
            return;
        }
        self.idle_minutes = minutes;
        for connection in self.bridge.connections() {
            let bridge = self.bridge.clone();
            self.background.spawn(async move {
                let _ = bridge.request(connection, &Command::SetTimeout { minutes }).await;
            });
        }
        cx.notify();
    }

    /// Brings a queued posting's tab forward.
    pub fn show_run(&mut self, address: &str, cx: &mut Context<Self>) {
        let Some(run) = self.queue.get(address) else { return };
        if let Some(tab) = run.tab.clone() {
            self.activate(&tab, cx);
        } else if matches!(run.step, Step::NeedsYou(_) | Step::Ready) && self.is_connected() {
            let title = run.title.clone();
            if let Some(key) = form_key(address) {
                self.unwatched.remove(&key);
            }
            self.queue.get_mut(address).unwrap().step = Step::Opening;
            let target = Target::Posting {
                address: address.to_owned(),
                restore: true,
            };
            self.run_fill(address.to_owned(), title, target, false, cx);
            cx.notify();
        }
    }

    /// A browser may reopen a blank form or keep all of its state. Leave the live
    /// form alone until the user explicitly asks to restore the saved answers.
    pub fn restore_tab(&mut self, address: &str, cx: &mut Context<Self>) {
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
            self.refill(address, Refill::Review, cx);
            return;
        }
        let title = run.title.clone();
        self.queue.get_mut(address).unwrap().step = Step::Filling;
        self.run_fill(address.to_owned(), title, Target::Restore(tab), false, cx);
        cx.notify();
    }

    /// Fills the form of an unloaded tab again, in that tab and from its first page.
    fn refill(&mut self, address: &str, refill: Refill, cx: &mut Context<Self>) {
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
        self.run_fill(address.to_owned(), title, target, false, cx);
        cx.notify();
    }

    /// Notes which waiting forms the extension unloaded, and fills each one again once its tab
    /// is back because the user opened it.
    fn follow_unloaded(&mut self, cx: &mut Context<Self>) {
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
            self.refill(&address, Refill::Review, cx);
        }
    }

    /// Starts queued runs while slots are free. Runs wait while Chrome is not connected.
    fn pump(&mut self, cx: &mut Context<Self>) {
        if !self.is_connected() {
            return;
        }
        for address in self.queue.start_next() {
            self.start_run(address, cx);
        }
    }

    fn start_run(&mut self, address: String, cx: &mut Context<Self>) {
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
        self.run_fill(address, title, target, ask_if_closed, cx);
    }

    /// Hands a form that waits on the user back to Maverick, once the user did what it needed.
    /// A form Maverick filled to the end gets its Submit pressed, and the site decides. A form with
    /// something left, as at a sign-in wall or after the model could not be asked, is filled from
    /// where the tab is, and submitted when nothing in it is left for the user.
    pub fn finish(&mut self, address: &str, cx: &mut Context<Self>) {
        let Some(run) = self.queue.get(address) else {
            return;
        };
        let (Some(mut tab), true) = (run.tab.clone(), matches!(run.step, Step::Ready | Step::NeedsYou(_))) else {
            return;
        };
        let Some(system) = run.system() else {
            return;
        };
        let filled = run.report.as_ref().is_some_and(|report| match report.end {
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
        let entry = Activity::now(
            address,
            &title,
            ActivityKind::Decided,
            "You handed the form back to Maverick.",
        );
        self.log(entry, cx);
        self.queue.get_mut(address).unwrap().auto_company = None;
        if let Some(unloaded) = self.unloaded.remove(address) {
            // Some edits cannot be saved, so a form the user changed is not sent without a look.
            let refill = match unloaded {
                Unloaded::Untouched => Refill::Submit,
                Unloaded::Visited => Refill::Review,
            };
            self.refill(address, refill, cx);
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
            cx.notify();
            self.run_fill(
                address.to_owned(),
                title,
                Target::HandedBack { tab, settled },
                false,
                cx,
            );
            return;
        }
        if let Some(run) = self.queue.get_mut(address) {
            run.step = Step::Submitting;
            run.asked = None;
        }
        self.log_step(address, cx);
        cx.notify();
        let may_submit = Arc::new(AtomicBool::new(true));
        self.may_submit.insert(address.to_owned(), may_submit.clone());
        let pressed = self
            .background
            .spawn(submit_in_tab(self.bridge.clone(), system, tab, may_submit));
        let address = address.to_owned();
        cx.spawn(async move |this, cx| {
            let sent = pressed.await.unwrap_or_else(|stopped| Err(stopped.to_string()));
            this.update(cx, |this, cx| {
                match sent {
                    Ok(Sent::Confirmed) => {
                        if let Some(run) = this.queue.get_mut(&address) {
                            run.tab = None;
                        }
                        this.record_submitted(title, address, true, cx);
                    }
                    Ok(Sent::Unconfirmed(why)) | Err(why) => {
                        if let Some(run) = this.queue.get_mut(&address) {
                            run.step = Step::NeedsYou(why);
                        }
                        this.log_step(&address, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Takes the user's answer to the question a form waits for. Once every question has one,
    /// Maverick enters them, and submits the form only if it could submit it before.
    pub fn answer(&mut self, address: &str, asked: &str, typed: &str, cx: &mut Context<Self>) {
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
        cx.notify();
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
            maverick_core::answers::remember(file, &question, &answer, company)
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
        self.log(entry, cx);
        if done {
            self.enter_answers(address, title, cx);
        }
    }

    /// Fills the open form again with the answers the user gave, leaving what it holds alone.
    fn enter_answers(&mut self, address: &str, title: String, cx: &mut Context<Self>) {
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
            self.refill(address, refill, cx);
            return;
        }
        let settled = run.report.as_ref().map(Report::settled).unwrap_or_default();
        run.step = Step::Filling;
        let target = Target::Answered {
            tab,
            given: run.given.clone(),
            settled,
        };
        self.run_fill(address.to_owned(), title, target, false, cx);
    }

    /// Fills the form at `target` for the queued posting at `address`, and follows the run to its end.
    /// Recovery can reopen a tab or reuse a browser-restored tab. Neither authorizes submission.
    fn run_fill(
        &mut self,
        address: String,
        title: String,
        target: Target,
        ask_if_closed: bool,
        cx: &mut Context<Self>,
    ) {
        let (sender, mut progress) = tokio::sync::mpsc::unbounded_channel();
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
        let filled = self.background.spawn(fill_form(
            self.bridge.clone(),
            target,
            self.answers_file.clone(),
            may_submit,
            self.database.clone().map(|db| (db, address.clone(), restoring)),
            ask_if_closed,
            move |step| {
                // The receiver goes away only with the window.
                let _ = sender.send(step);
            },
        ));
        cx.spawn(async move |this, cx| {
            // The channel closes when the fill ends.
            while let Some(step) = progress.recv().await {
                let shown = this.update(cx, |this, cx| {
                    if let Some(run) = this.queue.get_mut(&address) {
                        let changed = match step {
                            Progress::Opened(tab) => {
                                run.tab = Some(tab);
                                false
                            }
                            Progress::Filling => std::mem::replace(&mut run.step, Step::Filling) != Step::Filling,
                            Progress::Submitting => {
                                std::mem::replace(&mut run.step, Step::Submitting) != Step::Submitting
                            }
                        };
                        if changed {
                            this.log_step(&address, cx);
                        }
                    }
                    cx.notify();
                });
                if shown.is_err() {
                    return;
                }
            }
            let ended = filled.await;
            this.update(cx, |this, cx| {
                // Never unload a form that may have been sent.
                let may_unload = match &ended {
                    Ok(Ok(fill)) => fill.sent.is_none() && !matches!(fill.report.end, apply::End::MaybeSent(_)),
                    Ok(Err(stop)) => stop.needs_you || restoring,
                    Err(_) => false,
                };
                // A sign-in page holds nothing to fill again.
                let refill = matches!(ended, Ok(Ok(_)));
                let watch = match ended {
                    Ok(Ok(filled)) => {
                        let (what, detail) = crate::report::logged(&filled.report);
                        this.log(
                            Activity::now(&address, &title, ActivityKind::Filled, what).with_detail(detail),
                            cx,
                        );
                        if let Some(run) = this.queue.get_mut(&address) {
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
                            this.log_step(&address, cx);
                        }
                        if filled.sent == Some(Sent::Confirmed) {
                            if let Some(run) = this.queue.get_mut(&address) {
                                run.tab = None;
                            }
                            this.record_submitted(title.clone(), address.clone(), true, cx);
                        }
                        Some((filled.system, filled.tab))
                    }
                    Ok(Err(stopped)) => {
                        let run = this.queue.get_mut(&address);
                        let tab = run.as_ref().and_then(|run| run.tab.clone());
                        if let Some(run) = run {
                            run.step = if stopped.needs_you || keep_for_review {
                                Step::NeedsYou(stopped.reason)
                            } else {
                                Step::Failed(stopped.failure, stopped.reason)
                            };
                        }
                        this.log_step(&address, cx);
                        // At a sign-in wall the user can still apply in the tab.
                        System::of(&address).zip(tab)
                    }
                    Err(stopped) => {
                        let run = this.queue.get_mut(&address);
                        let tab = run.as_ref().and_then(|run| run.tab.clone()).filter(|_| keep_for_review);
                        if let Some(run) = run {
                            run.step = match keep_for_review {
                                true => Step::NeedsYou(stopped.to_string()),
                                false => Step::Failed(Failure::Failed, stopped.to_string()),
                            };
                        }
                        this.log_step(&address, cx);
                        System::of(&address).zip(tab)
                    }
                };
                let waits = this
                    .queue
                    .get(&address)
                    .is_some_and(|run| matches!(run.step, Step::Ready | Step::NeedsYou(_)));
                if let Some((system, tab)) = watch.filter(|_| waits) {
                    if may_unload {
                        let bridge = this.bridge.clone();
                        let command = Command::WaitForInput {
                            tab_id: tab.tab.id,
                            minutes: this.idle_minutes,
                            refill,
                        };
                        let connection = tab.connection;
                        this.background.spawn(async move {
                            let _ = bridge.request(connection, &command).await;
                        });
                    }
                    this.watch_for_submit(system, tab, title, address, cx);
                }
                this.pump(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// How many more postings Maverick could start on right away. None while Chrome is away.
    pub fn room(&self) -> usize {
        if self.is_connected() { self.queue.room() } else { 0 }
    }

    /// The addresses of postings anyone, Auto-apply included, has decided before.
    pub fn decided_before(&self) -> HashSet<&str> {
        self.activity
            .iter()
            .filter(|entry| entry.kind == ActivityKind::Decided)
            .map(|entry| entry.address.as_str())
            .collect()
    }

    #[cfg(test)]
    pub fn connect(&mut self) {
        self.state = BrowserState::Connected { tabs: Vec::new() };
    }

    fn is_connected(&self) -> bool {
        matches!(self.state, BrowserState::Connected { .. })
    }

    fn set_state(&mut self, state: BrowserState, cx: &mut Context<Self>) {
        self.state = state;
        self.extension_is_outdated = self.is_connected() && self.bridge.extension_is_outdated();
        // States can arrive merged, so a reconnect may never show as a disconnect.
        // A changed set of connections is the reliable sign that the link is new.
        let connections = self.bridge.connections();
        if connections != self.measured {
            self.measured = connections;
            if self.is_connected() {
                self.measure(cx);
            }
        }
        self.watch_again(cx);
        self.follow_unloaded(cx);
        self.pump(cx);
        cx.notify();
    }

    /// Watches again each open tab on the form of an approved posting that a run before a
    /// restart left for the user, so a submit there is still recorded.
    fn watch_again(&mut self, cx: &mut Context<Self>) {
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
                    self.background.spawn(async move {
                        let id = tokio::task::spawn_blocking(move || Store::open(&database)?.draft_id(&posting)).await;
                        if let Ok(Ok(draft_id)) = id {
                            let command = Command::TrackAnswers {
                                tab_id: held.tab.id,
                                draft_id,
                                edits: Vec::new(),
                            };
                            let _ = bridge.request(held.connection, &command).await;
                        }
                    });
                }
                self.log_step(&address, cx);
                self.watch_for_submit(system, tab, title, address, cx);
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
                        if maverick_core::generic::confirms_application(
                            initial_url,
                            initial_title,
                            &current.tab.url,
                            &current.tab.title,
                        ) {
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
    let check = Command::HasElement {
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
    tokio::task::spawn_blocking(move || maverick_core::resumes::answers_for(&database, &address, answers))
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
        let sent = maverick_core::resumes::with_resume(own, answers.resume.clone())?;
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

fn saved_idle_minutes(database: Option<&Path>) -> usize {
    database
        .and_then(|path| std::fs::read_to_string(path.with_file_name("needs-you-minutes")).ok())
        .and_then(|text| text.trim().parse().ok())
        .filter(|value| IDLE_MINUTES.contains(value))
        .unwrap_or(15)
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
pub(crate) fn record_applied(database: Option<&Path>, role: &str, address: &str) -> Result<(), String> {
    let database = database.ok_or("This system has no application data directory.")?;
    let said = |error: maverick_core::store::StoreError| error.to_string();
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
    /// Nothing in the form is left for the user, and Maverick pressed Submit.
    Submitting,
}

/// Why a fill ended without filling the form.
#[derive(Debug, PartialEq)]
struct Stopped {
    reason: String,
    /// The tab waits on the user, as at a sign-in wall. Otherwise the fill failed.
    needs_you: bool,
    /// Why the fill failed, when it did.
    failure: Failure,
}

impl From<String> for Stopped {
    fn from(reason: String) -> Self {
        Self {
            reason,
            needs_you: false,
            failure: Failure::Failed,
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
    let forward = Command::ActivateTab {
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
                    maverick_core::platform::Platform::of(address).name()
                ),
                needs_you: false,
                failure: Failure::Unfillable,
            });
        };
        if ask_if_closed && system.is_closed(address).await {
            return Err(Stopped {
                reason: FillError::Closed.to_string(),
                needs_you: false,
                failure: Failure::Closed,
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
            let forward = Command::ActivateTab {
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
            let blank = Command::OpenApplicationTab {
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
                progress(Progress::Submitting);
                let forward = Command::ActivateTab {
                    tab_id: tab.tab.id,
                    window_id: tab.tab.window_id,
                };
                let _ = bridge.request(tab.connection, &forward).await;
                Some(resolved_system.submit_completed(&page, &answers, report, &may_submit).await.unwrap_or_else(|error| {
                    Sent::Unconfirmed(format!(
                        "{error} Look at the tab before you do anything else: the application may have gone through."
                    ))
                }))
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
        let track = Command::TrackAnswers {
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

    use maverick_core::bridge;
    use serde_json::{Value, json};

    use super::*;

    #[gpui_kit::test]
    fn idle_timeout_defaults_to_fifteen_and_persists_even_when_disabled(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::AppContext as _;

        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let browser = cx.update(|cx| {
            cx.new(|cx| {
                Browser::new(
                    Bridge::new(),
                    runtime.handle().clone(),
                    Ok(scratch.path().into()),
                    None,
                    Some(database.clone()),
                    cx,
                )
            })
        });
        assert_eq!(browser.read_with(cx, |browser, _| browser.idle_minutes), 15);
        for minutes in [30, 0] {
            browser.update(cx, |browser, cx| browser.set_idle_minutes(minutes, cx));
            assert_eq!(saved_idle_minutes(Some(&database)), minutes);
        }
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

    #[gpui_kit::test]
    fn approved_postings_fill_in_background_tabs_no_more_at_once_than_the_limit(cx: &mut gpui_kit::TestAppContext) {
        cx.executor().allow_parking();
        let scratch = tempfile::tempdir().unwrap();
        let socket = scratch.path().join("bridge.sock");
        let answers = scratch.path().join("answers.json");
        let resume = scratch.path().join("ada.pdf");
        std::fs::write(&resume, b"%PDF").unwrap();
        let file = serde_json::json!({ "name": "Ada Example", "email": "ada@example.com", "phone": "+1 555 0100", "resume": resume });
        std::fs::write(&answers, file.to_string()).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let bridge = Bridge::new();
        runtime.spawn(bridge.clone().serve(bridge::bind(&socket).unwrap()));
        let chrome = chrome_that_fails_to_load(&socket);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while bridge.connections().is_empty() {
            assert!(std::time::Instant::now() < deadline, "the stand-in Chrome connects");
            std::thread::sleep(Duration::from_millis(2));
        }
        let background = runtime.handle().clone();
        let browser = cx.update(|cx| {
            use gpui_kit::AppContext as _;
            cx.new(|cx| {
                let mut browser = Browser::new(bridge.clone(), background, Err("none".into()), Some(answers), None, cx);
                browser.asks_if_closed = false;
                browser
            })
        });
        let ashby = |id: u8| format!("https://jobs.ashbyhq.com/example-co/0f3b8231-3a32-478a-b994-3441f4bb94{id:02}");
        let company = "https://careers.example.com/jobs/8";
        let elsewhere = "https://www.linkedin.com/jobs/view/7";
        browser.update(cx, |browser, cx| {
            browser.set_parallel(2, cx);
            for id in 1..=3 {
                browser.enqueue(format!("Engineer {id} at Example Co"), ashby(id), "Example Co", cx);
            }
            browser.enqueue("Engineer 8 at Example Co".into(), company.into(), "Example Co", cx);
            browser.enqueue("Engineer 7 at Example Co".into(), elsewhere.into(), "Example Co", cx);
        });

        let ended = || {
            browser.read_with(cx, |browser, _| {
                browser
                    .queue()
                    .runs()
                    .iter()
                    .map(|run| run.step.clone())
                    .collect::<Vec<_>>()
            })
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let steps = loop {
            cx.run_until_parked();
            let steps = ended();
            if steps.iter().all(|step| !step.is_running() && *step != Step::Queued) {
                break steps;
            }
            assert!(std::time::Instant::now() < deadline, "the queue drains: {steps:?}");
            std::thread::sleep(Duration::from_millis(2));
        };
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
        let logged = browser.read_with(cx, |browser, _| browser.activity().to_vec());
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
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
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
        let posting = |link: String, title: &str| maverick_core::jobs::Posting {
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

    #[gpui_kit::test]
    fn saved_application_without_a_tab_restarts_in_needs_you(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::AppContext as _;
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let address = "https://jobs.ashbyhq.com/example/1a2b3c4d-1111-4222-8333-444455556666";
        let mut store = Store::open(&database).unwrap();
        store
            .add_found(&[maverick_core::jobs::Posting {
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
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let socket = scratch.path().join("edits.sock");
        let bridge = Bridge::new();
        runtime.spawn(bridge.clone().serve(bridge::bind(&socket).unwrap()));
        let browser = cx.update(|cx| {
            cx.new(|cx| {
                Browser::new(
                    bridge,
                    runtime.handle().clone(),
                    Err("none".into()),
                    None,
                    Some(database.clone()),
                    cx,
                )
            })
        });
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
        browser.update(cx, |browser, cx| {
            let run = browser.queue.get(address).unwrap();
            assert!(matches!(run.step, Step::NeedsYou(_)));
            assert!(run.tab.is_none());
            browser.finish(address, cx);
            assert_eq!(browser.queue.running(), 0);
            assert!(browser.queue.start_next().is_empty());
        });
    }

    /// After a restart, an open tab on an approved posting's form is watched again, and a submit there is recorded.
    #[gpui_kit::test]
    fn an_open_form_is_watched_again_after_a_restart(cx: &mut gpui_kit::TestAppContext) {
        cx.executor().allow_parking();
        let scratch = tempfile::tempdir().unwrap();
        let (socket, database) = (scratch.path().join("bridge.sock"), scratch.path().join("maverick.db"));
        let posting = "https://jobs.ashbyhq.com/example-co/0f3b8231-3a32-478a-b994-3441f4bb9455".to_owned();
        let mut store = Store::open(&database).unwrap();
        store
            .add_found(&[maverick_core::jobs::Posting {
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

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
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
        let background = runtime.handle().clone();
        let browser = cx.update(|cx| {
            use gpui_kit::AppContext as _;
            cx.new(|cx| {
                Browser::new(
                    bridge.clone(),
                    background,
                    Err("none".into()),
                    None,
                    Some(database.clone()),
                    cx,
                )
            })
        });
        let step = |cx: &mut gpui_kit::TestAppContext| {
            browser.read_with(cx, |browser, _| {
                browser.queue().get(&posting).map(|run| run.step.clone())
            })
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while step(cx) != Some(Step::Applied) {
            assert!(
                std::time::Instant::now() < deadline,
                "the submit is recorded: {:?}",
                step(cx)
            );
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(10));
        }
        let logged: Vec<ActivityKind> = browser.read_with(cx, |browser, _| {
            browser.activity().iter().rev().map(|entry| entry.kind).collect()
        });
        assert_eq!(logged, [ActivityKind::Waits, ActivityKind::Applied]);
        let applied = Store::open(&database).unwrap().applications().unwrap();
        assert_eq!(applied.len(), 1);
        assert_eq!(applied[0].role.as_deref(), Some("Backend Engineer at Example Co"));
        drop(runtime);
        assert!(chrome.join().unwrap() >= 2);
    }

    #[gpui_kit::test]
    fn auto_apply_only_authorizes_new_covered_runs_and_revokes_active_ones(cx: &mut gpui_kit::TestAppContext) {
        use maverick_core::auto;
        let (browser, _, _runtime) = waiting_browser(cx, None);
        let scratch = tempfile::tempdir().unwrap();
        let db = scratch.path().join("test.db");
        let first = "https://jobs.lever.co/example/1";
        let second = "https://jobs.lever.co/example/2";
        let third = "https://jobs.lever.co/example/3";
        browser.update(cx, |browser, cx| {
            browser.database = Some(db.clone());
            browser.enqueue("Engineer".into(), first.into(), "Example", cx);
            auto::set_on(&db, true).unwrap();
            browser.enqueue("Engineer".into(), first.into(), "Example", cx);
            assert!(browser.queue.get(first).unwrap().auto_company.is_none());
            let mut scope = auto::Scope::default();
            scope.toggle_company("Excluded");
            scope.save(&db).unwrap();
            browser.enqueue("Engineer".into(), second.into(), "Excluded", cx);
            assert!(browser.queue.get(second).unwrap().auto_company.is_none());
            browser.enqueue("Engineer".into(), third.into(), "Example", cx);
            assert_eq!(
                browser.queue.get(third).unwrap().auto_company.as_deref(),
                Some("Example")
            );
            let flag = Arc::new(AtomicBool::new(true));
            browser.may_submit.insert(third.into(), flag.clone());
            scope.toggle_company("Example");
            browser.restrict_auto_apply(Some(&scope));
            assert!(!flag.load(Ordering::SeqCst));
            assert!(browser.queue.get(third).unwrap().auto_company.is_none());
        });
    }

    /// A decision taken back while its form fills keeps Maverick from pressing Submit on it.
    #[gpui_kit::test]
    fn taking_an_approval_back_stops_its_submit(cx: &mut gpui_kit::TestAppContext) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let background = runtime.handle().clone();
        let browser = cx.update(|cx| {
            use gpui_kit::AppContext as _;
            cx.new(|cx| Browser::new(Bridge::new(), background, Err("none".into()), None, None, cx))
        });
        let address = "https://jobs.ashbyhq.com/example-co/0f3b8231-3a32-478a-b994-3441f4bb9455";
        let may_submit = Arc::new(AtomicBool::new(true));
        browser.update(cx, |browser, cx| {
            browser.may_submit.insert(address.to_owned(), may_submit.clone());
            browser.withdraw(address, cx);
        });
        assert!(!may_submit.load(Ordering::SeqCst));
    }

    fn waiting_browser(
        cx: &mut gpui_kit::TestAppContext,
        report: Option<Report>,
    ) -> (gpui_kit::Entity<Browser>, String, tokio::runtime::Runtime) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let background = runtime.handle().clone();
        let address = "https://jobs.ashbyhq.com/example-co/0f3b8231-3a32-478a-b994-3441f4bb9455".to_owned();
        let browser = cx.update(|cx| {
            use gpui_kit::AppContext as _;
            cx.new(|cx| Browser::new(Bridge::new(), background, Err("none".into()), None, None, cx))
        });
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
        browser.update(cx, |browser, _| {
            browser.queue.adopt(queue::Run {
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
        });
        (browser, address, runtime)
    }

    fn settled(
        cx: &mut gpui_kit::TestAppContext,
        browser: &gpui_kit::Entity<Browser>,
        address: &str,
    ) -> (Step, Vec<(ActivityKind, String)>) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            cx.run_until_parked();
            let (step, logged) = browser.read_with(cx, |browser, _| {
                (
                    browser.queue().get(address).unwrap().step.clone(),
                    browser
                        .activity()
                        .iter()
                        .rev()
                        .map(|entry| (entry.kind, entry.what.clone()))
                        .collect::<Vec<_>>(),
                )
            });
            if !step.is_running() {
                return (step, logged);
            }
            assert!(std::time::Instant::now() < deadline, "the hand-back ends: {step:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Every question gets an answer before Maverick goes back to the form. A reply from a
    /// notification about an earlier question changes nothing.
    #[gpui_kit::test]
    fn answers_from_a_notification_go_into_the_form_once_all_are_given(cx: &mut gpui_kit::TestAppContext) {
        use maverick_core::answers::{Kind, Question};
        cx.executor().allow_parking();
        let (browser, address, _runtime) = waiting_browser(cx, None);
        let question = |title: &str, kind: Kind| Question {
            title: title.into(),
            kind,
            role: None,
        };
        let scratch = tempfile::tempdir().unwrap();
        let answers = scratch.path().join("answers.json");
        std::fs::write(&answers, r#"{ "name": "Ada Example" }"#).unwrap();
        let reply = |cx: &mut gpui_kit::TestAppContext, asked: &str, typed: &str| {
            browser.update(cx, |browser, cx| browser.answer(&address, asked, typed, cx));
            browser.read_with(cx, |browser, _| browser.queue().get(&address).unwrap().clone())
        };
        browser.update(cx, |browser, _| {
            browser.answers_file = Some(answers.clone());
            browser.queue.get_mut(&address).unwrap().asked = Some(queue::Asked {
                open: vec![question("Own a car?", Kind::YesNo), question("Years of Go", Kind::Text)],
                given: Vec::new(),
                problem: None,
            });
        });
        assert_eq!(
            reply(cx, "Own a car?", "maybe").asked.unwrap().problem.as_deref(),
            Some("Answer yes or no.")
        );
        let run = reply(cx, "Own a car?", "Yes");
        assert_eq!(run.question().unwrap().title, "Years of Go");
        assert_eq!(run.asked.as_ref().unwrap().problem, None);
        assert_eq!(reply(cx, "Own a car?", "No"), run);
        assert_eq!(reply(cx, "Years of Go", "2").step, Step::Filling);
        // No Chrome is connected here, so the form stays with the user.
        let (step, logged) = settled(cx, &browser, &address);
        assert!(matches!(step, Step::NeedsYou(_)), "{step:?}");
        assert!(
            !logged.iter().any(|(kind, _)| *kind == ActivityKind::Submitted),
            "{logged:?}"
        );
        assert_eq!(Answers::load_with_voice(&answers).unwrap().remembered.len(), 2);
    }

    /// A form Maverick filled, handed back, gets its Submit pressed. When the press cannot happen,
    /// the form stays with the user and says why.
    #[gpui_kit::test]
    fn a_filled_form_handed_back_has_its_submit_pressed(cx: &mut gpui_kit::TestAppContext) {
        cx.executor().allow_parking();
        let filled = Report {
            outcomes: Vec::new(),
            model_problem: None,
            note: None,
            end: apply::End::Page,
        };
        let (browser, address, _runtime) = waiting_browser(cx, Some(filled));
        browser.update(cx, |browser, cx| browser.finish(&address, cx));
        let (step, logged) = settled(cx, &browser, &address);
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
    #[gpui_kit::test]
    fn an_unfinished_form_handed_back_is_filled_before_its_submit(cx: &mut gpui_kit::TestAppContext) {
        cx.executor().allow_parking();
        let open = apply::Outcome {
            title: "Will you need sponsorship?".into(),
            question: None,
            required: true,
            result: apply::FieldResult::Left(maverick_core::answers::Unanswered::NoRule),
        };
        for (outcomes, model_problem) in [(vec![open], None), (Vec::new(), Some("5-hour limit".to_owned()))] {
            let report = Report {
                outcomes,
                model_problem,
                note: None,
                end: apply::End::Page,
            };
            let (browser, address, _runtime) = waiting_browser(cx, Some(report));
            browser.update(cx, |browser, cx| browser.finish(&address, cx));
            browser.read_with(cx, |browser, _| {
                assert_eq!(browser.queue().get(&address).unwrap().step, Step::Filling);
                assert!(browser.may_submit[&address].load(Ordering::SeqCst));
            });
            let (_, logged) = settled(cx, &browser, &address);
            assert!(
                !logged.iter().any(|(kind, _)| *kind == ActivityKind::Submitted),
                "{logged:?}"
            );
        }
    }

    /// Opening an unloaded form fills it again in its own tab. Handing it back does too, and
    /// Maverick may submit it only when the user never had it in front.
    #[gpui_kit::test]
    fn an_unloaded_form_is_filled_again_before_anything_is_submitted(cx: &mut gpui_kit::TestAppContext) {
        cx.executor().allow_parking();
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
                note: None,
                end: apply::End::Page,
            };
            let (browser, address, _runtime) = waiting_browser(cx, Some(filled));
            browser.update(cx, |browser, cx| {
                browser.answers_file = Some(answers.clone());
                let mut tab = browser.queue.get(&address).unwrap().tab.clone().unwrap();
                tab.tab.unloaded = Some(unloaded);
                browser.set_state(
                    BrowserState::Connected {
                        tabs: vec![tab.clone()],
                    },
                    cx,
                );
                assert!(!browser.queue.get(&address).unwrap().step.is_running());
                if handed_back {
                    browser.finish(&address, cx);
                } else {
                    tab.tab.unloaded = None;
                    browser.set_state(BrowserState::Connected { tabs: vec![tab] }, cx);
                }
                // A press of Submit on the blank page would show as Submitting.
                assert_eq!(browser.queue.get(&address).unwrap().step, Step::Filling);
                assert_eq!(browser.may_submit[&address].load(Ordering::SeqCst), may_submit);
                assert!(browser.unloaded.is_empty());
            });
            // No Chrome is connected here, so the form stays with the user.
            let (step, _) = settled(cx, &browser, &address);
            assert!(matches!(step, Step::NeedsYou(_)), "{step:?}");
        }
    }

    /// A form Maverick stopped short of, handed back, is filled from the tab. A fill that fails
    /// leaves it with the user, not in Errors, since its tab is still open.
    #[gpui_kit::test]
    fn a_form_maverick_stopped_short_of_is_filled_again_when_handed_back(cx: &mut gpui_kit::TestAppContext) {
        cx.executor().allow_parking();
        let (browser, address, _runtime) = waiting_browser(cx, None);
        browser.update(cx, |browser, cx| browser.finish(&address, cx));
        let (step, logged) = settled(cx, &browser, &address);
        assert!(matches!(step, Step::NeedsYou(_)), "{step:?}");
        assert_eq!(logged.first().map(|(kind, _)| *kind), Some(ActivityKind::Decided));
        assert!(
            !logged.iter().any(|(kind, _)| *kind == ActivityKind::Submitted),
            "{logged:?}"
        );
    }

    /// A Workday tab opened by the queue and handed back after stopping on a page or sign-in wall
    /// is recognized as the posting's form and attached to, even when the stored tab URL was empty.
    #[gpui_kit::test]
    fn a_workday_form_handed_back_attaches_to_its_tab(cx: &mut gpui_kit::TestAppContext) {
        cx.executor().allow_parking();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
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
        runtime.spawn(bridge.clone().serve(listener));
        // Fake Chrome answers Browser::new's ping, then tabs.activate, then fails debugger.attach
        // so we can see that fill_form recognized the Workday tab and got past System::of(on).
        let chrome = fake_chrome(
            &socket,
            vec![
                json!({ "kind": "result", "value": null }),
                json!({ "kind": "result", "value": null }),
                json!({ "kind": "error", "message": "stopped at attach" }),
            ],
        );
        while bridge.connections().is_empty() {
            std::thread::sleep(Duration::from_millis(2));
        }
        let connection = bridge.connections()[0];
        let background = runtime.handle().clone();
        let address = "https://example-co.wd5.myworkdayjobs.com/careers/job/backend-engineer_r-1042".to_owned();
        let browser = cx.update(|cx| {
            use gpui_kit::AppContext as _;
            cx.new(|cx| Browser::new(bridge, background, Err("none".into()), Some(answers), None, cx))
        });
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
            note: None,
            end: apply::End::Stopped("Workday did not take My Experience.".into()),
        };
        browser.update(cx, |browser, _| {
            browser.queue.adopt(queue::Run {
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
        });
        browser.update(cx, |browser, cx| browser.finish(&address, cx));
        let (step, logged) = settled(cx, &browser, &address);
        let asked = chrome.join().unwrap();
        let methods: Vec<&str> = asked
            .iter()
            .filter_map(|req| req["method"].as_str())
            .filter(|method| *method != "ping")
            .collect();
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
        let missing = maverick_core::providers::find_command("pdftotext").is_none();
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

    #[gpui_kit::test]
    fn a_resume_picked_after_a_failed_try_is_the_one_sent(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::AppContext as _;

        if no_pdftotext() {
            return;
        }
        cx.executor().allow_parking();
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

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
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
        let background = runtime.handle().clone();
        let browser = cx.update(|cx| {
            cx.new(|cx| {
                let mut browser = Browser::new(
                    bridge.clone(),
                    background,
                    Err("none".into()),
                    Some(answers),
                    Some(database.clone()),
                    cx,
                );
                browser.asks_if_closed = false;
                browser
            })
        });
        let address = "https://jobs.ashbyhq.com/example-co/0f3b8231-3a32-478a-b994-3441f4bb9401";
        let approve = |cx: &mut gpui_kit::TestAppContext| {
            browser.update(cx, |browser, cx| {
                browser.enqueue("Engineer at Example Co".into(), address.into(), "Example Co", cx);
            });
        };
        approve(cx);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            let step = browser.read_with(cx, |browser, _| browser.queue().runs()[0].step.clone());
            if matches!(&step, Step::Failed(_, why) if why.contains("did not load")) {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "the first try fails: {step:?}");
            std::thread::sleep(Duration::from_millis(2));
        }

        // What a click on the second resume in the posting's pane saves.
        let picked = store
            .resumes()
            .unwrap()
            .into_iter()
            .find(|resume| resume.path == second)
            .unwrap();
        store.pick_resume(address, Some(picked.id)).unwrap();
        assert_eq!(
            maverick_core::resumes::file_for(&database, address, &first).unwrap(),
            second
        );
        approve(cx);
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while uploaded.lock().unwrap().is_none() {
            cx.run_until_parked();
            let step = browser.read_with(cx, |browser, _| browser.queue().runs()[0].step.clone());
            assert!(std::time::Instant::now() < deadline, "the second try uploads: {step:?}");
            std::thread::sleep(Duration::from_millis(2));
        }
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
            let answers = maverick_core::resumes::with_resume(own.clone(), chosen.to_owned()).unwrap();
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
