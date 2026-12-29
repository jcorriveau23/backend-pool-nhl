//! Integration tests for the mongo-backed push service, and the one-off that
//! generates a signing key.
//!
//! They need a running mongo:
//!   docker compose up -d mongo
//!   cargo test -p poolnhl_infrastructure --test push_service_mongo -- --ignored
//!
//! Like the survivor service's, they run against a dedicated `hockeypooltest`
//! database and each test uses its own account id, so they can run in
//! parallel and leave the dev data alone.
//!
//! What they cover is the storage half: that a browser re-subscribing replaces
//! its row rather than adding one, and that a device can only be removed by
//! the account it belongs to. The send itself is not testable here — it needs
//! a real push service and a real device — which is what the `/push/test`
//! endpoint exists for.

use std::sync::Arc;

use chrono::NaiveDate;
use poolnhl_infrastructure::database_connection::{DatabaseConnection, DatabaseManager};
use poolnhl_infrastructure::services::push_service::MongoPushService;
use poolnhl_infrastructure::services::reminder_service::{Outcome, deliver};
use poolnhl_infrastructure::settings::Push;
use poolnhl_interface::push::model::MAX_SUBSCRIPTIONS_PER_USER;
use poolnhl_interface::push::model::PushPreferences;
use poolnhl_interface::push::requests::{
    DeletePushSubscriptionRequest, SavePushSubscriptionRequest,
};
use poolnhl_interface::push::service::PushService;
use poolnhl_interface::reminders::{Reminder, ReminderKind, RosterDayReminder};

const TEST_DATABASE: &str = "hockeypooltest";

/// A throwaway key, so the service has a signer and the save path is reachable.
/// It signs nothing in these tests — no notification is sent.
const TEST_KEY: &str = "IQ9Ur0ykXoHS9gzfYX0aBjy9lvdrjx_PFUXmie9YRcY";

fn mongo_uri() -> String {
    std::env::var("TEST_MONGO_URI").unwrap_or_else(|_| "mongodb://localhost:27017".to_string())
}

async fn database() -> DatabaseConnection {
    DatabaseManager::new_pool(&mongo_uri(), TEST_DATABASE)
        .await
        .expect("mongo is not reachable; start it with `docker compose up -d mongo`")
}

async fn service() -> Arc<MongoPushService> {
    let push = Push {
        private_key: Some(TEST_KEY.to_string()),
        subject: Some("mailto:nobody@example.com".to_string()),
    };

    let service = Arc::new(MongoPushService::new(database().await, &push));
    // The upsert these tests turn on is the unique index, so it has to exist.
    service
        .init_indexes()
        .await
        .expect("could not create the push indexes");

    service
}

/// An account id nothing else in the suite uses.
fn unique_user(prefix: &str) -> String {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("push-test-{prefix}-{stamp}")
}

/// An endpoint at a real push service, which is the only kind the service
/// accepts — see `validate_endpoint`.
fn endpoint_for(name: &str) -> String {
    format!("https://fcm.googleapis.com/fcm/send/{name}")
}

/// Keys of the shape the encryption needs: an uncompressed P-256 point and a
/// 16-byte secret. Checked when a subscription is filed, so a fixture that
/// made them up would be refused.
fn valid_keys() -> (String, String) {
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    let mut point = vec![0x04u8; 65];
    point[1] = 0x42;

    (
        URL_SAFE_NO_PAD.encode(&point),
        URL_SAFE_NO_PAD.encode([7u8; 16]),
    )
}

fn subscription(endpoint: &str) -> SavePushSubscriptionRequest {
    let (p256dh, auth) = valid_keys();

    SavePushSubscriptionRequest {
        endpoint: endpoint.to_string(),
        p256dh,
        auth,
        locale: Some("fr".to_string()),
    }
}

async fn cleanup(user_id: &str) {
    use mongodb::bson::doc;
    let _ = database()
        .await
        .collection::<poolnhl_interface::push::model::PushSubscription>("push_subscriptions")
        .delete_many(doc! {"user_id": user_id}, None)
        .await;
}

