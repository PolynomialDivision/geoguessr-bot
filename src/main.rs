// Tests build fixtures by tweaking `Default` values field by field.
#![cfg_attr(test, allow(clippy::field_reassign_with_default))]

use std::{
    collections::HashSet,
    sync::{atomic::AtomicU32, Arc},
    time::Duration,
};
// for the tests (`use super::*`)
#[cfg(test)]
use std::path::PathBuf;

use anyhow::Result;
use mxbot_common::{
    clock::Zone,
    dispatch::{Call, Command, Event, InboundBuilder, Lanes, Reaction, Rooms},
    format::Text,
    matrix_sdk::{
        ruma::{OwnedEventId, OwnedRoomId, OwnedUserId},
        Client,
    },
    persist::{IfDamaged, JsonFile},
    schedule,
    send::{self, SendKey},
    supervise::{supervise, supervise_ticking},
    Bot,
};
use tokio::sync::Mutex;
use tracing::{error, info};

mod avatar;
mod commands;
mod config;
mod countries;
mod db;
mod duels;
mod format;
mod game;
mod geocode;
mod mapimage;
mod outgoing;
mod scheduler;
mod sources;
mod state;
mod web;

#[cfg(test)]
mod inbound_tests;
#[cfg(test)]
mod scheduler_tests;
#[cfg(test)]
mod stored_db_tests;

use config::Config;
use game::ActiveGame;
use state::State;

// ── Join-phase state ──────────────────────────────────────────────────────────

/// Tracks who has opted in to the upcoming game round.
pub struct JoinState {
    /// Event ID of the "who wants to play?" message. None when no join phase is active.
    pub message_event_id: Option<OwnedEventId>,
    /// The emoji the bot reacted with (users who react with this count as opted-in).
    pub join_emoji: String,
    /// Users who have reacted with join_emoji (collected by the reaction handler).
    pub participants: HashSet<OwnedUserId>,
}

impl Default for JoinState {
    fn default() -> Self {
        JoinState {
            message_event_id: None,
            join_emoji: "👍".to_owned(),
            participants: HashSet::new(),
        }
    }
}

// ── Bot context ───────────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct BotContext {
    /// `store/state.json`; a file that does not parse stops the start.
    pub state: JsonFile<State>,
    pub config: Arc<Config>,
    pub admin_users: HashSet<OwnedUserId>,
    pub room_id: OwnedRoomId,
    pub active_game: Arc<Mutex<Option<ActiveGame>>>,
    /// One game at a time: held by the round that plays (from before its images are picked
    /// until its summary), not during a join phase. `active_game` alone did not say it: it is
    /// set only when the first image goes out, so a second `!startgeo` in those seconds, or a
    /// scheduled round whose join phase ended during a game started by hand, ran beside the
    /// first and both wrote the one `active_game`.
    pub playing: Arc<Mutex<()>>,
    /// The zone of the game times and the monthly board: `[schedule] timezone`, else `TZ`, else
    /// Europe/Berlin (`Zone::or_env`).
    pub zone: Zone,
    pub client: Client,
    pub db: Arc<db::Db>,
    /// Tracks participants who have opted in to the upcoming round.
    pub join_state: Arc<Mutex<JoinState>>,
    /// Abort handle for the currently running round task (join phase or active game).
    /// Set when a round is spawned; cleared when it finishes.
    pub round_abort: Arc<Mutex<Option<tokio::task::AbortHandle>>>,
    /// Consecutive Mapillary quality-filter rejections across prefetch sessions.
    /// Persists the anti-starvation streak so it survives between prefetch calls.
    pub prefetch_streak: Arc<AtomicU32>,
    /// Held while the image cache is being filled, so only one fetch runs at a time
    /// (game::prefetch_if_needed waits for it, game::refill_cache skips).
    pub prefetch_lock: Arc<Mutex<()>>,
    /// Per-image-ID thumbnail metrics cache: avoids re-downloading thumbnails
    /// across prefetch sessions.  Stores (sharpness, overlay_penalty).
    /// Evicts oldest 20 % of entries at 1000-entry capacity.
    pub blur_cache: Arc<std::sync::Mutex<crate::sources::mapillary::BlurCache>>,
    /// In-memory per-player guess tokens; populated by play_free_guess, cleared
    /// at round end.  Always present; empty when web serving is disabled.
    pub web_tokens: web::SharedTokenStore,
    /// Public base URL of the web server (e.g. "https://geo.example.com").
    /// None when [web] is absent from config.
    pub web_public_url: Option<Arc<String>>,
    /// Where `!guess` places are looked up (Nominatim's base URL).
    pub nominatim: Arc<str>,
}

