use axum::Router;
use axum::extract::{Json, State};
use axum::routing::{get, post};

use poolnhl_infrastructure::jobs::JobCaller;
use poolnhl_infrastructure::services::ServiceRegistry;
use poolnhl_interface::errors::Result;
use poolnhl_interface::push::model::{
    LocalizedNotification, PushConfig, PushDelivery, PushNotification, PushPreferences,
};
use poolnhl_interface::push::requests::{
    DeletePushSubscriptionRequest, SavePushSubscriptionRequest,
};
use poolnhl_interface::push::service::PushServiceHandle;
use poolnhl_interface::reminders::{ReminderServiceHandle, ReminderSweep};
use poolnhl_interface::users::model::UserEmailJwtPayload;

pub struct PushRouter;

impl PushRouter {
    pub fn router(service_registry: ServiceRegistry) -> Router {
        Router::new()
            // Public: it is a public key, and the browser needs it before
            // there is anybody to authenticate.
            .route("/push/config", get(Self::config))
            // The three that act on a device belong to whoever the JWT names.
            .route("/push/subscribe", post(Self::subscribe))
            .route("/push/unsubscribe", post(Self::unsubscribe))
            .route("/push/test", post(Self::test))
            .route(
                "/push/preferences",
                get(Self::preferences).post(Self::save_preferences),
            )
            // For the timer, not a person: it carries the jobs' shared secret
            // instead of a JWT, and reminds everybody who is due.
            .route("/push/send-reminders", post(Self::send_reminders))
            .with_state(service_registry)
    }

    /// What the browser needs before it can subscribe.
    ///
    /// Answers with no key on a deployment that has configured none, which the
    /// screen reads as "this server does not do notifications" — rather than
    /// asking somebody for permission it could never use.
    async fn config(State(push_service): State<PushServiceHandle>) -> Json<PushConfig> {
        Json(push_service.config())
    }

    /// File the subscription a browser was just granted.
    ///
    /// The account comes from the token, never the body: a caller who could
    /// name somebody else could point that person's notifications at a device
    /// of their own.
    async fn subscribe(
        token: UserEmailJwtPayload,
        State(push_service): State<PushServiceHandle>,
        Json(body): Json<SavePushSubscriptionRequest>,
    ) -> Result<Json<PushConfig>> {
        push_service.save_subscription(&token.sub, body).await?;
        // Answers with the config rather than nothing, so a client that
        // subscribed against a stale key can see it has.
        Ok(Json(push_service.config()))
    }

    async fn unsubscribe(
        token: UserEmailJwtPayload,
        State(push_service): State<PushServiceHandle>,
        Json(body): Json<DeletePushSubscriptionRequest>,
    ) -> Result<()> {
        push_service.delete_subscription(&token.sub, body).await
    }

    /// Send the caller a notification, to their own devices only.
    ///
    /// There is no "notify somebody else" endpoint, and this is not a step
    /// towards one: the notifications that matter are composed by a job from
    /// what a pool is doing, never asked for by a client. What this is for is
    /// the thing that cannot be tested any other way — whether a notification
    /// this server signs actually arrives on the phone in your hand.
    async fn test(
        token: UserEmailJwtPayload,
        State(push_service): State<PushServiceHandle>,
    ) -> Result<Json<PushDelivery>> {
        // In each device's own language, which also proves the locale it was
        // filed with is the one the reminders will be written in.
        let notification = LocalizedNotification {
            en: PushNotification::new("slapshot.xyz", "Notifications are working.", "/en"),
            fr: PushNotification::new("slapshot.xyz", "Les notifications fonctionnent.", "/fr"),
        };

        push_service
            .send_localized(&token.sub, &notification)
            .await
            .map(Json)
    }

    /// Which kinds of notification the caller wants. Everything on until they
    /// say otherwise.
    async fn preferences(
        token: UserEmailJwtPayload,
        State(push_service): State<PushServiceHandle>,
    ) -> Result<Json<PushPreferences>> {
        push_service.preferences(&token.sub).await.map(Json)
    }

    /// For the account, not the device: one choice covers every device they
    /// have.
    async fn save_preferences(
        token: UserEmailJwtPayload,
        State(push_service): State<PushServiceHandle>,
        Json(body): Json<PushPreferences>,
    ) -> Result<Json<PushPreferences>> {
        push_service
            .save_preferences(&token.sub, body)
            .await
            .map(Json)
    }

    /// Remind everybody who is due a reminder right now.
    ///
    /// Run every half hour by a systemd timer on the host, which is why it
    /// takes a [`JobCaller`] rather than a token. Safe to run as often as
    /// anybody likes: each reminder is recorded as it is sent and never sent
    /// twice. Answers with what the run did, so the timer's journal says who
    /// was reminded and why anybody due was not.
    async fn send_reminders(
        _: JobCaller,
        State(reminder_service): State<ReminderServiceHandle>,
    ) -> Result<Json<ReminderSweep>> {
        reminder_service.send_due_reminders().await.map(Json)
    }
}
