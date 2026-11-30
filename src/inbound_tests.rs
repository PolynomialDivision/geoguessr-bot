//! What reaches the bot and what it answers or counts, against the mock homeserver.

use super::*;
use mxbot_common::{
    matrix_sdk::ruma::{
        event_id, events::room::message::RoomMessageEventContentWithoutRelation,
        events::AnySyncTimelineEvent, serde::Raw, MilliSecondsSinceUnixEpoch, RoomId,
        TransactionId, UserId,
    },
    testing::{deliver, events, security, Homeserver},
};

const GAME: &str = "!game:example.org";
const ELSEWHERE: &str = "!elsewhere:example.org";
const ADMIN_DM: &str = "!admin-dm:example.org";
const ADMIN: &str = "@admin:example.org";
const ALICE: &str = "@alice:example.org";
const BOB: &str = "@bob:example.org";
const CAROL: &str = "@carol:example.org";

struct Geo {
    server: Homeserver,
    bot: Bot,
    ctx: BotContext,
    inbound: mxbot_common::dispatch::Inbound,
    store: PathBuf,
}

impl Drop for Geo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.store);
    }
}

fn room(id: &str) -> &RoomId {
    <&RoomId>::try_from(id).unwrap()
}

/// The bot in the game room, another room and an admin's direct chat, a join phase open on
/// `$join`, no round running, receiving as `main` does.
async fn geo_bot() -> Geo {
    geo_bot_looking_up_at(game::NOMINATIM).await
}

/// [`geo_bot`] with `!guess` places looked up at `nominatim`.
async fn geo_bot_looking_up_at(nominatim: &str) -> Geo {
    let server = Homeserver::new().await;
    let store = std::env::temp_dir().join(format!("geo-inbound-{}", TransactionId::new()));
    let bot = server
        .start_bot(
            &store,
            &security(
                "admin_users = [\"@admin:example.org\"]\nallowed_rooms = \"all\"\n[admin_dm]\nrequire_encryption = false",
            ),
        )
        .await
        .unwrap();
    server.join(&bot, room(GAME)).await;
    server.join(&bot, room(ELSEWHERE)).await;
    server
        .admin_dm(&bot, room(ADMIN_DM), &UserId::parse(ADMIN).unwrap())
        .await;
    server.accept_sends().await;
    let db = Arc::new(db::Db::open(&store.join("geo.db")).await.unwrap());
    db.migrate().await.unwrap();
    let mut config: Config = toml::from_str(include_str!("../tests/deployed.config.toml")).unwrap();
    config.web = None;
    let ctx = BotContext {
        state: Arc::new(Mutex::new(State::default())),
        state_path: store.join("state.json"),
        config: Arc::new(config),
        admin_users: bot.admins().clone(),
        room_id: room(GAME).to_owned(),
        active_game: Arc::new(Mutex::new(None)),
        client: bot.client.clone(),
        db,
        join_state: Arc::new(Mutex::new(JoinState {
            message_event_id: Some(event_id!("$join").to_owned()),
            ..JoinState::default()
        })),
        round_abort: Arc::new(Mutex::new(None)),
        prefetch_streak: Arc::new(AtomicU32::new(0)),
        prefetch_lock: Arc::new(Mutex::new(())),
        blur_cache: Arc::new(std::sync::Mutex::new(
            crate::sources::mapillary::BlurCache::new(10),
        )),
        web_tokens: web::new_token_store(),
        web_public_url: None,
        nominatim: Arc::from(nominatim),
    };
    let inbound = inbound(&bot, &ctx).start().await.unwrap();
    Geo {
        server,
        bot,
        ctx,
        inbound,
        store,
    }
}

impl Geo {
    /// `events` in `room`, one sync, handled.
    async fn deliver(&self, room_id: &str, events: Vec<Raw<AnySyncTimelineEvent>>) {
        deliver(
            self.server.server(),
            &self.bot.client,
            &self.inbound,
            room(room_id),
            events,
        )
        .await;
    }