impl BotContext {
    /// Effective guesses-per-round: schedule_overrides beats static config.
    /// Per-game overrides (ScheduledOnce) are handled at the call site.
    pub async fn effective_guesses_per_round(&self) -> usize {
        let ov = self
            .state
            .read(|st| st.schedule_overrides.guesses_per_round);
        ov.unwrap_or(self.config.schedule.guesses_per_round) as usize
    }

    /// Effective answer timeout: schedule_overrides beats static config.
    pub async fn effective_answer_timeout(&self) -> u64 {
        let ov = self
            .state
            .read(|st| st.schedule_overrides.answer_timeout_secs);
        ov.unwrap_or(self.config.schedule.answer_timeout_secs)
    }

    /// Effective photos per guess location: schedule_overrides beats static config.
    pub async fn effective_photos_per_location(&self) -> usize {
        let ov = self
            .state
            .read(|st| st.schedule_overrides.photos_per_location);
        ov.unwrap_or(self.config.schedule.photos_per_location)
    }
}

/// Run one `!command`; `None` when there is nothing to say.
async fn command_reply(
    ctx: &BotContext,
    sender: &OwnedUserId,
    name: &str,
    rest: &str,
) -> Option<Text> {
    match commands::handle(ctx, sender, name, rest).await {
        Ok(reply) => reply,
        Err(e) => {
            error!("Command error: {e}");
            None
        }
    }
}

/// The answer to `!guess <query>`: the player is named (and notified), what they typed is
/// shown as it is.
fn guess_answer(
    sender: &mxbot_common::matrix_sdk::ruma::UserId,
    query: &str,
    accepted: Option<bool>,
) -> mxbot_common::format::Message {
    let text = match accepted {
        Some(true) => outgoing::player(Text::new().markup("✅ "), sender)
            .markup(", your guess \"")
            .push(query)
            .markup("\" is in."),
        Some(false) => outgoing::player(Text::new().markup("☝️ "), sender)
            .markup(", you already sent a guess."),
        None => outgoing::player(Text::new().markup("⏳ "), sender)
            .markup(", no guess is open right now."),
    };
    mxbot_common::format::Message::text(text)
}

/// The answer to a `!guess` nobody could place.
fn guess_not_found(
    sender: &mxbot_common::matrix_sdk::ruma::UserId,
    query: &str,
) -> mxbot_common::format::Message {
    let text = outgoing::player(Text::new().markup("❓ "), sender)
        .markup(", I couldn't find \"")
        .push(query)
        .markup("\".\n💡 Try a different name.");
    mxbot_common::format::Message::text(text)
}

