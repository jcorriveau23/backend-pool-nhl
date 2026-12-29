//! The survivor pool, on MongoDB.
//!
//! Two collections, and the split between them is what lets a pool hold
//! hundreds of people:
//!
//! - `survivor_pools` holds the pool — settings, participants, weeks. It is
//!   read on every request and written only when the pool itself changes:
//!   somebody joins, a date settles. Writes take the same optimistic lock on
//!   `date_updated` the roster pool uses.
//! - `survivor_picks` holds one document per (pool, participant, week). A pick
//!   is an insert that touches nothing anybody else is writing, so a Saturday
//!   morning of hundreds of concurrent picks is hundreds of independent inserts
//!   rather than hundreds of contenders for one document's lock.
//!
//! The two rules of the game are unique indexes on that second collection, not
//! checks in this file. A check here would be read-then-write, and two picks
//! racing each other would both pass it; an index cannot be raced.

use std::collections::{HashMap, HashSet};

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use futures::stream::TryStreamExt;
use mongodb::bson::{Document, doc, to_bson};
use mongodb::options::{FindOneAndUpdateOptions, IndexOptions, ReturnDocument};
use mongodb::{Collection, IndexModel};
use uuid::Uuid;

use poolnhl_interface::clock::current_game_day;
use poolnhl_interface::errors::{AppError, Result};
use poolnhl_interface::reminders::SurvivorPickReminder;
use poolnhl_interface::survivor::model::{
    DateClock, PickOutcome, RevealedPick, SurvivorPool, SurvivorPoolShort, SurvivorStandingRow,
    SurvivorStandings, UsedTeam, WeekStatus, available_team_ids, is_blocked, plan_pick,
    teams_left_in_cycle,
};
use poolnhl_interface::survivor::picks::{
    SurvivorGame, SurvivorGameState, SurvivorPick, SurvivorPickOptions, SurvivorPickView,
    date_has_begun, decided_teams, pick_window_closed, teams_closed_to_picks,
};
use poolnhl_interface::survivor::reminders::{pick_reminder_is_due, pick_reminders};
use poolnhl_interface::survivor::requests::{
    AddSurvivorParticipantRequest, JoinSurvivorRequest, LeaveSurvivorRequest, MakePickRequest,
    ParticipantLinkRequest, RenameSurvivorParticipantRequest, RequestParticipantLinkRequest,
    SettleWeekRequest, SurvivorCreationRequest, SurvivorDeletionRequest,
    UpdateSurvivorSettingsRequest,
};
use poolnhl_interface::survivor::service::SurvivorService;

use crate::database_connection::DatabaseConnection;
use crate::database_connection::{bson_err, mongo_err};
use crate::services::nhl_schedule_service::{DayGame, GameState, NhlScheduleService, TeamResult};

/// Mongo's duplicate-key error. A pick that trips a unique index is a rule being
/// enforced, not a failure, so it is turned into the message the participant
/// should read rather than a 500.
const DUPLICATE_KEY: i32 = 11000;

/// How far the clock has got through one of a pool's dates.
///
/// The default is a date still to come: nothing published, nothing closed,
/// nothing decided. Which is also what a date answers with when the league's
/// feed cannot be reached.
#[derive(Debug, Default, Clone)]
struct WeekClock {
    /// Its first game has started, so its picks are everybody's to see.
    has_begun: bool,
    /// Teams already in play, sorted. A pick on one of them cannot move.
    started_team_ids: Vec<u32>,
    /// Teams whose game is over and went their way, and the ones it did not,
    /// both sorted. What the standings shows for a date the owner has yet to
    /// settle.
    won_team_ids: Vec<u32>,
    lost_team_ids: Vec<u32>,
    /// Every game of it has started, so there is nothing left to pick.
    pick_window_closed: bool,
}

impl WeekClock {
    /// The clock as the standings sends it for `week`.
    fn into_date_clock(self, week: u16) -> DateClock {
        DateClock {
            week,
            started_team_ids: self.started_team_ids,
            won_team_ids: self.won_team_ids,
            lost_team_ids: self.lost_team_ids,
            pick_window_closed: self.pick_window_closed,
        }
    }
}

/// A set of team ids as a payload carries them: sorted, so a client diffing
/// two reads does not see a reordering as a change.
fn sorted(team_ids: HashSet<u32>) -> Vec<u32> {
    let mut sorted: Vec<u32> = team_ids.into_iter().collect();
    sorted.sort_unstable();
    sorted
}

#[derive(Clone)]
pub struct MongoSurvivorService {
    pools: Collection<SurvivorPool>,
    picks: Collection<SurvivorPick>,
    schedule: NhlScheduleService,
}

impl MongoSurvivorService {
    pub fn new(db: DatabaseConnection, schedule: NhlScheduleService) -> Self {
        Self {
            pools: db.collection::<SurvivorPool>("survivor_pools"),
            picks: db.collection::<SurvivorPick>("survivor_picks"),
            schedule,
        }
    }

    async fn pool_by_name(&self, name: &str) -> Result<SurvivorPool> {
        self.pools
            .find_one(doc! {"name": name}, None)
            .await
            .map_err(mongo_err)?
            .ok_or_else(|| AppError::NotFound {
                msg: format!("no survivor pool found with name '{name}'"),
            })
    }

