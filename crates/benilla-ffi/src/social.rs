use std::cell::RefCell;
use std::collections::HashSet;

use benilla_protocol::messages::{
    channel_notice, friend_result, friend_status, ChannelNoticeTail, FriendEntry,
    FriendStatusUpdate, WhoEntry, WhoRequest, WhoResults,
};
use benilla_protocol::SessionEvent;
use benilla_ui::messages::{by_key, MsgKind};
use benilla_ui::script::{
    FriendInfo, ScriptValue, SocialRequest, SocialState as VmSocial, UiScript, WhoInfo,
};
use benilla_ui::strings::{fill, Arg};

use crate::net::{self, Cmd};
use crate::ui_feed::{with_catalogs, Catalogs};

#[derive(Default)]
struct SocialState {
    friends: Vec<FriendEntry>,
    ignores: Vec<u64>,
    selected_friend: u64,
    selected_ignore: u64,
    display_order: Vec<u64>,
    ignore_display_order: Vec<u64>,
    who: Vec<WhoEntry>,
    who_total: u32,
    who_sort: benilla_ui::script::WhoSortChain,
    who_to_ui: bool,
    pending_lines: Vec<FriendStatusUpdate>,
    friends_dirty: bool,
    ignores_dirty: bool,
    who_dirty: bool,
}

impl SocialState {
    fn clear_session(&mut self) {
        *self = Self {
            who_sort: std::mem::take(&mut self.who_sort),
            ..Self::default()
        };
    }

    fn is_ignored(&self, guid: u64) -> bool {
        guid != 0 && self.ignores.contains(&guid)
    }

    fn ignored_set(&self) -> HashSet<u64> {
        self.ignores.iter().copied().collect()
    }

    fn apply_friend_list(&mut self, friends: Vec<FriendEntry>) {
        self.friends = friends;
        self.friends_dirty = true;
    }

    fn apply_ignore_list(&mut self, guids: Vec<u64>) {
        self.ignores = guids;
        self.ignores_dirty = true;
    }

    fn apply_friend_status(&mut self, update: FriendStatusUpdate) {
        match update.result {
            friend_result::ADDED_ONLINE | friend_result::ADDED_OFFLINE => {
                if !self.friends.iter().any(|f| f.guid == update.guid) {
                    self.friends.push(FriendEntry {
                        guid: update.guid,
                        status: update.online.map_or(friend_status::OFFLINE, |o| o.status),
                        area: update.online.map_or(0, |o| o.area),
                        level: update.online.map_or(0, |o| o.level),
                        class: update.online.map_or(0, |o| o.class),
                    });
                }
                self.friends_dirty = true;
            }
            friend_result::REMOVED => {
                self.friends.retain(|f| f.guid != update.guid);
                if self.selected_friend == update.guid {
                    self.selected_friend = 0;
                }
                self.friends_dirty = true;
            }
            friend_result::ONLINE => {
                if let (Some(entry), Some(online)) = (
                    self.friends.iter_mut().find(|f| f.guid == update.guid),
                    update.online,
                ) {
                    entry.status = online.status;
                    entry.area = online.area;
                    entry.level = online.level;
                    entry.class = online.class;
                }
                self.friends_dirty = true;
            }
            friend_result::OFFLINE => {
                if let Some(entry) = self.friends.iter_mut().find(|f| f.guid == update.guid) {
                    entry.status = friend_status::OFFLINE;
                    entry.area = 0;
                    entry.level = 0;
                    entry.class = 0;
                }
                self.friends_dirty = true;
            }
            friend_result::IGNORE_ADDED => {
                if !self.ignores.contains(&update.guid) {
                    self.ignores.push(update.guid);
                }
                self.ignores_dirty = true;
            }
            friend_result::IGNORE_REMOVED => {
                self.ignores.retain(|g| *g != update.guid);
                if self.selected_ignore == update.guid {
                    self.selected_ignore = 0;
                }
                self.ignores_dirty = true;
            }
            _ => {}
        }
        self.pending_lines.push(update);
    }

    fn apply_who(&mut self, results: WhoResults) {
        self.who = results.entries;
        self.who_total = results.total;
        self.who_dirty = true;
    }
}

