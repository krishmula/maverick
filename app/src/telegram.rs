//! The Telegram bot: postings arrive on the user's phone with Approve, Queue and Skip, and a tap
//! there does what the same button does in the Jobs tab.
//!
//! A tap goes through the board's own decide path, so approving from the phone logs the decision,
//! clears an error and starts the apply, exactly as a click in the window does. Each message then
//! follows its posting: Maverick edits it as the posting is queued, filled, applied or fails.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::process::{Child, Command as Process, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::{
    AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, Styled as _, Subscription, Task, Window,
    div, px,
};
use maverick_core::credentials::Password;
use maverick_core::jobs::{Decision, Stage};
use maverick_core::platform::address_of;
use maverick_core::store::Store;
use maverick_core::telegram::{self, Bot, Command, Message, Pairing, PostingCard, PostingState, Said, Sent, Update};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use crate::board::{Board, Entry, is_apply_ready};
use crate::browser::Browser;
use crate::connections::{heading, status_line};
use crate::queue::Step;
use crate::ui::{self, Palette, Signal};

/// The most postings one pass, or one `/more`, sends.
pub const PER_SEND: usize = 10;
/// The wait after a failed request for taps, so a Mac without a network does not spin.
const RETRY: Duration = Duration::from_secs(15);

/// Where the bot stands, for Connections.
#[derive(Clone, Debug, PartialEq)]
pub enum Link {
    Reading,
    /// No token is stored.
    Off,
    Failed(String),
    /// The token works and no chat is paired yet.
    Pairing {
        bot: String,
    },
    Paired {
        bot: String,
    },
}

/// A message sent about one posting.
struct Tracked {
    /// The posting's store id, which the message's buttons carry.
    id: i64,
    sent: Sent,
    /// What the message said last, so it can still be marked applied once the posting leaves the board.
    card: Option<PostingCard>,
}

/// One connection to a chat. Work started for it stops, and its results are dropped, once the
/// user disconnects.
#[derive(Clone)]
struct Connection {
    now: Arc<AtomicU64>,
    mine: u64,
}

impl Connection {
    fn live(&self) -> bool {
        self.now.load(Ordering::Relaxed) == self.mine
    }
}

