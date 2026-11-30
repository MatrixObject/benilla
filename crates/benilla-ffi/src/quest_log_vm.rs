//! The quest log's VM side, ported from `crates/benilla-app/src/ui_quest_log.rs`.
//!
//! The stock `QuestLogFrame` lists exactly what `GetNumQuestLogEntries` counts, and that count is
//! the rows pushed here: our `PLAYER_QUEST_LOG` descriptor slots whose template has landed. A slot
//! with no cached template owes a `CMSG_QUEST_QUERY` and stays out of the list until the answer
//! arrives, as the reference's rebuild (`0x4de510`) skips an uncached quest and counts it in
//! `[0xbb7498]` (`0x4de67e`).

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use benilla_app::{quest_progress_events, QuestProgressEvent};
use benilla_protocol::messages::quest_slot_state;
use benilla_ui::script::{
    QuestItemView, QuestLogDetail, QuestLogEntryView, QuestLogObjectiveView, QuestLogState,
    QuestPanel, QuestState, ScriptValue, UiScript,
};
use benilla_ui::strings::{fill, Arg};

use crate::net::{self, Cmd};
use crate::ui_feed::{self, Catalogs};

/// Marks a GameObject objective's entry on the wire (vmangos `Quest.cpp:512-516`).
const GO_OBJECTIVE_BIT: u32 = 0x8000_0000;
/// `QUEST_FLAGS_SHARABLE` (vmangos `QuestDef.h:153`), the one test behind `GetQuestLogPushable`.
const QUEST_FLAGS_SHARABLE: u32 = 0x8;
/// The reference's placeholder for a name its cache does not hold yet (`0x4e03f1`).
const NAME_PLACEHOLDER: &str = "...";
/// A quest whose `ZoneOrSort` is 0 has no header id; the reference names the group after the gap.
const MISSING_HEADER: &str = "Missing header! (quest designers)";

/// One row's grouping and ordering inputs, before the headers are interleaved.
struct GroupRow {
    zone_or_sort: i32,
    header: String,
    level: u32,
    title: String,
}

/// What the feed remembers between ticks: the ids whose query is already out, and the last
/// snapshot pushed, so a repaint fires nothing.
#[derive(Default)]
struct QuestLogFeed {
    asked: HashSet<u32>,
    last: Option<QuestLogState>,
}

impl QuestLogFeed {
    /// Drop the session's memory: a new character has a new log and may re-ask every template.
    fn clear(&mut self) {
        self.asked.clear();
        self.last = None;
    }
}

fn state() -> &'static Mutex<QuestLogFeed> {
    static S: OnceLock<Mutex<QuestLogFeed>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(QuestLogFeed::default()))
}

fn lock() -> std::sync::MutexGuard<'static, QuestLogFeed> {
    state().lock().unwrap_or_else(|e| e.into_inner())
}

/// One item's live count across the bags; an item objective has no slot counter, so the reference
/// reads the inventory (`0x4e04f4`).
fn bag_count(items: &[(u32, u32)], entry: u32) -> u32 {
    items
        .iter()
        .filter(|&&(id, _)| id == entry)
        .map(|&(_, n)| n)
        .sum()
}

/// One leaderboard line from its `%s`/`%d`/`%d` key, read off the VM's own `GlobalStrings.lua`.
fn leaderboard_text(
    script: &UiScript,
    key: &str,
    name: &str,
    cur: u32,
    req: u32,
) -> Option<String> {
    let template = global_string(script, key)?;
    Some(fill(
        &template,
        &[Arg::S(name), Arg::D(i64::from(cur)), Arg::D(i64::from(req))],
    ))
}

/// One `GlobalStrings` row; `None` when the patch chain's Lua has no such key.
fn global_string(script: &UiScript, key: &str) -> Option<String> {
    script
        .lua()
        .globals()
        .get::<String>(key)
        .ok()
        .filter(|t| !t.is_empty())
}

