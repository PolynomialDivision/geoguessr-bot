//! When the games start, on `mxbot_common::schedule`: a job per daily game time, whose slot
//! is the join message (`reminder_before_secs` before the game, whole minutes), recorded in
//! `state.json`'s `last_game_dates` ("HH:MM" of the game → date of the join message) before
//! the round starts; and the one-time games of `!schedulegeo` (`scheduled_once`) as a book.
//! Both may start up to five minutes late (a restart); a daily game that finds a game running
//! waits within that time, a one-time game is dropped.

use std::{
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use chrono::{DateTime, NaiveTime, TimeDelta, Utc};
use matrix_sdk::Client;
use mxbot_common::{
    config::TimeOfDay,
    matrix_sdk,
    schedule::{self, Book, Delivery, Job, Ledger, Once, Outcome, Rounds, Rule, Runner, Slot},
    supervise::Alive,
};
use tracing::{error, info, warn};

use crate::{config::ScheduleConfig, game::GameOverrides, state::ScheduledOnce, BotContext};

/// A round a minute at least: a game `!schedulegeo` adds for the next minutes is seen in time.
const ROUND: Duration = Duration::from_secs(60);

/// How late a join message may still go out (a restart): five minutes, the end not included.
const CATCH_UP: Duration = Duration::from_nanos(5 * 60 * 1_000_000_000 - 1);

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
                if let Err(e) =
                    crate::game::start_round(ctx, client, false, Some(slot), None, None).await
                {
                    error!("Game error: {e}");
                }
            }),
            Game::Once(overrides) => tokio::spawn(async move {
                if let Err(e) =
                    crate::game::start_round(ctx, client, false, None, Some(overrides), None).await
                {
                    error!("One-time game error: {e}");
                }
            }),
        };
        *self.ctx.round_abort.lock().await = Some(handle.abort_handle());
    }
}

/// The scheduler of the daily and the one-time games.
pub(crate) struct Scheduler<S> {
    ctx: BotContext,
    start: S,
    daily: Vec<(String, Runner)>,
    once: Once,
    /// A round was started in this round of the scheduler: a second waits or is dropped.
    started: Arc<AtomicBool>,
    alive: Option<Alive>,
}

impl<S: Start> Scheduler<S> {
    #[cfg(test)]
    pub(crate) fn new(ctx: BotContext, start: S) -> Self {
        Self::build(ctx, start, None)
    }

    /// The scheduler reporting its rounds to `alive` for the status file: a game started → ok,
    /// a slot without one → idle; the next join message as the next due.
    pub(crate) fn reporting(ctx: BotContext, start: S, alive: Alive) -> Self {
        Self::build(ctx, start, Some(alive))
    }

    fn build(ctx: BotContext, start: S, alive: Option<Alive>) -> Self {
        let started = Arc::new(AtomicBool::new(false));
        let zone = ctx.zone;
        let reminder = ctx.config.schedule.reminder_before_secs;
        let daily = ctx
            .config
            .schedule
            .game_times
            .iter()
            .map(|game| {
                let fire = join_time(*game, reminder);
                let busy = busy(&ctx, &started);
                let job = Job::new(
                    format!("game {game}"),
                    zone,
                    Delivery::AtMostOnce,
                    CATCH_UP,
                    move || Some(Rule::daily(fire)),
                )
                .entry(game.to_string())
                .wait_while(busy, ROUND)
                .max_sleep(ROUND);
                let runner = Runner::new(job);
                let runner = match &alive {
                    Some(alive) => runner.report_to(alive.clone()),
                    None => runner,
                };
                (game.to_string(), runner)
            })
            .collect();
        let once = Once::new("one-time games", CATCH_UP);
        let once = match &alive {
            Some(alive) => once.report_to(alive.clone()),
            None => once,
        };
        Self {
            ctx,
            start,
            daily,
            once,
            started,
            alive,
        }
    }
}

