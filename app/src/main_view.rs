//! The main window: a bar, the band, and the view the bar has open.

mod dashboard;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::{Theme, TitleBar, h_flex, v_flex};
use gpui_kit::{
    AnyElement, AppContext as _, Bounds, Context, Div, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Pixels, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task,
    Window, canvas, div, fill, img, point, px, size,
};
use maverick_core::bridge::BrowserState;
use tokio::sync::mpsc::UnboundedReceiver;

use gpui_kit::TestSupportExt as _;

use crate::activity::ActivityView;
use crate::band::{Band, Mark};
use crate::board::{Board, Entry};
use crate::browser::{Browser, Latency};
use crate::connections::Connections;
use crate::connections::OpenSetup;
use crate::fitness::Fitness;
use crate::icon::AppIcon;
use crate::mav::Mav;
use crate::menu_bar::MenuBar;
use crate::motion;
use crate::notices::{Notices, Opens};
use crate::notify::Reply;
use crate::outreach::{OutreachView, PostsEvent};
use crate::schedule::{BETWEEN_PASSES, FIRST_PASS, Funnel, Lists, Refreshed};
use crate::setup::{Finished, Setup};
use crate::ui::{self, Palette, Signal};
use maverick_core::queue::Step;

/// How often the band redraws while the window is in front.
const FRAME: Duration = Duration::from_millis(66);
/// How often Maverick checks whether a reminder or a summary is due.
const NOTICE_CHECK: Duration = Duration::from_secs(20);
const BAR_HEIGHT: f32 = 40.0;
/// What the title bar leaves free for the window's three buttons.
const TRAFFIC_LIGHTS: f32 = 80.0;
const BAR_END: f32 = 14.0;
const BAND_HEIGHT: f32 = 164.0;
/// How many jobs the band tracks besides the target.
const TRACKED: usize = 6;

/// Which list the window shows.
#[derive(Clone, Copy, PartialEq)]
enum Showing {
    Dashboard,
    /// The postings to approve or skip, the people to reach at each, and the applications sent.
    Jobs,
    /// What is due in TickTick.
    Mav,
    /// Hiring posts found on LinkedIn, and the notes drafted for them.
    Posts,
    /// What Maverick and the user did with each posting.
    Activity,
    /// What the user tracks about their life. Fitness is its only part so far.
    Life,
    /// Connections to Google, TickTick, the models and Chrome, auto-apply, and today's stats.
    Settings,
    /// The first-run guide.
    Setup,
}

pub struct MainView {
    browser: Entity<Browser>,
    showing: Showing,
    show_sent: bool,
    icon: AppIcon,
    icon_file: Option<PathBuf>,
    board: Entity<Board>,
    mav: Entity<Mav>,
    outreach: Entity<OutreachView>,
    connections: Entity<Connections>,
    activity: Entity<ActivityView>,
    fitness: Entity<Fitness>,
    setup: Entity<Setup>,
    /// How many of the applications sent in this run Mav has offered a follow-up for.
    followed_up: usize,
    band: Band,
    /// What Chrome last reported, and when that changed.
    heard: (String, Instant),
    /// What the last funnel pass did, for the bar.
    funnel_status: Option<String>,
    /// A newer GitHub release when one is available.
    update: Option<maverick_core::update::Release>,
    pending_funnel: Option<Funnel>,
    background_started: bool,
    notices: Notices,
    menu_bar: Option<MenuBar>,
    _listening: Vec<Task<()>>,
    _funnel: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
    _drift: Task<()>,
}