#[derive(Default)]
struct FedSocial {
    session: u64,
    guid: u64,
    seeded: bool,
    lfg_pushed: bool,
    snapshot: Option<VmSocial>,
}

struct Social {
    state: SocialState,
    fed: FedSocial,
}

impl Default for Social {
    fn default() -> Self {
        Self {
            state: SocialState::default(),
            fed: FedSocial::default(),
        }
    }
}

thread_local! {
    static SOCIAL: RefCell<Social> = RefCell::new(Social {
        state: SocialState::default(),
        fed: FedSocial::default(),
    });
}

const WHO_KEYS: [&str; 4] = [
    "WHO_LIST_FORMAT",
    "WHO_LIST_GUILD_FORMAT",
    "WHO_NUM_RESULTS",
    "WHO_NUM_RESULTS_P1",
];
const WHO_CHAT_MAX: usize = 3;

pub(crate) fn sync(script: &mut UiScript, cats: Option<&Catalogs>) -> bool {
    let session = script.session();
    let guid = net::ui_self_guid();
    SOCIAL.with(|cell| {
        let mut social = cell.borrow_mut();
        if social.fed.session != session {
            social.fed = FedSocial {
                session,
                ..FedSocial::default()
            };
        }
        if social.fed.guid != guid {
            social.state.clear_session();
            social.fed.guid = guid;
            social.fed.seeded = false;
            social.fed.lfg_pushed = false;
            net::set_ignored(HashSet::new());
        }
        if guid == 0 {
            return false;
        }
        let events = net::take_social_events();
        let event_changed = !events.is_empty();
        for event in events {
            match event {
                SessionEvent::ChannelList {
                    channel,
                    flags: _,
                    members,
                } => {
                    script.fire_event(
                        "CHAT_MSG_CHANNEL_LIST",
                        vec![
                            ScriptValue::Str(format!("{} member(s)", members.len())),
                            ScriptValue::Str(String::new()),
                            ScriptValue::Str(String::new()),
                            ScriptValue::Str(channel.clone()),
                            ScriptValue::Str(String::new()),
                            ScriptValue::Str(String::new()),
                            ScriptValue::Int(0),
                            ScriptValue::Int(0),
                            ScriptValue::Str(channel),
                            ScriptValue::Int(0),
                        ],
                    );
                }
                SessionEvent::ChannelNotify {
                    notice,
                    channel,
                    tail,
                } => fire_channel_notice(script, notice, &channel, &tail),
                SessionEvent::RandomRoll {
                    min,
                    max,
                    roll,
                    guid,
                } => {
                    if !social.state.is_ignored(guid) {
                        fire_random_roll(script, min, max, roll, guid);
                    }
                }
                SessionEvent::FriendList { friends } => {
                    social.state.apply_friend_list(friends);
                }
                SessionEvent::IgnoreList { guids } => {
                    social.state.apply_ignore_list(guids);
                }
                SessionEvent::FriendStatus(update) => {
                    social.state.apply_friend_status(update);
                }
                SessionEvent::WhoResults(results) => {
                    social.state.apply_who(results);
                }
                SessionEvent::Disconnected { reason: _, end: _ } => social.state.clear_session(),
                _ => {}
            }
        }
        let Social { state, fed } = &mut *social;
        net::set_ignored(state.ignored_set());
        feed(script, state, fed, cats) || event_changed
    })
}