    /// What the bot sent, as (room, first line, relation type), sorted.
    async fn sent(&self) -> Vec<(String, String, String)> {
        let mut sent: Vec<_> = self
            .server
            .sent()
            .await
            .into_iter()
            .map(|sent| {
                (
                    sent.room.to_string(),
                    sent.first_line().to_owned(),
                    sent.rel_type().unwrap_or("-").to_owned(),
                )
            })
            .collect();
        sent.sort();
        sent
    }

    /// Who joined the coming round, and the languages they chose: sorted.
    async fn joined(&self) -> (Vec<String>, Vec<(String, String)>) {
        let mut players: Vec<_> = self
            .ctx
            .join_state
            .lock()
            .await
            .participants
            .iter()
            .map(ToString::to_string)
            .collect();
        players.sort();
        let mut langs: Vec<_> = self
            .ctx
            .state
            .lock()
            .await
            .user_langs
            .iter()
            .map(|(who, lang)| (who.clone(), lang.clone()))
            .collect();
        langs.sort();
        (players, langs)
    }
}

fn from(
    room_id: &str,
    sender: &str,
) -> mxbot_common::testing::sdk_test::event_factory::EventFactory {
    events(room(room_id), &UserId::parse(sender).unwrap())
}

fn line(room: &str, first: &str, rel: &str) -> (String, String, String) {
    (room.to_owned(), first.to_owned(), rel.to_owned())
}

const HELP: &str = "🌍 GeoGuessr";
const NOT_ADMIN: &str = "❌ This command requires admin privileges.";
const NO_GUESS_OPEN: &str = "⏳ alice, no guess is open right now.";

#[tokio::test]
async fn what_the_bot_answers_and_what_not() {
    let geo = geo_bot().await;
    let own = geo.bot.user_id.to_string();
    let alice = from(GAME, ALICE);
    let two_days_ago = from(GAME, ALICE)
        .server_ts(u64::from(MilliSecondsSinceUnixEpoch::now().0) - 2 * 24 * 3600 * 1000);
    geo.deliver(
        GAME,
        vec![
            alice
                .text_msg("!help")
                .event_id(event_id!("$help"))
                .into_raw_sync(),
            from(GAME, &own)
                .text_msg("!help")
                .event_id(event_id!("$own"))
                .into_raw_sync(),
            alice
                .text_msg("* !help")
                .edit(
                    event_id!("$help"),
                    RoomMessageEventContentWithoutRelation::text_plain("!help"),
                )
                .event_id(event_id!("$edit"))
                .into_raw_sync(),
            alice
                .text_msg("> <@bob:example.org> !help\n\n!help")
                .event_id(event_id!("$reply"))
                .into_raw_sync(),
            alice
                .notice("!help")
                .event_id(event_id!("$notice"))
                .into_raw_sync(),
            alice
                .text_msg("help")
                .event_id(event_id!("$no-bang"))
                .into_raw_sync(),
            two_days_ago
                .text_msg("!HELP")
                .event_id(event_id!("$old"))
                .into_raw_sync(),
            alice
                .text_msg("!resetstats")
                .event_id(event_id!("$reset"))
                .into_raw_sync(),
            // coordinates: no lookup; no round runs
            alice
                .text_msg("!guess 52.5, 13.4")
                .event_id(event_id!("$guess"))
                .into_raw_sync(),
            alice
                .text_msg("!guess ")
                .event_id(event_id!("$empty-guess"))
                .into_raw_sync(),
        ],
    )
    .await;
    geo.deliver(
        ELSEWHERE,
        vec![
            from(ELSEWHERE, ALICE)
                .text_msg("!help")
                .event_id(event_id!("$elsewhere"))
                .into_raw_sync(),
            from(ELSEWHERE, ALICE)
                .text_msg("!guess 52.5, 13.4")
                .event_id(event_id!("$elsewhere-guess"))
                .into_raw_sync(),
        ],
    )
    .await;
    // the admin's direct chat: their commands are answered there, not in a thread; someone
    // else there gets nothing
    geo.deliver(
        ADMIN_DM,
        vec![
            from(ADMIN_DM, ADMIN)
                .text_msg("!help")
                .event_id(event_id!("$dm-help"))
                .into_raw_sync(),
            from(ADMIN_DM, ADMIN)
                .text_msg("help")
                .event_id(event_id!("$dm-no-bang"))
                .into_raw_sync(),
            from(ADMIN_DM, CAROL)
                .text_msg("!help")
                .event_id(event_id!("$dm-stranger"))
                .into_raw_sync(),
        ],
    )
    .await;
    assert_eq!(
        geo.sent().await,
        [
            line(ADMIN_DM, HELP, "-"),
            line(GAME, NO_GUESS_OPEN, "-"),
            line(GAME, NOT_ADMIN, "m.thread"),
            line(GAME, HELP, "m.thread"),
            line(GAME, HELP, "m.thread"),
        ]
    );
}