impl MainView {
    pub fn new(
        browser: Entity<Browser>,
        lists: Lists,
        icon_file: Option<PathBuf>,
        first_run: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let Lists { cells, board } = lists;
        // A first start opens the guide, so a new user sets up a model before anything needs one.
        let showing = if first_run { Showing::Setup } else { Showing::Dashboard };
        let background = browser.read(cx).background();
        let database = browser.read(cx).database();
        let answers = browser.read(cx).answers_file();
        let outreach = cx.new(|cx| OutreachView::new(browser.clone(), answers, window, cx));
        let board = cx.new(|cx| Board::new(browser.clone(), outreach.clone(), board, database.clone(), window, cx));
        let fitness = cx.new(|cx| Fitness::new(database.clone(), window, cx));
        let mav = cx.new(|cx| Mav::new(background, database, window, cx));
        let connections = cx.new(|cx| Connections::new(browser.clone(), window, cx));
        let activity = cx.new(|cx| ActivityView::new(browser.clone(), window, cx));
        let setup = cx.new(|cx| Setup::new(connections.clone(), cx));
        let _subscriptions = vec![
            cx.subscribe_in(&setup, window, |this, _, _: &Finished, window, cx| {
                this.start_pending_background(window, cx);
                this.show(Showing::Settings, window, cx);
            }),
            cx.subscribe_in(&connections, window, |this, _, _: &OpenSetup, window, cx| {
                this.show(Showing::Setup, window, cx);
            }),
            // The bar counts what is due and what waits on a decision.
            cx.subscribe_in(&mav, window, |this, _, _: &crate::mav::Sent, window, cx| {
                if this.showing == Showing::Dashboard {
                    this.showing = Showing::Mav;
                    this.mav.update(cx, |mav, cx| mav.focus(window, cx));
                    cx.notify();
                }
            }),
            cx.observe(&mav, |_, _, cx| cx.notify()),
            cx.observe(&outreach, |_, _, cx| cx.notify()),
            cx.subscribe_in(
                &outreach,
                window,
                |this, _, event: &PostsEvent, window, cx| match event {
                    PostsEvent::JobAdded => this.board.update(cx, |board, cx| board.reload(window, cx)),
                    PostsEvent::ShowJob(address) => {
                        this.show(Showing::Jobs, window, cx);
                        this.board
                            .update(cx, |board, cx| board.select_posting(address, window, cx));
                    }
                },
            ),
            cx.observe(&browser, |this, browser, cx| {
                // The Chrome square beats when what Chrome reports changes: its tabs or the round trip.
                let browser_now = browser.read(cx);
                let said = format!("{:?} {:?}", browser_now.state(), browser_now.latency());
                if said != this.heard.0 {
                    this.heard = (said, Instant::now());
                }
                // A job's cell turns applied once its application went through.
                for sent in browser.read(cx).applied() {
                    this.band.mark_applied(&sent.address);
                }
                this.offer_follow_ups(cx);
                this.tell(cx);
                cx.notify();
            }),
            // The band follows the selected posting.
            cx.observe(&board, |_, _, cx| cx.notify()),
            cx.observe_window_appearance(window, |_, window, cx| {
                Theme::sync_system_appearance(Some(window), cx);
            }),
        ];
        let _drift = cx.spawn_in(window, async move |this, cx| {
            let mut last_agenda_check = std::time::Instant::now();
            loop {
                cx.background_executor().timer(FRAME).await;
                let drawn = this.update_in(cx, |view, window, cx| {
                    if !window.is_window_active() {
                        return;
                    }
                    if view.showing == Showing::Dashboard {
                        // The agenda only needs a clock tick when a minute passes.
                        if last_agenda_check.elapsed() < Duration::from_secs(60) {
                            return;
                        }
                        last_agenda_check = std::time::Instant::now();
                        if !cfg!(test)
                            && let crate::mav::Loaded::Ready { seen, .. } = view.mav.read(cx).loaded()
                            && jiff::Timestamp::now().duration_since(seen.now.timestamp()).as_secs() >= 300
                        {
                            view.mav.update(cx, |mav, cx| mav.load(cx));
                        }
                    }
                    cx.notify();
                });
                if drawn.is_err() {
                    break;
                }
            }
        });
        let icon = AppIcon::saved(icon_file.as_deref());
        icon.show_in_dock();
        let mut view = Self {
            browser,
            showing,
            show_sent: false,
            icon,
            icon_file,
            board,
            mav,
            outreach,
            connections,
            activity,
            fitness,
            setup,
            followed_up: 0,
            band: Band::new(cells),
            heard: (String::new(), Instant::now()),
            funnel_status: None,
            update: None,
            pending_funnel: None,
            background_started: false,
            notices: Notices::default(),
            menu_bar: None,
            _listening: Vec::new(),
            _funnel: None,
            _subscriptions,
            _drift,
        };
        view.show(showing, window, cx);
        view
    }

    fn show(&mut self, showing: Showing, window: &mut Window, cx: &mut Context<Self>) {
        self.showing = showing;
        match showing {
            Showing::Dashboard => self.mav.update(cx, |mav, cx| {
                // Test windows use fixture agendas and must never contact personal accounts.
                if !cfg!(test) {
                    mav.load(cx);
                }
                mav.focus(window, cx);
            }),
            Showing::Jobs => self.board.update(cx, |board, cx| board.focus(window, cx)),
            Showing::Mav => self.mav.update(cx, |mav, cx| {
                mav.load(cx);
                mav.focus(window, cx);
            }),
            Showing::Posts => self.outreach.update(cx, |outreach, cx| {
                outreach.reload();
                cx.notify();
            }),
            Showing::Settings => self.connections.update(cx, |connections, cx| {
                connections.show_only(None, cx);
                connections.refresh(window, cx);
            }),
            Showing::Setup => self.setup.update(cx, |setup, cx| setup.start(window, cx)),
            Showing::Activity => self.activity.update(cx, |activity, cx| activity.focus(window, cx)),
            Showing::Life => self.fitness.update(cx, |fitness, cx| fitness.open(window, cx)),
        }
        cx.notify();
    }

