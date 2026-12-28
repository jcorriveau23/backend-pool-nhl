//! Web push subscriptions, and what gets sent to one.
//!
//! A subscription is what a browser hands back when somebody allows
//! notifications: an opaque endpoint URL at their browser vendor's push
//! service, plus two keys the payload is encrypted to. It is deliberately all
//! this holds — there is no address and no device identity in it, which is why
//! push suits this app where email would not: the pool stores a hash of an
//! address and never the address itself, and this keeps that promise.
//!
//! One account can have several: a phone, a laptop, a second browser. They are
//! stored one document each, keyed by the endpoint, so a device going away
//! takes only its own row with it.

use serde::{Deserialize, Serialize};
use url::Url;

use crate::errors::AppError;

/// One browser's subscription to this app's notifications.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct PushSubscription {
    /// Whose it is, as the JWT names them.
    pub user_id: String,

    /// Where the browser's push service takes messages for this device. Opaque
    /// to us, unique across the collection, and the thing that goes stale: a
    /// push service answers 404 or 410 once it is dead, which is the signal to
    /// delete the row.
    pub endpoint: String,

    /// The subscription's public key, base64url. The payload is encrypted to
    /// it, so nothing in transit — including the push service relaying it —
    /// can read the notification.
    pub p256dh: String,

    /// The subscription's auth secret, base64url.
    pub auth: String,

    /// What the notification should be written in, captured when the
    /// subscription is filed: a notification is composed by the server, so it
    /// cannot ask the browser at send time which language to use.
    #[serde(default)]
    pub locale: Option<String>,

    pub date_created: i64,
}

/// What a notification says.
///
/// Serialized as the push payload and read by the service worker, which is the
/// only reader — so the field names here and the ones it destructures are one
/// contract. `url` is where a tap goes: a notification about a pool that opened
/// the home page would be a notification that wasted the tap.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct PushNotification {
    pub title: String,
    pub body: String,
    pub url: String,

    /// What makes two notifications the same one, so the second replaces the
    /// first on the lock screen instead of stacking under it. The worker falls
    /// back to `url` when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,

    /// Whether a notification replacing one with the same `tag` should alert
    /// again rather than swap in silently.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub renotify: bool,
}

impl PushNotification {
    pub fn new(title: impl Into<String>, body: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            body: body.into(),
            url: url.into(),
            tag: None,
            renotify: false,
        }
    }

    pub fn tagged(mut self, tag: impl Into<String>) -> Self {
        self.tag = Some(tag.into());
        self
    }
}

/// The languages the app is written in.
///
/// A notification is composed on the server, hours after the browser that will
/// show it last said anything, so the language is the one stored with each
/// subscription. Anything that is not French reads as English, which is the
/// app's own default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    En,
    Fr,
}

impl Language {
    pub fn of(locale: Option<&str>) -> Self {
        match locale {
            Some(locale) if locale.to_ascii_lowercase().starts_with("fr") => Language::Fr,
            _ => Language::En,
        }
    }

    /// The path prefix the app's pages are served under.
    pub fn path_prefix(self) -> &'static str {
        match self {
            Language::En => "/en",
            Language::Fr => "/fr",
        }
    }
}

/// One notification, written once per language.
///
/// One person's devices can disagree — a phone in French, a laptop in English
/// — so the choice is made per subscription at send time rather than once per
/// person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalizedNotification {
    pub en: PushNotification,
    pub fr: PushNotification,
}

impl LocalizedNotification {
    /// The same words in every language, for the rare notification that has
    /// no text worth translating.
    pub fn same(notification: PushNotification) -> Self {
        Self {
            en: notification.clone(),
            fr: notification,
        }
    }

    pub fn in_language(&self, language: Language) -> &PushNotification {
        match language {
            Language::En => &self.en,
            Language::Fr => &self.fr,
        }
    }
}

/// Which notifications somebody wants, across every device they have.
///
/// Per account rather than per device: "no roster-day reminders" is about the
/// person, and having to say it again on a second phone would be a setting
/// that did not stick.
///
/// Absent means everything on — somebody who just allowed notifications did
/// so to be told things. Each field defaults on its own, so a kind added later
/// starts on for people who saved their choices before it existed.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
pub struct PushPreferences {
    /// A survivor pool date is being played and no team is picked for it.
    #[serde(default = "enabled")]
    pub survivor_pick: bool,
    /// A roster pool's lineup can be changed today.
    #[serde(default = "enabled")]
    pub roster_day: bool,
}