    /// Apply `update` to the pool only if it has not changed since it was read
    /// at `expected_version`.
    ///
    /// The same optimistic lock the roster pool uses. It guards the pool
    /// document only — a pick never comes through here, which is the point.
    async fn update_pool(
        &self,
        mut update: Document,
        pool_name: &str,
        expected_version: i64,
    ) -> Result<SurvivorPool> {
        update
            .get_document_mut("$set")
            .map_err(|e| AppError::BsonError {
                msg: format!("a survivor pool update must carry a `$set` document: {e}"),
            })?
            .insert("date_updated", next_version(expected_version));

        let options = FindOneAndUpdateOptions::builder()
            .return_document(ReturnDocument::After)
            .build();

        let updated = self
            .pools
            .find_one_and_update(
                doc! {"name": pool_name, "date_updated": expected_version},
                update,
                options,
            )
            .await
            .map_err(mongo_err)?;

        match updated {
            Some(pool) => Ok(pool),
            // The filter matched nothing: either the pool is gone, or its
            // version moved on. Tell those apart so the client gets 404 vs 409.
            None => match self
                .pools
                .find_one(doc! {"name": pool_name}, None)
                .await
                .map_err(mongo_err)?
            {
                Some(_) => Err(AppError::ConflictError {
                    msg: "This pool was modified by someone else while you were editing it. \
                          Refresh and try again."
                        .to_string(),
                }),
                None => Err(AppError::NotFound {
                    msg: format!("no survivor pool found with name '{pool_name}'"),
                }),
            },
        }
    }

    /// Write back the pool's pending invitations and nothing else.
    ///
    /// Filing, withdrawing and declining one all touch that single field, which
    /// is why they share this. Accepting does not: it moves a spot's id, so it
    /// writes the participant list too and re-keys the picks.
    async fn write_links(&self, pool: &SurvivorPool) -> Result<SurvivorPool> {
        self.update_pool(
            doc! {"$set": doc!{
                "pending_participant_links":
                    to_bson(&pool.pending_participant_links).map_err(bson_err)?,
            }},
            &pool.name,
            pool.date_updated,
        )
        .await
    }

    /// Every pick a participant has made in a pool.
    ///
    /// At most one per date, so this is a few dozen small documents off a
    /// covered index — which is why the used-team rule can be decided per
    /// request without the pool carrying a copy of it.
    async fn participant_picks(
        &self,
        pool_name: &str,
        participant_id: &str,
    ) -> Result<Vec<SurvivorPick>> {
        let cursor = self
            .picks
            .find(
                doc! {"pool_name": pool_name, "participant_id": participant_id},
                None,
            )
            .await
            .map_err(mongo_err)?;

        cursor.try_collect().await.map_err(mongo_err)
    }

    /// Every pick in a pool, any date. What a reminder needs to know which
    /// teams each participant has already used.
    async fn pool_picks(&self, pool_name: &str) -> Result<Vec<SurvivorPick>> {
        let cursor = self
            .picks
            .find(doc! {"pool_name": pool_name}, None)
            .await
            .map_err(mongo_err)?;

        cursor.try_collect().await.map_err(mongo_err)
    }

    async fn week_picks(&self, pool_name: &str, week: u16) -> Result<Vec<SurvivorPick>> {
        let cursor = self
            .picks
            .find(doc! {"pool_name": pool_name, "week": week as i32}, None)
            .await
            .map_err(mongo_err)?;

        cursor.try_collect().await.map_err(mongo_err)
    }

    /// The teams playing on a week's date, reading them from the league the
    /// first time and keeping them on the week after that.
    ///
    /// A past Saturday's schedule never changes, and a settlement must not
    /// depend on the league's API being reachable months later, so the list is
    /// written back onto the pool once known.
    async fn eligible_teams(&self, pool: &SurvivorPool, week: u16) -> Result<Vec<u32>> {
        let week_entry = pool.week(week)?;

        // Once a date has been settled its list is on the pool, and that copy
        // is the authority: a settlement read back months later must not depend
        // on the league's feed still being reachable, or still agreeing.
        if !week_entry.eligible_team_ids.is_empty() {
            return Ok(week_entry.eligible_team_ids.clone());
        }

        // Otherwise from the league, through the schedule service's own cache.
        // Deliberately without writing it back to the pool: this is the read
        // path, and hundreds of people opening the pick screen on the same
        // morning would be hundreds of writers contending for one document's
        // optimistic lock, almost all of them losing. `settle_week` persists
        // the list instead, once, as it applies the results.
        self.schedule.teams_playing_on(&week_entry.pick_date).await
    }

    /// The date's games, as the pool's own type.
    ///
    /// One reading of the schedule service's fixture cache, which is the same
    /// read `eligible_teams` goes through — so asking for both on one pick
    /// screen is still one call upstream.
    async fn date_games(&self, pick_date: &str) -> Result<Vec<SurvivorGame>> {
        Ok(self
            .schedule
            .games_on(pick_date)
            .await?
            .iter()
            .map(survivor_game)
            .collect())
    }

