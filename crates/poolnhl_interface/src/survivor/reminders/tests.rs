//! Who a survivor date reminds, and when.
//!
//! The timing is the part that cannot be exercised through the service: the
//! league's feed only records finished days, and a reminder is about a day
//! still to come. So it is pinned down here, against games with start times
//! relative to a fixed "now".

use std::collections::HashSet;

use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};

use super::*;
use crate::survivor::model::PickOutcome;
use crate::survivor::model::{ParticipantStatus, SurvivorSettings, SurvivorState, SurvivorUser};
use crate::survivor::picks::{SurvivorGameState, SurvivorPick};

const OWNER: &str = "owner";
const WEEK: u16 = 1;

fn now() -> DateTime<Utc> {
    // A Saturday, 15:00 UTC — 10:00 or 11:00 in Montreal.
    Utc.with_ymd_and_hms(2025, 11, 1, 15, 0, 0).unwrap()
}

fn game(home: u32, away: u32, starts_in: Duration) -> SurvivorGame {
    SurvivorGame {
        home_team_id: home,
        away_team_id: away,
        home_score: None,
        away_score: None,
        state: SurvivorGameState::Upcoming,
        start_time_utc: Some((now() + starts_in).to_rfc3339()),
        period: None,
        period_type: None,
        time_remaining: None,
        in_intermission: false,
    }
}

fn started(home: u32, away: u32) -> SurvivorGame {
    SurvivorGame {
        state: SurvivorGameState::Live,
        ..game(home, away, Duration::hours(-1))
    }
}

/// A pool with the given participants and nothing else: no picks, every date
/// open.
fn pool(participants: Vec<SurvivorUser>) -> SurvivorPool {
    let mut pool = SurvivorPool::new_at(
        "Les Boys",
        OWNER,
        &SurvivorSettings::new(),
        20252026,
        "2025-10-07",
        "2026-04-16",
        NaiveDate::from_ymd_opt(2025, 9, 1).unwrap(),
    )
    .unwrap();
    pool.status = SurvivorState::InProgress;
    pool.participants = participants;
    pool
}

fn pick(participant: &str, week: u16, team_id: u32) -> SurvivorPick {
    SurvivorPick {
        pool_name: "Les Boys".to_string(),
        participant_id: participant.to_string(),
        week,
        cycle: 1,
        team_id,
        outcome: PickOutcome::Pending,
        date_picked: 0,
        date_modified: None,
    }
}

/// Four teams playing, two games, neither started.
fn evening() -> Vec<SurvivorGame> {
    vec![
        game(1, 2, Duration::hours(2)),
        game(3, 4, Duration::hours(4)),
    ]
}

const ELIGIBLE: [u32; 4] = [1, 2, 3, 4];

fn reminders_for(pool: &SurvivorPool, picks: &[SurvivorPick]) -> Vec<SurvivorPickReminder> {
    pick_reminders(
        pool,
        WEEK,
        picks,
        &ELIGIBLE,
        &HashSet::new(),
        &evening(),
        now(),
    )
}

mod timing {
    use super::*;

    #[test]
    fn is_not_due_more_than_three_hours_before_the_first_game() {
        let games = vec![game(1, 2, Duration::hours(3) + Duration::minutes(1))];

        assert!(!pick_reminder_is_due(&games, now()));
    }

    #[test]
    fn is_due_three_hours_before_the_first_game() {
        let games = vec![
            game(1, 2, Duration::hours(3)),
            game(3, 4, Duration::hours(6)),
        ];

        assert!(pick_reminder_is_due(&games, now()));
    }

    #[test]
    fn measures_from_the_first_game_not_the_last() {
        // An afternoon game and an evening one: the afternoon one decides.
        let games = vec![
            game(3, 4, Duration::hours(8)),
            game(1, 2, Duration::hours(2)),
        ];

        assert!(pick_reminder_is_due(&games, now()));
    }

    #[test]
    fn is_still_due_once_games_are_under_way_while_some_are_left() {
        /*
        A team can be picked until its own game starts, so somebody the timer
        missed earlier — or who turned notifications on at lunch — can still
        act on it.
        */
        let games = vec![started(1, 2), game(3, 4, Duration::hours(3))];

        assert!(pick_reminder_is_due(&games, now()));
    }

    #[test]
    fn is_over_once_every_game_has_started() {
        let games = vec![started(1, 2), started(3, 4)];

        assert!(!pick_reminder_is_due(&games, now()));
    }

    #[test]
    fn is_never_due_without_games() {
        // The league's feed unreachable reads the same as no games, and a
        // reminder sent on an answer we never got is a guess.
        assert!(!pick_reminder_is_due(&[], now()));
    }

    #[test]
    fn is_never_due_when_no_game_says_when_it_starts() {
        let mut undated = game(1, 2, Duration::hours(1));
        undated.start_time_utc = None;

        assert!(!pick_reminder_is_due(&[undated], now()));
    }
}

mod who {
    use super::*;