fn enabled() -> bool {
    true
}

impl Default for PushPreferences {
    fn default() -> Self {
        Self {
            survivor_pick: true,
            roster_day: true,
        }
    }
}

/// What the browser needs before it can subscribe.
///
/// `None` for a deployment that has configured no key, which the screen reads
/// as "this server does not do notifications" and says nothing further — as
/// opposed to asking for permission it could never use.
#[derive(Debug, Serialize, Clone)]
pub struct PushConfig {
    pub public_key: Option<String>,
}

/// What one send attempt came to, per subscription.
#[derive(Debug, Serialize, Clone, Default)]
pub struct PushDelivery {
    /// Subscriptions the push service accepted the message for. Accepted is
    /// not delivered: the service queues it, and whether it ever reaches a
    /// locked phone is between it and the device.
    pub sent: usize,
    /// Subscriptions that were gone, and have been deleted. Browsers drop them
    /// routinely — storage cleared, the app uninstalled, a new phone — so this
    /// being non-zero is housekeeping rather than a fault.
    pub expired: usize,
    /// Sends that failed for any other reason, left in place to try again.
    pub failed: usize,
}

/*
The hosts a subscription may point at.

This list is the whole of what stops the sender being an open proxy. A
subscription's endpoint arrives from the browser and the server then POSTs to
it on request, so without an allowlist any signed-in account could register
`http://169.254.169.254/…`, `http://mongo:27017` or anything else reachable
from inside the network and have the server fire requests at it on demand. The
replies never leave the log, but the requests are enough.

The list is every vendor's push service rather than a configurable one,
because a new entry is a change worth reading in a diff. A refusal names the
host it refused, so a vendor that moves shows up in the logs as itself rather
than as "notifications stopped working".
*/
const PUSH_HOSTS: [&str; 3] = [
    // Chrome, Edge and every Chromium browser.
    "fcm.googleapis.com",
    // Chrome's older endpoint, still handed out by some installs.
    "android.googleapis.com",
    // Safari, on macOS and on installed iOS web apps.
    "web.push.apple.com",
];

/// Vendors that hand out a per-instance subdomain, matched on the suffix.
const PUSH_HOST_SUFFIXES: [&str; 2] = [
    // Firefox, e.g. updates.push.services.mozilla.com.
    ".push.services.mozilla.com",
    // Windows, e.g. db5p.notify.windows.com.
    ".notify.windows.com",
];

/// Long enough for every real endpoint — the longest in the wild are a little
/// over 200 characters — and short enough that the collection cannot be filled
/// with one row.
pub const MAX_ENDPOINT_LENGTH: usize = 1024;

/// How many devices one account may register.
///
/// A phone, a laptop, a work machine, a browser each: a dozen is already
/// generous, and the cap is what stops one account filling the collection a
/// subscription at a time.
pub const MAX_SUBSCRIPTIONS_PER_USER: u64 = 20;

/// Whether an endpoint is one of the push services, and safe to POST to.
pub fn validate_endpoint(endpoint: &str) -> Result<(), AppError> {
    if endpoint.len() > MAX_ENDPOINT_LENGTH {
        return Err(AppError::CustomError {
            msg: "That push endpoint is too long.".to_string(),
        });
    }

    let parsed = Url::parse(endpoint).map_err(|_| AppError::CustomError {
        msg: "That is not a push endpoint.".to_string(),
    })?;

    // https only. A push service that answered over http would be relaying
    // somebody's notifications in the clear, and http is also most of what
    // makes the internal network reachable.
    if parsed.scheme() != "https" {
        return Err(AppError::CustomError {
            msg: "A push endpoint must be https.".to_string(),
        });
    }

    // Credentials in the URL are never part of a real endpoint, and they are a
    // way to make one host read as another.
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AppError::CustomError {
            msg: "That is not a push endpoint.".to_string(),
        });
    }

    // A named port is not how any of these services are reached, and allowing
    // one would let an allowlisted host stand in front of anything that
    // resolves to it.
    if parsed.port().is_some_and(|port| port != 443) {
        return Err(AppError::CustomError {
            msg: "That is not a push endpoint.".to_string(),
        });
    }

    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();

    let allowed = PUSH_HOSTS.contains(&host.as_str())
        || PUSH_HOST_SUFFIXES
            .iter()
            .any(|suffix| host.ends_with(suffix));

    if !allowed {
        tracing::warn!(%host, "refused a push subscription for an unknown host");
        return Err(AppError::CustomError {
            msg: "That push endpoint is not one this server sends to.".to_string(),
        });
    }

    Ok(())
}

