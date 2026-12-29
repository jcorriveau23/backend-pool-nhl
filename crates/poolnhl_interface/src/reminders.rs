//! Reminders: the notifications the server decides to send on its own.
//!
//! Everything else in `push` is plumbing — a subscription, a signature, a
//! delivery. This is the half with an opinion: who should be told what, and
//! when. Two kinds so far, and they share a shape:
//!
//! - **A survivor pick.** A pool date is being played today and somebody has
//!   no team on it. Missing one costs a strike when the pool counts it, so
//!   this is the reminder that matters most.
//! - **A roster day.** A roster pool lets lineups change only on the dates its
//!   owner chose, and a date nobody noticed is a date wasted.
//!
//! Each pool type works out its own list of who is due — the rules are its
//! own — and hands back [`Reminder`]s. What happens next is common to both:
//! the person's preferences are read, the reminder is recorded as sent so a
//! timer running every half hour does not repeat it, and it is written in the
//! language each of their devices reads in.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::NaiveDate;
use serde::Serialize;

use crate::errors::Result;
use crate::push::model::{Language, LocalizedNotification, PushNotification, PushPreferences};

/// The kinds of reminder, as the preferences and the sent-ledger name them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReminderKind {
    SurvivorPick,
    RosterDay,
}

impl ReminderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ReminderKind::SurvivorPick => "survivor_pick",
            ReminderKind::RosterDay => "roster_day",
        }
    }

    pub fn allowed_by(self, preferences: &PushPreferences) -> bool {
        match self {
            ReminderKind::SurvivorPick => preferences.survivor_pick,
            ReminderKind::RosterDay => preferences.roster_day,
        }
    }
}

/// One person to remind about one survivor pool date.
///
/// Two reasons can put somebody here, and one person can have both: their own
/// spot has no pick, and they organise the pool and keep spots on behalf of
/// people with no account, some of which have none either. Those people
/// cannot be told anything, so the organiser who picks for them is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurvivorPickReminder {
    pub pool_name: String,
    pub week: u16,
    pub user_id: String,
    pub own_pick_missing: bool,
    /// Spots this person keeps for others that still have no pick.
    pub managed_spots_missing: u16,
    /// The date's first game has already started. Teams still to play can be
    /// picked, so the reminder is still worth sending — but it should not say
    /// "soon" about something under way.
    pub games_under_way: bool,
}

/// One person to tell that a roster pool's lineups can change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterDayReminder {
    pub pool_name: String,
    /// The roster modification date. A change filed between noon the day
    /// before and noon on this date counts for it, which is the window the
    /// reminder is about.
    pub move_date: NaiveDate,
    pub user_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reminder {
    SurvivorPick(SurvivorPickReminder),
    RosterDay(RosterDayReminder),
}

impl Reminder {
    pub fn kind(&self) -> ReminderKind {
        match self {
            Reminder::SurvivorPick(_) => ReminderKind::SurvivorPick,
            Reminder::RosterDay(_) => ReminderKind::RosterDay,
        }
    }

    pub fn user_id(&self) -> &str {
        match self {
            Reminder::SurvivorPick(reminder) => &reminder.user_id,
            Reminder::RosterDay(reminder) => &reminder.user_id,
        }
    }

    /// What makes two reminders the same one, for the sent-ledger.
    ///
    /// Per pool and per date, never per run: a timer every half hour asks
    /// about the same date many times, and only the first answer may become a
    /// notification. The user is the ledger's own key, beside this one.
    pub fn key(&self) -> String {
        match self {
            Reminder::SurvivorPick(reminder) => {
                format!("{}/{}", reminder.pool_name, reminder.week)
            }
            Reminder::RosterDay(reminder) => {
                format!("{}/{}", reminder.pool_name, reminder.move_date)
            }
        }
    }

    /// The notification, in both languages.
    ///
    /// `today` is the calendar date on the pool's clock, which a roster day
    /// needs to say whether its noon deadline is today or tomorrow.
    pub fn notification(&self, today: NaiveDate) -> LocalizedNotification {
        match self {
            Reminder::SurvivorPick(reminder) => survivor_pick_notification(reminder),
            Reminder::RosterDay(reminder) => roster_day_notification(reminder, today),
        }
    }
}

fn survivor_pick_notification(reminder: &SurvivorPickReminder) -> LocalizedNotification {
    let compose = |language: Language| {
        let body = survivor_pick_body(reminder, language);
        PushNotification::new(
            reminder.pool_name.clone(),
            body,
            pool_url(language, "survivor", &reminder.pool_name),
        )
        // One per date: the timer cannot send it twice, and this makes sure a
        // retry that somehow did would replace rather than stack.
        .tagged(format!(
            "survivor-pick:{}:{}",
            reminder.pool_name, reminder.week
        ))
    };

    LocalizedNotification {
        en: compose(Language::En),
        fr: compose(Language::Fr),
    }
}

