//! Round and image game logic.

use mxbot_common::matrix_sdk;
use mxbot_common::media;
use mxbot_common::{
    format::{Message, Notify, Text},
    live::{Live, View},
    persist::JsonFile,
    pins::{self, PinOutcome, Pins},
    send::{self, SendKey},
};
use std::collections::{HashMap, HashSet, VecDeque};

use matrix_sdk::{
    ruma::{
        events::room::{
            message::{ImageMessageEventContent, MessageType, RoomMessageEventContent},
            ImageInfo, MediaSource,
        },
        OwnedEventId, OwnedUserId, UInt,
    },
    Client, Room,
};
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{error, info, warn};

use crate::{
    countries, outgoing,
    sources::GeoImage,
    state::{ActiveDmParticipant, ActiveRoundState, OpenGuess, PendingJoin, State},
    web::{GuessSession, GuessToken},
    BotContext,
};

/// Metadata about an image that has been uploaded to the Matrix media store (encrypted
/// for an encrypted room).
struct UploadedMedia {
    source: MediaSource,
    mime: mime::Mime,
    w: u32,
    h: u32,
    size: usize,
}

// ── Per-round overrides ───────────────────────────────────────────────────────

/// Optional overrides for a single game round, used by `!schedulegeo`.
pub struct GameOverrides {
    /// Override for how long before game time the join message fires (seconds).
    pub reminder_before_secs: Option<u64>,
    /// Override for how long players have to answer (seconds).
    pub answer_timeout_secs: Option<u64>,
    /// Override for how many guesses (locations) per round.
    pub guesses_per_round: Option<u32>,
}

// ── Free-guess answer ─────────────────────────────────────────────────────────

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FreeGuess {
    pub text: String,
    pub lat: f64,
    pub lon: f64,
    pub submitted_at: chrono::DateTime<chrono::Utc>,
}

// ── Active game state ─────────────────────────────────────────────────────────
//
// The guesses of the open image live here while the countdown runs; every
// accepted submission is also copied to state.json (`persist_guesses`) so a
// restart carries on with them instead of replaying the image.

#[derive(Clone, Debug)]
pub struct ActiveGame {
    pub event_id: OwnedEventId,
    pub mode: ActiveGameMode,
    /// The time is up: a guess that comes now is too late (one that came in time and whose
    /// place is still being looked up counts).
    pub closed: bool,
    /// Room guesses that came while it was open and whose places are being looked up.
    pub placing: usize,
}

#[derive(Clone, Debug)]
pub enum ActiveGameMode {
    FreeGuess {
        guesses: HashMap<String, FreeGuess>,
        actual_lat: f64,
        actual_lon: f64,
    },
}

impl ActiveGame {
    /// The guess open on `event_id`, with the guesses it has so far.
    pub fn free_guess(
        event_id: OwnedEventId,
        guesses: HashMap<String, FreeGuess>,
        actual_lat: f64,
        actual_lon: f64,
    ) -> Self {
        Self {
            event_id,
            mode: ActiveGameMode::FreeGuess {
                guesses,
                actual_lat,
                actual_lon,
            },
            closed: false,
            placing: 0,
        }
    }

    /// Record a guess for `user_id`.  Returns `true` if accepted, `false` if
    /// the player has already guessed and `max_guesses` > 0.
    pub fn record_free_guess(
        &mut self,
        user_id: String,
        guess: FreeGuess,
        max_guesses: u32,
    ) -> bool {
        let ActiveGameMode::FreeGuess {
            ref mut guesses, ..
        } = self.mode;
        if max_guesses > 0 && guesses.contains_key(&user_id) {
            return false;
        }
        guesses.insert(user_id, guess);
        true
    }
}

/// Copies the guesses of the open image into the state file so a restart keeps
/// them. Called after every accepted submission (the room command and the web
/// form); nothing to do while no guess is open.
pub async fn persist_guesses(
    state: &JsonFile<State>,
    active_game: &Arc<Mutex<Option<ActiveGame>>>,
) {
    let guesses = {
        let ag = active_game.lock().await;
        match ag.as_ref() {
            Some(ActiveGame {
                mode: ActiveGameMode::FreeGuess { guesses, .. },
                ..
            }) => guesses.clone(),
            None => return,
        }
    };
    let saved = state
        .change(|st| {
            if let Some(open) = st.active_round.as_mut().and_then(|ar| ar.open.as_mut()) {
                open.guesses = guesses;
            }
        })
        .await;
    if let Err(e) = saved {
        warn!("GeoGuessr: could not save the guesses to the state file: {e}");
    }
}

/// Seconds of the answer window left at `now` for a guess opened at `opened_at`.
fn time_left(
    opened_at: chrono::DateTime<chrono::Utc>,
    timeout_secs: u64,
    now: chrono::DateTime<chrono::Utc>,
) -> u64 {
    let elapsed = now.signed_duration_since(opened_at).num_seconds().max(0) as u64;
    timeout_secs.saturating_sub(elapsed)
}

/// The position to score against: the photo's own, else the country's centre.
fn actual_position(img: &GeoImage) -> (f64, f64) {
    match (img.lat, img.lon) {
        (Some(lat), Some(lon)) => (lat, lon),
        _ => countries::COUNTRIES
            .iter()
            .find(|c| c.name == img.country)
            .map(|c| (c.lat, c.lon))
            .unwrap_or((0.0, 0.0)),
    }
}

/// True when every participant of the open image has sent a guess (never for a
/// round without a roster: walk-ins cannot end the countdown early).
async fn all_submitted(ctx: &BotContext, participants: &[OwnedUserId]) -> bool {
    if participants.is_empty() {
        return false;
    }
    let ag = ctx.active_game.lock().await;
    match ag.as_ref() {
        Some(ActiveGame {
            mode: ActiveGameMode::FreeGuess { guesses, .. },
            ..
        }) => participants
            .iter()
            .all(|uid| guesses.contains_key(uid.as_str())),
        None => false,
    }
}

/// What `open_free_guess` leaves behind for `run_free_guess`.
struct OpenedGuess {
    guess_id: i64,
    actual_lat: f64,
    actual_lon: f64,
    /// The countdown message; edited with the time bar.
    prompt_event_id: OwnedEventId,
    /// Personal map links were posted (the prompt carries no `!guess` hint then).
    web_links: bool,
    /// The whole answer window; the time bar is scaled to it.
    total_secs: u64,
    /// The part of the window still to come (less than `total_secs` after a restart).
    remaining_secs: u64,
}

// ── Round entry point ─────────────────────────────────────────────────────────

/// The game is one round's at a time ([`BotContext::playing`]).
pub type Playing = tokio::sync::OwnedMutexGuard<()>;

/// The game for this round: at once when no other plays; a round whose join phase ended
/// during a game started by hand waits for that game's end instead of playing beside it.
async fn playing(ctx: &BotContext) -> Playing {
    if let Ok(playing) = Arc::clone(&ctx.playing).try_lock_owned() {
        return playing;
    }
    info!("GeoGuessr: another game is still running, this round starts after it");
    Arc::clone(&ctx.playing).lock_owned().await
}

/// A round: its join phase (a scheduled one), then the game. `playing`: the game is the
/// round's already (`!startgeo` took it before it answered).
pub async fn start_round(
    ctx: BotContext,
    client: Client,
    manual: bool,
    slot: Option<String>,
    overrides: Option<GameOverrides>,
    playing: Option<Playing>,
) -> anyhow::Result<()> {
    let room = match client.get_room(&ctx.room_id) {
        Some(r) => r,
        None => {
            warn!("GeoGuessr: room {} not joined", ctx.room_id);
            return Ok(());
        }
    };

    let n = overrides
        .as_ref()
        .and_then(|o| o.guesses_per_round)
        .map(|v| v as usize)
        .unwrap_or(ctx.effective_guesses_per_round().await);
    let triggered_by = if manual { "manual" } else { "scheduler" };

    // Apply per-round overrides (from !schedulegeo).
    let reminder_before_secs_cfg = overrides
        .as_ref()
        .and_then(|o| o.reminder_before_secs)
        .unwrap_or(ctx.config.schedule.reminder_before_secs);
    // the round's own, else what `!setschedule timeout=` set, else the config
    let answer_timeout_secs_cfg = match overrides.as_ref().and_then(|o| o.answer_timeout_secs) {
        Some(secs) => secs,
        None => ctx.effective_answer_timeout().await,
    };

    // ── Join phase (scheduled only) ───────────────────────────────────────────
    // When reminder_before_secs > 0, post a "who wants to play?" message,
    // react to it, and wait for participants.
    let participants: Vec<OwnedUserId> = if !manual && reminder_before_secs_cfg > 0 {
        let reminder_secs = reminder_before_secs_cfg;
        let emoji = ctx.config.schedule.join_emoji.clone();

        // Post the join-prompt message.
        let flags_str = JOIN_REACTION_FLAGS.join(" ");
        let join_msg = format!(
            "🌍 GeoGuessr starts in {}! @room\n\
                 👇 React with your flag to join.\n\
                 🌐 It also sets your map language:\n\
                 {}\n\
                 ⚔️ Closest guess wins the duel.\n\
                 😴 Joined but no guess loses it.",
            format_duration(reminder_secs),
            flags_str,
        );
        let join_content = outgoing::markup(&join_msg).mention_room();
        let join_event = send::post(&room, &join_content, &SendKey::fresh()).await?;
        let join_event_id = join_event.clone();
        set_pinned(&room, &join_event_id).await;

        // Bot primes the flag reactions so clients show them as tappable buttons.
        let buttons = SendKey::new("geoguessr:join", &join_event_id);
        mxbot_common::reaction::buttons(&room, &join_event_id, JOIN_REACTION_FLAGS, &buttons).await;

        // Register the join event so the reaction handler populates participants.
        {
            let mut js = ctx.join_state.lock().await;
            js.message_event_id = Some(join_event_id.clone());
            js.join_emoji = emoji.clone();
            js.participants.clear();
        }

        // Persist the join phase so a restart can resume it.
        {
            let game_at_utc = chrono::Utc::now() + chrono::Duration::seconds(reminder_secs as i64);
            ctx.state
                .change(|st| {
                    st.pending_join = Some(PendingJoin {
                        event_id: join_event_id.to_string(),
                        join_emoji: emoji.clone(),
                        slot: slot.clone(),
                        game_at_utc,
                        answer_timeout_secs: answer_timeout_secs_cfg,
                    });
                })
                .await
                .ok();
        }

        // Wait for the join window.
        tokio::time::sleep(tokio::time::Duration::from_secs(reminder_secs)).await;

        // Collect participants from in-memory tracking …
        let mut participants: HashSet<OwnedUserId> = {
            let mut js = ctx.join_state.lock().await;
            js.message_event_id = None;
            std::mem::take(&mut js.participants)
        };

        // … and also reconcile with the server in case we missed any reactions.
        join_reactions_into(&room, &join_event_id, &mut participants).await;

        // Clear pending_join: join window is over.
        {
            ctx.state
                .change(|st| {
                    st.pending_join = None;
                })
                .await
                .ok();
        }

        if participants.is_empty() {
            send::post(
                &room,
                &outgoing::markup("😴 Nobody joined · skipping."),
                &SendKey::fresh(),
            )
            .await
            .ok();
            // Mark slot as done so we don't retry.
            if let Some(slot) = slot {
                let today = chrono::Utc::now()
                    .with_timezone(&ctx.zone.tz())
                    .date_naive();
                ctx.state
                    .change(|st| {
                        st.mark_slot_played(&slot, today);
                    })
                    .await
                    .ok();
            }
            return Ok(());
        }

        let mut sorted: Vec<OwnedUserId> = participants.into_iter().collect();
        sorted.sort();

        let participant_list: Vec<String> = sorted.iter().map(|u| u.to_string()).collect();
        let participant_ids: Vec<OwnedUserId> = sorted.clone();
        let n = sorted.len();
        send::post(
            &room,
            &outgoing::with_players(
                outgoing::markup(format!(
                    "🌍 GeoGuessr starting now!\n👥 {} player{}: {}",
                    n,
                    if n == 1 { "" } else { "s" },
                    participant_list.join(", "),
                )),
                participant_ids,
            ),
            &SendKey::fresh(),
        )
        .await
        .ok();

        sorted
    } else {
        Vec::new()
    };

    // ── One game at a time ────────────────────────────────────────────────────
    let _playing = match playing {
        Some(playing) => playing,
        None => self::playing(&ctx).await,
    };

    // ── Pre-fetch + pop images upfront ────────────────────────────────────────
    prefetch_if_needed(&ctx, n).await;

    let round_id = ctx
        .db
        .start_round(ctx.room_id.as_str(), n as u32, triggered_by)
        .await?;

    info!("GeoGuessr round {round_id} started ({n} images, triggered_by={triggered_by})");

    // Pop images from the cache with a final dedup gate.
    //
    // We re-read played coords here rather than relying solely on the eviction
    // pass inside prefetch_if_needed, because a concurrent background refill
    // (spawned at the end of the *previous* round) may have added a stale entry
    // between that eviction and this pop.
    let pop_db_coords = ctx.db.recent_played_coords().await.unwrap_or_default();
    let n_photos = ctx.effective_photos_per_location().await;
    let mut image_queue: VecDeque<GeoImage> = ctx
        .state
        .change(|st| {
            let mut q = VecDeque::new();
            let limit = st.cached_guesses.len();
            let mut checked = 0;
            while q.len() < n && checked < limit {
                let img = st.cached_guesses.pop_front().expect("bounded by limit");
                checked += 1;
                let far_enough = img
                    .lat
                    .zip(img.lon)
                    .map(|(la, lo)| {
                        crate::sources::min_dist_to_existing(la, lo, &pop_db_coords)
                            >= crate::sources::MIN_DISTANCE_KM
                    })
                    .unwrap_or(true); // no coords → can't check, accept
                let enough_photos = img.extra_image_urls.len() + 1 >= n_photos;
                if !far_enough {
                    warn!(
                        "GeoGuessr: pop-time dedup: discarded {} (too close to a played location)",
                        img.country
                    );
                } else if !enough_photos {
                    warn!(
                        "GeoGuessr: pop-time dedup: discarded {} ({} photo(s) cached, {} required)",
                        img.country,
                        img.extra_image_urls.len() + 1,
                        n_photos,
                    );
                } else {
                    q.push_back(img);
                }
            }
            if q.len() < n {
                warn!(
                    "GeoGuessr: round will use {} image(s) instead of {n} after pop-time dedup",
                    q.len()
                );
            }
            q
        })
        .await
        .unwrap_or_else(|not_saved| not_saved.value);

    if image_queue.is_empty() && n > 0 {
        abort_round_no_images(&ctx, &client, round_id, n).await;
        return Ok(());
    }

    let mut round_scores_free: HashMap<String, i64> = HashMap::new();

    // Number by what is actually played: dedup may leave fewer images than
    // requested, and "Guess 3/3" for the first image confuses everyone.
    let n_images = image_queue.len();
    let mut first_guess = true;
    while let Some(img) = image_queue.pop_front() {
        let guess_num = (n_images - image_queue.len()) as u32; // 1-based after pop

        // Save active round state so a restart can resume.
        {
            ctx.state
                .change(|st| {
                    let dm_state = participants
                        .iter()
                        .map(|uid| {
                            (
                                uid.to_string(),
                                ActiveDmParticipant {
                                    dm_room_id: String::new(),
                                    prompt_event_id: None,
                                    answer_acked: false,
                                },
                            )
                        })
                        .collect();
                    st.active_round = Some(ActiveRoundState {
                        round_id,
                        guess_num,
                        total_guesses: n_images as u32,
                        current_image: img.clone(),
                        remaining_images: image_queue.clone(),
                        guess_started_at: chrono::Utc::now(),
                        answer_timeout_secs: answer_timeout_secs_cfg,
                        dm_participants: dm_state,
                        round_scores: round_scores_free.clone(),
                        open: None,
                        scored: false,
                    });
                })
                .await
                .ok();
        }

        if !first_guess {
            tokio::time::sleep(tokio::time::Duration::from_secs(
                ctx.config.schedule.inter_guess_secs,
            ))
            .await;
        }
        first_guess = false;

        // A guess that fails (a message the homeserver did not take, the database) does not
        // end the round, as in a resumed one: ending here left it open, with no summary, the
        // points of its other guesses not kept, and resumed at the next start.
        if let Err(e) = play_free_guess(
            &ctx,
            &client,
            &room,
            round_id,
            guess_num,
            n_images as u32,
            &img,
            &mut round_scores_free,
            &participants,
            answer_timeout_secs_cfg,
        )
        .await
        {
            error!("GeoGuessr round {round_id}: guess {guess_num}/{n_images} failed: {e:#}");
        }
    }

    // ── Finalise round ────────────────────────────────────────────────────────
    if let Err(e) = ctx.db.finish_round(round_id).await {
        error!("GeoGuessr round {round_id}: could not be closed in the database: {e:#}");
    }
    if let Err(e) = ctx
        .db
        .upsert_round_scores_free_guess(round_id, &round_scores_free)
        .await
    {
        error!("GeoGuessr round {round_id}: its scores could not be kept: {e:#}");
    }

    // Background refill: placed here so all DB writes for this round (including
    // every start_guess call) are committed before recent_played_coords() is read
    // inside the next prefetch_if_needed.  Previously this was spawned right after
    // the pop, which created a window where the refill snapshot was missing the
    // current round's locations.
    {
        let ctx2 = ctx.clone();
        tokio::spawn(async move {
            refill_cache(&ctx2).await;
        });
    }

    if let Some(slot) = slot {
        let today = chrono::Utc::now()
            .with_timezone(&ctx.zone.tz())
            .date_naive();
        ctx.state
            .change(|st| {
                st.mark_slot_played(&slot, today);
            })
            .await
            .ok();
    }

    post_round_summary_free_guess(&ctx, &client, &room, round_id, n_images, &round_scores_free)
        .await;

    {
        ctx.state
            .change(|st| {
                st.active_round = None;
            })
            .await
            .ok();
    }

    Ok(())
}

