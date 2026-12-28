//! The Settings tab. Its Connections panel holds the user's Google profiles, TickTick and Chrome;
//! other panels hold the models, the resumes and auto-apply, and Stats counts what happened today.

use std::collections::HashMap;
use std::path::PathBuf;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::{
    AppContext as _, Context, Div, Entity, FontWeight, Hsla, InteractiveElement as _, IntoElement, ParentElement as _,
    PathPromptOptions, Pixels, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    TestSupportExt as _, Window, div, px,
};
use maverick_core::auto::{self, Scope};
use maverick_core::bridge::BrowserState;
use maverick_core::calendar::{self, Calendar};
use maverick_core::credentials::Password;
use maverick_core::email::{self, EnrichmentProvider, ProviderStatus};
use maverick_core::google::{self, Account, Client, MOST_ACCOUNTS};
use maverick_core::limits::Limits;
use maverick_core::platform::Platform;
use maverick_core::stats::{DayStats, FailingQuestion, QuietSource};
use maverick_core::store::Store;
use maverick_core::ticktick::{self, Project, Settings};
use maverick_core::workday;
use tokio::runtime::Handle;

use crate::answers::AnswersEditor;
use crate::browser::Browser;
use crate::models::Models;
use crate::month;
use crate::pane_widths::Pane;
use crate::resumes::Library;
use crate::ui::{self, Palette, Signal};
use crate::voice::VoiceEditor;

const DETAIL_WIDTH: Pixels = px(400.);

/// How many days the strip of days on the Stats panel covers.
const DAYS_SHOWN: usize = 30;

/// One part of Connections, which the first-run guide shows on its own.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Section {
    Models,
    TickTick,
    Google,
    Chrome,
    Answers,
}

/// The version of the running app, as Settings shows it.
const VERSION: &str = concat!("Maverick ", env!("CARGO_PKG_VERSION"));

/// Which panel of Settings shows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Panel {
    /// Google, TickTick, Chrome, Email finder and Workday.
    Connections,
    Models,
    Answers,
    Voice,
    Resumes,
    AutoApply,
    Stats,
}

impl Panel {
    const ALL: [Self; 7] = [
        Self::Connections,
        Self::Models,
        Self::Answers,
        Self::Voice,
        Self::Resumes,
        Self::AutoApply,
        Self::Stats,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Connections => "connections",
            Self::Models => "models",
            Self::Answers => "answers",
            Self::Voice => "voice",
            Self::Resumes => "resumes",
            Self::AutoApply => "auto-apply",
            Self::Stats => "stats",
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::AutoApply => "auto-apply-panel",
            other => other.name(),
        }
    }
}

/// Asks the window to open the first-run guide.
pub struct OpenSetup;

impl gpui_kit::EventEmitter<OpenSetup> for Connections {}

/// Where TickTick stands.
#[derive(Clone, Debug, PartialEq)]
pub enum TickTick {
    Reading,
    NoToken,
    Failed(String),
    Ready(Vec<Project>),
}

/// Where the stored Workday sign-in stands.
#[derive(Clone, Debug, PartialEq)]
enum Workday {
    Reading,
    None,
    Ready(String),
    Failed(String),
}

/// The Google Cloud console steps that make the OAuth client Maverick signs in with, each with its page.
const GOOGLE_CLIENT_STEPS: &[(&str, &str)] = &[
    (
        "Create a project. Any name works, such as Maverick.",
        "https://console.cloud.google.com/projectcreate",
    ),
    (
        "Enable the Calendar, Gmail, Sheets and Drive APIs. Check that your new project is selected at the top first.",
        "https://console.cloud.google.com/flows/enableapi?apiid=calendar-json.googleapis.com,gmail.googleapis.com,sheets.googleapis.com,drive.googleapis.com",
    ),
    (
        "Click Get started. Name the app Maverick, pick your email for support and contact, and choose External.",
        "https://console.cloud.google.com/auth/branding",
    ),
    (
        "Click Publish app. Without it, each sign-in expires after 7 days.",
        "https://console.cloud.google.com/auth/audience",
    ),
    (
        "Click Create client, choose Desktop app, and click Download JSON in the dialog that follows.",
        "https://console.cloud.google.com/auth/clients",
    ),
];

pub struct Connections {
    browser: Entity<Browser>,
    background: Handle,
    accounts_file: Option<PathBuf>,
    accounts: Vec<Account>,
    /// `None` until the Keychain answers.
    client_stored: Option<bool>,
    selected: Option<String>,
    calendars: HashMap<String, Result<Vec<Calendar>, String>>,
    /// What is running now, such as a sign-in, shown so the user knows to look at the browser.
    working: Option<String>,
    problem: Option<String>,
    ticktick: TickTick,
    settings: Settings,
    /// Which platforms and companies auto-apply covers.
    scope: Scope,
    /// Which postings Maverick takes in, and how many tabs may wait.
    limits: Limits,
    /// The companies with postings scored 75 or more waiting, and how many each.
    scope_companies: Vec<(String, usize)>,
    /// What happened today, or why it could not be read. `None` until read.
    stats: Option<Result<DayStats, String>>,
    /// Sources that have sent no posting for longer than they usually go.
    quiet: Vec<QuietSource>,
    /// The questions whose saved answer keeps failing at the first try.
    failing: Vec<FailingQuestion>,
    /// How many postings Maverick applied to on each of the last days, oldest first.
    month: Vec<u32>,
    /// When the counts last came in, so the strip of days shows from the left once.
    counted: std::time::Instant,
    models: Entity<Models>,
    answers: Entity<AnswersEditor>,
    voice: Entity<VoiceEditor>,
    label: Entity<InputState>,
    token: Entity<InputState>,
    client_id: Entity<InputState>,
    client_secret: Entity<InputState>,
    workday: Workday,
    workday_email: Entity<InputState>,
    workday_password: Entity<InputState>,
    /// The box that finds a company to leave out of auto-apply.
    company_search: Entity<InputState>,
    /// Optional Apollo / Hunter API key statuses and inputs for the email finder.
    email_statuses: HashMap<EnrichmentProvider, ProviderStatus>,
    email_keys: HashMap<EnrichmentProvider, Entity<InputState>>,
    /// Shows one section alone, for the first-run guide. `None` shows them all.
    only: Option<Section>,
    panel: Panel,
    /// Whether the selected profile's detail pane is open beside Connections.
    detail_open: bool,
    _subscriptions: Vec<Subscription>,
}

/// A value with a button on each side that moves it down or up.
fn stepper(
    id: &'static str,
    name: &str,
    value: String,
    palette: &Palette,
    cx: &mut Context<Connections>,
    step: fn(&mut Connections, bool, &mut Context<Connections>),
) -> Div {
    let said = format!("{name} {value}");
    h_flex()
        .gap(px(8.))
        .child(
            ui::button(
                SharedString::from(format!("{id}-down")),
                format!("Lower {name}"),
                ui::quiet_face("-", palette),
            )
            .on_click(cx.listener(move |this, _, _, cx| step(this, false, cx))),
        )
        .child(
            ui::caps(value)
                .id(id)
                .test_support()
                .role(gpui_kit::Role::Label)
                .aria_label(said),
        )
        .child(
            ui::button(
                SharedString::from(format!("{id}-up")),
                format!("Raise {name}"),
                ui::quiet_face("+", palette),
            )
            .on_click(cx.listener(move |this, _, _, cx| step(this, true, cx))),
        )
}