    /// Where `week` stands against the clock: whether it has begun, and which
    /// of its teams are already in play.
    ///
    /// The first puck drop **reveals** the picks, while the **deadline** is the
    /// last one, since a team can be picked until its own game starts. In
    /// between, the field's picks are public, the teams yet to play are still
    /// open, and `started_team_ids` is what tells those two apart per pick.
    ///
    /// The deadline is not here: the only caller that needs it is the pick
    /// screen, which has the date's games in hand already and reads
    /// `pick_window_closed` off them directly rather than through this.
    ///
    /// Which dates are asked of the feed, and which are answered from the
    /// pool document alone: a date whose Saturday has not arrived has started
    /// nothing, so it needs no reading. The date being played is asked
    /// whatever its `pick_date` says, since that is the one the pick screen
    /// has already put in the fixture cache and the one a test drives through
    /// a recorded day.
    ///
    /// Normally that is a single reading of the feed however many weeks a
    /// season has. It is more only when an organiser is behind on settling,
    /// and a finished Saturday is cached for good once read, so being behind
    /// costs one reading per date and not one per page view.
    ///
    /// Best effort on that reading, and the direction of the guess matters: a
    /// feed we cannot reach leaves the date unbegun, which withholds the
    /// field's picks rather than publishing them early, marks no pick as
    /// locked rather than calling one final before it is, and decides nothing
    /// rather than showing a result the games did not produce. A late pick is
    /// refused regardless, because `make_pick` requires the same answer and
    /// does not settle for not having it.
    async fn week_clock(&self, pool: &SurvivorPool, week: u16) -> Result<WeekClock> {
        let entry = pool.week(week)?;

        // Played out whatever the clock says: a settled date is done with, and
        // a `Locked` one was closed by its owner back when that was a button.
        if !matches!(entry.status, WeekStatus::Open) {
            // Nothing on it is marked as locked or decided: a settled date's
            // picks carry the outcome the settlement wrote onto each of them,
            // and marking the column as well would be saying it twice.
            return Ok(WeekClock {
                has_begun: true,
                ..WeekClock::default()
            });
        }

        let is_current = pool.current_week().map(|current| current.week) == Some(week);
        let date_has_arrived = NaiveDate::parse_from_str(&entry.pick_date, "%Y-%m-%d")
            .map(|pick_date| pick_date <= current_game_day())
            // A date we cannot read is asked about rather than assumed: the
            // games themselves answer truthfully either way.
            .unwrap_or(true);

        if !is_current && !date_has_arrived {
            return Ok(WeekClock::default());
        }

        let games = self.date_games(&entry.pick_date).await.unwrap_or_default();
        let now = Utc::now();
        let decided = decided_teams(&games);

        Ok(WeekClock {
            has_begun: date_has_begun(&games, now),
            started_team_ids: sorted(teams_closed_to_picks(&games, now)),
            won_team_ids: sorted(decided.won),
            lost_team_ids: sorted(decided.lost),
            pick_window_closed: pick_window_closed(&games, now),
        })
    }

    /// Build the pick screen's data for a participant.
    async fn pick_options(
        &self,
        pool: &SurvivorPool,
        user_id: &str,
        week: u16,
    ) -> Result<SurvivorPickOptions> {
        let eligible = self.eligible_teams(pool, week).await?;
        self.pick_options_from(pool, user_id, week, eligible).await
    }

    /// The pick screen, built from a fixture list already in hand.
    ///
    /// `make_pick` resolves the teams to validate against and then answers with
    /// the screen; going through `pick_options` would resolve them a second
    /// time.
    async fn pick_options_from(
        &self,
        pool: &SurvivorPool,
        user_id: &str,
        week: u16,
        eligible: Vec<u32>,
    ) -> Result<SurvivorPickOptions> {
        let week_entry = pool.week(week)?;

        let picks = self.participant_picks(&pool.name, user_id).await?;
        let used: Vec<UsedTeam> = picks.iter().map(SurvivorPick::used_team).collect();

        let league_team_count = pool.settings.league_team_count;
        let current_pick = picks
            .iter()
            .find(|pick| pick.week == week)
            .map(|pick| pick.team_id);

        // Best effort: a feed that cannot be reached costs the screen its "who
        // plays whom" rather than the whole pick. A settled date reads its
        // legal teams from the pool document above and does not depend on this
        // either.
        //
        // What it now also carries is the deadline, and the same best-effort
        // answer is the right one there. An empty list closes nothing, so the
        // screen offers the pick and `make_pick` — which insists on the feed —
        // is what refuses it. The alternative is a screen that greys out a
        // whole date because one upstream call failed.
        let games: Vec<SurvivorGame> = self
            .date_games(&week_entry.pick_date)
            .await
            .unwrap_or_default();

        let now = Utc::now();
        let started = teams_closed_to_picks(&games, now);
        let window_closed = pick_window_closed(&games, now);
        let has_begun = date_has_begun(&games, now);

        Ok(SurvivorPickOptions {
            week,
            pick_date: week_entry.pick_date.clone(),
            available_team_ids: available_team_ids(&used, &eligible, league_team_count),
            used_team_ids: used.iter().map(|team| team.team_id).collect(),
            started_team_ids: eligible
                .iter()
                .copied()
                .filter(|team_id| started.contains(team_id))
                .collect(),
            teams_left_in_cycle: teams_left_in_cycle(&used, league_team_count),
            is_blocked: is_blocked(&used, &eligible, league_team_count),
            can_pick: !window_closed && pool.validate_can_pick(user_id, week).is_ok(),
            date_has_begun: has_begun,
            pick_window_closed: window_closed,
            eligible_team_ids: eligible,
            current_pick,
            games,
        })
    }
}

/// A game as the pick screen receives it.
///
/// The conversion is here rather than a `From` on either type: the interface
/// crate, where [`SurvivorGame`] lives, knows nothing of the schedule service.
fn survivor_game(game: &DayGame) -> SurvivorGame {
    SurvivorGame {
        home_team_id: game.home_team_id,
        away_team_id: game.away_team_id,
        home_score: game.home_score,
        away_score: game.away_score,
        state: match game.state {
            GameState::Upcoming => SurvivorGameState::Upcoming,
            GameState::Live => SurvivorGameState::Live,
            GameState::Final => SurvivorGameState::Final,
            GameState::Abandoned => SurvivorGameState::Abandoned,
        },
        start_time_utc: game.start_time_utc.clone(),
        period: game.period,
        period_type: game.period_type.clone(),
        time_remaining: game.time_remaining.clone(),
        in_intermission: game.in_intermission,
    }
}

/// The next value of a pool's `date_updated` version stamp.
///
/// A wall-clock millisecond timestamp, forced to strictly increase so two
/// writes landing in the same millisecond still produce distinct versions.
fn next_version(current_version: i64) -> i64 {
    Utc::now().timestamp_millis().max(current_version + 1)
}

/// The position of a week in the pool's `weeks` array, for a positional `$set`.
fn week_index(pool: &SurvivorPool, week: u16) -> Result<usize> {
    pool.weeks
        .iter()
        .position(|candidate| candidate.week == week)
        .ok_or_else(|| AppError::NotFound {
            msg: format!("'{}' has no week {week}.", pool.name),
        })
}