/// Whether a subscription's keys are the shape the encryption needs.
///
/// Checked when the subscription is filed rather than left to fail at send
/// time, and the difference matters: a malformed pair fails inside the
/// encryption, which reads as a send that went wrong rather than a device that
/// is gone, so the row stays and fails again on every notification forever.
pub fn validate_subscription_keys(p256dh: &str, auth: &str) -> Result<(), AppError> {
    // An uncompressed P-256 point: 65 bytes, and the first says which form it
    // is in.
    let key = decode_base64_url(p256dh).ok_or_else(|| AppError::CustomError {
        msg: "That subscription's key is not base64.".to_string(),
    })?;

    if key.len() != 65 || key[0] != 0x04 {
        return Err(AppError::CustomError {
            msg: "That subscription's key is not a P-256 public key.".to_string(),
        });
    }

    let secret = decode_base64_url(auth).ok_or_else(|| AppError::CustomError {
        msg: "That subscription's auth secret is not base64.".to_string(),
    })?;

    if secret.len() != 16 {
        return Err(AppError::CustomError {
            msg: "That subscription's auth secret is the wrong length.".to_string(),
        });
    }

    Ok(())
}

/// Decode a key as the browsers write them.
///
/// base64url without padding is what the Push API hands out, but padding is
/// accepted too: it costs nothing and a client that kept it is not wrong about
/// anything that matters here.
fn decode_base64_url(value: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};

    URL_SAFE_NO_PAD
        .decode(value.trim_end_matches('='))
        .or_else(|_| URL_SAFE.decode(value))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real endpoint from each vendor, shortened.
    #[test]
    fn the_push_services_are_accepted() {
        for endpoint in [
            "https://fcm.googleapis.com/fcm/send/dQw4w9WgXcQ:APA91bH",
            "https://android.googleapis.com/gcm/send/dQw4w9WgXcQ",
            "https://web.push.apple.com/QCB8cQ-l1nQ8rM",
            "https://updates.push.services.mozilla.com/wpush/v2/gAAAAA",
            "https://db5p.notify.windows.com/w/?token=BQYAAA",
        ] {
            assert!(validate_endpoint(endpoint).is_ok(), "{endpoint}");
        }
    }

    #[test]
    fn the_internal_network_is_refused() {
        /*
        What the allowlist is for. Each of these is somewhere the server can
        reach and nobody else can, and without the check a signed-in account
        could register one and have the server POST to it on demand.
        */
        for endpoint in [
            "http://169.254.169.254/latest/meta-data/",
            "https://169.254.169.254/latest/meta-data/",
            "http://mongo:27017/",
            "http://redis:6379/",
            "http://127.0.0.1:8000/api-rust/push/test",
            "http://localhost/",
            "https://example.com/push",
        ] {
            assert!(validate_endpoint(endpoint).is_err(), "{endpoint}");
        }
    }

    #[test]
    fn a_host_that_merely_contains_a_push_service_is_refused() {
        /*
        The bypasses a suffix check invites. Each of these ends with, starts
        with or embeds an allowed name while resolving to somebody else's
        server.
        */
        for endpoint in [
            // Not a subdomain of mozilla's — a different domain that ends with
            // the same letters.
            "https://evilpush.services.mozilla.com.attacker.test/x",
            "https://fcm.googleapis.com.attacker.test/x",
            "https://attacker.test/fcm.googleapis.com",
            // A subdomain of an *exact* host is not that host.
            "https://evil.fcm.googleapis.com/x",
            // Credentials, which can make a URL read as one host to a person
            // and another to a parser.
            "https://fcm.googleapis.com@attacker.test/x",
        ] {
            assert!(validate_endpoint(endpoint).is_err(), "{endpoint}");
        }
    }

    #[test]
    fn an_allowed_host_on_another_port_is_refused() {
        // The host is the control, so a named port would let it stand in front
        // of anything else that resolves there.
        assert!(validate_endpoint("https://fcm.googleapis.com:8080/x").is_err());
        // 443 written out is still 443.
        assert!(validate_endpoint("https://fcm.googleapis.com:443/x").is_ok());
    }

    #[test]
    fn the_host_is_matched_whatever_its_case() {
        assert!(validate_endpoint("https://FCM.GoogleAPIs.com/fcm/send/x").is_ok());
    }

    #[test]
    fn an_endpoint_longer_than_the_cap_is_refused() {
        let long = format!(
            "https://fcm.googleapis.com/fcm/send/{}",
            "x".repeat(MAX_ENDPOINT_LENGTH)
        );
        assert!(validate_endpoint(&long).is_err());
    }

    #[test]
    fn nonsense_is_refused_rather_than_parsed() {
        for endpoint in [
            "",
            "not a url",
            "//fcm.googleapis.com/x",
            "javascript:alert(1)",
        ] {
            assert!(validate_endpoint(endpoint).is_err(), "{endpoint}");
        }
    }

    /// base64url of 65 bytes starting 0x04, and of 16 bytes.
    fn keys() -> (String, String) {
        use base64::Engine;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;

        let mut point = vec![0x04u8; 65];
        point[1] = 0x42;

        (
            URL_SAFE_NO_PAD.encode(&point),
            URL_SAFE_NO_PAD.encode([7u8; 16]),
        )
    }

    #[test]
    fn well_formed_keys_are_accepted() {
        let (p256dh, auth) = keys();
        assert!(validate_subscription_keys(&p256dh, &auth).is_ok());
    }

    #[test]
    fn keys_are_accepted_with_their_padding_left_on() {
        use base64::Engine;
        use base64::engine::general_purpose::URL_SAFE;

        let mut point = vec![0x04u8; 65];
        point[1] = 0x42;

        assert!(
            validate_subscription_keys(&URL_SAFE.encode(&point), &URL_SAFE.encode([7u8; 16]))
                .is_ok()
        );
    }

    #[test]
    fn a_key_of_the_wrong_length_is_refused_at_subscribe_time() {
        /*
        The reason this is checked here at all: a malformed pair fails inside
        the encryption at send time, which reads as a send that went wrong
        rather than a device that is gone — so the row would stay and fail
        again on every notification.
        */
        use base64::Engine;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;

        let (good_key, good_auth) = keys();

        assert!(
            validate_subscription_keys(&URL_SAFE_NO_PAD.encode([0x04u8; 64]), &good_auth).is_err()
        );
        assert!(validate_subscription_keys(&good_key, &URL_SAFE_NO_PAD.encode([7u8; 15])).is_err());
    }

    #[test]
    fn a_key_that_is_not_an_uncompressed_point_is_refused() {
        // 65 bytes of the right length but the wrong form; the encryption
        // would reject it, later and less clearly.
        use base64::Engine;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;

        let (_, auth) = keys();
        assert!(validate_subscription_keys(&URL_SAFE_NO_PAD.encode([0x02u8; 65]), &auth).is_err());
    }

    #[test]
    fn keys_that_are_not_base64_are_refused() {
        let (p256dh, auth) = keys();
        assert!(validate_subscription_keys("not base64 at all!", &auth).is_err());
        assert!(validate_subscription_keys(&p256dh, "nor is this!").is_err());
    }

    /// The payload `public/sw.js` reads. The two are one contract, and a field
    /// that is absent rather than null is what lets the worker fall back to
    /// its own defaults.
    #[test]
    fn a_notification_serializes_as_the_worker_reads_it() {
        let plain = PushNotification::new("Pool", "Body", "/en/pool/x");
        assert_eq!(
            serde_json::to_value(&plain).unwrap(),
            serde_json::json!({"title": "Pool", "body": "Body", "url": "/en/pool/x"})
        );

        let tagged = PushNotification::new("Pool", "Body", "/en/pool/x").tagged("roster-day:x");
        assert_eq!(
            serde_json::to_value(&tagged).unwrap(),
            serde_json::json!({
                "title": "Pool",
                "body": "Body",
                "url": "/en/pool/x",
                "tag": "roster-day:x",
            })
        );
    }

    #[test]
    fn preferences_saved_before_a_kind_existed_read_it_as_on() {
        let older: PushPreferences =
            serde_json::from_value(serde_json::json!({"survivor_pick": false})).unwrap();

        assert!(!older.survivor_pick);
        assert!(older.roster_day);
    }
}