/// Abort a round that has zero usable images: every cached candidate was
/// either too close to a previously-played location or was discarded by the
/// photos-per-location dedup gate (see the "pop-time dedup" warnings logged
/// just before this is called). Posts a message distinct from "nobody
/// played" so it's clear this was a supply-side failure, not a
/// participation outcome, and finishes/clears round state so it doesn't
/// linger as active.
async fn abort_round_no_images(ctx: &BotContext, client: &Client, round_id: i64, requested: usize) {
    error!(
        "GeoGuessr round {round_id}: aborting, 0 of {requested} requested image(s) available \
         after quality/dedup filtering; see preceding 'pop-time dedup' warnings for the reason(s)"
    );
    if let Some(r) = client.get_room(&ctx.room_id) {
        send::post(
            &r,
            &outgoing::markup(
                "⚠️ Round aborted · no location with enough valid images was available. \
             An admin may need to run !prefetch or check the image source config.",
            ),
            &SendKey::fresh(),
        )
        .await
        .ok();
    }
    ctx.db.finish_round(round_id).await.ok();
    {
        ctx.state
            .change(|st| {
                st.active_round = None;
            })
            .await
            .ok();
    }
    // Start on the next round's locations now, not at its start.
    let ctx2 = ctx.clone();
    tokio::spawn(async move {
        refill_cache(&ctx2).await;
    });
}

/// Abort a single guess because its image could not be delivered to Matrix
/// (fetch, upload, or send failure). Posts a chat message distinct from a
/// normal timeout/reveal, and closes out the DB guess row so it isn't left
/// dangling in a "started" state. Called before the countdown timer, active
/// game registration, or DB event-id linkage happen, so no player-facing
/// state ever treats this guess as playable.
async fn abort_guess_no_image(
    ctx: &BotContext,
    room: &Room,
    guess_id: i64,
    guess_num: u32,
    n_total: u32,
) {
    send::post(
        room,
        &outgoing::markup(format!(
            "⚠️ Guess {guess_num}/{n_total} skipped.\n📸 I couldn't send the image (see the logs).",
        )),
        &SendKey::fresh(),
    )
    .await
    .ok();
    ctx.db.finish_guess(guess_id, 0, 0).await.ok();
}

// ── Single image: free guess ─────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn play_free_guess(
    ctx: &BotContext,
    client: &Client,
    room: &Room,
    round_id: i64,
    guess_num: u32,
    n_total: u32,
    img: &GeoImage,
    round_scores: &mut HashMap<String, i64>,
    participants: &[OwnedUserId],
    answer_timeout_secs: u64,
) -> anyhow::Result<()> {
    let Some(opened) = open_free_guess(
        ctx,
        room,
        round_id,
        guess_num,
        n_total,
        img,
        participants,
        answer_timeout_secs,
    )
    .await?
    else {
        return Ok(());
    };
    run_free_guess(
        ctx,
        client,
        room,
        round_id,
        guess_num,
        n_total,
        img,
        round_scores,
        participants,
        opened,
    )
    .await
}

/// Uploads and posts the images, the personal map links and the countdown prompt,
/// and records the open guess in the state file. `None` when the guess was aborted
/// (no image could be posted).
#[allow(clippy::too_many_arguments)]
async fn open_free_guess(
    ctx: &BotContext,
    room: &Room,
    round_id: i64,
    guess_num: u32,
    n_total: u32,
    img: &GeoImage,
    participants: &[OwnedUserId],
    answer_timeout_secs: u64,
) -> anyhow::Result<Option<OpenedGuess>> {
    let (actual_lat, actual_lon) = actual_position(img);

    let guess_id = match ctx.db.find_guess_id(round_id, guess_num).await {
        Some(id) => id,
        None => {
            ctx.db
                .start_guess(
                    round_id,
                    guess_num,
                    &img.country,
                    &img.region,
                    img.city.as_deref(),
                    &img.source,
                    img.attribution.as_deref(),
                    &[],
                    0,
                    answer_timeout_secs,
                    Some(actual_lat),
                    Some(actual_lon),
                )
                .await?
        }
    };

    info!(
        "GeoGuessr guess {guess_num}/{n_total}: selected {} ({}, source={}, lat={:?}, lon={:?}), \
         fetching/uploading image",
        img.city.as_deref().unwrap_or(&img.country),
        img.country,
        img.source,
        img.lat,
        img.lon,
    );

    // Upload all images once, for the main room.
    let all_images = match upload_all_images(room, img).await {
        Ok(v) => v,
        Err(e) => {
            error!(
                "GeoGuessr guess {guess_num}/{n_total}: failed to fetch/upload image for {} \
                 (source={}, url={}): {e}",
                img.country, img.source, img.image_url,
            );
            abort_guess_no_image(ctx, room, guess_id, guess_num, n_total).await;
            return Ok(None);
        }
    };

    info!(
        "GeoGuessr guess {guess_num}/{n_total}: uploaded {} image(s) to Matrix media store for {}",
        all_images.len(),
        img.country,
    );

    let n_imgs = all_images.len();

    // Post all images to the main room. The primary (reference) image must
    // be sent successfully before the round is allowed to become playable:
    // if it fails, abort the guess instead of starting a timer nobody can
    // see an image for. Extra context images are best-effort.
    for (i, media) in all_images.iter().enumerate() {
        let label = if i == 0 {
            if n_imgs == 1 {
                "📍 Reference location".to_owned()
            } else {
                format!("📍 Reference location (1/{n_imgs})")
            }
        } else {
            format!("📍 Context image ({}/{})", i + 1, n_imgs)
        };
        let send_result = send::post(
            room,
            &Message::content(image_content_with_info(
                label,
                media.source.clone(),
                &media.mime,
                media.w,
                media.h,
                media.size,
            )),
            &SendKey::fresh(),
        )
        .await;
        match send_result {
            Ok(ev) => info!(
                "GeoGuessr guess {guess_num}/{n_total}: sent image {}/{n_imgs} to room \
                 (event_id={})",
                i + 1,
                ev,
            ),
            Err(e) if i == 0 => {
                error!(
                    "GeoGuessr guess {guess_num}/{n_total}: failed to send reference image \
                     event to room: {e}"
                );
                abort_guess_no_image(ctx, room, guess_id, guess_num, n_total).await;
                return Ok(None);
            }
            Err(e) => warn!(
                "GeoGuessr guess {guess_num}/{n_total}: failed to send context image {}/{n_imgs}: {e}",
                i + 1,
            ),
        }
    }

    let total_secs = answer_timeout_secs;
    let timeout_str = format_duration(total_secs);

    // Generate per-player web tokens and post the initial links message.
    let mut links_event_id: Option<OwnedEventId> = None;
    let web_token_map: HashMap<OwnedUserId, String> = if !participants.is_empty() {
        if let Some(ref public_url) = ctx.web_public_url {
            let mut tmap: HashMap<OwnedUserId, String> = HashMap::new();
            {
                let mut store = ctx.web_tokens.lock().await;
                for uid in participants {
                    let lang = ctx
                        .state
                        .read(|st| st.user_langs.get(uid.as_str()).cloned())
                        .unwrap_or_else(|| "en".to_owned());
                    let token = crate::web::generate_token();
                    store.tokens.insert(
                        token.clone(),
                        crate::web::GuessToken {
                            user_id: uid.clone(),
                            round_id,
                            guess_num,
                            lang,
                        },
                    );
                    tmap.insert(uid.clone(), token);
                }

                let links_line = participants
                    .iter()
                    .map(|uid| {
                        let tok = &tmap[uid];
                        format!("[🗺️ {}]({}/g/{})", uid.localpart(), public_url, tok)
                    })
                    .collect::<Vec<_>>()
                    .join("  ·  ");

                if let Ok(ev) =
                    send::post(room, &outgoing::markup(&links_line), &SendKey::fresh()).await
                {
                    set_pinned(room, &ev).await;
                    links_event_id = Some(ev.clone());
                    store.sessions.insert(
                        (round_id, guess_num),
                        crate::web::GuessSession {
                            links_event_id: ev.clone(),
                            participants: participants.to_vec(),
                        },
                    );
                }
            }
            tmap
        } else {
            // No web server configured: post a geo-picker browsing link per participant
            // so they can see the map in their own language and use !guess to submit.
            let langs = ctx.state.read(|st| st.user_langs.clone());
            let line = participants
                .iter()
                .map(|uid| {
                    let lang = langs
                        .get(uid.as_str())
                        .cloned()
                        .unwrap_or_else(|| "en".to_owned());
                    format!(
                        "[🗺️ {}](https://polynomialdivision.github.io/geo-picker/?lang={})",
                        uid.localpart(),
                        lang
                    )
                })
                .collect::<Vec<_>>()
                .join("  ·  ");
            send::post(room, &outgoing::markup(&line), &SendKey::fresh())
                .await
                .ok();
            HashMap::new()
        }
    } else {
        HashMap::new()
    };

    // Countdown message: web mode shows just the timer (links message handles the rest),
    // otherwise show the !guess hint.
    let q_event = if !web_token_map.is_empty() {
        send::post(
            room,
            &outgoing::markup(format!("🌍 Guess {guess_num}/{n_total} · ⏳ {timeout_str}",)),
            &SendKey::fresh(),
        )
        .await?
    } else {
        send::post(
            room,
            &outgoing::markup(format!(
                "🌍 Guess {guess_num}/{n_total} · ⏳ {timeout_str}\n\
             📍 Where is this?\n💬 Type **!guess** with a city, a country or lat,lon",
            )),
            &SendKey::fresh(),
        )
        .await?
    };
    let q_event_id = q_event.clone();
    let opened_at = chrono::Utc::now();

    ctx.db
        .set_guess_event_id(guess_id, q_event_id.as_str())
        .await
        .ok();

    // The open guess goes to the state file before any submission can arrive:
    // a restart from here on carries on with this prompt, these links and the
    // guesses received (resume_free_guess) instead of posting the image again.
    if let Err(e) = ctx
        .state
        .change(|st| {
            if let Some(ar) = st.active_round.as_mut() {
                ar.open = Some(OpenGuess {
                    guess_id,
                    prompt_event_id: q_event_id.to_string(),
                    opened_at,
                    web_tokens: web_token_map
                        .iter()
                        .map(|(uid, tok)| (uid.to_string(), tok.clone()))
                        .collect(),
                    links_event_id: links_event_id.map(|e| e.to_string()),
                    guesses: HashMap::new(),
                });
                ar.scored = false;
            }
        })
        .await
    {
        warn!("GeoGuessr guess {guess_num}/{n_total}: could not save the open guess: {e}");
    }

    // Register active game.
    {
        let mut ag = ctx.active_game.lock().await;
        *ag = Some(ActiveGame::free_guess(
            q_event_id.clone(),
            HashMap::new(),
            actual_lat,
            actual_lon,
        ));
    }

    Ok(Some(OpenedGuess {
        guess_id,
        actual_lat,
        actual_lon,
        prompt_event_id: q_event_id,
        web_links: !web_token_map.is_empty(),
        total_secs,
        remaining_secs: total_secs,
    }))
}

