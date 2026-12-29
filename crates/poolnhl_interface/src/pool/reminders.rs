//! Who a roster pool's modification date should remind.
//!
//! A roster pool locks lineups once the season starts, except on the dates its
//! owner chose. A change filed between noon the day before and noon on such a
//! date counts for it (see [`crate::clock::roster_move_date`]), so that window
//! is what the reminder announces.

use chrono::NaiveDate;
use serde::Deserialize;

use crate::pool::model::{PoolState, PoolUser};
use crate::reminders::RosterDayReminder;

/// The few fields of a pool this needs.
///
/// A pool document carries every roster and every day's lineup, and the sweep
/// reads every running pool, so it reads this projection rather than the
/// whole thing.
#[derive(Debug, Deserialize, Clone)]
pub struct RosterDayPool {
    pub name: String,
    pub owner: String,
    pub participants: Vec<PoolUser>,
    pub status: PoolState,
    pub season_start: String,
    pub settings: RosterDaySettings,
}

#[derive(Debug, Deserialize, Clone)]
pub struct RosterDaySettings {
    #[serde(default)]
    pub roster_modification_date: Vec<String>,
}

/// Everybody `pool` should tell that `move_date` is open for lineup changes.
///
/// Only a pool under way: before the season starts every day is open and there
/// is nothing to announce, and a pool in its draft has no lineup to change.
/// Each participant with an account is told; spots the owner keeps for people
/// without one are the owner's to change, so the owner is told on their
/// behalf — once, whatever the number of spots.
pub fn roster_day_reminders(pool: &RosterDayPool, move_date: NaiveDate) -> Vec<RosterDayReminder> {
    if !matches!(pool.status, PoolState::InProgress) {
        return Vec::new();
    }

    let season_has_started = NaiveDate::parse_from_str(&pool.season_start, "%Y-%m-%d")
        .is_ok_and(|start| move_date > start);
    if !season_has_started {
        return Vec::new();
    }

    let is_open = pool
        .settings
        .roster_modification_date
        .iter()
        .filter_map(|date| NaiveDate::parse_from_str(date, "%Y-%m-%d").ok())
        .any(|date| date == move_date);
    if !is_open {
        return Vec::new();
    }

    let mut user_ids: Vec<&str> = pool
        .participants
        .iter()
        .map(|participant| {
            if participant.is_owned {
                participant.id.as_str()
            } else {
                pool.owner.as_str()
            }
        })
        .collect();
    user_ids.sort_unstable();
    user_ids.dedup();

    user_ids
        .into_iter()
        .map(|user_id| RosterDayReminder {
            pool_name: pool.name.clone(),
            move_date,
            user_id: user_id.to_string(),
        })
        .collect()
}

#[cfg(test)]
mod tests;
