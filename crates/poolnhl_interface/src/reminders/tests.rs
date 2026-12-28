//! What a reminder says, where a tap takes it, and how it is told apart from
//! the next one.

use chrono::NaiveDate;

use super::*;

fn date(value: &str) -> NaiveDate {
    NaiveDate::parse_from_str(value, "%Y-%m-%d").unwrap()
}

fn survivor(own: bool, spots: u16, under_way: bool) -> Reminder {
    Reminder::SurvivorPick(SurvivorPickReminder {
        pool_name: "Les Boys".to_string(),
        week: 4,
        user_id: "ana".to_string(),
        own_pick_missing: own,
        managed_spots_missing: spots,
        games_under_way: under_way,
    })
}

fn roster_day() -> Reminder {
    Reminder::RosterDay(RosterDayReminder {
        pool_name: "Ligue du vendredi".to_string(),
        move_date: date("2025-12-01"),
        user_id: "ben".to_string(),
    })
}

const TODAY: &str = "2025-11-30";

mod keys {
    use super::*;

    #[test]
    fn are_per_pool_and_date_never_per_run() {
        assert_eq!(survivor(true, 0, false).key(), "Les Boys/4");
        assert_eq!(roster_day().key(), "Ligue du vendredi/2025-12-01");
    }

    #[test]
    fn do_not_depend_on_what_the_text_says() {
        // The same date reminded first before the games and again once they
        // are under way is one reminder, and the ledger must see it as one.
        assert_eq!(
            survivor(true, 0, false).key(),
            survivor(true, 2, true).key()
        );
    }

    #[test]
    fn name_the_kind_and_the_account() {
        assert_eq!(survivor(true, 0, false).kind(), ReminderKind::SurvivorPick);
        assert_eq!(roster_day().kind(), ReminderKind::RosterDay);
        assert_eq!(roster_day().user_id(), "ben");
        assert_eq!(ReminderKind::SurvivorPick.as_str(), "survivor_pick");
        assert_eq!(ReminderKind::RosterDay.as_str(), "roster_day");
    }
}

mod preferences {
    use super::*;

    #[test]
    fn each_kind_reads_its_own_switch() {
        let only_survivor = PushPreferences {
            survivor_pick: true,
            roster_day: false,
        };

        assert!(ReminderKind::SurvivorPick.allowed_by(&only_survivor));
        assert!(!ReminderKind::RosterDay.allowed_by(&only_survivor));
    }

    #[test]
    fn everything_is_on_by_default() {
        let defaults = PushPreferences::default();

        assert!(ReminderKind::SurvivorPick.allowed_by(&defaults));
        assert!(ReminderKind::RosterDay.allowed_by(&defaults));
    }
}

mod survivor_text {
    use super::*;

    fn body(reminder: Reminder, language: Language) -> String {
        reminder
            .notification(date(TODAY))
            .in_language(language)
            .body
            .clone()
    }

    #[test]
    fn says_whose_pick_is_missing() {
        assert_eq!(
            body(survivor(true, 0, false), Language::En),
            "You have not picked a team for today yet. The first game starts soon."
        );
        assert_eq!(
            body(survivor(false, 1, false), Language::En),
            "One spot you manage has no team picked for today. The first game starts soon."
        );
        assert_eq!(
            body(survivor(false, 3, false), Language::En),
            "3 spots you manage have no team picked for today. The first game starts soon."
        );
        assert_eq!(
            body(survivor(true, 2, false), Language::En),
            "You and 2 spots you manage have no team picked for today. The first game starts soon."
        );
    }

    #[test]
    fn does_not_say_soon_about_games_under_way() {
        let text = body(survivor(true, 0, true), Language::En);

        assert!(!text.contains("soon"));
        assert!(text.contains("teams still to play can be picked"));
    }

    #[test]
    fn is_written_in_french_too() {
        assert_eq!(
            body(survivor(true, 0, false), Language::Fr),
            "Vous n'avez pas encore choisi d'équipe pour aujourd'hui. Le premier match commence bientôt."
        );
        assert!(
            body(survivor(false, 3, true), Language::Fr).starts_with("3 places que vous gérez")
        );
    }

    #[test]
    fn is_titled_with_the_pool_and_opens_it() {
        let notification = survivor(true, 0, false).notification(date(TODAY));

        assert_eq!(notification.en.title, "Les Boys");
        assert_eq!(notification.en.url, "/en/survivor/Les%20Boys");
        assert_eq!(notification.fr.url, "/fr/survivor/Les%20Boys");
    }

    #[test]
    fn is_tagged_so_a_second_copy_replaces_the_first() {
        let notification = survivor(true, 0, false).notification(date(TODAY));

        assert_eq!(
            notification.en.tag.as_deref(),
            Some("survivor-pick:Les Boys:4")
        );
        assert!(!notification.en.renotify);
    }
}

mod roster_text {
    use super::*;

    #[test]
    fn says_tomorrow_the_afternoon_before() {
        // The window opens at noon the day before the date; the reminder goes
        // out then, and the deadline is the next day's noon.
        let notification = roster_day().notification(date("2025-11-30"));

        assert!(notification.en.body.contains("until noon tomorrow"));
        assert!(notification.fr.body.contains("jusqu'à midi demain"));
    }

    #[test]
    fn says_today_on_the_morning_of() {
        // A run that only reaches somebody on the morning of the date — they
        // turned notifications on overnight — must not send them to tomorrow.
        let notification = roster_day().notification(date("2025-12-01"));

        assert!(notification.en.body.contains("until noon today"));
        assert!(notification.fr.body.contains("jusqu'à midi aujourd'hui"));
    }

    #[test]
    fn opens_the_pool() {
        let notification = roster_day().notification(date(TODAY));

        assert_eq!(notification.en.title, "Ligue du vendredi");
        assert_eq!(notification.en.url, "/en/pool/Ligue%20du%20vendredi");
        assert_eq!(
            notification.en.tag.as_deref(),
            Some("roster-day:Ligue du vendredi:2025-12-01")
        );
    }
}

mod urls {
    use super::*;

    #[test]
    fn encode_what_people_type_into_a_pool_name() {
        // Accents are UTF-8 bytes, each percent-encoded — what the app's own
        // links produce through `encodeURIComponent`.
        assert_eq!(path_segment("Les Boys"), "Les%20Boys");
        assert_eq!(path_segment("Pool d'Élise"), "Pool%20d%27%C3%89lise");
        assert_eq!(path_segment("a/b?c#d"), "a%2Fb%3Fc%23d");
    }

    #[test]
    fn leave_the_unreserved_characters_alone() {
        assert_eq!(path_segment("pool-2025_v2.~x"), "pool-2025_v2.~x");
    }

    #[test]
    fn read_any_french_locale_as_french() {
        assert_eq!(Language::of(Some("fr")), Language::Fr);
        assert_eq!(Language::of(Some("fr-CA")), Language::Fr);
        assert_eq!(Language::of(Some("FR")), Language::Fr);
        assert_eq!(Language::of(Some("en")), Language::En);
        assert_eq!(Language::of(Some("es")), Language::En);
        assert_eq!(Language::of(None), Language::En);
    }
}