/// Carries on with the guess that was open when the bot stopped: the guesses
/// received so far, the links posted and the time that is left. A guess that was
/// already scored is skipped; one whose prompt never made it to the room is played
/// from the start.
async fn resume_free_guess(
    ctx: &BotContext,
    client: &Client,
    room: &Room,
    ar: &ActiveRoundState,
    round_scores: &mut HashMap<String, i64>,
    participants: &[OwnedUserId],
) -> anyhow::Result<()> {
    if ar.scored {
        info!(
            "GeoGuessr guess {}/{}: scored before the restart, moving on",
            ar.guess_num, ar.total_guesses
        );
        return Ok(());
    }

    let open = ar
        .open
        .as_ref()
        .and_then(|o| match o.prompt_event_id.parse::<OwnedEventId>() {
            Ok(eid) => Some((o, eid)),
            Err(e) => {
                warn!(
                    "resume_free_guess: bad prompt event id {:?}: {e}",
                    o.prompt_event_id
                );
                None
            }
        });
    let Some((open, prompt_event_id)) = open else {
        send::post(
            room,
            &outgoing::markup(format!(
                "⚠️ I restarted mid-round.\n🔁 Replaying guess {}/{} with a fresh {} timer.",
                ar.guess_num,
                ar.total_guesses,
                format_duration(ar.answer_timeout_secs),
            )),
            &SendKey::fresh(),
        )
        .await
        .ok();
        return play_free_guess(
            ctx,
            client,
            room,
            ar.round_id,
            ar.guess_num,
            ar.total_guesses,
            &ar.current_image,
            round_scores,
            participants,
            ar.answer_timeout_secs,
        )
        .await;
    };

    let (actual_lat, actual_lon) = actual_position(&ar.current_image);
    let remaining = time_left(open.opened_at, ar.answer_timeout_secs, chrono::Utc::now());

    // The guesses received before the restart.
    {
        let mut ag = ctx.active_game.lock().await;
        *ag = Some(ActiveGame::free_guess(
            prompt_event_id.clone(),
            open.guesses.clone(),
            actual_lat,
            actual_lon,
        ));
    }
    let web_links = restore_web_links(ctx, ar.round_id, ar.guess_num, open, participants).await;

    let kept = open.guesses.len();
    let note = if remaining > 0 {
        format!(
            "⚠️ I restarted. Guess {}/{} goes on: {kept} guess(es) kept, ⏳ {} left.",
            ar.guess_num,
            ar.total_guesses,
            format_duration(remaining),
        )
    } else {
        format!(
            "⚠️ I restarted after the time for guess {}/{} was over: closing it with the {kept} guess(es) received.",
            ar.guess_num, ar.total_guesses,
        )
    };
    send::post(room, &outgoing::markup(&note), &SendKey::fresh())
        .await
        .ok();
    info!(
        "GeoGuessr guess {}/{}: resumed with {kept} guess(es), {remaining}s left",
        ar.guess_num, ar.total_guesses
    );

    run_free_guess(
        ctx,
        client,
        room,
        ar.round_id,
        ar.guess_num,
        ar.total_guesses,
        &ar.current_image,
        round_scores,
        participants,
        OpenedGuess {
            guess_id: open.guess_id,
            actual_lat,
            actual_lon,
            prompt_event_id,
            web_links,
            total_secs: ar.answer_timeout_secs,
            remaining_secs: remaining,
        },
    )
    .await
}

/// Puts the personal map links of the open guess back into the token store, so the
/// links posted before the restart keep working. False when there are none (no web
/// server, or the guess had no roster).
pub(crate) async fn restore_web_links(
    ctx: &BotContext,
    round_id: i64,
    guess_num: u32,
    open: &OpenGuess,
    participants: &[OwnedUserId],
) -> bool {
    if ctx.web_public_url.is_none() || open.web_tokens.is_empty() {
        return false;
    }
    let langs = ctx.state.read(|st| st.user_langs.clone());
    let mut store = ctx.web_tokens.lock().await;
    for (uid, token) in &open.web_tokens {
        let Ok(user_id) = uid.parse::<OwnedUserId>() else {
            continue;
        };
        let lang = langs.get(uid).cloned().unwrap_or_else(|| "en".to_owned());
        store.tokens.insert(
            token.clone(),
            GuessToken {
                user_id,
                round_id,
                guess_num,
                lang,
            },
        );
    }
    if let Some(eid) = open.links_event_id.as_deref().and_then(|e| e.parse().ok()) {
        store.sessions.insert(
            (round_id, guess_num),
            GuessSession {
                links_event_id: eid,
                participants: participants.to_vec(),
            },
        );
    }
    true
}

/// How long closing a guess waits for the room guesses that came in time and whose places
/// are still being looked up (a lookup gives up after 20 s).
const PLACING_GRACE: std::time::Duration = std::time::Duration::from_secs(25);

/// A room guess came (`!guess`): the open guess it counts for, held open for it until
/// [`placed`]; `None` if no guess is open or its time is up.
pub async fn start_placing(active_game: &Mutex<Option<ActiveGame>>) -> Option<OwnedEventId> {
    let mut ag = active_game.lock().await;
    let game = ag.as_mut().filter(|g| !g.closed)?;
    game.placing += 1;
    Some(game.event_id.clone())
}

/// The place of a room guess that came for `came_for` ([`start_placing`]) is looked up
/// (`guess`: `None` if not found): recorded on that guess, even if its time is up meanwhile.
/// `None`: no guess was open when it came, or that one was ended.
pub async fn placed(
    active_game: &Mutex<Option<ActiveGame>>,
    came_for: Option<&OwnedEventId>,
    user_id: String,
    guess: Option<FreeGuess>,
    max_guesses: u32,
) -> Option<bool> {
    let came_for = came_for?;
    let mut ag = active_game.lock().await;
    let game = ag.as_mut().filter(|g| &g.event_id == came_for)?;
    game.placing = game.placing.saturating_sub(1);
    Some(game.record_free_guess(user_id, guess?, max_guesses))
}

