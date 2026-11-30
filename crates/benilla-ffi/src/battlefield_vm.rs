//! The battleground list and queue bridge for the FFI's stock `BattlefieldFrame.lua`.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use benilla_formats::MapCatalog;
use benilla_protocol::messages::{BattlefieldList, BattlefieldStatus};
use benilla_ui::script::{BattlefieldListView, BattlefieldMapInfo, BattlefieldQueueSlot, UiScript};
use benilla_ui::strings::{fill, Arg};

use crate::net::{self, Cmd};

const LEASH_RADIUS_YD: f32 = 5.555_555_3;
const DEGENERATE_ANCHOR: f32 = 2.384_185_8e-7;
const GROUP_JOIN_DESERTERS: u32 = 0xffff_fffe;

#[derive(Default)]
struct Queue {
    slots: [Option<(BattlefieldStatus, Instant)>; 3],
    changed: bool,
    active: Option<(usize, u32)>,
    run_started: Option<(Instant, Duration)>,
    instance_expiration: Option<Instant>,
}

impl Queue {
    fn apply(&mut self, status: BattlefieldStatus) {
        let now = Instant::now();
        let index = status.slot as usize;
        let Some(slot) = self.slots.get_mut(index) else {
            return;
        };
        if status.map_id == 0 {
            if self.active.is_some_and(|(i, _)| i == index) {
                self.run_started = None;
                self.instance_expiration = None;
            }
            *slot = None;
            self.changed = true;
            return;
        }
        match status.in_progress {
            Some((expires_ms, elapsed_ms)) => {
                self.active = Some((index, status.map_id));
                self.instance_expiration =
                    (expires_ms != 0).then(|| now + Duration::from_millis(u64::from(expires_ms)));
                self.run_started =
                    (elapsed_ms != 0).then(|| (now, Duration::from_millis(u64::from(elapsed_ms))));
            }
            None => {
                self.run_started = None;
                self.instance_expiration = None;
                if self.active.is_some_and(|(i, _)| i == index) {
                    self.active = None;
                }
            }
        }
        *slot = Some((status, now));
        self.changed = true;
    }

    fn map_id(&self, index: u8) -> Option<u32> {
        self.slots
            .get(usize::from(index).checked_sub(1)?)?
            .as_ref()
            .map(|(status, _)| status.map_id)
    }

    fn instance_expiration_ms(&self, now: Instant) -> u32 {
        self.instance_expiration.map_or(0, |deadline| {
            deadline
                .saturating_duration_since(now)
                .as_millis()
                .min(u128::from(u32::MAX)) as u32
        })
    }

    fn run_time_ms(&self, now: Instant) -> u32 {
        self.run_started.map_or(0, |(at, elapsed)| {
            (now.saturating_duration_since(at) + elapsed)
                .as_millis()
                .min(u128::from(u32::MAX)) as u32
        })
    }
}

#[derive(Default)]
struct State {
    list: Option<BattlefieldList>,
    show: bool,
    list_dirty: bool,
    selection_dirty: bool,
    anchor: Option<[f32; 3]>,
    queue: Queue,
    verdicts: Vec<u32>,
    players: Vec<(u64, bool)>,
}

impl State {
    fn apply_list(&mut self, list: BattlefieldList) {
        self.list = Some(list);
        self.show = true;
        self.list_dirty = true;
    }

    fn reset_world_enter(&mut self) {
        self.list = None;
        self.show = false;
        self.list_dirty = true;
        self.selection_dirty = true;
        self.anchor = None;
    }

    fn map_id(&self) -> u32 {
        self.list.as_ref().map_or(0, |list| list.map_id)
    }
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::default()))
}

fn lock() -> std::sync::MutexGuard<'static, State> {
    state().lock().unwrap_or_else(|error| error.into_inner())
}

pub(crate) fn apply_list(list: BattlefieldList) {
    lock().apply_list(list);
}

pub(crate) fn apply_status(status: BattlefieldStatus) {
    lock().queue.apply(status);
}

pub(crate) fn apply_verdict(result: u32) {
    lock().verdicts.push(result);
}

