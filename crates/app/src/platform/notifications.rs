use fief_core::protocol::SessionId;
use std::time::Duration;
#[cfg(any(target_os = "macos", test))]
use std::time::Instant;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NotificationResponse {
    Session(SessionId),
    ReviewCaches,
}

#[cfg(any(target_os = "macos", test))]
const REMOVAL_SETTLE: Duration = Duration::from_millis(200);

#[cfg(any(target_os = "macos", test))]
fn remaining_removal_settle(last_removal: Option<Instant>, now: Instant) -> Option<Duration> {
    REMOVAL_SETTLE
        .checked_sub(now.duration_since(last_removal?))
        .filter(|wait| !wait.is_zero())
}

#[cfg(target_os = "macos")]
use async_channel::Sender;
#[cfg(target_os = "macos")]
use block2::{DynBlock, RcBlock};
#[cfg(target_os = "macos")]
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, define_class, msg_send,
    rc::Retained,
    runtime::{Bool, ProtocolObject},
};
#[cfg(target_os = "macos")]
use objc2_app_kit::NSApplication;
#[cfg(target_os = "macos")]
use objc2_foundation::{
    NSArray, NSBundle, NSDictionary, NSError, NSObject, NSObjectProtocol, NSString, ns_string,
};
#[cfg(target_os = "macos")]
use objc2_user_notifications::{
    UNAuthorizationOptions, UNMutableNotificationContent, UNNotification,
    UNNotificationPresentationOptions, UNNotificationRequest, UNNotificationResponse,
    UNNotificationSound, UNUserNotificationCenter, UNUserNotificationCenterDelegate,
};
#[cfg(target_os = "macos")]
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
};
#[cfg(target_os = "macos")]
use uuid::Uuid;

#[cfg(target_os = "macos")]
define_class!(
    #[unsafe(super = NSObject)]
    #[name = "FiefNotificationDelegate"]
    #[thread_kind = AnyThread]
    #[ivars = Sender<NotificationResponse>]
    struct NotificationDelegate;

    unsafe impl NSObjectProtocol for NotificationDelegate {}

    unsafe impl UNUserNotificationCenterDelegate for NotificationDelegate {
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present(
            &self,
            _: &UNUserNotificationCenter,
            _: &UNNotification,
            completion: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        ) {
            completion.call((UNNotificationPresentationOptions::Banner
                | UNNotificationPresentationOptions::List
                | UNNotificationPresentationOptions::Sound,));
        }

        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_receive(
            &self,
            _: &UNUserNotificationCenter,
            response: &UNNotificationResponse,
            completion: &DynBlock<dyn Fn()>,
        ) {
            let user_info = response.notification().request().content().userInfo();
            let action = if user_info.objectForKey(ns_string!("review_caches")).is_some() {
                Some(NotificationResponse::ReviewCaches)
            } else {
                user_info
                    .objectForKey(ns_string!("session"))
                    .and_then(|value| value.downcast::<NSString>().ok())
                    .map(|session| NotificationResponse::Session(SessionId(session.to_string())))
            };
            if let Some(action) = action {
                let _ = self.ivars().try_send(action);
            }
            completion.call(());
        }
    }
);

#[cfg(target_os = "macos")]
struct RequestIds {
    run_id: Uuid,
    sequence: u64,
    latest_by_session: BTreeMap<SessionId, String>,
}

#[cfg(target_os = "macos")]
impl RequestIds {
    fn new() -> Self {
        Self {
            run_id: Uuid::new_v4(),
            sequence: 0,
            latest_by_session: BTreeMap::new(),
        }
    }

    fn replace(&mut self, session: &SessionId) -> (String, Option<String>) {
        self.sequence += 1;
        let id = format!("{}-{}", self.run_id, self.sequence);
        let previous = self.latest_by_session.insert(session.clone(), id.clone());
        (id, previous)
    }

    fn remove(&mut self, session: &SessionId) -> Option<String> {
        self.latest_by_session.remove(session)
    }

