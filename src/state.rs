use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};

use crate::{game::FreeGuess, sources::GeoImage};

/// Persisted state for a round that is currently in progress.
/// Saved before each guess so the bot can resume after a restart.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ActiveRoundState {
    pub round_id: i64,
    pub guess_num: u32, // 1-based: the guess currently being played
    pub total_guesses: u32,
    pub current_image: GeoImage,
    pub remaining_images: VecDeque<GeoImage>, // images not yet started
    pub guess_started_at: DateTime<Utc>,
    pub answer_timeout_secs: u64,
    pub dm_participants: HashMap<String, ActiveDmParticipant>,
    pub round_scores: HashMap<String, i64>, // accumulated scores so far
    /// The guess the players are answering right now: set once the images and the
    /// prompt are in the room, cleared when the guess is scored. A restart in between
    /// carries on with the same guess: the guesses received so far, the links that
    /// were posted and the time that is left (game::resume_free_guess).
    #[serde(default)]
    pub open: Option<OpenGuess>,
    /// True once this guess is scored and in the database: a restart during the
    /// reveal moves on to the next image instead of playing this one again.
    #[serde(default)]
    pub scored: bool,
}

/// What a restart needs to carry on with the guess that is open.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct OpenGuess {
    /// The `guesses` row of this image.
    pub guess_id: i64,
    /// The countdown message in the main room (edited with the time bar).
    pub prompt_event_id: String,
    /// When the countdown started; the time left after a restart counts from here.
    pub opened_at: DateTime<Utc>,
    /// Personal map links posted in the room: user ID → token. The links stay valid
    /// after a restart because the tokens are restored from here.
    #[serde(default)]
    pub web_tokens: HashMap<String, String>,
    /// The "🗺️ alice · bob" links message, edited as the guesses come in.
    #[serde(default)]
    pub links_event_id: Option<String>,
    /// The guesses received so far, saved with every submission.
    #[serde(default)]
    pub guesses: HashMap<String, FreeGuess>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct ActiveDmParticipant {
    pub dm_room_id: String,
    /// Event ID of the "Guess N/N" prompt message posted in this DM room.
    pub prompt_event_id: Option<String>,
    /// True once the bot has sent "✅ Guess recorded" to this player.
    pub answer_acked: bool,
}

// ── Persistent state (operational, not analytics) ─────────────────────────────
//
// Analytics data lives in SQLite (geo.db via db.rs).  This file holds only
// what the bot needs to survive a restart without re-fetching or losing
// in-progress state.

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct State {
    /// Pre-fetched guess data (photo + location) waiting to be used.
    #[serde(default, alias = "cached_images")]
    pub cached_guesses: VecDeque<GeoImage>,
    /// Set on first boot.
    pub created_at: Option<DateTime<Utc>>,
    /// Per-slot last-fired date. Key = "HH:MM" string from config.
    #[serde(default)]
    pub last_game_dates: HashMap<String, NaiveDate>,
    /// Saved when the join-phase message is posted; cleared when the game runs.
    /// Used to reconstruct participants after a restart mid-join-window.
    #[serde(default)]
    pub pending_join: Option<PendingJoin>,
    /// One-time games added via `!schedulegeo`.
    #[serde(default)]
    pub scheduled_once: Vec<ScheduledOnce>,
    /// Per-player language preference (MXID → BCP-47 code, e.g. "en" or "de").
    /// Used for reverse-geocoding guess labels. Defaults to "en" when absent.
    #[serde(default)]
    pub user_langs: HashMap<String, String>,
    /// Runtime overrides for the recurring schedule, set via `!setschedule`.
    #[serde(default)]
    pub schedule_overrides: ScheduleOverrides,
    /// State of the round currently in progress, if any.
    /// Cleared when the round finishes; used to resume after a restart.
    #[serde(default)]
    pub active_round: Option<ActiveRoundState>,
}

/// State saved when the "who wants to play?" message is posted.
/// Persisted so a restart during the join window can resume correctly.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PendingJoin {
    /// Matrix event ID of the join-prompt message (used to re-read reactions).
    pub event_id: String,
    /// The emoji players react with to join.
    pub join_emoji: String,
    /// Slot key ("12:00") or None for one-time / manual games.
    pub slot: Option<String>,
    /// UTC instant when the game images should start being sent.
    pub game_at_utc: DateTime<Utc>,
    /// How long (seconds) players have to submit answers.
    pub answer_timeout_secs: u64,
}