#[tokio::test]
async fn a_flag_on_the_join_message_joins_and_sets_the_language() {
    let geo = geo_bot().await;
    let own = geo.bot.user_id.to_string();
    geo.deliver(
        GAME,
        vec![
            from(GAME, ALICE)
                .reaction(event_id!("$join"), "🇩🇪")
                .event_id(event_id!("$alice-flag"))
                .into_raw_sync(),
            // not a join: no flag, a flag on another message, the bot's own flag
            from(GAME, BOB)
                .reaction(event_id!("$join"), "👍")
                .event_id(event_id!("$bob-thumb"))
                .into_raw_sync(),
            from(GAME, BOB)
                .reaction(event_id!("$other"), "🇫🇷")
                .event_id(event_id!("$bob-flag"))
                .into_raw_sync(),
            from(GAME, &own)
                .reaction(event_id!("$join"), "🇬🇧")
                .event_id(event_id!("$own-flag"))
                .into_raw_sync(),
        ],
    )
    .await;
    geo.deliver(
        ELSEWHERE,
        vec![from(ELSEWHERE, CAROL)
            .reaction(event_id!("$join"), "🇮🇹")
            .event_id(event_id!("$elsewhere-flag"))
            .into_raw_sync()],
    )
    .await;
    assert_eq!(
        geo.joined().await,
        (
            vec![ALICE.to_owned()],
            vec![(ALICE.to_owned(), "de".to_owned())]
        )
    );
    assert_eq!(geo.sent().await, []);
}

#[tokio::test]
async fn a_guess_the_server_sends_twice_is_answered_once() {
    let geo = geo_bot().await;
    let guessed = || {
        from(GAME, ALICE)
            .text_msg("!guess 52.5, 13.4")
            .event_id(event_id!("$guessed"))
            .into_raw_sync()
    };
    geo.deliver(GAME, vec![guessed()]).await;
    geo.deliver(GAME, vec![guessed()]).await;
    assert_eq!(geo.sent().await, [line(GAME, NO_GUESS_OPEN, "-")]);
}

/// How long the place of Alice's guess takes to look up: longer than the time left.
const SLOW_LOOKUP: Duration = Duration::from_millis(1500);