pub(crate) fn apply_player(guid: u64, joined: bool) {
    lock().players.push((guid, joined));
}

pub(crate) fn reset_world_enter() {
    lock().reset_world_enter();
}

pub(crate) fn clear_session() {
    *lock() = State::default();
}

fn list_view(
    state: &State,
    catalog: Option<&MapCatalog>,
    faction: Option<&str>,
) -> BattlefieldListView {
    let map_id = state.map_id();
    let row = catalog.and_then(|catalog| catalog.battleground(map_id));
    let (bracket_min, bracket_max) = state
        .list
        .as_ref()
        .zip(row)
        .map_or((0, 0), |(list, row)| row.bracket_levels(list.bracket));
    let info = catalog
        .and_then(|catalog| catalog.name(map_id))
        .zip(row)
        .map(|(name, row)| BattlefieldMapInfo {
            name: name.to_string(),
            description: match faction {
                Some("Horde") => Some(row.descriptions[0].clone()),
                Some("Alliance") => Some(row.descriptions[1].clone()),
                _ => None,
            },
            min_level: row.min_level,
            max_level: row.max_level,
            field_16: row.field_16,
            field_17: row.field_17,
            field_18: row.field_18,
        });
    BattlefieldListView {
        instances: state
            .list
            .as_ref()
            .map_or_else(Vec::new, |list| list.instances.clone()),
        bracket_min,
        bracket_max,
        info,
        group_queue: row.is_some_and(|row| row.group_queue != 0),
    }
}

fn slot_view(
    slot: Option<&(BattlefieldStatus, Instant)>,
    catalog: Option<&MapCatalog>,
    now: Instant,
) -> BattlefieldQueueSlot {
    let milliseconds = |duration: Duration| duration.as_millis().min(u128::from(u32::MAX)) as u32;
    let map_id = slot.map_or(0, |(status, _)| status.map_id);
    let mut view = BattlefieldQueueSlot {
        map_id,
        map_name: catalog
            .and_then(|catalog| catalog.name(map_id))
            .map(str::to_string),
        ..Default::default()
    };
    let Some((status, at)) = slot else {
        return view;
    };
    view.status = status.status;
    view.instance_id = status.instance_id;
    if let Some(row) = catalog.and_then(|catalog| catalog.battleground(map_id)) {
        (view.min_level, view.max_level) = row.bracket_levels(status.bracket);
    }
    if let Some(delta) = status.time_ms.filter(|&delta| delta != 0) {
        view.port_expiration_ms = milliseconds(
            (*at + Duration::from_millis(u64::from(delta))).saturating_duration_since(now),
        );
    }
    if let Some((estimate, waited)) = status.queued {
        view.estimated_wait_ms = estimate;
        view.time_waited_ms = milliseconds(
            now.saturating_duration_since(*at) + Duration::from_millis(u64::from(waited)),
        );
    }
    view
}

fn fire_message(script: &mut UiScript, key: &str, args: &[&str]) {
    let Ok(template) = script.lua().globals().get::<String>(key) else {
        return;
    };
    if template.is_empty() {
        return;
    }
    let owned: Vec<_> = args.iter().copied().map(Arg::S).collect();
    let text = if args.is_empty() {
        template
    } else {
        fill(&template, &owned)
    };
    script.fire_event(
        "UI_ERROR_MESSAGE",
        vec![benilla_ui::script::ScriptValue::Str(text)],
    );
}