    /// Hears the clicks and answers on notifications and on the menu bar item, and keeps both up to date.
    pub fn follow_notifications(
        &mut self,
        mut replies: UnboundedReceiver<Reply>,
        menu_bar: Option<(MenuBar, UnboundedReceiver<()>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self._listening.push(cx.spawn_in(window, async move |this, cx| {
            while let Some(reply) = replies.recv().await {
                if this
                    .update_in(cx, |this, window, cx| this.heed(reply, window, cx))
                    .is_err()
                {
                    return;
                }
            }
        }));
        if let Some((menu_bar, mut presses)) = menu_bar {
            self.menu_bar = Some(menu_bar);
            self._listening.push(cx.spawn_in(window, async move |this, cx| {
                while presses.recv().await.is_some() {
                    if this
                        .update_in(cx, |this, window, cx| this.open(Opens::Jobs, window, cx))
                        .is_err()
                    {
                        return;
                    }
                }
            }));
        }
        self._listening.push(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(NOTICE_CHECK).await;
                if this.update(cx, |this, cx| this.tell(cx)).is_err() {
                    return;
                }
            }
        }));
    }

    fn heed(&mut self, reply: Reply, window: &mut Window, cx: &mut Context<Self>) {
        match reply {
            Reply::Open(opens) => self.open(opens, window, cx),
            Reply::Submit(address) => self.browser.update(cx, |browser, _| {
                let ready = browser.queue().get(&address).is_some_and(|run| run.step == Step::Ready);
                if ready {
                    browser.finish(&address);
                }
            }),
            Reply::Answer {
                address,
                question,
                typed,
            } => self
                .browser
                .update(cx, |browser, _| browser.answer(address, question, typed)),
        }
    }

    /// Goes where a click on a notification leads. A form whose tab is open comes up in Chrome.
    fn open(&mut self, opens: Opens, window: &mut Window, cx: &mut Context<Self>) {
        let showing = match &opens {
            Opens::Form(_) | Opens::Jobs => Showing::Jobs,
            Opens::Posts => Showing::Posts,
            Opens::Settings => Showing::Settings,
        };
        self.show(showing, window, cx);
        if let Opens::Form(address) = opens {
            self.board
                .update(cx, |board, cx| board.select_posting(&address, window, cx));
            let in_chrome = self
                .browser
                .read(cx)
                .queue()
                .get(&address)
                .is_some_and(|run| run.tab.is_some());
            if in_chrome {
                self.browser.update(cx, |browser, cx| browser.show_run(&address, cx));
                return;
            }
        }
        cx.activate(true);
        window.activate_window();
    }

    /// Shows, replaces and clears the notifications the queue calls for now.
    fn tell(&mut self, cx: &mut Context<Self>) {
        let queue = self.browser.read(cx).queue();
        for change in self.notices.follow(queue.runs(), Instant::now()) {
            crate::notify::make(change);
        }
        if let Some(menu_bar) = &self.menu_bar {
            menu_bar.show_waiting(queue.waiting_on_you());
        }
    }

    /// Offers a follow-up task in Mav for each application that went through since the last offer.
    fn offer_follow_ups(&mut self, cx: &mut Context<Self>) {
        let applied = self.browser.read(cx).applied();
        let new: Vec<String> = applied[self.followed_up.min(applied.len())..]
            .iter()
            .map(|sent| sent.title.clone())
            .collect();
        self.followed_up = applied.len();
        let now = jiff::ZonedDateTime::now();
        self.mav.update(cx, |mav, cx| {
            for title in new {
                if let Some(action) = maverick_core::mav::follow_up(&title, &now, &mav.lists()) {
                    let why = format!("Your application for {title} went through. Follow up in a week?");
                    mav.suggest(why, action, cx);
                }
            }
        });
    }

    /// The bar: the wordmark, the views, and the link to Chrome.
    fn bar(&self, width: Pixels, palette: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let showing_now = self.showing;
        let tab = |id: &'static str,
                   name: String,
                   word: &'static str,
                   count: Option<usize>,
                   showing: Showing,
                   cx: &mut Context<Self>| {
            let active = showing_now == showing;
            let ink = palette.ink;
            let accent = palette.accent;
            let base = h_flex().gap(px(6.)).px(px(9.)).py(px(4.)).rounded(px(2.)).border_1();
            let face = if active {
                base.font_weight(FontWeight::SEMIBOLD)
                    .border_color(palette.line)
                    .bg(accent)
                    .text_color(ink)
            } else {
                base.border_color(gpui_kit::transparent_black())
                    .text_color(palette.muted)
                    .hover(move |face| face.text_color(ink).bg(accent.opacity(0.6)))
            }
            .child(word)
            .children(count.map(|count| {
                div()
                    .text_color(if active { palette.ink } else { palette.faint })
                    .child(SharedString::from(count.to_string()))
            }));
            ui::button(id, name, face)
                .on_click(cx.listener(move |this, _, window, cx| this.show(showing, window, cx)))
                .into_any_element()
        };
        let sep = || div().flex_none().w(px(1.)).h(px(16.)).bg(palette.line);
        // The title bar never shrinks what it holds, so the bar takes a set width: in a narrow
        // window the status and the link to Chrome give way, and Settings stays in reach.
        let bar = h_flex()
            .w(width - px(TRAFFIC_LIGHTS + BAR_END))
            .gap_3()
            .justify_between()
            .child(
                h_flex()
                    .flex_none()
                    .gap_4()
                    .items_center()
                    .child(
                        h_flex().ml_1().gap(px(6.)).child(self.icon_picker(palette, cx)).child(
                            div()
                                .font_family(ui::DOTS)
                                .font_weight(FontWeight::BLACK)
                                .text_size(px(17.))
                                .text_color(palette.ink)
                                .child("MAVERICK"),
                        ),
                    )
                    .child(sep())
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(tab(
                                "show-dashboard",
                                "Dashboard".to_owned(),
                                "dashboard",
                                None,
                                Showing::Dashboard,
                                cx,
                            ))
                            .child({
                                let pending = self.board.read(cx).pending(cx);
                                tab(
                                    "show-jobs",
                                    format!("Jobs · {pending}"),
                                    "jobs",
                                    Some(pending),
                                    Showing::Jobs,
                                    cx,
                                )
                            })
                            .child({
                                let pressing = self.mav.read(cx).pressing();
                                let name = pressing.map_or("Mav".to_owned(), |due| format!("Mav · {due}"));
                                tab("show-mav", name, "mav", pressing, Showing::Mav, cx)
                            })
                            .child({
                                let waiting = self.outreach.read(cx).waiting();
                                let count = (waiting > 0).then_some(waiting);
                                let name = count.map_or("Posts".to_owned(), |waiting| format!("Posts · {waiting}"));
                                tab("show-posts", name, "posts", count, Showing::Posts, cx)
                            })
                            .child(tab(
                                "show-activity",
                                "Activity".to_owned(),
                                "activity",
                                None,
                                Showing::Activity,
                                cx,
                            ))
                            .child(tab("show-life", "Life".to_owned(), "life", None, Showing::Life, cx)),
                    ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .justify_end()
                    .gap_3()
                    .items_center()
                    .min_w_0()
                    .children(self.funnel_status.clone().map(|status| {
                        let tip = SharedString::from(status.clone());
                        div()
                            .id("funnel-status")
                            .test_support()
                            .role(gpui_kit::Role::Label)
                            .aria_label(status.clone())
                            .tooltip(move |window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                            })
                            .text_xs()
                            .text_color(palette.muted)
                            .max_w(px(380.))
                            .truncate()
                            .child(status)
                    }))
                    .children(self.update.clone().map(|release| {
                        let url = release.url.clone();
                        let label = format!("update v{}", release.version);
                        ui::button(
                            "update-available",
                            format!("Download Maverick v{}", release.version),
                            ui::caps(label).text_color(palette.signal(Signal::Done)),
                        )
                        .on_click(move |_, _, _| {
                            let _ = std::process::Command::new("/usr/bin/open").arg(&url).status();
                        })
                    }))
                    .child(div().min_w_0().overflow_hidden().child(self.link(palette, cx)))
                    .child(sep())
                    .child(tab(
                        "show-settings",
                        "Settings".to_owned(),
                        "settings",
                        None,
                        Showing::Settings,
                        cx,
                    )),
            );
        TitleBar::new().h(px(BAR_HEIGHT)).pr(px(BAR_END)).child(bar)
    }

    /// Starts the funnel and outreach schedules, or holds them until first-run Setup finishes.
    pub fn start_background(&mut self, funnel: Option<Funnel>, window: &mut Window, cx: &mut Context<Self>) {
        self.check_for_update(cx);
        self.pending_funnel = funnel;
        if self.showing != Showing::Setup {
            self.start_pending_background(window, cx);
        }
    }

    fn check_for_update(&mut self, cx: &mut Context<Self>) {
        let background = self.browser.read(cx).background();
        let checked = background.spawn(maverick_core::update::check(env!("CARGO_PKG_VERSION")));
        cx.spawn(async move |this, cx| {
            if let Ok(Some(release)) = checked.await {
                this.update(cx, |this, cx| {
                    this.update = Some(release);
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    fn start_pending_background(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.background_started {
            return;
        }
        if let Some(funnel) = self.pending_funnel.take() {
            self.background_started = true;
            self.run_funnel(funnel, window, cx);
            self.run_outreach(window, cx);
        }
    }

    /// Runs the funnel a minute from now and then every hour, and shows what each pass found.
    pub fn run_funnel(&mut self, funnel: Funnel, window: &mut Window, cx: &mut Context<Self>) {
        self._funnel = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(FIRST_PASS).await;
            loop {
                let refreshed = funnel.pass().await;
                let shown = this.update_in(cx, |this, window, cx| this.refresh(refreshed, window, cx));
                if shown.is_err() {
                    break;
                }
                cx.background_executor().timer(BETWEEN_PASSES).await;
            }
        }));
    }

    /// Starts the hourly outreach checks and the two-hourly hiring-post sweep.
    pub fn run_outreach(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.outreach
            .update(cx, |outreach, cx| outreach.start_schedule(window, cx));
    }

    /// Shows the lists and the status a funnel pass left.
    fn refresh(&mut self, refreshed: Refreshed, window: &mut Window, cx: &mut Context<Self>) {
        self.funnel_status = Some(refreshed.status);
        if let Some(Lists { cells, board }) = refreshed.lists {
            self.band.replace(cells);
            self.board.update(cx, |shown, cx| shown.replace(board, window, cx));
        }
        cx.notify();
    }

    fn set_icon(&mut self, icon: AppIcon, cx: &mut Context<Self>) {
        self.icon = icon;
        icon.show_in_dock();
        if let Some(file) = &self.icon_file
            && let Err(error) = icon.save(file)
        {
            eprintln!("maverick: could not save the icon choice: {error}");
        }
        cx.notify();
    }

    /// The current app icon. Clicking it shows every icon to choose from.
    fn icon_picker(&self, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let view = cx.entity().downgrade();
        let current = self.icon;
        let palette = *palette;
        Popover::new("icon-picker")
            .trigger(
                Button::new("pick-icon")
                    .ghost()
                    .compact()
                    .tooltip("Change the app icon")
                    .child(img(current.image()).size(px(18.))),
            )
            .content(move |_, _, cx| {
                h_flex().gap_1().children(AppIcon::ALL.into_iter().map(|icon| {
                    let view = view.clone();
                    let chosen = icon == current;
                    let ink = palette.ink;
                    let face = v_flex()
                        .relative()
                        .items_center()
                        .gap(px(6.))
                        .p_2()
                        .hover(move |face| face.bg(ink.opacity(0.05)))
                        .child(img(icon.image()).size(px(56.)))
                        .child(ui::caps(icon.name()).text_color(if chosen { palette.ink } else { palette.muted }))
                        .children(chosen.then(|| ui::brackets(palette.ink)).into_iter().flatten());
                    ui::button(icon.name(), icon.name(), face).on_click(cx.listener(move |popover, _, window, cx| {
                        view.update(cx, |this, cx| this.set_icon(icon, cx)).ok();
                        popover.dismiss(window, cx);
                    }))
                }))
            })
            .into_any_element()
    }

    /// The state of the link to Chrome. A click measures the round trip again.
    fn link(&self, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let browser = self.browser.read(cx);
        let BrowserState::Connected { tabs } = browser.state() else {
            return h_flex()
                .gap_2()
                .text_color(palette.muted)
                .child(ui::square(palette.faint))
                .child("chrome not connected")
                .into_any_element();
        };
        let count = match tabs.len() {
            1 => "1 tab".to_owned(),
            count => format!("{count} tabs"),
        };
        let (latency, signal) = match browser.latency() {
            Latency::Measuring => ("measuring".to_owned(), Signal::Done),
            Latency::Measured(took) => (format!("{:.1} ms", took.as_secs_f64() * 1000.0), Signal::Done),
            Latency::Failed(reason) => (reason.clone(), Signal::Failed),
        };
        let ink = palette.ink;
        let face = h_flex()
            .gap_2()
            .text_color(palette.muted)
            .hover(move |face| face.text_color(ink))
            .child(motion::beat(
                palette.signal(signal),
                self.heard.1.elapsed().as_secs_f32(),
            ))
            .child(SharedString::from(format!("chrome {latency}")));
        ui::button(
            "measure-latency",
            format!("Chrome connected · {count} · {latency}"),
            face,
        )
        .tip("Round trip to Chrome and back. Click to measure again.")
        .on_click(cx.listener(|this, _, _, cx| {
            this.browser.update(cx, |browser, cx| browser.measure(cx));
        }))
        .into_any_element()
    }

    /// One line each for what the user should know right now, whatever list is showing.
    fn notices(&self, palette: &Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let browser = self.browser.read(cx);
        let notice = |signal: Signal, text: String| {
            h_flex()
                .items_start()
                .gap(px(9.))
                .px(px(14.))
                .py(px(7.))
                .bg(palette.surface)
                .border_b_1()
                .border_color(palette.line)
                .child(ui::square(palette.signal(signal)).mt(px(6.)))
                .child(
                    ui::serif(text)
                        .flex_1()
                        .min_w_0()
                        .text_size(px(13.5))
                        .text_color(palette.ink),
                )
        };
        let mut notices = Vec::new();
        if let Some(reason) = browser.failure() {
            notices.push(notice(Signal::Failed, reason.to_owned()).into_any_element());
        }
        if browser.extension_is_outdated() {
            let reload = "Chrome is running an old Maverick Bridge extension. \
                          Open chrome://extensions and click the reload arrow on Maverick Bridge.";
            notices.push(
                notice(Signal::Yours, reload.to_owned())
                    .id("reload-extension")
                    .into_any_element(),
            );
        }
        if let Some(sent) = browser.applied().last() {
            notices.push(
                match &sent.not_saved {
                    None => notice(Signal::Done, format!("Submitted: {}. Marked as applied.", sent.title)),
                    Some(reason) => notice(
                        Signal::Failed,
                        format!("Submitted: {}. It could not be saved: {reason}", sent.title),
                    ),
                }
                .into_any_element(),
            );
        }
        notices
    }

    /// The band, aimed at the selected posting and tracking the next best ones.
    fn band(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let mark = |entry: &Entry| Mark {
            address: entry.address.clone(),
            score: entry.score,
            title: entry.title.clone(),
        };
        let board = self.board.read(cx);
        let target = board.selected_entry(cx);
        let tracked = board
            .best(TRACKED, target.map(|entry| entry.address.as_str()), cx)
            .into_iter()
            .map(mark)
            .collect();
        div()
            .flex_none()
            .h(px(BAND_HEIGHT))
            .border_b_1()
            .border_color(palette.line)
            .child(self.band.element(target.map(mark), tracked, cx))
    }
}

/// The head of the detail pane: where the row is from, its name, and its score when it has one.
pub(crate) fn header(tag: &str, title: &str, score: Option<Option<u8>>, palette: &Palette) -> Div {
    h_flex()
        .flex_none()
        .items_end()
        .justify_between()
        .gap_4()
        .px_4()
        .pt(px(14.))
        .pb(px(12.))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(7.))
                .child(h_flex().child(ui::boxed(tag, palette.muted).truncate()))
                .child(
                    div()
                        .font_family(ui::SERIF)
                        .text_size(px(26.))
                        .line_height(px(30.))
                        .text_color(palette.ink)
                        .child(SharedString::from(title.to_owned())),
                ),
        )
        .children(score.map(|score| ui::score(score, 54.).text_color(palette.ink)))
}