/// This quest's objective lines: creatures and GameObjects first, in array order (the counter
/// index is the array index, empty quads included), then items (`0x4e0000`, `0x4e0110`).
fn build_objectives(
    script: &UiScript,
    template: &net::QuestTemplateLite,
    counters: &[u8; 4],
    items: &[(u32, u32)],
    cats: Option<&Catalogs>,
) -> Vec<QuestLogObjectiveView> {
    let mut lines = Vec::new();
    for (i, obj) in template.objective_rows.iter().enumerate() {
        if obj.creature_or_go == 0 {
            continue;
        }
        let is_go = obj.creature_or_go & GO_OBJECTIVE_BIT != 0;
        let entry = obj.creature_or_go & !GO_OBJECTIVE_BIT;
        // A non-empty override text is the name and takes `QUEST_OBJECTS_FOUND` (`0x4e03da`),
        // while `kind` stays "monster" (`0x4e04ca`). A GameObject has no name cache to read.
        let cached = net::ui_creature(entry)
            .map(|c| c.name)
            .filter(|n| !n.is_empty());
        let named = if !obj.text.is_empty() {
            // The wire's override text is a quest string like any other: the client expands
            // its `$` macros (`0x506f70`) before the leaderboard row is filled, so a
            // "Beat $N to death" objective must not print its tokens.
            if obj.text.contains('$') {
                crate::npc_text::substitute(&obj.text)
            } else {
                obj.text.clone()
            }
        } else if is_go {
            NAME_PLACEHOLDER.to_string()
        } else {
            cached.unwrap_or_else(|| NAME_PLACEHOLDER.to_string())
        };
        let key = if !obj.text.is_empty() || is_go {
            "QUEST_OBJECTS_FOUND"
        } else {
            "QUEST_MONSTERS_KILLED"
        };
        let req = obj.required_count;
        let cur = u32::from(counters.get(i).copied().unwrap_or(0)).min(req);
        if let Some(text) = leaderboard_text(script, key, named.as_str(), cur, req) {
            lines.push(QuestLogObjectiveView {
                text,
                kind: if is_go { "object" } else { "monster" }.into(),
                finished: cur >= req,
                cur,
                req,
            });
        }
    }
    for obj in template.objective_rows.iter() {
        if obj.item_id == 0 || obj.item_id == template.src_item_id {
            continue;
        }
        let req = obj.item_count;
        let cur = bag_count(items, obj.item_id).min(req);
        let (name, _, _) = ui_feed::item_look(&net::ui_item_info(obj.item_id), cats);
        let shown = name.as_deref().unwrap_or(NAME_PLACEHOLDER);
        if let Some(text) = leaderboard_text(script, "QUEST_ITEMS_NEEDED", shown, cur, req) {
            lines.push(QuestLogObjectiveView {
                text,
                kind: "item".into(),
                finished: cur >= req,
                cur,
                req,
            });
        }
    }
    lines
}

/// A template reward or choice `(id, count)` as a row. `display_id` is what the giver's own
/// message named for this item: `SMSG_QUEST_QUERY_RESPONSE` names none, so a template row passes
/// 0 and the icon comes from the item template. A choice row's display id does arrive, so its slot
/// paints before any query answers; its name waits on the template query requested here.
pub(crate) fn item_row(
    entry: u32,
    count: u32,
    display_id: u32,
    cats: Option<&Catalogs>,
) -> QuestItemView {
    let mut info = net::ui_item_info(entry);
    if info.display_id == 0 {
        info.display_id = display_id;
    }
    let (name, quality, texture) = ui_feed::item_look(&info, cats);
    if name.is_none() {
        net::ask_item_template(entry);
    }
    QuestItemView {
        link: name.as_ref().map(|n| ui_feed::item_link(entry, n, quality)),
        name,
        texture,
        count,
        quality,
        item_id: entry,
        usable: true,
    }
}

/// The reward panel's choice rows off the giver latch. 1.12 ships no Item.dbc, so a choice the
/// player does not hold is unnamed until its template lands: the panel asks on the miss, the
/// reference's `Items::template` query, and [`refresh_reward`] repaints on the answer.
pub(crate) fn reward_choices(cats: Option<&Catalogs>) -> Vec<QuestItemView> {
    let giver = net::ui_giver();
    giver.choices[..(giver.choice_count as usize).min(6)]
        .iter()
        .filter(|c| c.item_id != 0)
        .map(|c| item_row(c.item_id, c.count, c.display_id, cats))
        .collect()
}