pub(crate) fn feed(
    script: &mut UiScript,
    catalog: Option<&MapCatalog>,
    player_pos: Option<[f32; 3]>,
) -> bool {
    let mut state = lock();
    let mut changed = false;
    if std::mem::take(&mut state.list_dirty) {
        let faction = script
            .eval::<Option<String>>(r#"return (UnitFactionGroup("player"))"#)
            .ok()
            .flatten();
        script.set_battlefield_list(list_view(&state, catalog, faction.as_deref()));
        changed = true;
    }
    if std::mem::take(&mut state.selection_dirty) {
        script.reset_battlefield_selection();
    }
    let now = Instant::now();
    let slots = state
        .queue
        .slots
        .each_ref()
        .map(|slot| slot_view(slot.as_ref(), catalog, now));
    script.set_battlefield_queue(slots, state.queue.instance_expiration_ms(now));
    script.set_battlefield_run_time_ms(state.queue.run_time_ms(now));
    if std::mem::take(&mut state.queue.changed) {
        script.fire_event("UPDATE_BATTLEFIELD_STATUS", Vec::new());
        changed = true;
    }
    if std::mem::take(&mut state.show) {
        script.fire_event("BATTLEFIELDS_SHOW", Vec::new());
        state.anchor = player_pos;
        changed = true;
    }
    if let Some(anchor) = state.anchor {
        let far = player_pos.is_some_and(|pos| {
            let delta = [pos[0] - anchor[0], pos[1] - anchor[1], pos[2] - anchor[2]];
            let length_squared = delta[0] * delta[0] + delta[1] * delta[1] + delta[2] * delta[2];
            length_squared > DEGENERATE_ANCHOR && length_squared > LEASH_RADIUS_YD * LEASH_RADIUS_YD
        });
        if far {
            state.anchor = None;
            script.fire_event("BATTLEFIELDS_CLOSED", Vec::new());
            changed = true;
        }
    }
    for result in std::mem::take(&mut state.verdicts) {
        if result == GROUP_JOIN_DESERTERS {
            fire_message(script, "ERR_GROUP_JOIN_BATTLEGROUND_DESERTERS", &[]);
        } else if let Some(name) = catalog.and_then(|catalog| catalog.name(result)) {
            fire_message(script, "ERR_GROUP_JOIN_BATTLEGROUND_S", &[name]);
        } else {
            fire_message(script, "ERR_GROUP_JOIN_BATTLEGROUND_FAIL", &[]);
        }
    }
    let mut pending = Vec::new();
    for (guid, joined) in std::mem::take(&mut state.players) {
        if let Some(name) = net::ui_player_name(guid) {
            if joined {
                fire_message(script, "ERR_BG_PLAYER_JOINED_SS", &[&name, &name]);
            } else {
                fire_message(script, "ERR_BG_PLAYER_LEFT_S", &[&name]);
            }
        } else {
            net::ask_player_name(guid);
            pending.push((guid, joined));
        }
    }
    state.players = pending;
    changed
}

pub(crate) fn drain(script: &mut UiScript, catalog: Option<&MapCatalog>) {
    let joins = script.take_battlefield_join_requests();
    let lists = script.take_battlefield_list_requests();
    let ports = script.take_battlefield_port_requests();
    let party = net::ui_party();
    let state = lock();
    let map_id = state.map_id();
    for (instance_id, as_group) in joins {
        if as_group && party.in_group != 0 && party.group_type == 1 {
            let max = catalog
                .and_then(|catalog| catalog.battleground(map_id))
                .map_or(0, |row| row.max_players);
            if u64::from(party.count) + 1 > u64::from(max) {
                fire_message(script, "ERR_GROUP_JOIN_BATTLEGROUND_TOO_MANY", &[]);
                continue;
            }
        }
        let battlemaster = state.list.as_ref().map_or(0, |list| list.battlemaster);
        let sent = if battlemaster != 0 {
            net::send_cmd(Cmd::BattlemasterJoin {
                battlemaster,
                map_id,
                instance_id,
                as_group,
            })
        } else {
            net::send_cmd(Cmd::BattlefieldJoin {
                map_id,
                instance_id,
                as_group,
            })
        };
        net::note(format!(
            "battlefield|join|map={map_id}|instance={instance_id}|group={as_group}|sent={sent}"
        ));
    }
    for map_id in lists {
        let sent = net::send_cmd(Cmd::BattlefieldList { map_id });
        net::note(format!("battlefield|list|map={map_id}|sent={sent}"));
    }
    for (index, accept) in ports {
        if let Some(map_id) = state.queue.map_id(index) {
            let sent = net::send_cmd(Cmd::BattlefieldPort { map_id, accept });
            net::note(format!(
                "battlefield|port|slot={index}|map={map_id}|accept={accept}|sent={sent}"
            ));
        }
    }
}