/// Whether a Mongo error is a unique index rejecting a write.
///
/// The index is how the rules of the game are enforced, so hitting one is an
/// expected outcome with a message for the participant — not a 500.
///
/// Shared with the push service, which has its own unique index and the same
/// need to tell a rule from a fault.
pub(crate) fn is_duplicate_key(error: &mongodb::error::Error) -> bool {
    use mongodb::error::{ErrorKind, WriteFailure};

    match error.kind.as_ref() {
        ErrorKind::Write(WriteFailure::WriteError(write_error)) => {
            write_error.code == DUPLICATE_KEY
        }
        ErrorKind::BulkWrite(bulk) => bulk
            .write_errors
            .as_ref()
            .is_some_and(|errors| errors.iter().any(|e| e.code == DUPLICATE_KEY)),
        _ => false,
    }
}

#[async_trait]
impl SurvivorService for MongoSurvivorService {
    async fn init_indexes(&self) -> Result<()> {
        let unique = || IndexOptions::builder().unique(true).build();

        self.pools
            .create_index(
                IndexModel::builder()
                    .keys(doc! {"name": 1})
                    .options(unique())
                    .build(),
                None,
            )
            .await
            .map_err(mongo_err)?;

        // Not unique: many pools share a season. Covers the pool listing.
        self.pools
            .create_index(IndexModel::builder().keys(doc! {"season": 1}).build(), None)
            .await
            .map_err(mongo_err)?;

        // One pick per participant per date. This is what makes a double submit
        // — two taps, two tabs, a retried request — impossible to turn into two
        // picks, without this file having to read before it writes.
        self.picks
            .create_index(
                IndexModel::builder()
                    .keys(doc! {"pool_name": 1, "participant_id": 1, "week": 1})
                    .options(unique())
                    .build(),
                None,
            )
            .await
            .map_err(mongo_err)?;

        // A team a participant has used is closed to them for the rest of that
        // pass through the league. `cycle` is in the key so the whole set
        // reopens when they have been through every team, rather than the index
        // having to be torn down.
        self.picks
            .create_index(
                IndexModel::builder()
                    .keys(doc! {"pool_name": 1, "participant_id": 1, "cycle": 1, "team_id": 1})
                    .options(unique())
                    .build(),
                None,
            )
            .await
            .map_err(mongo_err)?;

        // The reveal and the settlement both read a whole date at once.
        self.picks
            .create_index(
                IndexModel::builder()
                    .keys(doc! {"pool_name": 1, "week": 1})
                    .build(),
                None,
            )
            .await
            .map_err(mongo_err)?;

        Ok(())
    }

    async fn get_pool_by_name(&self, name: &str) -> Result<SurvivorPool> {
        self.pool_by_name(name).await
    }

    async fn list_pools(&self, season: u32) -> Result<Vec<SurvivorPoolShort>> {
        // Counted by mongo with `$size` rather than by reading the participant
        // arrays back: a listing of twenty pools of three hundred people would
        // otherwise put six thousand participant objects on the wire to arrive
        // at twenty numbers.
        //
        // It is also why this is an aggregation and not a `find` with a
        // projection. A projection narrow enough to be worth doing strips the
        // settings fields `SurvivorSettings` requires, and the document then
        // fails to deserialize.
        let pipeline = vec![
            doc! {"$match": {"season": season}},
            doc! {"$project": {
                "_id": 0,
                "name": 1,
                "owner": 1,
                "status": 1,
                "season": 1,
                "participant_count": {"$size": {"$ifNull": ["$participants", []]}},
                "max_participants": "$settings.max_participants",
            }},
        ];

        let cursor = self
            .pools
            .aggregate(pipeline, None)
            .await
            .map_err(mongo_err)?;

        let documents: Vec<Document> = cursor.try_collect().await.map_err(mongo_err)?;

        documents
            .into_iter()
            .map(|document| {
                mongodb::bson::from_document::<SurvivorPoolShort>(document).map_err(|e| {
                    AppError::BsonError {
                        msg: format!("a survivor pool listing row did not deserialize: {e}"),
                    }
                })
            })
            .collect()
    }

    async fn create_pool(
        &self,
        user_id: &str,
        req: SurvivorCreationRequest,
    ) -> Result<SurvivorPool> {
        let season_info = poolnhl_interface::pool::model::SeasonInfo::current();

        let mut pool = SurvivorPool::new(
            &req.pool_name,
            user_id,
            &req.settings,
            season_info.season,
            &season_info.start_season_date,
            &season_info.end_season_date,
        )?;

        // The owner is in their own pool from the start: one who was not would
        // have no pick to make in the pool they run.
        pool.add_participant(
            user_id,
            &req.participant_name,
            Utc::now().timestamp_millis(),
        )?;

        self.pools.insert_one(&pool, None).await.map_err(|e| {
            if is_duplicate_key(&e) {
                return AppError::CustomError {
                    msg: format!("A pool named '{}' already exists.", req.pool_name),
                };
            }
            mongo_err(e)
        })?;

        Ok(pool)
    }

    async fn delete_pool(&self, user_id: &str, req: SurvivorDeletionRequest) -> Result<()> {
        let pool = self.pool_by_name(&req.pool_name).await?;
        pool.validate_owner_rights(user_id)?;

        self.pools
            .delete_one(doc! {"name": &req.pool_name}, None)
            .await
            .map_err(mongo_err)?;

        // The picks are their own documents, so deleting the pool leaves them
        // behind unless they go too.
        self.picks
            .delete_many(doc! {"pool_name": &req.pool_name}, None)
            .await
            .map_err(mongo_err)?;

        Ok(())
    }