/// The reward panel the host last pushed, with the choice rows it managed to name then.
fn reward_push() -> &'static Mutex<Option<QuestState>> {
    static S: OnceLock<Mutex<Option<QuestState>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(None))
}

pub(crate) fn remember_reward(state: &QuestState) {
    if let Ok(mut cell) = reward_push().lock() {
        *cell = Some(state.clone());
    }
}

/// A closed frame has no row to repaint.
pub(crate) fn forget_reward() {
    if let Ok(mut cell) = reward_push().lock() {
        *cell = None;
    }
}

/// Repaint the open reward panel once a choice's template lands, the reference's
/// `QUEST_ITEM_UPDATE` (`0x5018c0`). Returns whether it fired.
pub(crate) fn refresh_reward(script: &mut UiScript) -> bool {
    let Some(shown) = reward_push().lock().ok().and_then(|c| c.clone()) else {
        return false;
    };
    if shown.panel != QuestPanel::Reward {
        return false;
    }
    let fresh = ui_feed::with_catalogs(|cats| reward_choices(Some(cats)))
        .unwrap_or_else(|| reward_choices(None));
    let named = |rows: &[QuestItemView]| rows.iter().filter(|r| r.name.is_some()).count();
    if fresh.len() != shown.choices.len() || named(&fresh) == named(&shown.choices) {
        return false;
    }
    let mut state = shown;
    state.choices = fresh;
    script.set_quest(Some(state.clone()));
    script.fire_event("QUEST_ITEM_UPDATE", Vec::new());
    remember_reward(&state);
    true
}

/// Group the rows by `ZoneOrSort` and order them the way the reference's rebuild (`0x4dea50`)
/// does: the ungrouped block first, then each header alphabetically, and inside a header by level,
/// title and slot.
fn order_groups(rows: &[GroupRow]) -> Vec<(i32, String, Vec<usize>)> {
    let mut groups: Vec<(i32, String, Vec<usize>)> = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        match groups.iter_mut().find(|(z, _, _)| *z == r.zone_or_sort) {
            Some((_, _, idxs)) => idxs.push(i),
            None => groups.push((r.zone_or_sort, r.header.clone(), vec![i])),
        }
    }
    groups.sort_by_key(|(zos, name, _)| {
        if *zos == 0 {
            (0u8, String::new())
        } else {
            (1, name.to_lowercase())
        }
    });
    for (_, _, idxs) in &mut groups {
        idxs.sort_by_key(|&i| {
            let r = &rows[i];
            (r.level, r.title.to_lowercase(), i)
        });
    }
    groups
}

