use std::future::Future;

use chrono::{DateTime, NaiveDate, NaiveDateTime, Timelike, Utc};
use matrix_sdk::Client;
use mxbot_common::{matrix_sdk, supervise::Alive};
use tracing::{error, info, warn};

use crate::{config::ScheduleConfig, game::GameOverrides, state::ScheduledOnce, BotContext};

/// A round a minute.
const ROUND: std::time::Duration = std::time::Duration::from_secs(60);

/// A round the scheduler starts.
pub(crate) enum Game {
    /// The daily game of this slot ("HH:MM").
    Slot(String),
    /// A one-time game (`!schedulegeo`) with its overrides.
    Once(GameOverrides),
}

/// How the scheduler starts a round: [`Spawn`] in the bot, a recorder in tests.
pub(crate) trait Start {
    fn start(&mut self, game: Game) -> impl Future<Output = ()>;
}

/// Starts the round as a task of its own, abortable with `!stopgeo`.
pub(crate) struct Spawn {
    pub(crate) ctx: BotContext,
    pub(crate) client: Client,
}

impl Start for Spawn {
    async fn start(&mut self, game: Game) {
        let (ctx, client) = (self.ctx.clone(), self.client.clone());
        let handle = match game {
            Game::Slot(slot) => tokio::spawn(async move {
                if let Err(e) = crate::game::start_round(ctx, client, false, Some(slot), None).await
                {
                    error!("Game error: {e}");
                }
            }),
            Game::Once(overrides) => tokio::spawn(async move {
                if let Err(e) =
                    crate::game::start_round(ctx, client, false, None, Some(overrides)).await
                {
                    error!("One-time game error: {e}");
                }
            }),
        };
        *self.ctx.round_abort.lock().await = Some(handle.abort_handle());
    }
}

/// The scheduler of the daily and the one-time games: one round at a time of one's choice.
#[cfg(test)]
pub(crate) struct Scheduler<S> {
    ctx: BotContext,
    start: S,
}

#[cfg(test)]
impl<S: Start> Scheduler<S> {
    pub(crate) fn new(ctx: BotContext, start: S) -> Self {
        Self { ctx, start }
    }

    /// One round at `now`.
    pub(crate) async fn round(&mut self, now: DateTime<Utc>) {
        tick(&self.ctx, now, &mut self.start).await.unwrap();
    }
}

pub async fn run(ctx: BotContext, client: Client, alive: Alive) {
    info!("GeoGuessr scheduler started");
    // For the status file: a round should succeed every minute.
    alive.expect_every(ROUND);
    let mut spawn = Spawn {
        ctx: ctx.clone(),
        client,
    };
    loop {
        alive.tick();
        match tick(&ctx, chrono::Utc::now(), &mut spawn).await {
            Ok(true) => alive.ok(),
            Ok(false) => alive.idle(),
            Err(e) => {
                error!("Scheduler error: {e}");
                alive.failed(format!("scheduler round failed: {e}"));
            }
        }
        alive.next_due(next_fire(&ctx));
        tokio::time::sleep(ROUND).await;
    }
}

/// When the next recurring game fires (its join message), for the status file.
fn next_fire(ctx: &BotContext) -> Option<std::time::SystemTime> {
    let tz = ctx.config.schedule.timezone;
    let now = chrono::Utc::now().with_timezone(&tz).naive_local();
    let offset = ctx.config.schedule.reminder_before_secs as i64;
    let fire_secs = ctx
        .config
        .schedule
        .game_times
        .iter()
        .map(|t| (t.hour * 3600 + t.minute * 60) as i64 - offset);
    let next = next_fire_after(now, fire_secs)?;
    next.and_local_timezone(tz)
        .earliest()
        .map(|at| std::time::SystemTime::from(at.with_timezone(&chrono::Utc)))
}

/// The first fire moment (seconds after local midnight, whole minutes as [`due`] counts
/// them) strictly after `now`, today or tomorrow.
fn next_fire_after(
    now: NaiveDateTime,
    fire_secs: impl Iterator<Item = i64>,
) -> Option<NaiveDateTime> {
    let midnight = now.date().and_time(chrono::NaiveTime::MIN);
    fire_secs
        .map(|secs| {
            let today = midnight + chrono::Duration::seconds(secs.rem_euclid(86400) / 60 * 60);
            if today > now {
                today
            } else {
                today + chrono::Duration::days(1)
            }
        })
        .min()
}

/// How late a tick may still fire a slot: the loop sleeps a minute *after*
/// each tick, so now and then one skips a minute, and a restart takes a
/// while. Matching the exact minute lost the game on those days.
const CATCH_UP_SECS: i64 = 5 * 60;