#[tokio::test]
async fn two_guesses_just_before_the_end_count_though_one_place_takes_longer_than_the_time_left() {
    use mxbot_common::testing::wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };
    use std::collections::HashMap;
    let nominatim = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(r#"[{"lat":"52.52","lon":"13.40"}]"#)
                .set_delay(SLOW_LOOKUP),
        )
        .mount(&nominatim)
        .await;
    let geo = geo_bot_looking_up_at(&nominatim.uri()).await;
    *geo.ctx.active_game.lock().await = Some(game::ActiveGame::free_guess(
        event_id!("$prompt").to_owned(),
        HashMap::new(),
        48.13,
        11.58,
    ));
    let has_guessed = |who: &'static str| {
        let ctx = geo.ctx.clone();
        async move {
            let ag = ctx.active_game.lock().await;
            ag.as_ref().is_some_and(|g| {
                let game::ActiveGameMode::FreeGuess { guesses, .. } = &g.mode;
                guesses.contains_key(who)
            })
        }
    };
    let ((), (bob_in_time, closed_at, guesses)) = tokio::join!(
        geo.deliver(
            GAME,
            vec![
                from(GAME, ALICE)
                    .text_msg("!guess Berlin")
                    .event_id(event_id!("$alice-guess"))
                    .into_raw_sync(),
                from(GAME, BOB)
                    .text_msg("!guess 48.1, 11.6")
                    .event_id(event_id!("$bob-guess"))
                    .into_raw_sync(),
            ],
        ),
        async {
            // the time is up while Alice's place is still being looked up
            tokio::time::sleep(Duration::from_millis(300)).await;
            let bob_in_time = has_guessed(BOB).await;
            let closed_at = chrono::Utc::now();
            (bob_in_time, closed_at, game::close_guesses(&geo.ctx).await)
        }
    );
    assert!(bob_in_time, "Bob's guess waited for Alice's lookup");
    let mut who: Vec<_> = guesses.keys().cloned().collect();
    who.sort();
    assert_eq!(who, [ALICE, BOB]);
    // counted as of when it came, not when its place was found
    assert!(guesses[ALICE].submitted_at < closed_at);
    assert_eq!((guesses[ALICE].lat, guesses[ALICE].lon), (52.52, 13.40));
    assert_eq!(
        geo.sent().await,
        [
            line(GAME, "✅ alice, your guess \"Berlin\" is in.", "-"),
            line(GAME, "✅ bob, your guess \"48.1, 11.6\" is in.", "-"),
        ]
    );
}

