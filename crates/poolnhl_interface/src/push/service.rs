use std::sync::Arc;

use async_trait::async_trait;

use crate::errors::Result;
use crate::push::model::{
    LocalizedNotification, PushConfig, PushDelivery, PushNotification, PushPreferences,
};
use crate::push::requests::{DeletePushSubscriptionRequest, SavePushSubscriptionRequest};
use crate::reminders::ReminderKind;

#[async_trait]
pub trait PushService {
    async fn init_indexes(&self) -> Result<()>;

    /// The public half of the signing key, for the browser to subscribe with.
    ///
    /// Derived from the configured private key rather than stored beside it, so
    /// the two cannot disagree. `None` when this deployment has no key.
    fn config(&self) -> PushConfig;

    /// File the subscription a browser was just granted, as the caller's own.
    ///
    /// Idempotent on the endpoint: a browser that re-subscribes — which it does
    /// on its own schedule — replaces its row instead of adding a second.
    async fn save_subscription(
        &self,
        user_id: &str,
        req: SavePushSubscriptionRequest,
    ) -> Result<()>;

    /// Drop one of the caller's own subscriptions.
    async fn delete_subscription(
        &self,
        user_id: &str,
        req: DeletePushSubscriptionRequest,
    ) -> Result<()>;

    /// Send one notification to every device an account has.
    ///
    /// Expired subscriptions are deleted as they are found: a push service
    /// answering 404 or 410 is telling us that device is gone for good, and a
    /// sender that ignored it would keep paying for it forever.
    async fn send_to_user(
        &self,
        user_id: &str,
        notification: &PushNotification,
    ) -> Result<PushDelivery>;

    /// The same, written per device in the language that device reads in.
    async fn send_localized(
        &self,
        user_id: &str,
        notification: &LocalizedNotification,
    ) -> Result<PushDelivery>;

    /// Which kinds of notification an account wants. Everything on until they
    /// say otherwise.
    async fn preferences(&self, user_id: &str) -> Result<PushPreferences>;

    async fn save_preferences(
        &self,
        user_id: &str,
        preferences: PushPreferences,
    ) -> Result<PushPreferences>;

    /// Record a reminder as sent, unless it already is.
    ///
    /// `true` means this call recorded it and the caller should send it;
    /// `false` means an earlier run — or a concurrent one — already did. A
    /// unique index decides, so two runs racing cannot both win.
    async fn claim_reminder(&self, kind: ReminderKind, key: &str, user_id: &str) -> Result<bool>;

    /// Take a claim back, for a reminder that reached no device, so a later
    /// run tries again.
    async fn release_reminder(&self, kind: ReminderKind, key: &str, user_id: &str) -> Result<()>;
}

pub type PushServiceHandle = Arc<dyn PushService + Send + Sync>;