/// The time of the open guess is up: no guess is taken any more, the ones that came in time
/// are placed (waiting [`PLACING_GRACE`] at most), and its guesses come back.
pub async fn close_guesses(ctx: &BotContext) -> HashMap<String, FreeGuess> {
    let until = tokio::time::Instant::now() + PLACING_GRACE;
    loop {
        {
            let mut ag = ctx.active_game.lock().await;
            match ag.as_mut() {
                Some(game) if game.placing > 0 && tokio::time::Instant::now() < until => {
                    game.closed = true;
                }
                _ => {
                    return match ag.take().map(|g| g.mode) {
                        Some(ActiveGameMode::FreeGuess { guesses, .. }) => guesses,
                        _ => HashMap::new(),
                    }
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// A second of a countdown (shorter in tests).
const ONE_SECOND: tokio::time::Duration = tokio::time::Duration::from_secs(1);

/// The countdown of guess `of` = (guess, guesses) in the main room: its prompt `q_event_id`
/// edited with a time bar every twentieth of the answer time (15 s to 15 min), from `secs` =
/// (total, remaining) down, until every participant has guessed (then "All guesses in!"),
/// through [`Live`].
/// DMs are not updated (avoids spamming participants). Whether every participant has guessed.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn count_down(
    ctx: &BotContext,
    client: &Client,
    q_event_id: &OwnedEventId,
    participants: &[OwnedUserId],
    (guess_num, n_total): (u32, u32),
    web_links: bool,
    (total_secs, remaining_secs): (u64, u64),
    second: tokio::time::Duration,
) -> bool {
    let seconds = |n: u64| second.saturating_mul(u32::try_from(n).unwrap_or(u32::MAX));
    // each edit tried once (with the send port's retries); a failed one is made good by the next
    let bar = Live::given("countdown", client.clone());
    let show = |message: Message| {
        // an edit as before: it notifies whom the text names (nobody: no MXIDs in it)
        let view = View::new(message).notify(Notify::Everyone);
        let views = vec![(ctx.room_id.clone(), q_event_id.clone(), view)];
        let bar = bar.clone();
        async move {
            if let Err(e) = bar.edit_to("countdown", views).await {
                warn!("Countdown edit failed: {e:#}");
            }
        }
    };
    // Smooth countdown in the main room: edits the prompt message with a time bar.
    // DMs are not updated (avoids spamming participants).
    // Early-exit: after each tick, check if every DM participant has already submitted.
    let edit_interval = (total_secs / 20).clamp(15, 900);
    let mut remaining = remaining_secs;
    let mut all_in = all_submitted(ctx, participants).await;

    while remaining > 0 && !all_in {
        let sleep_secs = remaining.min(edit_interval);
        tokio::time::sleep(seconds(sleep_secs)).await;
        remaining -= sleep_secs;

        all_in = all_submitted(ctx, participants).await;
        if all_in || remaining == 0 {
            break;
        }

        let bar = time_bar(remaining, total_secs);
        let time_str = format_duration(remaining);
        let edit_msg = if web_links {
            outgoing::markup(format!(
                "🌍 Guess {guess_num}/{n_total} · ⏳ {time_str} {bar}",
            ))
        } else {
            outgoing::markup(format!(
                "🌍 Guess {guess_num}/{n_total} · ⏳ {time_str} {bar}\n\
                 📍 Where is this?\n💬 Type **!guess** with a city, a country or lat,lon",
            ))
        };
        show(edit_msg).await;
    }

    if all_in {
        let final_msg = format!("🌍 Guess {guess_num}/{n_total} · ⚡ All guesses in!");
        show(Message::plain(&final_msg)).await;
    }
    all_in
}

/// Runs the countdown of an open guess, then closes, scores and reveals it.
#[allow(clippy::too_many_arguments)]
async fn run_free_guess(
    ctx: &BotContext,
    client: &Client,
    room: &Room,
    round_id: i64,
    guess_num: u32,
    n_total: u32,
    img: &GeoImage,
    round_scores: &mut HashMap<String, i64>,
    participants: &[OwnedUserId],
    opened: OpenedGuess,
) -> anyhow::Result<()> {
    let OpenedGuess {
        guess_id,
        actual_lat,
        actual_lon,
        prompt_event_id: q_event_id,
        web_links,
        total_secs,
        remaining_secs,
    } = opened;

    count_down(
        ctx,
        client,
        &q_event_id,
        participants,
        (guess_num, n_total),
        web_links,
        (total_secs, remaining_secs),
        ONE_SECOND,
    )
    .await;

    let guesses = close_guesses(ctx).await;

    // Clear web tokens for this guess so the links expire immediately.
    if web_links {
        let mut store = ctx.web_tokens.lock().await;
        store
            .tokens
            .retain(|_, t| !(t.round_id == round_id && t.guess_num == guess_num));
        store.sessions.remove(&(round_id, guess_num));
    }

    // Score.
    let half_life = ctx.config.schedule.score_half_life_km;
    let mut scored: Vec<(String, FreeGuess, f64, i64)> = guesses
        .into_iter()
        .map(|(uid, guess)| {
            let dist = haversine_km(guess.lat, guess.lon, actual_lat, actual_lon);
            let score = distance_score(dist, half_life);
            (uid, guess, dist, score)
        })
        .collect();
    // Closest first, to the metre, the same order the duels use.
    scored.sort_by(|a, b| {
        crate::duels::metres(a.2)
            .cmp(&crate::duels::metres(b.2))
            .then(a.0.cmp(&b.0))
    });

    let n_answers = scored.len();

    let db_rows: Vec<(String, String, f64, f64, f64, i64)> = scored
        .iter()
        .map(|(uid, g, dist, score)| (uid.clone(), g.text.clone(), g.lat, g.lon, *dist, *score))
        .collect();
    ctx.db
        .record_free_guess_answers(guess_id, round_id, db_rows)
        .await?;
    ctx.db.finish_guess(guess_id, n_answers, 0).await?;

    for (uid, _, _, score) in &scored {
        *round_scores.entry(uid.clone()).or_insert(0) += score;
    }

    // ── Missed guesses: count every joined round, not just answered ones ───────
    // Roster = join-phase participants ∪ anyone who has already scored (real
    // or missed) earlier this round, i.e. everyone known to be "in" this
    // round. Roster members who did not submit this guess are recorded as an
    // explicit 0-point "missed" answer instead of simply having no row, so a
    // player can't inflate their average by skipping the guesses they expect
    // to do badly on. `round_scores` already carries the roster forward guess
    // to guess (each miss is inserted with `.or_insert(0)`), so a walk-in who
    // joins mid-round is only ever expected for guesses from that point on,
    // never penalised retroactively for guesses before they showed up.
    let answered_uids: HashSet<&str> = scored.iter().map(|(uid, ..)| uid.as_str()).collect();
    let missed_uids: Vec<String> = participants
        .iter()
        .map(|u| u.as_str().to_owned())
        .chain(round_scores.keys().cloned())
        .collect::<HashSet<String>>()
        .into_iter()
        .filter(|uid| !answered_uids.contains(uid.as_str()))
        .collect();

    if !missed_uids.is_empty() {
        ctx.db
            .record_missed_guesses(guess_id, round_id, &missed_uids)
            .await?;
        info!(
            "GeoGuessr guess {guess_num}/{n_total}: {} player(s) missed (recorded as lost duels): {:?}",
            missed_uids.len(),
            missed_uids,
        );
        for uid in &missed_uids {
            round_scores.entry(uid.clone()).or_insert(0);
        }
    }

    // The guess is in the database and the round scores carry it: from here on a
    // restart moves on to the next image instead of playing this one again.
    if let Err(e) = ctx
        .state
        .change(|st| {
            if let Some(ar) = st.active_round.as_mut() {
                ar.open = None;
                ar.scored = true;
                ar.round_scores = round_scores.clone();
            }
        })
        .await
    {
        warn!("GeoGuessr guess {guess_num}/{n_total}: could not save the scored guess: {e}");
    }

    // Duels of this image: every guess against every other, misses lose.
    let entries: Vec<crate::duels::Entry> = scored
        .iter()
        .map(|(uid, _, dist, _)| crate::duels::Entry {
            image: guess_id,
            user_id: uid.clone(),
            dist_km: Some(*dist),
        })
        .chain(missed_uids.iter().map(|uid| crate::duels::Entry {
            image: guess_id,
            user_id: uid.clone(),
            dist_km: None,
        }))
        .collect();
    let duels: HashMap<String, crate::duels::ImageResult> = crate::duels::score_image(&entries)
        .into_iter()
        .map(|r| (r.user_id.clone(), r))
        .collect();

    let user_ids: Vec<&str> = scored.iter().map(|(uid, _, _, _)| uid.as_str()).collect();
    let names = fetch_names(room, &user_ids).await;
    let raw_avatars = crate::avatar::fetch_player_avatars(room, &user_ids).await;
    // Build data: URLs from the already-downloaded avatar bytes so reveal.html
    // can show real photos without needing authenticated media access.
    let avatar_mxcs: HashMap<String, String> = raw_avatars
        .iter()
        .filter_map(|(uid, bytes)| {
            crate::avatar::avatar_bytes_to_data_url(bytes).map(|url| (uid.clone(), url))
        })
        .collect();
    post_reveal_free_guess(
        ctx,
        client,
        guess_num,
        n_total,
        img,
        actual_lat,
        actual_lon,
        &scored,
        &duels,
        missed_uids.len(),
        &names,
        &raw_avatars,
        &avatar_mxcs,
    )
    .await;

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn post_reveal_free_guess(
    ctx: &BotContext,
    client: &Client,
    guess_num: u32,
    n_total: u32,
    img: &GeoImage,
    actual_lat: f64,
    actual_lon: f64,
    scored: &[(String, FreeGuess, f64, i64)],
    duels: &HashMap<String, crate::duels::ImageResult>,
    missed_count: usize,
    names: &HashMap<String, String>,
    raw_avatars: &HashMap<String, Vec<u8>>,
    avatar_mxcs: &HashMap<String, String>,
) {
    let location_str = match &img.city {
        Some(city) => format!("{}, {}", city, img.country),
        None => img.country.clone(),
    };

    let maps_url = format!(
        "https://www.openstreetmap.org/?mlat={:.4}&mlon={:.4}#map=8/{:.4}/{:.4}",
        actual_lat, actual_lon, actual_lat, actual_lon,
    );

    // ── Reverse-geocode each guess for human-readable labels ─────────────────
    // overview_entries: (uid, lat, lon, r, g, b, score, dist_km, mxc_url)
    // (the place a guess was resolved to, its map): the place is a geocoder's answer
    let mut guess_labels: Vec<(String, String)> = Vec::with_capacity(scored.len());
    let mut overview_entries: Vec<OverviewEntry<'_>> = Vec::with_capacity(scored.len());
    for (i, (uid, guess, dist, score)) in scored.iter().enumerate() {
        let (r, g, b) = crate::mapimage::player_color(i);
        let mxc = avatar_mxcs.get(uid.as_str()).cloned().unwrap_or_default();
        let map_url = build_guess_map_url(
            display_name(names, uid),
            guess.lat,
            guess.lon,
            actual_lat,
            actual_lon,
            r,
            g,
            b,
            "en",
            &mxc,
            *score,
            *dist,
        );
        let label = crate::geocode::reverse_geocode(guess.lat, guess.lon, "en")
            .await
            .unwrap_or_else(|| format!("{:.2}, {:.2}", guess.lat, guess.lon));
        guess_labels.push((label, map_url));
        overview_entries.push((
            uid.as_str(),
            guess.lat,
            guess.lon,
            r,
            g,
            b,
            *score,
            *dist,
            mxc,
        ));
    }

    // ── Build "all guesses" overview map URL ──────────────────────────────────
    let overview_url = if !overview_entries.is_empty() {
        build_all_guesses_map_url(&overview_entries, actual_lat, actual_lon, names)
    } else {
        maps_url.clone()
    };

    // ── Main-room reveal ──────────────────────────────────────────────────────
    let header_map_label = if scored.is_empty() {
        "Map"
    } else {
        "All guesses"
    };
    let header = |url: &str| RevealLine::Header {
        place: location_str.clone(),
        label: header_map_label,
        url: url.to_owned(),
    };
    let player_line =
        |uid: &String, guess: Option<&(String, String)>, dist: f64| RevealLine::Player {
            medal: place_medal(duels.get(uid).and_then(|r| r.place)),
            uid: uid.clone(),
            guess: guess.cloned(),
            stats: reveal_stats(dist, duels.get(uid)),
        };
    let mut lines = vec![header(&overview_url), RevealLine::Blank];
    if scored.is_empty() {
        lines.push(RevealLine::Bot("🤷 Nobody guessed.".to_owned()));
    } else {
        for ((uid, _guess, dist, _score), guess) in scored.iter().zip(guess_labels.iter()) {
            lines.push(player_line(uid, Some(guess), *dist));
        }
    }
    if missed_count > 0 {
        lines.push(RevealLine::Bot(missed_line(missed_count)));
    }
    let (text_len, text) = reveal(&lines);

    // Matrix events have a 64 KB hard limit; body + formatted_body ≈ 2× text.
    // Tiers:
    //   1. Fits in one message → send as-is.
    //   2. Too big → summary + all individual links in one second message.
    //   3. Second message also too big → summary + one message per player.
    // Last resort: if even the summary alone is too large (30+ players all with
    // avatars), strip avatars from the overview URL.
    const MATRIX_SPLIT_THRESHOLD: usize = 28_000;
    // Name pills without notifications: players are watching the game, a
    // ping per player per guess is just noise.
    let quiet = |text: &Text| Message::text(text.clone()).quiet();
    if let Some(r) = client.get_room(&ctx.room_id) {
        if text_len <= MATRIX_SPLIT_THRESHOLD || scored.is_empty() {
            send::post(&r, &quiet(&text), &SendKey::fresh()).await.ok();
        } else {
            // Build summary (overview URL + scores, no per-player map links).
            let make_summary = |ov: &str| {
                let mut sl = vec![header(ov), RevealLine::Blank];
                for (uid, _guess, dist, _score) in scored {
                    sl.push(player_line(uid, None, *dist));
                }
                reveal(&sl)
            };
            let summary = make_summary(&overview_url);
            let (_, summary) = if summary.0 > MATRIX_SPLIT_THRESHOLD {
                // Last resort: rebuild overview URL without avatars.
                let stripped: Vec<OverviewEntry<'_>> = overview_entries
                    .iter()
                    .map(|(uid, lat, lon, r, g, b, score, dist, _)| {
                        (*uid, *lat, *lon, *r, *g, *b, *score, *dist, String::new())
                    })
                    .collect();
                let slim_url = build_all_guesses_map_url(&stripped, actual_lat, actual_lon, names);
                make_summary(&slim_url)
            } else {
                summary
            };
            send::post(&r, &quiet(&summary), &SendKey::fresh())
                .await
                .ok();

            // Build all individual map links as one block of text.
            let link_lines: Vec<RevealLine> = scored
                .iter()
                .zip(guess_labels.iter())
                .map(|((uid, _guess, dist, _score), guess)| player_line(uid, Some(guess), *dist))
                .collect();
            let (links_len, links_text) = reveal(&link_lines);

            if links_len <= MATRIX_SPLIT_THRESHOLD {
                send::post(&r, &quiet(&links_text), &SendKey::fresh())
                    .await
                    .ok();
            } else {
                for line in link_lines {
                    let (_, line) = reveal(&[line]);
                    send::post(&r, &quiet(&line), &SendKey::fresh()).await.ok();
                }
            }
        }
    }

    // ── Result image: every guess, the answer, ranking ───────────────────────
    // Best effort: the text result above is already posted, so a failure here
    // (tile server down, render error) costs the picture, never the round.
    if scored.is_empty() {
        return;
    }
    let result = crate::mapimage::ResultMap {
        place: location_str.clone(),
        actual_lat,
        actual_lon,
        players: scored
            .iter()
            .enumerate()
            .map(
                |(i, (uid, guess, dist, _score))| crate::mapimage::ResultPlayer {
                    rank: duels.get(uid).and_then(|r| r.place).unwrap_or(i + 1),
                    name: display_name(names, uid).to_owned(),
                    lat: guess.lat,
                    lon: guess.lon,
                    dist_km: *dist,
                    duel: duels.get(uid).filter(|r| r.duels > 0).map(|r| r.halves),
                    avatar: raw_avatars.get(uid.as_str()).cloned(),
                },
            )
            .collect(),
    };
    let rendered = tokio::time::timeout(
        std::time::Duration::from_secs(40),
        crate::mapimage::render_result_map(&ctx.config.map, result),
    )
    .await;
    let png = match rendered {
        Ok(Some(png)) => png,
        Ok(None) => {
            warn!("GeoGuessr guess {guess_num}/{n_total}: result map could not be rendered");
            return;
        }
        Err(_) => {
            warn!("GeoGuessr guess {guess_num}/{n_total}: result map timed out");
            return;
        }
    };
    let map_mime: mime::Mime = "image/png".parse().unwrap();
    let (w, h) = image_dimensions(&png);
    let size = png.len();
    let Some(r) = client.get_room(&ctx.room_id) else {
        return;
    };
    let uploaded = match media::upload(&r, &map_mime, png).await {
        Ok(source) => source,
        Err(e) => {
            warn!("GeoGuessr guess {guess_num}/{n_total}: result map upload failed: {e}");
            return;
        }
    };
    let label = format!("🗺️ Guess {guess_num}/{n_total} · {location_str}");
    if let Err(e) = send::post(
        &r,
        &Message::content(image_content_with_info(
            label, uploaded, &map_mime, w, h, size,
        )),
        &SendKey::fresh(),
    )
    .await
    {
        warn!("GeoGuessr guess {guess_num}/{n_total}: result map send failed: {e}");
    }
}

/// Medal for a place on one image; a shared place shares the medal.
fn place_medal(place: Option<usize>) -> &'static str {
    match place {
        Some(1) => "🥇",
        Some(2) => "🥈",
        Some(3) => "🥉",
        _ => "▪️",
    }
}

/// One line of a guess's reveal.
#[derive(Clone, Debug)]
enum RevealLine {
    /// The place (from the bot's list of places), linked to the map.
    Header {
        place: String,
        label: &'static str,
        url: String,
    },
    Blank,
    /// The bot's own words.
    Bot(String),
    /// A player (a pill), the place their guess was resolved to (a geocoder's answer, shown
    /// as it is) and its map, the stats.
    Player {
        medal: &'static str,
        uid: String,
        guess: Option<(String, String)>,
        stats: String,
    },
}

/// The reveal of `lines`: its length as the bot measured it before (the markup text) and the
/// text to send.
fn reveal(lines: &[RevealLine]) -> (usize, Text) {
    let mut measured: Vec<String> = Vec::with_capacity(lines.len());
    let mut text = Text::new();
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            text = text.line();
        }
        match line {
            RevealLine::Header { place, label, url } => {
                measured.push(format!("📍 **{place}** [{label}]({url})"));
                text = text
                    .markup("📍 ")
                    .bold(place.as_str())
                    .push(" ")
                    .link(*label, url.as_str());
            }
            RevealLine::Blank => measured.push(String::new()),
            RevealLine::Bot(words) => {
                measured.push(words.clone());
                text = text.trusted_markup(words.as_str());
            }
            RevealLine::Player {
                medal,
                uid,
                guess,
                stats,
            } => {
                text = text.push(format!("{medal} "));
                text = match <&matrix_sdk::ruma::UserId>::try_from(uid.as_str()) {
                    Ok(user) => outgoing::player_pill(text, user),
                    Err(_) => text.push(uid.as_str()),
                };
                text = text.push(" · ");
                match guess {
                    Some((label, url)) => {
                        measured.push(format!("{medal} {uid} · [{label}]({url}) · {stats}"));
                        text = text.link(label.as_str(), url.as_str()).push(" · ");
                    }
                    None => measured.push(format!("{medal} {uid} · {stats}")),
                }
                text = text.trusted_markup(stats.as_str());
            }
        }
    }
    (measured.join("\n").len(), text)
}

/// "🎯 7 m · ⚔️ +2": the duel points only when there was someone to duel.
fn reveal_stats(dist_km: f64, duel: Option<&crate::duels::ImageResult>) -> String {
    let dist = format_guess_dist(dist_km, true);
    match duel.filter(|r| r.duels > 0) {
        Some(r) => format!("{dist} · ⚔️ +{}", crate::duels::fmt_points(r.halves)),
        None => dist,
    }
}

fn missed_line(missed_count: usize) -> String {
    if missed_count == 1 {
        "😴 1 player joined but didn't guess: lost every duel.".to_owned()
    } else {
        format!("😴 {missed_count} players joined but didn't guess: lost every duel.")
    }
}

/// The round's result: duel points over all its images, best first.
fn round_summary_text(n_guesses: usize, mut board: Vec<crate::duels::Standing>) -> String {
    crate::duels::sort_by_points(&mut board);
    let mut lines = vec![
        format!(
            "🌍 **Round over!**\n🎯 {n_guesses} guess{}",
            if n_guesses == 1 { "" } else { "es" }
        ),
        String::new(),
    ];
    for (i, s) in board.iter().enumerate() {
        let medal = place_medal(Some(i + 1));
        let mut parts = vec![format!("{medal} {}. {}", i + 1, s.user_id)];
        if s.duels > 0 {
            parts.push(format!("⚔️ {}", crate::duels::fmt_points(s.halves)));
        }
        if let Some(best) = s.best_km {
            parts.push(format!("🏅 {}", format_dist(best)));
        }
        if s.missed > 0 {
            parts.push(format!("😴 {}", s.missed));
        }
        lines.push(parts.join(" · "));
    }
    lines.join("\n")
}

async fn post_round_summary_free_guess(
    ctx: &BotContext,
    client: &Client,
    _room: &Room,
    round_id: i64,
    n_guesses: usize,
    scores: &HashMap<String, i64>,
) {
    if scores.is_empty() {
        if let Some(r) = client.get_room(&ctx.room_id) {
            if let Ok(ev) = send::post(
                &r,
                &outgoing::markup("🌍 Round over · nobody played."),
                &SendKey::fresh(),
            )
            .await
            {
                set_pinned(&r, &ev).await;
            }
        }
        return;
    }

    // ── Round results (this round only) ──────────────────────────────────────
    // `n_guesses` is what was actually played, not the configured count,
    // which ignores `!schedulegeo` overrides and images lost to dedup.
    let entries = ctx
        .db
        .round_duel_entries(round_id)
        .await
        .unwrap_or_default();
    let round_text = round_summary_text(n_guesses, crate::duels::standings(&entries));

    if let Some(r) = client.get_room(&ctx.room_id) {
        if let Ok(ev) = send::post(&r, &outgoing::markup(&round_text), &SendKey::fresh()).await {
            set_pinned(&r, &ev).await;
        }
    }

    // ── Leaderboards ──────────────────────────────────────────────────────────
    // Monthly (not all-time) so recent activity stays prominent; the
    // all-time board is still available via `!scores`.
    if let Some(r) = client.get_room(&ctx.room_id) {
        if let Some(lb_text) = crate::commands::build_monthly_leaderboard(ctx).await {
            send::post(&r, &outgoing::markup(&lb_text), &SendKey::fresh())
                .await
                .ok();
        }
    }
}

// ── Geocoding + scoring ───────────────────────────────────────────────────────

/// Nominatim's public instance, where `!guess` looks places up.
pub const NOMINATIM: &str = "https://nominatim.openstreetmap.org";

/// Nominatim (OpenStreetMap) geocoding.
///
/// Accepts:
/// - Raw "lat,lon" coordinates (returned directly).
/// - Any free-form query: city, country, or full postal address such as
///   "Unter den Linden 1, 10117 Berlin, Germany".
///   Nominatim handles structured addresses via its free-form search endpoint.
pub async fn geocode(nominatim: &str, query: &str) -> Option<(f64, f64)> {
    // Fast path: raw lat,lon.
    if let Some((a, b)) = query.split_once(',') {
        let a2 = a.trim();
        let b2 = b.trim();
        // Only treat as coordinates when both parts look like plain numbers
        // (i.e. no letters). This avoids mis-parsing "Berlin, Germany".
        if !a2.chars().any(|c| c.is_alphabetic()) && !b2.chars().any(|c| c.is_alphabetic()) {
            if let (Ok(lat), Ok(lon)) = (a2.parse::<f64>(), b2.parse::<f64>()) {
                if lat.abs() <= 90.0 && lon.abs() <= 180.0 {
                    return Some((lat, lon));
                }
            }
        }
    }

    let http = reqwest::Client::builder()
        .user_agent("geoguessr-bot/0.1 (matrix bot; contact: geoguessr-bot)")
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .ok()?;

    #[derive(serde::Deserialize)]
    struct NominatimResult {
        lat: String,
        lon: String,
    }

    // Percent-encode at the byte level (correct for UTF-8 multibyte chars).
    let encoded: String = query
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            b' ' => '+'.to_string(),
            _ => format!("%{:02X}", b),
        })
        .collect();

    let url = format!("{nominatim}/search?q={encoded}&format=json&limit=1&addressdetails=1");

    let results: Vec<NominatimResult> = http
        .get(&url)
        .send()
        .await
        .ok()?
        .json::<Vec<NominatimResult>>()
        .await
        .ok()?;

    let first = results.into_iter().next()?;
    let lat: f64 = first.lat.parse().ok()?;
    let lon: f64 = first.lon.parse().ok()?;
    Some((lat, lon))
}