#[tokio::main]
async fn main() -> Result<()> {
    mxbot_common::health::check_if_asked();
    mxbot_common::logging::init("geoguessr_bot");

    let mut config: Config =
        mxbot_common::config::load_toml(&mxbot_common::config::config_path_from_args())?;
    if let Some(web) = config.web.as_mut() {
        web.apply_public_url_override(std::env::var(config::PUBLIC_URL_ENV).ok());
        info!("Web public URL: {}", web.public_url);
    }
    let zone = Zone::or_env(config.schedule.timezone)?;
    info!("Game times in {zone}");
    let config = Arc::new(config);

    let store_path = mxbot_common::config::store_path_from_env();
    tokio::fs::create_dir_all(&store_path).await?;

    let db = db::open(&store_path.join("geo.db")).await?;
    let db = Arc::new(db);

    let state: JsonFile<State> =
        JsonFile::open(store_path.join("state.json"), IfDamaged::Fail).await?;
    let now = chrono::Utc::now();
    state
        .change(|st| {
            st.created_at.get_or_insert(now);
        })
        .await?;

    let room_id =
        mxbot_common::rooms::parse_room_id("[schedule] room_id", &config.schedule.room_id)?;

    let bot = Bot::builder("geoguessr-bot", env!("CARGO_PKG_VERSION"))
        .store_path(&store_path)
        .admin_help(
            "!startgeo · !schedulegeo · !cancelgeo · !setschedule · !prefetch · !resetstats",
        )
        .start(&config.matrix, &config.security)
        .await?;
    let client = bot.client.clone();

    let join_state = Arc::new(Mutex::new(JoinState {
        join_emoji: config.schedule.join_emoji.clone(),
        ..Default::default()
    }));

    let web_tokens = web::new_token_store();
    let web_public_url = config.web.as_ref().map(|w| Arc::new(w.public_url.clone()));

    let ctx = BotContext {
        state,
        config: Arc::clone(&config),
        admin_users: bot.admins().clone(),
        room_id: room_id.clone(),
        active_game: Arc::new(Mutex::new(None)),
        playing: Arc::new(Mutex::new(())),
        zone,
        client: client.clone(),
        db,
        join_state,
        round_abort: Arc::new(Mutex::new(None)),
        prefetch_streak: Arc::new(AtomicU32::new(0)),
        prefetch_lock: Arc::new(Mutex::new(())),
        blur_cache: Arc::new(std::sync::Mutex::new(
            crate::sources::mapillary::BlurCache::new(1000),
        )),
        web_tokens: Arc::clone(&web_tokens),
        web_public_url: web_public_url.clone(),
        nominatim: Arc::from(game::NOMINATIM),
    };

    // Spawn the web server if [web] is configured.
    if let Some(ref web_cfg) = config.web {
        let web_state = web::WebState {
            store: Arc::clone(&web_tokens),
            active_game: Arc::clone(&ctx.active_game),
            state: ctx.state.clone(),
            room_id: room_id.clone(),
            max_guesses: config.schedule.max_guesses_per_player,
            public_url: web_cfg.public_url.clone(),
            links: web::links(client.clone()),
        };
        let bind_addr = web_cfg.bind_addr.clone();
        supervise("web server", web::run(bind_addr, web_state));
    }

    inbound(&bot, &ctx).start().await?;

    // ── Initial sync ──────────────────────────────────────────────────────────
    bot.initial_sync().await;
    info!("Initial sync complete");

    supervise("image refill", refill_loop(ctx.clone()));

    // Resume a pending join phase that was interrupted by a restart.
    {
        let pending = ctx.state.read(|st| st.pending_join.clone());
        if let Some(pj) = pending {
            let now_utc = chrono::Utc::now();
            if pj.game_at_utc > now_utc {
                info!(
                    "Resuming pending join phase: game starts at {} UTC",
                    pj.game_at_utc.format("%H:%M")
                );
                // Restore in-memory JoinState so new reactions are still tracked.
                {
                    let mut js = ctx.join_state.lock().await;
                    if let Ok(eid) = pj.event_id.parse() {
                        js.message_event_id = Some(eid);
                    }
                    js.join_emoji = pj.join_emoji.clone();
                    js.participants.clear();
                }
                let ctx2 = ctx.clone();
                let client2 = client.clone();
                let handle = tokio::spawn(async move {
                    game::resume_pending_join(ctx2, client2, pj).await;
                });
                *ctx.round_abort.lock().await = Some(handle.abort_handle());
            } else {
                // Game time already passed: discard the stale pending join.
                info!("Discarding stale pending_join (game_at was in the past)");
                ctx.state
                    .change(|st| {
                        st.pending_join = None;
                    })
                    .await
                    .ok();
            }
        }
    }

    // Resume an active round interrupted by a restart.
    {
        let active = ctx.state.read(|st| st.active_round.clone());
        if let Some(ar) = active {
            info!(
                "Resuming active round {} (guess {}/{})",
                ar.round_id, ar.guess_num, ar.total_guesses
            );
            let ctx2 = ctx.clone();
            let client2 = client.clone();
            let handle = tokio::spawn(async move {
                game::resume_active_round(ctx2, client2, ar).await;
            });
            *ctx.round_abort.lock().await = Some(handle.abort_handle());
        }
    }

    // A round a minute, each a few lock and state-file operations.
    supervise_ticking("game scheduler", Duration::from_secs(5 * 60), |alive| {
        scheduler::run(ctx, client.clone(), alive)
    });

    bot.run().await
}

/// Fill the image cache now and keep it topped up: a restart or a failed fetch is retried
/// within the hour, not at the next round's start.
pub(crate) async fn refill_loop(ctx: BotContext) {
    schedule::Every::new("image refill", game::REFILL_EVERY)
        .run(None, move || {
            let ctx = ctx.clone();
            async move {
                game::refill_cache(&ctx).await;
                schedule::Outcome::Done
            }
        })
        .await
}

