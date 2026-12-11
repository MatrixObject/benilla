//! The chat router across the FFI boundary: a wire `SMSG_MESSAGE_CHAT` becomes the `CHAT_MSG_*`
//! event the stock `ChatFrame_OnEvent` prints, queued on the network thread and fired on the UI
//! tick.
//!
//! Port of the app's `crates/benilla-app/src/ui_chat/{event,frames}.rs` for the types the wire
//! carries: the same ten `arg1..arg10` in the reference's order, the same `CHAT_MSG_<ChatTypeInfo
//! key>` event name (`ChatFrame.lua` recovers the key with `strsub(event, 10)`), the same
//! `<AFK>`/`<DND>`/`<GM>` tag token and the same language-name table. The combat log never arrives
//! as wire chat in 1.12, so an unmapped type byte is dropped, exactly as the app's router does.

use std::cell::Cell;
use std::sync::{Mutex, OnceLock};

use benilla_protocol::messages::{
    channel_notice as notice_byte, chat_tag, ChannelNoticeTail, ChannelNotify, ChatMessage,
    ObjectFields,
};
use benilla_ui::script::{ScriptValue, UiScript};

use crate::net;

/// One `CHAT_MSG_*` fire's `arg1..arg10`, in the reference order and types
/// (`"%s%s%s%s%s%s%d%d%s%d"`): ten values, never nil, because `ChatFrame_OnEvent` compares
/// `arg7 > 0` bare. arg1 body/notice token, arg2 speaker, arg3 language, arg4 channel display
/// ("N. Name"), arg5 second name, arg6 `AFK`/`DND`/`GM`, arg7 zone ChannelID, arg8 local channel
/// number, arg9 channel name without its number.
#[allow(clippy::too_many_arguments)]
fn ten_args(
    arg1: String,
    arg2: String,
    arg3: String,
    arg4: String,
    arg5: String,
    arg6: String,
    arg7: u32,
    arg8: u32,
    arg9: String,
) -> Vec<ScriptValue> {
    vec![
        ScriptValue::Str(arg1),
        ScriptValue::Str(arg2),
        ScriptValue::Str(arg3),
        ScriptValue::Str(arg4),
        ScriptValue::Str(arg5),
        ScriptValue::Str(arg6),
        ScriptValue::Int(i64::from(arg7)),
        ScriptValue::Int(i64::from(arg8)),
        ScriptValue::Str(arg9),
        ScriptValue::Int(0),
    ]
}

/// A plain `CHAT_MSG_SYSTEM` line (the `/chatlist` answer, a channel command's refusal): the
/// stock `ChatFrame_OnEvent` prints arg1 verbatim, but it still reads the other nine.
pub(crate) fn push_system_line(text: String) {
    net::push_chat_event(
        "CHAT_MSG_SYSTEM",
        ten_args(
            text,
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            0,
            0,
            String::new(),
        ),
    );
}

/// Our local channel slots, claimed in `YOU_JOINED` order (the reference's `ChannelState`): the
/// local number behind `"N. "` and `ChatTypeInfo["CHANNEL"..arg8]`. A freed slot stays a hole so
/// the other channels keep their numbers.
fn channel_slots() -> &'static Mutex<[Option<String>; 10]> {
    static SLOTS: OnceLock<Mutex<[Option<String>; 10]>> = OnceLock::new();
    SLOTS.get_or_init(|| Mutex::new(std::array::from_fn(|_| None)))
}

fn channel_number(name: &str) -> Option<u32> {
    let slots = channel_slots().lock().unwrap_or_else(|e| e.into_inner());
    slots
        .iter()
        .position(|slot| {
            slot.as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        })
        .map(|i| i as u32 + 1)
}

/// Claim the first free slot for `name`; `0` when all ten are taken (the reference's
/// `ERR_TOO_MANY_CHAT_CHANNELS` still lets the join send, and the line then prints unstamped).
fn claim_channel(name: &str) -> u32 {
    let mut slots = channel_slots().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = slots.iter().position(|slot| {
        slot.as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case(name))
    }) {
        return i as u32 + 1;
    }
    match slots.iter().position(Option::is_none) {
        Some(i) => {
            slots[i] = Some(name.to_string());
            i as u32 + 1
        }
        None => 0,
    }
}

fn free_channel(name: &str) {
    let mut slots = channel_slots().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = slots.iter().position(|slot| {
        slot.as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case(name))
    }) {
        slots[i] = None;
    }
}

