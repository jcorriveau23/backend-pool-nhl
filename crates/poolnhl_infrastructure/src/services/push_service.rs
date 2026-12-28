//! Sending web push notifications.
//!
//! Two halves. One is storage: a subscription per browser, in its own
//! collection, keyed by the endpoint the browser gave us. The other is the
//! send, which is three steps — encrypt the payload to the subscription's
//! keys, sign a VAPID token for the push service, POST it — and the
//! `web-push` crate does the first two.
//!
//! The POST goes through a `reqwest` client of this service's own — its own
//! instance, not the schedule service's, since the two want different timeouts
//! and a different redirect policy. What that avoids is not a second client
//! but a second HTTP *stack*: `web-push` bundles isahc or hyper to send with,
//! and `reqwest` is already in the binary. `build_request` exists for exactly
//! this — it hands back an `http::Request`, which any client can send.
//!
//! Two things about that client are load-bearing rather than tuning. It has
//! timeouts, because devices are sent to one after another and one push
//! service holding a connection open would otherwise hold the whole request —
//! and later the whole batch job — with it. And it follows no redirects, which
//! is what stops a 302 from an allowlisted host walking the request to one
//! that is not.
//!
//! What this module deliberately does not do is decide *when* to notify
//! anybody. A send is asked for; the asking lives with the feature that has
//! something to say — see `reminder_service`. It does keep the two records
//! that asking needs: which kinds of notification each account wants, and
//! which reminders have already gone out, so a timer that runs every half hour
//! sends each one once.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use futures::stream::TryStreamExt;
use mongodb::bson::{Document, doc, from_document};
use mongodb::options::{IndexOptions, UpdateOptions};
use mongodb::{Collection, IndexModel};
use web_push::{
    ContentEncoding, PartialVapidSignatureBuilder, SubscriptionInfo, VapidSignatureBuilder,
    WebPushError, WebPushMessageBuilder, request_builder,
};

use poolnhl_interface::errors::{AppError, Result};
use poolnhl_interface::push::model::{
    Language, LocalizedNotification, MAX_SUBSCRIPTIONS_PER_USER, PushConfig, PushDelivery,
    PushNotification, PushPreferences, PushSubscription, validate_endpoint,
    validate_subscription_keys,
};
use poolnhl_interface::push::requests::{
    DeletePushSubscriptionRequest, SavePushSubscriptionRequest,
};
use poolnhl_interface::push::service::PushService;
use poolnhl_interface::reminders::ReminderKind;

use crate::database_connection::DatabaseConnection;
use crate::database_connection::mongo_err;
use crate::services::survivor_service::is_duplicate_key;
use crate::settings::Push;

/// How long a push service should hold a notification for a device that is
/// offline.
///
/// Twelve hours. The notifications this sends are about a date being played
/// today, so one that arrives tomorrow morning is worse than one that never
/// arrives — it tells somebody to go and pick for a game that has finished.
const TTL_SECONDS: u32 = 12 * 60 * 60;

/// How long a sent reminder is remembered.
///
/// Only as long as it could be asked about again: a survivor date or a roster
/// day is over within a day of its reminder, so ninety days is generous, and
/// the expiry is what stops the ledger growing for ever.
const REMINDER_LEDGER_DAYS: u64 = 90;

/// What the signer needs, when this deployment has a key at all.
///
/// Held as the crate's `PartialVapidSignatureBuilder` because it is the
/// reusable half: one of these signs for any number of subscriptions, so the
/// key is parsed once at startup rather than per notification.
#[derive(Clone)]
struct Signer {
    vapid: PartialVapidSignatureBuilder,
    public_key: String,
    subject: Option<String>,
}

#[derive(Clone)]
pub struct MongoPushService {
    subscriptions: Collection<PushSubscription>,
    /// One document per account that has changed a preference. Absent means
    /// the defaults: everything on.
    preferences: Collection<Document>,
    /// One document per reminder sent — kind, key, account — whose unique
    /// index is what makes a reminder go out once however often it is asked.
    reminders: Collection<Document>,
    http: reqwest::Client,
    signer: Option<Arc<Signer>>,
}

