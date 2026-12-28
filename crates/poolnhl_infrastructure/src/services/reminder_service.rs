//! Sending the reminders that are due.
//!
//! The pool types say who is due — each by its own rules, in its own service.
//! This is the common half after that: read the person's preferences, record
//! the reminder as sent, send it in each device's language, and take the
//! record back when nothing received it so the next run tries again.
//!
//! Run by a timer every half hour through a job endpoint. Every reminder is
//! keyed by its pool and date, never by the run, so the same date asked about
//! six times in an afternoon is one notification.

use async_trait::async_trait;
use chrono::{NaiveDate, Utc};
use futures::stream::{self, StreamExt};

use poolnhl_interface::clock::{current_roster_move_date, pool_today};
use poolnhl_interface::errors::{AppError, Result};
use poolnhl_interface::pool::service::PoolServiceHandle;
use poolnhl_interface::push::service::{PushService, PushServiceHandle};
use poolnhl_interface::reminders::{Reminder, ReminderService, ReminderSweep};
use poolnhl_interface::survivor::service::SurvivorServiceHandle;

/// How many people are sent to at once.
///
/// Devices are reached one HTTP request each, and a Saturday can have a few
/// hundred people to remind, so one at a time is minutes. Eight keeps a run
/// well inside the timer's budget without opening a burst of connections to
/// one push service that it might read as abuse.
const CONCURRENT_DELIVERIES: usize = 8;

/// What became of one reminder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Sent,
    AlreadySent,
    OptedOut,
    NoDevice,
    Failed,
}

#[derive(Clone)]
pub struct Reminders {
    survivor_service: SurvivorServiceHandle,
    pool_service: PoolServiceHandle,
    push_service: PushServiceHandle,
}

impl Reminders {
    pub fn new(
        survivor_service: SurvivorServiceHandle,
        pool_service: PoolServiceHandle,
        push_service: PushServiceHandle,
    ) -> Self {
        Self {
            survivor_service,
            pool_service,
            push_service,
        }
    }
}

/// Send one reminder, unless it is not wanted or already went out.
///
/// Public so the claim-and-release rules can be tested against a real ledger
/// without standing up the pool services that find reminders.
pub async fn deliver(
    push_service: &(dyn PushService + Send + Sync),
    reminder: &Reminder,
    today: NaiveDate,
) -> Outcome {
    let kind = reminder.kind();
    let user_id = reminder.user_id();
    let key = reminder.key();

    let preferences = match push_service.preferences(user_id).await {
        Ok(preferences) => preferences,
        Err(error) => {
            tracing::warn!(%error, user = %user_id, "could not read push preferences");
            return Outcome::Failed;
        }
    };
    if !kind.allowed_by(&preferences) {
        return Outcome::OptedOut;
    }

    /*
    Claimed before it is sent, not after.

    After would leave a window where two runs — a timer that fired late and
    a manual run, say — both send and then both record. Before, the unique
    index lets exactly one of them through, and the release below covers
    the cost of claiming first: a reminder that reached nobody.
    */
    match push_service.claim_reminder(kind, &key, user_id).await {
        Ok(true) => {}
        Ok(false) => return Outcome::AlreadySent,
        Err(error) => {
            tracing::warn!(%error, user = %user_id, "could not record a reminder");
            return Outcome::Failed;
        }
    }

    let delivery = push_service
        .send_localized(user_id, &reminder.notification(today))
        .await;

    let outcome = match delivery {
        Ok(delivery) if delivery.sent > 0 => return Outcome::Sent,
        // No device at all, or only ones that turned out to be gone.
        Ok(delivery) if delivery.failed == 0 => Outcome::NoDevice,
        Ok(_) => Outcome::Failed,
        Err(error) => {
            tracing::warn!(%error, user = %user_id, "could not send a reminder");
            Outcome::Failed
        }
    };

    // Nothing received it, so it was not sent. Taking the claim back is
    // what lets somebody who turns notifications on at lunchtime still be
    // reminded before the evening's games.
    if let Err(error) = push_service.release_reminder(kind, &key, user_id).await {
        tracing::warn!(%error, user = %user_id, "could not release a reminder claim");
    }

    outcome
}

#[async_trait]
impl ReminderService for Reminders {
    async fn send_due_reminders(&self) -> Result<ReminderSweep> {
        let mut sweep = ReminderSweep::default();

        // No key, nothing to send with. Not an error: a deployment without
        // push is a working one, and its timer should not show as failed.
        if self.push_service.config().public_key.is_none() {
            return Ok(sweep);
        }
        sweep.push_configured = true;

        let now = Utc::now();
        let today = pool_today();

        /*
        Each kind looked up on its own, and a failure in one does not stop the
        other: the league's feed being down is a reason to skip survivor
        reminders, not roster days. The first failure is still returned once
        everything that could be sent has been, so the timer's unit fails and
        shows up in `systemctl --failed` rather than scrolling past.
        */
        let mut reminders = Vec::new();
        let mut first_error: Option<AppError> = None;

        match self.survivor_service.pick_reminders_due(today, now).await {
            Ok(due) => reminders.extend(due.into_iter().map(Reminder::SurvivorPick)),
            Err(error) => {
                tracing::error!(%error, "could not work out the survivor pick reminders");
                first_error.get_or_insert(error);
            }
        }

        // The roster date a change filed now would count for: from noon the
        // day before until noon on the date itself.
        match self
            .pool_service
            .roster_day_reminders_due(current_roster_move_date())
            .await
        {
            Ok(due) => reminders.extend(due.into_iter().map(Reminder::RosterDay)),
            Err(error) => {
                tracing::error!(%error, "could not work out the roster day reminders");
                first_error.get_or_insert(error);
            }
        }

        let outcomes: Vec<(Reminder, Outcome)> = stream::iter(reminders)
            .map(|reminder| async move {
                let outcome = deliver(self.push_service.as_ref(), &reminder, today).await;
                (reminder, outcome)
            })
            .buffer_unordered(CONCURRENT_DELIVERIES)
            .collect()
            .await;

        for (reminder, outcome) in outcomes {
            let tally = sweep.tally_mut(reminder.kind());
            tally.due += 1;
            match outcome {
                Outcome::Sent => tally.sent += 1,
                Outcome::AlreadySent => tally.already_sent += 1,
                Outcome::OptedOut => tally.opted_out += 1,
                Outcome::NoDevice => tally.no_device += 1,
                Outcome::Failed => tally.failed += 1,
            }
        }

        tracing::info!(?sweep, "reminder sweep done");

        match first_error {
            Some(error) => Err(error),
            None => Ok(sweep),
        }
    }
}