/// `arg4`/`arg8` for a channel name: `("N. Name", N)` when we hold a slot, else the name alone
/// (`ChannelState::stamp_channel`, `0x49aa48`). arg7 stays 0: that ChannelID comes from
/// `ChatChannels.dbc`, which a custom channel also sends 0 for, and `ChatFrame` accepts it.
fn stamp_channel(name: &str) -> (String, u32) {
    match channel_number(name) {
        Some(n) => (format!("{n}. {name}"), n),
        None => (name.to_string(), 0),
    }
}

fn unit_name(guid: u64) -> String {
    if guid == 0 {
        return String::new();
    }
    net::ui_names()
        .get(&guid)
        .cloned()
        .or_else(|| net::ui_roster_name(guid))
        .unwrap_or_default()
}

/// The `CHAT_MSG_*` event a notice byte becomes (the reference's `0x49c60c` jump table): member
/// joins/leaves are `CHANNEL_JOIN`/`LEAVE`, our own and the moderation answers are
/// `CHANNEL_NOTICE(_USER)`, `MODE_CHANGE` prints nothing.
fn notice_kind(byte: u8) -> Option<&'static str> {
    use notice_byte as n;
    Some(match byte {
        n::JOINED => "CHAT_MSG_CHANNEL_JOIN",
        n::LEFT => "CHAT_MSG_CHANNEL_LEAVE",
        n::MODE_CHANGE => return None,
        n::YOU_JOINED
        | n::YOU_LEFT
        | n::WRONG_PASSWORD
        | n::NOT_MEMBER
        | n::NOT_MODERATOR
        | n::NOT_OWNER
        | n::MUTED
        | n::BANNED
        | n::THROTTLED => "CHAT_MSG_CHANNEL_NOTICE",
        n::PASSWORD_CHANGED
        | n::OWNER_CHANGED
        | n::PLAYER_NOT_FOUND
        | n::CHANNEL_OWNER
        | n::ANNOUNCEMENTS_ON
        | n::ANNOUNCEMENTS_OFF
        | n::MODERATION_ON
        | n::MODERATION_OFF
        | n::PLAYER_KICKED
        | n::PLAYER_BANNED
        | n::PLAYER_UNBANNED
        | n::PLAYER_NOT_BANNED
        | n::PLAYER_ALREADY_MEMBER
        | n::INVITE
        | n::INVITE_WRONG_FACTION
        | n::WRONG_FACTION
        | n::INVALID_NAME
        | n::NOT_MODERATED
        | n::PLAYER_INVITED
        | n::PLAYER_INVITE_BANNED => "CHAT_MSG_CHANNEL_NOTICE_USER",
        _ => "CHAT_MSG_SYSTEM",
    })
}

/// The `arg1` token of a notice, read as `CHAT_<token>_NOTICE` by `ChatFrame_OnEvent`
/// (`GlobalStrings.lua:494-745`).
fn notice_token(byte: u8) -> Option<&'static str> {
    use notice_byte as n;
    Some(match byte {
        n::YOU_JOINED => "YOU_JOINED",
        n::YOU_LEFT => "YOU_LEFT",
        n::WRONG_PASSWORD => "WRONG_PASSWORD",
        n::NOT_MEMBER => "NOT_MEMBER",
        n::NOT_MODERATOR => "NOT_MODERATOR",
        n::PASSWORD_CHANGED => "PASSWORD_CHANGED",
        n::OWNER_CHANGED => "OWNER_CHANGED",
        n::PLAYER_NOT_FOUND => "PLAYER_NOT_FOUND",
        n::NOT_OWNER => "NOT_OWNER",
        n::CHANNEL_OWNER => "CHANNEL_OWNER",
        n::ANNOUNCEMENTS_ON => "ANNOUNCEMENTS_ON",
        n::ANNOUNCEMENTS_OFF => "ANNOUNCEMENTS_OFF",
        n::MODERATION_ON => "MODERATION_ON",
        n::MODERATION_OFF => "MODERATION_OFF",
        n::MUTED => "MUTED",
        n::PLAYER_KICKED => "PLAYER_KICKED",
        n::BANNED => "BANNED",
        n::PLAYER_BANNED => "PLAYER_BANNED",
        n::PLAYER_UNBANNED => "PLAYER_UNBANNED",
        n::PLAYER_NOT_BANNED => "PLAYER_NOT_BANNED",
        n::PLAYER_ALREADY_MEMBER => "PLAYER_ALREADY_MEMBER",
        n::INVITE => "INVITE",
        n::INVITE_WRONG_FACTION => "INVITE_WRONG_FACTION",
        n::WRONG_FACTION => "WRONG_FACTION",
        n::INVALID_NAME => "INVALID_NAME",
        n::NOT_MODERATED => "NOT_MODERATED",
        n::PLAYER_INVITED => "PLAYER_INVITED",
        n::PLAYER_INVITE_BANNED => "PLAYER_INVITE_BANNED",
        n::THROTTLED => "THROTTLED",
        _ => return None,
    })
}