    fn clear(&mut self) {
        self.latest_by_session.clear();
    }
}

#[cfg(target_os = "macos")]
struct NotificationCenter {
    center: Retained<UNUserNotificationCenter>,
    _delegate: Retained<NotificationDelegate>,
    request_ids: RefCell<RequestIds>,
    last_removal: Cell<Option<Instant>>,
}

#[cfg(target_os = "macos")]
impl NotificationCenter {
    fn post_request(
        &self,
        id: &str,
        response: Option<NotificationResponse>,
        title: &str,
        body: &str,
    ) {
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(title));
        content.setBody(&NSString::from_str(body));
        content.setSound(Some(&UNNotificationSound::defaultSound()));
        let session;
        let key_value = match response {
            Some(NotificationResponse::Session(id)) => {
                session = NSString::from_str(&id.0);
                Some((ns_string!("session"), &*session))
            }
            Some(NotificationResponse::ReviewCaches) => {
                Some((ns_string!("review_caches"), ns_string!("true")))
            }
            None => None,
        };
        if let Some((key, value)) = key_value {
            let user_info = NSDictionary::from_slices(&[key], &[value]);
            unsafe { content.setUserInfo(user_info.cast_unchecked()) };
        }
        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
            &NSString::from_str(id),
            &content,
            None,
        );
        self.center
            .addNotificationRequest_withCompletionHandler(&request, None);
    }

    fn remove_request(&self, id: &str) {
        let id = NSString::from_str(id);
        let ids = NSArray::from_slice(&[&*id]);
        self.center
            .removePendingNotificationRequestsWithIdentifiers(&ids);
        self.center
            .removeDeliveredNotificationsWithIdentifiers(&ids);
        self.last_removal.set(Some(Instant::now()));
    }
}

#[cfg(target_os = "macos")]
pub(crate) struct Notifications {
    center: Option<NotificationCenter>,
    main_thread: MainThreadMarker,
}

#[cfg(target_os = "macos")]
impl Notifications {
    pub(crate) fn new(responses: Sender<NotificationResponse>) -> Self {
        let main_thread = MainThreadMarker::new().expect("GUI startup runs on the main thread");
        let center = NSBundle::mainBundle().bundleIdentifier().map(|_| {
            let center = UNUserNotificationCenter::currentNotificationCenter();
            let delegate: Retained<NotificationDelegate> = unsafe {
                msg_send![
                    super(NotificationDelegate::alloc().set_ivars(responses)),
                    init
                ]
            };
            center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            let completion = RcBlock::new(|_: Bool, _: *mut NSError| {});
            center.requestAuthorizationWithOptions_completionHandler(
                UNAuthorizationOptions::Alert
                    | UNAuthorizationOptions::Sound
                    | UNAuthorizationOptions::Badge,
                &completion,
            );
            NotificationCenter {
                center,
                _delegate: delegate,
                request_ids: RefCell::new(RequestIds::new()),
                last_removal: Cell::new(None),
            }
        });
        Self {
            center,
            main_thread,
        }
    }

    pub(crate) fn post_delay(&self) -> Option<Duration> {
        remaining_removal_settle(self.center.as_ref()?.last_removal.get(), Instant::now())
    }

    pub(crate) fn post(&self, session: &SessionId, title: &str, body: &str) {
        let Some(notifications) = &self.center else {
            return;
        };
        let (request_id, previous) = notifications.request_ids.borrow_mut().replace(session);
        notifications.post_request(
            &request_id,
            Some(NotificationResponse::Session(session.clone())),
            title,
            body,
        );
        // Do not move this removal before the add: macOS shows no banner for a request
        // added right after a removal.
        if let Some(previous) = previous {
            notifications.remove_request(&previous);
        }
    }

    pub(crate) fn post_app(&self, title: &str, body: &str, response: Option<NotificationResponse>) {
        if let Some(notifications) = &self.center {
            notifications.post_request(&Uuid::new_v4().to_string(), response, title, body);
        }
    }