fn fire_channel_notice(script: &mut UiScript, notice: u8, channel: &str, tail: &ChannelNoticeTail) {
    use channel_notice as n;
    if notice == n::MODE_CHANGE {
        return;
    }
    if notice == n::WRONG_PASSWORD {
        script.fire_event(
            "CHANNEL_PASSWORD_REQUEST",
            vec![ScriptValue::Str(channel.to_string())],
        );
    }
    let names = net::ui_names();
    let name_of = |guid: u64| {
        names
            .get(&guid)
            .cloned()
            .or_else(|| net::ui_roster_name(guid))
            .unwrap_or_default()
    };
    let (sender, target) = match tail {
        ChannelNoticeTail::Guid(guid) | ChannelNoticeTail::Actor(guid) => {
            (name_of(*guid), String::new())
        }
        ChannelNoticeTail::Actors { target, source } => (name_of(*target), name_of(*source)),
        ChannelNoticeTail::Name(name) => (name.clone(), String::new()),
        _ => (String::new(), String::new()),
    };
    let token = if matches!(notice, n::JOINED | n::LEFT) {
        Some("")
    } else {
        channel_notice_token(notice)
    };
    let Some(token) = token else {
        return;
    };
    let event = match notice {
        n::JOINED => "CHAT_MSG_CHANNEL_JOIN",
        n::LEFT => "CHAT_MSG_CHANNEL_LEAVE",
        n::YOU_JOINED
        | n::YOU_LEFT
        | n::WRONG_PASSWORD
        | n::NOT_MEMBER
        | n::NOT_MODERATOR
        | n::NOT_OWNER
        | n::MUTED
        | n::BANNED
        | n::THROTTLED => "CHAT_MSG_CHANNEL_NOTICE",
        _ => "CHAT_MSG_CHANNEL_NOTICE_USER",
    };
    script.fire_event(
        event,
        vec![
            ScriptValue::Str(token.to_string()),
            ScriptValue::Str(sender),
            ScriptValue::Str(String::new()),
            ScriptValue::Str(channel.to_string()),
            ScriptValue::Str(target),
            ScriptValue::Str(String::new()),
            ScriptValue::Int(0),
            ScriptValue::Int(0),
            ScriptValue::Str(channel.to_string()),
            ScriptValue::Int(0),
        ],
    );
}