fn survivor_pick_body(reminder: &SurvivorPickReminder, language: Language) -> String {
    let spots = reminder.managed_spots_missing;

    let missing = match (language, reminder.own_pick_missing, spots) {
        (Language::En, true, 0) => "You have not picked a team for today yet.".to_string(),
        (Language::En, true, 1) => {
            "You and one spot you manage have no team picked for today.".to_string()
        }
        (Language::En, true, n) => {
            format!("You and {n} spots you manage have no team picked for today.")
        }
        (Language::En, false, 1) => "One spot you manage has no team picked for today.".to_string(),
        (Language::En, false, n) => format!("{n} spots you manage have no team picked for today."),

        (Language::Fr, true, 0) => {
            "Vous n'avez pas encore choisi d'équipe pour aujourd'hui.".to_string()
        }
        (Language::Fr, true, 1) => {
            "Vous et une place que vous gérez n'avez aucune équipe choisie pour aujourd'hui."
                .to_string()
        }
        (Language::Fr, true, n) => format!(
            "Vous et {n} places que vous gérez n'avez aucune équipe choisie pour aujourd'hui."
        ),
        (Language::Fr, false, 1) => {
            "Une place que vous gérez n'a aucune équipe choisie pour aujourd'hui.".to_string()
        }
        (Language::Fr, false, n) => {
            format!("{n} places que vous gérez n'ont aucune équipe choisie pour aujourd'hui.")
        }
    };

    let when = match (language, reminder.games_under_way) {
        (Language::En, false) => "The first game starts soon.",
        (Language::En, true) => "Games are under way, and teams still to play can be picked.",
        (Language::Fr, false) => "Le premier match commence bientôt.",
        (Language::Fr, true) => {
            "Des matchs sont commencés, et les équipes qui n'ont pas encore joué peuvent être choisies."
        }
    };

    format!("{missing} {when}")
}

fn roster_day_notification(
    reminder: &RosterDayReminder,
    today: NaiveDate,
) -> LocalizedNotification {
    // The window closes at noon on the date itself. Sent the afternoon before
    // — when it opens — that noon is tomorrow's.
    let deadline_is_today = today >= reminder.move_date;

    let compose = |language: Language| {
        let body = match (language, deadline_is_today) {
            (Language::En, false) => {
                "Roster changes are open. You have until noon tomorrow to make yours."
            }
            (Language::En, true) => {
                "Roster changes are open. You have until noon today to make yours."
            }
            (Language::Fr, false) => {
                "Les changements d'alignement sont permis. Vous avez jusqu'à midi demain pour faire les vôtres."
            }
            (Language::Fr, true) => {
                "Les changements d'alignement sont permis. Vous avez jusqu'à midi aujourd'hui pour faire les vôtres."
            }
        };

        PushNotification::new(
            reminder.pool_name.clone(),
            body,
            pool_url(language, "pool", &reminder.pool_name),
        )
        .tagged(format!(
            "roster-day:{}:{}",
            reminder.pool_name, reminder.move_date
        ))
    };

    LocalizedNotification {
        en: compose(Language::En),
        fr: compose(Language::Fr),
    }
}

/// The page a tap opens: the pool itself, in the device's language.
///
/// The locale goes in the path rather than being left to the proxy's redirect,
/// because the redirect picks a language from the browser's headers — which on
/// a phone set to English is the wrong answer for somebody who reads the app
/// in French.
fn pool_url(language: Language, section: &str, pool_name: &str) -> String {
    format!(
        "{}/{section}/{}",
        language.path_prefix(),
        path_segment(pool_name)
    )
}

/// A pool name as one segment of a path.
///
/// Pool names are typed by people — spaces, accents, an apostrophe — and a
/// notification's `url` is resolved by the service worker as written. Every
/// byte outside the unreserved set is percent-encoded, which is what the app's
/// own links produce through `encodeURIComponent`.
fn path_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

/// How one kind of reminder went in one run.
///
/// Returned to the timer, so the journal says what a run did — and, as
/// importantly, why somebody who expected a notification did not get one.
#[derive(Debug, Serialize, Clone, Default, PartialEq, Eq)]
pub struct ReminderTally {
    /// People this run found due a reminder.
    pub due: usize,
    /// Reminded: at least one of their devices accepted it.
    pub sent: usize,
    /// Already reminded by an earlier run.
    pub already_sent: usize,
    /// Turned this kind of reminder off.
    pub opted_out: usize,
    /// No device to send to. Left unrecorded, so a device added later in the
    /// window still gets it.
    pub no_device: usize,
    /// Every device refused. Left unrecorded too, so the next run tries again.
    pub failed: usize,
}

/// What one run of the reminder job did.
#[derive(Debug, Serialize, Clone, Default, PartialEq, Eq)]
pub struct ReminderSweep {
    /// False on a deployment with no signing key, where nothing is attempted.
    pub push_configured: bool,
    pub survivor_pick: ReminderTally,
    pub roster_day: ReminderTally,
}

impl ReminderSweep {
    pub fn tally_mut(&mut self, kind: ReminderKind) -> &mut ReminderTally {
        match kind {
            ReminderKind::SurvivorPick => &mut self.survivor_pick,
            ReminderKind::RosterDay => &mut self.roster_day,
        }
    }
}

#[async_trait]
pub trait ReminderService {
    /// Work out who is due a reminder right now, and send them each one.
    ///
    /// Idempotent across runs: a reminder is recorded once a device accepts
    /// it, and a recorded reminder is never sent again. Run by a timer, so it
    /// takes no account — see the job endpoint that calls it.
    async fn send_due_reminders(&self) -> Result<ReminderSweep>;
}

pub type ReminderServiceHandle = Arc<dyn ReminderService + Send + Sync>;

#[cfg(test)]
mod tests;