/// When a game whose join message fires at `fire_secs` after local midnight
/// is due, as of local `now`.
#[derive(Debug, PartialEq)]
enum Due {
    /// Fire now: it was due on this (local) date, at most `CATCH_UP_SECS` ago.
    Now(NaiveDate),
    /// Not yet, or long past.
    No,
}

fn due(now: NaiveDateTime, fire_secs: i64) -> Due {
    // Whole minutes, as the slots were always matched.
    let fire_secs = fire_secs.rem_euclid(86400) / 60 * 60;
    let now_secs = i64::from(now.time().num_seconds_from_midnight());
    let late = now_secs - fire_secs;
    let (late, date) = if late >= 0 {
        (late, now.date())
    } else {
        // Fired just before midnight, yesterday.
        (late + 86400, now.date().pred_opt().unwrap_or(now.date()))
    };
    if late < CATCH_UP_SECS {
        Due::Now(date)
    } else {
        Due::No
    }
}

/// Whether a game due on `date` at `fire_secs` is past its catch-up window.
fn missed(now: NaiveDateTime, date: NaiveDate, fire_secs: i64) -> bool {
    let fire = date.and_time(chrono::NaiveTime::MIN)
        + chrono::Duration::seconds(fire_secs.rem_euclid(86400) / 60 * 60);
    (now - fire).num_seconds() >= CATCH_UP_SECS
}

