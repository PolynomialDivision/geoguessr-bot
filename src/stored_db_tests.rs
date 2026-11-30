//! A database as the image before the update left it, in each form it can have in production,
//! opened and read by the bot. The tables are written as SQLite keeps them (`sqlite_master`)
//! after that image created them, or after it brought an older database up to date.

use std::{collections::HashMap, path::Path};

use chrono::Utc;
use rusqlite::Connection;

use crate::db::{self, AnswerRecord};

const PLAYERS: &str = "CREATE TABLE players (
    user_id      TEXT PRIMARY KEY,
    first_seen_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    last_seen_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
)";

const ROUND_SCORES: &str = "CREATE TABLE round_scores (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    round_id      INTEGER NOT NULL REFERENCES rounds(id),
    user_id       TEXT NOT NULL,
    correct_count INTEGER NOT NULL DEFAULT 0,
    total_count   INTEGER NOT NULL DEFAULT 0,
    total_score   INTEGER NOT NULL DEFAULT 0,
    UNIQUE(round_id, user_id)
)";

const ROUNDS: &str = "CREATE TABLE rounds (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    room_id      TEXT NOT NULL,
    n_guesses    INTEGER NOT NULL,
    triggered_by TEXT NOT NULL,
    started_at   TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    ended_at     TEXT
)";

/// `rounds` of a database from before the "images → guesses" rename (May 2026), renamed.
const ROUNDS_RENAMED: &str = "CREATE TABLE rounds (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    room_id      TEXT NOT NULL,
    n_guesses     INTEGER NOT NULL,
    triggered_by TEXT NOT NULL,
    started_at   TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    ended_at     TEXT
)";

const GUESSES_COLUMNS: &str = " (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    round_id            INTEGER NOT NULL REFERENCES rounds(id),
    guess_num           INTEGER NOT NULL,
    country             TEXT NOT NULL,
    region              TEXT NOT NULL,
    city                TEXT,
    source              TEXT NOT NULL,
    attribution         TEXT,
    choices             TEXT NOT NULL DEFAULT '[]',
    correct_index       INTEGER NOT NULL DEFAULT 0,
    answer_timeout_secs INTEGER NOT NULL DEFAULT 90,
    actual_lat          REAL,
    actual_lon          REAL,
    matrix_event_id     TEXT,
    asked_at            TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    n_answers_received  INTEGER,
    n_correct           INTEGER
)";

const ANSWERS_UP_TO_SCORE: &str = " (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    guess_id      INTEGER NOT NULL REFERENCES {guesses}(id),
    round_id      INTEGER NOT NULL REFERENCES rounds(id),
    user_id       TEXT NOT NULL,
    choice_index  INTEGER NOT NULL DEFAULT 0,
    is_correct    INTEGER NOT NULL DEFAULT 0,
    source        TEXT NOT NULL DEFAULT 'reaction',
    submitted_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    changed_answer INTEGER NOT NULL DEFAULT 0,
    guess_text    TEXT,
    guess_lat     REAL,
    guess_lon     REAL,
    distance_km   REAL,
    score         INTEGER,";

/// `answers.missed` as a database created with it has it.
const MISSED: &str = "
    -- 1 = this row is a synthesized \"no guess submitted\" record (score 0)
    -- for a player who was part of the round's roster but didn't answer.
    -- 0 = a real, player-submitted guess. See Db::record_missed_guesses.
    missed        INTEGER NOT NULL DEFAULT 0,
    UNIQUE(guess_id, user_id)
)";

/// `answers.missed` as the image before added it to an older database (August 2026).
const MISSED_ADDED: &str = " missed INTEGER NOT NULL DEFAULT 0,
    UNIQUE(guess_id, user_id)
)";

/// Where a database in production can come from.
#[derive(Clone, Copy, Debug)]
enum Created {
    /// by the image before the update
    ByTheImageBefore,
    /// before `answers.missed` (August 2026), brought up to date by the image before
    BeforeMissed,
    /// before "images → guesses" (May 2026), brought up to date by the image before
    BeforeTheRename,
}