    async fn update_settings(
        &self,
        user_id: &str,
        req: UpdateSurvivorSettingsRequest,
    ) -> Result<SurvivorPool> {
        let pool = self.pool_by_name(&req.pool_name).await?;
        pool.validate_owner_rights(user_id)?;
        req.settings.validate()?;

        // Lowering the cap below the people already in would leave the pool
        // over its own maximum.
        if (req.settings.max_participants as usize) < pool.participants.len() {
            return Err(AppError::CustomError {
                msg: format!(
                    "'{}' already has {} participants.",
                    pool.name,
                    pool.participants.len()
                ),
            });
        }

        // Changing what a pick costs once results are in would rewrite history:
        // the strikes already recorded were counted under the old rules.
        let has_settled = pool
            .weeks
            .iter()
            .any(|week| matches!(week.status, WeekStatus::Settled));

        if has_settled
            && (req.settings.strikes_allowed != pool.settings.strikes_allowed
                || req.settings.missed_pick_is_strike != pool.settings.missed_pick_is_strike
                || req.settings.league_team_count != pool.settings.league_team_count)
        {
            return Err(AppError::CustomError {
                msg: "The pool has started; how a pick is scored can no longer change.".to_string(),
            });
        }

        self.update_pool(
            doc! {"$set": doc!{"settings": to_bson(&req.settings).map_err(bson_err)?}},
            &req.pool_name,
            pool.date_updated,
        )
        .await
    }

    async fn join_pool(&self, user_id: &str, req: JoinSurvivorRequest) -> Result<SurvivorPool> {
        let mut pool = self.pool_by_name(&req.pool_name).await?;

        pool.add_participant(
            user_id,
            &req.participant_name,
            Utc::now().timestamp_millis(),
        )?;

        // The whole list is written back rather than `$push`ed: the checks above
        // (the cap, the name nobody else has) read it, so the write has to be
        // the one that lock covers. Hundreds of joins are spread over the days
        // before the pool starts, unlike the picks, so this is not a hot path.
        self.update_pool(
            doc! {"$set": doc!{"participants": to_bson(&pool.participants).map_err(bson_err)?}},
            &req.pool_name,
            pool.date_updated,
        )
        .await
    }

    async fn add_participant(
        &self,
        user_id: &str,
        req: AddSurvivorParticipantRequest,
    ) -> Result<SurvivorPool> {
        let mut pool = self.pool_by_name(&req.pool_name).await?;

        // Generated here, never taken from the request: an id the organiser
        // could name would let them attach a pool to somebody else's account.
        let id = Uuid::new_v4().to_string();

        pool.add_managed_participant(
            user_id,
            &id,
            &req.participant_name,
            Utc::now().timestamp_millis(),
        )?;

        self.update_pool(
            doc! {"$set": doc!{"participants": to_bson(&pool.participants).map_err(bson_err)?}},
            &req.pool_name,
            pool.date_updated,
        )
        .await
    }

    async fn rename_participant(
        &self,
        user_id: &str,
        req: RenameSurvivorParticipantRequest,
    ) -> Result<SurvivorPool> {
        let mut pool = self.pool_by_name(&req.pool_name).await?;

        pool.rename_participant(user_id, &req.participant_id, &req.new_name)?;

        // The whole list again rather than a positional `$set`: the clash check
        // reads every name, so the write has to be the one the version lock
        // covers. Nothing in `survivor_picks` carries the name, so a rename
        // stops at this collection.
        self.update_pool(
            doc! {"$set": doc!{"participants": to_bson(&pool.participants).map_err(bson_err)?}},
            &req.pool_name,
            pool.date_updated,
        )
        .await
    }

    async fn leave_pool(&self, user_id: &str, req: LeaveSurvivorRequest) -> Result<SurvivorPool> {
        let mut pool = self.pool_by_name(&req.pool_name).await?;

        pool.remove_participant(user_id, &req.participant_id)?;

        let updated = self
            .update_pool(
                doc! {"$set": doc!{"participants": to_bson(&pool.participants).map_err(bson_err)?}},
                &req.pool_name,
                pool.date_updated,
            )
            .await?;

        // Their picks go with them, which also reopens the teams they had spent
        // should they rejoin before the pool starts.
        self.picks
            .delete_many(
                doc! {"pool_name": &req.pool_name, "participant_id": &req.participant_id},
                None,
            )
            .await
            .map_err(mongo_err)?;

        Ok(updated)
    }

    async fn request_participant_link(
        &self,
        user_id: &str,
        req: RequestParticipantLinkRequest,
    ) -> Result<SurvivorPool> {
        let mut pool = self.pool_by_name(&req.pool_name).await?;

        pool.request_participant_link(
            user_id,
            &req.participant_id,
            &req.email,
            Utc::now().timestamp_millis(),
        )?;

        self.write_links(&pool).await
    }

    async fn cancel_participant_link(
        &self,
        user_id: &str,
        req: ParticipantLinkRequest,
    ) -> Result<SurvivorPool> {
        let mut pool = self.pool_by_name(&req.pool_name).await?;

        pool.cancel_participant_link(user_id, &req.participant_id)?;

        self.write_links(&pool).await
    }

    async fn decline_participant_link(
        &self,
        email: &str,
        req: ParticipantLinkRequest,
    ) -> Result<SurvivorPool> {
        let mut pool = self.pool_by_name(&req.pool_name).await?;

        pool.decline_participant_link(email, &req.participant_id)?;

        self.write_links(&pool).await
    }

