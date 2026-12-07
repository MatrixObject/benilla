use std::collections::{HashMap, VecDeque};

use crate::net::{self, VisualEvent};
use crate::BnWorld;

const RELEASE_WAIT_MAX: f32 = 0.25;

/// The reference's distance volume curve reaches silence around this many yards.
const SOUND_RANGE: f32 = 45.0;

/// `HITINFO_MISS`, `HITINFO_CRITICAL` and `HITINFO_LEFTSWING` (1.12 wire).
const HITINFO_MISS: u32 = 0x10;
const HITINFO_CRITICAL: u32 = 0x80;
const HITINFO_LEFTSWING: u32 = 0x4;

/// `(DONOTRENAME)Combat Miss 1H/2H`, the whiff whooshes (`0x4575b0`'s name cache).
const COMBAT_MISS_1H: u32 = 7080;
const COMBAT_MISS_2H: u32 = 7081;

/// Weapon subclasses swung two-handed, the 2H miss whoosh's set (`0x624c36`).
const TWO_HANDED: [u32; 6] = [1, 5, 6, 8, 10, 17];

/// The fist subclass, what an empty or non-weapon hand swings as.
const UNARMED_SUBCLASS: u32 = 13;

pub(crate) struct VisualState {
    next_id: u64,
    missiles: HashMap<u64, Missile>,
    pending: HashMap<u64, VecDeque<PendingGo>>,
    holds: HashMap<u64, Armed>,
    channels: HashMap<u64, Armed>,
    auras: HashMap<u64, Vec<AuraArmed>>,
}

impl Default for VisualState {
    fn default() -> Self {
        Self {
            next_id: 1,
            missiles: HashMap::new(),
            pending: HashMap::new(),
            holds: HashMap::new(),
            channels: HashMap::new(),
            auras: HashMap::new(),
        }
    }
}

struct Armed {
    spell: u32,
    effects: Vec<u64>,
}

struct AuraArmed {
    spell: u32,
    effects: Vec<u64>,
}

#[derive(Clone)]
struct PendingGo {
    caster: u64,
    spell: u32,
    speed: f32,
    launch: [f32; 3],
    path: Option<String>,
    impact_kit: u32,
    aims: Vec<Aim>,
    queued: f32,
}

struct Resolved {
    stages: benilla_formats::VisualStages,
    speed: f32,
}

#[derive(Clone, Copy)]
enum Aim {
    Unit { target: u64, miss: Option<u8> },
    Ground([f32; 3]),
}

struct Missile {
    id: u64,
    caster: u64,
    spell: u32,
    impact_kit: u32,
    aim: Aim,
    pos: [f32; 3],
    path: Option<String>,
    arrive_in: f32,
}

pub(crate) fn tick(w: &mut BnWorld, dt: f32) {
    let mut state = std::mem::take(&mut w.spell_visual);
    for event in net::take_visual_events() {
        match event {
            VisualEvent::Start {
                caster,
                spell,
                cast_time_ms,
            } => start(w, &mut state, caster, spell, cast_time_ms),
            VisualEvent::Go {
                caster,
                spell,
                hits,
                misses,
                dest,
                ..
            } => go(w, &mut state, caster, spell, hits, misses, dest),
            VisualEvent::Fail { caster, spell } => fail(&mut state, caster, spell),
            VisualEvent::Swing {
                attacker,
                victim,
                hit_info,
            } => swing_sound(w, attacker, victim, hit_info),
            VisualEvent::ProjectilePosition { .. } | VisualEvent::PreResurrect { .. } => {}
        }
    }
    release_pending(w, &mut state, dt);
    advance(w, &mut state, dt);
    poll_channels(w, &mut state);
    poll_auras(w, &mut state);
    state.missiles.retain(|_, m| {
        if net::ui_unit(m.caster).is_none() && m.caster != net::ui_self_guid() {
            net::push_event(format!("missile|{}|end", m.id));
            return false;
        }
        true
    });
    w.spell_visual = state;
}