/// The faint grid behind the whole window.
fn grid(color: gpui_kit::Hsla) -> impl IntoElement {
    const STEP: f32 = 24.0;
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let (width, height) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
            let mut x = STEP;
            while x < width {
                let from = point(bounds.origin.x + px(x), bounds.origin.y);
                window.paint_quad(fill(Bounds::new(from, size(px(1.), bounds.size.height)), color));
                x += STEP;
            }
            let mut y = STEP;
            while y < height {
                let from = point(bounds.origin.x, bounds.origin.y + px(y));
                window.paint_quad(fill(Bounds::new(from, size(bounds.size.width, px(1.))), color));
                y += STEP;
            }
        },
    )
    .absolute()
    .size_full()
}

impl Render for MainView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Palette::of(cx);
        v_flex()
            .relative()
            .size_full()
            .bg(palette.background)
            .text_color(palette.ink)
            .font_family(ui::MONO)
            .text_size(px(12.))
            .line_height(px(16.))
            .child(grid(palette.grid))
            .child(self.bar(window.viewport_size().width, &palette, cx))
            .children(self.notices(&palette, cx))
            // The band tracks jobs, so the Mav view leaves it out.
            .children((self.showing == Showing::Jobs).then(|| self.band(&palette, cx)))
            .child(div().flex_1().min_h_0().child(match self.showing {
                Showing::Dashboard => self.dashboard(&palette, cx),
                Showing::Jobs => self.board.clone().into_any_element(),
                Showing::Mav => self.mav.clone().into_any_element(),
                Showing::Posts => self.outreach.clone().into_any_element(),
                Showing::Activity => self.activity.clone().into_any_element(),
                Showing::Life => self.fitness.clone().into_any_element(),
                Showing::Settings => self.connections.clone().into_any_element(),
                Showing::Setup => self.setup.clone().into_any_element(),
            }))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use gpui_kit::test::TestWindowExt as _;
    use std::collections::HashMap;

    use gpui_kit::{AppContext as _, Bounds, TestAppContext, WindowBounds, WindowOptions, px, size};
    use maverick_core::bridge::{self, Bridge, BrowserState};
    use maverick_core::jobs::{Posting, Stage};
    use serde_json::{Value, json};

    use super::MainView;
    use crate::board::BoardData;
    use crate::browser::Browser;
    use crate::icon::AppIcon;

    /// Stands in for Chrome on the other end of the bridge.
    struct FakeBrowser(UnixStream);

    impl FakeBrowser {
        fn send(&mut self, message: Value) {
            let body = serde_json::to_vec(&message).unwrap();
            self.0
                .write_all(&u32::try_from(body.len()).unwrap().to_ne_bytes())
                .unwrap();
            self.0.write_all(&body).unwrap();
        }
    }

    fn wait_until(what: &str, reached: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !reached() {
            assert!(Instant::now() < deadline, "timed out waiting until {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn open_window_with_icon_file(icon_file: PathBuf, cx: &mut TestAppContext) -> gpui_kit::AnyWindowHandle {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        open_window(
            &Bridge::new(),
            &runtime,
            None,
            BoardData::default(),
            Some(icon_file),
            cx,
        )
        .0
    }

    fn open_window(
        bridge: &Arc<Bridge>,
        runtime: &tokio::runtime::Runtime,
        answers_file: Option<PathBuf>,
        board: BoardData,
        icon_file: Option<PathBuf>,
        cx: &mut TestAppContext,
    ) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<Browser>) {
        let (window, browser, _) = open_window_and_view(bridge, runtime, answers_file, board, icon_file, cx);
        (window, browser)
    }

    fn open_window_and_view(
        bridge: &Arc<Bridge>,
        runtime: &tokio::runtime::Runtime,
        answers_file: Option<PathBuf>,
        board: BoardData,
        icon_file: Option<PathBuf>,
        cx: &mut TestAppContext,
    ) -> (
        gpui_kit::AnyWindowHandle,
        gpui_kit::Entity<Browser>,
        gpui_kit::Entity<MainView>,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let extension_dir = PathBuf::from("/data/maverick/extension");
        let background = runtime.handle().clone();
        let browser = cx.update(|cx| {
            cx.new(|cx| Browser::new(bridge.clone(), background, Ok(extension_dir), answers_file, None, cx))
        });
        let shown = browser.clone();
        let (window, view) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Default::default(),
                    size(px(880.), px(620.)),
                ))),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    let lists = crate::schedule::Lists {
                        board,
                        ..Default::default()
                    };
                    MainView::new(browser, lists, icon_file, false, window, cx)
                })
            })
            .expect("the test window opens")
        });
        (window, shown, view)
    }

    #[gpui_kit::test]
    fn a_picked_icon_is_saved_for_the_next_start(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let icon_file = dir.path().join("icon");
        let window = open_window_with_icon_file(icon_file.clone(), cx);

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("Neon").is_none());
            window.click("pick-icon", cx);
            window.render_frame(cx);
            for name in ["Stealth", "Sunset", "Arctic", "Neon", "Crimson"] {
                assert!(window.try_find(name).is_some(), "the picker offers {name}");
            }
            window.click("Neon", cx);
            window.render_frame(cx);
            assert!(window.try_find("Neon").is_none(), "choosing an icon closes the picker");
        })
        .unwrap();
        assert_eq!(AppIcon::saved(Some(&icon_file)), AppIcon::Neon);
    }

    /// The board for postings named `titles`, none decided yet.
    fn board_of(titles: &[&str]) -> BoardData {
        let postings: Vec<Posting> = titles
            .iter()
            .enumerate()
            .map(|(id, title)| Posting {
                link: format!("https://jobs.ashbyhq.com/example-co/0f3b8231-3a32-478a-b994-3441f4bb94{id:02}"),
                found_at: "2026-11-20T12:00:00Z".parse().unwrap(),
                source: "Simplify".into(),
                company: "Example Co".into(),
                title: (*title).into(),
                location: None,
                email_subject: None,
                stage: Stage::Review,
                score: Some(80),
                variant: None,
                flags: None,
                notes: None,
                address: None,
                sponsorship: None,
            })
            .collect();
        BoardData::new(&postings, Vec::new(), &HashMap::new())
    }

    #[gpui_kit::test]
    fn a_funnel_pass_replaces_the_jobs_and_a_failed_pass_keeps_them(cx: &mut TestAppContext) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let (window, _, view) = open_window_and_view(&Bridge::new(), &runtime, None, board_of(&["First"]), None, cx);

        let pass = |status: &str, board: Option<BoardData>| crate::schedule::Refreshed {
            status: status.into(),
            lists: board.map(|board| crate::schedule::Lists {
                board,
                ..Default::default()
            }),
        };
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("show-jobs").label(), Some("Jobs · 1"));
            view.update(cx, |view, cx| {
                view.refresh(
                    pass(
                        "Checked at 9:00 AM: 2 new postings",
                        Some(board_of(&["First", "Second"])),
                    ),
                    window,
                    cx,
                )
            });
            window.render_frame(cx);
            assert_eq!(window.find("show-jobs").label(), Some("Jobs · 2"));
            assert_eq!(window.find("dashboard-pending").label(), Some("Pending · 2"));
            assert_eq!(
                window.find("funnel-status").label(),
                Some("Checked at 9:00 AM: 2 new postings")
            );

            view.update(cx, |view, cx| {
                view.refresh(pass("The 10:00 AM check failed: offline", None), window, cx)
            });
            window.render_frame(cx);
            assert_eq!(window.find("show-jobs").label(), Some("Jobs · 2"));
            assert_eq!(window.find("dashboard-pending").label(), Some("Pending · 2"));
            assert_eq!(
                window.find("funnel-status").label(),
                Some("The 10:00 AM check failed: offline")
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn sending_from_dashboard_opens_the_same_mav_chat(cx: &mut TestAppContext) {
        // Keep the runtime idle so the question never reaches a model.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (window, _, view) = open_window_and_view(&Bridge::new(), &runtime, None, BoardData::default(), None, cx);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.input("Plan tomorrow", cx);
            window.render_frame(cx);
            window.press("enter", cx);
        })
        .unwrap();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(view.read(cx).mav.read(cx).items().len(), 1);
            assert!(window.try_find("dashboard-pending").is_none());
            assert!(window.try_find("mav-status").is_some());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn the_dashboard_opens_first_and_links_to_jobs_and_posts(cx: &mut TestAppContext) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let (window, _, _) = open_window_and_view(&Bridge::new(), &runtime, None, board_of(&["First"]), None, cx);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("dashboard-pending").label(), Some("Pending · 1"));
            assert!(window.try_find("board-pending").is_none());
            window.click("dashboard-pending", cx);
            window.render_frame(cx);
            assert_eq!(window.find("board-pending").label(), Some("Pending · 1"));
            for sort in ["sort-latest", "sort-score", "sort-outreach"] {
                assert!(window.try_find(sort).is_some(), "the Jobs tab sorts by {sort}");
            }
            assert!(window.try_find("show-approvals").is_none());
            assert!(window.try_find("show-outreach").is_none());
            assert_eq!(window.find("show-posts").label(), Some("Posts"));
            assert_eq!(window.find("show-activity").label(), Some("Activity"));
            window.click("show-dashboard", cx);
            window.render_frame(cx);
            window.click("dashboard-drafts", cx);
            window.render_frame(cx);
            assert!(window.try_find("run-outreach").is_some());
            assert!(window.try_find("board-pending").is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn the_bar_counts_chromes_tabs_and_an_old_extension_is_named(cx: &mut TestAppContext) {
        let scratch = tempfile::tempdir().unwrap();
        let socket = scratch.path().join("bridge.sock");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let bridge: Arc<Bridge> = Bridge::new();
        runtime.spawn(bridge.clone().serve(bridge::bind(&socket).unwrap()));

        let mut chrome = FakeBrowser(UnixStream::connect(&socket).unwrap());
        chrome.send(json!({ "kind": "tabs", "tabs": [
            { "id": 11, "windowId": 5, "title": "Inbox", "url": "https://mail.example.com/", "active": true },
            { "id": 12, "windowId": 5, "title": "Careers", "url": "https://jobs.example.com/1", "active": false },
        ] }));
        wait_until(
            "the bridge holds two tabs",
            || matches!(bridge.state(), BrowserState::Connected { tabs } if tabs.len() == 2),
        );
        let (window, browser) = open_window(&bridge, &runtime, None, BoardData::default(), None, cx);

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let status = window.find("measure-latency").label().map(str::to_owned);
            assert!(
                status
                    .as_deref()
                    .is_some_and(|label| label.starts_with("Chrome connected · 2 tabs")),
                "unexpected status: {status:?}"
            );
            // This Chrome never said its extension version, as versions before 0.3.0 do not.
            assert!(browser.read(cx).extension_is_outdated());
            assert!(window.try_find("show-tabs").is_none());
        })
        .unwrap();
    }
}