impl MongoPushService {
    /// Build the service, parsing the signing key if one is configured.
    ///
    /// A key that will not parse is a configuration mistake rather than a
    /// reason to refuse to start: it is logged and the deployment runs without
    /// push, the same as one that set no key at all. The alternative is a site
    /// that will not come up because of a typo in a notification secret.
    pub fn new(db: DatabaseConnection, push: &Push) -> Self {
        let signer = push
            .private_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .and_then(|key| match VapidSignatureBuilder::from_base64_no_sub(key) {
                Ok(vapid) => {
                    // The public half, derived rather than configured, so the
                    // key the browser subscribes with cannot disagree with the
                    // one the notification is signed by.
                    let public_key = base64_url(&vapid.get_public_key());
                    Some(Arc::new(Signer {
                        vapid,
                        public_key,
                        subject: push.subject.clone(),
                    }))
                }
                Err(error) => {
                    tracing::error!(
                        %error,
                        "APP_PUSH__PRIVATE_KEY is not a base64url P-256 private key; \
                         running without push notifications"
                    );
                    None
                }
            });

        match signer.as_ref() {
            None => tracing::info!("no push key configured; notifications are off"),
            // Loudly, because the failure it causes is invisible: Apple's
            // gateway refuses a VAPID token with no `sub` claim, so every
            // iPhone and iPad silently receives nothing while Android and
            // desktop work — which is exactly the kind of half-working the
            // derived public key was meant to rule out.
            Some(signer) if signer.subject.is_none() => tracing::warn!(
                "APP_PUSH__SUBJECT is not set; Apple devices will not receive \
                 notifications. Set it to a mailto: address or the site URL."
            ),
            Some(_) => tracing::info!("push notifications are on"),
        }

        Self {
            subscriptions: db.collection::<PushSubscription>("push_subscriptions"),
            preferences: db.collection::<Document>("push_preferences"),
            reminders: db.collection::<Document>("push_reminders"),
            http: push_client(),
            signer,
        }
    }

    /// Every subscription an account has: a phone, a laptop, a second browser.
    async fn subscriptions_of(&self, user_id: &str) -> Result<Vec<PushSubscription>> {
        let cursor = self
            .subscriptions
            .find(doc! {"user_id": user_id}, None)
            .await
            .map_err(mongo_err)?;

        cursor.try_collect().await.map_err(mongo_err)
    }

    /// Send one notification to one subscription.
    ///
    /// `Ok(false)` means the subscription is gone and should be deleted, which
    /// is the one failure worth telling apart: everything else is left in
    /// place to be tried again.
    async fn send_one(
        &self,
        signer: &Signer,
        subscription: &PushSubscription,
        payload: &[u8],
    ) -> Result<bool> {
        let info = SubscriptionInfo::new(
            &subscription.endpoint,
            &subscription.p256dh,
            &subscription.auth,
        );

        let mut vapid = signer.vapid.clone().add_sub_info(&info);
        // The `sub` claim: who to contact about this sender. Apple's gateway
        // refuses a token without one.
        if let Some(subject) = signer.subject.as_deref() {
            vapid.add_claim("sub", subject);
        }
        let signature = vapid.build().map_err(push_err)?;

        let mut message = WebPushMessageBuilder::new(&info);
        message.set_payload(ContentEncoding::Aes128Gcm, payload);
        message.set_vapid_signature(signature);
        message.set_ttl(TTL_SECONDS);

        /*
        Built by the crate, sent by ours.

        The request comes back as an `http` 0.2 `Request`, which is the version
        `web-push` is built against; `reqwest` is on 1.x, so the two `Request`
        types do not interconvert and the parts are copied across by hand. The
        header names and values cross as strings and bytes, which both versions
        agree on. It is a dozen lines, against a second TLS stack in the binary
        for the alternative.

        The body type is `reqwest::Body` because `build_request` is generic over
        it, so nothing is copied twice.
        */
        let request =
            request_builder::build_request::<reqwest::Body>(message.build().map_err(push_err)?);
        let (parts, body) = request.into_parts();

        // Always a POST — `build_request` sets it — so the method is not
        // carried across.
        let mut outgoing = self.http.post(parts.uri.to_string());
        for (name, value) in parts.headers.iter() {
            outgoing = outgoing.header(name.as_str(), value.as_bytes());
        }

        let response = outgoing
            .body(body)
            .send()
            .await
            .map_err(|e| AppError::ReqwestError { msg: e.to_string() })?;

        let status = response.status();

        /*
        Read from the status rather than through the crate's own
        `parse_response`, which wants an `http` 0.2 `StatusCode` and would need
        the same version bridge as the request above for no gain — this is the
        whole of what it decides.

        404 and 410 are the two the push services use for "there is no such
        device any more", and they are the only ones worth telling apart: a
        429 or a 503 is this push service having a bad minute, and that
        subscription is still good.
        */
        match status.as_u16() {
            200..=299 => Ok(true),
            404 | 410 => Ok(false),
            _ => {
                let body = response.text().await.unwrap_or_default();
                Err(AppError::CustomError {
                    msg: format!("the push service answered {status}: {body}"),
                })
            }
        }
    }
}