fn channel_notice_token(notice: u8) -> Option<&'static str> {
    use channel_notice as n;
    Some(match notice {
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

fn fire_random_roll(script: &mut UiScript, min: u32, max: u32, roll: u32, guid: u64) {
    let Some(template) = script
        .lua()
        .globals()
        .get::<String>("RANDOM_ROLL_RESULT")
        .ok()
        .filter(|text| !text.is_empty())
    else {
        return;
    };
    let name = net::ui_names()
        .get(&guid)
        .cloned()
        .or_else(|| net::ui_roster_name(guid))
        .unwrap_or_else(|| "Unknown".into());
    let line = fill(
        &template,
        &[
            Arg::S(&name),
            Arg::D(i64::from(roll)),
            Arg::D(i64::from(min)),
            Arg::D(i64::from(max)),
        ],
    );
    script.fire_event("CHAT_MSG_SYSTEM", vec![ScriptValue::Str(line)]);
}

pub(crate) fn drain(script: &mut UiScript) {
    let requests = script.take_social_requests();
    if requests.is_empty() {
        return;
    }
    SOCIAL.with(|cell| {
        let mut social = cell.borrow_mut();
        for request in requests {
            match request {
                SocialRequest::RefreshFriends => {
                    let _ = net::send_cmd(Cmd::FriendListRequest);
                }
                SocialRequest::AddFriend(name) => {
                    let _ = net::send_cmd(Cmd::TutorialFlag { id: 0x15 });
                    let _ = net::send_cmd(Cmd::AddFriend { name });
                }
                SocialRequest::SetLookingForGroup { slots, comment } => {
                    let _ = net::send_cmd(Cmd::SetLookingForGroup { slots, comment });
                }
                SocialRequest::LfgQuery { criterion, class } => {
                    let _ = net::send_cmd(Cmd::LfgQuery { criterion, class });
                }
                SocialRequest::RemoveFriendIndex(index) => {
                    if let Some(guid) = row_guid(&social.state.display_order, index) {
                        let _ = net::send_cmd(Cmd::DelFriend { guid });
                    }
                }
                SocialRequest::RemoveFriendName(name) => {
                    if let Some(guid) = guid_named(&social.state.display_order, &name) {
                        let _ = net::send_cmd(Cmd::DelFriend { guid });
                    }
                }
                SocialRequest::AddIgnore(name) => {
                    let _ = net::send_cmd(Cmd::AddIgnore { name });
                }
                SocialRequest::DelIgnore(name) => {
                    if let Some(guid) = guid_named(&social.state.ignore_display_order, &name) {
                        let _ = net::send_cmd(Cmd::DelIgnore { guid });
                    }
                }
                SocialRequest::ToggleIgnore(name) => {
                    match guid_named(&social.state.ignore_display_order, &name) {
                        Some(guid) => {
                            let _ = net::send_cmd(Cmd::DelIgnore { guid });
                        }
                        None => {
                            let _ = net::send_cmd(Cmd::AddIgnore { name });
                        }
                    }
                }
                SocialRequest::SelectFriend(index) => {
                    social.state.selected_friend =
                        row_guid(&social.state.display_order, index).unwrap_or(0);
                }
                SocialRequest::SelectIgnore(index) => {
                    social.state.selected_ignore =
                        row_guid(&social.state.ignore_display_order, index).unwrap_or(0);
                }
                SocialRequest::Who(filter) => {
                    let request =
                        with_catalogs(|cats| who_query(&filter, cats)).unwrap_or_default();
                    let _ = net::send_cmd(Cmd::Who {
                        request: Box::new(request),
                    });
                }
                SocialRequest::SortWho(sort_type) => social.state.who_sort.promote(&sort_type),
                SocialRequest::SetWhoToUi(on) => social.state.who_to_ui = on,
            }
        }
    });
}

fn feed(
    script: &mut UiScript,
    social: &mut SocialState,
    fed: &mut FedSocial,
    cats: Option<&Catalogs>,
) -> bool {
    let mut changed = false;
    if !fed.lfg_pushed {
        if let Some(dungeons) = cats.and_then(|c| c.lfg_dungeons.as_ref()) {
            script.set_lfg_dungeons(dungeons.clone());
            fed.lfg_pushed = true;
            changed = true;
        }
    }

    let owed = drain_result_lines(social);
    changed |= !owed.is_empty();
    for line in owed {
        show_error(script, &line);
    }

    let (friends, display_order) = {
        let get = |key: &str| script.lua().globals().get::<String>(key).ok();
        let away = |status: u8| status_flag_key(status).and_then(&get).unwrap_or_default();
        friend_rows(social, cats, &away)
    };
    let (ignores, ignore_order) = ignore_rows(social);
    let who = who_rows(social, cats);

    let selected_friend = index_of(&display_order, social.selected_friend);
    let selected_ignore = index_of(&ignore_order, social.selected_ignore);
    social.display_order = display_order;
    social.ignore_display_order = ignore_order;

    let snapshot = VmSocial {
        friends,
        selected_friend,
        ignores,
        selected_ignore,
        who,
        who_total: social.who_total,
        who_sort: social.who_sort.clone(),
    };
    changed |= fed.snapshot.as_ref() != Some(&snapshot);
    fed.snapshot = Some(snapshot.clone());
    script.set_social(snapshot);

    let first = !fed.seeded;
    fed.seeded = true;
    if social.friends_dirty || first {
        social.friends_dirty = false;
        fire(script, "FRIENDLIST_UPDATE", Vec::new());
        changed = true;
    }
    if social.ignores_dirty || first {
        social.ignores_dirty = false;
        fire(script, "IGNORELIST_UPDATE", Vec::new());
        changed = true;
    }
    if social.who_dirty {
        social.who_dirty = false;
        changed = true;
        if answer_goes_to_the_frame(social.who_to_ui, social.who.len()) {
            fire(script, "WHO_LIST_UPDATE", Vec::new());
        } else {
            let wire_order: Vec<WhoInfo> = social
                .who
                .iter()
                .map(|entry| who_row(entry, cats))
                .collect();
            let get = |key: &str| script.lua().globals().get::<String>(key).ok();
            for text in who_lines(&wire_order, social.who_total, &get) {
                fire(script, "CHAT_MSG_SYSTEM", vec![ScriptValue::Str(text)]);
            }
        }
    }
    changed
}

struct ErrorLine {
    key: &'static str,
    args: Vec<String>,
}

fn drain_result_lines(social: &mut SocialState) -> Vec<ErrorLine> {
    let mut still_pending = Vec::new();
    let mut ready = Vec::new();
    for update in std::mem::take(&mut social.pending_lines) {
        let Some(key) = result_key(update.result) else {
            continue;
        };
        let pushes = name_pushes(key);
        if pushes == 0 {
            ready.push(ErrorLine {
                key,
                args: Vec::new(),
            });
            continue;
        }
        if update.guid == 0 {
            continue;
        }
        match player_name(update.guid) {
            Some(name) => ready.push(ErrorLine {
                key,
                args: vec![name; pushes],
            }),
            None => still_pending.push(update),
        }
    }
    social.pending_lines = still_pending;
    ready
}

fn show_error(script: &mut UiScript, line: &ErrorLine) {
    let Some(template) = script
        .lua()
        .globals()
        .get::<String>(line.key)
        .ok()
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    let args: Vec<Arg> = line.args.iter().map(|s| Arg::S(s)).collect();
    let text = fill(&template, &args);
    let event = match by_key(line.key).map_or(MsgKind::Error, |r| r.kind) {
        MsgKind::Chat => "CHAT_MSG_SYSTEM",
        MsgKind::Info => "UI_INFO_MESSAGE",
        MsgKind::Error => "UI_ERROR_MESSAGE",
    };
    fire(script, event, vec![ScriptValue::Str(text)]);
}

fn friend_rows(
    social: &SocialState,
    cats: Option<&Catalogs>,
    away: &dyn Fn(u8) -> String,
) -> (Vec<FriendInfo>, Vec<u64>) {
    let mut rows: Vec<(u64, FriendInfo)> = social
        .friends
        .iter()
        .map(|entry| {
            let online = entry.is_online();
            (
                entry.guid,
                FriendInfo {
                    name: player_name(entry.guid).unwrap_or_default(),
                    level: entry.level,
                    class: online
                        .then(|| {
                            cats.and_then(|c| c.classes.as_ref()).and_then(|classes| {
                                classes
                                    .has_row(u32::from(entry.class))
                                    .then(|| classes.name(u32::from(entry.class)))
                                    .flatten()
                            })
                        })
                        .flatten()
                        .unwrap_or_default()
                        .to_string(),
                    area: online
                        .then(|| {
                            cats.and_then(|c| c.areas.as_ref())
                                .and_then(|areas| areas.name(entry.area))
                        })
                        .flatten()
                        .unwrap_or_default()
                        .to_string(),
                    connected: online,
                    status: away(entry.status),
                },
            )
        })
        .collect();
    rows.sort_by(|(_, a), (_, b)| {
        a.name
            .is_empty()
            .cmp(&b.name.is_empty())
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    rows.into_iter().map(|(guid, row)| (row, guid)).unzip()
}

fn ignore_rows(social: &SocialState) -> (Vec<String>, Vec<u64>) {
    let mut rows: Vec<(u64, String)> = social
        .ignores
        .iter()
        .map(|guid| (*guid, player_name(*guid).unwrap_or_default()))
        .collect();
    rows.sort_by(|(_, a), (_, b)| {
        a.is_empty()
            .cmp(&b.is_empty())
            .then_with(|| a.to_lowercase().cmp(&b.to_lowercase()))
    });
    rows.into_iter().map(|(guid, name)| (name, guid)).unzip()
}

fn who_rows(social: &SocialState, cats: Option<&Catalogs>) -> Vec<WhoInfo> {
    let mut rows: Vec<WhoInfo> = social
        .who
        .iter()
        .map(|entry| who_row(entry, cats))
        .collect();
    social.who_sort.sort(&mut rows);
    rows
}

fn who_row(entry: &WhoEntry, cats: Option<&Catalogs>) -> WhoInfo {
    let race = cats
        .and_then(|c| c.races.as_ref())
        .and_then(|races| races.names(entry.race));
    let class = cats.and_then(|c| c.classes.as_ref()).and_then(|classes| {
        classes
            .has_row(entry.class)
            .then(|| (classes.name(entry.class), classes.file(entry.class)))
    });
    WhoInfo {
        name: entry.name.clone(),
        guild: entry.guild.clone(),
        level: entry.level,
        race: race.map_or_else(String::new, |(name, _)| name.to_string()),
        class: class.map_or_else(String::new, |(name, _)| {
            name.unwrap_or_default().to_string()
        }),
        zone: cats
            .and_then(|c| c.areas.as_ref())
            .and_then(|areas| areas.name(entry.zone))
            .unwrap_or_default()
            .to_string(),
    }
}

fn who_lines(rows: &[WhoInfo], total: u32, get: &dyn Fn(&str) -> Option<String>) -> Vec<String> {
    let mut lines = Vec::with_capacity(rows.len() + 1);
    for row in rows {
        let key = if row.guild.is_empty() {
            WHO_KEYS[0]
        } else {
            WHO_KEYS[1]
        };
        let Some(template) = get(key) else {
            continue;
        };
        let mut args = vec![
            Arg::S(&row.name),
            Arg::S(&row.name),
            Arg::D(i64::from(row.level)),
            Arg::S(&row.race),
            Arg::S(&row.class),
        ];
        if !row.guild.is_empty() {
            args.push(Arg::S(&row.guild));
        }
        args.push(Arg::S(&row.zone));
        let text = fill(&template, &args);
        if !text.is_empty() {
            lines.push(text);
        }
    }
    let total_key = if total == 1 { WHO_KEYS[2] } else { WHO_KEYS[3] };
    if let Some(template) = get(total_key) {
        let text = fill(&template, &[Arg::D(i64::from(total))]);
        if !text.is_empty() {
            lines.push(text);
        }
    }
    lines
}

fn answer_goes_to_the_frame(to_ui: bool, shown: usize) -> bool {
    to_ui || shown > WHO_CHAT_MAX
}

fn result_key(result: u8) -> Option<&'static str> {
    Some(match result {
        friend_result::DB_ERROR => "ERR_FRIEND_DB_ERROR",
        friend_result::LIST_FULL => "ERR_FRIEND_LIST_FULL",
        friend_result::ONLINE => "ERR_FRIEND_ONLINE_SS",
        friend_result::OFFLINE => "ERR_FRIEND_OFFLINE_S",
        friend_result::NOT_FOUND => "ERR_FRIEND_NOT_FOUND",
        friend_result::REMOVED => "ERR_FRIEND_REMOVED_S",
        friend_result::ADDED_ONLINE | friend_result::ADDED_OFFLINE => "ERR_FRIEND_ADDED_S",
        friend_result::ALREADY => "ERR_FRIEND_ALREADY_S",
        friend_result::SELF => "ERR_FRIEND_SELF",
        friend_result::ENEMY => "ERR_FRIEND_WRONG_FACTION",
        friend_result::IGNORE_FULL => "ERR_IGNORE_FULL",
        friend_result::IGNORE_SELF => "ERR_IGNORE_SELF",
        friend_result::IGNORE_NOT_FOUND => "ERR_IGNORE_NOT_FOUND",
        friend_result::IGNORE_ALREADY => "ERR_IGNORE_ALREADY_S",
        friend_result::IGNORE_ADDED => "ERR_IGNORE_ADDED_S",
        friend_result::IGNORE_REMOVED => "ERR_IGNORE_REMOVED_S",
        friend_result::IGNORE_AMBIGUOUS => "ERR_IGNORE_AMBIGUOUS",
        friend_result::UNKNOWN => "ERR_FRIEND_ERROR",
        _ => return None,
    })
}

fn name_pushes(key: &str) -> usize {
    if key.ends_with("_SS") {
        2
    } else if key.ends_with("_S") {
        1
    } else {
        0
    }
}

fn status_flag_key(status: u8) -> Option<&'static str> {
    Some(match status {
        friend_status::AFK => "CHAT_FLAG_AFK",
        friend_status::DND => "CHAT_FLAG_DND",
        _ => return None,
    })
}

fn player_name(guid: u64) -> Option<String> {
    net::ui_player_name(guid).or_else(|| {
        net::ask_player_name(guid);
        None
    })
}

fn guid_named(order: &[u64], name: &str) -> Option<u64> {
    order.iter().copied().find(|guid| {
        net::ui_player_name(*guid)
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case(name))
    })
}

fn row_guid(order: &[u64], index: u32) -> Option<u64> {
    usize::try_from(index.checked_sub(1)?)
        .ok()
        .and_then(|i| order.get(i))
        .copied()
}

fn index_of(order: &[u64], guid: u64) -> u32 {
    if guid == 0 {
        return 0;
    }
    order
        .iter()
        .position(|g| *g == guid)
        .map_or(0, |i| i as u32 + 1)
}

fn fire(script: &mut UiScript, event: &str, args: Vec<ScriptValue>) {
    script.fire_event(event, args);
}

fn who_query(filter: &str, cats: &Catalogs) -> WhoRequest {
    const CLASS_IDS: [u8; 9] = [1, 2, 3, 4, 5, 7, 8, 9, 11];
    const RACE_IDS: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
    let mut request = WhoRequest::default();
    let mut class_mask = 0u32;
    let mut race_mask = 0u32;
    for token in tokenize(filter) {
        let (tag, value) = split_tag(&token);
        match tag {
            Some('n') => request.player_name = value.to_string(),
            Some('g') => request.guild_name = value.to_string(),
            Some('z') => match cats
                .areas
                .as_ref()
                .and_then(|areas| areas.id_for_name(value))
            {
                Some(id) => request.zones.push(id),
                None => request.search_terms.push(value.to_string()),
            },
            Some('c') => {
                match mask_bit(value, &CLASS_IDS, |id| {
                    cats.classes.as_ref().and_then(|classes| {
                        classes.has_row(u32::from(id)).then(|| {
                            (
                                classes.name(u32::from(id)).unwrap_or_default(),
                                classes.file(u32::from(id)).unwrap_or_default(),
                            )
                        })
                    })
                }) {
                    Some(bit) => class_mask |= bit,
                    None => request.search_terms.push(value.to_string()),
                }
            }
            Some('r') => match mask_bit(value, &RACE_IDS, |id| {
                cats.races
                    .as_ref()
                    .and_then(|races| races.names(u32::from(id)))
            }) {
                Some(bit) => race_mask |= bit,
                None => request.search_terms.push(value.to_string()),
            },
            _ => {
                if let Some((lo, hi)) = level_range(value) {
                    request.level_min = lo;
                    request.level_max = hi;
                } else if !value.is_empty() {
                    request.search_terms.push(value.to_string());
                }
            }
        }
    }
    if class_mask != 0 {
        request.class_mask = class_mask;
    }
    if race_mask != 0 {
        request.race_mask = race_mask;
    }
    request
}

fn tokenize(filter: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for ch in filter.chars() {
        match ch {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn split_tag(token: &str) -> (Option<char>, &str) {
    let mut chars = token.chars();
    match (chars.next(), chars.next()) {
        (Some(tag), Some('-')) if tag.is_ascii_alphabetic() => {
            (Some(tag.to_ascii_lowercase()), &token[2..])
        }
        _ => (None, token),
    }
}

fn level_range(value: &str) -> Option<(u32, u32)> {
    let clamp = |n: u32| n.clamp(1, 100);
    match value.split_once('-') {
        Some((lo, hi)) => {
            let (lo, hi) = (lo.parse::<u32>().ok()?, hi.parse::<u32>().ok()?);
            Some((clamp(lo), clamp(hi.max(lo))))
        }
        None => {
            let n = clamp(value.parse::<u32>().ok()?);
            Some((n, n))
        }
    }
}

fn mask_bit<'n>(
    value: &str,
    ids: &[u8],
    names: impl Fn(u8) -> Option<(&'n str, &'n str)>,
) -> Option<u32> {
    ids.iter().copied().find_map(|id| {
        let (display, token) = names(id)?;
        (display.eq_ignore_ascii_case(value) || token.eq_ignore_ascii_case(value))
            .then_some(1u32 << id)
    })
}

pub(crate) fn is_ignored(guid: u64) -> bool {
    SOCIAL.with(|cell| cell.borrow().state.is_ignored(guid))
}
