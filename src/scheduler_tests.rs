//! When the scheduler starts which game, with the state file as the bot leaves it: the daily
//! game (13:00, its join message four hours before: 09:00 in Berlin, 08:00 UTC in winter) and
//! the one-time games of `!schedulegeo`, over restarts and times the bot was down.

use std::sync::{Arc, Mutex as StdMutex};

use chrono::{DateTime, Utc};
use mxbot_common::schedule::Rounds;
use serde_json::{json, Value};

use crate::{
    inbound_tests::geo_bot,
    scheduler::{Game, Scheduler, Start},
    state::State,
};

/// The games started, as "slot 13:00" or "once reminder=… timeout=… guesses=…".
#[derive(Clone, Default)]
struct Started(Arc<StdMutex<Vec<String>>>);

impl Started {
    fn games(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

impl Start for Started {
    async fn start(&mut self, game: Game) {
        let line = match game {
            Game::Slot(slot) => format!("slot {slot}"),
            Game::Once(o) => format!(
                "once reminder={:?} timeout={:?} guesses={:?}",
                o.reminder_before_secs, o.answer_timeout_secs, o.guesses_per_round
            ),
        };
        self.0.lock().unwrap().push(line);
    }
}

fn utc(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}

/// The bot with `file` as its state.json, read as `main` reads it.
async fn with_state(file: Value) -> crate::inbound_tests::Geo {
    let geo = geo_bot().await;
    std::fs::create_dir_all(&geo.store).unwrap();
    std::fs::write(geo.ctx.state.path(), file.to_string()).unwrap();
    restart(&geo).await;
    geo
}

/// A restart: the state as the file has it.
async fn restart(geo: &crate::inbound_tests::Geo) {
    geo.ctx.state.reload().await.unwrap();
}

/// The state file as JSON.
fn file(geo: &crate::inbound_tests::Geo) -> Value {
    serde_json::from_str(&std::fs::read_to_string(geo.ctx.state.path()).unwrap()).unwrap()
}

#[tokio::test]
async fn the_daily_game_starts_at_its_join_time_once_also_across_a_restart() {
    let geo = with_state(json!({
        "last_game_dates": {"13:00": "2026-11-30"},
        "scheduled_once": [],
        "user_langs": {"@alice:example.org": "de"}
    }))
    .await;
    let started = Started::default();
    let mut scheduler = Scheduler::new(geo.ctx.clone(), started.clone());
    scheduler.round(utc("2026-12-01T07:59:59Z")).await;
    assert!(started.games().is_empty());
    scheduler.round(utc("2026-12-01T08:00:00Z")).await;
    assert_eq!(started.games(), ["slot 13:00"]);
    // Recorded before the round runs, in the file's own shape (the date of the join).
    let saved = file(&geo);
    assert_eq!(saved["last_game_dates"], json!({"13:00": "2026-12-01"}));
    assert_eq!(saved["user_langs"], json!({"@alice:example.org": "de"}));
    scheduler.round(utc("2026-12-01T08:00:30Z")).await;
    // A restart in the middle of the day starts nothing again.
    restart(&geo).await;
    let mut restarted = Scheduler::new(geo.ctx.clone(), started.clone());
    restarted.round(utc("2026-12-01T08:01:00Z")).await;
    restarted.round(utc("2026-12-01T20:00:00Z")).await;
    assert_eq!(started.games(), ["slot 13:00"]);
    // The next day's.
    restarted.round(utc("2026-12-02T08:00:00Z")).await;
    assert_eq!(started.games(), ["slot 13:00", "slot 13:00"]);
}

#[tokio::test]
async fn a_game_missed_while_down_starts_within_five_minutes_and_not_later() {
    let state = json!({"last_game_dates": {"13:00": "2026-11-30"}});
    // Up again 4:59 after the join time: it starts.
    let geo = with_state(state.clone()).await;
    let started = Started::default();
    Scheduler::new(geo.ctx.clone(), started.clone())
        .round(utc("2026-12-01T08:04:59Z"))
        .await;
    assert_eq!(started.games(), ["slot 13:00"]);
    // Up again five minutes after it: not that day, and nothing recorded for it.
    let geo = with_state(state).await;
    let started = Started::default();
    let mut scheduler = Scheduler::new(geo.ctx.clone(), started.clone());
    scheduler.round(utc("2026-12-01T08:05:00Z")).await;
    scheduler.round(utc("2026-12-01T12:00:00Z")).await;
    assert!(started.games().is_empty());
    assert_eq!(
        geo.ctx
            .state
            .read(|st| st.last_game_dates["13:00"].to_string()),
        "2026-11-30"
    );
    scheduler.round(utc("2026-12-02T08:00:00Z")).await;
    assert_eq!(started.games(), ["slot 13:00"]);
}

#[tokio::test]
async fn a_game_due_while_one_is_running_waits_and_starts_once_it_ended() {
    let geo = with_state(json!({"last_game_dates": {}})).await;
    *geo.ctx.active_game.lock().await = Some(crate::game::ActiveGame::free_guess(
        mxbot_common::matrix_sdk::ruma::owned_event_id!("$open"),
        Default::default(),
        0.0,
        0.0,
    ));
    let started = Started::default();
    let mut scheduler = Scheduler::new(geo.ctx.clone(), started.clone());
    scheduler.round(utc("2026-12-01T08:00:00Z")).await;
    assert!(started.games().is_empty());
    assert!(geo.ctx.state.read(|st| st.last_game_dates.is_empty()));
    *geo.ctx.active_game.lock().await = None;
    scheduler.round(utc("2026-12-01T08:03:00Z")).await;
    assert_eq!(started.games(), ["slot 13:00"]);
}

#[tokio::test]
async fn a_one_time_game_starts_once_and_one_missed_while_down_is_dropped() {
    let geo = with_state(json!({
        "last_game_dates": {"13:00": "2026-12-01"},
        "scheduled_once": [
            {"game_time": "15:00", "date": "2026-12-01", "reminder_before_secs": 600,
             "answer_timeout_secs": null, "guesses_per_round": 3},
            {"game_time": "10:00", "date": "2026-11-30"},
            {"game_time": "20:00", "date": "2026-12-01"}
        ]
    }))
    .await;
    let started = Started::default();
    let mut scheduler = Scheduler::new(geo.ctx.clone(), started.clone());
    // 14:49:59 in Berlin: the one of yesterday is gone, the others wait.
    scheduler.round(utc("2026-12-01T13:49:59Z")).await;
    assert!(started.games().is_empty());
    let times = |geo: &crate::inbound_tests::Geo| {
        file(geo)["scheduled_once"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                format!(
                    "{} {}",
                    e["date"].as_str().unwrap(),
                    e["game_time"].as_str().unwrap()
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(times(&geo), ["2026-12-01 15:00", "2026-12-01 20:00"]);
    // Its join message ten minutes before 15:00: started, off the list, once.
    scheduler.round(utc("2026-12-01T13:50:00Z")).await;
    scheduler.round(utc("2026-12-01T13:51:00Z")).await;
    assert_eq!(
        started.games(),
        ["once reminder=Some(600) timeout=None guesses=Some(3)"]
    );
    assert_eq!(times(&geo), ["2026-12-01 20:00"]);
    // The 20:00 one with the config's four hours: 16:00 Berlin; a restart a minute late.
    restart(&geo).await;
    Scheduler::new(geo.ctx.clone(), started.clone())
        .round(utc("2026-12-01T15:01:00Z"))
        .await;
    assert_eq!(started.games().len(), 2);
    assert_eq!(
        started.games()[1],
        "once reminder=None timeout=None guesses=None"
    );
    assert!(times(&geo).is_empty());
}

#[tokio::test]
async fn a_one_time_game_due_with_the_daily_one_is_dropped() {
    let geo = with_state(json!({
        "last_game_dates": {"13:00": "2026-11-30"},
        "scheduled_once": [{"game_time": "13:00", "date": "2026-12-01"}]
    }))
    .await;
    let started = Started::default();
    let mut scheduler = Scheduler::new(geo.ctx.clone(), started.clone());
    scheduler.round(utc("2026-12-01T08:00:00Z")).await;
    scheduler.round(utc("2026-12-01T08:01:00Z")).await;
    assert_eq!(started.games(), ["slot 13:00"]);
    assert!(geo.ctx.state.read(|st| st.scheduled_once.is_empty()));
}

#[tokio::test]
async fn a_join_time_in_the_spring_gap_goes_out_at_three_once() {
    // 2027-03-28: 02:00 CET jumps to 03:00 CEST. A game at 05:30 with three hours to join
    // names 02:30, an hour that does not exist: it goes out at 03:00 CEST (01:00 UTC).
    let geo = with_state(json!({
        "last_game_dates": {"13:00": "2027-03-28"},
        "scheduled_once": [{"game_time": "05:30", "date": "2027-03-28", "reminder_before_secs": 10800}]
    }))
    .await;
    let started = Started::default();
    let mut scheduler = Scheduler::new(geo.ctx.clone(), started.clone());
    scheduler.round(utc("2027-03-28T00:59:00Z")).await;
    assert!(started.games().is_empty());
    scheduler.round(utc("2027-03-28T01:00:00Z")).await;
    scheduler.round(utc("2027-03-28T01:01:00Z")).await;
    assert_eq!(
        started.games(),
        ["once reminder=Some(10800) timeout=None guesses=None"]
    );
}

/// `state.json` as the image before this one leaves it, every field set (written by its
/// `State::save`): an image in the cache, today's 13:00 game played, a join phase and a round
/// of an earlier game interrupted, a one-time game at 15:00, a language and the overrides.
fn every_field() -> Value {
    let image = json!({
        "country": "Germany", "region": "Europe", "city": "Munich",
        "image_url": "https://images.example.org/1.jpg", "source": "mapillary",
        "attribution": "© someone", "lat": 48.1351, "lon": 11.582,
        "sequence": "seq-1", "extra_image_urls": ["https://images.example.org/2.jpg"],
        "position_confirmed": true
    });
    json!({
        "cached_guesses": [image],
        "created_at": "2026-05-01T08:00:00Z",
        "last_game_dates": {"13:00": "2026-12-01"},
        "pending_join": {
            "event_id": "$join", "join_emoji": "🌍", "slot": "13:00",
            "game_at_utc": "2026-12-01T12:00:00Z", "answer_timeout_secs": 120
        },
        "scheduled_once": [{
            "game_time": "15:00", "date": "2026-12-01", "reminder_before_secs": 600,
            "answer_timeout_secs": 90, "guesses_per_round": 3
        }],
        "user_langs": {"@alice:example.org": "de"},
        "schedule_overrides": {
            "guesses_per_round": 4, "answer_timeout_secs": 100, "photos_per_location": 2
        },
        "active_round": {
            "round_id": 7, "guess_num": 2, "total_guesses": 3,
            "current_image": image, "remaining_images": [image],
            "guess_started_at": "2026-12-01T12:05:00Z", "answer_timeout_secs": 120,
            "dm_participants": {"@bob:example.org": {
                "dm_room_id": "!dm-bob:example.org", "prompt_event_id": "$dm-prompt",
                "answer_acked": true
            }},
            "round_scores": {"@alice:example.org": 4200},
            "open": {
                "guess_id": 12, "prompt_event_id": "$prompt", "opened_at": "2026-12-01T12:05:00Z",
                "web_tokens": {"@alice:example.org": "tok-alice"},
                "links_event_id": "$links",
                "guesses": {"@alice:example.org": {
                    "text": "48.1000,11.5000", "lat": 48.1, "lon": 11.5,
                    "submitted_at": "2026-12-01T12:06:00Z"
                }}
            },
            "scored": true
        }
    })
}

#[tokio::test]
async fn a_state_file_with_every_field_the_image_before_wrote_is_carried_on() {
    let before = every_field();
    // every field is one the image before knows
    let parsed: State = serde_json::from_value(before.clone()).unwrap();
    assert_eq!(serde_json::to_value(&parsed).unwrap(), before);

    let geo = with_state(before.clone()).await;
    let started = Started::default();
    let mut scheduler = Scheduler::new(geo.ctx.clone(), started.clone());
    // today's daily game was played; the one-time game's join message at 14:50
    scheduler.round(utc("2026-12-01T13:00:00Z")).await;
    assert!(started.games().is_empty());
    scheduler.round(utc("2026-12-01T13:50:00Z")).await;
    assert_eq!(
        started.games(),
        ["once reminder=Some(600) timeout=Some(90) guesses=Some(3)"]
    );
    restart(&geo).await;
    let mut restarted = Scheduler::new(geo.ctx.clone(), started.clone());
    restarted.round(utc("2026-12-01T13:51:00Z")).await;
    restarted.round(utc("2026-12-01T20:00:00Z")).await;
    assert_eq!(started.games().len(), 1, "nothing twice");

    // what the scheduler did not touch stays as it was
    let saved = file(&geo);
    assert_eq!(saved["scheduled_once"], json!([]));
    for key in [
        "cached_guesses",
        "created_at",
        "last_game_dates",
        "pending_join",
        "user_langs",
        "schedule_overrides",
        "active_round",
    ] {
        assert_eq!(saved[key], before[key], "{key}");
    }
}

/// With two game times the status file shows the earliest join message still to come (or one
/// waiting to be tried again), whichever of the two is listed last.
#[tokio::test]
async fn with_two_game_times_the_status_shows_the_earliest_join_to_come() {
    let geo = with_state(json!({"last_game_dates": {}})).await;
    let mut config: crate::config::Config =
        toml::from_str(include_str!("../tests/deployed.config.toml")).unwrap();
    config.web = None;
    // joins at 08:00 and 14:00 UTC (four hours before, Berlin in winter)
    config.schedule.game_times = vec![
        mxbot_common::config::TimeOfDay::new(13, 0),
        mxbot_common::config::TimeOfDay::new(19, 0),
    ];
    let ctx = crate::BotContext {
        config: Arc::new(config),
        ..geo.ctx.clone()
    };
    let name = "games under test: two game times";
    let alive = mxbot_common::supervise::report(name);
    let mut scheduler = Scheduler::reporting(ctx, Started::default(), alive);
    let next_due = || {
        mxbot_common::supervise::snapshot()
            .into_iter()
            .find(|task| task.name == name)
            .and_then(|task| task.next_due)
            .map(DateTime::<Utc>::from)
    };
    scheduler.round(utc("2026-12-01T07:00:00Z")).await;
    assert_eq!(next_due(), Some(utc("2026-12-01T08:00:00Z")));
    // 13:00's join is out: 19:00's is next, then 13:00's of tomorrow
    scheduler.round(utc("2026-12-01T08:00:00Z")).await;
    scheduler.round(utc("2026-12-01T09:00:00Z")).await;
    assert_eq!(next_due(), Some(utc("2026-12-01T14:00:00Z")));
}