#[async_trait]
impl PushService for MongoPushService {
    /// One unique index, and it is the rule rather than an optimisation: a
    /// browser re-subscribes on its own schedule with the same endpoint, and
    /// without this each one would add a row and every notification would
    /// arrive two or three times.
    async fn init_indexes(&self) -> Result<()> {
        self.subscriptions
            .create_index(
                IndexModel::builder()
                    .keys(doc! {"endpoint": 1})
                    .options(IndexOptions::builder().unique(true).build())
                    .build(),
                None,
            )
            .await
            .map_err(mongo_err)?;

        // Every send starts by asking for one account's devices.
        self.subscriptions
            .create_index(
                IndexModel::builder().keys(doc! {"user_id": 1}).build(),
                None,
            )
            .await
            .map_err(mongo_err)?;

        // One preferences document per account, so saving is an upsert that
        // two tabs cannot turn into two documents.
        self.preferences
            .create_index(
                IndexModel::builder()
                    .keys(doc! {"user_id": 1})
                    .options(IndexOptions::builder().unique(true).build())
                    .build(),
                None,
            )
            .await
            .map_err(mongo_err)?;

        // The ledger's rule: one reminder per kind, subject and account. Two
        // runs racing both try to insert and the index refuses the loser,
        // which is what `claim_reminder` reads as "already sent".
        self.reminders
            .create_index(
                IndexModel::builder()
                    .keys(doc! {"kind": 1, "key": 1, "user_id": 1})
                    .options(IndexOptions::builder().unique(true).build())
                    .build(),
                None,
            )
            .await
            .map_err(mongo_err)?;

        // And its expiry, so the ledger forgets what nobody will ask about.
        self.reminders
            .create_index(
                IndexModel::builder()
                    .keys(doc! {"date_sent": 1})
                    .options(
                        IndexOptions::builder()
                            .expire_after(Duration::from_secs(REMINDER_LEDGER_DAYS * 24 * 60 * 60))
                            .build(),
                    )
                    .build(),
                None,
            )
            .await
            .map_err(mongo_err)?;

        Ok(())
    }

    fn config(&self) -> PushConfig {
        PushConfig {
            public_key: self.signer.as_ref().map(|signer| signer.public_key.clone()),
        }
    }