/// One scheduler round at `now`; `true` when it started a game.
async fn tick(
    ctx: &BotContext,
    now: DateTime<Utc>,
    start: &mut impl Start,
) -> anyhow::Result<bool> {
    let local_now = now.with_timezone(&ctx.config.schedule.timezone);
    let local_date = local_now.date_naive();
    let now = local_now.naive_local();
    let offset = ctx.config.schedule.reminder_before_secs as i64;

    // Guard: at most one round may be spawned per tick.
    //
    // active_game is only set inside play_free_guess (after the join-phase wait),
    // so checking it here is not sufficient to prevent two concurrent spawns within
    // the same tick, e.g. a recurring slot and a one-time slot resolving to the
    // same wall-clock minute.  This flag closes that window.
    let mut round_spawned = false;

    // ── Recurring slots from config ───────────────────────────────────────────
    for game_time in &ctx.config.schedule.game_times {
        let (qh, qm) = (game_time.hour, game_time.minute);
        // The slot's key in `last_game_dates`, as "HH:MM".
        let time_str = &game_time.to_string();

        let game_secs = (qh * 3600 + qm * 60) as i64;
        let Due::Now(fire_date) = due(now, game_secs - offset) else {
            continue;
        };

        {
            let state = ctx.state.lock().await;
            if state.last_game_dates.get(time_str.as_str()) == Some(&fire_date) {
                continue;
            }
        }

        {
            let ag = ctx.active_game.lock().await;
            if ag.is_some() {
                warn!("Scheduler: fire time for {time_str} but a game is already running");
                continue;
            }
        }

        if round_spawned {
            warn!("Scheduler: fire time for {time_str} skipped, another round was already spawned this tick");
            continue;
        }

        // Mark the slot as done *before* spawning so the next tick (60 s later)
        // doesn't re-fire it if the round is still in its join phase and
        // active_game has not been set yet.
        {
            let mut state = ctx.state.lock().await;
            state.last_game_dates.insert(time_str.clone(), fire_date);
            state.save(&ctx.state_path).await.ok();
        }

        info!("Scheduled game firing for slot {time_str}");
        round_spawned = true;
        start.start(Game::Slot(time_str.clone())).await;
    }

    // ── One-time games (!schedulegeo) ─────────────────────────────────────────
    let once_entries: Vec<ScheduledOnce> = ctx.state.lock().await.scheduled_once.clone();

    for entry in once_entries {
        if entry.date > local_date {
            continue;
        }

        let (qh, qm) = match ScheduleConfig::parse_game_time(&entry.game_time) {
            Some(t) => t,
            None => {
                warn!(
                    "Invalid scheduled_once time {:?}, removing",
                    entry.game_time
                );
                let mut state = ctx.state.lock().await;
                state.scheduled_once.retain(|e| e != &entry);
                state.save(&ctx.state_path).await.ok();
                continue;
            }
        };

        let reminder = entry
            .reminder_before_secs
            .unwrap_or(ctx.config.schedule.reminder_before_secs);
        let game_secs = (qh * 3600 + qm * 60) as i64;
        let fire_secs = (game_secs - reminder as i64).rem_euclid(86400);
        let fire_hour = (fire_secs / 3600) as u32;
        let fire_min = ((fire_secs % 3600) / 60) as u32;

        if due(now, fire_secs) != Due::Now(entry.date) {
            if missed(now, entry.date, fire_secs) {
                // The bot was down then: drop it, or it's listed forever.
                warn!(
                    "One-time game at {} on {} was missed, removing",
                    entry.game_time, entry.date
                );
                let mut state = ctx.state.lock().await;
                state.scheduled_once.retain(|e| e != &entry);
                state.save(&ctx.state_path).await.ok();
            }
            continue;
        }

        // Remove before spawning so a restart can't double-fire.
        {
            let mut state = ctx.state.lock().await;
            state.scheduled_once.retain(|e| e != &entry);
            state.save(&ctx.state_path).await.ok();
        }

        {
            let ag = ctx.active_game.lock().await;
            if ag.is_some() {
                warn!(
                    "One-time game at {} would fire now but a game is already running: dropped",
                    entry.game_time,
                );
                continue;
            }
        }

        if round_spawned {
            warn!(
                "One-time game at {} dropped: another round was already spawned this tick",
                entry.game_time,
            );
            continue;
        }

        info!(
            "One-time game firing for {} (fire at {fire_hour}:{fire_min:02})",
            entry.game_time
        );
        round_spawned = true;
        let overrides = GameOverrides {
            reminder_before_secs: entry.reminder_before_secs,
            answer_timeout_secs: entry.answer_timeout_secs,
            guesses_per_round: entry.guesses_per_round,
        };
        start.start(Game::Once(overrides)).await;
    }

    Ok(round_spawned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(day: u32, h: u32, m: u32, s: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 10, day)
            .unwrap()
            .and_hms_opt(h, m, s)
            .unwrap()
    }

    #[test]
    fn a_slot_is_due_from_its_minute_for_the_catch_up_window() {
        let nine = 9 * 3600;
        assert_eq!(due(at(22, 8, 59, 59), nine), Due::No);
        assert_eq!(due(at(22, 9, 0, 0), nine), Due::Now(at(22, 0, 0, 0).date()));
        // A tick that skipped the minute, or a restart, still fires it.
        assert_eq!(due(at(22, 9, 1, 0), nine), Due::Now(at(22, 0, 0, 0).date()));
        assert_eq!(
            due(at(22, 9, 4, 59), nine),
            Due::Now(at(22, 0, 0, 0).date())
        );
        assert_eq!(due(at(22, 9, 5, 0), nine), Due::No);
        // Seconds in the fire time (a trimmed reminder) count from its minute.
        assert_eq!(
            due(at(22, 9, 0, 10), nine + 30),
            Due::Now(at(22, 0, 0, 0).date())
        );
    }

    #[test]
    fn a_slot_just_before_midnight_counts_for_its_own_day() {
        let fire = 23 * 3600 + 58 * 60;
        assert_eq!(
            due(at(22, 23, 58, 30), fire),
            Due::Now(at(22, 0, 0, 0).date())
        );
        assert_eq!(due(at(23, 0, 1, 0), fire), Due::Now(at(22, 0, 0, 0).date()));
        assert_eq!(due(at(23, 0, 4, 0), fire), Due::No);
        // A negative fire time (reminder before midnight) wraps to the day before.
        assert_eq!(
            due(at(22, 23, 0, 0), -3600),
            Due::Now(at(22, 0, 0, 0).date())
        );
    }

    #[test]
    fn the_next_fire_is_the_first_slot_after_now() {
        let slots = || [9 * 3600, 18 * 3600 + 30 * 60].into_iter();
        assert_eq!(
            next_fire_after(at(22, 8, 0, 0), slots()),
            Some(at(22, 9, 0, 0))
        );
        assert_eq!(
            next_fire_after(at(22, 9, 0, 0), slots()),
            Some(at(22, 18, 30, 0)),
            "strictly after"
        );
        assert_eq!(
            next_fire_after(at(22, 20, 0, 0), slots()),
            Some(at(23, 9, 0, 0))
        );
        // A reminder before midnight wraps to the evening before.
        assert_eq!(
            next_fire_after(at(22, 20, 0, 0), [-300].into_iter()),
            Some(at(22, 23, 55, 0))
        );
        assert_eq!(next_fire_after(at(22, 20, 0, 0), [].into_iter()), None);
    }

    #[test]
    fn a_one_time_game_is_missed_after_its_window() {
        let date = at(22, 0, 0, 0).date();
        let nine = 9 * 3600;
        assert!(!missed(at(22, 8, 0, 0), date, nine));
        assert!(!missed(at(22, 9, 4, 0), date, nine));
        assert!(missed(at(22, 9, 5, 0), date, nine));
        assert!(missed(at(23, 8, 0, 0), date, nine));
    }
}