/// What the bot receives (the admin console runs in the pipeline): commands and `!guess` in
/// the game room, an admin's commands in their direct chat, and flags on the join message.
fn inbound(bot: &Bot, ctx: &BotContext) -> InboundBuilder {
    let (on_commands, reactions) = (ctx.clone(), ctx.clone());
    bot.inbound()
        .rooms(Rooms::only([ctx.room_id.clone()]))
        // from an admin's direct chat only their commands: a flag there joins nothing
        .console_commands_only()
        // a player's events in order; players do not wait for each other's place lookups
        .lanes(Lanes::by(|event| {
            format!("{} {}", event.room.room_id(), event.sender)
        }))
        .commands(commands::COMMANDS)
        .on_command(move |event: Event, command: Command| {
            let ctx = on_commands.clone();
            async move { on_command(&ctx, &event, &command).await }
        })
        .on_reaction(move |event: Event, reaction: Reaction| {
            let ctx = reactions.clone();
            async move { on_reaction(&ctx, &event, &reaction).await }
        })
}

/// A command of [`commands::COMMANDS`]: a free guess (`!guess <place>`, in the game room), or
/// a reply in the command's thread; an admin's in their direct chat privately.
async fn on_command(ctx: &BotContext, event: &Event, command: &Command) {
    let reply = match &command.call {
        Call::Refused(_) => Some(commands::bot_text(
            "❌ This command requires admin privileges.".to_owned(),
        )),
        Call::Unknown(_) => return,
        Call::Run { spec, rest, .. } if spec.name == "guess" => {
            // Free-guess answer: !guess <location> (fallback for main room)
            if !event.console && !rest.is_empty() {
                free_guess(ctx, event, rest.clone()).await;
            }
            return;
        }
        Call::Run { spec, rest, .. } => command_reply(ctx, &event.sender, spec.name, rest).await,
    };
    let Some(reply) = reply else {
        return;
    };
    if event.console {
        // Admin commands sent privately are answered privately.
        send::post(
            &event.room,
            &mxbot_common::format::Message::text(reply),
            &SendKey::fresh(),
        )
        .await
        .ok();
    } else if let Some(ev) = event.message_event() {
        let content = mxbot_common::format::Message::text(reply).answer_in_thread(&ev);
        send::post(&event.room, &content, &SendKey::fresh())
            .await
            .ok();
    }
}

/// `!guess <query>` in the game room: placed and recorded if a guess was open when it came
/// (also if its time is up while the place is looked up), answered either way.
async fn free_guess(ctx: &BotContext, event: &Event, query: String) {
    let sender = &event.sender;
    let came = chrono::Utc::now();
    let came_for = game::start_placing(&ctx.active_game).await;
    let place = game::geocode(&ctx.nominatim, &query).await;
    let accepted = game::placed(
        &ctx.active_game,
        came_for.as_ref(),
        sender.as_str().to_owned(),
        place.map(|(lat, lon)| game::FreeGuess {
            text: query.clone(),
            lat,
            lon,
            submitted_at: came,
        }),
        ctx.config.schedule.max_guesses_per_player,
    )
    .await;
    let msg = match place {
        Some(_) => {
            if accepted == Some(true) {
                game::persist_guesses(&ctx.state, &ctx.active_game).await;
            }
            guess_answer(sender, &query, accepted)
        }
        None => guess_not_found(sender, &query),
    };
    send::post(&event.room, &msg, &SendKey::fresh()).await.ok();
}

async fn on_reaction(ctx: &BotContext, event: &Event, reaction: &Reaction) {
    // Check if this is a reaction to the join-phase message.
    let is_join_msg = {
        let js = ctx.join_state.lock().await;
        js.message_event_id.as_ref() == Some(&reaction.target)
    };
    if !is_join_msg {
        return;
    }
    // Flag reaction → save language preference AND join the game.
    if let Some(lang) = game::flag_to_lang(&reaction.key) {
        {
            ctx.state
                .change(|st| {
                    st.user_langs
                        .insert(event.sender.as_str().to_owned(), lang.to_owned());
                })
                .await
                .ok();
        }
        ctx.join_state
            .lock()
            .await
            .participants
            .insert(event.sender.clone());
    }
}