    async fn save_subscription(
        &self,
        user_id: &str,
        req: SavePushSubscriptionRequest,
    ) -> Result<()> {
        if self.signer.is_none() {
            return Err(AppError::CustomError {
                msg: "This deployment does not send notifications.".to_string(),
            });
        }

        /*
        The endpoint is checked before it is stored, not before it is sent to.

        It is the same check either way, but storing an endpoint this server
        will not send to would leave a row that reads as a working device and
        never receives anything. See `validate_endpoint`: this is what keeps
        the sender from being an open proxy onto whatever the host can reach.
        */
        validate_endpoint(&req.endpoint)?;
        validate_subscription_keys(&req.p256dh, &req.auth)?;

        /*
        How many devices this account already has.

        Asked only of a subscription that is new — a browser re-subscribing
        replaces its own row and should not be refused for being the
        twenty-first of twenty — which is why the endpoint is looked up rather
        than just counted.
        */
        let is_new = self
            .subscriptions
            .find_one(doc! {"endpoint": &req.endpoint}, None)
            .await
            .map_err(mongo_err)?
            .is_none();

        if is_new {
            let devices = self
                .subscriptions
                .count_documents(doc! {"user_id": user_id}, None)
                .await
                .map_err(mongo_err)?;

            if devices >= MAX_SUBSCRIPTIONS_PER_USER {
                return Err(AppError::CustomError {
                    msg: format!(
                        "This account already has {MAX_SUBSCRIPTIONS_PER_USER} devices registered \
                         for notifications. Turn them off on a device you no \
                         longer use."
                    ),
                });
            }
        }

        /*
        Upsert on the endpoint, so a browser re-subscribing replaces its row.

        `user_id` is in the update rather than only in the filter on purpose: a
        shared machine where somebody signs out and somebody else signs in
        produces the same endpoint under a new account, and the subscription
        should follow the person now using it.
        */
        let written = self
            .subscriptions
            .update_one(
                doc! {"endpoint": &req.endpoint},
                doc! {"$set": doc! {
                    "user_id": user_id,
                    "p256dh": &req.p256dh,
                    "auth": &req.auth,
                    "locale": req.locale.as_deref(),
                },
                "$setOnInsert": doc! {"date_created": Utc::now().timestamp_millis()}},
                mongodb::options::UpdateOptions::builder()
                    .upsert(true)
                    .build(),
            )
            .await;

        /*
        A duplicate key here is the race rather than a rule being broken: two
        tabs filing the same endpoint at the same instant both find no row and
        both insert, and the unique index refuses the loser. The row the winner
        wrote is the row this call wanted, so the retry — now an update rather
        than an insert — is what makes the two orders of events agree.
        */
        if let Err(error) = written {
            if !is_duplicate_key(&error) {
                return Err(mongo_err(error));
            }

            self.subscriptions
                .update_one(
                    doc! {"endpoint": &req.endpoint},
                    doc! {"$set": doc! {
                        "user_id": user_id,
                        "p256dh": &req.p256dh,
                        "auth": &req.auth,
                        "locale": req.locale.as_deref(),
                    }},
                    None,
                )
                .await
                .map_err(mongo_err)?;
        }

        Ok(())
    }

    async fn delete_subscription(
        &self,
        user_id: &str,
        req: DeletePushSubscriptionRequest,
    ) -> Result<()> {
        // Scoped to the caller: the endpoint alone is not permission to remove
        // somebody else's device.
        self.subscriptions
            .delete_one(doc! {"endpoint": &req.endpoint, "user_id": user_id}, None)
            .await
            .map_err(mongo_err)?;

        Ok(())
    }

    async fn send_to_user(
        &self,
        user_id: &str,
        notification: &PushNotification,
    ) -> Result<PushDelivery> {
        self.send_localized(user_id, &LocalizedNotification::same(notification.clone()))
            .await
    }

    async fn send_localized(
        &self,
        user_id: &str,
        notification: &LocalizedNotification,
    ) -> Result<PushDelivery> {
        let Some(signer) = self.signer.clone() else {
            return Err(AppError::CustomError {
                msg: "This deployment does not send notifications.".to_string(),
            });
        };

        let subscriptions = self.subscriptions_of(user_id).await?;

        // Each language encoded once, however many devices read it.
        let encode = |notification: &PushNotification| {
            serde_json::to_vec(notification).map_err(|e| AppError::CustomError {
                msg: format!("Could not encode the notification: {e}"),
            })
        };
        let english = encode(notification.in_language(Language::En))?;
        let french = encode(notification.in_language(Language::Fr))?;

        let mut delivery = PushDelivery::default();

        for subscription in &subscriptions {
            let payload = match Language::of(subscription.locale.as_deref()) {
                Language::En => &english,
                Language::Fr => &french,
            };

            match self.send_one(&signer, subscription, payload).await {
                Ok(true) => delivery.sent += 1,
                Ok(false) => {
                    // Gone for good. Deleted here rather than collected and
                    // swept later: the next send would only learn the same
                    // thing again.
                    delivery.expired += 1;
                    let _ = self
                        .subscriptions
                        .delete_one(doc! {"endpoint": &subscription.endpoint}, None)
                        .await;
                    tracing::info!(user = %user_id, "dropped an expired push subscription");
                }
                Err(error) => {
                    delivery.failed += 1;
                    tracing::warn!(user = %user_id, %error, "could not push to a device");
                }
            }
        }

        Ok(delivery)
    }