    /*
    Take a spot over, which moves its id to the caller's account.

    The one mutation here that reaches both collections: the pool document holds
    the participant list, and the spot's picks are their own documents keyed by
    the id that is changing.

    The picks are re-keyed **first**, and the order is the point. There is no
    transaction, so one of the two writes can land alone, and this is the half
    that can be retried: the invitation is only consumed by the pool write, so a
    failure after the picks moved leaves the link standing and accepting again
    finishes the job (the second re-key simply matches nothing). The other order
    would consume the invitation and leave the picks orphaned with no way back —
    and a spot whose picks have gone missing is worse than one still waiting,
    because the teams it had spent would read as unspent and could be picked
    twice.
    */
    async fn accept_participant_link(
        &self,
        user_id: &str,
        email: &str,
        req: ParticipantLinkRequest,
    ) -> Result<SurvivorPool> {
        let mut pool = self.pool_by_name(&req.pool_name).await?;

        // Checks the invitation and the account before anything is written, so
        // a refusal costs nothing.
        pool.accept_participant_link(user_id, email, &req.participant_id)?;

        /*
        The picks are keyed by (pool, participant, week) and (pool, participant,
        cycle, team) as unique indexes, so re-keying onto an account that
        already holds picks here would fail the write halfway through. The model
        refuses a caller who is already a participant, which covers the ordinary
        case; this covers picks left behind by an earlier spot of theirs that
        was removed, and says so rather than surfacing a duplicate-key error.
        */
        let already_held = self
            .picks
            .count_documents(
                doc! {"pool_name": &req.pool_name, "participant_id": user_id},
                None,
            )
            .await
            .map_err(mongo_err)?;

        if already_held > 0 {
            return Err(AppError::CustomError {
                msg: format!("Your account already has picks in '{}'.", req.pool_name),
            });
        }

        self.picks
            .update_many(
                doc! {"pool_name": &req.pool_name, "participant_id": &req.participant_id},
                doc! {"$set": doc!{"participant_id": user_id}},
                None,
            )
            .await
            .map_err(mongo_err)?;

        // `owner` and the assistants move with the spot when it is one of
        // theirs, so the whole of what `relink_participant` touches is written.
        self.update_pool(
            doc! {"$set": doc!{
                "owner": &pool.owner,
                "participants": to_bson(&pool.participants).map_err(bson_err)?,
                "settings.assistants": to_bson(&pool.settings.assistants).map_err(bson_err)?,
                "winners": to_bson(&pool.winners).map_err(bson_err)?,
                "pending_participant_links":
                    to_bson(&pool.pending_participant_links).map_err(bson_err)?,
            }},
            &req.pool_name,
            pool.date_updated,
        )
        .await
    }

    async fn get_pick_options(
        &self,
        user_id: &str,
        pool_name: &str,
        week: u16,
        participant_id: Option<&str>,
    ) -> Result<SurvivorPickOptions> {
        let pool = self.pool_by_name(pool_name).await?;
        let target = participant_id.unwrap_or(user_id);

        // Same rule as filing the pick, and for a sharper reason: this screen
        // carries `current_pick`, so letting anybody read anybody's would hand
        // them the field's picks before the date locks.
        if target != user_id && !pool.has_assistant_rights(user_id) {
            return Err(AppError::ForbiddenError {
                msg: format!(
                    "Only the owner of '{}' can see somebody else's picks.",
                    pool.name
                ),
            });
        }

        self.pick_options(&pool, target, week).await
    }

    async fn make_pick(&self, user_id: &str, req: MakePickRequest) -> Result<SurvivorPickOptions> {
        let pool = self.pool_by_name(&req.pool_name).await?;

        // Whose pick this is. A participant sends nothing and files their own;
        // the organiser names one of the spots they keep on somebody's behalf,
        // which have no account to file with.
        let participant_id = req.participant_id.as_deref().unwrap_or(user_id);

        pool.validate_can_pick_for(user_id, participant_id, req.week)?;

        let pick_date = pool.week(req.week)?.pick_date.clone();

        /*
        The deadline, read from the league's own schedule.

        Required here rather than best effort, unlike on the pick screen: a
        pick accepted without knowing whether the puck had dropped is a pick
        that could have been made on a result. This costs nothing an open date
        did not already cost — `eligible_teams` reaches the same cache, and
        through it the same upstream call, to find out who is playing at all.
        */
        let started = teams_closed_to_picks(&self.date_games(&pick_date).await?, Utc::now());

        let eligible = self.eligible_teams(&pool, req.week).await?;
        let existing = self.participant_picks(&pool.name, participant_id).await?;

        let current = existing.iter().find(|pick| pick.week == req.week);

        if let Some(current) = current {
            if !pool.settings.allow_pick_change {
                return Err(AppError::CustomError {
                    msg: "This pool does not allow a pick to be changed.".to_string(),
                });
            }
            if current.team_id == req.team_id {
                // Already the pick on file; nothing to write.
                return self
                    .pick_options_from(&pool, participant_id, req.week, eligible)
                    .await;
            }
            // A pick whose game has started is in. Letting it move afterwards
            // would be the one thing a per-game deadline must not allow:
            // watching your team go two down in the first and switching to a
            // team playing later that evening.
            if started.contains(&current.team_id) {
                return Err(AppError::CustomError {
                    msg: "Your pick's game has already started, so it can no longer be changed."
                        .to_string(),
                });
            }
        }

        // The team is weighed against every pick but the one being replaced —
        // otherwise changing a pick would see its own team as already spent.
        let used: Vec<UsedTeam> = existing
            .iter()
            .filter(|pick| pick.week != req.week)
            .map(SurvivorPick::used_team)
            .collect();

        let cycle = plan_pick(
            &used,
            &eligible,
            pool.settings.league_team_count,
            req.team_id,
        )?;

        // After `plan_pick`, so a team the participant has already spent is
        // told that rather than told the time: the two refusals send them to
        // different places, and the used-team one is the surprising half.
        if started.contains(&req.team_id) {
            return Err(AppError::CustomError {
                msg: "That team's game has already started.".to_string(),
            });
        }

        let now = Utc::now().timestamp_millis();

        // Upsert on the (pool, participant, week) key the unique index covers,
        // so a change replaces the pick and a first pick creates it — one round
        // trip, and a double submit cannot produce two documents. The key
        // fields themselves come from the filter, which mongo applies to the
        // document it inserts.
        let mut set = doc! {
            "cycle": cycle as i32,
            "team_id": req.team_id,
            "outcome": to_bson(&PickOutcome::Pending).map_err(bson_err)?,
        };
        // `date_picked` is left to `$setOnInsert` alone: naming a path in both
        // operators is a conflict mongo refuses outright.
        if current.is_some() {
            set.insert("date_modified", now);
        }

        self.picks
            .find_one_and_update(
                doc! {
                    "pool_name": &pool.name,
                    "participant_id": participant_id,
                    "week": req.week as i32,
                },
                doc! {"$set": set, "$setOnInsert": doc!{"date_picked": now}},
                FindOneAndUpdateOptions::builder()
                    .upsert(true)
                    .return_document(ReturnDocument::After)
                    .build(),
            )
            .await
            .map_err(|e| {
                // The other unique index: somebody's concurrent pick took this
                // team first. A rule, not a fault.
                if is_duplicate_key(&e) {
                    return AppError::ConflictError {
                        msg: "You have already used that team. Refresh and pick another."
                            .to_string(),
                    };
                }
                mongo_err(e)
            })?;

        self.pick_options_from(&pool, participant_id, req.week, eligible)
            .await
    }

