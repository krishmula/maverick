//! Maverick's item in the menu bar: how many forms wait on the user, and a way back to the window
//! after the user closed it.

use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol};
use objc2::{DefinedClass as _, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSCellImagePosition, NSImage, NSStatusBar, NSStatusItem, NSVariableStatusItemLength,
    NSWindowStyleMask,
};
use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

struct Presses {
    pressed: UnboundedSender<()>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and `Target` does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "MaverickMenuBarTarget"]
    #[ivars = Presses]
    struct Target;

    unsafe impl NSObjectProtocol for Target {}

    impl Target {
        #[unsafe(method(open:))]
        fn open(&self, _: Option<&NSObject>) {
            // The receiver goes away only with the window.
            let _ = self.ivars().pressed.send(());
        }
    }
);

pub struct MenuBar {
    item: Retained<NSStatusItem>,
    main_thread: MainThreadMarker,
    /// The button holds its target weakly.
    _target: Retained<Target>,
}

impl MenuBar {
    /// Adds the item, and returns what hears its presses. `None` off the main thread.
    pub fn install() -> Option<(Self, UnboundedReceiver<()>)> {
        let main_thread = MainThreadMarker::new()?;
        let (pressed, presses) = unbounded_channel();
        let target = Target::alloc(main_thread).set_ivars(Presses { pressed });
        // SAFETY: `init` is NSObject's own initializer.
        let target: Retained<Target> = unsafe { msg_send![super(target), init] };
        let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        let button = item.button(main_thread)?;
        let name = NSString::from_str("Maverick");
        match NSImage::imageWithSystemSymbolName_accessibilityDescription(
            &NSString::from_str("sunset.fill"),
            Some(&name),
        ) {
            Some(image) => {
                button.setImage(Some(&image));
                button.setImagePosition(NSCellImagePosition::ImageLeading);
            }
            None => button.setTitle(&name),
        }
        // SAFETY: `Target` answers `open:`, which takes the sender and returns nothing.
        unsafe {
            button.setTarget(Some(&target));
            button.setAction(Some(sel!(open:)));
        }
        let menu_bar = Self {
            item,
            main_thread,
            _target: target,
        };
        menu_bar.show_waiting(0);
        Some((menu_bar, presses))
    }

    pub fn show_waiting(&self, waiting: usize) {
        let Some(button) = self.item.button(self.main_thread) else {
            return;
        };
        let (count, tip) = match waiting {
            0 => (String::new(), "Open Maverick".to_owned()),
            1 => (" 1".to_owned(), "1 form waits on you".to_owned()),
            waiting => (format!(" {waiting}"), format!("{waiting} forms wait on you")),
        };
        if button.image().is_some() {
            button.setTitle(&NSString::from_str(&count));
        }
        button.setToolTip(Some(&NSString::from_str(&tip)));
    }
}

/// Takes Maverick's window off the screen without closing it.
pub fn put_window_away() {
    let Some(main_thread) = MainThreadMarker::new() else {
        return;
    };
    for window in NSApplication::sharedApplication(main_thread).windows().iter() {
        if window.isVisible() && window.styleMask().contains(NSWindowStyleMask::Closable) {
            window.orderOut(None);
        }
    }
}

/// Keeps macOS from slowing Maverick down while its window is hidden. The Mac can still sleep.
pub fn stay_awake() {
    let activity = NSProcessInfo::processInfo().beginActivityWithOptions_reason(
        NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
        &NSString::from_str("Maverick checks for postings and fills applications"),
    );
    // The activity ends when its token is dropped, and this one lasts as long as the app.
    std::mem::forget(activity);
}