    async fn preferences(&self, user_id: &str) -> Result<PushPreferences> {
        let stored = self
            .preferences
            .find_one(doc! {"user_id": user_id}, None)
            .await
            .map_err(mongo_err)?;

        match stored {
            // `user_id` and `_id` ride along and are ignored; any kind missing
            // from an older document reads as on.
            Some(document) => from_document(document).map_err(|e| AppError::CustomError {
                msg: format!("Could not read the notification preferences: {e}"),
            }),
            None => Ok(PushPreferences::default()),
        }
    }

    async fn save_preferences(
        &self,
        user_id: &str,
        preferences: PushPreferences,
    ) -> Result<PushPreferences> {
        let written = self
            .preferences
            .update_one(
                doc! {"user_id": user_id},
                doc! {"$set": {
                    "survivor_pick": preferences.survivor_pick,
                    "roster_day": preferences.roster_day,
                }},
                UpdateOptions::builder().upsert(true).build(),
            )
            .await;

        // The same race `save_subscription` retries: two saves of a first
        // preference both find nothing and both insert. The winner's document
        // is the one this should update.
        if let Err(error) = written {
            if !is_duplicate_key(&error) {
                return Err(mongo_err(error));
            }
            self.preferences
                .update_one(
                    doc! {"user_id": user_id},
                    doc! {"$set": {
                        "survivor_pick": preferences.survivor_pick,
                        "roster_day": preferences.roster_day,
                    }},
                    None,
                )
                .await
                .map_err(mongo_err)?;
        }

        Ok(preferences)
    }

    async fn claim_reminder(&self, kind: ReminderKind, key: &str, user_id: &str) -> Result<bool> {
        let claimed = self
            .reminders
            .insert_one(
                doc! {
                    "kind": kind.as_str(),
                    "key": key,
                    "user_id": user_id,
                    // A BSON date, not a number: the expiry index only reads
                    // dates.
                    "date_sent": mongodb::bson::DateTime::now(),
                },
                None,
            )
            .await;

        match claimed {
            Ok(_) => Ok(true),
            Err(error) if is_duplicate_key(&error) => Ok(false),
            Err(error) => Err(mongo_err(error)),
        }
    }

    async fn release_reminder(&self, kind: ReminderKind, key: &str, user_id: &str) -> Result<()> {
        self.reminders
            .delete_one(
                doc! {"kind": kind.as_str(), "key": key, "user_id": user_id},
                None,
            )
            .await
            .map_err(mongo_err)?;

        Ok(())
    }
}

/// How long one notification may take before it is given up on.
///
/// Devices are sent to one after another, so this is also the bound on a whole
/// fan-out: without it a single push service that accepts a connection and
/// then says nothing would hold the request open indefinitely.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// And how long to wait for the connection itself, which is where an
/// unreachable host spends its time.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// The client every notification is sent with.
///
/// Its own instance rather than the schedule service's, because the two want
/// different behaviour: a scrape may follow a redirect, a push must not.
///
/// `Policy::none()` is the second half of the endpoint allowlist. The hosts
/// are checked when a subscription is filed, but a push service answering 302
/// could otherwise walk the request anywhere it liked — including back inside
/// the network — and the allowlist would have checked a URL that is no longer
/// the one being fetched.
fn push_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(SEND_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        // Only fails if the TLS backend cannot be initialised, which would
        // have stopped every other client in the process too.
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// Base64url without padding, which is the alphabet every key in web push is
/// written in — the subscription's own keys arrive this way and the public key
/// goes back out the same.
fn base64_url(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// A push failure, as the rest of the app's errors read.
///
/// Mapped rather than surfaced: the crate's error carries the push service's
/// own wording, which belongs in a log and not in a response to the person who
/// pressed a button.
fn push_err(error: WebPushError) -> AppError {
    AppError::CustomError {
        msg: format!("Could not send the notification: {error}"),
    }
}