#[tokio::test]
#[ignore = "needs a running mongo"]
async fn a_browser_resubscribing_replaces_its_row() {
    /*
    The reason the endpoint is a unique index rather than a plain field.

    A browser re-subscribes on its own schedule — after a permission change, a
    storage eviction, a push service rotating its keys — and each time it hands
    back the same endpoint with fresh keys. Stored as a second row, every
    notification would arrive twice.
    */
    let service = service().await;
    let user = unique_user("resubscribe");
    let endpoint = endpoint_for(&user);

    service
        .save_subscription(&user, subscription(&endpoint))
        .await
        .unwrap();

    let mut again = subscription(&endpoint);
    // A different, still well-formed point: the keys are validated when filed,
    // so a made-up value would be refused rather than stored.
    let mut rotated = vec![0x04u8; 65];
    rotated[1] = 0x99;
    again.p256dh = {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&rotated)
    };
    let rotated_key = again.p256dh.clone();
    service.save_subscription(&user, again).await.unwrap();

    let stored = devices_of(&user).await;
    assert_eq!(stored.len(), 1);
    // And it is the newer of the two, not the one that was there first.
    assert_eq!(stored[0].p256dh, rotated_key);
    // The language the subscription was filed in is kept, since a notification
    // composed hours later cannot ask the browser which one to use.
    assert_eq!(stored[0].locale.as_deref(), Some("fr"));

    cleanup(&user).await;
}

#[tokio::test]
#[ignore = "needs a running mongo"]
async fn one_account_can_subscribe_several_devices() {
    // A phone and a laptop are two subscriptions, and a notification goes to
    // both.
    let service = service().await;
    let user = unique_user("devices");

    for device in ["phone", "laptop"] {
        service
            .save_subscription(
                &user,
                subscription(&endpoint_for(&format!("{user}-{device}"))),
            )
            .await
            .unwrap();
    }

    assert_eq!(devices_of(&user).await.len(), 2);

    cleanup(&user).await;
}

#[tokio::test]
#[ignore = "needs a running mongo"]
async fn a_device_signing_in_as_somebody_else_follows_the_new_account() {
    /*
    A shared machine. The endpoint belongs to the browser, not to the person,
    so when somebody signs out and somebody else signs in the subscription
    should follow whoever is using it — otherwise the first person keeps
    getting notifications on a computer they have left.
    */
    let service = service().await;
    let (first, second) = (unique_user("first"), unique_user("second"));
    let endpoint = endpoint_for(&format!("{first}-shared"));

    service
        .save_subscription(&first, subscription(&endpoint))
        .await
        .unwrap();
    service
        .save_subscription(&second, subscription(&endpoint))
        .await
        .unwrap();

    assert!(devices_of(&first).await.is_empty());
    assert_eq!(devices_of(&second).await.len(), 1);

    cleanup(&first).await;
    cleanup(&second).await;
}

