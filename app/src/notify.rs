//! macOS notifications for work that finishes while the user is elsewhere: showing them, taking them
//! away, and hearing the clicks. They need the app bundle.

use std::collections::BTreeMap;
use std::sync::Mutex;

use block2::{DynBlock, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::{Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread as _, DefinedClass as _, define_class, msg_send};
use objc2_foundation::{NSArray, NSBundle, NSError, NSSet, NSString};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNMutableNotificationContent, UNNotification, UNNotificationAction,
    UNNotificationActionOptions, UNNotificationCategory, UNNotificationCategoryOptions,
    UNNotificationDefaultActionIdentifier, UNNotificationPresentationOptions, UNNotificationRequest,
    UNNotificationResponse, UNNotificationSound, UNTextInputNotificationAction, UNTextInputNotificationResponse,
    UNUserNotificationCenter, UNUserNotificationCenterDelegate,
};

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::notices::{Change, Notice, Offer, Opens};

/// What the user did with a notification.
#[derive(Debug, PartialEq)]
pub enum Reply {
    Open(Opens),
    /// Submit the form for the posting at this address.
    Submit(String),
    Answer {
        address: String,
        question: String,
        typed: String,
    },
}

const SUBMIT: &str = "submit";
const TYPED: &str = "typed";
/// Comes before the answer in the name of a button that picks one.
const PICKS: &str = "pick ";

/// What a press on `action` in a notification means. `category` ends with the question it asks.
fn reply(action: &str, opens: Opens, category: &str, typed: Option<String>) -> Option<Reply> {
    let Opens::Form(address) = opens else {
        return None;
    };
    if action == SUBMIT {
        return Some(Reply::Submit(address));
    }
    Some(Reply::Answer {
        address,
        question: category.split_once('\n')?.1.to_owned(),
        typed: match action.strip_prefix(PICKS) {
            Some(picked) => picked.to_owned(),
            None => typed.filter(|_| action == TYPED)?,
        },
    })
}

/// What each notification on screen offers, by its name. macOS takes the whole set at once.
static OFFERS: Mutex<BTreeMap<String, Offer>> = Mutex::new(BTreeMap::new());

/// Every notification has a category of its own, since each question has its own buttons.
fn category_name(name: &str, offer: &Offer) -> String {
    match offer {
        Offer::Submit => name.to_owned(),
        Offer::Choose { question, .. } | Offer::Type { question, .. } => format!("{name}\n{question}"),
    }
}

fn category(name: &str, offer: &Offer) -> Retained<UNNotificationCategory> {
    let button = |id: &str, title: &str, options| {
        UNNotificationAction::actionWithIdentifier_title_options(
            &NSString::from_str(id),
            &NSString::from_str(title),
            options,
        )
    };
    let actions = match offer {
        Offer::Submit => vec![button(
            SUBMIT,
            "Submit",
            UNNotificationActionOptions::AuthenticationRequired,
        )],
        Offer::Choose { answers, .. } => answers
            .iter()
            .map(|answer| {
                button(
                    &format!("{PICKS}{answer}"),
                    answer,
                    UNNotificationActionOptions::empty(),
                )
            })
            .collect(),
        Offer::Type { hint, .. } => vec![Retained::into_super(
            UNTextInputNotificationAction::actionWithIdentifier_title_options_textInputButtonTitle_textInputPlaceholder(
                &NSString::from_str(TYPED),
                &NSString::from_str("Answer"),
                UNNotificationActionOptions::empty(),
                &NSString::from_str("Send"),
                &NSString::from_str(hint),
            ),
        )],
    };
    UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_options(
        &NSString::from_str(&category_name(name, offer)),
        &NSArray::from_retained_slice(&actions),
        &NSArray::new(),
        UNNotificationCategoryOptions::empty(),
    )
}

/// Tells macOS which buttons the notification `name` has, or that it has none any more.
fn set_offer(name: &str, offer: Option<&Offer>) {
    let mut offers = OFFERS.lock().expect("no one panics while holding the offers");
    let changed = match offer {
        Some(offer) => offers.insert(name.to_owned(), offer.clone()).as_ref() != Some(offer),
        None => offers.remove(name).is_some(),
    };
    if changed {
        let categories: Vec<_> = offers.iter().map(|(name, offer)| category(name, offer)).collect();
        UNUserNotificationCenter::currentNotificationCenter()
            .setNotificationCategories(&NSSet::from_retained_slice(&categories));
    }
}