/// One `SMSG_CHANNEL_NOTIFY` as the chat frame's line. Runs on the network thread; the slot is
/// claimed before a `YOU_JOINED` line and freed after a `YOU_LEFT` line, so the leave line keeps
/// its number and colour.
pub(crate) fn channel_notice(ev: &ChannelNotify) {
    use notice_byte as n;
    let byte = ev.notice;
    if byte == n::YOU_JOINED {
        claim_channel(&ev.channel);
    }
    let Some(event) = notice_kind(byte) else {
        return;
    };
    let (a, b) = match &ev.tail {
        ChannelNoticeTail::Guid(g) | ChannelNoticeTail::Actor(g) => (unit_name(*g), String::new()),
        ChannelNoticeTail::Actors { target, source } => (unit_name(*target), unit_name(*source)),
        ChannelNoticeTail::Name(name) => (name.clone(), String::new()),
        ChannelNoticeTail::YouJoined { .. }
        | ChannelNoticeTail::Empty
        | ChannelNoticeTail::ModeChange { .. } => (String::new(), String::new()),
    };
    let (display, number) = stamp_channel(&ev.channel);
    let arg1 = if event == "CHAT_MSG_CHANNEL_NOTICE" || event == "CHAT_MSG_CHANNEL_NOTICE_USER" {
        notice_token(byte).unwrap_or_default().to_string()
    } else {
        String::new()
    };
    net::push_chat_event(
        event,
        ten_args(
            arg1,
            a,
            String::new(),
            display,
            b,
            String::new(),
            0,
            number,
            ev.channel.clone(),
        ),
    );
    if byte == n::YOU_LEFT {
        free_channel(&ev.channel);
    }
}

/// One `SMSG_CHANNEL_LIST` as `CHAT_MSG_CHANNEL_LIST`: arg1 is the member list, arg4 the stamped
/// channel, and the stock frame composes `CHAT_CHANNEL_LIST_GET` around them.
pub(crate) fn channel_list(channel: &str, members: &[(u64, u8)]) {
    let names: Vec<String> = members
        .iter()
        .map(|(guid, _)| unit_name(*guid))
        .filter(|name| !name.is_empty())
        .collect();
    let (display, number) = stamp_channel(channel);
    net::push_chat_event(
        "CHAT_MSG_CHANNEL_LIST",
        ten_args(
            names.join(", "),
            String::new(),
            String::new(),
            display,
            String::new(),
            String::new(),
            0,
            number,
            channel.to_string(),
        ),
    );
}

pub(crate) struct PendingTextEmote {
    pub(crate) performer: u64,
    pub(crate) text_id: u32,
    pub(crate) target: String,
    pub(crate) tries: u16,
}

pub(crate) fn flush_text_emotes() {
    const NAME_MAX_TRIES: u16 = 120;
    let pending = net::drain_text_emotes();
    if pending.is_empty() {
        return;
    }
    let Some(catalog) = net::ui_emote_texts() else {
        return;
    };
    let names = net::ui_names();
    let self_guid = net::ui_self_guid();
    let your_name = net::ui_roster_name(self_guid);
    let mut still = Vec::new();
    for mut p in pending {
        let performer_name = names
            .get(&p.performer)
            .cloned()
            .or_else(|| net::ui_roster_name(p.performer));
        if (performer_name.is_none() || your_name.is_none()) && p.tries < NAME_MAX_TRIES {
            p.tries += 1;
            still.push(p);
            continue;
        }
        let (Some(performer_name), Some(your_name)) = (performer_name, your_name.as_deref()) else {
            continue;
        };
        let Some(text) = catalog.compose(
            p.text_id,
            &benilla_formats::EmoteLine {
                performer: &performer_name,
                performer_is_you: p.performer == self_guid,
                performer_female: net::ui_unit_female(p.performer),
                target: &p.target,
                your_name,
            },
        ) else {
            continue;
        };
        net::push_chat_event(
            "CHAT_MSG_TEXT_EMOTE",
            ten_args(
                text,
                performer_name,
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                0,
                0,
                String::new(),
            ),
        );
    }
    net::requeue_text_emotes(still);
}