fn tables(created: Created) -> String {
    let (rounds, guesses, missed) = match created {
        Created::ByTheImageBefore => (ROUNDS, "guesses", MISSED),
        Created::BeforeMissed => (ROUNDS, "guesses", MISSED_ADDED),
        Created::BeforeTheRename => (ROUNDS_RENAMED, "\"guesses\"", MISSED_ADDED),
    };
    let answers = ANSWERS_UP_TO_SCORE.replace("{guesses}", guesses);
    format!(
        "{PLAYERS};\n{rounds};\nCREATE TABLE {guesses}{GUESSES_COLUMNS};\n\
         CREATE TABLE answers{answers}{missed};\n{ROUND_SCORES};"
    )
}

/// A finished round of yesterday in which Alice and Bob played a multiple-choice guess and a
/// free guess (Bob missed the free one).
const ROWS: &str = "
INSERT INTO players (user_id) VALUES ('@alice:example.org'), ('@bob:example.org');
INSERT INTO rounds (id, room_id, n_guesses, triggered_by, started_at, ended_at)
    VALUES (7, '!game:example.org', 2, 'schedule',
            strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-1 day'),
            strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-1 day', '+5 minutes'));
INSERT INTO guesses (id, round_id, guess_num, country, region, source, choices, correct_index,
                     actual_lat, actual_lon, matrix_event_id, asked_at, n_answers_received,
                     n_correct)
    VALUES (11, 7, 1, 'Spain', 'Europe', 'test', '[\"Spain\",\"Peru\",\"Chad\",\"Laos\"]', 0,
            NULL, NULL, '$mc', strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-1 day'), 2, 1),
           (12, 7, 2, 'France', 'Europe', 'test', '[]', 0, 48.85, 2.35, '$free',
            strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-1 day', '+2 minutes'), 2, 0);
INSERT INTO answers (id, guess_id, round_id, user_id, choice_index, is_correct, source,
                     submitted_at)
    VALUES (21, 11, 7, '@alice:example.org', 0, 1, 'reaction',
            strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-1 day', '+12 seconds')),
           (22, 11, 7, '@bob:example.org', 2, 0, 'text',
            strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-1 day', '+30 seconds'));
INSERT INTO answers (id, guess_id, round_id, user_id, source, guess_text, guess_lat, guess_lon,
                     distance_km, score, missed)
    VALUES (23, 12, 7, '@alice:example.org', 'text', 'Paris', 48.86, 2.35, 1.5, 4990, 0),
           (24, 12, 7, '@bob:example.org', 'missed', NULL, NULL, NULL, NULL, 0, 1);
INSERT INTO round_scores (id, round_id, user_id, correct_count, total_count, total_score)
    VALUES (31, 7, '@alice:example.org', 1, 2, 4990), (32, 7, '@bob:example.org', 0, 2, 0);
";

/// The database file `path` as the image before left it, created as `created`.
fn left_by_the_image_before(path: &Path, created: Created) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(&tables(created)).unwrap();
    conn.execute_batch(ROWS).unwrap();
}

/// What the bot reads from its database, in a line each.
async fn what_the_bot_reads(db: &db::Db) -> Vec<String> {
    let mut read = vec![format!("rounds: {}", db.round_count().await.unwrap())];
    for entry in db.leaderboard().await.unwrap() {
        read.push(format!(
            "leaderboard: {} {}/{} in {}",
            entry.user_id, entry.total_correct, entry.total_questions, entry.rounds_played
        ));
    }
    let alice = db.user_stats("@alice:example.org").await.unwrap().unwrap();
    read.push(format!(
        "alice: {}/{} in {}",
        alice.total_correct, alice.total_questions, alice.rounds_played
    ));
    let mut countries: Vec<String> = db
        .country_stats()
        .await
        .unwrap()
        .into_iter()
        .map(|c| {
            format!(
                "country: {} {} asked {} answers {} correct {}",
                c.country, c.region, c.times_asked, c.total_answers, c.correct_answers
            )
        })
        .collect();
    countries.sort();
    read.extend(countries);
    let mut theirs: Vec<String> = db
        .user_country_stats("@alice:example.org")
        .await
        .unwrap()
        .into_iter()
        .map(|c| format!("alice in {}: {}/{}", c.country, c.correct, c.answered))
        .collect();
    theirs.sort();
    read.extend(theirs);
    let mut duels: Vec<String> = db
        .duel_entries(None)
        .await
        .unwrap()
        .into_iter()
        .map(|e| format!("duel: {} {} {:?}", e.image, e.user_id, e.dist_km))
        .collect();
    duels.sort();
    read.extend(duels);
    read.push(format!(
        "guess 2 of round 7: {:?}",
        db.find_guess_id(7, 2).await
    ));
    read.push(format!(
        "Spain asked before: {}",
        db.country_asked_before("Spain").await.unwrap()
    ));
    let mut recent: Vec<_> = db
        .recent_country_counts()
        .await
        .unwrap()
        .into_iter()
        .collect();
    recent.sort();
    read.push(format!("recent countries: {recent:?}"));
    read.push(format!(
        "recent coordinates: {:?}",
        db.recent_played_coords().await.unwrap()
    ));
    read.push(format!(
        "speed entries: {}",
        db.speed_leaderboard().await.unwrap().len()
    ));
    read
}

const READ: &[&str] = &[
    "rounds: 1",
    "leaderboard: @alice:example.org 1/2 in 1",
    "leaderboard: @bob:example.org 0/2 in 1",
    "alice: 1/2 in 1",
    "country: France Europe asked 1 answers 2 correct 0",
    "country: Spain Europe asked 1 answers 2 correct 1",
    "alice in France: 0/1",
    "alice in Spain: 1/1",
    "duel: 12 @alice:example.org Some(1.5)",
    "duel: 12 @bob:example.org None",
    "guess 2 of round 7: Some(12)",
    "Spain asked before: true",
    "recent countries: [(\"France\", 1), (\"Spain\", 1)]",
    "recent coordinates: [(48.85, 2.35)]",
    "speed entries: 0",
];

/// The bot reads what the image before left in `created`'s database, and plays on in it: the
/// next round, guess and answer get the next numbers.
async fn the_bot_takes_over(created: Created) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("geo.db");
    left_by_the_image_before(&path, created);

    let db = db::open(&path).await.unwrap();
    assert_eq!(what_the_bot_reads(&db).await, READ, "{created:?}");

    let round = db
        .start_round("!game:example.org", 1, "@alice:example.org")
        .await;
    assert_eq!(round.unwrap(), 8, "{created:?}");
    let guess = db
        .start_guess(
            8,
            1,
            "Peru",
            "South America",
            None,
            "test",
            None,
            &["Peru".to_owned(), "Chad".to_owned()],
            0,
            90,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(guess, 13, "{created:?}");
    let answer = AnswerRecord {
        choice: 0,
        source: "reaction",
        submitted_at: Utc::now(),
        changed_answer: false,
    };
    db.record_answers(
        guess,
        8,
        HashMap::from([("@alice:example.org".to_owned(), answer)]),
        0,
    )
    .await
    .unwrap();
    db.record_missed_guesses(guess, 8, &["@bob:example.org".to_owned()])
        .await
        .unwrap();
    db.upsert_round_scores(
        8,
        &HashMap::from([("@alice:example.org".to_owned(), vec![true])]),
    )
    .await
    .unwrap();
    db.finish_round(8).await.unwrap();
    drop(db);

    // and after a restart, it reads both rounds
    let db = db::open(&path).await.unwrap();
    assert_eq!(db.round_count().await.unwrap(), 2);
    let alice = db.user_stats("@alice:example.org").await.unwrap().unwrap();
    assert_eq!(
        (
            alice.total_correct,
            alice.total_questions,
            alice.rounds_played
        ),
        (2, 3, 2),
        "{created:?}"
    );
}

#[tokio::test]
async fn a_database_the_image_before_created_is_read_and_played_on() {
    the_bot_takes_over(Created::ByTheImageBefore).await;
}

#[tokio::test]
async fn a_database_from_before_missed_guesses_is_read_and_played_on() {
    the_bot_takes_over(Created::BeforeMissed).await;
}

#[tokio::test]
async fn a_database_from_before_the_rename_is_read_and_played_on() {
    the_bot_takes_over(Created::BeforeTheRename).await;
}
