use std::ptr::NonNull;
use std::sync::Arc;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{
    NSWorkspace, NSWorkspaceDidWakeNotification, NSWorkspaceWillSleepNotification,
};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSObjectProtocol};

use myremote::PairingState;

use crate::mac_bonjour::RetryDiscovery;

pub struct PowerNotifications {
    center: Retained<NSNotificationCenter>,
    observers: [Retained<ProtocolObject<dyn NSObjectProtocol>>; 2],
}

impl PowerNotifications {
    pub fn observe(pairing: &Arc<PairingState>, retry: Option<RetryDiscovery>) -> Self {
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        let sleeping_state = Arc::downgrade(pairing);
        let awake_state = Arc::downgrade(pairing);
        let sleep = RcBlock::new(move |_: NonNull<NSNotification>| {
            if let Some(pairing) = sleeping_state.upgrade() {
                pairing.set_companion_suspended(true);
            }
        });
        let wake = RcBlock::new(move |_: NonNull<NSNotification>| {
            if let Some(pairing) = awake_state.upgrade() {
                pairing.set_companion_suspended(false);
            }
            if let Some(retry) = &retry {
                retry.request();
            }
        });
        // Run on the posting thread so a busy menu cannot delay the sleep signal.
        // Both blocks capture only thread-safe state and never access AppKit UI.
        let observers = unsafe {
            [
                center.addObserverForName_object_queue_usingBlock(
                    Some(NSWorkspaceWillSleepNotification),
                    None,
                    None,
                    &sleep,
                ),
                center.addObserverForName_object_queue_usingBlock(
                    Some(NSWorkspaceDidWakeNotification),
                    None,
                    None,
                    &wake,
                ),
            ]
        };
        Self { center, observers }
    }
}

impl Drop for PowerNotifications {
    fn drop(&mut self) {
        for observer in &self.observers {
            // These tokens were registered with this exact notification center.
            unsafe { self.center.removeObserver(observer.as_ref()) };
        }
    }
}