impl Opens {
    /// The target as text, kept in the notification so a click still works after a restart.
    fn written(&self) -> String {
        match self {
            Self::Form(address) => format!("form {address}"),
            Self::Jobs => "jobs".to_owned(),
            Self::Posts => "posts".to_owned(),
            Self::Settings => "settings".to_owned(),
        }
    }

    fn read(text: &str) -> Self {
        match text {
            "posts" => Self::Posts,
            "settings" => Self::Settings,
            text => text
                .strip_prefix("form ")
                .map_or(Self::Jobs, |address| Self::Form(address.to_owned())),
        }
    }

    /// Notifications that share a group stack together in Notification Center.
    fn group(&self) -> &'static str {
        match self {
            Self::Form(_) => "fills",
            Self::Jobs | Self::Settings => "jobs",
            Self::Posts => "posts",
        }
    }
}

/// A silent notice with news that does not wait on anyone.
fn news(title: String, body: &str, opens: Opens) -> Notice {
    Notice {
        name: format!("{} {}", opens.written(), jiff::Timestamp::now().as_nanosecond()),
        title,
        body: body.to_owned(),
        rings: false,
        opens,
        offer: None,
    }
}

/// The notice for an hourly check that scored new apply-ready postings the user has to approve.
pub fn apply_ready(count: usize) -> Option<Notice> {
    let title = match count {
        0 => return None,
        1 => "1 new apply-ready posting".to_owned(),
        count => format!("{count} new apply-ready postings"),
    };
    Some(news(title, "Approve them on the Jobs tab.", Opens::Jobs))
}

/// The notice for a source of postings that went quiet, such as an email that stopped coming.
pub fn quiet_source(source: &str, since: &str) -> Notice {
    news(
        format!("No new postings from {source} since {since}"),
        "Settings shows it under Stats. Check that the source still sends postings.",
        Opens::Settings,
    )
}

/// The notice for a question whose saved answer keeps failing at the first try.
pub fn failing_question(title: &str, system: &str, forms: u32) -> Notice {
    news(
        format!("{title} failed at the first try on {forms} {system} forms"),
        "This may be a fault in Maverick. Check the answer on those forms. Settings shows it under Stats.",
        Opens::Settings,
    )
}

/// The notice for a hiring-post sweep that drafted notes.
pub fn post_drafts(count: usize) -> Option<Notice> {
    let title = match count {
        0 => return None,
        1 => "1 new hiring-post draft".to_owned(),
        count => format!("{count} new hiring-post drafts"),
    };
    Some(news(
        title,
        "Read them on the Posts tab. Nothing was sent.",
        Opens::Posts,
    ))
}

/// True when the process runs from an app bundle. Outside one, the notification center
/// raises an Objective-C exception, so `cargo run` and tests post nothing.
fn bundled() -> bool {
    NSBundle::mainBundle().bundleIdentifier().is_some()
}

struct Replies {
    replied: UnboundedSender<Reply>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and `Listener` does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "MaverickNotificationListener"]
    #[ivars = Replies]
    struct Listener;

    unsafe impl NSObjectProtocol for Listener {}

    unsafe impl UNUserNotificationCenterDelegate for Listener {
        /// While Maverick is in front, a notice goes to Notification Center with no banner.
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present(
            &self,
            _: &UNUserNotificationCenter,
            _: &UNNotification,
            answer: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        ) {
            answer.call((UNNotificationPresentationOptions::List,));
        }

        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_receive(
            &self,
            _: &UNUserNotificationCenter,
            response: &UNNotificationResponse,
            done: &DynBlock<dyn Fn()>,
        ) {
            let content = response.notification().request().content();
            let opens = content
                .targetContentIdentifier()
                .map_or(Opens::Jobs, |target| Opens::read(&target.to_string()));
            let action = response.actionIdentifier();
            // SAFETY: the constant is a valid string for the life of the process.
            let replied = if *action == *unsafe { UNNotificationDefaultActionIdentifier } {
                Some(Reply::Open(opens))
            } else {
                let typed = response
                    .downcast_ref::<UNTextInputNotificationResponse>()
                    .map(|response| response.userText().to_string());
                reply(
                    &action.to_string(),
                    opens,
                    &content.categoryIdentifier().to_string(),
                    typed,
                )
            };
            if let Some(replied) = replied {
                // The receiver goes away only with the window.
                let _ = self.ivars().replied.send(replied);
            }
            done.call(());
        }
    }
);