impl<S: Start> Rounds for Scheduler<S> {
    async fn round(&mut self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.started.store(false, Ordering::SeqCst);
        let ledger = Played(self.ctx.clone());
        let mut wakes = Vec::new();
        for (game, runner) in &mut self.daily {
            let started = &self.started;
            let mut due = None;
            let mut work = |_slot: Slot| {
                info!("Scheduled game firing for slot {game}");
                started.store(true, Ordering::SeqCst);
                due = Some(Game::Slot(game.clone()));
                async { Outcome::Done }
            };
            wakes.push(runner.round(&ledger, now, &mut work).await);
            // Recorded before it starts (the ledger, in the round): a restart never runs it twice.
            if let Some(game) = due {
                self.start.start(game).await;
            }
        }
        let book = OneTime {
            ctx: self.ctx.clone(),
        };
        let is_busy = busy(&self.ctx, &self.started);
        let started = &self.started;
        let mut due = Vec::new();
        let mut work = |entry: ScheduledOnce| {
            let go = !is_busy();
            if go {
                info!("One-time game firing for {}", entry.game_time);
                started.store(true, Ordering::SeqCst);
            } else {
                warn!(
                    "One-time game at {} would fire now but a game is already running: dropped",
                    entry.game_time
                );
            }
            if go {
                due.push(Game::Once(GameOverrides {
                    reminder_before_secs: entry.reminder_before_secs,
                    answer_timeout_secs: entry.answer_timeout_secs,
                    guesses_per_round: entry.guesses_per_round,
                }));
            }
            async move {
                if go {
                    Outcome::Done
                } else {
                    Outcome::Skipped
                }
            }
        };
        wakes.push(self.once.round(&book, now, &mut work).await);
        // Taken off the book before it starts: a restart never runs it twice.
        for game in due {
            self.start.start(game).await;
        }
        if let Some(alive) = &self.alive {
            let due = schedule::earliest(self.daily.iter().map(|(_, r)| r.due()));
            alive.next_due(due.map(std::time::SystemTime::from));
        }
        schedule::earliest(wakes)
    }
}

/// Whether a game runs or was started in this round (a round in its join phase does not count:
/// the game is set when the images go out, as before).
fn busy(ctx: &BotContext, started: &Arc<AtomicBool>) -> impl Fn() -> bool + Send + Sync + 'static {
    let (active, started) = (ctx.active_game.clone(), started.clone());
    move || started.load(Ordering::SeqCst) || active.try_lock().map_or(true, |game| game.is_some())
}

/// The join message's time of day for a game at `game`: `reminder` seconds before it, whole
/// minutes, the evening before for a game early in the morning.
fn join_time(game: TimeOfDay, reminder: u64) -> TimeOfDay {
    let secs = (i64::from(game.hour * 3600 + game.minute * 60) - reminder as i64).rem_euclid(86400);
    TimeOfDay::new((secs / 3600) as u32, (secs % 3600 / 60) as u32)
}

/// The daily games' ledger: `last_game_dates` in `state.json`, "HH:MM" of the game → the date
/// its join message went out.
struct Played(BotContext);

impl Ledger for Played {
    async fn is_done(&self, entry: &str, slot: &Slot) -> anyhow::Result<bool> {
        Ok(self
            .0
            .state
            .read(|state| state.last_game_dates.get(entry) == Some(&slot.local.date())))
    }

    async fn mark_done(&self, entry: &str, slot: &Slot) -> anyhow::Result<()> {
        // As before: the round starts also when the file could not be written.
        self.0
            .state
            .change(|state| {
                state
                    .last_game_dates
                    .insert(entry.to_owned(), slot.local.date());
            })
            .await
            .ok();
        Ok(())
    }
}

/// The one-time games: `scheduled_once` in `state.json`.
struct OneTime {
    ctx: BotContext,
}

impl Book for OneTime {
    type Entry = ScheduledOnce;

    async fn entries(&self) -> Vec<ScheduledOnce> {
        self.ctx.state.read(|state| state.scheduled_once.clone())
    }

    fn at(&self, entry: &ScheduledOnce) -> Option<DateTime<Utc>> {
        let (hour, minute) = ScheduleConfig::parse_game_time(&entry.game_time)?;
        let reminder = entry
            .reminder_before_secs
            .unwrap_or(self.ctx.config.schedule.reminder_before_secs);
        let fire = i64::from(hour * 3600 + minute * 60) - reminder as i64;
        let fire = fire.rem_euclid(86400) / 60 * 60;
        let local = entry.date.and_time(NaiveTime::MIN) + TimeDelta::seconds(fire);
        Some(self.ctx.zone.at(local))
    }

    async fn take(&self, entry: &ScheduledOnce, _now: DateTime<Utc>) -> anyhow::Result<()> {
        // As before: it runs also when the file could not be written.
        self.ctx
            .state
            .change(|state| state.scheduled_once.retain(|e| e != entry))
            .await
            .ok();
        Ok(())
    }
}

/// The scheduler for the rest of the bot's life: a round at each join message and at least
/// every minute.
pub async fn run(ctx: BotContext, client: Client, alive: Alive) {
    info!("GeoGuessr scheduler started");
    let spawn = Spawn {
        ctx: ctx.clone(),
        client,
    };
    let scheduler = Scheduler::reporting(ctx, spawn, alive.clone());
    schedule::drive(scheduler, Some(alive), ROUND, None).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_join_message_goes_out_its_reminder_before_the_game_in_whole_minutes() {
        let t = TimeOfDay::new;
        assert_eq!(join_time(t(13, 0), 14400), t(9, 0));
        assert_eq!(join_time(t(13, 0), 0), t(13, 0));
        // Seconds in the reminder count from the minute (as the slots always did).
        assert_eq!(join_time(t(13, 0), 90), t(12, 58));
        // Before midnight for a game early in the morning.
        assert_eq!(join_time(t(0, 30), 3600), t(23, 30));
    }
}