#[tokio::test]
#[ignore = "needs a running mongo"]
async fn only_the_account_a_device_belongs_to_can_drop_it() {
    // Holding an endpoint is enough to push to it, but it is not permission to
    // unsubscribe somebody else's phone.
    let service = service().await;
    let (owner, stranger) = (unique_user("owner"), unique_user("stranger"));
    let endpoint = endpoint_for(&format!("{owner}-phone"));

    service
        .save_subscription(&owner, subscription(&endpoint))
        .await
        .unwrap();

    service
        .delete_subscription(
            &stranger,
            DeletePushSubscriptionRequest {
                endpoint: endpoint.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(devices_of(&owner).await.len(), 1);

    service
        .delete_subscription(&owner, DeletePushSubscriptionRequest { endpoint })
        .await
        .unwrap();
    assert!(devices_of(&owner).await.is_empty());

    cleanup(&owner).await;
}

#[tokio::test]
#[ignore = "needs a running mongo"]
async fn a_deployment_with_no_key_refuses_to_store_anything() {
    /*
    Fail closed, and the direction matters: a server that took subscriptions it
    could never send to would collect devices that are never notified, and
    nothing would look wrong until somebody noticed the silence.
    */
    let service = MongoPushService::new(database().await, &Push::default());
    let user = unique_user("nokey");

    assert!(service.config().public_key.is_none());
    assert!(
        service
            .save_subscription(&user, subscription(&endpoint_for("nokey")))
            .await
            .is_err()
    );
}

#[tokio::test]
#[ignore = "needs a running mongo"]
async fn an_endpoint_on_the_internal_network_is_never_stored() {
    /*
    The same refusal `validate_endpoint` unit-tests, asserted at the door the
    request actually comes through.

    Without it a signed-in account could register a host only the server can
    reach and then have the server POST to it whenever it liked, by pressing
    the test button. Checked at subscribe rather than at send, so there is
    never a row that reads as a device and cannot be sent to.
    */
    let service = service().await;
    let user = unique_user("ssrf");

    for endpoint in [
        "http://169.254.169.254/latest/meta-data/",
        "http://mongo:27017/",
        "https://attacker.test/collect",
        "https://fcm.googleapis.com.attacker.test/x",
    ] {
        assert!(
            service
                .save_subscription(&user, subscription(endpoint))
                .await
                .is_err(),
            "{endpoint}"
        );
    }

    assert!(devices_of(&user).await.is_empty());

    cleanup(&user).await;
}

#[tokio::test]
#[ignore = "needs a running mongo"]
async fn keys_that_could_never_be_encrypted_to_are_refused() {
    /*
    A malformed pair fails inside the encryption at send time, which counts as
    a send that went wrong rather than a device that is gone — so the row would
    stay and fail again on every notification, forever. Cheaper to refuse it
    while somebody is there to be told.
    */
    let service = service().await;
    let user = unique_user("badkeys");

    let mut malformed = subscription(&endpoint_for(&user));
    malformed.p256dh = "not-a-p256-point".to_string();

    assert!(service.save_subscription(&user, malformed).await.is_err());
    assert!(devices_of(&user).await.is_empty());

    cleanup(&user).await;
}

#[tokio::test]
#[ignore = "needs a running mongo"]
async fn an_account_cannot_register_more_devices_than_the_cap() {
    // What stops one account filling the collection a subscription at a time.
    let service = service().await;
    let user = unique_user("cap");

    for index in 0..MAX_SUBSCRIPTIONS_PER_USER {
        service
            .save_subscription(
                &user,
                subscription(&endpoint_for(&format!("{user}-{index}"))),
            )
            .await
            .unwrap();
    }

    assert!(
        service
            .save_subscription(
                &user,
                subscription(&endpoint_for(&format!("{user}-one-too-many"))),
            )
            .await
            .is_err()
    );

    // And a device already registered is still allowed to re-subscribe: it
    // replaces its own row rather than being refused as the next one over.
    service
        .save_subscription(&user, subscription(&endpoint_for(&format!("{user}-0"))))
        .await
        .unwrap();

    assert_eq!(
        devices_of(&user).await.len() as u64,
        MAX_SUBSCRIPTIONS_PER_USER
    );

    cleanup(&user).await;
}

#[tokio::test]
#[ignore = "needs a running mongo"]
async fn the_public_key_is_derived_from_the_private_one() {
    // Configured once, so the key the browser subscribes with cannot drift
    // from the one the notification is signed by.
    let service = service().await;
    let public_key = service.config().public_key.expect("a key is configured");

    // An uncompressed P-256 point is 65 bytes, which is 87 base64url
    // characters without padding.
    assert_eq!(public_key.len(), 87);
    // base64url, so neither of the two characters base64 would have used.
    assert!(!public_key.contains('+') && !public_key.contains('/'));
}

/// The subscriptions stored for an account, read straight from the collection.
async fn devices_of(user_id: &str) -> Vec<poolnhl_interface::push::model::PushSubscription> {
    use futures::stream::TryStreamExt;
    use mongodb::bson::doc;

    database()
        .await
        .collection::<poolnhl_interface::push::model::PushSubscription>("push_subscriptions")
        .find(doc! {"user_id": user_id}, None)
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap()
}

/*
Reminders: the ledger that makes each one go out once, and the preferences
that say whether it goes out at all.

The ledger is a unique index, like the subscriptions', so it is tested the
same way: by racing it.
*/

async fn cleanup_reminders(user_id: &str) {
    use mongodb::bson::doc;
    let db = database().await;
    let _ = db
        .collection::<mongodb::bson::Document>("push_reminders")
        .delete_many(doc! {"user_id": user_id}, None)
        .await;
    let _ = db
        .collection::<mongodb::bson::Document>("push_preferences")
        .delete_many(doc! {"user_id": user_id}, None)
        .await;
}

fn roster_day_for(user_id: &str) -> Reminder {
    Reminder::RosterDay(RosterDayReminder {
        pool_name: "test-pool".to_string(),
        move_date: NaiveDate::from_ymd_opt(2025, 12, 1).unwrap(),
        user_id: user_id.to_string(),
    })
}

fn today() -> NaiveDate {
    NaiveDate::from_ymd_opt(2025, 11, 30).unwrap()
}

#[tokio::test]
#[ignore = "needs a running mongo"]
async fn preferences_are_all_on_until_somebody_changes_them() {
    let service = service().await;
    let user = unique_user("prefs-default");

    assert_eq!(
        service.preferences(&user).await.unwrap(),
        PushPreferences::default()
    );
}

#[tokio::test]
#[ignore = "needs a running mongo"]
async fn saved_preferences_are_read_back_and_replace_the_last_ones() {
    let service = service().await;
    let user = unique_user("prefs-save");

    let quiet_rosters = PushPreferences {
        survivor_pick: true,
        roster_day: false,
    };
    service
        .save_preferences(&user, quiet_rosters)
        .await
        .unwrap();
    assert_eq!(service.preferences(&user).await.unwrap(), quiet_rosters);

    let quiet_survivor = PushPreferences {
        survivor_pick: false,
        roster_day: true,
    };
    service
        .save_preferences(&user, quiet_survivor)
        .await
        .unwrap();
    assert_eq!(service.preferences(&user).await.unwrap(), quiet_survivor);

    cleanup_reminders(&user).await;
}

#[tokio::test]
#[ignore = "needs a running mongo"]
async fn a_reminder_is_claimed_once() {
    let service = service().await;
    let user = unique_user("claim-once");

    assert!(
        service
            .claim_reminder(ReminderKind::RosterDay, "pool/2025-12-01", &user)
            .await
            .unwrap()
    );
    assert!(
        !service
            .claim_reminder(ReminderKind::RosterDay, "pool/2025-12-01", &user)
            .await
            .unwrap()
    );

    // A different date, a different kind, or a different person is a
    // different reminder.
    assert!(
        service
            .claim_reminder(ReminderKind::RosterDay, "pool/2025-12-02", &user)
            .await
            .unwrap()
    );
    assert!(
        service
            .claim_reminder(ReminderKind::SurvivorPick, "pool/2025-12-01", &user)
            .await
            .unwrap()
    );
    let other = unique_user("claim-once-other");
    assert!(
        service
            .claim_reminder(ReminderKind::RosterDay, "pool/2025-12-01", &other)
            .await
            .unwrap()
    );

    cleanup_reminders(&user).await;
    cleanup_reminders(&other).await;
}

#[tokio::test]
#[ignore = "needs a running mongo"]
async fn a_released_reminder_can_be_claimed_again() {
    let service = service().await;
    let user = unique_user("claim-release");

    assert!(
        service
            .claim_reminder(ReminderKind::SurvivorPick, "pool/3", &user)
            .await
            .unwrap()
    );
    service
        .release_reminder(ReminderKind::SurvivorPick, "pool/3", &user)
        .await
        .unwrap();
    assert!(
        service
            .claim_reminder(ReminderKind::SurvivorPick, "pool/3", &user)
            .await
            .unwrap()
    );

    cleanup_reminders(&user).await;
}

#[tokio::test]
#[ignore = "needs a running mongo"]
async fn two_runs_racing_for_one_reminder_let_exactly_one_through() {
    // A timer that fired late and a run started by hand, at the same instant.
    let service = service().await;
    let user = unique_user("claim-race");

    let claims = futures::future::join_all((0..10).map(|_| {
        let service = service.clone();
        let user = user.clone();
        async move {
            service
                .claim_reminder(ReminderKind::SurvivorPick, "pool/7", &user)
                .await
                .unwrap()
        }
    }))
    .await;

    assert_eq!(claims.iter().filter(|won| **won).count(), 1);

    cleanup_reminders(&user).await;
}

#[tokio::test]
#[ignore = "needs a running mongo"]
async fn a_reminder_with_no_device_to_go_to_is_left_unclaimed() {
    /*
    Somebody who has not turned notifications on yet. Nothing reached them, so
    nothing was sent — and recording it as sent would mean that turning them on
    at lunchtime still left them without the evening's reminder.
    */
    let service = service().await;
    let user = unique_user("no-device");
    let reminder = roster_day_for(&user);

    let outcome = deliver(service.as_ref(), &reminder, today()).await;

    assert_eq!(outcome, Outcome::NoDevice);
    assert!(
        service
            .claim_reminder(reminder.kind(), &reminder.key(), &user)
            .await
            .unwrap(),
        "the claim should have been released"
    );

    cleanup_reminders(&user).await;
}

#[tokio::test]
#[ignore = "needs a running mongo"]
async fn a_reminder_already_sent_is_not_sent_again() {
    let service = service().await;
    let user = unique_user("already-sent");
    let reminder = roster_day_for(&user);

    service
        .claim_reminder(reminder.kind(), &reminder.key(), &user)
        .await
        .unwrap();

    assert_eq!(
        deliver(service.as_ref(), &reminder, today()).await,
        Outcome::AlreadySent
    );

    cleanup_reminders(&user).await;
}

#[tokio::test]
#[ignore = "needs a running mongo"]
async fn a_kind_somebody_turned_off_is_not_sent_or_recorded() {
    let service = service().await;
    let user = unique_user("opted-out");
    let reminder = roster_day_for(&user);

    service
        .save_preferences(
            &user,
            PushPreferences {
                survivor_pick: true,
                roster_day: false,
            },
        )
        .await
        .unwrap();

    assert_eq!(
        deliver(service.as_ref(), &reminder, today()).await,
        Outcome::OptedOut
    );
    // Not recorded either: turning it back on before the window closes
    // should still bring the reminder.
    assert!(
        service
            .claim_reminder(reminder.kind(), &reminder.key(), &user)
            .await
            .unwrap()
    );

    cleanup_reminders(&user).await;
}

/*
Generate a signing keypair.

Not a test — a one-off, kept here because it needs nothing but this crate:

    cargo test -p poolnhl_infrastructure --test push_service_mongo -- \
        --ignored --nocapture generate_a_vapid_keypair

Put the private key in the deployment's `.env` as the value
`APP_PUSH__PRIVATE_KEY` reads. The public key is printed only so you can see
it; nothing needs to be configured with it, because the server derives it from
the private key at startup.

The private key is 32 random bytes, which is what a P-256 scalar is. Rejecting
the handful of byte strings that are not a valid scalar is left to the derive
below: if it fails, run it again.
*/
#[tokio::test]
#[ignore = "a one-off that prints a new signing key"]
async fn generate_a_vapid_keypair() {
    use base64::Engine;
    use std::io::Read;

    let mut secret = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .expect("could not open /dev/urandom")
        .read_exact(&mut secret)
        .expect("could not read 32 random bytes");

    let private_key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(secret);

    // Derived straight from the key rather than through the service: this
    // needs no database, and asking for one would make generating a key
    // depend on mongo being up.
    let derived = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        web_push::VapidSignatureBuilder::from_base64_no_sub(&private_key)
            .expect("the random bytes were not a valid P-256 scalar; run this again")
            .get_public_key(),
    );

    println!("\nAPP_PUSH__PRIVATE_KEY={private_key}");
    println!("public key (derived, nothing to configure): {derived}\n");
}