fn start(w: &mut BnWorld, state: &mut VisualState, caster: u64, spell: u32, cast_time_ms: u32) {
    if caster == 0 {
        return;
    }
    let Some(resolved) = resolve(w, spell, caster, true) else {
        return;
    };
    reap(state, caster);
    if cast_time_ms == 0 {
        play_unit_kit(w, state, caster, resolved.stages.precast);
        return;
    }
    let effects = begin_kit(w, state, caster, resolved.stages.precast);
    state.holds.insert(caster, Armed { spell, effects });
}

fn go(
    w: &mut BnWorld,
    state: &mut VisualState,
    caster: u64,
    spell: u32,
    hits: Vec<u64>,
    misses: Vec<(u64, u8)>,
    dest: Option<[f32; 3]>,
) {
    if caster == 0 {
        return;
    }
    let Some(resolved) = resolve(w, spell, caster, true) else {
        return;
    };
    reap(state, caster);
    play_unit_kit(w, state, caster, resolved.stages.cast);
    if resolved.stages.missile_gate == 0 && resolved.stages.area_effect != 0 {
        if let Some(at) = dest {
            if let Some(path) = effect_path(w, resolved.stages.area_effect) {
                world_fx(state, path, at, facing(caster, at));
            }
        }
    }
    if resolved.speed <= 0.0 {
        for victim in hits {
            impact(w, state, victim, spell, resolved.stages.impact);
        }
        for (victim, code) in misses {
            miss(victim, launch_outcome_code(code));
        }
        return;
    }
    let mut aims: Vec<Aim> = hits
        .into_iter()
        .map(|target| Aim::Unit { target, miss: None })
        .collect();
    aims.extend(misses.into_iter().map(|(target, code)| Aim::Unit {
        target,
        miss: Some(launch_outcome_code(code)),
    }));
    if aims.is_empty() {
        let Some(at) = dest else { return };
        aims.push(Aim::Ground(at));
    }
    let pending = PendingGo {
        caster,
        spell,
        speed: resolved.speed,
        launch: launch_pos(w, caster),
        path: missile_path(w, resolved.stages.missile_model),
        impact_kit: resolved.stages.impact,
        aims,
        queued: 0.0,
    };
    let awaits_release = crate::fx::visual_catalog(w).is_some_and(|visuals| {
        visuals
            .kit(resolved.stages.cast)
            .and_then(|kit| kit.anim_id)
            .is_some()
    });
    if awaits_release {
        state.pending.entry(caster).or_default().push_back(pending);
    } else {
        launch_pending(w, state, pending);
    }
}

fn launch_pending(w: &mut BnWorld, state: &mut VisualState, pending: PendingGo) {
    let launch = pending.launch;
    for aim in pending.aims {
        let Some(at) = aim_pos(aim) else { continue };
        let arrive_in = distance(launch, at) / pending.speed.max(f32::EPSILON) - pending.queued;
        if arrive_in <= 0.0 {
            arrival(
                w,
                state,
                pending.caster,
                pending.spell,
                pending.impact_kit,
                aim,
                at,
            );
            continue;
        }
        let id = state.next_id;
        state.next_id += 1;
        if let Some(path) = pending.path.as_ref() {
            net::push_event(format!(
                "missile|{id}|spawn|{path}|{}|{}|{}|{}",
                launch[0],
                launch[1],
                launch[2],
                yaw(launch, at)
            ));
        }
        state.missiles.insert(
            id,
            Missile {
                id,
                caster: pending.caster,
                spell: pending.spell,
                impact_kit: pending.impact_kit,
                aim,
                pos: launch,
                path: pending.path.clone(),
                arrive_in,
            },
        );
    }
}