impl Connections {
    pub fn new(browser: Entity<Browser>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let background = browser.read(cx).background();
        let label = cx.new(|cx| InputState::new(window, cx).placeholder("Name this profile, such as Work"));
        let token = cx.new(|cx| InputState::new(window, cx).placeholder("Paste your TickTick API token"));
        let client_id = cx.new(|cx| InputState::new(window, cx).placeholder("Client ID"));
        let client_secret = cx.new(|cx| InputState::new(window, cx).placeholder("Client secret"));
        let workday_email = cx.new(|cx| InputState::new(window, cx).placeholder("Workday email"));
        let workday_password = cx.new(|cx| InputState::new(window, cx).placeholder("Workday password"));
        let company_search = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Search to leave a company out")
                .clean_on_escape()
        });
        let models = cx.new(|cx| Models::new(background.clone(), window, cx));
        let answers_file = browser.read(cx).answers_file();
        let voice_file = answers_file
            .as_ref()
            .map(|path| path.with_file_name("voice.json"))
            .or_else(maverick_core::voice_path);
        let database = browser.read(cx).database();
        let answers = cx.new(|cx| AnswersEditor::new(answers_file, database, window, cx));
        let voice = cx.new(|cx| VoiceEditor::new(voice_file, window, cx));
        let mut _subscriptions = vec![
            cx.subscribe_in(&label, window, |this, input, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let name = input.read(cx).value().trim().to_owned();
                    this.rename(name, cx);
                }
            }),
            cx.subscribe_in(&token, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.connect_ticktick(window, cx);
                }
            }),
            cx.subscribe_in(&workday_password, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.save_workday(window, cx);
                }
            }),
            cx.observe(&browser, |_, _, cx| cx.notify()),
            cx.observe(&answers, |_, _, cx| cx.notify()),
            cx.observe(&voice, |_, _, cx| cx.notify()),
            cx.subscribe(&company_search, |_, _, _: &InputEvent, cx| cx.notify()),
        ];
        let mut email_keys = HashMap::new();
        for provider in EnrichmentProvider::ALL {
            let input =
                cx.new(|cx| InputState::new(window, cx).placeholder(format!("Paste your {} API key", provider.name())));
            _subscriptions.push(
                cx.subscribe_in(&input, window, move |this, _, event: &InputEvent, window, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        this.save_email_key(provider, window, cx);
                    }
                }),
            );
            email_keys.insert(provider, input);
        }
        Self {
            browser,
            background,
            accounts_file: google::accounts_path(),
            accounts: Vec::new(),
            client_stored: None,
            selected: None,
            calendars: HashMap::new(),
            working: None,
            problem: None,
            ticktick: TickTick::Reading,
            settings: Settings::current(),
            scope: Scope::default(),
            limits: Limits::default(),
            scope_companies: Vec::new(),
            stats: None,
            quiet: Vec::new(),
            failing: Vec::new(),
            month: Vec::new(),
            counted: std::time::Instant::now(),
            models,
            answers,
            voice,
            label,
            token,
            client_id,
            client_secret,
            workday: Workday::Reading,
            workday_email,
            workday_password,
            company_search,
            email_statuses: HashMap::new(),
            email_keys,
            only: None,
            panel: Panel::Connections,
            detail_open: false,
            _subscriptions,
        }
    }

    /// Shows one section alone, or all of them with `None`.
    pub fn show_only(&mut self, only: Option<Section>, cx: &mut Context<Self>) {
        self.only = only;
        cx.notify();
    }

    /// Saves unsaved edits in the answers editor when finishing Setup.
    pub fn save_answers_if_dirty(&mut self, cx: &mut Context<Self>) {
        self.answers.update(cx, |answers, cx| answers.save_if_dirty(cx));
    }

    /// What the first-run guide reports for each step: true once the step needs nothing more.
    pub fn is_set_up(&self, section: Section, cx: &gpui_kit::App) -> bool {
        match section {
            Section::Models => self.models.read(cx).all_jobs_ready(),
            Section::TickTick => matches!(self.ticktick, TickTick::Ready(_)),
            Section::Google => !self.accounts.is_empty(),
            Section::Chrome => matches!(self.browser.read(cx).state(), BrowserState::Connected { .. }),
            Section::Answers => self.answers.read(cx).is_ready(),
        }
    }

    /// Stores the Google OAuth client the user typed in.
    fn save_client(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.client_id.read(cx).value().trim().to_owned();
        let secret = self.client_secret.read(cx).value().trim().to_owned();
        if id.is_empty() || secret.is_empty() {
            self.problem = Some("Google needs both the client ID and the client secret".to_owned());
            cx.notify();
            return;
        }
        self.client_secret
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.store_client(Client::new(id, Password::new(secret)), cx);
    }

    /// Stores the client in the file the Google Cloud console downloaded: the newest one in
    /// Downloads, or one the user picks when Downloads has none.
    fn use_client_file(&mut self, cx: &mut Context<Self>) {
        let found = self.background.spawn(async { google::downloaded_client_file() });
        cx.spawn(async move |this, cx| {
            let path = match found.await.ok().flatten() {
                Some(path) => Some(path),
                None => {
                    let chosen = this.update(cx, |_, cx| {
                        cx.prompt_for_paths(PathPromptOptions {
                            files: true,
                            directories: false,
                            multiple: false,
                            prompt: Some("Use".into()),
                        })
                    });
                    match chosen {
                        Ok(chosen) => chosen
                            .await
                            .ok()
                            .and_then(Result::ok)
                            .flatten()
                            .and_then(|paths| paths.into_iter().next()),
                        Err(_) => None,
                    }
                }
            };
            let Some(path) = path else {
                return;
            };
            this.update(cx, |this, cx| match Client::from_file(&path) {
                Ok(client) => this.store_client(client, cx),
                Err(error) => {
                    this.problem = Some(error);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn store_client(&mut self, client: Client, cx: &mut Context<Self>) {
        let saved = self.background.spawn(async move { client.save().await });
        cx.spawn(async move |this, cx| {
            let saved = saved.await.map_err(|error| error.to_string()).and_then(|saved| saved);
            this.update(cx, |this, cx| {
                match saved {
                    Ok(()) => {
                        this.client_stored = Some(true);
                        this.problem = None;
                    }
                    Err(error) => this.problem = Some(error),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Reads every connection again.
    pub fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reload_accounts(window, cx);
        self.settings = Settings::current();
        self.reload_scope(cx);
        self.reload_stats(cx);
        self.models.update(cx, |models, cx| models.refresh(window, cx));
        self.answers.update(cx, |answers, cx| answers.refresh(window, cx));
        self.voice.update(cx, |voice, cx| voice.refresh(window, cx));
        for provider in EnrichmentProvider::ALL {
            let looked = self.background.spawn(email::look(provider));
            self.settle_email_provider(provider, looked, window, cx);
        }
        let client = self.background.spawn(Client::stored());
        let workday = self.background.spawn(workday::stored_sign_in());
        let lists = self.background.spawn(async {
            match ticktick::stored_token().await? {
                Some(token) => ticktick::projects(&token).await.map(Some),
                None => Ok(None),
            }
        });
        cx.spawn(async move |this, cx| {
            let stored = matches!(client.await, Ok(Ok(Some(_))));
            let workday = match workday.await {
                Ok(Ok(Some(sign_in))) => Workday::Ready(sign_in.account),
                Ok(Ok(None)) => Workday::None,
                Ok(Err(error)) => Workday::Failed(error),
                Err(error) => Workday::Failed(error.to_string()),
            };
            let ticktick = match lists.await {
                Ok(Ok(Some(lists))) => TickTick::Ready(lists),
                Ok(Ok(None)) => TickTick::NoToken,
                Ok(Err(error)) => TickTick::Failed(error),
                Err(error) => TickTick::Failed(error.to_string()),
            };
            this.update(cx, |this, cx| {
                this.client_stored = Some(stored);
                this.workday = workday;
                this.ticktick = ticktick;
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Reads the auto-apply scope and the companies it can cover.
    fn show_panel(&mut self, panel: Panel, cx: &mut Context<Self>) {
        self.panel = panel;
        if panel == Panel::Stats {
            self.reload_stats(cx);
        }
        cx.notify();
    }

    fn reload_stats(&mut self, cx: &mut Context<Self>) {
        let Some(database) = self.browser.read(cx).database() else {
            return;
        };
        let read = self.background.spawn(async move {
            let now = jiff::Timestamp::now();
            Store::open(&database)
                .and_then(|store| {
                    let today = maverick_core::outreach::pacific_day(now);
                    let stats = store.day_stats(today)?;
                    Ok((
                        stats,
                        store.quiet_sources(now)?,
                        store.failing_questions(now)?,
                        store.applied_by_day(today, DAYS_SHOWN)?,
                    ))
                })
                .map_err(|error| error.to_string())
        });
        cx.spawn(async move |this, cx| {
            let read = read.await.map_err(|error| error.to_string()).and_then(|read| read);
            this.update(cx, |this, cx| {
                this.stats = Some(read.map(|(stats, quiet, failing, month)| {
                    this.quiet = quiet;
                    this.failing = failing;
                    if this.month != month {
                        this.counted = std::time::Instant::now();
                    }
                    this.month = month;
                    stats
                }));
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn reload_scope(&mut self, cx: &mut Context<Self>) {
        let Some(database) = self.browser.read(cx).database() else {
            return;
        };
        self.scope = Scope::load(&database);
        self.limits = Limits::load(&database);
        let scope = self.scope.clone();
        let read = self.background.spawn(async move {
            let store = Store::open(&database).map_err(|error| error.to_string())?;
            let postings = store.postings().map_err(|error| error.to_string())?;
            let decisions = store.decisions().map_err(|error| error.to_string())?;
            Ok::<_, String>(auto::companies(&postings, &decisions, &scope))
        });
        cx.spawn(async move |this, cx| {
            let read = read.await.map_err(|error| error.to_string()).and_then(|read| read);
            this.update(cx, |this, cx| {
                match read {
                    Ok(companies) => this.scope_companies = companies,
                    Err(error) => this.problem = Some(format!("Could not read the companies for auto-apply: {error}")),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Changes the limits and saves them. The next check for jobs reads them again.
    fn change_limits(&mut self, change: impl FnOnce(&mut Limits), cx: &mut Context<Self>) {
        let Some(database) = self.browser.read(cx).database() else {
            return;
        };
        change(&mut self.limits);
        if let Err(error) = self.limits.save(&database) {
            self.problem = Some(format!("Could not save the limits: {error}"));
        }
        let open_tabs = self.limits.open_tabs;
        self.browser
            .update(cx, |browser, cx| browser.set_open_tabs(open_tabs, cx));
        cx.notify();
    }

    /// The limits on what Maverick takes in and on open tabs, each with a way to change it.
    fn limits(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let said = |text: &'static str| ui::serif(text).text_color(palette.muted).max_w(px(620.));
        let days = match self.limits.listing_days {
            1 => "1 day".to_owned(),
            days => format!("{days} days"),
        };
        v_flex()
            .gap(px(10.))
            .child(ui::caps("open tabs").text_color(palette.muted))
            .child(stepper(
                "limit-open-tabs",
                "active application tabs",
                self.limits.open_tabs.to_string(),
                palette,
                cx,
                |this, up, cx| this.change_limits(|limits| limits.step_open_tabs(up), cx),
            ))
            .child(said(
                "This limits tabs Maverick is working on. Tabs in Needs You do not count.",
            ))
            .child(ui::caps("listing age").text_color(palette.muted))
            .child(stepper(
                "limit-listing-days",
                "oldest listing",
                days,
                palette,
                cx,
                |this, up, cx| this.change_limits(|limits| limits.step_listing_days(up), cx),
            ))
            .child(said(
                "How far back Maverick looks for listings. Older ones it then finds count as new, so Auto-apply applies to them.",
            ))
            .child(ui::caps("years of experience").text_color(palette.muted))
            .child(stepper(
                "limit-skip-years",
                "skip jobs that require",
                format!("{}+ years", self.limits.skip_years),
                palette,
                cx,
                |this, up, cx| this.change_limits(|limits| limits.step_skip_years(up), cx),
            ))
            .child(said(
                "Maverick skips jobs that require this many years or more. It applies to jobs scored from now on.",
            ))
    }

    /// Changes the auto-apply scope and saves it.
    fn change_scope(&mut self, change: impl FnOnce(&mut Scope), cx: &mut Context<Self>) {
        let Some(database) = self.browser.read(cx).database() else {
            return;
        };
        change(&mut self.scope);
        self.browser
            .update(cx, |browser, _| browser.restrict_auto_apply(Some(&self.scope)));
        if let Err(error) = self.scope.save(&database) {
            self.problem = Some(format!("Could not save what auto-apply covers: {error}"));
        }
        // The Jobs tab approves and counts by the scope.
        self.browser.update(cx, |_, cx| cx.notify());
        cx.notify();
    }

    /// The platforms and companies auto-apply covers, each a chip to switch on or off.
    fn auto_apply_scope(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let lowest_score = stepper(
            "auto-apply-score",
            "lowest score",
            self.scope.min_score.to_string(),
            palette,
            cx,
            |this, up, cx| this.change_scope(|scope| scope.step_min_score(up), cx),
        );
        let platforms = Platform::ALL.into_iter().map(|platform| {
            let on = self.scope.platforms.contains(&platform);
            let face = if on {
                ui::boxed(platform.name(), palette.ink)
                    .font_weight(FontWeight::SEMIBOLD)
                    .bg(palette.accent)
            } else {
                ui::boxed(platform.name(), palette.faint)
            };
            ui::button(
                SharedString::from(format!("auto-apply-platform-{}", platform.name())),
                format!("auto-apply on {} {}", platform.name(), if on { "on" } else { "off" }),
                face,
            )
            .on_click(cx.listener(move |this, _, _, cx| this.change_scope(|scope| scope.toggle_platform(platform), cx)))
        });
        let left_out: Vec<String> = self.scope.left_out.iter().cloned().collect();
        let left_out_chips = left_out.iter().enumerate().map(|(index, company)| {
            let name = company.clone();
            ui::button(
                ("auto-apply-left-out", index),
                format!("auto-apply at {company} off"),
                ui::boxed(format!("{company} ×"), palette.faint),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.change_scope(|scope| scope.toggle_company(&name), cx)))
        });
        // Typing narrows the waiting companies to the ones the user may want to leave out.
        let query = self.company_search.read(cx).value().trim().to_lowercase();
        let matches = (!query.is_empty()).then(|| {
            self.scope_companies
                .iter()
                .filter(|(company, _)| self.scope.includes_company(company) && company.to_lowercase().contains(&query))
                .take(12)
                .enumerate()
                .map(|(index, (company, count))| {
                    let name = company.clone();
                    ui::button(
                        ("auto-apply-company", index),
                        format!("auto-apply at {company} on"),
                        ui::boxed(format!("{company} {count}"), palette.ink),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.change_scope(|scope| scope.toggle_company(&name), cx);
                        this.company_search
                            .update(cx, |input, cx| input.set_value("", window, cx));
                    }))
                })
                .collect::<Vec<_>>()
        });
        let caption = if left_out.is_empty() {
            "companies · every one"
        } else {
            "companies · every one except"
        };
        v_flex()
            .gap(px(10.))
            .child(ui::caps("lowest score").text_color(palette.muted))
            .child(lowest_score)
            .child(
                ui::serif("Maverick approves postings at this score or higher by itself, unless scoring found something that blocks you. The rest wait for you in the Jobs tab.")
                    .text_color(palette.muted)
                    .max_w(px(620.)),
            )
            .child(ui::caps("platforms").text_color(palette.muted))
            .child(h_flex().w_full().gap(px(4.)).flex_wrap().children(platforms))
            .child(
                ui::serif(
                    "Maverick can submit on Ashby, Greenhouse, Lever, Workday, Eightfold, iCIMS and Oracle Cloud. Other sites may need you to submit.",
                )
                .text_color(palette.muted)
                .max_w(px(620.)),
            )
            .child(ui::caps(caption).text_color(palette.muted))
            .child(h_flex().w_full().gap(px(4.)).flex_wrap().children(left_out_chips))
            .child(
                div()
                    .max_w(px(360.))
                    .child(Input::new(&self.company_search).id("auto-apply-company-search")),
            )
            .children(matches.map(|matches| {
                if matches.is_empty() {
                    ui::serif("No waiting posting is at a company by that name.")
                        .text_color(palette.faint)
                        .into_any_element()
                } else {
                    h_flex()
                        .w_full()
                        .gap(px(4.))
                        .flex_wrap()
                        .children(matches)
                        .into_any_element()
                }
            }))
    }

    fn reload_accounts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let read = self.accounts_file.as_deref().map(google::accounts).transpose();
        match read {
            Ok(accounts) => self.accounts = accounts.unwrap_or_default(),
            Err(error) => self.problem = Some(error),
        }
        let still_there = self
            .selected
            .as_ref()
            .is_some_and(|email| self.accounts.iter().any(|account| &account.email == email));
        if !still_there {
            let first = self.accounts.first().map(|account| account.email.clone());
            self.select(first, window, cx);
        }
    }

    fn select(&mut self, email: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = email.clone();
        let label = self
            .account(email.as_deref())
            .and_then(|account| account.label.clone())
            .unwrap_or_default();
        self.label.update(cx, |input, cx| input.set_value(label, window, cx));
        if let Some(email) = email
            && !self.calendars.contains_key(&email)
        {
            self.load_calendars(email, cx);
        }
        cx.notify();
    }

    fn account(&self, email: Option<&str>) -> Option<&Account> {
        let email = email?;
        self.accounts.iter().find(|account| account.email == email)
    }

    fn load_calendars(&mut self, email: String, cx: &mut Context<Self>) {
        let asked = email.clone();
        let read = self.background.spawn(async move { calendar::calendars(&asked).await });
        cx.spawn(async move |this, cx| {
            let calendars = read.await.map_err(|error| error.to_string()).and_then(|read| read);
            this.update(cx, |this, cx| {
                this.calendars.insert(email, calendars);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Changes the selected account and saves it.
    fn change(&mut self, email: &str, change: impl FnOnce(&mut Account), cx: &mut Context<Self>) {
        let Some(file) = self.accounts_file.clone() else {
            return;
        };
        match google::update(&file, email, change) {
            Ok(_) => self.accounts = google::accounts(&file).unwrap_or_default(),
            Err(error) => self.problem = Some(error),
        }
        cx.notify();
    }

    fn rename(&mut self, name: String, cx: &mut Context<Self>) {
        let Some(email) = self.selected.clone() else {
            return;
        };
        let label = (!name.is_empty()).then_some(name);
        if self.account(Some(&email)).map(|account| &account.label) == Some(&label) {
            return;
        }
        self.change(&email, |account| account.label = label, cx);
    }

    fn toggle_calendar(&mut self, email: &str, id: String, cx: &mut Context<Self>) {
        let primary = match self.calendars.get(email) {
            Some(Ok(calendars)) => calendars
                .iter()
                .find(|calendar| calendar.primary)
                .map(|calendar| calendar.id.clone()),
            _ => None,
        };
        self.change(
            email,
            move |account| {
                if account.calendars.is_empty() {
                    account.calendars.extend(primary);
                }
                if let Some(at) = account.calendars.iter().position(|chosen| *chosen == id) {
                    account.calendars.remove(at);
                } else {
                    account.calendars.push(id);
                }
            },
            cx,
        );
    }

    /// Signs an account in through the browser: a new one, or `email` again.
    fn sign_in(&mut self, email: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(file) = self.accounts_file.clone() else {
            return;
        };
        self.working = Some(match &email {
            Some(email) => format!("signing in to {email} in your browser"),
            None => "signing in to a new account in your browser".to_owned(),
        });
        self.problem = None;
        cx.notify();
        let signed = self.background.spawn(async move {
            let client = Client::stored()
                .await?
                .ok_or("Google needs an OAuth client first; see the steps under Google")?;
            google::connect(&client, &file, |url| {
                let _ = std::process::Command::new("/usr/bin/open").arg(url).status();
            })
            .await
        });
        cx.spawn_in(window, async move |this, cx| {
            let signed = signed
                .await
                .map_err(|error| error.to_string())
                .and_then(|signed| signed);
            this.update_in(cx, |this, window, cx| {
                this.working = None;
                match signed {
                    Ok(account) => {
                        this.calendars.remove(&account.email);
                        this.reload_accounts(window, cx);
                        this.detail_open = true;
                        this.select(Some(account.email), window, cx);
                    }
                    Err(error) => this.problem = Some(error),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn disconnect(&mut self, email: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(file) = self.accounts_file.clone() else {
            return;
        };
        self.working = Some(format!("disconnecting {email}"));
        cx.notify();
        let gone = email.clone();
        let done = self
            .background
            .spawn(async move { google::disconnect(&file, &gone).await });
        cx.spawn_in(window, async move |this, cx| {
            let done = done.await.map_err(|error| error.to_string()).and_then(|done| done);
            this.update_in(cx, |this, window, cx| {
                this.working = None;
                if let Err(error) = done {
                    this.problem = Some(error);
                }
                this.calendars.remove(&email);
                this.reload_accounts(window, cx);
            })
            .ok();
        })
        .detach();
    }

    fn settle_email_provider(
        &mut self,
        provider: EnrichmentProvider,
        status: tokio::task::JoinHandle<ProviderStatus>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.spawn_in(window, async move |this, cx| {
            let status = status
                .await
                .unwrap_or_else(|error| ProviderStatus::Failed(error.to_string()));
            this.update(cx, |this, cx| {
                this.email_statuses.insert(provider, status);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn save_email_key(&mut self, provider: EnrichmentProvider, window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.email_keys.get(&provider) else {
            return;
        };
        let key = input.read(cx).value().trim().to_owned();
        if key.is_empty() {
            return;
        }
        input.update(cx, |input, cx| input.set_value("", window, cx));
        self.email_statuses
            .insert(provider, ProviderStatus::Present("checking the key".to_owned()));
        cx.notify();
        let saved = self.background.spawn(async move {
            match email::save_key(provider, &Password::new(key)).await {
                Ok(()) => email::check(provider).await,
                Err(error) => ProviderStatus::Failed(error),
            }
        });
        self.settle_email_provider(provider, saved, window, cx);
    }

    fn test_email_key(&mut self, provider: EnrichmentProvider, window: &mut Window, cx: &mut Context<Self>) {
        self.email_statuses
            .insert(provider, ProviderStatus::Present("testing".to_owned()));
        cx.notify();
        let checked = self.background.spawn(email::check(provider));
        self.settle_email_provider(provider, checked, window, cx);
    }

    fn forget_email_key(&mut self, provider: EnrichmentProvider, window: &mut Window, cx: &mut Context<Self>) {
        let forgot = self.background.spawn(async move {
            match email::forget_key(provider).await {
                Ok(()) => ProviderStatus::Missing("no key".to_owned()),
                Err(error) => ProviderStatus::Failed(error),
            }
        });
        self.settle_email_provider(provider, forgot, window, cx);
    }

    fn email_finder(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let ready = EnrichmentProvider::ALL
            .iter()
            .filter(|provider| {
                matches!(
                    self.email_statuses.get(provider),
                    Some(ProviderStatus::Ready(_) | ProviderStatus::Present(_))
                )
            })
            .count();
        let mut section = v_flex()
            .gap(px(10.))
            .child(
                h_flex()
                    .justify_between()
                    .child(heading(
                        "email-finder-heading",
                        format!("email finder · {ready} API key{}", if ready == 1 { "" } else { "s" }),
                        palette.muted,
                    ))
                    .child(ui::caps("keys stay in the keychain").text_color(palette.faint)),
            )
            .child(
                ui::serif(
                    "Free sources (hiring-post text, LinkedIn Connections.csv, LinkedIn Contact Info, GitHub, and \
                     company patterns) run without a key. Add an optional Apollo or Hunter API key for higher-accuracy \
                     verified work emails.",
                )
                .text_color(palette.muted)
                .max_w(px(620.)),
            );
        for provider in EnrichmentProvider::ALL {
            let status = self.email_statuses.get(&provider);
            let (label, signal) = match status {
                None => ("looking".to_owned(), Signal::Model),
                Some(ProviderStatus::Ready(detail)) => (detail.clone(), Signal::Done),
                Some(ProviderStatus::Present(detail)) => (detail.clone(), Signal::Model),
                Some(ProviderStatus::Missing(detail)) => (detail.clone(), Signal::Yours),
                Some(ProviderStatus::Failed(detail)) => (detail.clone(), Signal::Failed),
            };
            let has_key = matches!(status, Some(ProviderStatus::Ready(_) | ProviderStatus::Present(_)));
            let id = provider.id();
            let mut row = v_flex()
                .gap(px(6.))
                .p(px(12.))
                .rounded(px(2.))
                .border_1()
                .border_color(palette.line)
                .bg(palette.surface)
                .child(
                    h_flex()
                        .justify_between()
                        .gap(px(8.))
                        .child(ui::serif(provider.name()).text_color(palette.ink))
                        .child(status_line(
                            match provider {
                                EnrichmentProvider::Apollo => "apollo-status",
                                EnrichmentProvider::Hunter => "hunter-status",
                            },
                            &label,
                            palette.signal(signal),
                        )),
                );
            if has_key {
                row = row.child(
                    h_flex()
                        .gap(px(8.))
                        .child(
                            ui::button(
                                SharedString::from(format!("test-{id}-key")),
                                format!("Test {} API key", provider.name()),
                                ui::quiet_face("test", palette),
                            )
                            .on_click(
                                cx.listener(move |this, _, window, cx| this.test_email_key(provider, window, cx)),
                            ),
                        )
                        .child(
                            ui::button(
                                SharedString::from(format!("forget-{id}-key")),
                                format!("Forget {} API key", provider.name()),
                                ui::quiet_face("forget", palette),
                            )
                            .on_click(
                                cx.listener(move |this, _, window, cx| this.forget_email_key(provider, window, cx)),
                            ),
                        ),
                );
            } else if let Some(input) = self.email_keys.get(&provider) {
                row = row
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(input)
                                        .id(SharedString::from(format!("{id}-key-input")))
                                        .mask_toggle(),
                                ),
                            )
                            .child(
                                ui::button(
                                    SharedString::from(format!("save-{id}-key")),
                                    format!("Save {} API key", provider.name()),
                                    ui::quiet_face("save", palette),
                                )
                                .on_click(
                                    cx.listener(move |this, _, window, cx| this.save_email_key(provider, window, cx)),
                                ),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(palette.faint)
                            .child(provider.help()),
                    );
            }
            section = section.child(row);
        }
        section
    }

    fn connect_ticktick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let token = self.token.read(cx).value().trim().to_owned();
        if token.is_empty() {
            return;
        }
        self.token.update(cx, |input, cx| input.set_value("", window, cx));
        self.ticktick = TickTick::Reading;
        cx.notify();
        let checked = self.background.spawn(async move {
            let token = Password::new(token);
            // A token TickTick refuses is not worth keeping.
            let lists = ticktick::projects(&token).await?;
            ticktick::save_token(&token).await?;
            Ok::<_, String>(lists)
        });
        cx.spawn(async move |this, cx| {
            let ticktick = match checked.await {
                Ok(Ok(lists)) => TickTick::Ready(lists),
                Ok(Err(error)) => TickTick::Failed(error),
                Err(error) => TickTick::Failed(error.to_string()),
            };
            this.update(cx, |this, cx| {
                this.ticktick = ticktick;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn forget_ticktick(&mut self, cx: &mut Context<Self>) {
        let forgot = self.background.spawn(ticktick::forget_token());
        cx.spawn(async move |this, cx| {
            let ticktick = match forgot.await {
                Ok(Ok(())) => TickTick::NoToken,
                Ok(Err(error)) => TickTick::Failed(error),
                Err(error) => TickTick::Failed(error.to_string()),
            };
            this.update(cx, |this, cx| {
                this.ticktick = ticktick;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn save_workday(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let email = self.workday_email.read(cx).value().trim().to_owned();
        let password = self.workday_password.read(cx).value().to_owned();
        if email.is_empty() || password.is_empty() {
            self.workday = Workday::Failed("Workday needs both an email and a password".to_owned());
            cx.notify();
            return;
        }
        self.workday_password
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.workday = Workday::Reading;
        cx.notify();
        let saved_email = email.clone();
        let saved = self
            .background
            .spawn(async move { workday::save_sign_in(&email, &Password::new(password)).await });
        cx.spawn(async move |this, cx| {
            let workday = match saved.await {
                Ok(Ok(())) => Workday::Ready(saved_email),
                Ok(Err(error)) => Workday::Failed(error),
                Err(error) => Workday::Failed(error.to_string()),
            };
            this.update(cx, |this, cx| {
                this.workday = workday;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn forget_workday(&mut self, cx: &mut Context<Self>) {
        let forgot = self.background.spawn(workday::forget_sign_in());
        cx.spawn(async move |this, cx| {
            let workday = match forgot.await {
                Ok(Ok(())) => Workday::None,
                Ok(Err(error)) => Workday::Failed(error),
                Err(error) => Workday::Failed(error.to_string()),
            };
            this.update(cx, |this, cx| {
                this.workday = workday;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn workday(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let (status, signal) = match &self.workday {
            Workday::Reading => ("reading".to_owned(), Signal::Model),
            Workday::None => ("not set".to_owned(), Signal::Yours),
            Workday::Ready(email) => (format!("saved · {email}"), Signal::Done),
            Workday::Failed(_) => ("could not save".to_owned(), Signal::Failed),
        };
        let mut section = v_flex()
            .gap(px(10.))
            .child(
                h_flex()
                    .justify_between()
                    .child(heading("workday-heading", "workday".to_owned(), palette.muted))
                    .child(status_line("workday-status", &status, palette.signal(signal))),
            )
            .child(
                ui::serif(
                    "One email and password Maverick uses to sign in to employer Workday sites. Kept in the macOS Keychain.",
                )
                .text_color(palette.muted)
                .max_w(px(620.)),
            );
        if let Workday::Failed(error) = &self.workday {
            section = section.child(ui::serif(error.clone()).text_color(palette.signal(Signal::Failed)));
        }
        match &self.workday {
            Workday::Reading => section,
            Workday::Ready(_) => section.child(
                h_flex().child(
                    ui::button(
                        "forget-workday",
                        "Forget Workday sign-in",
                        ui::quiet_face("forget", palette),
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.forget_workday(cx))),
                ),
            ),
            Workday::None | Workday::Failed(_) => section.child(
                h_flex()
                    .gap(px(8.))
                    .max_w(px(620.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.workday_email).id("workday-email")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.workday_password).id("workday-password").mask_toggle()),
                    )
                    .child(
                        ui::button(
                            "save-workday",
                            "Save Workday sign-in",
                            ui::primary_face("save", Some("enter"), palette),
                        )
                        .on_click(cx.listener(|this, _, window, cx| this.save_workday(window, cx))),
                    ),
            ),
        }
    }

    fn change_settings(&mut self, change: impl FnOnce(&mut Settings), cx: &mut Context<Self>) {
        change(&mut self.settings);
        if let Some(file) = ticktick::settings_path()
            && let Err(error) = self.settings.save(&file)
        {
            self.problem = Some(error);
        }
        cx.notify();
    }

    #[cfg(test)]
    pub fn models(&self) -> Entity<Models> {
        self.models.clone()
    }

    #[cfg(test)]
    pub fn show(&mut self, accounts: Vec<Account>, ticktick: TickTick, window: &mut Window, cx: &mut Context<Self>) {
        self.accounts_file = None;
        self.accounts = accounts;
        self.client_stored = Some(true);
        self.ticktick = ticktick;
        let first = self.accounts.first().map(|account| account.email.clone());
        self.selected = first.clone();
        if let Some(email) = first {
            self.calendars.insert(email, Ok(Vec::new()));
        }
        self.select(self.selected.clone(), window, cx);
    }
}

impl Render for Connections {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Palette::of(cx);
        let available = window.viewport_size().width - ui::DIVIDER_WIDTH;
        let detail_max = (available * 0.62).clamp(px(280.), px(700.));
        let detail_width = Pane::ProfileDetail
            .width(cx)
            .unwrap_or(DETAIL_WIDTH)
            .clamp(px(280.), detail_max);
        let status = v_flex()
            .gap(px(6.))
            .children(
                self.working
                    .clone()
                    .map(|working| ui::caps(working).text_color(palette.signal(Signal::Model))),
            )
            .children(
                self.problem
                    .clone()
                    .map(|problem| ui::serif(problem).text_color(palette.signal(Signal::Failed))),
            );
        let content = |id: &'static str| {
            v_flex()
                .id(id)
                .flex_1()
                .min_w_0()
                .h_full()
                .overflow_y_scroll()
                .px(px(28.))
                .py(px(20.))
                .gap(px(22.))
        };
        // The first-run guide shows one section at a time, with no panels around it.
        // The answers editor scrolls by itself, so its save bar stays in view.
        if self.only == Some(Section::Answers) {
            return self.answers.clone().into_any_element();
        }
        if let Some(only) = self.only {
            return h_flex()
                .size_full()
                .items_start()
                .child(
                    content("connections")
                        .child(status)
                        .child(self.section(only, &palette, cx)),
                )
                .children((only == Section::Google).then(|| self.detail(DETAIL_WIDTH, &palette, cx)))
                .into_any_element();
        }
        let page = match self.panel {
            Panel::Connections => {
                let mut page = content("connections").child(status);
                for (index, part) in [Section::Google, Section::TickTick, Section::Chrome]
                    .into_iter()
                    .enumerate()
                {
                    if index > 0 {
                        page = page.child(rule(&palette));
                    }
                    page = page.child(self.section(part, &palette, cx));
                }
                page.child(rule(&palette))
                    .child(self.email_finder(&palette, cx))
                    .child(rule(&palette))
                    .child(self.workday(&palette, cx))
            }
            Panel::Models => content("models-page")
                .child(status)
                .child(self.section(Section::Models, &palette, cx)),
            Panel::Answers => editor_page(
                "answers-page",
                "Your answers",
                "What Maverick fills in on applications, and what it scores jobs against.",
                status,
                self.answers.clone(),
                &palette,
            ),
            Panel::Voice => editor_page(
                "voice-page",
                "Your voice",
                "How you write, so that what Maverick drafts sounds like you.",
                status,
                self.voice.clone(),
                &palette,
            ),
            Panel::Resumes => content("resumes-page")
                .child(status)
                .child(Library::shared(self.browser.read(cx).database(), cx)),
            Panel::AutoApply => content("auto-apply-page")
                .child(status)
                .child(self.auto_apply(&palette, cx)),
            Panel::Stats => content("stats-page").child(self.stats_panel(&palette)),
        };
        let detail_open = self.panel == Panel::Connections && self.detail_open && self.selected.is_some();
        h_flex()
            .size_full()
            .items_start()
            .child(self.rail(&palette, cx))
            .child(page)
            .children(detail_open.then(|| {
                ui::pane_divider(
                    Pane::ProfileDetail,
                    detail_width,
                    px(280.)..=detail_max,
                    true,
                    &palette,
                    cx,
                )
            }))
            .children(detail_open.then(|| self.detail(detail_width, &palette, cx)))
            .into_any_element()
    }
}

/// A panel whose editor scrolls by itself, under a title that stays in view.
fn editor_page(
    id: &'static str,
    title: &'static str,
    says: &'static str,
    status: Div,
    editor: impl IntoElement,
    palette: &Palette,
) -> gpui_kit::Stateful<Div> {
    v_flex()
        .id(id)
        .flex_1()
        .min_w_0()
        .h_full()
        .child(
            v_flex()
                .flex_none()
                .px(px(28.))
                .pt(px(20.))
                .gap(px(2.))
                .child(ui::serif(title).text_size(px(22.)).line_height(px(28.)))
                .child(ui::serif(says).text_color(palette.muted))
                .child(status),
        )
        .child(div().flex_1().min_h_0().child(editor))
}

impl Connections {
    fn section(&self, section: Section, palette: &Palette, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        match section {
            Section::Google => self.google(palette, cx).into_any_element(),
            Section::TickTick => self.ticktick(palette, cx).into_any_element(),
            Section::Models => self.models.clone().into_any_element(),
            Section::Chrome => self.chrome(palette, cx).into_any_element(),
            Section::Answers => self.answers.clone().into_any_element(),
        }
    }

    /// The list of Settings panels down the left side, with the way back to the first-run guide.
    fn rail(&self, palette: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let panels = Panel::ALL.map(|shows| {
            let on = self.panel == shows;
            let unsaved = match shows {
                Panel::Answers => self.answers.read(cx).has_unsaved(cx),
                Panel::Voice => self.voice.read(cx).has_unsaved(cx),
                _ => false,
            };
            let ink = palette.ink;
            let accent = palette.accent;
            let base = h_flex()
                .gap(px(8.))
                .px(px(9.))
                .py(px(6.))
                .rounded(px(2.))
                .border_1()
                .child(ui::square(if unsaved {
                    palette.signal(Signal::Yours)
                } else if on {
                    palette.signal(Signal::Done)
                } else {
                    gpui_kit::transparent_black()
                }))
                .child(
                    ui::caps(shows.name())
                        .text_color(if on { palette.ink } else { palette.muted })
                        .font_weight(if on { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM }),
                );
            let face = if on {
                base.border_color(palette.line).bg(accent)
            } else {
                base.border_color(gpui_kit::transparent_black())
                    .hover(move |face| face.text_color(ink).bg(accent.opacity(0.6)))
            };
            ui::button(
                SharedString::from(format!("settings-{}", shows.id())),
                format!(
                    "Show {}{}",
                    shows.name(),
                    if unsaved { ", unsaved changes" } else { "" }
                ),
                face,
            )
            .on_click(cx.listener(move |this, _, _, cx| this.show_panel(shows, cx)))
        });
        v_flex()
            .flex_none()
            .w(px(168.))
            .h_full()
            .bg(palette.surface)
            .px(px(14.))
            .py(px(20.))
            .gap(px(4.))
            .border_r_1()
            .border_color(palette.line)
            .children(panels)
            .child(div().flex_1())
            .child(
                ui::button(
                    "run-setup",
                    "Run setup again",
                    ui::quiet_face("run setup again", palette),
                )
                .on_click(cx.listener(|_, _, _, cx| cx.emit(OpenSetup))),
            )
            .child(
                div()
                    .px(px(9.))
                    .pt(px(6.))
                    .child(heading("app-version", VERSION.to_owned(), palette.muted)),
            )
    }

    /// The steps to make an OAuth client in the Google Cloud console, each with a link to its page.
    fn google_client_guide(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let steps = GOOGLE_CLIENT_STEPS.iter().enumerate().map(|(index, (text, url))| {
            h_flex()
                .items_start()
                .gap_3()
                .child(
                    ui::caps(format!("{}", index + 1))
                        .w(px(14.))
                        .pt(px(2.))
                        .text_color(palette.faint),
                )
                .child(ui::serif(*text).flex_1().min_w_0().text_color(palette.muted))
                .child(
                    ui::button(
                        ("google-step", index),
                        format!("Open step {}", index + 1),
                        ui::quiet_face("open", palette),
                    )
                    .on_click(move |_, _, cx| cx.open_url(url)),
                )
        });
        v_flex()
            .gap(px(10.))
            .max_w(px(680.))
            .child(
                ui::serif(
                    "Google needs an OAuth client of your own before the first profile. It takes about five \
                     minutes in the Google Cloud console, signed in as any Google account.",
                )
                .text_color(palette.muted),
            )
            .children(steps)
            .child(
                h_flex()
                    .gap(px(8.))
                    .items_center()
                    .child(
                        ui::button(
                            "use-client-file",
                            "Use the downloaded client file",
                            ui::primary_face("use downloaded file", None, palette),
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.use_client_file(cx))),
                    )
                    .child(
                        ui::caps("the newest client_secret file in Downloads; you can delete it after")
                            .text_color(palette.faint),
                    ),
            )
            .child(ui::caps("or paste the client ID and secret").text_color(palette.faint))
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.client_id).id("client-id")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.client_secret).id("client-secret").mask_toggle()),
                    )
                    .child(
                        ui::button("save-client", "Save the Google client", ui::quiet_face("save", palette))
                            .on_click(cx.listener(|this, _, window, cx| this.save_client(window, cx))),
                    ),
            )
    }

    fn google(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let count = self.accounts.len();
        let full = count >= MOST_ACCOUNTS;
        let add = (!full && self.client_stored == Some(true) && self.working.is_none()).then(|| {
            ui::button(
                "add-account",
                "Add a Google account",
                ui::primary_face("+ add account", None, palette),
            )
            .on_click(cx.listener(|this, _, window, cx| this.sign_in(None, window, cx)))
        });
        let mut section = v_flex().gap(px(8.)).child(
            h_flex()
                .justify_between()
                .child(heading(
                    "google-count",
                    format!("Google · {count} of {MOST_ACCOUNTS}"),
                    palette.muted,
                ))
                .children(add),
        );
        if self.client_stored == Some(false) {
            section = section.child(self.google_client_guide(palette, cx));
        }
        for account in &self.accounts {
            section = section.child(self.profile_row(account, palette, cx));
        }
        if !full {
            let left = MOST_ACCOUNTS - count;
            let words = if left == 1 {
                "1 more account can be connected".to_owned()
            } else {
                format!("{left} more accounts can be connected")
            };
            section = section.child(
                div()
                    .px(px(14.))
                    .py(px(10.))
                    .border_1()
                    .border_dashed()
                    .border_color(palette.line)
                    .child(ui::caps(words).text_color(palette.faint)),
            );
        }
        section
    }

    fn profile_row(&self, account: &Account, palette: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = self.selected.as_deref() == Some(&account.email);
        let done = palette.signal(Signal::Done);
        let mut uses = Vec::new();
        if account.can(google::CALENDAR_READ) || account.can(google::CALENDAR_EVENTS) {
            uses.push(ui::chip(Signal::Done, "calendar", palette));
        }
        if account.adds_blocks {
            uses.push(ui::boxed("new blocks go here", palette.ink));
        }
        let (status, signal) = if account.needs_sign_in() {
            ("sign in again", Signal::Yours)
        } else {
            ("connected", Signal::Done)
        };
        let name = account.label.clone().unwrap_or_else(|| "unnamed".to_owned());
        let email = account.email.clone();
        let mut row = h_flex()
            .id(SharedString::from(format!("profile-{}", account.email)))
            .test_support()
            .role(gpui_kit::Role::Button)
            .aria_label(format!("{} · {} · {status}", account.name(), account.email))
            .relative()
            .gap(px(14.))
            .px(px(14.))
            .py(px(12.))
            .rounded(px(2.))
            .border_1()
            .border_color(palette.line)
            .bg(palette.surface)
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                // A second click on the open profile closes its pane.
                let open = this.detail_open && this.selected.as_deref() == Some(email.as_str());
                this.detail_open = !open;
                this.select(Some(email.clone()), window, cx);
            }));
        if selected {
            row = row.children(ui::brackets(palette.ink));
        }
        row.child(
            div()
                .w(px(110.))
                .flex_none()
                .font_family(ui::DOTS)
                .font_weight(FontWeight::BLACK)
                .text_size(px(18.))
                .text_color(if account.label.is_some() {
                    palette.ink
                } else {
                    palette.faint
                })
                .child(name.to_uppercase()),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(4.))
                .child(ui::serif(account.email.clone()))
                .child(h_flex().gap(px(6.)).children(uses)),
        )
        .child(
            h_flex()
                .flex_none()
                .gap(px(6.))
                .child(ui::square(palette.signal(signal)))
                .child(ui::caps(status).text_color(if signal == Signal::Done {
                    done
                } else {
                    palette.signal(signal)
                })),
        )
    }

    fn ticktick(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let (status, signal) = match &self.ticktick {
            TickTick::Reading => ("reading".to_owned(), Signal::Model),
            TickTick::NoToken => ("not connected".to_owned(), Signal::Yours),
            TickTick::Failed(_) => ("could not connect".to_owned(), Signal::Failed),
            TickTick::Ready(lists) => (format!("connected · {} lists", lists.len()), Signal::Done),
        };
        let mut section = v_flex().gap(px(10.)).child(
            h_flex()
                .justify_between()
                .child(heading("ticktick-heading", "TickTick".to_owned(), palette.muted))
                .child(status_line("ticktick-status", &status, palette.signal(signal))),
        );
        match &self.ticktick {
            TickTick::NoToken | TickTick::Failed(_) => {
                if let TickTick::Failed(error) = &self.ticktick {
                    section = section.child(ui::serif(error.clone()).text_color(palette.signal(Signal::Failed)));
                }
                section = section
                    .child(
                        ui::serif("In TickTick on the web, open Settings, then Account, then API Token. Create a token and paste it here.")
                            .text_color(palette.muted)
                            .max_w(px(620.)),
                    )
                    .child(
                        h_flex()
                            .gap(px(10.))
                            .child(div().flex_1().max_w(px(420.)).child(Input::new(&self.token).id("ticktick-token").mask_toggle()))
                            .child(
                                ui::button("connect-ticktick", "Connect TickTick", ui::primary_face("connect", Some("enter"), palette))
                                    .on_click(cx.listener(|this, _, window, cx| this.connect_ticktick(window, cx))),
                            ),
                    );
            }
            TickTick::Reading => {}
            TickTick::Ready(lists) => {
                let mut all = vec![Project {
                    id: "inbox".into(),
                    name: "Inbox".into(),
                    closed: false,
                }];
                all.extend(lists.iter().filter(|list| !list.closed).cloned());
                let default = self.settings.default_list.clone().unwrap_or_else(|| "inbox".to_owned());
                let rows = all.into_iter().enumerate().map(|(index, list)| {
                    let is_default = list.id == default;
                    let shown = self.settings.shows(&list.id);
                    let (pick, show) = (list.id.clone(), list.id.clone());
                    h_flex()
                        .gap(px(14.))
                        .py(px(3.))
                        .child(
                            ui::button(
                                ("default-list", index),
                                format!("New tasks go to {}", list.name),
                                radio(is_default, palette),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let pick = (pick != "inbox").then(|| pick.clone());
                                this.change_settings(|settings| settings.default_list = pick, cx);
                            })),
                        )
                        .child(
                            ui::button(
                                ("show-list", index),
                                format!("Mav shows {}", list.name),
                                checkbox(shown, palette),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let id = show.clone();
                                this.change_settings(|settings| settings.set_shown(&id, !shown), cx);
                            })),
                        )
                        .child(ui::serif(list.name.clone()).text_size(px(14.)))
                });
                section = section
                    .child(ui::caps("circle: new tasks go here · square: mav shows the list").text_color(palette.faint))
                    .children(rows)
                    .child(
                        h_flex().pt(px(4.)).child(
                            ui::button(
                                "forget-ticktick",
                                "Disconnect TickTick",
                                ui::quiet_face("disconnect", palette),
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.forget_ticktick(cx))),
                        ),
                    );
            }
        }
        let minutes = self.browser.read(cx).idle_minutes;
        let mut choices = h_flex().gap_2();
        for value in maverick_core::runner::IDLE_MINUTES {
            let label = if value == 0 {
                "Never".to_owned()
            } else {
                format!("{value} min")
            };
            let face = if value == minutes {
                ui::primary_face(&label, None, palette)
            } else {
                ui::quiet_face(&label, palette)
            };
            choices = choices.child(
                ui::button(("needs-you-timeout", value), label, face).on_click(cx.listener(move |this, _, _, cx| {
                    this.browser
                        .update(cx, |browser, cx| browser.set_idle_minutes(value, cx));
                })),
            );
        }
        section
            .child(ui::caps("Needs You · unload inactive tabs after").text_color(palette.muted))
            .child(choices)
            .child(
                ui::serif(
                    "Maverick fills a form again when you open its tab. The tab in front and applications that may \
                     already be sent stay loaded.",
                )
                .text_color(palette.muted),
            )
    }

    /// The auto-apply switch. Without a data directory there is nothing to switch.
    /// Today's counts: postings found by source and what became of them, and the same for hiring posts.
    fn stats_panel(&self, palette: &Palette) -> Div {
        let today = maverick_core::outreach::pacific_day(jiff::Timestamp::now());
        let panel = v_flex().gap(px(10.)).child(heading(
            "stats-heading",
            format!("Stats · today, {}", today.strftime("%b %-d")),
            palette.muted,
        ));
        let stats = match &self.stats {
            None => return panel.child(ui::serif("Reading…").text_color(palette.faint)),
            Some(Err(error)) => {
                return panel.child(
                    ui::serif(format!("Could not read today's counts: {error}"))
                        .text_color(palette.signal(Signal::Failed)),
                );
            }
            Some(Ok(stats)) => stats,
        };
        let quiet = self.quiet.iter().enumerate().map(|(index, quiet)| {
            let words = format!(
                "No new postings from {} since {}.",
                quiet.source,
                ui::pacific_time(quiet.last)
            );
            (("quiet-source", index), words)
        });
        let failing = self.failing.iter().enumerate().map(|(index, failing)| {
            let words = format!(
                "{} failed at the first try on {} {} forms this week. This may be a fault in Maverick.",
                failing.title, failing.forms, failing.system
            );
            (("failing-question", index), words)
        });
        let warnings = quiet.chain(failing).map(|(id, words)| {
            h_flex()
                .id(id)
                .test_support()
                .aria_label(words.clone())
                .gap(px(10.))
                .px(px(12.))
                .py(px(9.))
                .border_1()
                .border_color(palette.signal(Signal::Failed).opacity(0.4))
                .child(ui::square(palette.signal(Signal::Failed)))
                .child(ui::serif(words).text_color(palette.ink))
        });
        let panel = panel.children(warnings);
        let sources: Vec<(String, u32)> = if stats.jobs_by_source.is_empty() {
            vec![("none yet".into(), 0)]
        } else {
            stats.jobs_by_source.clone()
        };
        let jobs = stat_column(
            "stats-jobs",
            "jobs found",
            stats.jobs_found(),
            vec![
                ("from", sources),
                (
                    "then",
                    vec![
                        ("approved".into(), stats.approved),
                        ("skipped".into(), stats.skipped),
                        ("applied".into(), stats.applied),
                        ("errors".into(), stats.errors),
                    ],
                ),
            ],
            palette,
        );
        let posts = stat_column(
            "stats-posts",
            "posts found",
            stats.posts_found,
            vec![
                (
                    "now",
                    vec![
                        ("in found".into(), stats.posts_in_found),
                        ("have a note".into(), stats.posts_with_note),
                        ("poster elsewhere".into(), stats.posts_poster_elsewhere),
                        ("skipped by rules".into(), stats.posts_skipped),
                        ("rejected by you".into(), stats.posts_rejected_by_you),
                    ],
                ),
                (
                    "notes",
                    vec![
                        ("drafted".into(), stats.post_drafts),
                        ("sent".into(), stats.post_notes_sent),
                    ],
                ),
            ],
            palette,
        );
        let applied: u32 = self.month.iter().sum();
        let said = format!("{applied} applied in the last {} days", self.month.len());
        let month = h_flex()
            .id("stats-month")
            .test_support()
            .role(gpui_kit::Role::Label)
            .aria_label(said.clone())
            .items_center()
            .gap(px(12.))
            .child(month::strip(
                &self.month,
                self.counted.elapsed().as_secs_f32(),
                *palette,
            ))
            .child(ui::caps(said).text_color(palette.muted));
        panel
            .children((!self.month.is_empty()).then_some(month))
            .child(h_flex().items_start().gap(px(40.)).flex_wrap().child(jobs).child(posts))
    }

    fn auto_apply(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let database = self.browser.read(cx).database();
        let on = database.as_deref().is_some_and(maverick_core::auto::is_on);
        let state = if on { "on" } else { "off" };
        let explained = "With Auto-apply on, Maverick applies on its own to each new posting it finds that \
             scores high enough with nothing blocking it, on the platforms and at the companies below. It fills the form and presses Submit, \
             and leaves the tab for you when something needs your answer. Postings found before you turned it on \
             wait until you press Apply to backlog in the Jobs tab, or approve them yourself. LinkedIn messages \
             always need your approval.";
        v_flex()
            .gap(px(10.))
            .child(
                h_flex()
                    .justify_between()
                    .child(ui::caps("auto-apply").text_color(palette.muted))
                    .child(status_line(
                        "auto-apply-status",
                        state,
                        palette.signal(if on { Signal::Done } else { Signal::Yours }),
                    )),
            )
            .child(
                div()
                    .id("auto-apply-switch")
                    .test_support()
                    .role(gpui_kit::Role::Button)
                    .aria_label(format!("auto-apply {state}"))
                    .cursor_pointer()
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .child(checkbox(on, palette))
                            .child(ui::serif("Apply to new jobs without asking me")),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let Some(database) = this.browser.read(cx).database() else {
                            return;
                        };
                        if on {
                            this.browser.update(cx, |browser, _| browser.restrict_auto_apply(None));
                        }
                        if let Err(error) = maverick_core::auto::set_on(&database, !on) {
                            this.problem = Some(format!("Could not save the auto-apply choice: {error}"));
                        }
                        // The Jobs tab shows the backlog and approves only while it is on.
                        this.browser.update(cx, |_, cx| cx.notify());
                        cx.notify();
                    })),
            )
            .child(ui::serif(explained).text_color(palette.muted).max_w(px(620.)))
            .child(self.auto_apply_scope(palette, cx))
            .child(self.limits(palette, cx))
    }

    fn chrome(&self, palette: &Palette, cx: &mut Context<Self>) -> Div {
        let (chrome, chrome_signal) = match self.browser.read(cx).state() {
            BrowserState::Connected { tabs } => (format!("connected · {} tabs", tabs.len()), Signal::Done),
            BrowserState::Disconnected => ("not connected".to_owned(), Signal::Yours),
        };
        let mut section = v_flex().gap(px(10.)).child(
            h_flex()
                .justify_between()
                .child(ui::caps("chrome").text_color(palette.muted))
                .child(status_line("chrome-status", &chrome, palette.signal(chrome_signal))),
        );
        if chrome_signal != Signal::Done {
            section = section.child(
                ui::serif(
                    "Maverick fills forms through its browser extension. Open chrome://extensions in Chrome \
                     or any Chromium browser (Arc, Brave, Vivaldi, Edge), turn on Developer mode, then drag \
                     the extension folder onto that page. If it is already loaded, Chrome reconnects \
                     within 30 seconds.",
                )
                .text_color(palette.muted)
                .max_w(px(620.)),
            );
            match self.browser.read(cx).extension_dir() {
                Ok(dir) => {
                    let folder = dir.to_owned();
                    section = section.child(
                        h_flex()
                            .gap_3()
                            .p_2()
                            .max_w(px(620.))
                            .border_1()
                            .border_color(palette.line)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(11.))
                                    .text_color(palette.muted)
                                    .child(SharedString::from(folder.display().to_string())),
                            )
                            .child(
                                ui::button(
                                    "settings-show-extension-folder",
                                    "Show folder",
                                    ui::primary_face("show folder", None, palette),
                                )
                                .on_click(move |_, _, cx| cx.reveal_path(&folder)),
                            ),
                    );
                }
                Err(error) => {
                    let error = error.to_owned();
                    section = section.child(
                        div()
                            .id("settings-extension-error")
                            .test_support()
                            .aria_label(error.clone())
                            .child(
                                ui::serif(error)
                                    .text_color(palette.signal(Signal::Failed))
                                    .max_w(px(620.)),
                            ),
                    );
                }
            }
        }
        section
    }

    fn detail(&self, width: Pixels, palette: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let pane = v_flex()
            .id("profile-detail")
            .flex_none()
            .w(width)
            .border_l(if self.only.is_some() { px(1.) } else { px(0.) })
            .border_color(palette.line)
            .h_full()
            .overflow_y_scroll()
            .px(px(20.))
            .py(px(20.))
            .gap(px(14.));
        let Some(account) = self.account(self.selected.as_deref()).cloned() else {
            return pane.child(ui::serif("Connect a Google account to set up its profile.").text_color(palette.faint));
        };
        let pane = pane.children(self.only.is_none().then(|| {
            h_flex().justify_end().child(
                ui::button("close-profile", "Close the profile", ui::quiet_face("close", palette)).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.detail_open = false;
                        cx.notify();
                    }),
                ),
            )
        }));
        let email = account.email.clone();
        let calendars: Div = match self.calendars.get(&email) {
            None => v_flex().child(ui::caps("reading calendars").text_color(palette.faint)),
            Some(Err(error)) => v_flex().child(
                ui::serif(error.clone())
                    .text_size(px(13.))
                    .text_color(palette.signal(Signal::Failed)),
            ),
            Some(Ok(calendars)) => {
                v_flex()
                    .gap(px(4.))
                    .children(calendars.iter().enumerate().map(|(index, calendar)| {
                        let read = if account.calendars.is_empty() {
                            calendar.primary
                        } else {
                            account.calendars.contains(&calendar.id)
                        };
                        let (owner, id) = (email.clone(), calendar.id.clone());
                        h_flex()
                            .gap(px(10.))
                            .child(
                                ui::button(
                                    ("read-calendar", index),
                                    format!("Mav reads {}", calendar.name),
                                    checkbox(read, palette),
                                )
                                .on_click(
                                    cx.listener(move |this, _, _, cx| this.toggle_calendar(&owner, id.clone(), cx)),
                                ),
                            )
                            .child(
                                ui::serif(if calendar.primary {
                                    format!("{} (primary)", calendar.name)
                                } else {
                                    calendar.name.clone()
                                })
                                .text_size(px(14.)),
                            )
                    }))
            }
        };
        let can_add = account.can(google::CALENDAR_EVENTS);
        let marked = email.clone();
        let blocks = h_flex()
            .gap(px(10.))
            .child(
                ui::button(
                    "adds-blocks",
                    "New blocks go to this profile",
                    radio(account.adds_blocks, palette),
                )
                .on_click(
                    cx.listener(move |this, _, _, cx| this.change(&marked, |account| account.adds_blocks = true, cx)),
                ),
            )
            .child(ui::serif("New blocks go to this profile").text_size(px(14.)))
            .children((!can_add).then(|| ui::caps("needs sign in").text_color(palette.signal(Signal::Yours))));
        let can_compose = account.can(google::GMAIL_COMPOSE);
        let marked_email = email.clone();
        let gmail_drafts = h_flex()
            .gap(px(10.))
            .child(
                ui::button(
                    "sends-email",
                    "Gmail drafts go to this profile",
                    radio(account.sends_email, palette),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.change(&marked_email, |account| account.sends_email = true, cx)
                })),
            )
            .child(ui::serif("Gmail drafts go to this profile").text_size(px(14.)))
            .children((!can_compose).then(|| ui::caps("needs sign in").text_color(palette.signal(Signal::Yours))));
        let (again, gone) = (email.clone(), email.clone());
        pane.child(ui::caps("profile").text_color(palette.muted))
            .child(Input::new(&self.label).id("profile-name").aria_label("Profile name"))
            .child(ui::caps(account.email.clone()).text_color(palette.faint))
            .child(rule(palette))
            .child(ui::caps("calendars mav reads").text_color(palette.muted))
            .child(calendars)
            .child(blocks)
            .child(gmail_drafts)
            .child(rule(palette))
            .children(account.needs_sign_in().then(|| {
                ui::serif(
                    "Maverick now asks for more than this account granted, such as adding blocks or creating Gmail \
                     drafts. Sign in again to grant it.",
                )
                .text_size(px(13.))
                .text_color(palette.signal(Signal::Yours))
            }))
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(
                        ui::button(
                            "sign-in-again",
                            "Sign in again",
                            ui::quiet_face("sign in again", palette),
                        )
                        .on_click(
                            cx.listener(move |this, _, window, cx| this.sign_in(Some(again.clone()), window, cx)),
                        ),
                    )
                    .child(
                        ui::button(
                            "disconnect",
                            "Disconnect",
                            ui::boxed("disconnect", palette.signal(Signal::Failed)).py(px(1.)),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| this.disconnect(gone.clone(), window, cx))),
                    ),
            )
    }
}

/// One side of the stats panel: a total, then groups of labelled counts.
fn stat_column(
    id: &'static str,
    title: &str,
    total: u32,
    groups: Vec<(&str, Vec<(String, u32)>)>,
    palette: &Palette,
) -> Div {
    let lines: Vec<Div> = groups
        .into_iter()
        .map(|(group, counts)| {
            v_flex()
                .gap(px(4.))
                .child(
                    ui::caps(group)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.muted),
                )
                .children(counts.into_iter().map(|(label, count)| {
                    div()
                        .id(SharedString::from(format!("{id}-{label}")))
                        .test_support()
                        .aria_label(format!("{label} {count}"))
                        .child(
                            h_flex()
                                .justify_between()
                                .gap(px(16.))
                                .child(ui::serif(label).text_color(palette.ink.opacity(0.9)))
                                .child(ui::caps(count.to_string()).text_color(if count == 0 {
                                    palette.faint
                                } else {
                                    palette.ink
                                })),
                        )
                }))
        })
        .collect();
    v_flex()
        .w(px(268.))
        .p(px(16.))
        .rounded(px(2.))
        .border_1()
        .border_color(palette.line)
        .bg(palette.surface)
        .gap(px(12.))
        .child(
            div()
                .id(id)
                .test_support()
                .aria_label(format!("{title} {total}"))
                .child(
                    h_flex()
                        .items_end()
                        .gap(px(10.))
                        .child(dots(total, palette))
                        .child(ui::caps(title).text_color(palette.muted)),
                ),
        )
        .children(lines)
}

/// A count in the dot-matrix figures the scores use.
fn dots(count: u32, palette: &Palette) -> Div {
    div()
        .font_family(ui::DOTS)
        .font_weight(FontWeight::BLACK)
        .text_size(px(26.))
        .line_height(px(26.))
        .text_color(palette.ink)
        .child(SharedString::from(count.to_string()))
}

fn rule(palette: &Palette) -> Div {
    div().h(px(1.)).w_full().bg(palette.line)
}

fn heading(id: &'static str, text: String, color: Hsla) -> impl IntoElement {
    div()
        .id(id)
        .test_support()
        .role(gpui_kit::Role::Label)
        .aria_label(text.clone())
        .child(ui::caps(text).text_color(color))
}

fn status_line(id: &'static str, text: &str, color: Hsla) -> impl IntoElement {
    div()
        .id(id)
        .test_support()
        .role(gpui_kit::Role::Label)
        .aria_label(text.to_owned())
        .child(
            h_flex()
                .gap(px(6.))
                .child(ui::square(color))
                .child(ui::caps(text).text_color(color)),
        )
}

fn checkbox(on: bool, palette: &Palette) -> Div {
    let mark = div()
        .size(px(11.))
        .border_1()
        .border_color(if on { palette.ink } else { palette.muted });
    if on { mark.bg(palette.ink) } else { mark }
}

fn radio(on: bool, palette: &Palette) -> Div {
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
    use maverick_core::google::{Account, CALENDAR_READ, SCOPES};
    use maverick_core::ticktick::Project;

    use super::{Connections, TickTick};

    #[gpui_kit::test]
    fn profiles_show_their_names_status_and_the_room_left(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let bridge = maverick_core::bridge::Bridge::new();
        let background = runtime.handle().clone();
        let browser = cx.update(|cx| {
            cx.new(|cx| crate::browser::Browser::new(bridge, background, Ok("/x".into()), None, None, cx))
        });
        let (window, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Connections::new(browser, window, cx))
            })
            .unwrap()
        });
        let work = Account {
            email: "w@example.com".into(),
            label: Some("Work".into()),
            scopes: SCOPES.iter().map(|scope| (*scope).to_owned()).collect(),
            ..Account::default()
        };
        let old = Account {
            email: "o@example.com".into(),
            scopes: vec![CALENDAR_READ.into()],
            ..Account::default()
        };
        let lists = vec![Project {
            id: "p1".into(),
            name: "Job search".into(),
            closed: false,
        }];
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.show(vec![work, old], TickTick::Ready(lists), window, cx)
            });
            window.render_frame(cx);
            assert_eq!(window.find("google-count").label(), Some("Google · 2 of 5"));
            assert_eq!(
                window.find("profile-w@example.com").label(),
                Some("Work · w@example.com · connected")
            );
            assert_eq!(
                window.find("profile-o@example.com").label(),
                Some("o@example.com · o@example.com · sign in again")
            );
            assert_eq!(window.find("ticktick-status").label(), Some("connected · 1 lists"));
            assert!(window.try_find("add-account").is_some());
            assert_eq!(
                window.find("app-version").label(),
                Some(concat!("Maverick ", env!("CARGO_PKG_VERSION")))
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn without_a_google_client_each_setup_step_opens_its_console_page(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let bridge = maverick_core::bridge::Bridge::new();
        let background = runtime.handle().clone();
        let browser = cx.update(|cx| {
            cx.new(|cx| crate::browser::Browser::new(bridge, background, Ok("/x".into()), None, None, cx))
        });
        let (window, view) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(gpui_kit::WindowBounds::Windowed(gpui_kit::Bounds::new(
                    Default::default(),
                    gpui_kit::size(gpui_kit::px(1000.), gpui_kit::px(3000.)),
                ))),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| Connections::new(browser, window, cx))
            })
            .unwrap()
        });
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, _| view.client_stored = Some(false));
            window.render_frame(cx);
            assert!(window.try_find("add-account").is_none());
            assert_eq!(
                window.find("use-client-file").label(),
                Some("Use the downloaded client file")
            );
            window.click(("google-step", 1usize), cx);
        })
        .unwrap();
        assert_eq!(
            cx.opened_url().as_deref(),
            Some(
                "https://console.cloud.google.com/flows/enableapi?apiid=calendar-json.googleapis.com,\
                 gmail.googleapis.com,sheets.googleapis.com,drive.googleapis.com"
            )
        );
        cx.update_window(window, |_, window, cx| window.click(("google-step", 4usize), cx))
            .unwrap();
        assert_eq!(
            cx.opened_url().as_deref(),
            Some("https://console.cloud.google.com/auth/clients")
        );
    }

    #[gpui_kit::test]
    fn the_auto_apply_switch_starts_off_and_a_click_turns_it_on(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let scratch = tempfile::tempdir().unwrap();
        let database = scratch.path().join("maverick.db");
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let bridge = maverick_core::bridge::Bridge::new();
        let background = runtime.handle().clone();
        let browser = cx.update(|cx| {
            cx.new(|cx| {
                crate::browser::Browser::new(bridge, background, Ok("/x".into()), None, Some(database.clone()), cx)
            })
        });
        let (window, _view) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(gpui_kit::WindowBounds::Windowed(gpui_kit::Bounds::new(
                    Default::default(),
                    gpui_kit::size(gpui_kit::px(1000.), gpui_kit::px(3000.)),
                ))),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| Connections::new(browser, window, cx))
            })
            .unwrap()
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            // Auto-apply has its own panel in Settings.
            assert!(window.try_find("auto-apply-switch").is_none());
            window.click("settings-auto-apply-panel", cx);
            window.render_frame(cx);
            assert_eq!(window.find("auto-apply-switch").label(), Some("auto-apply off"));
            assert!(!maverick_core::auto::is_on(&database));
            window.click("auto-apply-switch", cx);
            window.render_frame(cx);
            assert_eq!(window.find("auto-apply-switch").label(), Some("auto-apply on"));
            assert!(maverick_core::auto::is_on(&database));
            window.click("auto-apply-switch", cx);
            window.render_frame(cx);
            assert!(!maverick_core::auto::is_on(&database));

            assert_eq!(
                window.find("auto-apply-platform-Oracle Cloud").label(),
                Some("auto-apply on Oracle Cloud off")
            );
            assert_eq!(window.find("auto-apply-score").label(), Some("lowest score 75"));
            window.click("auto-apply-score-up", cx);
            window.render_frame(cx);
            assert_eq!(window.find("auto-apply-score").label(), Some("lowest score 80"));
            assert_eq!(maverick_core::auto::Scope::load(&database).min_score, 80);
            for (limit, before, after) in [
                (
                    "limit-open-tabs",
                    "active application tabs 8",
                    "active application tabs 10",
                ),
                ("limit-listing-days", "oldest listing 3 days", "oldest listing 5 days"),
                (
                    "limit-skip-years",
                    "skip jobs that require 5+ years",
                    "skip jobs that require 6+ years",
                ),
            ] {
                assert_eq!(window.find(limit).label(), Some(before));
                window.click(format!("{limit}-up"), cx);
                window.render_frame(cx);
                assert_eq!(window.find(limit).label(), Some(after));
            }
            let limits = maverick_core::limits::Limits::load(&database);
            assert_eq!((limits.open_tabs, limits.listing_days, limits.skip_years), (10, 5, 6));
            window.click("auto-apply-platform-Oracle Cloud", cx);
            window.click("auto-apply-platform-Workday", cx);
            window.render_frame(cx);
            assert_eq!(
                window.find("auto-apply-platform-Oracle Cloud").label(),
                Some("auto-apply on Oracle Cloud on")
            );
            let saved = maverick_core::auto::Scope::load(&database);
            assert!(
                saved
                    .platforms
                    .contains(&maverick_core::platform::Platform::OracleCloud)
            );
            assert!(!saved.platforms.contains(&maverick_core::platform::Platform::Workday));
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn the_stats_panel_shows_todays_postings_by_source_and_hiring_posts(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let background = runtime.handle().clone();
        let browser = cx.update(|cx| {
            cx.new(|cx| {
                crate::browser::Browser::new(
                    maverick_core::bridge::Bridge::new(),
                    background,
                    Ok("/x".into()),
                    None,
                    None,
                    cx,
                )
            })
        });
        let (window, view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Connections::new(browser, window, cx))
            })
            .unwrap()
        });
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, _| {
                view.stats = Some(Ok(maverick_core::stats::DayStats {
                    jobs_by_source: vec![("Notify.careers".into(), 12), ("Simplify".into(), 3)],
                    approved: 2,
                    posts_found: 9,
                    posts_in_found: 4,
                    posts_poster_elsewhere: 5,
                    ..Default::default()
                }));
            });
            window.render_frame(cx);
            // Stats has its own panel, apart from the connections.
            assert!(window.try_find("stats-jobs").is_none());
            assert!(window.try_find("google-count").is_some());
            window.click("settings-stats", cx);
            view.update(cx, |view, _| {
                view.quiet = vec![maverick_core::stats::QuietSource {
                    source: "Notify.careers".into(),
                    last: "2026-11-29T18:10:18Z".parse().unwrap(),
                }];
                view.failing = vec![maverick_core::stats::FailingQuestion {
                    title: "Degree".into(),
                    system: "Greenhouse".into(),
                    forms: 4,
                }];
            });
            window.render_frame(cx);
            assert!(window.try_find("google-count").is_none());
            assert_eq!(
                window.find(("quiet-source", 0usize)).label(),
                Some("No new postings from Notify.careers since Nov 29, 10:10 AM.")
            );
            assert_eq!(
                window.find(("failing-question", 0usize)).label(),
                Some(
                    "Degree failed at the first try on 4 Greenhouse forms this week. This may be a fault in Maverick."
                )
            );
            assert_eq!(window.find("stats-jobs").label(), Some("jobs found 15"));
            assert_eq!(
                window.find("stats-jobs-Notify.careers").label(),
                Some("Notify.careers 12")
            );
            assert_eq!(window.find("stats-jobs-Simplify").label(), Some("Simplify 3"));
            assert_eq!(window.find("stats-jobs-approved").label(), Some("approved 2"));
            assert_eq!(window.find("stats-posts").label(), Some("posts found 9"));
            assert_eq!(window.find("stats-posts-in found").label(), Some("in found 4"));
            assert_eq!(
                window.find("stats-posts-poster elsewhere").label(),
                Some("poster elsewhere 5")
            );
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn chrome_section_shows_folder_button_or_extension_error(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::ui::install(cx);
        });
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let background = runtime.handle().clone();

        let ok_browser = cx.update(|cx| {
            cx.new(|cx| {
                crate::browser::Browser::new(
                    maverick_core::bridge::Bridge::new(),
                    background.clone(),
                    Ok("/tmp/maverick-extension".into()),
                    None,
                    None,
                    cx,
                )
            })
        });
        let (ok_window, _view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Connections::new(ok_browser, window, cx))
            })
            .unwrap()
        });
        cx.update_window(ok_window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("settings-show-extension-folder").label(),
                Some("Show folder")
            );
            assert!(window.try_find("settings-extension-error").is_none());
        })
        .unwrap();

        let err_browser = cx.update(|cx| {
            cx.new(|cx| {
                crate::browser::Browser::new(
                    maverick_core::bridge::Bridge::new(),
                    background,
                    Err("No Chromium browser profile folder was found.".into()),
                    None,
                    None,
                    cx,
                )
            })
        });
        let (err_window, _view) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Connections::new(err_browser, window, cx))
            })
            .unwrap()
        });
        cx.update_window(err_window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("settings-show-extension-folder").is_none());
            assert_eq!(
                window.find("settings-extension-error").label(),
                Some("No Chromium browser profile folder was found.")
            );
            assert_eq!(
                window.find("email-finder-heading").label(),
                Some("email finder · 0 API keys")
            );
            assert!(window.try_find("apollo-status").is_some());
            assert!(window.try_find("hunter-status").is_some());
        })
        .unwrap();
    }
}