/// Starts listening for clicks and answers, and takes away the notifications of the run before, whose forms
/// this run knows nothing about. Call it once, before the app finishes launching, so that a click
/// that started Maverick is heard too.
pub fn listen() -> UnboundedReceiver<Reply> {
    let (replied, replies) = unbounded_channel();
    if bundled() {
        let listener = Listener::alloc().set_ivars(Replies { replied });
        // SAFETY: `init` is NSObject's own initializer.
        let listener: Retained<Listener> = unsafe { msg_send![super(listener), init] };
        let center = UNUserNotificationCenter::currentNotificationCenter();
        center.setDelegate(Some(ProtocolObject::from_ref(&*listener)));
        // The center holds its delegate weakly, and this one listens for as long as the app runs.
        std::mem::forget(listener);
        center.removeAllDeliveredNotifications();
    }
    replies
}

/// Shows or takes away what `change` says. Safe to call from any thread.
pub fn make(change: Change) {
    match change {
        Change::Show(notice) => post(notice),
        Change::Clear(name) if bundled() => {
            set_offer(&name, None);
            let names = NSArray::from_retained_slice(&[NSString::from_str(&name)]);
            UNUserNotificationCenter::currentNotificationCenter().removeDeliveredNotificationsWithIdentifiers(&names);
        }
        Change::Clear(_) => {}
    }
}

/// Asks macOS once for permission to show notifications. Later calls return the first answer.
pub fn ask_permission() {
    if !bundled() {
        return;
    }
    let answered = RcBlock::new(|granted: Bool, error: *mut NSError| {
        if !granted.as_bool() {
            // SAFETY: the handler gets either null or a valid NSError.
            let why = unsafe { error.as_ref() }.map(|error| error.localizedDescription().to_string());
            eprintln!(
                "maverick: notifications are off{}",
                why.map(|why| format!(": {why}")).unwrap_or_default()
            );
        }
    });
    UNUserNotificationCenter::currentNotificationCenter().requestAuthorizationWithOptions_completionHandler(
        UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
        &answered,
    );
}

/// `maverick notify [title]`: asks for permission, shows one notification, and says what macOS
/// answered. Run it as `Maverick.app/Contents/MacOS/maverick notify`, since only a bundle can notify.
pub fn try_one(title: &str) -> Result<(), Box<dyn std::error::Error>> {
    use std::sync::mpsc;
    use std::time::Duration;

    if !bundled() {
        return Err("run this from inside Maverick.app; a bare binary cannot show notifications".into());
    }
    let center = UNUserNotificationCenter::currentNotificationCenter();
    let (answer, answered) = mpsc::channel();
    let handler = RcBlock::new(move |granted: Bool, error: *mut NSError| {
        // SAFETY: the handler gets either null or a valid NSError.
        let why = unsafe { error.as_ref() }.map(|error| error.localizedDescription().to_string());
        let _ = answer.send((granted.as_bool(), why));
    });
    center.requestAuthorizationWithOptions_completionHandler(
        UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
        &handler,
    );
    match answered.recv_timeout(Duration::from_secs(60)) {
        Ok((true, _)) => {}
        Ok((false, why)) => {
            return Err(format!(
                "notifications are off: {}",
                why.unwrap_or("turned off in System Settings".into())
            )
            .into());
        }
        Err(_) => return Err("macOS did not answer the permission request".into()),
    }
    let (done, finished) = mpsc::channel();
    let content = UNMutableNotificationContent::new();
    content.setTitle(&NSString::from_str(title));
    content.setBody(&NSString::from_str("A test from maverick notify."));
    let request =
        UNNotificationRequest::requestWithIdentifier_content_trigger(&NSString::from_str("try-one"), &content, None);
    let sent = RcBlock::new(move |error: *mut NSError| {
        // SAFETY: the handler gets either null or a valid NSError.
        let _ = done.send(unsafe { error.as_ref() }.map(|error| error.localizedDescription().to_string()));
    });
    center.addNotificationRequest_withCompletionHandler(&request, Some(&sent));
    match finished.recv_timeout(Duration::from_secs(10)) {
        Ok(None) => {
            println!("shown: {title}");
            Ok(())
        }
        Ok(Some(why)) => Err(format!("not shown: {why}").into()),
        Err(_) => Err("macOS did not confirm the notification".into()),
    }
}

