//! How geoguessr-bot's messages are built.
//!
//! Most of them are the bot's own words with values it formed itself (counts, times, raw
//! MXIDs that become pills, links to its own pages, the names of its own list of places):
//! [`markup`] reads them as before. What comes from outside (a place a guess was resolved to,
//! what a player typed) goes in with [`Text::push`] and is shown as it is.

use mxbot_common::{
    format::{Message, Text},
    matrix_sdk::ruma::{OwnedUserId, UserId},
};

/// The bot's own markup ([`Text::trusted_markup`]): `@user:server` in it is a pill that
/// notifies, as `mentionify` read it.
pub fn markup(text: impl Into<String>) -> Message {
    Message::text(Text::new().trusted_markup(text))
}

/// `message`, notifying `players` too.
pub fn with_players(message: Message, players: Vec<OwnedUserId>) -> Message {
    players
        .iter()
        .fold(message, |message, user| message.mention(user))
}

/// `user` as a pill that notifies them, labelled with their localpart (as `mentionify` did).
pub fn player(text: Text, user: &UserId) -> Text {
    text.mention(user, user.localpart())
}

/// `user` as a pill that notifies nobody.
pub fn player_pill(text: Text, user: &UserId) -> Text {
    text.pill(user, user.localpart())
}

#[cfg(test)]
mod tests {
    use mxbot_common::matrix_sdk::ruma::{owned_user_id, user_id};
    use serde_json::{json, Value};

    use super::*;

    /// What `main` sent for `text`: `mentionify` (the earlier code, still in mxbot-common),
    /// with the `m.mentions` the port always sets.
    fn on_main(
        content: mxbot_common::matrix_sdk::ruma::events::room::message::RoomMessageEventContent,
    ) -> Value {
        let mut value = serde_json::to_value(content).unwrap();
        if value.get("m.mentions").is_none() {
            value["m.mentions"] = json!({});
        }
        value
    }

    fn old(text: &str) -> Value {
        on_main(mxbot_common::format::mentionify(text))
    }

    #[test]
    fn the_bots_messages_are_what_main_sent() {
        for text in [
            "😴 Nobody joined · skipping.",
            "🌍 Guess 2/5 · ⏳ 1 min\n📍 Where is this?\n💬 Type **!guess** with a city, a country or lat,lon",
            "[🗺️ alice](https://geo.example/g/tok)  ·  [🗺️ bob](https://geo.example/g/t2)",
            "🏁 Round · 🥇 @alice:example.org · 3",
        ] {
            assert_eq!(markup(text).to_json(None), old(text), "{text}");
        }
        // the join prompt notifies the room, the start notifies the players
        let join = "🌍 GeoGuessr starts in 5 min! @room\n👇 React with your flag to join.";
        let mut join_old = old(join);
        join_old["m.mentions"] = json!({"room": true});
        assert_eq!(markup(join).mention_room().to_json(None), join_old);
        let start =
            "🌍 GeoGuessr starting now!\n👥 2 players: @alice:example.org, @bob:example.org";
        let players = vec![
            owned_user_id!("@alice:example.org"),
            owned_user_id!("@bob:example.org"),
        ];
        assert_eq!(
            with_players(markup(start), players).to_json(None)["m.mentions"],
            json!({"user_ids": ["@alice:example.org", "@bob:example.org"]})
        );
        assert_eq!(
            with_players(markup(start), vec![]).to_json(None),
            old(start),
            "the text's pills already mention the players"
        );
    }

    #[test]
    fn a_countdown_edit_notifies_nobody_as_before() {
        use mxbot_common::{
            format::Notify,
            matrix_sdk::ruma::{event_id, events::room::message::ReplacementMetadata},
        };
        let text = "🌍 Guess 2/5 · ⏳ 30 s ▓▓░░";
        let target = event_id!("$prompt:example.org");
        let new = markup(text).edit(target, Notify::Everyone).to_json(None);
        let mut was = serde_json::to_value(
            mxbot_common::format::mentionify(text)
                .make_replacement(ReplacementMetadata::new(target.to_owned(), None)),
        )
        .unwrap();
        // main's edit carried no m.mentions; now an empty one, at the top and in m.new_content
        assert!(was.get("m.mentions").is_none());
        was["m.mentions"] = json!({});
        was["m.new_content"]["m.mentions"] = json!({});
        assert_eq!(new, was);
    }

    #[test]
    fn a_players_typed_guess_is_shown_as_it_is() {
        let eve = "@eve:example.org **now** [click](https://evil.example)";
        let alice = user_id!("@alice:example.org");
        let text = player(Text::new().markup("✅ "), alice)
            .markup(", your guess \"")
            .push(eve)
            .markup("\" is in.");
        let sent = Message::text(text).to_json(None);
        assert_eq!(
            sent["body"],
            format!("✅ alice, your guess \"{eve}\" is in.")
        );
        assert_eq!(
            sent["m.mentions"],
            json!({"user_ids": ["@alice:example.org"]})
        );
        assert!(
            sent["formatted_body"]
                .as_str()
                .unwrap()
                .contains("&quot;@eve:example.org **now** [click](https://evil.example)&quot;"),
            "{sent}"
        );
        // main read the guess as markup: eve was a pill and was notified
        let was = old(&format!(
            "✅ @alice:example.org, your guess \"{eve}\" is in."
        ));
        assert_eq!(
            was["m.mentions"],
            json!({"user_ids": ["@alice:example.org", "@eve:example.org"]})
        );
    }
}