    async fn get_week_picks(
        &self,
        user_id: &str,
        pool_name: &str,
        week: u16,
    ) -> Result<Vec<SurvivorPickView>> {
        let pool = self.pool_by_name(pool_name).await?;
        // Answers NotFound for a week the pool does not have, rather than an
        // empty list that reads as "nobody picked".
        pool.week(week)?;

        let picks = self.week_picks(pool_name, week).await?;

        // Until the date's first game has started, the only pick anybody may
        // see is their own: before a puck has dropped, knowing what the field
        // is on would take the guesswork — and so the game — out of a survivor
        // pool. Once the date is under way they all go up, which is the one
        // rule both this and the standings read, so the two cannot disagree
        // about what is public.
        let clock = self.week_clock(&pool, week).await?;

        if !pool.picks_are_public(week, clock.has_begun) {
            return Ok(picks
                .iter()
                .filter(|pick| pick.participant_id == user_id)
                .map(SurvivorPickView::from)
                .collect());
        }

        Ok(picks.iter().map(SurvivorPickView::from).collect())
    }

    async fn get_my_picks(&self, user_id: &str, pool_name: &str) -> Result<Vec<SurvivorPickView>> {
        let picks = self.participant_picks(pool_name, user_id).await?;
        Ok(picks.iter().map(SurvivorPickView::from).collect())
    }

    async fn settle_week(&self, user_id: &str, req: SettleWeekRequest) -> Result<SurvivorPool> {
        let mut pool = self.pool_by_name(&req.pool_name).await?;
        pool.validate_assistant_rights(user_id)?;

        let week_entry = pool.week(req.week)?;

        // Idempotent: the owner's button and a scheduled job should not care
        // which of them ran first.
        if matches!(week_entry.status, WeekStatus::Settled) {
            return Ok(pool);
        }

        let pick_date = week_entry.pick_date.clone();
        let day = self.schedule.day_results(&pick_date).await?;

        if !day.is_complete() {
            return Err(AppError::CustomError {
                msg: format!("The games of {pick_date} are not all finished yet."),
            });
        }

        let picks = self.week_picks(&req.pool_name, req.week).await?;

        // What each pick did, and the same answer written back onto the pick so
        // the standings do not have to re-derive it from a scoreboard that will
        // not be fetched again.
        let mut outcomes: HashMap<String, PickOutcome> = HashMap::new();
        for pick in &picks {
            let outcome = match day.result_for(pick.team_id) {
                TeamResult::Won => PickOutcome::Won,
                TeamResult::Lost => PickOutcome::Lost,
                TeamResult::Unresolved => PickOutcome::Void,
            };
            outcomes.insert(pick.participant_id.clone(), outcome);

            self.picks
                .update_one(
                    doc! {
                        "pool_name": &req.pool_name,
                        "participant_id": &pick.participant_id,
                        "week": req.week as i32,
                    },
                    doc! {"$set": doc!{"outcome": to_bson(&outcome).map_err(bson_err)?}},
                    None,
                )
                .await
                .map_err(mongo_err)?;
        }

        // Whoever had no legal pick that day: they are not penalised for not
        // making one. Decided from the same teams the picks were validated
        // against, per participant, since what is left to each of them differs.
        let eligible = if day.teams_playing.is_empty() {
            pool.week(req.week)?.eligible_team_ids.clone()
        } else {
            day.teams_playing.clone()
        };

        let mut blocked: HashSet<String> = HashSet::new();
        for participant in pool.participants.iter().filter(|p| p.is_alive()) {
            if outcomes.contains_key(&participant.id) {
                continue;
            }

            let used: Vec<UsedTeam> = self
                .participant_picks(&req.pool_name, &participant.id)
                .await?
                .iter()
                .filter(|pick| pick.week != req.week)
                .map(SurvivorPick::used_team)
                .collect();

            if is_blocked(&used, &eligible, pool.settings.league_team_count) {
                blocked.insert(participant.id.clone());
            }
        }

        pool.apply_week_results(req.week, &outcomes, &blocked, Utc::now().timestamp_millis())?;

        let index = week_index(&pool, req.week)?;
        self.update_pool(
            doc! {"$set": doc!{
                "participants": to_bson(&pool.participants).map_err(bson_err)?,
                format!("weeks.{index}.status"): to_bson(&WeekStatus::Settled).map_err(bson_err)?,
                format!("weeks.{index}.settled_at"): pool.week(req.week)?.settled_at,
                format!("weeks.{index}.eligible_team_ids"): to_bson(&eligible).map_err(bson_err)?,
                "status": to_bson(&pool.status).map_err(bson_err)?,
                "winners": to_bson(&pool.winners).map_err(bson_err)?,
            }},
            &req.pool_name,
            pool.date_updated,
        )
        .await
    }