/// Shows `notice` now. Safe to call from any thread.
pub fn post(notice: Notice) {
    if !bundled() {
        return;
    }
    let content = UNMutableNotificationContent::new();
    content.setTitle(&NSString::from_str(&notice.title));
    content.setBody(&NSString::from_str(&notice.body));
    content.setThreadIdentifier(&NSString::from_str(notice.opens.group()));
    content.setTargetContentIdentifier(Some(&NSString::from_str(&notice.opens.written())));
    if notice.rings {
        content.setSound(Some(&UNNotificationSound::defaultSound()));
    }
    set_offer(&notice.name, notice.offer.as_ref());
    if let Some(offer) = &notice.offer {
        content.setCategoryIdentifier(&NSString::from_str(&category_name(&notice.name, offer)));
    }
    let id = NSString::from_str(&notice.name);
    let request = UNNotificationRequest::requestWithIdentifier_content_trigger(&id, &content, None);
    let sent = RcBlock::new(|error: *mut NSError| {
        // SAFETY: the handler gets either null or a valid NSError.
        if let Some(error) = unsafe { error.as_ref() } {
            eprintln!(
                "maverick: a notification was not shown: {}",
                error.localizedDescription()
            );
        }
    });
    let center = UNUserNotificationCenter::currentNotificationCenter();
    if notice.offer.is_none() {
        center.addNotificationRequest_withCompletionHandler(&request, Some(&sent));
        return;
    }
    // Reading the categories back waits until macOS has them, so the buttons show.
    let ready = RcBlock::new(move |_| {
        UNUserNotificationCenter::currentNotificationCenter()
            .addNotificationRequest_withCompletionHandler(&request, Some(&sent));
    });
    center.getNotificationCategoriesWithCompletionHandler(&ready);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_click_finds_its_target_again_from_the_text_in_the_notification() {
        for opens in [
            Opens::Form("https://jobs.example.com/1?a=b c".into()),
            Opens::Jobs,
            Opens::Posts,
            Opens::Settings,
        ] {
            assert_eq!(Opens::read(&opens.written()), opens);
        }
    }

    #[test]
    fn a_press_in_a_notification_says_which_form_and_which_question_it_answers() {
        let form = || Opens::Form("https://jobs.example.com/1".into());
        let answer = |typed: &str| {
            Some(Reply::Answer {
                address: "https://jobs.example.com/1".into(),
                question: "Own a car?".into(),
                typed: typed.into(),
            })
        };
        let offer = Offer::Type {
            question: "Own a car?".into(),
            hint: "",
        };
        let category = category_name("form https://jobs.example.com/1", &offer);
        assert_eq!(reply("pick Yes", form(), &category, None), answer("Yes"));
        assert_eq!(reply(TYPED, form(), &category, Some("two".into())), answer("two"));
        assert_eq!(
            reply(SUBMIT, form(), "form x", None),
            Some(Reply::Submit("https://jobs.example.com/1".into()))
        );
        // Putting a notification away asks for nothing.
        assert_eq!(
            reply(
                "com.apple.UNNotificationDismissActionIdentifier",
                form(),
                &category,
                None
            ),
            None
        );
    }

    #[test]
    fn checks_and_sweeps_notify_only_when_they_found_something() {
        assert_eq!(apply_ready(0), None);
        assert_eq!(apply_ready(1).unwrap().title, "1 new apply-ready posting");
        assert_eq!(apply_ready(3).unwrap().title, "3 new apply-ready postings");
        assert_eq!(post_drafts(0), None);
        assert_eq!(post_drafts(2).unwrap().title, "2 new hiring-post drafts");
    }
}