/// What each spelling of a command gets (first line and relation of each message the bot
/// sends), from a resident and an admin in the game room and from the admin in their direct
/// chat, through the pipeline. Commands that would start a game or fetch places are asked only
/// by the resident (refused).
#[tokio::test]
async fn every_command_and_its_misspellings_get_the_same_answer() {
    let geo = geo_bot().await;
    let everyone: &[&str] = &[
        "!scores",
        "!SCORES",
        "!Leaderboard",
        "!scores extra words",
        "  !scores  ",
        "!scores\tnow",
        "!scores90",
        "!leaderboard90",
        "!scoresmonth",
        "!leaderboardmonth",
        "!MonthlyScores",
        "!mystats",
        "!countries",
        "!gameinfo",
        "!fastest",
        "!help",
        "!HELP me",
        "!resetstats",
        "!resetstats Confirm",
        "!schedulegeo",
        "!schedulegeo bogus",
        "!cancelgeo",
        "!cancelgeo 12:00",
        "!cancelgeo \"12:00\"",
        "!setschedule",
        "!setschedule bogus",
        "!lang",
        "!LANG",
        "!lang xx",
        "!lang xx yy",
        "!guess",
        "!guess ",
        "!guess paris",
        "!GUESS paris",
        "!guess\tparis",
        "!guessparis",
        "> <@a:x> q\n\n!scores",
        "> <@a:x> q\n\n!guess paris",
        "!unknown",
        "!",
        "scores",
        "!scoresx",
    ];
    let residents_only: &[&str] = &["!startgeo", "!GeoGuessr", "!prefetch"];
    let mut got = Vec::new();
    let mut n = 0;
    let askers = [
        ("resident", GAME, ALICE),
        ("admin", GAME, ADMIN),
        ("console", ADMIN_DM, ADMIN),
    ];
    for (body, askers) in everyone
        .iter()
        .map(|body| (body, &askers[..]))
        .chain(residents_only.iter().map(|body| (body, &askers[..1])))
    {
        for (who, room_id, sender) in askers {
            n += 1;
            let before = geo.server.sent().await.len();
            geo.deliver(
                room_id,
                vec![from(room_id, sender)
                    .text_msg(*body)
                    .event_id(OwnedEventId::try_from(format!("$c{n}")).unwrap())
                    .into_raw_sync()],
            )
            .await;
            let sent = geo.server.sent().await;
            let answer = sent[before..]
                .iter()
                .map(|s| format!("{} ({})", s.first_line(), s.rel_type().unwrap_or("-")))
                .collect::<Vec<_>>()
                .join(" | ");
            got.push(format!("{who} {body:?} => {answer}"));
        }
    }
    let want: &[&str] = &[
        r##"resident "!scores" => 🤷 No scores yet. No games have been played. (m.thread)"##,
        r##"admin "!scores" => 🤷 No scores yet. No games have been played. (m.thread)"##,
        r##"console "!scores" => 🤷 No scores yet. No games have been played. (-)"##,
        r##"resident "!SCORES" => 🤷 No scores yet. No games have been played. (m.thread)"##,
        r##"admin "!SCORES" => 🤷 No scores yet. No games have been played. (m.thread)"##,
        r##"console "!SCORES" => 🤷 No scores yet. No games have been played. (-)"##,
        r##"resident "!Leaderboard" => 🤷 No scores yet. No games have been played. (m.thread)"##,
        r##"admin "!Leaderboard" => 🤷 No scores yet. No games have been played. (m.thread)"##,
        r##"console "!Leaderboard" => 🤷 No scores yet. No games have been played. (-)"##,
        r##"resident "!scores extra words" => 🤷 No scores yet. No games have been played. (m.thread)"##,
        r##"admin "!scores extra words" => 🤷 No scores yet. No games have been played. (m.thread)"##,
        r##"console "!scores extra words" => 🤷 No scores yet. No games have been played. (-)"##,
        r##"resident "  !scores  " => 🤷 No scores yet. No games have been played. (m.thread)"##,
        r##"admin "  !scores  " => 🤷 No scores yet. No games have been played. (m.thread)"##,
        r##"console "  !scores  " => 🤷 No scores yet. No games have been played. (-)"##,
        r##"resident "!scores\tnow" => 🤷 No scores yet. No games have been played. (m.thread)"##,
        r##"admin "!scores\tnow" => 🤷 No scores yet. No games have been played. (m.thread)"##,
        r##"console "!scores\tnow" => 🤷 No scores yet. No games have been played. (-)"##,
        r##"resident "!scores90" => 🤷 No scores in the last 90 days. (m.thread)"##,
        r##"admin "!scores90" => 🤷 No scores in the last 90 days. (m.thread)"##,
        r##"console "!scores90" => 🤷 No scores in the last 90 days. (-)"##,
        r##"resident "!leaderboard90" => 🤷 No scores in the last 90 days. (m.thread)"##,
        r##"admin "!leaderboard90" => 🤷 No scores in the last 90 days. (m.thread)"##,
        r##"console "!leaderboard90" => 🤷 No scores in the last 90 days. (-)"##,
        r##"resident "!scoresmonth" => 🤷 No scores yet this month. (m.thread)"##,
        r##"admin "!scoresmonth" => 🤷 No scores yet this month. (m.thread)"##,
        r##"console "!scoresmonth" => 🤷 No scores yet this month. (-)"##,
        r##"resident "!leaderboardmonth" => 🤷 No scores yet this month. (m.thread)"##,
        r##"admin "!leaderboardmonth" => 🤷 No scores yet this month. (m.thread)"##,
        r##"console "!leaderboardmonth" => 🤷 No scores yet this month. (-)"##,
        r##"resident "!MonthlyScores" => 🤷 No scores yet this month. (m.thread)"##,
        r##"admin "!MonthlyScores" => 🤷 No scores yet this month. (m.thread)"##,
        r##"console "!MonthlyScores" => 🤷 No scores yet this month. (-)"##,
        r##"resident "!mystats" => 🤷 No rounds played yet. (m.thread)"##,
        r##"admin "!mystats" => 🤷 No rounds played yet. (m.thread)"##,
        r##"console "!mystats" => 🤷 No rounds played yet. (-)"##,
        r##"resident "!countries" => 🤷 No guesses yet. (m.thread)"##,
        r##"admin "!countries" => 🤷 No guesses yet. (m.thread)"##,
        r##"console "!countries" => 🤷 No guesses yet. (-)"##,
        r##"resident "!gameinfo" => 🌍 GeoGuessr (m.thread)"##,
        r##"admin "!gameinfo" => 🌍 GeoGuessr (m.thread)"##,
        r##"console "!gameinfo" => 🌍 GeoGuessr (-)"##,
        r##"resident "!fastest" => ⏳ Not enough data yet. (m.thread)"##,
        r##"admin "!fastest" => ⏳ Not enough data yet. (m.thread)"##,
        r##"console "!fastest" => ⏳ Not enough data yet. (-)"##,
        r##"resident "!help" => 🌍 GeoGuessr (m.thread)"##,
        r##"admin "!help" => 🌍 GeoGuessr (m.thread)"##,
        r##"console "!help" => 🌍 GeoGuessr (-)"##,
        r##"resident "!HELP me" => 🌍 GeoGuessr (m.thread)"##,
        r##"admin "!HELP me" => 🌍 GeoGuessr (m.thread)"##,
        r##"console "!HELP me" => 🌍 GeoGuessr (-)"##,
        r##"resident "!resetstats" => ❌ This command requires admin privileges. (m.thread)"##,
        r##"admin "!resetstats" => ⚠️ This deletes ALL game history. (m.thread)"##,
        r##"console "!resetstats" => ⚠️ This deletes ALL game history. (-)"##,
        r##"resident "!resetstats Confirm" => ❌ This command requires admin privileges. (m.thread)"##,
        r##"admin "!resetstats Confirm" => ⚠️ This deletes ALL game history. (m.thread)"##,
        r##"console "!resetstats Confirm" => ⚠️ This deletes ALL game history. (-)"##,
        r##"resident "!schedulegeo" => ❌ This command requires admin privileges. (m.thread)"##,
        r##"admin "!schedulegeo" => No one-time games scheduled. (m.thread)"##,
        r##"console "!schedulegeo" => No one-time games scheduled. (-)"##,
        r##"resident "!schedulegeo bogus" => ❌ This command requires admin privileges. (m.thread)"##,
        r##"admin "!schedulegeo bogus" => ❌ Invalid time "bogus" · use HH:MM (e.g. 15:00) (m.thread)"##,
        r##"console "!schedulegeo bogus" => ❌ Invalid time "bogus" · use HH:MM (e.g. 15:00) (-)"##,
        r##"resident "!cancelgeo" => ❌ This command requires admin privileges. (m.thread)"##,
        r##"admin "!cancelgeo" => ⚠️ No active round to cancel. (m.thread)"##,
        r##"console "!cancelgeo" => ⚠️ No active round to cancel. (-)"##,
        r##"resident "!cancelgeo 12:00" => ❌ This command requires admin privileges. (m.thread)"##,
        r##"admin "!cancelgeo 12:00" => ⚠️ No scheduled game found for 12:00. (m.thread)"##,
        r##"console "!cancelgeo 12:00" => ⚠️ No scheduled game found for 12:00. (-)"##,
        r##"resident "!cancelgeo \"12:00\"" => ❌ This command requires admin privileges. (m.thread)"##,
        r##"admin "!cancelgeo \"12:00\"" => ⚠️ No scheduled game found for 12:00. (m.thread)"##,
        r##"console "!cancelgeo \"12:00\"" => ⚠️ No scheduled game found for 12:00. (-)"##,
        r##"resident "!setschedule" => ❌ This command requires admin privileges. (m.thread)"##,
        r##"admin "!setschedule" => 📅 Schedule overrides (m.thread)"##,
        r##"console "!setschedule" => 📅 Schedule overrides (-)"##,
        r##"resident "!setschedule bogus" => ❌ This command requires admin privileges. (m.thread)"##,
        r##"admin "!setschedule bogus" => ❌ Unknown argument "bogus" (m.thread)"##,
        r##"console "!setschedule bogus" => ❌ Unknown argument "bogus" (-)"##,
        r##"resident "!lang" => 🌐 Your language: en (English) (m.thread)"##,
        r##"admin "!lang" => 🌐 Your language: en (English) (m.thread)"##,
        r##"console "!lang" => 🌐 Your language: en (English) (-)"##,
        r##"resident "!LANG" => 🌐 Your language: en (English) (m.thread)"##,
        r##"admin "!LANG" => 🌐 Your language: en (English) (m.thread)"##,
        r##"console "!LANG" => 🌐 Your language: en (English) (-)"##,
        r##"resident "!lang xx" => 🤔 Unknown language «xx» (m.thread)"##,
        r##"admin "!lang xx" => 🤔 Unknown language «xx» (m.thread)"##,
        r##"console "!lang xx" => 🤔 Unknown language «xx» (-)"##,
        r##"resident "!lang xx yy" => 🤔 Unknown language «xx» (m.thread)"##,
        r##"admin "!lang xx yy" => 🤔 Unknown language «xx» (m.thread)"##,
        r##"console "!lang xx yy" => 🤔 Unknown language «xx» (-)"##,
        r##"resident "!guess" => "##,
        r##"admin "!guess" => "##,
        r##"console "!guess" => "##,
        r##"resident "!guess " => "##,
        r##"admin "!guess " => "##,
        r##"console "!guess " => "##,
        r##"resident "!guess paris" => ⏳ alice, no guess is open right now. (-)"##,
        r##"admin "!guess paris" => ⏳ admin, no guess is open right now. (-)"##,
        r##"console "!guess paris" => "##,
        r##"resident "!GUESS paris" => ⏳ alice, no guess is open right now. (-)"##,
        r##"admin "!GUESS paris" => ⏳ admin, no guess is open right now. (-)"##,
        r##"console "!GUESS paris" => "##,
        // any whitespace after `!guess` makes it a guess (it was no command)
        r##"resident "!guess\tparis" => ⏳ alice, no guess is open right now. (-)"##,
        r##"admin "!guess\tparis" => ⏳ admin, no guess is open right now. (-)"##,
        r##"console "!guess\tparis" => "##,
        r##"resident "!guessparis" => "##,
        r##"admin "!guessparis" => "##,
        r##"console "!guessparis" => "##,
        r##"resident "> <@a:x> q\n\n!scores" => "##,
        r##"admin "> <@a:x> q\n\n!scores" => "##,
        r##"console "> <@a:x> q\n\n!scores" => "##,
        r##"resident "> <@a:x> q\n\n!guess paris" => "##,
        r##"admin "> <@a:x> q\n\n!guess paris" => "##,
        r##"console "> <@a:x> q\n\n!guess paris" => "##,
        r##"resident "!unknown" => "##,
        r##"admin "!unknown" => "##,
        r##"console "!unknown" => "##,
        r##"resident "!" => "##,
        r##"admin "!" => "##,
        r##"console "!" => "##,
        r##"resident "scores" => "##,
        r##"admin "scores" => "##,
        r##"console "scores" => "##,
        r##"resident "!scoresx" => "##,
        r##"admin "!scoresx" => "##,
        r##"console "!scoresx" => "##,
        r##"resident "!startgeo" => ❌ This command requires admin privileges. (m.thread)"##,
        r##"resident "!GeoGuessr" => ❌ This command requires admin privileges. (m.thread)"##,
        r##"resident "!prefetch" => ❌ This command requires admin privileges. (m.thread)"##,
    ];
    assert_eq!(got, want);
}