pub(crate) fn enqueue_text(guid: u64, text_id: u32, target: String) {
    net::push_text_emote(guid, text_id, target);
}

/// The reference's event name for a wire type byte; `None` for a type it never sends as chat.
fn event_name(chat_type: u8) -> Option<&'static str> {
    use benilla_protocol::messages as m;
    Some(match chat_type {
        m::CHAT_MSG_SAY => "CHAT_MSG_SAY",
        m::CHAT_MSG_PARTY => "CHAT_MSG_PARTY",
        m::CHAT_MSG_RAID => "CHAT_MSG_RAID",
        m::CHAT_MSG_GUILD => "CHAT_MSG_GUILD",
        m::CHAT_MSG_OFFICER => "CHAT_MSG_OFFICER",
        m::CHAT_MSG_YELL => "CHAT_MSG_YELL",
        m::CHAT_MSG_WHISPER => "CHAT_MSG_WHISPER",
        m::CHAT_MSG_WHISPER_INFORM => "CHAT_MSG_WHISPER_INFORM",
        m::CHAT_MSG_EMOTE => "CHAT_MSG_EMOTE",
        m::CHAT_MSG_SYSTEM => "CHAT_MSG_SYSTEM",
        m::CHAT_MSG_MONSTER_SAY => "CHAT_MSG_MONSTER_SAY",
        m::CHAT_MSG_MONSTER_YELL => "CHAT_MSG_MONSTER_YELL",
        m::CHAT_MSG_MONSTER_EMOTE => "CHAT_MSG_MONSTER_EMOTE",
        m::CHAT_MSG_CHANNEL => "CHAT_MSG_CHANNEL",
        m::CHAT_MSG_AFK => "CHAT_MSG_AFK",
        m::CHAT_MSG_DND => "CHAT_MSG_DND",
        m::CHAT_MSG_IGNORED => "CHAT_MSG_IGNORED",
        m::CHAT_MSG_MONSTER_WHISPER | m::CHAT_MSG_RAID_BOSS_WHISPER => "CHAT_MSG_MONSTER_WHISPER",
        m::CHAT_MSG_RAID_LEADER => "CHAT_MSG_RAID_LEADER",
        m::CHAT_MSG_RAID_WARNING => "CHAT_MSG_RAID_WARNING",
        m::CHAT_MSG_RAID_BOSS_EMOTE => "CHAT_MSG_RAID_BOSS_EMOTE",
        m::CHAT_MSG_FILTERED => "CHAT_MSG_FILTERED",
        m::CHAT_MSG_BATTLEGROUND => "CHAT_MSG_BATTLEGROUND",
        m::CHAT_MSG_BATTLEGROUND_LEADER => "CHAT_MSG_BATTLEGROUND_LEADER",
        m::CHAT_MSG_BG_SYSTEM_NEUTRAL => "CHAT_MSG_BG_SYSTEM_NEUTRAL",
        m::CHAT_MSG_BG_SYSTEM_ALLIANCE => "CHAT_MSG_BG_SYSTEM_ALLIANCE",
        m::CHAT_MSG_BG_SYSTEM_HORDE => "CHAT_MSG_BG_SYSTEM_HORDE",
        _ => return None,
    })
}

/// The `arg6` flag token, shown as the name's `<AFK>`/`<DND>`/`<GM>` prefix.
fn flag_of_tag(chat_tag: u8) -> &'static str {
    match chat_tag {
        chat_tag::AFK => "AFK",
        chat_tag::DND => "DND",
        chat_tag::GM => "GM",
        _ => "",
    }
}

