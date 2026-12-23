//! macOS notifications for work that finishes while the user is elsewhere: showing them, taking them
//! away, and hearing the clicks. They need the app bundle.

use block2::{DynBlock, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::{Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread as _, DefinedClass as _, define_class, msg_send};
use objc2_foundation::{NSArray, NSBundle, NSError, NSString};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNMutableNotificationContent, UNNotification, UNNotificationDefaultActionIdentifier,
    UNNotificationPresentationOptions, UNNotificationRequest, UNNotificationResponse, UNNotificationSound,
    UNUserNotificationCenter, UNUserNotificationCenterDelegate,
};

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::notices::{Change, Notice, Opens};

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

struct Clicks {
    clicked: UnboundedSender<Opens>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and `Listener` does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "MaverickNotificationListener"]
    #[ivars = Clicks]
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
            // SAFETY: the constant is a valid string for the life of the process.
            let clicked = *response.actionIdentifier() == *unsafe { UNNotificationDefaultActionIdentifier };
            if clicked {
                let target = response.notification().request().content().targetContentIdentifier();
                let opens = target.map_or(Opens::Jobs, |target| Opens::read(&target.to_string()));
                // The receiver goes away only with the window.
                let _ = self.ivars().clicked.send(opens);
            }
            done.call(());
        }
    }
);

/// Starts listening for clicks, and takes away the notifications of the run before, whose forms
/// this run knows nothing about. Call it once, before the app finishes launching, so that a click
/// that started Maverick is heard too.
pub fn listen() -> UnboundedReceiver<Opens> {
    let (clicked, clicks) = unbounded_channel();
    if bundled() {
        let listener = Listener::alloc().set_ivars(Clicks { clicked });
        // SAFETY: `init` is NSObject's own initializer.
        let listener: Retained<Listener> = unsafe { msg_send![super(listener), init] };
        let center = UNUserNotificationCenter::currentNotificationCenter();
        center.setDelegate(Some(ProtocolObject::from_ref(&*listener)));
        // The center holds its delegate weakly, and this one listens for as long as the app runs.
        std::mem::forget(listener);
        center.removeAllDeliveredNotifications();
    }
    clicks
}

/// Shows or takes away what `change` says. Safe to call from any thread.
pub fn make(change: Change) {
    match change {
        Change::Show(notice) => post(notice),
        Change::Clear(name) if bundled() => {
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
    UNUserNotificationCenter::currentNotificationCenter()
        .addNotificationRequest_withCompletionHandler(&request, Some(&sent));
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
    fn checks_and_sweeps_notify_only_when_they_found_something() {
        assert_eq!(apply_ready(0), None);
        assert_eq!(apply_ready(1).unwrap().title, "1 new apply-ready posting");
        assert_eq!(apply_ready(3).unwrap().title, "3 new apply-ready postings");
        assert_eq!(post_drafts(0), None);
        assert_eq!(post_drafts(2).unwrap().title, "2 new hiring-post drafts");
    }

    #[test]
    fn posting_outside_an_app_bundle_does_nothing() {
        assert!(!bundled());
        post(apply_ready(1).unwrap());
    }
}