/// Haversine great-circle distance in kilometres.
fn haversine_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    const R: f64 = 6371.0;
    let dlat = (lat2 - lat1).to_radians();
    let dlon = (lon2 - lon1).to_radians();
    let a = (dlat / 2.0).sin().powi(2)
        + lat1.to_radians().cos() * lat2.to_radians().cos() * (dlon / 2.0).sin().powi(2);
    R * 2.0 * a.sqrt().asin()
}

/// Classic score: 5000 × e^(−distance_km / half_life_km), stored with each
/// answer and passed to the shared reveal page. Rankings use duels instead,
/// because this curve gives every guess within about 400 m the same 4999.
/// Uses floor() so 5000 is only achievable at exactly 0 km.
/// Default 2000 km: 50 km → 4876, 500 km → 3894, 2000 km → 1839.
/// A lower value rewards precision: 1000 → 50 km scores 4756.
fn distance_score(distance_km: f64, half_life_km: f64) -> i64 {
    (5000.0 * (-distance_km / half_life_km.max(1.0)).exp()).floor() as i64
}

pub fn format_dist(dist_km: f64) -> String {
    if dist_km < 1.0 {
        format!("{:.0} m", dist_km * 1000.0)
    } else {
        format!("{:.0} km", dist_km)
    }
}

/// Guesses closer than this get a 🎯: the spot was found.
pub const SPOT_ON_KM: f64 = 0.05;

/// A guess's distance for the result, always to the metre because duels are
/// decided on it: "🎯 7 m" inside `SPOT_ON_KM` (plain "7 m" where emoji
/// can't be drawn), otherwise the distance.
pub fn format_guess_dist(dist_km: f64, emoji: bool) -> String {
    if emoji && dist_km < SPOT_ON_KM {
        format!("🎯 {}", format_dist(dist_km))
    } else {
        format_dist(dist_km)
    }
}

/// Query the server for all reactions on `join_event_id` with `join_emoji`
/// and add matching users to `participants` (excluding the bot).
/// Flags the bot posts as reactions on the join message (the most common ones).
/// Any flag recognised by `flag_to_lang` counts as a join, even unlisted ones.
const JOIN_REACTION_FLAGS: &[&str] = &["🇬🇧", "🇩🇪", "🇺🇦", "🇫🇷"];

/// Map a flag emoji to a BCP-47 language code.
/// Returns `None` for unrecognised flags.
pub fn flag_to_lang(flag: &str) -> Option<&'static str> {
    match flag {
        "🇬🇧" | "🇺🇸" | "🇦🇺" | "🇨🇦" | "🇮🇪" | "🇳🇿" => Some("en"),
        "🇩🇪" | "🇦🇹" => Some("de"),
        "🇺🇦" => Some("uk"),
        "🇫🇷" | "🇧🇪" | "🇲🇨" => Some("fr"),
        "🇪🇸" | "🇲🇽" | "🇦🇷" | "🇨🇴" | "🇨🇱" => Some("es"),
        "🇷🇺" | "🇧🇾" => Some("ru"),
        "🇮🇹" | "🇸🇲" => Some("it"),
        "🇵🇱" => Some("pl"),
        "🇳🇱" => Some("nl"),
        "🇵🇹" | "🇧🇷" => Some("pt"),
        "🇯🇵" => Some("ja"),
        "🇨🇳" | "🇹🇼" | "🇭🇰" => Some("zh"),
        "🇸🇦" | "🇦🇪" | "🇪🇬" | "🇲🇦" | "🇩🇿" => Some("ar"),
        "🇹🇷" => Some("tr"),
        "🇸🇪" => Some("sv"),
        "🇫🇮" => Some("fi"),
        "🇩🇰" => Some("da"),
        "🇨🇿" => Some("cs"),
        "🇭🇺" => Some("hu"),
        "🇷🇴" => Some("ro"),
        "🇬🇷" => Some("el"),
        "🇮🇱" => Some("he"),
        "🇰🇷" => Some("ko"),
        "🇹🇭" => Some("th"),
        "🇻🇳" => Some("vi"),
        "🇮🇩" | "🇲🇾" => Some("id"),
        _ => None,
    }
}

/// Map a BCP-47 language code string to the canonical code we store.
/// Accepts lowercase codes; returns `None` for unsupported codes.
pub fn text_code_to_lang(code: &str) -> Option<&'static str> {
    match code {
        "en" => Some("en"),
        "de" => Some("de"),
        "uk" => Some("uk"),
        "fr" => Some("fr"),
        "es" => Some("es"),
        "ru" => Some("ru"),
        "it" => Some("it"),
        "pl" => Some("pl"),
        "nl" => Some("nl"),
        "pt" => Some("pt"),
        "ja" => Some("ja"),
        "zh" => Some("zh"),
        "ar" => Some("ar"),
        "tr" => Some("tr"),
        "sv" => Some("sv"),
        "fi" => Some("fi"),
        "da" => Some("da"),
        "cs" => Some("cs"),
        "hu" => Some("hu"),
        "ro" => Some("ro"),
        "el" => Some("el"),
        "he" => Some("he"),
        "ko" => Some("ko"),
        "th" => Some("th"),
        "vi" => Some("vi"),
        "id" => Some("id"),
        _ => None,
    }
}

/// Human-readable name for a BCP-47 language code.
pub fn lang_label(code: &str) -> &'static str {
    match code {
        "en" => "English",
        "de" => "German",
        "uk" => "Ukrainian",
        "fr" => "French",
        "es" => "Spanish",
        "ru" => "Russian",
        "it" => "Italian",
        "pl" => "Polish",
        "nl" => "Dutch",
        "pt" => "Portuguese",
        "ja" => "Japanese",
        "zh" => "Chinese",
        "ar" => "Arabic",
        "tr" => "Turkish",
        "sv" => "Swedish",
        "fi" => "Finnish",
        "da" => "Danish",
        "cs" => "Czech",
        "hu" => "Hungarian",
        "ro" => "Romanian",
        "el" => "Greek",
        "he" => "Hebrew",
        "ko" => "Korean",
        "th" => "Thai",
        "vi" => "Vietnamese",
        "id" => "Indonesian",
        _ => "unknown",
    }
}