/// The 1.12 language names by id (vmangos `LANG_*`); id 0 and unknown ids answer empty, which is
/// what suppresses the `[Orcish]` header (`ChatFrame.lua:1442` tests `arg3 ~= "Universal"`).
fn language_name(id: u32) -> &'static str {
    match id {
        1 => "Orcish",
        2 => "Darnassian",
        3 => "Taurahe",
        6 => "Dwarvish",
        7 => "Common",
        8 => "Demonic",
        9 => "Titan",
        10 => "Thalassian",
        11 => "Draconic",
        12 => "Kalimag",
        13 => "Gnomish",
        14 => "Troll",
        33 => "Gutterspeak",
        _ => "",
    }
}

/// The faction tongue `GetDefaultLanguage()` answers: Alliance races speak Common, Horde Orcish,
/// the same names [`language_name`] gives those ids. The stock `ChatFrame.lua:1442` suppresses the
/// `[Common]`/`[Orcish]` header when arg3 equals `this.defaultLanguage`, so the VM has to hear
/// the same name the wire lines carry.
fn default_language(race: u8) -> Option<&'static str> {
    match race {
        1 | 3 | 4 | 7 => Some("Common"),
        2 | 5 | 6 | 8 => Some("Orcish"),
        _ => None,
    }
}

thread_local! {
    /// The race whose tongue was last pushed into this VM; `None` after a fresh load.
    static PUSHED_LANGUAGE: Cell<Option<u8>> = const { Cell::new(None) };
}

/// Push `GetDefaultLanguage()`'s answer on a race change, before the tick fires the wire lines
/// that read `this.defaultLanguage`. Unknown races push the reference's zero-value `None`.
pub(crate) fn feed_default_language(script: &mut UiScript, own: &ObjectFields) {
    let race = own.unit_race().unwrap_or(0);
    PUSHED_LANGUAGE.with(|c| {
        if c.get() != Some(race) {
            c.set(Some(race));
            script.set_default_language(default_language(race).map(str::to_string));
        }
    });
}

/// A new VM has no `defaultLanguage`; its first feed pushes one in.
pub(crate) fn reset_default_language() {
    PUSHED_LANGUAGE.with(|c| c.set(None));
}

/// Queue one wire line for the VM. Runs on the network thread: the name resolution reads the
/// shared caches only, so nothing here touches the Lua VM.
pub(crate) fn enqueue(msg: &ChatMessage) {
    let Some(name) = event_name(msg.chat_type) else {
        return;
    };
    if msg.is_addon() {
        return;
    }
    if crate::social::is_ignored(msg.sender_guid) {
        if msg.chat_type == benilla_protocol::messages::CHAT_MSG_WHISPER {
            let _ = crate::net::send_cmd(crate::net::Cmd::ChatIgnored {
                guid: msg.sender_guid,
            });
        }
        return;
    }
    let names = net::ui_names();
    // A monster line carries its name in the packet; a player line is the guid `queue_player_names`
    // asked for, and an unanswered one prints with no name rather than holding the line.
    let sender = match &msg.sender_name {
        Some(n) => n.clone(),
        None => names.get(&msg.sender_guid).cloned().unwrap_or_default(),
    };
    let target = if msg.target_guid != 0 {
        names.get(&msg.target_guid).cloned().unwrap_or_default()
    } else {
        String::new()
    };
    let channel = msg.channel.clone().unwrap_or_default();
    // A channel line is stamped from our slot record: arg4 "N. Name" and arg8 the number are one
    // record (`0x49aa48`), and without them `ChatTypeInfo["CHANNEL"..arg8]` has no row and the
    // stock frame drops the line.
    let (channel, channel_number) = if msg.chat_type == benilla_protocol::messages::CHAT_MSG_CHANNEL
    {
        stamp_channel(&channel)
    } else {
        (channel, 0)
    };
    let channel_base = msg.channel.clone().unwrap_or_default();
    // The wire gate (`0x49d5e4-0x49d606`): only the monster and battleground-system types get the
    // `$` expander, over the addressee or, with none, the sender. Player chat is verbatim.
    let text = if benilla_protocol::messages::MACRO_EXPANDED_TYPES.contains(&msg.chat_type) {
        let subject = if msg.target_guid != 0 {
            msg.target_guid
        } else {
            msg.sender_guid
        };
        crate::npc_text::substitute_subject(&msg.text, subject)
    } else {
        msg.text.clone()
    };
    net::push_chat_event(
        name,
        ten_args(
            text,
            sender,
            language_name(msg.language).to_string(),
            channel,
            target,
            flag_of_tag(msg.chat_tag).to_string(),
            0,
            channel_number,
            channel_base,
        ),
    );
}
