//! Request payloads accepted by the push endpoints.

use serde::Deserialize;

/// A browser filing the subscription it was just granted.
///
/// The user is whoever the JWT names, never a field in the body: a caller who
/// could name somebody else could point their notifications at a device of
/// their own.
#[derive(Debug, Deserialize, Clone)]
pub struct SavePushSubscriptionRequest {
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    /// The language the browser is reading the app in, so a notification
    /// composed hours later on the server is written in it.
    #[serde(default)]
    pub locale: Option<String>,
}

/// Dropping a subscription, named by its endpoint.
///
/// Only ever deletes one belonging to the caller. The endpoint is a secret of
/// sorts — anybody holding it can push to that device — but it is not an
/// authorization, so the owner is checked.
#[derive(Debug, Deserialize, Clone)]
pub struct DeletePushSubscriptionRequest {
    pub endpoint: String,
}