/// Read our `PLAYER_QUEST_LOG` slots and push the log on a change. `cats` carries the two quest
/// DBCs; without client data no quest has a tag and every group is unnamed.
pub(crate) fn feed(script: &mut UiScript, cats: Option<&Catalogs>) {
    let headers = cats.and_then(|c| c.quest_headers.as_ref());
    let tags = cats.and_then(|c| c.quest_tags.as_ref());
    let Some(own) = net::ui_self_fields() else {
        return;
    };
    let mut slots: Vec<(u8, u32, [u8; 4], u8, u32)> = Vec::new();
    for i in 0..20u8 {
        let Some(q) = own.player_quest_log(i) else {
            continue;
        };
        if q.quest_id == 0 {
            continue;
        }
        slots.push((i, q.quest_id, q.counters, q.state, q.timer));
    }
    let templates = net::ui_quests();
    let items: Vec<(u32, u32)> = net::ui_inventory()
        .iter()
        .map(|it| (it.entry, it.count))
        .collect();

    let mut st = lock();
    // Ask once per id: the miss is what sends the query, and an id the server does not know stays
    // out of the list rather than re-asking every tick.
    for &(_, quest, _, _, _) in &slots {
        if !templates.contains_key(&quest) && st.asked.insert(quest) {
            net::send_cmd(Cmd::QuestQuery(quest));
        }
    }
    let rows: Vec<_> = slots
        .iter()
        .filter_map(|row| templates.get(&row.1).map(|t| (row, t)))
        .collect();

    let keyed: Vec<GroupRow> = rows
        .iter()
        .map(|(_, t)| GroupRow {
            zone_or_sort: t.zone,
            header: if t.zone == 0 {
                MISSING_HEADER.to_string()
            } else {
                headers
                    .and_then(|h| h.resolve(t.zone))
                    .unwrap_or_default()
                    .to_string()
            },
            level: t.level,
            title: crate::npc_text::substitute(&t.title),
        })
        .collect();
    let groups = order_groups(&keyed);

    let mut entries: Vec<QuestLogEntryView> = Vec::new();
    for (_, name, idxs) in &groups {
        entries.push(QuestLogEntryView {
            title: name.clone(),
            is_header: true,
            ..Default::default()
        });
        for &i in idxs {
            let (slot, _) = rows[i];
            let template = rows[i].1;
            let complete = if slot.3 & quest_slot_state::COMPLETE != 0 {
                1
            } else if slot.3 & quest_slot_state::FAIL != 0 {
                -1
            } else {
                0
            };
            let (required_money, reward_money) = if template.money < 0 {
                ((-template.money) as u32, 0)
            } else {
                (0, template.money as u32)
            };
            entries.push(QuestLogEntryView {
                quest_id: slot.1,
                title: crate::npc_text::substitute(&template.title),
                level: template.level,
                tag: tags
                    .and_then(|t| t.resolve(template.quest_type))
                    .map(str::to_string),
                is_header: false,
                collapsed: false,
                complete,
                timer: slot.4,
                pushable: template.flags & QUEST_FLAGS_SHARABLE != 0,
                objectives: build_objectives(script, template, &slot.2, &items, cats),
                detail: Some(QuestLogDetail {
                    // The journal shows the wire text, whose `$` tokens the client expands
                    // (`0x506f70`), same as the giver's panels.
                    description: crate::npc_text::substitute(&template.details),
                    objectives_text: crate::npc_text::substitute(&template.objectives),
                    required_money,
                    reward_money,
                    choices: template
                        .choices
                        .iter()
                        .filter(|&&(id, _)| id != 0)
                        .map(|&(id, count)| item_row(id, count, 0, cats))
                        .collect(),
                    rewards: template
                        .rewards
                        .iter()
                        .filter(|&&(id, _)| id != 0)
                        .map(|&(id, count)| item_row(id, count, 0, cats))
                        .collect(),
                    reward_spell: None,
                }),
            });
        }
    }
    let fresh = QuestLogState {
        entries,
        num_quests: slots.len() as u32,
        hidden_quest_ids: Vec::new(),
    };
    if st.last.as_ref() == Some(&fresh) {
        return;
    }
    // The app's announce pass: which lines this advance implies, in its order, read off the diff
    // between the last push and this one.
    let announced = st
        .last
        .as_ref()
        .map(|old| quest_progress_events(script, old, &fresh))
        .unwrap_or_default();
    st.last = Some(fresh.clone());
    script.set_quest_log(fresh);
    script.fire_event("QUEST_LOG_UPDATE", Vec::new());
    // Announced after the push, so a handler reads the new log.
    for event in announced {
        match event {
            QuestProgressEvent::Objective(line) => {
                script.fire_event("UI_INFO_MESSAGE", vec![ScriptValue::Str(line)]);
            }
            QuestProgressEvent::Complete { key, text } => {
                // Both quest keys are `Info` rows (`0xf8`/`0xf9`); a chat-kind row would go to the
                // composer, which no quest advance raises.
                if let Some(event) = benilla_ui::messages::kind_of(key).error_event() {
                    script.fire_event(event, vec![ScriptValue::Str(text)]);
                }
            }
            QuestProgressEvent::Watch(index) => script.fire_event(
                "QUEST_WATCH_UPDATE",
                vec![ScriptValue::Int(i64::from(index))],
            ),
        }
    }
}

/// Forget the session's log: a new character re-asks every template.
pub(crate) fn clear_session() {
    lock().clear();
}