fn release_pending(w: &mut BnWorld, state: &mut VisualState, dt: f32) {
    state
        .pending
        .retain(|caster, _| net::ui_unit(*caster).is_some() || *caster == net::ui_self_guid());
    let casters: Vec<u64> = state.pending.keys().copied().collect();
    for caster in casters {
        let Some(queue) = state.pending.get_mut(&caster) else {
            continue;
        };
        for pending in queue.iter_mut() {
            pending.queued += dt;
        }
        let ready: Vec<PendingGo> = queue
            .iter()
            .filter(|p| p.queued >= RELEASE_WAIT_MAX)
            .cloned()
            .collect();
        queue.retain(|p| p.queued < RELEASE_WAIT_MAX);
        if queue.is_empty() {
            state.pending.remove(&caster);
        }
        let launch = launch_pos(w, caster);
        for mut pending in ready {
            pending.launch = launch;
            launch_pending(w, state, pending);
        }
    }
}

fn advance(w: &mut BnWorld, state: &mut VisualState, dt: f32) {
    let ids: Vec<u64> = state.missiles.keys().copied().collect();
    for id in ids {
        let Some(mut missile) = state.missiles.remove(&id) else {
            continue;
        };
        let Some(at) = aim_pos(missile.aim) else {
            net::push_event(format!("missile|{id}|end"));
            continue;
        };
        if missile.arrive_in <= dt {
            net::push_event(format!("missile|{id}|end"));
            arrival(
                w,
                state,
                missile.caster,
                missile.spell,
                missile.impact_kit,
                missile.aim,
                at,
            );
            continue;
        }
        let delta = sub(at, missile.pos);
        for i in 0..3 {
            missile.pos[i] += delta[i] * (dt / missile.arrive_in);
        }
        missile.arrive_in -= dt;
        if missile.path.is_some() {
            net::push_event(format!(
                "missile|{id}|move|{}|{}|{}|{}",
                missile.pos[0],
                missile.pos[1],
                missile.pos[2],
                yaw(missile.pos, at)
            ));
        }
        state.missiles.insert(id, missile);
    }
}

fn arrival(
    w: &mut BnWorld,
    state: &mut VisualState,
    _caster: u64,
    spell: u32,
    impact_kit: u32,
    aim: Aim,
    _at: [f32; 3],
) {
    match aim {
        Aim::Unit { target, miss: None } => impact(w, state, target, spell, impact_kit),
        Aim::Unit {
            target,
            miss: Some(code),
        } => miss(target, code),
        Aim::Ground(_) => {}
    }
}

fn impact(w: &mut BnWorld, state: &mut VisualState, victim: u64, spell: u32, impact_kit: u32) {
    play_unit_kit(w, state, victim, impact_kit);
    net::push_spell_hit(spell, victim);
}

fn miss(victim: u64, code: u8) {
    let anim = match code {
        3 => Some(2),
        5 => Some(5),
        _ => None,
    };
    if let Some(anim) = anim {
        net::push_event(format!("react|{victim}|{anim}|0"));
    }
}

fn fail(state: &mut VisualState, caster: u64, spell: u32) {
    if state.holds.get(&caster).is_some_and(|a| a.spell == spell) {
        reap(state, caster);
    }
}

fn reap(state: &mut VisualState, caster: u64) {
    if let Some(armed) = state.holds.remove(&caster) {
        for id in armed.effects {
            net::push_event(format!("fx|state|{id}|end"));
        }
    }
}

fn end_armed(armed: Armed) {
    for id in armed.effects {
        net::push_event(format!("fx|state|{id}|end"));
    }
}

fn poll_channels(w: &mut BnWorld, state: &mut VisualState) {
    let guids = net::ui_unit_guids();
    let live: std::collections::HashSet<u64> = guids.iter().copied().collect();
    state.channels.retain(|guid, armed| {
        if live.contains(guid) {
            true
        } else {
            end_armed(Armed {
                spell: armed.spell,
                effects: std::mem::take(&mut armed.effects),
            });
            false
        }
    });
    for guid in guids {
        let Some(unit) = net::ui_unit(guid) else {
            continue;
        };
        let current = unit.fields.unit_channel_spell();
        let previous = state.channels.get(&guid).map_or(0, |a| a.spell);
        if current == previous {
            continue;
        }
        if let Some(old) = state.channels.remove(&guid) {
            end_armed(old);
        }
        if current == 0 {
            continue;
        }
        let Some(resolved) = resolve(w, current, guid, false) else {
            continue;
        };
        let effects = begin_kit(w, state, guid, resolved.stages.channel);
        state.channels.insert(
            guid,
            Armed {
                spell: current,
                effects,
            },
        );
    }
}