    #[test]
    fn reminds_whoever_has_not_picked() {
        let pool = pool(vec![
            SurvivorUser::new("ana", "Ana", 0),
            SurvivorUser::new("ben", "Ben", 0),
        ]);

        let due = reminders_for(&pool, &[pick("ana", WEEK, 1)]);

        assert_eq!(due.len(), 1);
        assert_eq!(due[0].user_id, "ben");
        assert!(due[0].own_pick_missing);
        assert_eq!(due[0].managed_spots_missing, 0);
        assert_eq!(due[0].week, WEEK);
    }

    #[test]
    fn a_pick_on_another_date_does_not_count_for_this_one() {
        let pool = pool(vec![SurvivorUser::new("ana", "Ana", 0)]);

        let due = reminders_for(&pool, &[pick("ana", WEEK + 1, 1)]);

        assert_eq!(due.len(), 1);
    }

    #[test]
    fn leaves_out_whoever_is_eliminated() {
        let mut out = SurvivorUser::new("ben", "Ben", 0);
        out.status = ParticipantStatus::Eliminated;
        let pool = pool(vec![out]);

        assert!(reminders_for(&pool, &[]).is_empty());
    }

    #[test]
    fn leaves_out_a_pool_that_is_over() {
        let mut pool = pool(vec![SurvivorUser::new("ana", "Ana", 0)]);
        pool.status = SurvivorState::Final;

        assert!(reminders_for(&pool, &[]).is_empty());
    }

    #[test]
    fn leaves_out_somebody_with_nothing_left_to_pick() {
        /*
        Every team playing today is one they have used this cycle. A reminder
        would send them to a pick screen with every button greyed out.
        */
        let pool = pool(vec![SurvivorUser::new("ana", "Ana", 0)]);
        let earlier: Vec<SurvivorPick> = ELIGIBLE
            .iter()
            .enumerate()
            .map(|(index, team)| pick("ana", WEEK + 1 + index as u16, *team))
            .collect();

        assert!(reminders_for(&pool, &earlier).is_empty());
    }

    #[test]
    fn leaves_out_somebody_whose_open_teams_have_all_started() {
        // Ana has used 3 and 4; 1 and 2 are left, and their game is under way.
        let pool = pool(vec![SurvivorUser::new("ana", "Ana", 0)]);
        let picks = [pick("ana", WEEK + 1, 3), pick("ana", WEEK + 2, 4)];
        let games = vec![started(1, 2), game(3, 4, Duration::hours(3))];
        let started_teams: HashSet<u32> = [1, 2].into();

        let due = pick_reminders(
            &pool,
            WEEK,
            &picks,
            &ELIGIBLE,
            &started_teams,
            &games,
            now(),
        );

        assert!(due.is_empty());
    }

    #[test]
    fn still_reminds_somebody_with_a_team_yet_to_play() {
        let pool = pool(vec![SurvivorUser::new("ana", "Ana", 0)]);
        let games = vec![started(1, 2), game(3, 4, Duration::hours(3))];
        let started_teams: HashSet<u32> = [1, 2].into();

        let due = pick_reminders(&pool, WEEK, &[], &ELIGIBLE, &started_teams, &games, now());

        assert_eq!(due.len(), 1);
        // And says so, rather than "the first game starts soon".
        assert!(due[0].games_under_way);
    }

    #[test]
    fn counts_spots_kept_for_others_against_the_owner() {
        /*
        A pool of friends where one organiser entered everybody: nobody else
        has an account, so nobody else can be told. The organiser picks for
        them, and is the one reminded — once, with the count.
        */
        let pool = pool(vec![
            SurvivorUser::managed("spot-1", "Marc", 0),
            SurvivorUser::managed("spot-2", "Julie", 0),
            SurvivorUser::managed("spot-3", "Luc", 0),
        ]);

        let due = reminders_for(&pool, &[pick("spot-3", WEEK, 1)]);

        assert_eq!(due.len(), 1);
        assert_eq!(due[0].user_id, OWNER);
        assert!(!due[0].own_pick_missing);
        assert_eq!(due[0].managed_spots_missing, 2);
    }

    #[test]
    fn folds_the_owners_own_spot_and_the_ones_they_keep_into_one_reminder() {
        let pool = pool(vec![
            SurvivorUser::new(OWNER, "Owner", 0),
            SurvivorUser::managed("spot-1", "Marc", 0),
        ]);

        let due = reminders_for(&pool, &[]);

        assert_eq!(due.len(), 1);
        assert!(due[0].own_pick_missing);
        assert_eq!(due[0].managed_spots_missing, 1);
    }

    #[test]
    fn does_not_remind_the_owner_for_spots_that_have_picked() {
        let pool = pool(vec![
            SurvivorUser::new(OWNER, "Owner", 0),
            SurvivorUser::managed("spot-1", "Marc", 0),
        ]);

        let due = reminders_for(&pool, &[pick(OWNER, WEEK, 1), pick("spot-1", WEEK, 3)]);

        assert!(due.is_empty());
    }

    #[test]
    fn is_in_a_stable_order() {
        let pool = pool(vec![
            SurvivorUser::new("zoe", "Zoé", 0),
            SurvivorUser::new("ana", "Ana", 0),
            SurvivorUser::new("max", "Max", 0),
        ]);

        let ids: Vec<String> = reminders_for(&pool, &[])
            .into_iter()
            .map(|reminder| reminder.user_id)
            .collect();

        assert_eq!(ids, ["ana", "max", "zoe"]);
    }
}