/// Adds who reacted to the join message `join_event_id` with a flag, as the server has it, to
/// `participants` (reactions the bot missed while it was away or between syncs). Not read whole:
/// nothing added.
pub(crate) async fn join_reactions_into(
    room: &Room,
    join_event_id: &OwnedEventId,
    participants: &mut HashSet<OwnedUserId>,
) {
    let collected = match mxbot_common::reaction::collect(room, join_event_id).await {
        Ok(collected) => collected,
        Err(e) => {
            warn!("The join message's reactions were not read back: {e}");
            return;
        }
    };
    participants.extend(
        collected
            .taps
            .into_iter()
            .filter(|tap| Some(&tap.sender) != collected.own.as_ref())
            .filter(|tap| flag_to_lang(&tap.key).is_some())
            .map(|tap| tap.sender),
    );
}

// ── Image upload ──────────────────────────────────────────────────────────────

/// Upload the primary image and all extra images.
/// Returns a vec of `UploadedMedia`: primary first.
/// Extra images that fail to upload are silently skipped (logged as warnings).
async fn upload_all_images(room: &Room, img: &GeoImage) -> anyhow::Result<Vec<UploadedMedia>> {
    let primary = upload_image(room, img).await?;
    let mut results = vec![primary];

    for url in &img.extra_image_urls {
        match upload_http_url(room, url).await {
            Ok(r) => results.push(r),
            Err(e) => warn!("GeoGuessr: failed to upload extra image: {e}"),
        }
    }
    Ok(results)
}

/// Download an image from an HTTP(S) URL and upload it to the Matrix media store.
async fn upload_http_url(room: &Room, url: &str) -> anyhow::Result<UploadedMedia> {
    let (mime, data) = fetch_image(url).await?;
    let (w, h) = image_dimensions(&data);
    let size = data.len();
    let source = media::upload(room, &mime, data).await?;
    Ok(UploadedMedia {
        source,
        mime,
        w,
        h,
        size,
    })
}

/// The image at `url`: its type and bytes. An error answer is an error: the page of a 403
/// (the signed link of a cached image has run out) went into the room as the image before,
/// and the guess could not be played.
async fn fetch_image(url: &str) -> anyhow::Result<(mime::Mime, Vec<u8>)> {
    let resp = reqwest::Client::builder()
        .user_agent("geoguessr-bot/0.1")
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(60))
        .build()?
        .get(url)
        .send()
        .await?
        .error_for_status()?;
    let mime_str = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("image/jpeg")
        .split(';')
        .next()
        .unwrap_or("image/jpeg")
        .trim()
        .to_owned();
    let mime: mime::Mime = mime_str.parse().unwrap_or(mime::IMAGE_JPEG);
    Ok((mime, resp.bytes().await?.to_vec()))
}

async fn upload_image(room: &Room, img: &GeoImage) -> anyhow::Result<UploadedMedia> {
    if img.image_url.starts_with('/') || img.image_url.starts_with("file://") {
        let path = img.image_url.trim_start_matches("file://");
        let data = tokio::fs::read(path).await?;
        let mime = detect_mime(&data);
        let (w, h) = image_dimensions(&data);
        let size = data.len();
        let source = media::upload(room, &mime, data).await?;
        Ok(UploadedMedia {
            source,
            mime,
            w,
            h,
            size,
        })
    } else {
        upload_http_url(room, &img.image_url).await
    }
}

/// One guess on the round overview map:
/// (user_id, lat, lon, r, g, b, score, distance_km, avatar_mxc_url).
type OverviewEntry<'a> = (&'a str, f64, f64, u8, u8, u8, i64, f64, String);

fn detect_mime(data: &[u8]) -> mime::Mime {
    // Everything that isn't PNG (JPEG magic `ff d8 ff` or unknown) is sent as JPEG.
    if data.starts_with(b"\x89PNG") {
        mime::IMAGE_PNG
    } else {
        mime::IMAGE_JPEG
    }
}

/// Extract pixel dimensions from image bytes without full decode.
/// Returns (0, 0) if the format is unrecognised or the header is truncated.
fn image_dimensions(data: &[u8]) -> (u32, u32) {
    use std::io::Cursor;
    image::ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .ok()
        .and_then(|r| r.into_dimensions().ok())
        .unwrap_or((0, 0))
}