    pub(crate) fn withdraw(&self, session: &SessionId) {
        let Some(notifications) = &self.center else {
            return;
        };
        let id = notifications.request_ids.borrow_mut().remove(session);
        if let Some(id) = id {
            notifications.remove_request(&id);
        }
    }

    pub(crate) fn withdraw_all(&self) {
        if let Some(notifications) = &self.center {
            notifications.center.removeAllPendingNotificationRequests();
            notifications.center.removeAllDeliveredNotifications();
            notifications.last_removal.set(Some(Instant::now()));
            notifications.request_ids.borrow_mut().clear();
        }
    }

    pub(crate) fn set_badge_count(&self, count: usize) {
        let label = (count != 0).then(|| NSString::from_str(&count.to_string()));
        NSApplication::sharedApplication(self.main_thread)
            .dockTile()
            .setBadgeLabel(label.as_deref());
    }
}

#[cfg(all(target_os = "macos", test))]
mod tests {
    use super::{RequestIds, SessionId};

    #[test]
    fn replacing_and_withdrawing_only_affects_the_target_session() {
        let mut ids = RequestIds::new();
        let a = SessionId("a".into());
        let b = SessionId("b".into());

        let (first, previous) = ids.replace(&a);
        assert_eq!(previous, None);
        let (other, previous) = ids.replace(&b);
        assert_eq!(previous, None);
        let (second, previous) = ids.replace(&a);
        assert_eq!(previous.as_ref(), Some(&first));
        assert_ne!(first, second);
        assert_ne!(first, other);
        assert_ne!(second, other);
        assert_eq!(ids.remove(&a).as_ref(), Some(&second));
        assert_eq!(ids.remove(&a), None);
        assert_eq!(ids.remove(&b), Some(other));

        let (third, previous) = ids.replace(&a);
        assert_eq!(previous, None);
        assert_ne!(third, first);
        assert_ne!(third, second);
    }

    #[test]
    fn clearing_forgets_requests_without_reusing_ids() {
        let mut ids = RequestIds::new();
        let a = SessionId("a".into());
        let b = SessionId("b".into());
        let (first, _) = ids.replace(&a);
        let (other, _) = ids.replace(&b);

        ids.clear();

        assert_eq!(ids.remove(&a), None);
        assert_eq!(ids.remove(&b), None);
        let (next, previous) = ids.replace(&a);
        assert_eq!(previous, None);
        assert_ne!(next, first);
        assert_ne!(next, other);
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) struct Notifications;

#[cfg(not(target_os = "macos"))]
impl Notifications {
    pub(crate) fn new(_: async_channel::Sender<NotificationResponse>) -> Self {
        Self
    }

    pub(crate) fn post_delay(&self) -> Option<Duration> {
        None
    }

    pub(crate) fn post(&self, _: &SessionId, _: &str, _: &str) {}

    pub(crate) fn post_app(&self, _: &str, _: &str, _: Option<NotificationResponse>) {}

    pub(crate) fn withdraw(&self, _: &SessionId) {}

    pub(crate) fn withdraw_all(&self) {}

    pub(crate) fn set_badge_count(&self, _: usize) {}
}

#[cfg(test)]
mod removal_tests {
    use super::*;

    #[test]
    fn adds_wait_only_until_the_removal_settles() {
        let removed = Instant::now();
        let half = REMOVAL_SETTLE / 2;
        assert_eq!(remaining_removal_settle(None, removed), None);
        assert_eq!(
            remaining_removal_settle(Some(removed), removed),
            Some(REMOVAL_SETTLE)
        );
        assert_eq!(
            remaining_removal_settle(Some(removed), removed + half),
            Some(half)
        );
        assert_eq!(
            remaining_removal_settle(Some(removed), removed + REMOVAL_SETTLE),
            None
        );
        assert_eq!(
            remaining_removal_settle(Some(removed), removed + REMOVAL_SETTLE + half),
            None
        );
    }
}