fn poll_auras(w: &mut BnWorld, state: &mut VisualState) {
    let guids = net::ui_unit_guids();
    let live: std::collections::HashSet<u64> = guids.iter().copied().collect();
    state.auras.retain(|guid, armed| {
        if live.contains(guid) {
            true
        } else {
            for aura in armed {
                for id in std::mem::take(&mut aura.effects) {
                    net::push_event(format!("fx|state|{id}|end"));
                }
            }
            false
        }
    });
    for guid in guids {
        let Some(unit) = net::ui_unit(guid) else {
            continue;
        };
        let mut current: Vec<u32> = unit.fields.unit_auras().map(|a| a.spell_id).collect();
        current.sort_unstable();
        current.dedup();
        let previous = state.auras.remove(&guid).unwrap_or_default();
        for old in previous {
            if !current.contains(&old.spell) {
                for id in old.effects {
                    net::push_event(format!("fx|state|{id}|end"));
                }
            } else {
                state.auras.entry(guid).or_default().push(old);
            }
        }
        for spell in current {
            if state
                .auras
                .get(&guid)
                .is_some_and(|rows| rows.iter().any(|a| a.spell == spell))
            {
                continue;
            }
            let Some(resolved) = resolve(w, spell, guid, false) else {
                continue;
            };
            let effects = begin_kit(w, state, guid, resolved.stages.state);
            state
                .auras
                .entry(guid)
                .or_default()
                .push(AuraArmed { spell, effects });
        }
    }
}

fn begin_kit(w: &mut BnWorld, state: &mut VisualState, guid: u64, kit: u32) -> Vec<u64> {
    ring_kit_sound(w, guid, kit);
    let mut ids = Vec::new();
    let pose = net::ui_unit_pose(guid);
    let facing = net::ui_unit(guid).map_or(0.0, |u| u.facing);
    for (tag, path) in kit_effects(w, kit) {
        let id = state.next_id;
        state.next_id += 1;
        if tag == benilla_formats::WORLD_EFFECT_TAG {
            if let Some(pos) = pose {
                net::push_event(format!(
                    "fx|state|{id}|begin|{guid}|{tag}|{path}|{}|{}|{}|{facing}",
                    pos[0], pos[1], pos[2]
                ));
            }
        } else {
            net::push_event(format!("fx|state|{id}|begin|{guid}|{tag}|{path}"));
        }
        ids.push(id);
    }
    ids
}

fn world_fx(state: &mut VisualState, path: String, at: [f32; 3], yaw: f32) {
    let id = state.next_id;
    state.next_id += 1;
    net::push_event(format!(
        "fx|world|{id}|{path}|{}|{}|{}|{yaw}|1",
        at[0], at[1], at[2]
    ));
}

fn resolve(w: &mut BnWorld, spell: u32, caster: u64, ranged: bool) -> Option<Resolved> {
    if w.spells.is_none() {
        w.spells = w
            .chain
            .as_mut()
            .and_then(|c| benilla_formats::load_spell_catalog(c).ok());
    }
    let display = w.spells.as_ref()?.get(spell)?;
    let (visual, is_ranged, speed) = (display.visual, display.ranged_slot(), display.speed);
    let visuals = crate::fx::visual_catalog(w)?;
    let mut stages = visuals.stages(visual).copied().unwrap_or_default();
    if ranged && is_ranged {
        if let Some(weapon) = caster_weapon_visual(w, caster).and_then(|id| visuals.stages(id)) {
            stages = stages.merged_over_weapon(weapon);
        }
    }
    Some(Resolved { stages, speed })
}

