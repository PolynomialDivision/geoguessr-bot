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

pub(crate) struct Geo {
    server: Homeserver,
    bot: Bot,
    pub(crate) ctx: BotContext,
    inbound: mxbot_common::dispatch::Inbound,
    pub(crate) store: PathBuf,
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
pub(crate) async fn geo_bot() -> Geo {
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
    let db = Arc::new(db::open(&store.join("geo.db")).await.unwrap());
    let mut config: Config = toml::from_str(include_str!("../tests/deployed.config.toml")).unwrap();
    config.web = None;
    let zone = mxbot_common::clock::Zone::or_env(config.schedule.timezone).unwrap();
    let ctx = BotContext {
        state: mxbot_common::persist::JsonFile::open(
            store.join("state.json"),
            mxbot_common::persist::IfDamaged::Fail,
        )
        .await
        .unwrap(),
        config: Arc::new(config),
        admin_users: bot.admins().clone(),
        room_id: room(GAME).to_owned(),
        active_game: Arc::new(Mutex::new(None)),
        playing: Arc::new(Mutex::new(())),
        zone,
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
        let mut langs: Vec<_> = self.ctx.state.read(|st| {
            st.user_langs
                .iter()
                .map(|(who, lang)| (who.clone(), lang.clone()))
                .collect()
        });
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
async fn from_the_admins_chat_only_their_commands_count() {
    let geo = geo_bot().await;
    let admin = from(ADMIN_DM, ADMIN);
    geo.deliver(
        ADMIN_DM,
        vec![
            // a flag on the join message and text without `!`: nobody joins, nothing said
            admin
                .reaction(event_id!("$join"), "🇩🇪")
                .event_id(event_id!("$dm-flag"))
                .into_raw_sync(),
            admin
                .text_msg("guess paris")
                .event_id(event_id!("$dm-text"))
                .into_raw_sync(),
            admin
                .text_msg("* !help")
                .edit(
                    event_id!("$dm-text"),
                    RoomMessageEventContentWithoutRelation::text_plain("!help"),
                )
                .event_id(event_id!("$dm-edit"))
                .into_raw_sync(),
            // their commands are answered there
            admin
                .text_msg("!scores")
                .event_id(event_id!("$dm-scores"))
                .into_raw_sync(),
        ],
    )
    .await;
    assert_eq!(geo.joined().await, (vec![], vec![]));
    assert_eq!(
        geo.sent().await,
        [line(
            ADMIN_DM,
            "🤷 No scores yet. No games have been played.",
            "-"
        )]
    );
    let before = geo.server.sent().await.len();
    geo.deliver(
        ADMIN_DM,
        vec![admin
            .text_msg("!admin status")
            .event_id(event_id!("$dm-console"))
            .into_raw_sync()],
    )
    .await;
    let console: Vec<_> = geo.server.sent().await.split_off(before);
    assert_eq!(console.len(), 1);
    assert!(console[0].first_line().starts_with("🤖"), "{console:?}");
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
/// A round started by hand a moment ago holds the game while it picks its images (none is out
/// yet, so no game is "active"): a second start is refused, not run beside it.
#[tokio::test]
async fn a_second_start_before_the_first_round_has_its_images_out_is_refused() {
    let geo = geo_bot().await;
    let first = Arc::clone(&geo.ctx.playing).try_lock_owned().unwrap();
    geo.deliver(
        GAME,
        vec![from(GAME, ADMIN)
            .text_msg("!startgeo")
            .event_id(event_id!("$again"))
            .into_raw_sync()],
    )
    .await;
    assert_eq!(
        geo.sent().await,
        [line(GAME, "⚠️ A game is already in progress!", "m.thread")]
    );
    assert!(
        geo.ctx.round_abort.lock().await.is_none(),
        "no second round"
    );
    drop(first);
}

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

// ── The countdown bar ──────────────────────────────────────────────────────────

/// The edits the bot sent, as (target, first line of the new body, mentions), oldest first.
async fn edits(geo: &Geo) -> Vec<(String, String, serde_json::Value)> {
    geo.server
        .sent()
        .await
        .into_iter()
        .filter(|sent| sent.rel_type() == Some("m.replace"))
        .map(|sent| {
            let body = sent.content["m.new_content"]["body"].as_str().unwrap();
            (
                sent.content["m.relates_to"]["event_id"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
                body.lines().next().unwrap().to_owned(),
                sent.content["m.new_content"]["m.mentions"].clone(),
            )
        })
        .collect()
}

/// The edits of `geo` as they come, with when (since `start`), until there are `n`.
async fn watch_edits(
    geo: &Geo,
    start: tokio::time::Instant,
    n: usize,
) -> Vec<((String, String, serde_json::Value), std::time::Duration)> {
    let mut seen = Vec::new();
    while seen.len() < n {
        for edit in edits(geo).await.into_iter().skip(seen.len()) {
            seen.push((edit, start.elapsed()));
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    seen
}

#[tokio::test]
async fn the_prompt_of_an_open_guess_counts_down_every_twentieth_of_its_time() {
    let geo = geo_bot().await;
    // the prompt as the state file of the running image names it
    let open: state::OpenGuess = serde_json::from_value(serde_json::json!({
        "guess_id": 7,
        "prompt_event_id": "$prompt-before",
        "opened_at": "2026-11-30T12:00:00Z",
    }))
    .unwrap();
    let prompt: OwnedEventId = open.prompt_event_id.parse().unwrap();
    // five minutes to answer, one left; a second is 40 ms here
    let second = std::time::Duration::from_millis(40);
    let start = tokio::time::Instant::now();
    let bar = game::count_down(
        &geo.ctx,
        &geo.bot.client,
        &prompt,
        &[],
        (2, 5),
        false,
        (300, 60),
        second,
    );
    let (all_in, seen) = tokio::join!(bar, watch_edits(&geo, start, 3));
    assert!(!all_in);

    let lines: Vec<&str> = seen.iter().map(|((_, line, _), _)| line.as_str()).collect();
    assert_eq!(
        lines,
        [
            "🌍 Guess 2/5 · ⏳ 45s █░░░░░░░░░",
            "🌍 Guess 2/5 · ⏳ 30s █░░░░░░░░░",
            "🌍 Guess 2/5 · ⏳ 15s ░░░░░░░░░░",
        ]
    );
    for ((target, _, mentions), _) in &seen {
        assert_eq!(target, "$prompt-before");
        assert_eq!(*mentions, serde_json::json!({}), "an edit notifies nobody");
    }
    // every 15 seconds, the time to answer over 20 (at least 15 s)
    for (n, (_, at)) in seen.iter().enumerate() {
        let due = second * (15 * (n as u32 + 1));
        assert!(
            *at >= due && *at < due + second * 3,
            "edit {n} at {at:?}, due {due:?}"
        );
    }
    assert_eq!(edits(&geo).await.len(), 3, "none at 0 s");
}

#[tokio::test]
async fn a_guess_is_taken_while_a_countdown_edit_is_on_its_way_and_ends_the_countdown() {
    use mxbot_common::testing::wiremock::{matchers, Mock, ResponseTemplate};
    let geo = geo_bot().await;
    // the server takes its time with edits
    Mock::given(matchers::method("PUT"))
        .and(matchers::path_regex(r"/send/m\.room\.message/"))
        .and(matchers::body_string_contains("m.replace"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"event_id": "$edit"}))
                .set_delay(std::time::Duration::from_secs(2)),
        )
        .with_priority(1)
        .mount(geo.server.server().server())
        .await;
    *geo.ctx.active_game.lock().await = Some(game::ActiveGame::free_guess(
        event_id!("$prompt").to_owned(),
        std::collections::HashMap::new(),
        48.13,
        11.58,
    ));
    let alice = UserId::parse(ALICE).unwrap();
    let prompt = event_id!("$prompt").to_owned();
    let second = std::time::Duration::from_millis(40);
    let participants = [alice.clone()];
    let bar = game::count_down(
        &geo.ctx,
        &geo.bot.client,
        &prompt,
        &participants,
        (1, 3),
        false,
        (300, 300),
        second,
    );
    let guess = async {
        // the first edit leaves at 15 s (600 ms here) and takes 2 s
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        let asked = tokio::time::Instant::now();
        geo.deliver(
            GAME,
            vec![from(GAME, ALICE)
                .text_msg("!guess 48.1, 11.5")
                .event_id(event_id!("$guess"))
                .into_raw_sync()],
        )
        .await;
        let ag = geo.ctx.active_game.lock().await;
        let taken = ag.as_ref().is_some_and(|g| {
            let game::ActiveGameMode::FreeGuess { guesses, .. } = &g.mode;
            guesses.contains_key(ALICE)
        });
        (taken, asked.elapsed())
    };
    let (all_in, (taken, took)) = tokio::join!(bar, guess);
    assert!(taken, "the guess counts");
    assert!(
        took < std::time::Duration::from_secs(1),
        "not after the edit: {took:?}"
    );
    assert!(all_in);
    let lines: Vec<String> = edits(&geo).await.into_iter().map(|e| e.1).collect();
    assert_eq!(
        lines,
        [
            "🌍 Guess 1/3 · ⏳ 4m 45s █████████░",
            "🌍 Guess 1/3 · ⚡ All guesses in!"
        ]
    );
}

// ── The links message ──────────────────────────────────────────────────────────

/// The web server's state over `geo`'s bot (links at `https://geo.example.org`).
fn web_state(geo: &Geo) -> web::WebState {
    web::WebState {
        store: Arc::clone(&geo.ctx.web_tokens),
        active_game: Arc::clone(&geo.ctx.active_game),
        state: geo.ctx.state.clone(),
        room_id: room(GAME).to_owned(),
        max_guesses: 0,
        public_url: "https://geo.example.org".to_owned(),
        links: web::links(geo.bot.client.clone()),
    }
}

/// `geo` with the open guess 1 of round 1 as the state file of the running image has it:
/// Alice's and Bob's map links posted as `$links-before`, nobody has guessed yet.
async fn open_guess_with_links(geo: &mut Geo) {
    geo.ctx.web_public_url = Some(Arc::new("https://geo.example.org".to_owned()));
    let open: state::OpenGuess = serde_json::from_value(serde_json::json!({
        "guess_id": 7,
        "prompt_event_id": "$prompt-before",
        "opened_at": "2026-11-30T12:00:00Z",
        "web_tokens": {ALICE: "tok-alice", BOB: "tok-bob"},
        "links_event_id": "$links-before",
        "guesses": {},
    }))
    .unwrap();
    let participants = [UserId::parse(ALICE).unwrap(), UserId::parse(BOB).unwrap()];
    assert!(game::restore_web_links(&geo.ctx, 1, 1, &open, &participants).await);
    *geo.ctx.active_game.lock().await = Some(game::ActiveGame::free_guess(
        event_id!("$prompt-before").to_owned(),
        std::collections::HashMap::new(),
        48.13,
        11.58,
    ));
}

/// `who` guessed on the map.
async fn guessed_on_the_map(geo: &Geo, who: &str) {
    let mut ag = geo.ctx.active_game.lock().await;
    assert!(ag.as_mut().unwrap().record_free_guess(
        who.to_owned(),
        game::FreeGuess {
            text: "48.1000,11.5000".to_owned(),
            lat: 48.1,
            lon: 11.5,
            submitted_at: chrono::Utc::now(),
        },
        0,
    ));
}

#[tokio::test]
async fn the_links_of_an_open_guess_from_before_an_update_are_edited_as_the_guesses_come_in() {
    let mut geo = geo_bot().await;
    open_guess_with_links(&mut geo).await;
    let ws = web_state(&geo);
    guessed_on_the_map(&geo, ALICE).await;
    web::update_links_message(&ws, 1, 1).await;
    guessed_on_the_map(&geo, BOB).await;
    web::update_links_message(&ws, 1, 1).await;
    let sent = geo.server.sent().await;
    assert_eq!(sent.len(), 2, "two edits, nothing posted");
    assert_eq!(
        edits(&geo).await,
        [
            (
                "$links-before".to_owned(),
                "✅ alice  ·  🗺️ bob".to_owned(),
                serde_json::json!({})
            ),
            (
                "$links-before".to_owned(),
                "✅ alice  ·  ✅ bob".to_owned(),
                serde_json::json!({})
            ),
        ]
    );
    // Bob's link while he had not guessed
    assert!(sent[0].content["m.new_content"]["formatted_body"]
        .as_str()
        .unwrap()
        .contains(r#"<a href="https://geo.example.org/g/tok-bob">🗺️ bob</a>"#));
    assert_eq!(sent[0].content["m.mentions"], serde_json::json!({}));
}

#[tokio::test]
async fn a_guess_on_the_map_again_that_changes_no_link_edits_nothing() {
    let mut geo = geo_bot().await;
    open_guess_with_links(&mut geo).await;
    let ws = web_state(&geo);
    guessed_on_the_map(&geo, ALICE).await;
    web::update_links_message(&ws, 1, 1).await;
    // Alice moves her pin (more than one guess allowed): the links stay as they are
    guessed_on_the_map(&geo, ALICE).await;
    web::update_links_message(&ws, 1, 1).await;
    assert_eq!(edits(&geo).await.len(), 1);
}

/// The image cache is topped up at the start (a Mapillary image without a confirmed position
/// goes), then an hour on, not before.
#[tokio::test]
async fn the_image_cache_is_topped_up_at_the_start_and_then_every_hour() {
    let geo = geo_bot().await;
    let image = |source: &str| -> crate::sources::GeoImage {
        serde_json::from_value(serde_json::json!({
            "country": "Iceland", "region": "Europe", "city": null,
            "image_url": "/nowhere.jpg", "source": source, "attribution": null,
            "lat": null, "lon": null,
            "extra_image_urls": ["/a.jpg", "/b.jpg", "/c.jpg", "/d.jpg", "/e.jpg", "/f.jpg"],
        }))
        .unwrap()
    };
    let unconfirmed = |ctx: &BotContext| {
        let ctx = ctx.clone();
        async move {
            ctx.state.read(|st| {
                st.cached_guesses
                    .iter()
                    .filter(|img| img.source == "mapillary")
                    .count()
            })
        }
    };
    geo.ctx
        .state
        .change(|st| {
            st.cached_guesses = (0..50).map(|_| image("local")).collect();
            st.cached_guesses.push_back(image("mapillary"));
        })
        .await
        .unwrap();
    let task = tokio::spawn(crate::refill_loop(geo.ctx.clone()));
    for _ in 0..100 {
        if unconfirmed(&geo.ctx).await == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(unconfirmed(&geo.ctx).await, 0, "at the start");
    geo.ctx
        .state
        .change(|st| st.cached_guesses.push_back(image("mapillary")))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    task.abort();
    assert_eq!(unconfirmed(&geo.ctx).await, 1, "not again before an hour");
}

/// A reaction on the join message `$join` as the server has it.
fn join_tap(sender: &str, key: &str, ts: u64) -> serde_json::Value {
    serde_json::json!({
        "type": "m.reaction", "event_id": format!("$tap-{ts}"), "sender": sender,
        "origin_server_ts": ts, "room_id": GAME,
        "content": {"m.relates_to": {"rel_type": "m.annotation", "event_id": "$join", "key": key}},
    })
}

/// Who is in the coming round after the join message was read back, sorted.
async fn read_back(geo: &Geo, already: &[&str]) -> Vec<String> {
    let game = geo.bot.client.get_room(room(GAME)).unwrap();
    let mut participants: HashSet<OwnedUserId> =
        already.iter().map(|u| UserId::parse(*u).unwrap()).collect();
    game::join_reactions_into(&game, &event_id!("$join").to_owned(), &mut participants).await;
    let mut players: Vec<String> = participants.iter().map(ToString::to_string).collect();
    players.sort();
    players
}

#[tokio::test]
async fn the_flags_on_the_join_message_the_bot_missed_join_the_round() {
    use mxbot_common::testing::wiremock::{matchers, Mock, ResponseTemplate};
    let geo = geo_bot().await;
    let own = geo.bot.client.user_id().unwrap().to_string();
    // newest first, in two pages: Bob's 👍 is no flag, the bot's own buttons count for nobody
    Mock::given(matchers::method("GET"))
        .and(matchers::path_regex(r"/relations/"))
        .and(matchers::query_param("from", "page-2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "chunk": [join_tap(CAROL, "🇫🇷", 3_000), join_tap(BOB, "👍", 2_000)],
        })))
        .with_priority(1)
        .mount(geo.server.server().server())
        .await;
    Mock::given(matchers::method("GET"))
        .and(matchers::path_regex(r"/relations/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "chunk": [join_tap(ALICE, "🇩🇪", 5_000), join_tap(&own, "🇬🇧", 4_000)],
            "next_batch": "page-2",
        })))
        .with_priority(2)
        .mount(geo.server.server().server())
        .await;
    assert_eq!(
        read_back(&geo, &["@dave:example.org"]).await,
        [ALICE, CAROL, "@dave:example.org"]
    );
}

#[tokio::test]
async fn the_join_message_not_read_back_leaves_the_round_as_it_was() {
    use mxbot_common::testing::wiremock::{matchers, Mock, ResponseTemplate};
    let geo = geo_bot().await;
    Mock::given(matchers::method("GET"))
        .and(matchers::path_regex(r"/relations/"))
        .respond_with(
            ResponseTemplate::new(403)
                .set_body_json(serde_json::json!({"errcode": "M_FORBIDDEN", "error": "no"})),
        )
        .mount(geo.server.server().server())
        .await;
    assert_eq!(read_back(&geo, &[BOB]).await, [BOB]);
}

#[tokio::test]
async fn the_join_message_read_back_only_in_part_adds_nobody() {
    use mxbot_common::testing::wiremock::{matchers, Mock, ResponseTemplate};
    // page 2 is refused
    let geo = geo_bot().await;
    Mock::given(matchers::method("GET"))
        .and(matchers::path_regex(r"/relations/"))
        .and(matchers::query_param("from", "page-2"))
        .respond_with(
            ResponseTemplate::new(403)
                .set_body_json(serde_json::json!({"errcode": "M_FORBIDDEN", "error": "no"})),
        )
        .with_priority(1)
        .mount(geo.server.server().server())
        .await;
    Mock::given(matchers::method("GET"))
        .and(matchers::path_regex(r"/relations/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "chunk": [join_tap(ALICE, "🇩🇪", 5_000)], "next_batch": "page-2",
        })))
        .with_priority(2)
        .mount(geo.server.server().server())
        .await;
    assert_eq!(read_back(&geo, &[BOB]).await, [BOB]);
}
