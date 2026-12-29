//! Who a survivor pool date should remind, and when.
//!
//! Pure, like the rest of the pool's rules: the service reads the pool, its
//! picks and the date's games, and this decides. Kept apart from the service
//! for the usual reason — the league's feed cannot be recorded in a state
//! where games are still to come, so the timing has to be testable without it.

use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, Duration, Utc};

use crate::reminders::SurvivorPickReminder;
use crate::survivor::model::{SurvivorPool, SurvivorState, UsedTeam, available_team_ids};
use crate::survivor::picks::{SurvivorGame, SurvivorPick, date_has_begun, pick_window_closed};

/// How long before a date's first game the reminder goes out.
///
/// Three hours: late enough that somebody who was going to pick over breakfast
/// already has, early enough to act on from wherever they are. The timer runs
/// every half hour, so in practice it lands between three hours and two and a
/// half before the puck drops.
pub const PICK_REMINDER_LEAD_HOURS: i64 = 3;

/// Whether a date is in its reminder window.
///
/// From [`PICK_REMINDER_LEAD_HOURS`] before the first game until the last game
/// starts — not until the first. A team can be picked until its own game
/// starts, so somebody who missed the reminder while the timer was down still
/// has something to act on, and is still told.
///
/// False with no games, the league's feed being unreachable included: nothing
/// is sent on the strength of an answer we never got. And false for a date
/// whose games carry no start time, since there is no "three hours before" to
/// measure.
pub fn pick_reminder_is_due(games: &[SurvivorGame], now: DateTime<Utc>) -> bool {
    if games.is_empty() || pick_window_closed(games, now) {
        return false;
    }

    let first_start = games
        .iter()
        .filter_map(|game| game.start_time_utc.as_deref())
        .filter_map(|start| DateTime::parse_from_rfc3339(start).ok())
        .map(|start| start.with_timezone(&Utc))
        .min();

    match first_start {
        Some(first_start) => now >= first_start - Duration::hours(PICK_REMINDER_LEAD_HOURS),
        None => false,
    }
}

/// Everybody `week` should remind, one entry per account.
///
/// A participant is due when they are still alive, have no pick on the date,
/// and have something they could pick: at least one team they have not spent
/// whose game has not started. Somebody with nothing left to pick cannot act
/// on a reminder, so they are not sent one.
///
/// A spot the organiser keeps for somebody without an account is counted
/// against the pool's owner, who is the one who picks for it.
///
/// `picks` is every pick in the pool, any date — the earlier ones are what
/// says which teams a participant has used.
pub fn pick_reminders(
    pool: &SurvivorPool,
    week: u16,
    picks: &[SurvivorPick],
    eligible_team_ids: &[u32],
    started_team_ids: &HashSet<u32>,
    games: &[SurvivorGame],
    now: DateTime<Utc>,
) -> Vec<SurvivorPickReminder> {
    if matches!(pool.status, SurvivorState::Final) {
        return Vec::new();
    }

    let games_under_way = date_has_begun(games, now);

    // Keyed by account, so the owner's own spot and the spots they keep for
    // others become one notification — and sorted, so a run's order is stable.
    let mut reminders: BTreeMap<String, SurvivorPickReminder> = BTreeMap::new();

    for participant in pool.participants.iter().filter(|p| p.is_alive()) {
        let theirs = picks
            .iter()
            .filter(|pick| pick.participant_id == participant.id);

        let mut has_pick = false;
        let mut used: Vec<UsedTeam> = Vec::new();
        for pick in theirs {
            if pick.week == week {
                has_pick = true;
            } else {
                used.push(pick.used_team());
            }
        }

        if has_pick {
            continue;
        }

        let can_still_pick =
            available_team_ids(&used, eligible_team_ids, pool.settings.league_team_count)
                .iter()
                .any(|team_id| !started_team_ids.contains(team_id));

        if !can_still_pick {
            continue;
        }

        let user_id = if participant.is_owned {
            participant.id.as_str()
        } else {
            pool.owner.as_str()
        };

        let reminder =
            reminders
                .entry(user_id.to_string())
                .or_insert_with(|| SurvivorPickReminder {
                    pool_name: pool.name.clone(),
                    week,
                    user_id: user_id.to_string(),
                    own_pick_missing: false,
                    managed_spots_missing: 0,
                    games_under_way,
                });

        if participant.is_owned {
            reminder.own_pick_missing = true;
        } else {
            reminder.managed_spots_missing += 1;
        }
    }

    reminders.into_values().collect()
}

#[cfg(test)]
mod tests;