pub struct Remote {
    board: Entity<Board>,
    browser: Entity<Browser>,
    background: Handle,
    database: Option<PathBuf>,
    /// Where the bot's requests go. `None` is Telegram itself.
    api: Option<String>,
    token: Entity<InputState>,
    link: Link,
    /// A request that failed, such as one made while the Mac was offline.
    problem: Option<String>,
    bot: Option<Bot>,
    pairing: Option<Pairing>,
    /// Whether the store holds the pairing. Postings wait for it, so saving it does not delete their messages.
    pair_saved: bool,
    /// Counts the disconnects, which tells work for an earlier connection apart.
    connections: Arc<AtomicU64>,
    /// The code `/start` must carry while no chat is paired.
    code: String,
    /// The last update handled.
    after: i64,
    /// The messages sent about postings, by posting link.
    tracked: HashMap<String, Tracked>,
    /// Postings being sent now, so a second send does not send them again.
    sending: HashSet<String>,
    /// Where each run in the apply queue was last seen, so each new step is told once.
    steps: HashMap<String, Step>,
    /// Whether edits are on their way. One pass runs at a time, so a message's edits land in order.
    editing: bool,
    /// The notices Telegram has not accepted yet, the oldest first, each with the message it replies to.
    notices: VecDeque<(String, Option<i64>)>,
    /// Whether a notice is on its way.
    telling: bool,
    /// `caffeinate`, which keeps the Mac from sleeping while the bot is paired.
    awake: Option<Child>,
    _poll: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Remote {
    pub fn new(board: Entity<Board>, browser: Entity<Browser>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let background = browser.read(cx).background();
        let database = browser.read(cx).database();
        let token = cx.new(|cx| InputState::new(window, cx).placeholder("Paste the token from @BotFather"));
        let steps = browser
            .read(cx)
            .queue()
            .runs()
            .iter()
            .map(|run| (run.address.clone(), run.step.clone()))
            .collect();
        let _subscriptions = vec![
            cx.subscribe_in(&token, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.connect_typed(window, cx);
                }
            }),
            cx.observe(&board, |this, _, cx| this.follow(cx)),
            cx.observe(&browser, |this, _, cx| {
                this.tell_steps(cx);
                this.follow(cx);
            }),
        ];
        Self {
            board,
            browser,
            background,
            database,
            api: None,
            token,
            link: Link::Reading,
            problem: None,
            bot: None,
            pairing: None,
            pair_saved: false,
            connections: Arc::default(),
            code: telegram::pairing_code(),
            after: 0,
            tracked: HashMap::new(),
            sending: HashSet::new(),
            steps,
            editing: false,
            notices: VecDeque::new(),
            telling: false,
            awake: None,
            _poll: None,
            _subscriptions,
        }
    }

    /// Connects with the token in the Keychain, when there is one.
    pub fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let stored = self.background.spawn(telegram::stored_token());
        cx.spawn_in(window, async move |this, cx| {
            let stored = stored.await.map_err(|error| error.to_string()).and_then(|token| token);
            this.update_in(cx, |this, window, cx| match stored {
                Ok(Some(token)) => this.connect(token, false, window, cx),
                Ok(None) => this.set_link(Link::Off, cx),
                Err(error) => this.set_link(Link::Failed(error), cx),
            })
            .ok();
        })
        .detach();
    }

    fn connect_typed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let token = self.token.read(cx).value().trim().to_owned();
        if token.is_empty() {
            return;
        }
        self.token.update(cx, |input, cx| input.set_value("", window, cx));
        self.connect(Password::new(token), true, window, cx);
    }

    /// Checks the token with Telegram, keeps it when `save`, and starts listening for taps.
    fn connect(&mut self, token: Password, save: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.link = Link::Reading;
        cx.notify();
        let database = self.database.clone();
        let api = self.api.clone();
        let checked = self.background.spawn(async move {
            let bot = match api {
                Some(api) => Bot::at(token.clone(), api),
                None => Bot::new(token.clone()),
            };
            let name = bot.name().await?;
            if save {
                // A token Telegram refuses is not worth keeping.
                telegram::save_token(&token).await?;
            }
            let (pairing, tracked) = tokio::task::spawn_blocking(move || load(database))
                .await
                .map_err(|error| error.to_string())??;
            Ok::<_, String>((bot, name, pairing, tracked))
        });
        cx.spawn_in(window, async move |this, cx| {
            let checked = checked.await.map_err(|error| error.to_string()).and_then(|done| done);
            this.update_in(cx, |this, window, cx| match checked {
                Ok((bot, name, pairing, tracked)) => {
                    this.bot = Some(bot);
                    this.pairing = pairing;
                    this.pair_saved = pairing.is_some();
                    this.after = pairing.map_or(0, |pairing| pairing.last_update);
                    this.tracked = tracked;
                    this.problem = None;
                    this.link = match pairing {
                        Some(_) => Link::Paired { bot: name },
                        None => Link::Pairing { bot: name },
                    };
                    this.poll(window, cx);
                    if pairing.is_some() {
                        this.keep_awake();
                        this.send_new(PER_SEND, cx);
                        this.follow(cx);
                    }
                    cx.notify();
                }
                Err(error) => this.set_link(Link::Failed(error), cx),
            })
            .ok();
        })
        .detach();
    }

    /// Forgets the token, the chat and the messages sent to it.
    fn disconnect(&mut self, cx: &mut Context<Self>) {
        self.bot = None;
        self.pairing = None;
        self.pair_saved = false;
        self._poll = None;
        self.connections.fetch_add(1, Ordering::Relaxed);
        self.tracked.clear();
        self.sending.clear();
        self.notices.clear();
        self.editing = false;
        self.telling = false;
        self.sleep_again();
        self.code = telegram::pairing_code();
        let database = self.database.clone();
        let forgot = self.background.spawn(async move {
            telegram::forget_token().await?;
            if let Some(database) = database {
                tokio::task::spawn_blocking(move || {
                    Store::open(&database)
                        .and_then(|mut store| store.unpair_telegram())
                        .map_err(|error| error.to_string())
                })
                .await
                .map_err(|error| error.to_string())??;
            }
            Ok::<_, String>(())
        });
        cx.spawn(async move |this, cx| {
            let link = match forgot.await.map_err(|error| error.to_string()).and_then(|done| done) {
                Ok(()) => Link::Off,
                Err(error) => Link::Failed(error),
            };
            this.update(cx, |this, cx| this.set_link(link, cx)).ok();
        })
        .detach();
    }

    fn connection(&self) -> Connection {
        Connection {
            now: self.connections.clone(),
            mine: self.connections.load(Ordering::Relaxed),
        }
    }

    fn set_link(&mut self, link: Link, cx: &mut Context<Self>) {
        self.link = link;
        cx.notify();
    }

    /// Asks Telegram for taps, one long request after another, until the bot goes away.
    fn poll(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let background = self.background.clone();
        self._poll = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                let Ok(Some((bot, after))) = this.update(cx, |this, _| Some((this.bot.clone()?, this.after))) else {
                    break;
                };
                let got = background
                    .spawn(async move { bot.updates(after, telegram::WAIT).await })
                    .await;
                let got = got.map_err(|error| error.to_string()).and_then(|got| got);
                let failed = got.is_err();
                let handled = this.update_in(cx, |this, window, cx| match got {
                    Ok((updates, last)) => {
                        this.problem = None;
                        for update in updates {
                            this.handle(update, window, cx);
                        }
                        this.handled(last);
                        // Telegram answered, so what an outage held back goes out now.
                        this.follow(cx);
                        this.flush_notices(cx);
                        cx.notify();
                    }
                    Err(error) => {
                        this.problem = Some(error);
                        cx.notify();
                    }
                });
                if handled.is_err() {
                    break;
                }
                if failed {
                    cx.background_executor().timer(RETRY).await;
                }
            }
        }));
    }

    fn handled(&mut self, last: i64) {
        if last <= self.after {
            return;
        }
        self.after = last;
        if self.pairing.is_some() {
            self.with_store(move |store| store.handled_telegram_update(last));
        }
    }

    fn handle(&mut self, update: Update, window: &mut Window, cx: &mut Context<Self>) {
        let callback = match &update.said {
            Said::Tap { callback, .. } => Some(callback.clone()),
            Said::Text(_) => None,
        };
        let command = Command::read(&update.said);
        let Some(pairing) = self.pairing else {
            if command == Some(Command::Start(self.code.clone())) {
                self.pair(
                    Pairing {
                        chat: update.chat,
                        last_update: update.id,
                    },
                    cx,
                );
            }
            return;
        };
        // Anyone can find the bot. Only the paired chat may use it.
        if update.chat != pairing.chat {
            return;
        }
        match command {
            Some(Command::Decide(id, decision)) => {
                let said = self.decide(id, decision, window, cx);
                if let Some(callback) = callback {
                    self.answer(callback, said);
                }
            }
            Some(Command::RunQueue) => {
                let queued = self.board.read(cx).queued(cx);
                if queued > 0 {
                    self.board.update(cx, |board, cx| board.run_queue(window, cx));
                }
                self.say(match queued {
                    0 => "The queue is empty.".to_owned(),
                    1 => "Applying to the 1 posting in the queue.".to_owned(),
                    count => format!("Applying to the {count} postings in the queue."),
                });
            }
            Some(Command::More) => {
                if self.send_new(PER_SEND, cx) == 0 {
                    self.say("Nothing else waits on a decision.".to_owned());
                }
            }
            Some(Command::Start(_)) => self.say("This chat is already paired with Maverick.".to_owned()),
            None => {
                if let Some(callback) = callback {
                    self.answer(callback, String::new());
                }
            }
        }
    }

    fn pair(&mut self, pairing: Pairing, cx: &mut Context<Self>) {
        self.pairing = Some(pairing);
        self.after = pairing.last_update;
        self.tracked.clear();
        if let Link::Pairing { bot } = &self.link {
            self.link = Link::Paired { bot: bot.clone() };
        }
        self.keep_awake();
        self.pair_saved = false;
        let saved = self.with_store(move |store| store.pair_telegram(pairing));
        let connection = self.connection();
        cx.spawn(async move |this, cx| {
            if let Some(saved) = saved {
                let _ = saved.await;
            }
            this.update(cx, |this, cx| {
                if connection.live() {
                    this.pair_saved = true;
                    this.send_new(PER_SEND, cx);
                }
            })
            .ok();
        })
        .detach();
        self.say(
            "Paired with Maverick. Postings that wait on a decision arrive here. Send /queue to apply to the \
             queue, and /more for more postings."
                .to_owned(),
        );
        cx.notify();
    }

    /// Decides the posting with store id `id`, as its button in the Jobs tab does, and says what happened.
    fn decide(&mut self, id: i64, decision: Decision, window: &mut Window, cx: &mut Context<Self>) -> String {
        let Some(link) = self
            .tracked
            .iter()
            .find(|(_, tracked)| tracked.id == id)
            .map(|(link, _)| link.clone())
        else {
            return "Maverick no longer knows this posting.".to_owned();
        };
        if self.board.read(cx).entry(&link, cx).is_none() {
            return "It is no longer in the Jobs tab.".to_owned();
        }
        self.board
            .update(cx, |board, cx| board.decide_links(&[link], decision, window, cx));
        match decision {
            Decision::Approved => "Approved. Maverick is applying.",
            Decision::Queued => "Added to the queue.",
            Decision::Skipped => "Skipped.",
        }
        .to_owned()
    }

    /// Sends up to `limit` pending postings not sent before, the best first, and says how many it sends.
    pub fn send_new(&mut self, limit: usize, cx: &mut Context<Self>) -> usize {
        let (Some(bot), Some(pairing), Some(database)) = (self.bot.clone(), self.pairing, self.database.clone()) else {
            return 0;
        };
        if !self.pair_saved {
            return 0;
        }
        let cards: Vec<(String, PostingCard)> = self
            .board
            .read(cx)
            .best(usize::MAX, None, cx)
            .into_iter()
            .filter(|entry| entry.score.is_some())
            .filter(|entry| !self.tracked.contains_key(&entry.link) && !self.sending.contains(&entry.link))
            .take(limit)
            .map(|entry| (entry.link.clone(), card(entry, 0, PostingState::Pending)))
            .collect();
        let links: Vec<String> = cards.iter().map(|(link, _)| link.clone()).collect();
        self.sending.extend(links.iter().cloned());
        let count = cards.len();
        if count == 0 {
            return 0;
        }
        let connection = self.connection();
        let live = connection.clone();
        let sent = self.background.spawn(async move {
            let mut done = Vec::new();
            for (link, mut card) in cards {
                if !live.live() {
                    break;
                }
                let (lookup, about) = (database.clone(), link.clone());
                let id = tokio::task::spawn_blocking(move || {
                    Store::open(&lookup).and_then(|store| store.posting_id(&about))
                })
                .await;
                let Ok(Ok(Some(id))) = id else {
                    continue;
                };
                card.id = id;
                let message = card.message();
                let sent = match bot.send(pairing.chat, &message, None).await {
                    Ok(message_id) => Sent {
                        about: link.clone(),
                        chat: pairing.chat,
                        message: message_id,
                        shown: message.shown(),
                    },
                    Err(error) => return (done, Some(error)),
                };
                if !live.live() {
                    break;
                }
                let record = (database.clone(), sent.clone());
                let _ = tokio::task::spawn_blocking(move || {
                    Store::open(&record.0).and_then(|mut store| store.record_telegram_posting(&record.1))
                })
                .await;
                done.push((link, card, sent));
            }
            (done, None)
        });
        cx.spawn(async move |this, cx| {
            let Ok((done, problem)) = sent.await else {
                return;
            };
            this.update(cx, |this, cx| {
                if !connection.live() {
                    return;
                }
                for link in &links {
                    this.sending.remove(link);
                }
                for (link, card, sent) in done {
                    let tracked = Tracked {
                        id: card.id,
                        sent,
                        card: Some(card),
                    };
                    this.tracked.insert(link, tracked);
                }
                if problem.is_some() {
                    this.problem = problem;
                }
                // A decision made while the messages were on their way shows now.
                this.follow(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        count
    }

    /// Edits each message whose posting changed since Telegram last took an edit of it. A message
    /// keeps what it showed until Telegram accepts the edit, so one that failed goes out again.
    fn follow(&mut self, cx: &mut Context<Self>) {
        let Some(bot) = self.bot.clone() else {
            return;
        };
        if self.pairing.is_none() || self.editing {
            return;
        }
        let mut edits = Vec::new();
        for (link, tracked) in &mut self.tracked {
            let Some(now) = current_card(link, tracked, &self.board, &self.browser, cx) else {
                continue;
            };
            let message = now.message();
            let shown = message.shown();
            tracked.card = Some(now);
            if shown != tracked.sent.shown {
                let sent = Sent {
                    shown,
                    ..tracked.sent.clone()
                };
                edits.push((link.clone(), sent, message));
            }
        }
        if edits.is_empty() {
            return;
        }
        self.editing = true;
        let database = self.database.clone();
        let connection = self.connection();
        let live = connection.clone();
        let edited = self.background.spawn(async move {
            let mut done = Vec::new();
            let mut problem = None;
            for (link, sent, message) in edits {
                if !live.live() {
                    break;
                }
                if let Err(error) = bot.edit(sent.chat, sent.message, &message).await {
                    problem = Some(error);
                    continue;
                }
                if let Some(database) = database.clone() {
                    let record = sent.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        Store::open(&database).and_then(|mut store| store.record_telegram_posting(&record))
                    })
                    .await;
                }
                done.push((link, sent.shown));
            }
            (done, problem)
        });
        cx.spawn(async move |this, cx| {
            let (done, problem) = edited
                .await
                .unwrap_or_else(|error| (Vec::new(), Some(error.to_string())));
            this.update(cx, |this, cx| {
                if !connection.live() {
                    return;
                }
                this.editing = false;
                for (link, shown) in done {
                    if let Some(tracked) = this.tracked.get_mut(&link) {
                        tracked.sent.shown = shown;
                    }
                }
                match problem {
                    Some(error) => {
                        this.problem = Some(error);
                        cx.notify();
                    }
                    // A posting that changed while these edits were on their way shows now.
                    None => this.follow(cx),
                }
            })
            .ok();
        })
        .detach();
    }

    /// Sends a message for each run that reached a step the user acts on, the same ones macOS shows
    /// a notification for. Editing a message makes no sound on the phone; a new one does.
    fn tell_steps(&mut self, cx: &mut Context<Self>) {
        let mut notices = Vec::new();
        for run in self.browser.read(cx).queue().runs() {
            if self.steps.get(&run.address) == Some(&run.step) {
                continue;
            }
            self.steps.insert(run.address.clone(), run.step.clone());
            if self.pairing.is_none() {
                continue;
            }
            if let Some(notice) = crate::notify::fill_ended(&run.title, &run.step) {
                let reply_to = self
                    .tracked
                    .values()
                    .find(|tracked| tracked.card.as_ref().is_some_and(|card| card.address == run.address))
                    .map(|tracked| tracked.sent.message);
                notices.push((format!("{}\n{}", notice.title, notice.body), reply_to));
            }
        }
        self.notices.extend(notices);
        self.flush_notices(cx);
    }

    /// Sends the notices that wait, one at a time. One that Telegram does not take stays first in line.
    fn flush_notices(&mut self, cx: &mut Context<Self>) {
        let (Some(bot), Some(pairing)) = (self.bot.clone(), self.pairing) else {
            return;
        };
        if self.telling {
            return;
        }
        let Some((text, reply_to)) = self.notices.front().cloned() else {
            return;
        };
        self.telling = true;
        let message = Message {
            text,
            buttons: Vec::new(),
        };
        let connection = self.connection();
        let sent = self
            .background
            .spawn(async move { bot.send(pairing.chat, &message, reply_to).await });
        cx.spawn(async move |this, cx| {
            let sent = sent.await.map_err(|error| error.to_string()).and_then(|sent| sent);
            this.update(cx, |this, cx| {
                if !connection.live() {
                    return;
                }
                this.telling = false;
                match sent {
                    Ok(_) => {
                        this.notices.pop_front();
                        this.flush_notices(cx);
                    }
                    Err(error) => {
                        this.problem = Some(error);
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn say(&self, text: String) {
        self.send_text(text, None);
    }

    fn send_text(&self, text: String, reply_to: Option<i64>) {
        let (Some(bot), Some(pairing)) = (self.bot.clone(), self.pairing) else {
            return;
        };
        let message = Message {
            text,
            buttons: Vec::new(),
        };
        self.background.spawn(async move {
            if let Err(error) = bot.send(pairing.chat, &message, reply_to).await {
                eprintln!("maverick: could not send a Telegram message: {error}");
            }
        });
    }

    fn answer(&self, callback: String, text: String) {
        let Some(bot) = self.bot.clone() else {
            return;
        };
        self.background.spawn(async move {
            if let Err(error) = bot.answer(&callback, &text).await {
                eprintln!("maverick: could not answer a Telegram tap: {error}");
            }
        });
    }

    fn with_store(
        &self,
        work: impl FnOnce(&mut Store) -> Result<(), maverick_core::store::StoreError> + Send + 'static,
    ) -> Option<JoinHandle<()>> {
        let database = self.database.clone()?;
        Some(self.background.spawn_blocking(move || {
            if let Err(error) = Store::open(&database).and_then(|mut store| work(&mut store)) {
                eprintln!("maverick: could not save the Telegram state: {error}");
            }
        }))
    }

    /// Keeps the Mac from going to sleep on its own while Maverick runs, so a tap from the phone
    /// is acted on right away. Closing the lid still puts it to sleep.
    fn keep_awake(&mut self) {
        if self.awake.is_some() || cfg!(test) {
            return;
        }
        self.awake = Process::new("/usr/bin/caffeinate")
            .args(["-i", "-w", &std::process::id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| eprintln!("maverick: could not keep the Mac awake: {error}"))
            .ok();
    }

    fn sleep_again(&mut self) {
        if let Some(mut awake) = self.awake.take() {
            let _ = awake.kill();
            let _ = awake.wait();
        }
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.sleep_again();
    }
}

fn card(entry: &Entry, id: i64, state: PostingState) -> PostingCard {
    PostingCard {
        id,
        title: entry.title.clone(),
        company: entry.company.clone(),
        location: entry.location.clone(),
        score: entry.score,
        apply_ready: entry.apply_ready,
        address: entry.address.clone(),
        state,
    }
}

/// What the message about the posting at `link` should say now, or `None` to leave it as it is.
fn current_card(
    link: &str,
    tracked: &Tracked,
    board: &Entity<Board>,
    browser: &Entity<Browser>,
    cx: &Context<Remote>,
) -> Option<PostingCard> {
    let board = board.read(cx);
    let browser = browser.read(cx);
    let Some(entry) = board.entry(link, cx) else {
        // An application that went through takes its posting off the board.
        let last = tracked.card.clone()?;
        let applied =
            last.state == PostingState::Applied || browser.applied().iter().any(|sent| sent.address == last.address);
        return applied.then_some(PostingCard {
            state: PostingState::Applied,
            ..last
        });
    };
    let run = browser.queue().get(&entry.address).map(|run| &run.step);
    let state = match entry.decision {
        None => PostingState::Pending,
        Some(Decision::Queued) => PostingState::Queued,
        Some(Decision::Skipped) => PostingState::Skipped,
        Some(Decision::Approved) => match (run, board.failure(link, cx)) {
            (Some(Step::Failed(_, why)), _) => PostingState::Error(why.clone()),
            (Some(Step::Applied), _) => PostingState::Applied,
            (Some(step), _) => PostingState::Approved(step_status(step)),
            (None, Some((_, why))) => PostingState::Error(why.clone()),
            (None, None) => PostingState::Approved("Waiting to start.".to_owned()),
        },
    };
    Some(card(entry, tracked.id, state))
}

/// One sentence on where an approved posting's run is.
fn step_status(step: &Step) -> String {
    match step {
        Step::Queued => "Waiting for a free slot.".to_owned(),
        Step::Opening => "Opening the form.".to_owned(),
        Step::Filling => "Filling the form.".to_owned(),
        Step::Submitting => "Maverick pressed Submit.".to_owned(),
        Step::NeedsYou(why) => format!("Needs you on your Mac: {why}"),
        Step::Ready => "Ready for your Submit on your Mac.".to_owned(),
        Step::Applied => "Applied.".to_owned(),
        Step::Failed(_, why) => why.clone(),
    }
}

/// The paired chat and the messages already sent, with each posting's store id.
fn load(database: Option<PathBuf>) -> Result<(Option<Pairing>, HashMap<String, Tracked>), String> {
    let Some(database) = database else {
        return Ok((None, HashMap::new()));
    };
    let store = Store::open(&database).map_err(|error| error.to_string())?;
    let pairing = store.telegram_pairing().map_err(|error| error.to_string())?;
    let mut tracked = HashMap::new();
    let postings = store.postings().map_err(|error| error.to_string())?;
    for sent in store.telegram_postings().map_err(|error| error.to_string())? {
        if let Some(id) = store.posting_id(&sent.about).map_err(|error| error.to_string())? {
            // An applied posting is off the board, so its message can only catch up from this card.
            let card = postings
                .iter()
                .find(|posting| posting.link == sent.about && posting.stage == Stage::Applied)
                .map(|posting| PostingCard {
                    id,
                    title: posting.title.clone(),
                    company: posting.company.clone(),
                    location: posting.location.clone(),
                    score: posting.score,
                    apply_ready: posting.notes.as_deref().is_some_and(is_apply_ready),
                    address: address_of(posting),
                    state: PostingState::Applied,
                });
            tracked.insert(sent.about.clone(), Tracked { id, sent, card });
        }
    }
    Ok((pairing, tracked))
}

impl Render for Remote {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Palette::of(cx);
        let (status, signal) = match &self.link {
            Link::Reading => ("reading".to_owned(), Signal::Model),
            Link::Off => ("not connected".to_owned(), Signal::Yours),
            Link::Failed(_) => ("could not connect".to_owned(), Signal::Failed),
            Link::Pairing { .. } => ("waiting for /start".to_owned(), Signal::Yours),
            Link::Paired { bot } => (format!("connected · @{bot}"), Signal::Done),
        };
        let mut section = v_flex().gap(px(10.)).child(
            h_flex()
                .justify_between()
                .child(heading("telegram-heading", "Telegram".to_owned(), palette.muted))
                .child(status_line("telegram-status", &status, palette.signal(signal))),
        );
        let disconnect = |cx: &mut Context<Self>| {
            h_flex().pt(px(4.)).child(
                ui::button(
                    "forget-telegram",
                    "Disconnect Telegram",
                    ui::quiet_face("disconnect", &palette),
                )
                .on_click(cx.listener(|this, _, _, cx| this.disconnect(cx))),
            )
        };
        match &self.link {
            Link::Reading => {}
            Link::Off | Link::Failed(_) => {
                if let Link::Failed(error) = &self.link {
                    section = section.child(ui::serif(error.clone()).text_color(palette.signal(Signal::Failed)));
                }
                section = section
                    .child(
                        ui::serif(
                            "Decide postings from your phone. In Telegram, message @BotFather, send /newbot, and \
                             paste the token it gives you here.",
                        )
                        .text_color(palette.muted)
                        .max_w(px(620.)),
                    )
                    .child(
                        h_flex()
                            .gap(px(10.))
                            .child(
                                div()
                                    .flex_1()
                                    .max_w(px(420.))
                                    .child(Input::new(&self.token).id("telegram-token").mask_toggle()),
                            )
                            .child(
                                ui::button(
                                    "connect-telegram",
                                    "Connect Telegram",
                                    ui::primary_face("connect", Some("enter"), &palette),
                                )
                                .on_click(cx.listener(|this, _, window, cx| this.connect_typed(window, cx))),
                            ),
                    );
            }
            Link::Pairing { bot } => {
                section = section
                    .child(
                        ui::serif(format!("In Telegram, open @{bot} and send this message:")).text_color(palette.muted),
                    )
                    .child(ui::serif(format!("/start {}", self.code)).text_color(palette.ink))
                    .child(disconnect(cx));
            }
            Link::Paired { .. } => {
                section = section
                    .child(
                        ui::serif(
                            "Postings that wait on a decision arrive in the chat with Approve, Queue and Skip, and \
                             each message follows its posting. Send /queue to apply to the queue, and /more for \
                             more postings. While Maverick is open, your Mac does not go to sleep on its own.",
                        )
                        .text_color(palette.muted)
                        .max_w(px(620.)),
                    )
                    .child(disconnect(cx));
            }
        }
        section.children(
            self.problem
                .clone()
                .map(|problem| ui::caps(problem).text_color(palette.signal(Signal::Failed))),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use gpui_kit::{Bounds, TestAppContext, WindowBounds, WindowOptions, size};
    use maverick_core::telegram::Button;
    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use super::*;
    use crate::board::BoardData;
    use crate::board::tests::{READY_ASHBY, sample};
    use crate::outreach::OutreachView;

    /// A stand-in for Telegram: it answers each method, hands out the updates a test scripts,
    /// and keeps every request it got.
    #[derive(Clone, Default)]
    struct FakeTelegram {
        updates: Arc<Mutex<VecDeque<Value>>>,
        got: Arc<Mutex<Vec<(String, Value)>>>,
        /// The methods it refuses, as Telegram does during an outage.
        down: Arc<Mutex<HashSet<&'static str>>>,
    }

    impl FakeTelegram {
        async fn serve(self, listener: TcpListener) {
            let mut next_message = 100;
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut read = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head, body) = loop {
                    let n = socket.read(&mut chunk).await.unwrap();
                    read.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&read).to_string();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let length = head
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(str::to_owned)
                        })
                        .map_or(0, |n| n.trim().parse::<usize>().unwrap());
                    if body.len() >= length {
                        break (head.to_owned(), body[..length].to_owned());
                    }
                    if head.to_ascii_lowercase().contains("expect: 100-continue") && body.is_empty() {
                        socket.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await.unwrap();
                    }
                };
                let method = head
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .rsplit('/')
                    .next()
                    .unwrap()
                    .to_owned();
                let body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let result = match method.as_str() {
                    "getMe" => json!({"username": "maverick_test_bot"}),
                    "getUpdates" => {
                        let next = self.updates.lock().unwrap().pop_front();
                        if next.is_none() {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                        json!(next.into_iter().collect::<Vec<_>>())
                    }
                    "sendMessage" => {
                        next_message += 1;
                        json!({"message_id": next_message})
                    }
                    _ => json!(true),
                };
                let reply = match self.down.lock().unwrap().contains(method.as_str()) {
                    true => json!({"ok": false, "description": "Telegram is down"}),
                    false => json!({"ok": true, "result": result}),
                }
                .to_string();
                self.got.lock().unwrap().push((method, body));
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        }

        fn tell(&self, update: Value) {
            self.updates.lock().unwrap().push_back(update);
        }

        fn got(&self, method: &str) -> Vec<Value> {
            let got = self.got.lock().unwrap();
            got.iter()
                .filter(|(name, _)| name == method)
                .map(|(_, body)| body.clone())
                .collect()
        }
    }

    fn wait(cx: &mut TestAppContext, what: &str, reached: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !reached() {
            assert!(Instant::now() < deadline, "timed out waiting until {what}");
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The tap data on the button labelled `label` under the message about `title`.
    fn tap_on(sent: &[Value], title: &str, label: &str) -> String {
        let message = sent
            .iter()
            .find(|body| body["text"].as_str().is_some_and(|text| text.starts_with(title)))
            .unwrap_or_else(|| panic!("no message about {title}"));
        message["reply_markup"]["inline_keyboard"][0]
            .as_array()
            .unwrap()
            .iter()
            .find(|button| button["text"] == label)
            .unwrap()["callback_data"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// A window with the sample postings on its board, a bot not yet connected, and a stand-in for Telegram.
    struct Rig {
        fake: FakeTelegram,
        api: String,
        database: PathBuf,
        browser: Entity<Browser>,
        window: gpui_kit::AnyWindowHandle,
        remote: Entity<Remote>,
        _scratch: tempfile::TempDir,
        _runtime: tokio::runtime::Runtime,
    }

    /// `seed` changes the database before the window reads it, as an earlier run of Maverick would have.
    fn rig(cx: &mut TestAppContext, seed: impl FnOnce(&std::path::Path)) -> Rig {
        cx.executor().allow_parking();
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let (postings, mut applications) = sample();
        Store::open(&database).unwrap().add_found(&postings).unwrap();
        seed(&database);
        let postings = Store::open(&database).unwrap().postings().unwrap();
        applications.extend(Store::open(&database).unwrap().applications().unwrap());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let fake = FakeTelegram::default();
        let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        runtime.spawn(fake.clone().serve(listener));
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
        let made: Rc<RefCell<Option<Entity<Remote>>>> = Rc::default();
        let slot = made.clone();
        let (window, _board) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Default::default(),
                    size(px(1000.), px(640.)),
                ))),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                let outreach = cx.new(|cx| OutreachView::new(browser.clone(), None, window, cx));
                let board =
                    cx.new(|cx| Board::new(browser.clone(), outreach, data, Some(database.clone()), window, cx));
                let remote = cx.new(|cx| Remote::new(board.clone(), browser.clone(), window, cx));
                *slot.borrow_mut() = Some(remote);
                board
            })
            .expect("the test window opens")
        });
        let remote = made.borrow().clone().unwrap();
        Rig {
            fake,
            api,
            database,
            browser,
            window,
            remote,
            _scratch: scratch,
            _runtime: runtime,
        }
    }

    impl Rig {
        fn connect(&self, cx: &mut TestAppContext) {
            cx.update_window(self.window, |_, window, cx| {
                self.remote.update(cx, |remote, cx| {
                    remote.api = Some(self.api.clone());
                    remote.connect(Password::new("123:test"), false, window, cx);
                });
            })
            .unwrap();
        }

        /// The messages sent that carry buttons, which are the ones about postings.
        fn postings_sent(&self) -> Vec<Value> {
            self.fake
                .got("sendMessage")
                .into_iter()
                .filter(|body| {
                    body["reply_markup"]["inline_keyboard"]
                        .as_array()
                        .is_some_and(|rows| !rows.is_empty())
                })
                .collect()
        }
    }

    #[gpui_kit::test]
    fn a_paired_phone_gets_the_postings_and_its_approve_applies_as_the_window_does(cx: &mut TestAppContext) {
        let rig = rig(cx, |_| {});
        let (fake, database, browser, remote) = (&rig.fake, &rig.database, &rig.browser, &rig.remote);
        let code = remote.read_with(cx, |remote, _| remote.code.clone());

        // A stranger's /start with a wrong code pairs nothing. The user's code pairs their chat.
        fake.tell(json!({"update_id": 1, "message": {"chat": {"id": 99}, "text": "/start 000000x"}}));
        fake.tell(json!({"update_id": 2, "message": {"chat": {"id": 55}, "text": format!("/start {code}")}}));
        rig.connect(cx);
        let postings_sent = || rig.postings_sent();
        wait(cx, "the pending postings are sent", || postings_sent().len() == 3);
        let sent = postings_sent();
        assert!(sent.iter().all(|body| body["chat_id"] == 55));
        let titles: Vec<&str> = sent
            .iter()
            .map(|body| body["text"].as_str().unwrap().lines().next().unwrap())
            .collect();
        assert_eq!(
            titles,
            [
                "High but not ready at Example Co",
                "Ready at Example Co",
                "Middling at Example Co"
            ]
        );
        assert_eq!(
            Store::open(database)
                .unwrap()
                .telegram_pairing()
                .unwrap()
                .map(|pairing| pairing.chat),
            Some(55)
        );

        // A tap from another chat does nothing. The user's Approve applies.
        let skip_high = tap_on(&sent, "High but not ready", "Skip");
        let approve_ready = tap_on(&sent, "Ready at", "Approve");
        fake.tell(json!({"update_id": 3, "callback_query": {"id": "x", "data": skip_high,
            "message": {"message_id": 1, "chat": {"id": 99}}}}));
        fake.tell(
            json!({"update_id": 4, "callback_query": {"id": "tap-1", "data": approve_ready,
            "message": {"message_id": 102, "chat": {"id": 55}}}}),
        );
        let decisions = || Store::open(database).unwrap().decisions().unwrap();
        wait(cx, "the approval is saved", || !decisions().is_empty());
        assert_eq!(
            decisions(),
            HashMap::from([("https://simplify.jobs/p/2".to_owned(), Decision::Approved)])
        );
        let runs = browser.read_with(cx, |browser, _| {
            browser
                .queue()
                .runs()
                .iter()
                .map(|run| run.address.clone())
                .collect::<Vec<_>>()
        });
        assert_eq!(runs, [READY_ASHBY]);
        wait(cx, "the tap is answered", || {
            !fake.got("answerCallbackQuery").is_empty()
        });
        assert_eq!(
            fake.got("answerCallbackQuery")[0]["text"],
            "Approved. Maverick is applying."
        );

        // The message follows the posting and offers no second Approve.
        let about_ready = |body: &&Value| body["text"].as_str().is_some_and(|text| text.starts_with("Ready at"));
        wait(cx, "the message is edited", || {
            fake.got("editMessageText").iter().any(|body| about_ready(&body))
        });
        let edited = fake.got("editMessageText");
        let last = edited.iter().rfind(about_ready).unwrap();
        let text = last["text"].as_str().unwrap();
        assert!(
            text.contains("\n\nApproved. ") || text.contains("\n\nIn Errors: "),
            "{text}"
        );
        assert!(!last.to_string().contains("\"Approve\""));

        // The Activity log says the user approved it, the same as a click does.
        let logged = || {
            Store::open(database)
                .unwrap()
                .activity(20)
                .unwrap()
                .into_iter()
                .any(|entry| entry.what == "You approved it.")
        };
        wait(cx, "the approval is logged", logged);

        // /queue with nothing queued says so.
        fake.tell(json!({"update_id": 5, "message": {"chat": {"id": 55}, "text": "/queue"}}));
        wait(cx, "the queue reply", || {
            fake.got("sendMessage")
                .iter()
                .any(|body| body["text"] == "The queue is empty.")
        });
        wait(cx, "the last update is saved", || {
            Store::open(database)
                .unwrap()
                .telegram_pairing()
                .unwrap()
                .unwrap()
                .last_update
                == 5
        });
    }

    #[gpui_kit::test]
    fn an_edit_telegram_refused_goes_out_again_once_it_answers(cx: &mut TestAppContext) {
        let rig = rig(cx, |database| {
            let pairing = Pairing {
                chat: 55,
                last_update: 0,
            };
            Store::open(database).unwrap().pair_telegram(pairing).unwrap();
        });
        rig.connect(cx);
        wait(cx, "the pending postings are sent", || rig.postings_sent().len() == 3);
        let skip = tap_on(&rig.postings_sent(), "Middling", "Skip");
        let skipped_edits = || {
            let edits = rig.fake.got("editMessageText");
            edits
                .iter()
                .filter(|body| body["text"].as_str().is_some_and(|text| text.ends_with("Skipped.")))
                .count()
        };
        let saved = || {
            let sent = Store::open(&rig.database).unwrap().telegram_postings().unwrap();
            sent.into_iter()
                .find(|sent| sent.about == "https://simplify.jobs/p/1")
                .unwrap()
                .shown
        };

        rig.fake.down.lock().unwrap().insert("editMessageText");
        rig.fake
            .tell(json!({"update_id": 1, "callback_query": {"id": "tap", "data": skip,
            "message": {"message_id": 1, "chat": {"id": 55}}}}));
        wait(cx, "the edit is refused", || skipped_edits() > 0);
        assert!(!saved().contains("Skipped."));

        rig.fake.down.lock().unwrap().clear();
        wait(cx, "the edit is saved", || saved().contains("Skipped."));
        let before = skipped_edits();
        // Telegram took it, so no further try follows.
        for _ in 0..20 {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(skipped_edits(), before);
    }

    #[gpui_kit::test]
    fn a_message_catches_up_to_an_application_recorded_before_a_restart(cx: &mut TestAppContext) {
        let rig = rig(cx, |database| {
            let mut store = Store::open(database).unwrap();
            let pairing = Pairing {
                chat: 55,
                last_update: 0,
            };
            store.pair_telegram(pairing).unwrap();
            let sent = Sent {
                about: "https://simplify.jobs/p/2".to_owned(),
                chat: 55,
                message: 7,
                shown: "what it showed before the application".to_owned(),
            };
            store.record_telegram_posting(&sent).unwrap();
            crate::browser::record_applied(Some(database), "Ready at Example Co", READY_ASHBY).unwrap();
        });
        rig.connect(cx);
        let caught_up = || {
            let edits = rig.fake.got("editMessageText");
            edits.iter().any(|body| {
                body["message_id"] == 7 && body["text"].as_str().is_some_and(|text| text.ends_with("Applied."))
            })
        };
        wait(cx, "the message says Applied", caught_up);
    }

    #[test]
    fn every_step_has_a_sentence() {
        assert_eq!(step_status(&Step::Filling), "Filling the form.");
        assert_eq!(
            step_status(&Step::NeedsYou("Sign in to continue.".to_owned())),
            "Needs you on your Mac: Sign in to continue."
        );
    }

    #[test]
    fn a_tap_button_carries_the_store_id() {
        let entry = Entry {
            link: "p/1".to_owned(),
            company: "Example Co".to_owned(),
            title: "Engineer".to_owned(),
            score: Some(80),
            variant: None,
            flags: None,
            notes: None,
            sponsorship: maverick_core::jobs::Sponsorship::Unknown,
            location: None,
            found_at: jiff::Timestamp::UNIX_EPOCH,
            source: "test".to_owned(),
            address: "https://jobs.example.test/1".to_owned(),
            apply_ready: false,
            decision: None,
        };
        let message = card(&entry, 42, PostingState::Pending).message();
        assert!(matches!(&message.buttons[0][0], Button::Tap { data, .. } if data == "a:42"));
    }
}
