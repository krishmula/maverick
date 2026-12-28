//! What the window knows about the browser and the apply queue. Views observe this and call its
//! methods. The work itself runs in `maverick_core::runner`, off the main thread.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{Context, Task};
use maverick_core::auto::Scope;
use maverick_core::bridge::{Bridge, BrowserState, Command as ChromeCommand, ConnectionId, Tab};
use maverick_core::jobs::{Activity, ActivityKind};
use maverick_core::queue::Queue;
use maverick_core::runner::{self, Applied, Command, Runner, Snapshot};
use tokio::runtime::Handle;

#[derive(Clone, Debug, PartialEq)]
pub enum Latency {
    Measuring,
    Measured(Duration),
    Failed(String),
}

pub struct Browser {
    bridge: Arc<Bridge>,
    background: Handle,
    extension_dir: Result<PathBuf, String>,
    answers_file: Option<PathBuf>,
    database: Option<PathBuf>,
    runner: Runner,
    /// Where the runner stands, with what the user just did already in it, so a view that
    /// changes the queue and reads it back sees the change.
    shown: Arc<Snapshot>,
    /// The connections the last latency measurement covered.
    measured: Vec<ConnectionId>,
    measures: u64,
    extension_is_outdated: bool,
    pub idle_minutes: usize,
    state: BrowserState,
    latency: Latency,
    failure: Option<String>,
    /// The postings whose tab the user asked for, in order.
    #[cfg(test)]
    pub taken_to: Vec<String>,
    _watches: [Task<()>; 2],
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
        let watch_chrome = cx.spawn(async move |this, cx| {
            while states.changed().await.is_ok() {
                let state = states.borrow_and_update().clone();
                if this.update(cx, |this, cx| this.set_state(state, cx)).is_err() {
                    break;
                }
            }
        });
        let runner = Runner::start(
            bridge.clone(),
            background.clone(),
            answers_file.clone(),
            database.clone(),
        );
        let mut snapshots = runner.subscribe();
        let shown = snapshots.borrow_and_update().clone();
        let watch_runner = cx.spawn(async move |this, cx| {
            while snapshots.changed().await.is_ok() {
                if this.update(cx, |this, cx| this.follow_runner(cx)).is_err() {
                    return;
                }
            }
            this.update(cx, |this, cx| {
                this.failure = Some("Maverick stopped applying. Quit it and open it again.".into());
                cx.notify();
            })
            .ok();
        });
        let mut browser = Self {
            state: bridge.state(),
            bridge,
            background,
            extension_dir,
            answers_file,
            idle_minutes: runner::saved_idle_minutes(database.as_deref()),
            database,
            runner,
            shown,
            measured: Vec::new(),
            measures: 0,
            extension_is_outdated: false,
            latency: Latency::Measuring,
            failure: None,
            #[cfg(test)]
            taken_to: Vec::new(),
            _watches: [watch_chrome, watch_runner],
        };
        if browser.is_connected() {
            browser.extension_is_outdated = browser.bridge.extension_is_outdated();
            browser.measured = browser.bridge.connections();
            browser.measure(cx);
        }
        browser
    }

    fn follow_runner(&mut self, cx: &mut Context<Self>) {
        if let Some(shown) = self.runner.snapshot() {
            self.shown = shown;
            cx.notify();
        }
    }

    /// Sends `command`, and shows its effect at once where `echo` makes it.
    fn change(&mut self, command: Command, echo: impl FnOnce(&mut Snapshot), cx: &mut Context<Self>) {
        self.runner.send(command);
        echo(Arc::make_mut(&mut self.shown));
        cx.notify();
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
        let command = ChromeCommand::ActivateTab {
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

    /// The applications submitted since Maverick started, oldest first.
    pub fn applied(&self) -> &[Applied] {
        &self.shown.applied
    }

    /// The activity log, the newest first.
    pub fn activity(&self) -> &[Activity] {
        &self.shown.activity
    }

    /// The approved postings and where each one is.
    pub fn queue(&self) -> &Queue {
        &self.shown.queue
    }

    /// Adds an entry to the activity log and keeps it in the local database.
    pub fn log(&mut self, entry: Activity, cx: &mut Context<Self>) {
        self.change(Command::Log(entry.clone()), |shown| shown.log(entry), cx);
    }

    /// Records an application the user marks submitted, such as on a site Maverick cannot fill.
    pub fn mark_submitted(&mut self, title: String, address: String) {
        self.runner.send(Command::MarkSubmitted { title, address });
    }

    pub fn enqueue(&mut self, title: String, address: String, company: &str, cx: &mut Context<Self>) {
        let command = Command::Enqueue {
            title: title.clone(),
            address: address.clone(),
            auto_company: runner::authorized(self.database.as_deref(), &address, company),
        };
        self.change(command, |shown| shown.queue.add(title, address), cx);
    }

    /// Narrows permissions for queued and active forms, leaving explicit handbacks alone.
    pub fn restrict_auto_apply(&mut self, scope: Option<&Scope>) {
        self.runner.send(Command::Restrict(scope.cloned()));
    }

    /// Takes a posting out of the queue if it has not started.
    pub fn withdraw(&mut self, address: &str, cx: &mut Context<Self>) {
        self.change(
            Command::Withdraw(address.to_owned()),
            |shown| shown.queue.withdraw(address),
            cx,
        );
    }

    pub fn skip_application(&mut self, address: &str, cx: &mut Context<Self>) {
        self.change(Command::Skip(address.to_owned()), |shown| shown.queue.skip(address), cx);
    }

    /// Sets how many tabs may be open at once, and starts what now fits.
    pub fn set_open_tabs(&mut self, open_tabs: usize, cx: &mut Context<Self>) {
        self.change(
            Command::SetOpenTabs(open_tabs),
            |shown| shown.queue.set_open_tabs(open_tabs),
            cx,
        );
    }

    /// How many forms fill at once.
    pub fn set_parallel(&mut self, parallel: usize, cx: &mut Context<Self>) {
        self.change(
            Command::SetParallel(parallel),
            |shown| shown.queue.set_parallel(parallel),
            cx,
        );
    }

    pub fn set_idle_minutes(&mut self, minutes: usize, cx: &mut Context<Self>) {
        cx.notify();
        if let Some(database) = &self.database
            && let Err(error) = runner::save_idle_minutes(database, minutes)
        {
            self.failure = Some(error.to_string());
            return;
        }
        self.idle_minutes = minutes;
        self.runner.send(Command::SetIdleMinutes(minutes));
    }

    /// Brings a queued posting's tab forward, or opens its form again when the tab is gone.
    pub fn show_run(&mut self, address: &str, cx: &mut Context<Self>) {
        #[cfg(test)]
        self.taken_to.push(address.to_owned());
        let Some(run) = self.queue().get(address) else { return };
        match run.tab.clone() {
            Some(tab) => self.activate(&tab, cx),
            None => self.runner.send(Command::Reopen(address.to_owned())),
        }
    }

    /// Puts the saved answers back into the open tab of a posting.
    pub fn restore_tab(&mut self, address: &str) {
        self.runner.send(Command::Restore(address.to_owned()));
    }

    /// Hands a form that waits on the user back to Maverick, once the user did what it needed.
    pub fn finish(&mut self, address: &str) {
        self.runner.send(Command::Finish(address.to_owned()));
    }

    /// Takes the user's answer to the question a form waits for.
    pub fn answer(&mut self, address: String, question: String, typed: String) {
        self.runner.send(Command::Answer {
            address,
            question,
            typed,
        });
    }

    /// How many more postings Maverick could start on right away. None while Chrome is away.
    pub fn room(&self) -> usize {
        if self.is_connected() { self.queue().room() } else { 0 }
    }

    /// The addresses of postings anyone, Auto-apply included, has decided before.
    pub fn decided_before(&self) -> HashSet<&str> {
        self.activity()
            .iter()
            .filter(|entry| entry.kind == ActivityKind::Decided)
            .map(|entry| entry.address.as_str())
            .collect()
    }

    /// Whether the runner handled every command. Until then, a snapshot is still on its way.
    #[cfg(test)]
    pub fn is_caught_up(&self) -> bool {
        self.runner.snapshot().is_some()
    }

    /// Shows a run at `step`, as if the runner said so. The runner has to be caught up.
    #[cfg(test)]
    pub fn set_run_step(&mut self, index: usize, step: maverick_core::queue::Step, cx: &mut Context<Self>) {
        let queue = &mut Arc::make_mut(&mut self.shown).queue;
        let address = queue.runs()[index].address.clone();
        queue.get_mut(&address).unwrap().step = step;
        cx.notify();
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
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{AppContext as _, Entity, TestAppContext};
    use maverick_core::queue::Step;

    use super::*;

    const FIRST: &str = "https://jobs.lever.co/example/1";
    const SECOND: &str = "https://jobs.lever.co/example/2";

    /// A browser whose runner moves only while the test drives the runtime.
    fn paused_browser(cx: &mut TestAppContext) -> (Entity<Browser>, tokio::runtime::Runtime) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let background = runtime.handle().clone();
        let browser =
            cx.update(|cx| cx.new(|cx| Browser::new(Bridge::new(), background, Err("none".into()), None, None, cx)));
        (browser, runtime)
    }

    fn let_the_runner_catch_up(browser: &Entity<Browser>, runtime: &tokio::runtime::Runtime, cx: &mut TestAppContext) {
        runtime.block_on(async {
            for _ in 0..100 {
                if browser.read_with(cx, |browser, _| browser.is_caught_up()) {
                    return;
                }
                tokio::task::yield_now().await;
            }
            panic!("the runner handles every command");
        });
    }

    /// The Jobs tab reads the queue right after it changes it. A retried posting still shown as
    /// failed would go back to Errors.
    #[gpui_kit::test]
    fn a_change_shows_at_once_and_an_older_snapshot_does_not_take_it_back(cx: &mut TestAppContext) {
        let (browser, runtime) = paused_browser(cx);
        let queued = |cx: &mut TestAppContext| -> Vec<String> {
            browser.read_with(cx, |browser, _| {
                browser.queue().runs().iter().map(|run| run.address.clone()).collect()
            })
        };
        let enqueue = |address: &str, cx: &mut TestAppContext| {
            browser.update(cx, |browser, cx| {
                browser.enqueue("Engineer at Example Co".into(), address.into(), "Example Co", cx)
            });
        };
        enqueue(FIRST, cx);
        assert_eq!(queued(cx), [FIRST]);

        let_the_runner_catch_up(&browser, &runtime, cx);
        // The snapshot on its way knows the first posting alone.
        enqueue(SECOND, cx);
        cx.run_until_parked();
        assert_eq!(queued(cx), [FIRST, SECOND]);

        browser.update(cx, |browser, cx| {
            browser.set_run_step(
                0,
                Step::Failed(maverick_core::jobs::Failure::Failed, "offline".into()),
                cx,
            )
        });
        enqueue(FIRST, cx);
        browser.read_with(cx, |browser, _| {
            assert_eq!(browser.queue().get(FIRST).unwrap().step, Step::Queued);
        });

        browser.update(cx, |browser, cx| browser.withdraw(SECOND, cx));
        assert_eq!(queued(cx), [FIRST]);
        let_the_runner_catch_up(&browser, &runtime, cx);
        cx.run_until_parked();
        assert_eq!(queued(cx), [FIRST]);
    }

    #[gpui_kit::test]
    fn the_window_says_so_when_the_runner_stops(cx: &mut TestAppContext) {
        let (browser, runtime) = paused_browser(cx);
        drop(runtime);
        cx.run_until_parked();
        let failure = browser.read_with(cx, |browser, _| browser.failure().map(str::to_owned));
        assert_eq!(
            failure.as_deref(),
            Some("Maverick stopped applying. Quit it and open it again.")
        );
    }
}