fn caster_weapon_visual(w: &mut BnWorld, caster: u64) -> Option<u32> {
    let unit = net::ui_unit(caster)?;
    let display_id = match unit.kind {
        3 => unit.fields.unit_virtual_item_display(2),
        4 => unit
            .fields
            .player_visible_item_entry(17)
            .filter(|entry| *entry != 0)
            .and_then(|entry| net::ui_item_template(entry))
            .map(|item| item.display_info_id),
        _ => return None,
    }
    .filter(|display| *display != 0)?;
    if w.item_display.is_none() {
        w.item_display = w
            .chain
            .as_mut()
            .and_then(|c| benilla_formats::load_item_display_catalog(c).ok());
    }
    let visual = w.item_display.as_ref()?.get(display_id)?.spell_visual;
    (visual != 0).then_some(visual)
}

fn kit_effects(w: &mut BnWorld, kit: u32) -> Vec<(u16, String)> {
    let Some(visuals) = crate::fx::visual_catalog(w) else {
        return Vec::new();
    };
    let Some(kit) = visuals.kit(kit) else {
        return Vec::new();
    };
    kit.effects()
        .filter_map(|(tag, effect)| {
            visuals
                .effect_path(effect)
                .map(|p| (tag, crate::creature::m2_path(p)))
        })
        .collect()
}

fn play_unit_kit(w: &mut BnWorld, state: &mut VisualState, guid: u64, kit: u32) {
    ring_kit_sound(w, guid, kit);
    let (anim, effects) = kit_from_stages(w, kit);
    if let Some(anim) = anim {
        net::push_event(format!("react|{guid}|{anim}|1"));
    }
    let pose = if guid == net::ui_self_guid() {
        crate::player::ui_pos(w as *const BnWorld as *mut BnWorld)
    } else {
        net::ui_unit_pose(guid)
    };
    let facing = net::ui_unit(guid).map_or(0.0, |u| u.facing);
    for (tag, path) in effects {
        if tag == benilla_formats::WORLD_EFFECT_TAG {
            if let Some(pos) = pose {
                world_fx(state, path, pos, facing);
            }
        } else {
            net::push_event(format!("fx|kit|{guid}|{tag}|{path}"));
        }
    }
}

fn kit_from_stages(w: &mut BnWorld, kit: u32) -> (Option<u32>, Vec<(u16, String)>) {
    let Some(visuals) = crate::fx::visual_catalog(w) else {
        return (None, Vec::new());
    };
    let anim = visuals.kit(kit).and_then(|k| k.anim_id).map(u32::from);
    (anim, kit_effects(w, kit))
}

fn effect_path(w: &mut BnWorld, effect: u32) -> Option<String> {
    let visuals = crate::fx::visual_catalog(w)?;
    visuals.effect_path(effect).map(crate::creature::m2_path)
}

fn missile_path(w: &mut BnWorld, effect: u32) -> Option<String> {
    (effect != 0).then(|| effect_path(w, effect)).flatten()
}

fn launch_pos(w: &BnWorld, caster: u64) -> [f32; 3] {
    if caster == net::ui_self_guid() {
        if let Some(pos) = crate::player::ui_pos(w as *const BnWorld as *mut BnWorld) {
            return pos;
        }
    }
    net::ui_unit_pose(caster).unwrap_or([0.0; 3])
}

fn aim_pos(aim: Aim) -> Option<[f32; 3]> {
    match aim {
        Aim::Unit { target, .. } => net::ui_unit_pose(target),
        Aim::Ground(at) => Some(at),
    }
}

fn facing(caster: u64, at: [f32; 3]) -> f32 {
    net::ui_unit_pose(caster).map_or(0.0, |from| yaw(from, at))
}

fn yaw(from: [f32; 3], to: [f32; 3]) -> f32 {
    (to[1] - from[1]).atan2(to[0] - from[0])
}