/// Build a spec-compliant `m.image` event with a populated `info` block.
/// Clients (especially Element X / Rust SDK) require `info.mimetype` to route
/// the event to the image renderer; without it they fall back to plain text body.
fn image_content_with_info(
    label: String,
    source: MediaSource,
    mime: &mime::Mime,
    w: u32,
    h: u32,
    size: usize,
) -> RoomMessageEventContent {
    let ext = match mime.subtype().as_str() {
        "jpeg" => ".jpg",
        sub => {
            if matches!(sub, "png" | "webp" | "gif") {
                &format!(".{sub}")
            } else {
                ""
            }
        }
    };
    // Per Matrix spec: when `filename` differs from `body`, clients render
    // `body` as a visible caption and use `filename` only as the download name.
    // Setting both means users see the human-readable label, not a sanitized slug.
    let safe_filename = crate::format::sanitize_filename(&format!("{label}{ext}"));

    let mut info = ImageInfo::new();
    info.mimetype = Some(mime.to_string());
    info.width = if w > 0 { UInt::new(w as u64) } else { None };
    info.height = if h > 0 { UInt::new(h as u64) } else { None };
    info.size = if size > 0 {
        UInt::new(size as u64)
    } else {
        None
    };
    let mut content = ImageMessageEventContent::new(label, source);
    content.filename = Some(safe_filename);
    content.info = Some(Box::new(info));
    RoomMessageEventContent::new(MessageType::Image(content))
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn time_bar(remaining: u64, total: u64) -> String {
    const W: usize = 10;
    let denom = total.max(1);
    let filled = ((remaining.min(denom) * W as u64) / denom) as usize;
    format!("{}{}", "█".repeat(filled), "░".repeat(W - filled))
}

/// Format a duration in seconds as a human-readable string.
/// Examples: 21600 → "6h", 5400 → "1h 30m", 90 → "1m 30s", 45 → "45s".
pub fn format_duration(secs: u64) -> String {
    if secs >= 3600 {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        if m == 0 {
            format!("{h}h")
        } else {
            format!("{h}h {m}m")
        }
    } else if secs >= 60 {
        let m = secs / 60;
        let s = secs % 60;
        if s == 0 {
            format!("{m}m")
        } else {
            format!("{m}m {s}s")
        }
    } else {
        format!("{secs}s")
    }
}

/// Build a geojson.io URL that shows:
///   • the player's guess marker in their assigned colour
///   • the actual location marker in dark/black
///   • a coloured line connecting the two
///
/// Everything is encoded in the URL fragment so no server state is needed.
/// The base map on geojson.io uses OSM-based tiles.
/// Compress `params` with raw DEFLATE and return a `#z=<base64url>` hash fragment.
///
/// Using the URL hash means the browser never sends the payload to the server,
/// so there is no length limit.  Raw DEFLATE (no zlib/gzip headers) matches the
/// browser's `DecompressionStream('deflate-raw')` API.  Base64url (no padding)
/// keeps the fragment URL-safe without further percent-encoding.
fn compress_to_hash(params: &str) -> String {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use flate2::{write::DeflateEncoder, Compression};
    use std::io::Write as _;

    let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
    enc.write_all(params.as_bytes()).expect("deflate write");
    let compressed = enc.finish().expect("deflate finish");
    format!("#z={}", URL_SAFE_NO_PAD.encode(&compressed))
}

/// Build a compressed single-player reveal URL (used for per-player DM links).
///
/// Inside the compressed payload the `g=` multi-guess format is used so the
/// browser parses it with the same code path as the overview map. No separate
/// `glat`/`glon` handling needed.  The `mxc` data: URL is included raw (no
/// percent-encoding) because it never contains `|` or `&`.
#[allow(clippy::too_many_arguments)]
fn build_guess_map_url(
    name: &str,
    guess_lat: f64,
    guess_lon: f64,
    actual_lat: f64,
    actual_lon: f64,
    r: u8,
    g: u8,
    b: u8,
    lang: &str,
    mxc: &str,
    score: i64,
    dist_km: f64,
) -> String {
    let enc_name = url_encode_component(name);
    let params = format!(
        "lang={lang}&alat={actual_lat:.4}&alon={actual_lon:.4}\
         &g={enc_name}|{guess_lat:.4}|{guess_lon:.4}|{r:02X}{g:02X}{b:02X}|{mxc}|{score}|{dist_km:.3}"
    );
    format!(
        "https://polynomialdivision.github.io/geo-picker/reveal.html{}",
        compress_to_hash(&params)
    )
}

/// Build a compressed multi-player reveal URL.
///
/// Player entries are placed in the compressed payload using raw `|` separators
/// (no `%7C` escaping needed inside the compressed buffer) and the `mxc` data:
/// URL is included verbatim.  The structure text compresses well; the JPEG bytes
/// inside the base64 avatar strings do not, but they are already small (48 × 48,
/// JPEG q=55 ≈ 0.5–1 KB each).
/// Entry tuple: (uid, lat, lon, r, g, b, score, dist_km, mxc_data_url)
fn build_all_guesses_map_url(
    entries: &[OverviewEntry<'_>],
    actual_lat: f64,
    actual_lon: f64,
    names: &HashMap<String, String>,
) -> String {
    let mut params = format!("lang=en&alat={actual_lat:.4}&alon={actual_lon:.4}");
    for (uid, lat, lon, r, g, b, score, dist, mxc) in entries {
        let name = url_encode_component(display_name(names, uid));
        params.push_str(&format!(
            "&g={name}|{lat:.4}|{lon:.4}|{r:02X}{g:02X}{b:02X}|{mxc}|{score}|{dist:.3}"
        ));
    }
    format!(
        "https://polynomialdivision.github.io/geo-picker/reveal.html{}",
        compress_to_hash(&params)
    )
}

/// Percent-encode using the RFC 3986 unreserved-character set
/// (equivalent to JavaScript's `encodeURIComponent`).
fn url_encode_component(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

/// Pin `event_id`, the game's message of the moment, in place of the game's earlier ones: the
/// room's list as the server has it now, without the bot's own pins, then `event_id`. What
/// people pinned stays. Nothing changes when the list cannot be read (it is never replaced
/// blind).
async fn set_pinned(room: &Room, event_id: &OwnedEventId) {
    // the bot's own earlier pins go (a pin whose sender cannot be read is somebody else's)
    match pins::apply(room, &Pins::new().pin(event_id).unpin_own()).await {
        Ok(PinOutcome::Forbidden) => warn!("Failed to pin message {event_id}: not allowed"),
        Ok(_) => {}
        Err(e) => warn!("Not pinning {event_id}: {e}"),
    }
}

/// The room's pins after pinning `new`: `pinned` without `ours` (the bot's earlier game
/// messages) and without `new`, then `new`. What [`set_pinned`] has `pins::apply` do.
#[cfg(test)]
fn pins_with(
    pinned: &[OwnedEventId],
    ours: &HashSet<OwnedEventId>,
    new: &OwnedEventId,
) -> Vec<OwnedEventId> {
    Pins::new().pin(new).merge(pinned, ours)
}

fn display_name<'a>(names: &'a HashMap<String, String>, uid: &'a str) -> &'a str {
    names
        .get(uid)
        .map(|s| s.as_str())
        .unwrap_or_else(|| uid.split(':').next().unwrap_or("").trim_start_matches('@'))
}

async fn fetch_names(room: &Room, user_ids: &[&str]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for &uid_str in user_ids {
        if let Ok(uid) = matrix_sdk::ruma::OwnedUserId::try_from(uid_str) {
            if let Ok(Some(member)) = room.get_member(&uid).await {
                let name = member
                    .display_name()
                    .unwrap_or_else(|| member.user_id().localpart())
                    .to_owned();
                map.insert(uid_str.to_owned(), name);
            }
        }
    }
    map
}

// ── Prefetch ──────────────────────────────────────────────────────────────────

/// Usable locations the cache keeps on top of the next round's images. A single
/// fetch often finds nothing (most seeds have no photos or were played nearby),
/// so a round that fetches only right before it starts can end up with none.
pub const CACHE_RESERVE: usize = 3;

/// How often the cache is topped up in the background, so a failed fetch is
/// retried long before the next round instead of at its start.
pub const REFILL_EVERY: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Top the cache up to the next round plus `CACHE_RESERVE` in the background
/// (at startup, after a round, hourly). Skipped while another fetch runs: that
/// one fills the same cache, and two at once would pick locations close to each
/// other.
pub async fn refill_cache(ctx: &BotContext) {
    let Ok(_fetching) = ctx.prefetch_lock.try_lock() else {
        return;
    };
    let target = ctx.effective_guesses_per_round().await + CACHE_RESERVE;
    fill_cache(ctx, target).await;
}

/// Fill the cache up to `target` usable locations, waiting for a background
/// refill that is still running (it may already bring enough).
pub async fn prefetch_if_needed(ctx: &BotContext, target: usize) {
    let _fetching = ctx.prefetch_lock.lock().await;
    fill_cache(ctx, target).await;
}

async fn fill_cache(ctx: &BotContext, target: usize) {
    // Load played coords once: used for both cache eviction and new-image dedup.
    let db_coords: Vec<(f64, f64)> = ctx.db.recent_played_coords().await.unwrap_or_default();

    // Evict cached images that are now within MIN_DISTANCE_KM of a played location.
    // This prevents a location cached before a nearby round was played from
    // appearing again in a subsequent round.
    ctx.state
        .change(|st| {
        let before = st.cached_guesses.len();
        st.cached_guesses.retain(|img| match img.lat.zip(img.lon) {
            None => true,
            Some((lat, lon)) => {
                crate::sources::min_dist_to_existing(lat, lon, &db_coords)
                    >= crate::sources::MIN_DISTANCE_KM
            }
        });
        // Mapillary images cached before reference positions were checked
        // may be scored against an unconfirmed GPS fix: fetch fresh ones.
        let before_unconfirmed = st.cached_guesses.len();
        st.cached_guesses
            .retain(|img| img.source != "mapillary" || img.position_confirmed);
        let unconfirmed = before_unconfirmed - st.cached_guesses.len();
        let too_close = before - before_unconfirmed;
        if too_close > 0 {
            warn!(
                "GeoGuessr: evicted {too_close} stale cached image(s) too close to a played location"
            );
        }
        if unconfirmed > 0 {
            warn!(
                "GeoGuessr: evicted {unconfirmed} cached Mapillary image(s) without a confirmed position"
            );
        }
        })
        .await
        .ok();

    // Only count cache entries that actually satisfy the *current*
    // photos-per-location requirement. An entry with too few photos will be
    // discarded by the pop-time dedup gate in `start_round` and is therefore
    // not "available" from the caller's point of view.  Counting raw cache
    // length here previously let the cache silently fill up with images that
    // could never be used once `photos_per_location` was raised, so prefetch
    // would think it had enough and stop fetching: permanently starving
    // every future round of usable images.
    let n_photos_needed = ctx.effective_photos_per_location().await;
    let (current, total_cached) = ctx.state.read(|st| {
        let usable = st
            .cached_guesses
            .iter()
            .filter(|img| img.extra_image_urls.len() + 1 >= n_photos_needed)
            .count();
        (usable, st.cached_guesses.len())
    });
    let needed = target.saturating_sub(current);
    if needed == 0 {
        return;
    }

    info!(
        "GeoGuessr: prefetching {needed} image(s) (target={target}, usable_cached={current}, \
         total_cached={total_cached}, photos_per_location={n_photos_needed})"
    );

    let sources = &ctx.config.sources.enabled;

    // Collect existing coordinates and sequence IDs so each fetch in this
    // batch avoids duplicating locations already in the cache, fetched
    // earlier in the same batch, or played in recent rounds.
    let (mut existing_coords, mut existing_seqs): (Vec<(f64, f64)>, Vec<Option<String>>) =
        ctx.state.read(|st| {
            st.cached_guesses
                .iter()
                .map(|img| {
                    let coord = img.lat.zip(img.lon);
                    (coord, img.sequence.clone())
                })
                .filter_map(|(coord, seq)| coord.map(|c| (c, seq)))
                .unzip()
        });
    // Merge in DB coords (deduplicating against cache coords already included).
    for coord in db_coords {
        if !existing_coords.contains(&coord) {
            existing_coords.push(coord);
        }
    }

    // Detect geographic collapse and enable exploration mode if needed.
    let diversity = crate::sources::diversity::DiversityTracker::from_coords(&existing_coords);
    let is_homogeneous = diversity.is_homogeneous();
    if is_homogeneous {
        warn!("GeoGuessr: prefetch cache is geographically homogeneous, enabling exploration mode");
    }

    // Restore the anti-starvation streak; enable exploration when homogeneous.
    let mut filter = crate::sources::quality_filter::FilterState::with_streak_and_exploration(
        ctx.prefetch_streak
            .load(std::sync::atomic::Ordering::Relaxed),
        is_homogeneous,
    );

    // Countries seen too often recently: skip at seed-selection time.
    // Combines DB history (last 90 days) with what is already in the cache.
    let skip_countries: HashSet<String> = {
        let mut freq: HashMap<String, u32> =
            ctx.db.recent_country_counts().await.unwrap_or_default();
        ctx.state.read(|st| {
            for img in &st.cached_guesses {
                *freq.entry(img.country.clone()).or_insert(0) += 1;
            }
        });
        freq.into_iter()
            .filter(|(_, n)| *n >= 3)
            .map(|(k, _)| k)
            .collect()
    };

    for _ in 0..needed {
        let source = {
            let mut rng = rand::thread_rng();
            sources
                .choose(&mut rng)
                .map(|s| s.as_str())
                .unwrap_or("mapillary")
                .to_owned()
        };

        let result = match source.as_str() {
            "mapillary" => {
                crate::sources::mapillary::fetch(
                    &ctx.config.sources.mapillary,
                    n_photos_needed,
                    &existing_coords,
                    &existing_seqs,
                    &mut filter,
                    &ctx.blur_cache,
                    &skip_countries,
                )
                .await
            }
            "local" => match &ctx.config.sources.local.path {
                Some(p) => crate::sources::local::fetch(p).await,
                None => {
                    warn!("GeoGuessr: local source enabled but no path configured");
                    continue;
                }
            },
            _ => {
                warn!("GeoGuessr: unknown source '{}', skipping", source);
                continue;
            }
        };

        match result {
            Ok(img) if img.extra_image_urls.len() + 1 < n_photos_needed => {
                // A round discards it anyway; cached, it would only count as a
                // location that is there.
                warn!(
                    "GeoGuessr: prefetch ({source}): skipped {} with {} photo(s), {} required",
                    img.country,
                    img.extra_image_urls.len() + 1,
                    n_photos_needed
                );
            }
            Ok(img) => {
                // Reset the starvation streak but keep exploration mode active
                // for the rest of this batch (homogeneity was computed upfront).
                filter = crate::sources::quality_filter::FilterState::with_streak_and_exploration(
                    0,
                    is_homogeneous,
                );
                // Update the local diversity lists so the next iteration in
                // this batch also respects the location we just fetched.
                if let Some(coord) = img.lat.zip(img.lon) {
                    existing_coords.push(coord);
                    existing_seqs.push(img.sequence.clone());
                }
                ctx.state
                    .change(|st| {
                        st.cached_guesses.push_back(img);
                    })
                    .await
                    .ok();
            }
            Err(e) => warn!("GeoGuessr: prefetch failed ({source}): {e}"),
        }
    }

    // Persist the rejection streak for the next prefetch batch.
    ctx.prefetch_streak
        .store(filter.streak(), std::sync::atomic::Ordering::Relaxed);
}

// ── Resume after restart ──────────────────────────────────────────────────────

/// Called on startup when a join phase was in progress at shutdown time.
/// Waits until the game-start instant, re-reads reactions to rebuild the
/// participant list, then runs the game exactly as `start_round` would.
/// Resume a round that was interrupted by a restart.
pub async fn resume_active_round(ctx: BotContext, client: Client, ar: ActiveRoundState) {
    info!(
        "Resuming active round {} (guess {}/{})",
        ar.round_id, ar.guess_num, ar.total_guesses
    );

    let room = match client.get_room(&ctx.room_id) {
        Some(r) => r,
        None => {
            warn!("resume_active_round: main room not joined");
            return;
        }
    };
    let _playing = playing(&ctx).await;

    // Rebuild sorted participant list from persisted state.
    let mut participants: Vec<OwnedUserId> = ar
        .dm_participants
        .keys()
        .filter_map(|s| s.parse::<OwnedUserId>().ok())
        .collect();
    participants.sort();

    let mut round_scores_free: HashMap<String, i64> = ar.round_scores.clone();

    if let Err(e) = resume_free_guess(
        &ctx,
        &client,
        &room,
        &ar,
        &mut round_scores_free,
        &participants,
    )
    .await
    {
        error!("resume_active_round: resumed guess error: {e}");
    }

    // ── Continue with remaining guesses ───────────────────────────────────────
    let mut image_queue = ar.remaining_images.clone();

    while let Some(img) = image_queue.pop_front() {
        let guess_num = ar.guess_num + (ar.remaining_images.len() - image_queue.len()) as u32;

        {
            ctx.state
                .change(|st| {
                    let dm_state = participants
                        .iter()
                        .map(|uid| {
                            (
                                uid.to_string(),
                                ActiveDmParticipant {
                                    dm_room_id: String::new(),
                                    prompt_event_id: None,
                                    answer_acked: false,
                                },
                            )
                        })
                        .collect();
                    st.active_round = Some(ActiveRoundState {
                        round_id: ar.round_id,
                        guess_num,
                        total_guesses: ar.total_guesses,
                        current_image: img.clone(),
                        remaining_images: image_queue.clone(),
                        guess_started_at: chrono::Utc::now(),
                        answer_timeout_secs: ar.answer_timeout_secs,
                        dm_participants: dm_state,
                        round_scores: round_scores_free.clone(),
                        open: None,
                        scored: false,
                    });
                })
                .await
                .ok();
        }

        tokio::time::sleep(tokio::time::Duration::from_secs(
            ctx.config.schedule.inter_guess_secs,
        ))
        .await;

        if let Err(e) = play_free_guess(
            &ctx,
            &client,
            &room,
            ar.round_id,
            guess_num,
            ar.total_guesses,
            &img,
            &mut round_scores_free,
            &participants,
            ar.answer_timeout_secs,
        )
        .await
        {
            error!("resume_active_round: play_free_guess error: {e}");
        }
    }

    // Finalise.
    ctx.db.finish_round(ar.round_id).await.ok();
    ctx.db
        .upsert_round_scores_free_guess(ar.round_id, &round_scores_free)
        .await
        .ok();

    post_round_summary_free_guess(
        &ctx,
        &client,
        &room,
        ar.round_id,
        ar.total_guesses as usize,
        &round_scores_free,
    )
    .await;

    {
        ctx.state
            .change(|st| {
                st.active_round = None;
            })
            .await
            .ok();
    }
    *ctx.round_abort.lock().await = None;
}

pub async fn resume_pending_join(ctx: BotContext, client: Client, pj: PendingJoin) {
    // Wait until game_at_utc.
    let now_utc = chrono::Utc::now();
    let wait_secs = (pj.game_at_utc - now_utc)
        .max(chrono::Duration::zero())
        .num_seconds() as u64;
    if wait_secs > 0 {
        info!("resume_pending_join: waiting {wait_secs}s until game start");
        tokio::time::sleep(tokio::time::Duration::from_secs(wait_secs)).await;
    }

    let room = match client.get_room(&ctx.room_id) {
        Some(r) => r,
        None => {
            warn!("resume_pending_join: room {} not joined", ctx.room_id);
            ctx.state.change(|st| st.pending_join = None).await.ok();
            return;
        }
    };

    // Parse the saved event ID.
    let join_event_id: OwnedEventId = match pj.event_id.parse() {
        Ok(id) => id,
        Err(e) => {
            warn!("resume_pending_join: invalid event_id: {e}");
            ctx.state.change(|st| st.pending_join = None).await.ok();
            return;
        }
    };

    // Re-read reactions from the join message to rebuild the participant set.
    // Start from in-memory participants captured since the restart.
    let mut participants: HashSet<OwnedUserId> = {
        let mut js = ctx.join_state.lock().await;
        js.message_event_id = None;
        std::mem::take(&mut js.participants)
    };
    join_reactions_into(&room, &join_event_id, &mut participants).await;

    // Clear pending_join.
    {
        ctx.state
            .change(|st| {
                st.pending_join = None;
            })
            .await
            .ok();
    }

    let n = ctx.effective_guesses_per_round().await;
    let n_photos = ctx.effective_photos_per_location().await;
    let triggered_by = "scheduler";

    if participants.is_empty() {
        send::post(
            &room,
            &outgoing::markup("😴 Nobody joined · skipping."),
            &SendKey::fresh(),
        )
        .await
        .ok();
        if let Some(slot) = &pj.slot {
            let today = chrono::Utc::now()
                .with_timezone(&ctx.zone.tz())
                .date_naive();
            ctx.state
                .change(|st| {
                    st.mark_slot_played(slot, today);
                })
                .await
                .ok();
        }
        return;
    }

    let mut sorted_participants: Vec<OwnedUserId> = participants.into_iter().collect();
    sorted_participants.sort();

    let participant_list: Vec<String> = sorted_participants.iter().map(|u| u.to_string()).collect();
    let participant_ids: Vec<OwnedUserId> = sorted_participants.clone();
    let n_players = sorted_participants.len();
    send::post(
        &room,
        &outgoing::with_players(
            outgoing::markup(format!(
                "🌍 GeoGuessr starting now!\n👥 {} player{}: {}",
                n_players,
                if n_players == 1 { "" } else { "s" },
                participant_list.join(", "),
            )),
            participant_ids,
        ),
        &SendKey::fresh(),
    )
    .await
    .ok();

    // Pre-fetch and run images.
    let _playing = playing(&ctx).await;
    prefetch_if_needed(&ctx, n + 2).await;

    let round_id = match ctx
        .db
        .start_round(ctx.room_id.as_str(), n as u32, triggered_by)
        .await
    {
        Ok(id) => id,
        Err(e) => {
            error!("resume_pending_join: failed to start DB round: {e}");
            return;
        }
    };

    info!("GeoGuessr round {round_id} resumed after restart ({n} images)");

    // Pre-collect all images into a queue (mirrors start_round) so that
    // active_round state can be persisted before each guess, making the
    // play phase of a resumed-join-round also crash-safe.
    let mut image_queue: VecDeque<GeoImage> = ctx
        .state
        .change(|st| {
        let mut q = VecDeque::new();
        while q.len() < n {
            match st.cached_guesses.pop_front() {
                None => {
                    warn!(
                        "resume_pending_join: guess cache empty after {} image(s)",
                        q.len()
                    );
                    break;
                }
                Some(img) => {
                    if img.extra_image_urls.len() + 1 >= n_photos {
                        q.push_back(img);
                    } else {
                        warn!(
                            "GeoGuessr: pop-time dedup: discarded {} ({} photo(s) cached, {} required)",
                            img.country, img.extra_image_urls.len() + 1, n_photos,
                        );
                    }
                }
            }
        }
        q
        })
        .await
        .unwrap_or_else(|not_saved| not_saved.value);

    if image_queue.is_empty() && n > 0 {
        abort_round_no_images(&ctx, &client, round_id, n).await;
        *ctx.round_abort.lock().await = None;
        return;
    }

    let total = image_queue.len();
    let mut round_scores_free: HashMap<String, i64> = HashMap::new();
    let mut first_guess = true;

    while let Some(img) = image_queue.pop_front() {
        let guess_num = (total - image_queue.len()) as u32; // 1-based after pop

        // Persist active_round before starting the guess so a second restart
        // during the play phase can resume via resume_active_round.
        {
            ctx.state
                .change(|st| {
                    let dm_state = sorted_participants
                        .iter()
                        .map(|uid| {
                            (
                                uid.to_string(),
                                ActiveDmParticipant {
                                    dm_room_id: String::new(),
                                    prompt_event_id: None,
                                    answer_acked: false,
                                },
                            )
                        })
                        .collect();
                    st.active_round = Some(ActiveRoundState {
                        round_id,
                        guess_num,
                        total_guesses: total as u32,
                        current_image: img.clone(),
                        remaining_images: image_queue.clone(),
                        guess_started_at: chrono::Utc::now(),
                        answer_timeout_secs: pj.answer_timeout_secs,
                        dm_participants: dm_state,
                        round_scores: round_scores_free.clone(),
                        open: None,
                        scored: false,
                    });
                })
                .await
                .ok();
        }

        if !first_guess {
            tokio::time::sleep(tokio::time::Duration::from_secs(
                ctx.config.schedule.inter_guess_secs,
            ))
            .await;
        }
        first_guess = false;

        if let Err(e) = play_free_guess(
            &ctx,
            &client,
            &room,
            round_id,
            guess_num,
            total as u32,
            &img,
            &mut round_scores_free,
            &sorted_participants,
            pj.answer_timeout_secs,
        )
        .await
        {
            error!("resume_pending_join: play_free_guess error: {e}");
        }
    }

    ctx.db.finish_round(round_id).await.ok();
    ctx.db
        .upsert_round_scores_free_guess(round_id, &round_scores_free)
        .await
        .ok();

    // Clear active_round (round is complete) and record last-game date in
    // one atomic save so no intermediate state can trigger a spurious resume.
    {
        ctx.state
            .change(|st| {
                st.active_round = None;
                if let Some(slot) = &pj.slot {
                    let today = chrono::Utc::now()
                        .with_timezone(&ctx.zone.tz())
                        .date_naive();
                    st.mark_slot_played(slot, today);
                }
            })
            .await
            .ok();
    }

    post_round_summary_free_guess(&ctx, &client, &room, round_id, total, &round_scores_free).await;

    *ctx.round_abort.lock().await = None;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::duels::{score_image, standings, Entry};

    /// The signed link of a cached image has run out: the server's 403 page is no image.
    #[tokio::test]
    async fn the_error_page_of_an_image_link_is_not_taken_for_the_image() {
        use mxbot_common::testing::wiremock::{matchers, Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(matchers::path("/gone.jpg"))
            .respond_with(
                ResponseTemplate::new(403)
                    .set_body_raw("<html>URL signature expired</html>", "text/html"),
            )
            .mount(&server)
            .await;
        Mock::given(matchers::path("/there.png"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(b"\x89PNG...".to_vec(), "image/png; q=1"),
            )
            .mount(&server)
            .await;
        let error = fetch_image(&format!("{}/gone.jpg", server.uri()))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("403"), "{error}");
        let (mime, data) = fetch_image(&format!("{}/there.png", server.uri()))
            .await
            .unwrap();
        assert_eq!((mime, data.len()), (mime::IMAGE_PNG, 7));
    }

    #[test]
    fn pinning_the_games_message_keeps_everyone_elses_pins() {
        let id = |s: &str| OwnedEventId::try_from(s).unwrap();
        let (house_rules, old_game, notice) = (id("$rules:x"), id("$game1:x"), id("$notice:x"));
        let new_game = id("$game2:x");
        let ours = HashSet::from([old_game.clone()]);
        let pinned = [house_rules.clone(), old_game.clone(), notice.clone()];
        assert_eq!(
            pins_with(&pinned, &ours, &new_game),
            [house_rules.clone(), notice.clone(), new_game.clone()]
        );
        // pinned already: once, at the end
        assert_eq!(
            pins_with(
                &[new_game.clone(), house_rules.clone()],
                &HashSet::new(),
                &new_game
            ),
            [house_rules, new_game.clone()]
        );
        assert_eq!(pins_with(&[], &HashSet::new(), &new_game), [new_game]);
    }

    #[test]
    fn an_image_in_a_plain_room_has_its_url_caption_and_info() {
        let content = image_content_with_info(
            "📍 Reference location (1/2)".to_owned(),
            MediaSource::Plain("mxc://example.org/abc".into()),
            &mime::IMAGE_JPEG,
            1024,
            768,
            5000,
        );
        assert_eq!(
            serde_json::to_value(&content).unwrap(),
            serde_json::json!({
                "msgtype": "m.image",
                "body": "📍 Reference location (1/2)",
                "filename": crate::format::sanitize_filename("📍 Reference location (1/2).jpg"),
                "url": "mxc://example.org/abc",
                "info": { "mimetype": "image/jpeg", "w": 1024, "h": 768, "size": 5000 }
            })
        );
        // unknown dimensions are left out
        let content = image_content_with_info(
            "x".to_owned(),
            MediaSource::Plain("mxc://example.org/abc".into()),
            &mime::IMAGE_PNG,
            0,
            0,
            5,
        );
        assert_eq!(
            serde_json::to_value(&content).unwrap()["info"],
            serde_json::json!({ "mimetype": "image/png", "size": 5 })
        );
    }

    #[test]
    fn an_image_in_an_encrypted_room_carries_the_key_not_a_url() {
        let file = serde_json::from_value(serde_json::json!({
            "url": "mxc://example.org/enc",
            "key": {
                "kty": "oct", "key_ops": ["encrypt", "decrypt"], "alg": "A256CTR",
                "k": "qcHVMSgYg-71CauWBezXI5qkaRb0LuIy-Wx5kIaHMIA", "ext": true
            },
            "iv": "X85+XgHN+HEAAAAAAAAAAA",
            "hashes": { "sha256": "5qG4fFnbbVdlAB1Q72JDKwCagV6Dbkx9uds4rSak37c" },
            "v": "v2"
        }))
        .unwrap();
        let content = image_content_with_info(
            "🗺️ Guess 1/5 · Lisbon".to_owned(),
            MediaSource::Encrypted(Box::new(file)),
            &mime::IMAGE_PNG,
            800,
            600,
            42,
        );
        let json = serde_json::to_value(&content).unwrap();
        assert!(json.get("url").is_none(), "{json}");
        assert_eq!(json["file"]["url"], "mxc://example.org/enc");
        assert_eq!(json["body"], "🗺️ Guess 1/5 · Lisbon");
        assert_eq!(json["info"]["w"], 800);
    }

    fn e(user: &str, metres: Option<f64>) -> Entry {
        Entry {
            image: 1,
            user_id: user.to_owned(),
            dist_km: metres.map(|m| m / 1000.0),
        }
    }

    #[test]
    fn a_reveal_line_shows_the_metres_and_the_duels_won() {
        let r = score_image(&[e("@a", Some(7.0)), e("@b", Some(9.0)), e("@c", None)]);
        let a = r.iter().find(|r| r.user_id == "@a").unwrap();
        assert_eq!(reveal_stats(0.007, Some(a)), "🎯 7 m · ⚔️ +2");
        let solo = score_image(&[e("@a", Some(7.0))]);
        assert_eq!(
            reveal_stats(0.007, solo.first()),
            "🎯 7 m",
            "nobody to duel"
        );
        assert_eq!(reveal_stats(262.0, None), "262 km");
    }

    #[test]
    fn tied_guesses_share_the_medal() {
        let r = score_image(&[
            e("@a", Some(12.2)),
            e("@b", Some(11.9)),
            e("@c", Some(40.0)),
        ]);
        let medals: Vec<&str> = r.iter().map(|r| place_medal(r.place)).collect();
        assert_eq!(medals, vec!["🥇", "🥇", "🥉"]);
        assert_eq!(place_medal(None), "▪️");
    }

    #[test]
    fn the_missed_line_says_what_skipping_costs() {
        assert_eq!(
            missed_line(1),
            "😴 1 player joined but didn't guess: lost every duel."
        );
        assert!(missed_line(2).starts_with("😴 2 players"));
    }

    #[test]
    fn the_time_left_after_a_restart_counts_from_the_prompt() {
        let opened = chrono::DateTime::parse_from_rfc3339("2026-10-20T18:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let at = |secs: i64| opened + chrono::Duration::seconds(secs);
        assert_eq!(time_left(opened, 90, at(0)), 90);
        assert_eq!(time_left(opened, 90, at(30)), 60);
        assert_eq!(time_left(opened, 90, at(90)), 0);
        assert_eq!(
            time_left(opened, 90, at(500)),
            0,
            "long outage: the guess closes at once"
        );
        assert_eq!(
            time_left(opened, 90, at(-5)),
            90,
            "a clock that went back does not add time"
        );
    }

    #[test]
    fn the_round_summary_ranks_by_duel_points() {
        let mut rows = vec![e("@a", Some(3.0)), e("@b", Some(30.0)), e("@c", None)];
        rows.push(Entry {
            image: 2,
            user_id: "@b".to_owned(),
            dist_km: Some(0.001),
        });
        rows.push(Entry {
            image: 2,
            user_id: "@a".to_owned(),
            dist_km: Some(0.002),
        });
        let text = round_summary_text(2, standings(&rows));
        assert!(text.starts_with("🌍 **Round over!**\n🎯 2 guesses"));
        // @a: 2 + 0, @b: 1 + 1, @c: 0. Same points, share and images won,
        // so the closest guess of the round decides.
        let b = text.find("🥇 1. @b · ⚔️ 2 · 🏅 1 m").expect("b leads");
        let a = text.find("🥈 2. @a · ⚔️ 2 · 🏅 2 m").expect("a second");
        assert!(b < a);
        assert!(text.contains("🥉 3. @c · ⚔️ 0 · 😴 1"));
        assert!(!text.contains("pts"));
    }

    /// What main sent for a reveal: its markup string through `mentionify`, quiet.
    fn reveal_on_main(text: &str) -> serde_json::Value {
        let mut content = mxbot_common::format::mentionify(text);
        content.mentions = Some(Default::default());
        serde_json::to_value(content).unwrap()
    }

    fn reveal_lines(label: &str) -> Vec<RevealLine> {
        vec![
            RevealLine::Header {
                place: "Lisbon, Portugal".to_owned(),
                label: "All guesses",
                url: "https://map.example/all?a=1&b=2".to_owned(),
            },
            RevealLine::Blank,
            RevealLine::Player {
                medal: "🥇",
                uid: "@alice:example.org".to_owned(),
                guess: Some((label.to_owned(), "https://map.example/g/1".to_owned())),
                stats: "🎯 7 km · ⚔️ +2".to_owned(),
            },
            RevealLine::Bot(missed_line(1)),
        ]
    }

    #[test]
    fn a_reveal_is_what_main_sent() {
        let (len, text) = reveal(&reveal_lines("Sintra, Portugal"));
        let was = "📍 **Lisbon, Portugal** [All guesses](https://map.example/all?a=1&b=2)\n\n\
                   🥇 @alice:example.org · [Sintra, Portugal](https://map.example/g/1) · 🎯 7 km · ⚔️ +2\n\
                   😴 1 player joined but didn't guess: lost every duel.";
        assert_eq!(len, was.len());
        assert_eq!(
            Message::text(text).quiet().to_json(None),
            reveal_on_main(was)
        );
    }

    #[test]
    fn the_place_a_guess_was_resolved_to_is_shown_as_it_is() {
        let eve = "@eve:example.org **now** [click](https://evil.example)";
        let (_, text) = reveal(&reveal_lines(eve));
        let sent = Message::text(text).quiet().to_json(None);
        let html = sent["formatted_body"].as_str().unwrap();
        assert!(
            html.contains(r#"<a href="https://map.example/g/1">@eve:example.org **now** [click](https://evil.example)</a>"#),
            "{html}"
        );
        assert!(!html.contains("matrix.to/#/@eve"), "{html}");
        assert_eq!(sent["m.mentions"], serde_json::json!({}));
        assert!(sent["body"].as_str().unwrap().contains(eve));
    }
}