/// A one-time game scheduled via `!schedulegeo`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ScheduledOnce {
    /// Game *start* time as "HH:MM" in the configured timezone.
    pub game_time: String,
    /// Calendar date on which this game should fire.
    pub date: NaiveDate,
    /// Override for how long before game_time the join message fires (seconds).
    /// None → use the value from config.
    #[serde(default)]
    pub reminder_before_secs: Option<u64>,
    /// Override for how long players have to answer (seconds).
    /// None → use the value from config.
    #[serde(default)]
    pub answer_timeout_secs: Option<u64>,
    /// Override for how many guesses (locations) per round.
    /// None → use the value from config or schedule_overrides.
    #[serde(default)]
    pub guesses_per_round: Option<u32>,
}

/// Runtime overrides for the recurring daily schedule, set via `!setschedule`.
/// These sit between per-game overrides (ScheduledOnce) and the static config.
#[derive(Serialize, Deserialize, Default, Clone)]
pub struct ScheduleOverrides {
    pub guesses_per_round: Option<u32>,
    pub answer_timeout_secs: Option<u64>,
    pub photos_per_location: Option<usize>,
}

// ── I/O ───────────────────────────────────────────────────────────────────────

impl State {
    /// Record that the round of scheduled `slot` ("HH:MM") has run, as of
    /// `today`. The scheduler already recorded the day it fired the slot,
    /// and that day stays: a round that ends after midnight would otherwise
    /// claim the next day, and that day's game at the same time is skipped.
    pub fn mark_slot_played(&mut self, slot: &str, today: NaiveDate) {
        self.last_game_dates.entry(slot.to_owned()).or_insert(today);
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use mxbot_common::persist::{IfDamaged, JsonFile};
    use std::path::Path;

    /// The file as `main` opens it, and a change that sets it all, as the tests before had
    /// them.
    impl State {
        async fn load(path: &Path) -> Result<Self> {
            Ok(JsonFile::<State>::open(path, IfDamaged::Fail)
                .await?
                .read(Clone::clone))
        }

        async fn save(&self, path: &Path) -> Result<()> {
            let file = JsonFile::<State>::open(path, IfDamaged::Fail).await?;
            file.change(|state| *state = self.clone()).await?;
            Ok(())
        }
    }
    use crate::sources::GeoImage;

    fn sample_image() -> GeoImage {
        GeoImage {
            country: "Germany".to_owned(),
            region: "Europe".to_owned(),
            city: Some("Munich".to_owned()),
            image_url: "https://example.com/img.jpg".to_owned(),
            source: "test".to_owned(),
            attribution: None,
            lat: Some(48.1351),
            lon: Some(11.5820),
            sequence: None,
            extra_image_urls: vec![],
            position_confirmed: true,
        }
    }

    fn sample_active_round() -> ActiveRoundState {
        let mut dm = HashMap::new();
        dm.insert(
            "@alice:example.com".to_owned(),
            ActiveDmParticipant {
                dm_room_id: "!dm:example.com".to_owned(),
                prompt_event_id: Some("$prompt:example.com".to_owned()),
                answer_acked: false,
            },
        );
        let mut scores = HashMap::new();
        scores.insert("@alice:example.com".to_owned(), 3500i64);

        ActiveRoundState {
            round_id: 42,
            guess_num: 2,
            total_guesses: 3,
            current_image: sample_image(),
            remaining_images: VecDeque::from(vec![sample_image()]),
            guess_started_at: chrono::DateTime::parse_from_rfc3339("2024-01-01T12:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            answer_timeout_secs: 90,
            dm_participants: dm,
            round_scores: scores,
            open: None,
            scored: false,
        }
    }

    fn sample_open_guess() -> OpenGuess {
        let mut guesses = HashMap::new();
        guesses.insert(
            "@alice:example.com".to_owned(),
            FreeGuess {
                text: "Munich".to_owned(),
                lat: 48.1,
                lon: 11.6,
                submitted_at: chrono::DateTime::parse_from_rfc3339("2024-01-01T12:00:30Z")
                    .unwrap()
                    .with_timezone(&Utc),
            },
        );
        let mut web_tokens = HashMap::new();
        web_tokens.insert("@alice:example.com".to_owned(), "tok-alice".to_owned());
        OpenGuess {
            guess_id: 7,
            prompt_event_id: "$prompt:example.com".to_owned(),
            opened_at: chrono::DateTime::parse_from_rfc3339("2024-01-01T12:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            web_tokens,
            links_event_id: Some("$links:example.com".to_owned()),
            guesses,
        }
    }

    // ── Serde roundtrips ──────────────────────────────────────────────────────

    #[test]
    fn active_round_state_roundtrip() {
        let original = sample_active_round();
        let json = serde_json::to_string(&original).unwrap();
        let restored: ActiveRoundState = serde_json::from_str(&json).unwrap();

        assert_eq!(restored.round_id, 42);
        assert_eq!(restored.guess_num, 2);
        assert_eq!(restored.total_guesses, 3);
        assert_eq!(restored.answer_timeout_secs, 90);
        assert_eq!(restored.current_image.country, "Germany");
        assert_eq!(restored.remaining_images.len(), 1);

        let alice = restored.dm_participants.get("@alice:example.com").unwrap();
        assert_eq!(alice.dm_room_id, "!dm:example.com");
        assert_eq!(
            alice.prompt_event_id.as_deref(),
            Some("$prompt:example.com")
        );
        assert!(!alice.answer_acked);

        assert_eq!(
            *restored.round_scores.get("@alice:example.com").unwrap(),
            3500
        );
    }

    #[test]
    fn pending_join_roundtrip() {
        let pj = PendingJoin {
            event_id: "$join:example.com".to_owned(),
            join_emoji: "🇬🇧".to_owned(),
            slot: Some("12:00".to_owned()),
            game_at_utc: chrono::DateTime::parse_from_rfc3339("2024-06-01T12:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            answer_timeout_secs: 120,
        };
        let json = serde_json::to_string(&pj).unwrap();
        let restored: PendingJoin = serde_json::from_str(&json).unwrap();

        assert_eq!(restored.event_id, "$join:example.com");
        assert_eq!(restored.join_emoji, "🇬🇧");
        assert_eq!(restored.slot.as_deref(), Some("12:00"));
        assert_eq!(restored.answer_timeout_secs, 120);
        assert_eq!(restored.game_at_utc, pj.game_at_utc);
    }

    #[test]
    fn state_roundtrip_with_active_round() {
        let mut state = State::default();
        state.active_round = Some(sample_active_round());
        state
            .user_langs
            .insert("@bob:example.com".to_owned(), "de".to_owned());

        let json = serde_json::to_string(&state).unwrap();
        let restored: State = serde_json::from_str(&json).unwrap();

        assert!(restored.active_round.is_some());
        assert_eq!(restored.active_round.unwrap().round_id, 42);
        assert_eq!(
            restored
                .user_langs
                .get("@bob:example.com")
                .map(|s| s.as_str()),
            Some("de")
        );
    }

    #[test]
    fn state_default_roundtrip() {
        let state = State::default();
        let json = serde_json::to_string(&state).unwrap();
        let restored: State = serde_json::from_str(&json).unwrap();

        assert!(restored.active_round.is_none());
        assert!(restored.pending_join.is_none());
        assert!(restored.cached_guesses.is_empty());
        assert!(restored.last_game_dates.is_empty());
    }

    #[test]
    fn answer_acked_flag_roundtrip() {
        let p = ActiveDmParticipant {
            dm_room_id: "!dm:example.com".to_owned(),
            prompt_event_id: None,
            answer_acked: true,
        };
        let json = serde_json::to_string(&p).unwrap();
        let restored: ActiveDmParticipant = serde_json::from_str(&json).unwrap();
        assert!(restored.answer_acked);
        assert!(restored.prompt_event_id.is_none());
    }

    // ── Atomic save ───────────────────────────────────────────────────────────

    #[tokio::test]
    async fn save_is_atomic_tmp_then_rename() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");

        let mut state = State::default();
        state
            .user_langs
            .insert("@test:example.com".to_owned(), "fr".to_owned());
        state.save(&path).await.unwrap();

        // Rename completed: tmp file must be gone.
        assert!(
            !path.with_extension("tmp").exists(),
            "tmp file was not cleaned up after save"
        );

        // File must load back to identical state.
        let loaded = State::load(&path).await.unwrap();
        assert_eq!(
            loaded
                .user_langs
                .get("@test:example.com")
                .map(|s| s.as_str()),
            Some("fr"),
        );
    }

    #[tokio::test]
    async fn load_returns_default_when_file_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nonexistent.json");
        let state = State::load(&path).await.unwrap();
        assert!(state.active_round.is_none());
    }

    #[tokio::test]
    async fn a_submitted_guess_survives_save_and_load() {
        // The point of OpenGuess: what a player sent before a restart is still there
        // after it, with the links and the prompt the resume carries on with.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut state = State::default();
        let mut ar = sample_active_round();
        ar.open = Some(sample_open_guess());
        state.active_round = Some(ar);
        state.save(&path).await.unwrap();

        let open = State::load(&path)
            .await
            .unwrap()
            .active_round
            .unwrap()
            .open
            .unwrap();
        assert_eq!(open.guess_id, 7);
        assert_eq!(open.prompt_event_id, "$prompt:example.com");
        assert_eq!(open.links_event_id.as_deref(), Some("$links:example.com"));
        assert_eq!(open.web_tokens["@alice:example.com"], "tok-alice");
        let g = &open.guesses["@alice:example.com"];
        assert_eq!((g.text.as_str(), g.lat, g.lon), ("Munich", 48.1, 11.6));
    }

    #[test]
    fn an_old_state_file_without_the_open_guess_still_loads() {
        // state.json written by the previous version: no `open`, no `scored`.
        let mut v = serde_json::to_value(sample_active_round()).unwrap();
        let obj = v.as_object_mut().unwrap();
        obj.remove("open");
        obj.remove("scored");
        let ar: ActiveRoundState = serde_json::from_value(v).unwrap();
        assert!(ar.open.is_none());
        assert!(!ar.scored);
    }

    #[tokio::test]
    async fn save_then_load_preserves_active_round() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut state = State::default();
        state.active_round = Some(sample_active_round());
        state.save(&path).await.unwrap();

        let loaded = State::load(&path).await.unwrap();
        let ar = loaded.active_round.unwrap();
        assert_eq!(ar.round_id, 42);
        assert_eq!(ar.guess_num, 2);
        assert_eq!(ar.remaining_images.len(), 1);
        assert_eq!(ar.remaining_images[0].country, "Germany");
    }

    // ── Timeout math ──────────────────────────────────────────────────────────

    #[test]
    fn remaining_timeout_saturates_when_elapsed_exceeds_window() {
        let started = Utc::now() - chrono::Duration::seconds(200);
        let timeout_secs = 90u64;
        let elapsed = Utc::now()
            .signed_duration_since(started)
            .num_seconds()
            .max(0) as u64;
        assert_eq!(timeout_secs.saturating_sub(elapsed), 0);
    }

    #[test]
    fn remaining_timeout_when_time_is_left() {
        let started = Utc::now() - chrono::Duration::seconds(30);
        let timeout_secs = 90u64;
        let elapsed = Utc::now()
            .signed_duration_since(started)
            .num_seconds()
            .max(0) as u64;
        let remaining = timeout_secs.saturating_sub(elapsed);
        assert!(
            remaining > 50 && remaining <= 60,
            "expected ~60s remaining, got {remaining}"
        );
    }

    // ── Active-round lifecycle ────────────────────────────────────────────────

    #[tokio::test]
    async fn clearing_active_round_persists() {
        // Regression: resume_pending_join must clear active_round when the
        // round finishes normally, otherwise the next startup would try to
        // resume a completed round.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");

        let mut state = State::default();
        state.active_round = Some(sample_active_round());
        state.save(&path).await.unwrap();

        // Simulate end-of-round clear.
        state.active_round = None;
        state.save(&path).await.unwrap();

        let loaded = State::load(&path).await.unwrap();
        assert!(
            loaded.active_round.is_none(),
            "active_round should be None after round completes"
        );
    }

    #[tokio::test]
    async fn active_round_clear_and_last_game_date_in_one_save() {
        // Clearing active_round and recording last_game_dates must happen in
        // the same save; otherwise a crash between the two would leave a
        // stale active_round that triggers spurious resume.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");

        let mut state = State::default();
        state.active_round = Some(sample_active_round());
        state.save(&path).await.unwrap();

        // Atomic update: clear round AND record date in one operation.
        state.active_round = None;
        state.last_game_dates.insert(
            "12:00".to_owned(),
            chrono::NaiveDate::from_ymd_opt(2024, 6, 10).unwrap(),
        );
        state.save(&path).await.unwrap();

        let loaded = State::load(&path).await.unwrap();
        assert!(loaded.active_round.is_none());
        assert!(loaded.last_game_dates.contains_key("12:00"));
    }

    #[test]
    fn a_round_ending_after_midnight_keeps_the_day_its_slot_fired() {
        let day = |d| chrono::NaiveDate::from_ymd_opt(2026, 10, d).unwrap();
        let mut state = State::default();
        // The scheduler fires the 22:00 slot on the 21st…
        state.last_game_dates.insert("22:00".to_owned(), day(21));
        // …and the round ends on the 22nd: the 22nd's game still runs.
        state.mark_slot_played("22:00", day(22));
        assert_eq!(state.last_game_dates["22:00"], day(21));
        // A slot without a record gets today.
        state.mark_slot_played("08:00", day(22));
        assert_eq!(state.last_game_dates["08:00"], day(22));
    }

    #[test]
    fn answer_acked_prevents_double_recovery() {
        // When answer_acked = true the resume logic skips re-processing.
        // Verify the flag is preserved through serialization.
        let mut ar = sample_active_round();
        ar.dm_participants
            .get_mut("@alice:example.com")
            .unwrap()
            .answer_acked = true;

        let json = serde_json::to_string(&ar).unwrap();
        let restored: ActiveRoundState = serde_json::from_str(&json).unwrap();
        assert!(
            restored.dm_participants["@alice:example.com"].answer_acked,
            "answer_acked must survive serde roundtrip so resume skips already-processed answers",
        );
    }
}