fn distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    let d = sub(a, b);
    (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt()
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

/// The listener is our own body: the raw pointer dance the cast lanes already use.
fn listener_pos(w: &mut BnWorld) -> Option<[f32; 3]> {
    crate::player::ui_pos(w as *const BnWorld as *mut BnWorld)
}

fn falloff(at: [f32; 3], listener: [f32; 3]) -> f32 {
    ((SOUND_RANGE - distance(at, listener)) / SOUND_RANGE).clamp(0.0, 1.0)
}

/// Ring a `SpellVisualKit`'s field-13 `SoundEntries` id at its unit, attenuated by distance.
/// Kits with no sound (most state kits) stay silent.
fn ring_kit_sound(w: &mut BnWorld, guid: u64, kit: u32) {
    let sound = crate::fx::visual_catalog(w)
        .and_then(|v| v.kit(kit).and_then(|k| k.sound));
    crate::audio::probe_line(format!("spellkit {kit} on {guid} -> sound {sound:?}"));
    let Some(sound) = sound else {
        return;
    };
    let listener = listener_pos(w);
    let at = if guid == net::ui_self_guid() {
        listener
    } else {
        net::ui_unit_pose(guid)
    };
    let Some(at) = at else { return };
    crate::audio::play_kit_sound(sound, falloff(at, listener.unwrap_or(at)));
}

/// The swinging hand's `(class, subclass)`, only when it holds a weapon (`ItemClass` 2).
fn attacker_weapon(attacker: u64, offhand: bool) -> Option<(u32, u32)> {
    let unit = net::ui_unit(attacker)?;
    if unit.kind != 4 {
        return None;
    }
    let entry = unit
        .fields
        .player_visible_item_entry(if offhand { 16 } else { 15 })?;
    if entry == 0 {
        return None;
    }
    let info = net::ui_item_info(entry);
    (info.class == 2).then_some((info.class, info.subclass))
}

fn load_subclass(w: &mut BnWorld) -> Option<&benilla_formats::ItemSubClassCatalog> {
    if w.item_subclass.is_none() {
        w.item_subclass = w
            .chain
            .as_mut()
            .and_then(|c| benilla_formats::load_item_sub_classes(c).ok());
    }
    w.item_subclass.as_ref()
}

fn load_weapon_swings(w: &mut BnWorld) -> Option<&benilla_formats::WeaponSwingCatalog> {
    if w.weapon_swings.is_none() {
        w.weapon_swings = w
            .chain
            .as_mut()
            .and_then(|c| benilla_formats::load_weapon_swing_catalog(c).ok());
    }
    w.weapon_swings.as_ref()
}

/// A melee swing's whoosh: `WeaponSwingSounds2` by the weapon's `WeaponSwingSize` and the
/// crit bit for a connecting swing, the fixed miss kit by handedness for a whiff.
fn swing_sound(w: &mut BnWorld, attacker: u64, _victim: u64, hit_info: u32) {
    let Some(listener) = listener_pos(w) else {
        return;
    };
    let at = if attacker == net::ui_self_guid() {
        listener
    } else {
        match net::ui_unit_pose(attacker) {
            Some(pos) => pos,
            None => return,
        }
    };
    let offhand = hit_info & HITINFO_LEFTSWING != 0;
    let (class, subclass) = attacker_weapon(attacker, offhand).unwrap_or((2, UNARMED_SUBCLASS));
    let kit = if hit_info & HITINFO_MISS != 0 {
        if TWO_HANDED.contains(&subclass) {
            COMBAT_MISS_2H
        } else {
            COMBAT_MISS_1H
        }
    } else {
        let weight = load_subclass(w)
            .and_then(|c| c.weapon_swing_size(class, subclass))
            .unwrap_or(0);
        let Some(kit) =
            load_weapon_swings(w).and_then(|c| c.kit(weight, hit_info & HITINFO_CRITICAL != 0))
        else {
            return;
        };
        kit
    };
    crate::audio::probe_line(format!(
        "swing {attacker} hit_info {hit_info:#x} class {class} subclass {subclass} -> kit {kit}"
    ));
    crate::audio::play_kit_sound(kit, falloff(at, listener));
}

fn launch_outcome_code(code: u8) -> u8 {
    if code == 4 {
        9
    } else {
        code
    }
}