    async fn get_standings(&self, pool_name: &str) -> Result<SurvivorStandings> {
        let pool = self.pool_by_name(pool_name).await?;

        // Only the dates whose picks are public. A hidden date's picks are not
        // in the standings at all, rather than in it blanked out — a payload
        // that carried them would reveal them to anybody reading the response.
        // Which dates those are is the pool's rule, not this function's: a pool
        // with `public_picks` on also reveals the date being played.
        //
        // The one thing the pool document cannot answer is whether a date's
        // first game has started, so that is resolved here, per week. At most
        // one week of a season reaches the schedule for it — see `week_clock`.
        let mut clocks: HashMap<u16, WeekClock> = HashMap::new();
        let mut begun_weeks: HashSet<u16> = HashSet::new();
        for entry in &pool.weeks {
            let clock = self.week_clock(&pool, entry.week).await?;
            if clock.has_begun {
                begun_weeks.insert(entry.week);
            }
            clocks.insert(entry.week, clock);
        }

        let revealed_weeks: Vec<u16> = pool.revealed_weeks(&begun_weeks);

        /*
        A clock per revealed date still waiting to be settled, which is what
        lets the grid say more about a column than the picks in it: which of
        them can no longer move, and which the games have already decided.

        Only an unsettled date needs one. A settled date's picks each carry the
        outcome the settlement wrote, and a date whose picks are not public has
        no column. Usually this is one date, the Saturday being played; it is
        two when a date went unsettled and the next one came round, which is
        exactly the case a single `current_date` could not describe.
        */
        let date_clocks: Vec<DateClock> = pool
            .weeks
            .iter()
            .filter(|entry| {
                !matches!(entry.status, WeekStatus::Settled) && revealed_weeks.contains(&entry.week)
            })
            .filter_map(|entry| {
                clocks
                    .remove(&entry.week)
                    .map(|clock| clock.into_date_clock(entry.week))
            })
            .collect();

        let mut picks_by_participant: HashMap<String, HashMap<u16, RevealedPick>> = HashMap::new();
        let mut wins: HashMap<String, u16> = HashMap::new();

        if !revealed_weeks.is_empty() {
            let weeks: Vec<i32> = revealed_weeks.iter().map(|week| *week as i32).collect();
            let cursor = self
                .picks
                .find(
                    doc! {"pool_name": pool_name, "week": doc! {"$in": weeks}},
                    None,
                )
                .await
                .map_err(mongo_err)?;

            let picks: Vec<SurvivorPick> = cursor.try_collect().await.map_err(mongo_err)?;

            for pick in picks {
                if matches!(pick.outcome, PickOutcome::Won) {
                    *wins.entry(pick.participant_id.clone()).or_default() += 1;
                }
                picks_by_participant
                    .entry(pick.participant_id.clone())
                    .or_default()
                    .insert(
                        pick.week,
                        RevealedPick {
                            team_id: pick.team_id,
                            outcome: pick.outcome,
                        },
                    );
            }
        }

        let mut rows: Vec<SurvivorStandingRow> = pool
            .participants
            .iter()
            .map(|participant| SurvivorStandingRow {
                participant_id: participant.id.clone(),
                name: participant.name.clone(),
                status: participant.status.clone(),
                strikes: participant.strikes,
                eliminated_week: participant.eliminated_week,
                wins: wins.get(&participant.id).copied().unwrap_or(0),
                picks: picks_by_participant
                    .remove(&participant.id)
                    .unwrap_or_default(),
            })
            .collect();

        // Still standing first, then by dates survived; among those already out,
        // whoever lasted longest. The order the page reads top to bottom, done
        // here so hundreds of rows are not sorted in the browser.
        rows.sort_by(|left, right| {
            let alive = right
                .status
                .eq(&poolnhl_interface::survivor::model::ParticipantStatus::Alive)
                .cmp(
                    &left
                        .status
                        .eq(&poolnhl_interface::survivor::model::ParticipantStatus::Alive),
                );

            alive
                .then(right.wins.cmp(&left.wins))
                .then(right.eliminated_week.cmp(&left.eliminated_week))
                .then(left.name.cmp(&right.name))
        });

        let alive_count = pool.alive_participants().count() as u16;

        Ok(SurvivorStandings {
            pool_name: pool.name.clone(),
            status: pool.status.clone(),
            alive_count,
            eliminated_count: pool.participants.len() as u16 - alive_count,
            revealed_weeks,
            rows,
            winners: pool.winners.clone(),
            date_clocks,
        })
    }

    async fn pick_reminders_due(
        &self,
        today: NaiveDate,
        now: DateTime<Utc>,
    ) -> Result<Vec<SurvivorPickReminder>> {
        let today = today.format("%Y-%m-%d").to_string();

        // Only pools with a date being played today that is still open. Every
        // other pool is skipped here, before anything is asked of the league.
        let cursor = self
            .pools
            .find(
                doc! {
                    "status": {"$ne": "Final"},
                    "weeks": {"$elemMatch": {"pick_date": &today, "status": "Open"}},
                },
                None,
            )
            .await
            .map_err(mongo_err)?;
        let pools: Vec<SurvivorPool> = cursor.try_collect().await.map_err(mongo_err)?;

        if pools.is_empty() {
            return Ok(Vec::new());
        }

        // One date, so one reading of the feed for every pool — and the same
        // cached reading the pick screen is serving that morning.
        let games = self.date_games(&today).await?;
        if !pick_reminder_is_due(&games, now) {
            return Ok(Vec::new());
        }
        let started = teams_closed_to_picks(&games, now);

        let mut reminders = Vec::new();
        for pool in &pools {
            let Some(week) = pool
                .weeks
                .iter()
                .find(|week| week.pick_date == today && matches!(week.status, WeekStatus::Open))
                .map(|week| week.week)
            else {
                continue;
            };

            let eligible = self.eligible_teams(pool, week).await?;
            let picks = self.pool_picks(&pool.name).await?;

            reminders.extend(pick_reminders(
                pool, week, &picks, &eligible, &started, &games, now,
            ));
        }

        Ok(reminders)
    }
}
