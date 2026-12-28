//! Who a roster pool's modification date reminds.

use chrono::NaiveDate;

use super::*;

const OWNER: &str = "owner";

fn date(value: &str) -> NaiveDate {
    NaiveDate::parse_from_str(value, "%Y-%m-%d").unwrap()
}

fn pooler(id: &str, is_owned: bool) -> PoolUser {
    PoolUser {
        id: id.to_string(),
        name: id.to_string(),
        is_owned,
    }
}

fn pool(participants: Vec<PoolUser>, dates: &[&str]) -> RosterDayPool {
    RosterDayPool {
        name: "Ligue du vendredi".to_string(),
        owner: OWNER.to_string(),
        participants,
        status: PoolState::InProgress,
        season_start: "2025-10-07".to_string(),
        settings: RosterDaySettings {
            roster_modification_date: dates.iter().map(|d| d.to_string()).collect(),
        },
    }
}

fn reminded(pool: &RosterDayPool, move_date: &str) -> Vec<String> {
    roster_day_reminders(pool, date(move_date))
        .into_iter()
        .map(|reminder| reminder.user_id)
        .collect()
}

#[test]
fn tells_every_pooler_on_a_modification_date() {
    let pool = pool(
        vec![pooler("ana", true), pooler("ben", true)],
        &["2025-12-01", "2026-01-15"],
    );

    assert_eq!(reminded(&pool, "2026-01-15"), ["ana", "ben"]);
}

#[test]
fn says_nothing_on_any_other_day() {
    let pool = pool(vec![pooler("ana", true)], &["2025-12-01"]);

    assert!(reminded(&pool, "2025-12-02").is_empty());
}

#[test]
fn carries_the_pool_and_the_date() {
    let pool = pool(vec![pooler("ana", true)], &["2025-12-01"]);

    let due = roster_day_reminders(&pool, date("2025-12-01"));

    assert_eq!(due[0].pool_name, "Ligue du vendredi");
    assert_eq!(due[0].move_date, date("2025-12-01"));
}

#[test]
fn says_nothing_before_the_season_starts() {
    // Every day is open before the first game, so there is nothing to
    // announce — even on a date the owner happened to list.
    let pool = pool(vec![pooler("ana", true)], &["2025-10-05"]);

    assert!(reminded(&pool, "2025-10-05").is_empty());
}

#[test]
fn says_nothing_for_a_pool_that_is_not_under_way() {
    for status in [
        PoolState::Created,
        PoolState::Draft,
        PoolState::Dynasty,
        PoolState::Final,
    ] {
        let mut pool = pool(vec![pooler("ana", true)], &["2025-12-01"]);
        pool.status = status;

        assert!(reminded(&pool, "2025-12-01").is_empty());
    }
}

#[test]
fn tells_the_owner_once_for_the_spots_they_keep() {
    let pool = pool(
        vec![
            pooler("ana", true),
            pooler("spot-1", false),
            pooler("spot-2", false),
        ],
        &["2025-12-01"],
    );

    assert_eq!(reminded(&pool, "2025-12-01"), ["ana", OWNER]);
}

#[test]
fn does_not_tell_an_owner_who_plays_twice() {
    let pool = pool(
        vec![pooler(OWNER, true), pooler("spot-1", false)],
        &["2025-12-01"],
    );

    assert_eq!(reminded(&pool, "2025-12-01"), [OWNER]);
}

#[test]
fn skips_a_date_it_cannot_read() {
    let pool = pool(vec![pooler("ana", true)], &["not-a-date", "2025-12-01"]);

    assert_eq!(reminded(&pool, "2025-12-01"), ["ana"]);
}
