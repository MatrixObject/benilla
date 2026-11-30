//! The trainer window's VM side, ported from `crates/benilla-app/src/ui_trainer`: the
//! `SMSG_TRAINER_LIST` rows resolved into the Lua snapshot, and the frame's verbs turned back into
//! packets.
//!
//! The icon, tooltip and group laws disagree on the same row as the reference does — the icon falls
//! back to the wire wrapper's art where the tooltip hops to the taught spell — so they are kept
//! apart, not unified.

use std::sync::{Mutex, OnceLock};

use benilla_formats::{
    LearnEffect, SkillLineCatalog, SpellCatalog, SPELL_ATTR_IS_TRADESKILL,
    SPELL_EFFECT_CREATE_ITEM, SPELL_EFFECT_LEARN_PET_SPELL, SPELL_EFFECT_LEARN_SPELL,
    SPELL_EFFECT_SKILL_STEP,
};
use benilla_protocol::messages::{trainer_spell_state, ObjectFields, TrainerSpell};
use benilla_ui::script::{
    TrainerAbilityReq, TrainerService, TrainerServiceCategory, TrainerSkillReq, TrainerState,
    TrainerTooltip, UiScript, TRAINER_GROUP_KNOWN,
};
use benilla_ui::strings::Arg;

use crate::item_vm::{spell_skill_value, TooltipTables};
use crate::net;
use crate::ui_feed::{norm_icon, Catalogs};

/// A tradeskill trainer (0 class, 1 mount, 2 tradeskill, 3 pet): its rows group by step and learn,
/// never by skill line, and its icon is the recipe's product.
const TRAINER_TYPE_TRADESKILL: u32 = 2;
/// A mount trainer, which the client calls "talent" (`IsTalentTrainer 0x4d8ed0`).
const TRAINER_TYPE_MOUNT: u32 = 1;

/// The snapshot last pushed and the NPC name the stock window titles itself with
/// (`Blizzard_TrainerUI.lua:90`), kept apart from the store so an unchanged list costs no Lua.
static SHOWN: OnceLock<Mutex<Option<(TrainerState, Option<String>)>>> = OnceLock::new();

fn shown() -> &'static Mutex<Option<(TrainerState, Option<String>)>> {
    SHOWN.get_or_init(|| Mutex::new(None))
}

/// Forget what was pushed, so the next list fires `TRAINER_SHOW` instead of reading as unchanged.
pub(crate) fn forget() {
    if let Ok(mut s) = shown().lock() {
        *s = None;
    }
}

/// `SMSG_TRAINER_LIST`'s per-list reset, then the rows rebuilt and pushed: `TRAINER_SHOW` on an
/// open, `TRAINER_UPDATE` on a change. The rebuild runs every pass, as the reference's re-evaluator
/// does, so a late item template or NPC name repaints without another list.
pub(crate) fn feed(script: &mut UiScript, cats: &Catalogs, own: &ObjectFields) {
    let (guid, trainer_type) = net::with_trainer(|t| (t.guid, t.trainer_type));
    if guid == 0 {
        // The store closed under a window the VM still shows (a session end, a swap).
        let open = shown().lock().map(|s| s.is_some()).unwrap_or(false);
        if open {
            forget();
            script.set_trainer(None);
        }
        return;
    }
    // Nothing to resolve names, icons or groups from until `Spell.dbc` and `SkillLine.dbc` load;
    // without the skill-line catalog every service would group to 0 and drop.
    let (Some(spells), Some(skill_lines)) = (cats.spells.as_ref(), cats.skills.as_ref()) else {
        return;
    };
    // The reset goes in before the push, so `TRAINER_SHOW` finds it; the stock window re-applies its
    // saved filter only on its own `ADDON_LOADED`.
    if net::take_trainer_fresh() {
        script.reset_trainer_list_state(trainer_type);
    }
    let known = net::ui_spells();
    let fresh = {
        let skill = |spell_id: u32| spell_skill_value(cats, own, spell_id);
        let tables = TooltipTables::new(
            cats,
            script,
            &skill,
            own.unit_gender().unwrap_or(0),
            own.unit_level().unwrap_or(0),
        );
        net::with_trainer(|t| {
            TrainerState {
                greeting: t.greeting.clone(),
                trainer_type: t.trainer_type,
                services: t
                    .services
                    .iter()
                    .map(|w| {
                        resolve_service(
                            w,
                            t.trainer_type,
                            spells,
                            skill_lines,
                            &known,
                            cats,
                            &tables,
                        )
                    })
                    .collect(),
                // The engine builds the tree in `set_trainer` from each service's group key.
                groups: Vec::new(),
            }
        })
    };
    let fresh = (fresh, net::ui_creature_name(guid));
    let mut last = shown().lock().unwrap_or_else(|e| e.into_inner());
    if last.as_ref() == Some(&fresh) {
        return;
    }
    // `TRAINER_SHOW` and `TRAINER_UPDATE` carry no argument (`0x4d7b73`, `0x4d83f9`), and the close
    // is fired by the frame's own verb, never here.
    let event = if last.is_some() {
        "TRAINER_UPDATE"
    } else {
        "TRAINER_SHOW"
    };
    *last = Some(fresh.clone());
    drop(last);
    script.set_trainer(Some(fresh.0));
    script.fire_event(event, Vec::new());
}

/// `CloseTrainer` (`0x4d8d50`) is the close core `0x4d7440` with a zero guid: nothing with no
/// trainer (`0x4d7459`), else `TRAINER_CLOSED` first (`0x4d7468`), then the cell cleared
/// (`0x4d747c`) and the snapshot dropped. It sends no packet.
pub(crate) fn drain_close(script: &mut UiScript) {
    if !script.take_trainer_close() || net::with_trainer(|t| t.guid) == 0 {
        return;
    }
    script.fire_event("TRAINER_CLOSED", Vec::new());
    net::ui_trainer_closed();
    forget();
    script.set_trainer(None);
}

/// `OpenTrainer` (`0x4d8d24`) with a player (`TalkToTrainer 0x5df680`): close the window, then ask
/// for the player's own trainer list, which the server answers with nothing.
pub(crate) fn drain_open_own(script: &mut UiScript) {
    if !script.take_trainer_open_own() {
        return;
    }
    drain_close(script);
    let me = net::ui_self_guid();
    if me != 0 {
        let _ = net::send_cmd(net::Cmd::TrainerList(me));
    }
}

/// The Learn clicks (`BuyTrainerService 0x4da210`, which tests nothing before sending), each turned
/// into `CMSG_TRAINER_BUY_SPELL` against the trainer whose list is open.
pub(crate) fn drain_buys(script: &mut UiScript) {
    let buys = script.take_trainer_buys();
    if buys.is_empty() {
        return;
    }
    let trainer = net::with_trainer(|t| t.guid);
    if trainer == 0 {
        // No open trainer: the reference's buy sends with the cell empty and the server refuses it.
        net::push_event("trainer|buy|none".to_string());
        return;
    }
    for spell_id in buys {
        let _ = net::send_cmd(net::Cmd::TrainerBuySpell { trainer, spell_id });
    }
}

/// Resolve one wire row into the Lua service; `known` is the player's spell book, which colours
/// each prerequisite ability.
#[allow(clippy::too_many_arguments)] // one row reads the catalogs, the book and the prose tables
fn resolve_service(
    wire: &TrainerSpell,
    trainer_type: u32,
    spells: &SpellCatalog,
    skill_lines: &SkillLineCatalog,
    known: &[u32],
    cats: &Catalogs,
    tables: &TooltipTables,
) -> TrainerService {
    // `taught` feeds only the group key (`0x4d7c60`); the name, subtext and icon are the wire
    // wrapper's own columns (`0x4d8aa0`, `0x4d8b50`), which differ from the taught spell's on every
    // profession-learn row. The wrapper stays the buy id.
    let taught = spells.learned_spell(wire.spell).unwrap_or(wire.spell);
    let display = spells.get(wire.spell);
    let cat = category(wire.state);
    // The wire has no per-gate bit, so the skill gate follows the service's category; the 1.12
    // client compares the player's own skill value, which this host does not re-evaluate.
    let skill_met = cat != TrainerServiceCategory::Unavailable;
    let skill_req = (wire.req_skill != 0).then(|| TrainerSkillReq {
        name: skill_lines
            .line(wire.req_skill)
            .map(|l| l.name.clone())
            .unwrap_or_else(|| format!("Skill {}", wire.req_skill)),
        rank: wire.req_skill_value,
        met: skill_met,
    });
    // `GetTrainerServiceAbilityReq`'s hasReq is `IsSpellKnown` per requirement, apart from the
    // category (`0x4d96e0`), on a real ability id with no hop.
    let ability_reqs = wire
        .req_spells
        .iter()
        .filter(|&&s| s != 0)
        .map(|&s| TrainerAbilityReq {
            name: match spells.get(s) {
                Some(d) => d.ranked_name(),
                None => format!("Spell {s}"),
            },
            met: known.contains(&s),
        })
        .collect();
    let (group_key, group_name) = service_group(
        wire.spell,
        taught,
        trainer_type,
        cat,
        spells,
        skill_lines,
        tables,
    );
    TrainerService {
        spell_id: wire.spell,
        name: display.map(|d| d.name.clone()),
        subtext: display.and_then(|d| d.rank.clone()),
        texture: service_icon(wire.spell, trainer_type, spells, cats),
        description: service_description(wire, trainer_type, spells, tables),
        cost: wire.cost,
        prof_first_rank: wire.is_primary_prof_first_rank,
        category: cat,
        level_req: u32::from(wire.req_level),
        skill_req,
        ability_reqs,
        is_trade_skill: trainer_type == TRAINER_TYPE_TRADESKILL,
        group_key,
        group_name,
        tooltip: service_tooltip(wire.spell, spells),
        skill_step: display.is_some_and(|d| d.effects.contains(&SPELL_EFFECT_SKILL_STEP)),
        step_increase: step_increase(wire.spell, spells, skill_lines, tables),
        line_name: skill_lines.line(group_key).map(|l| l.name.clone()),
    }
}

/// A wire `state` byte's category; anything but GREEN or GRAY, an unexpected value too, is gated.
/// The reference renders the colour as sent and never recomputes it.
fn category(state: u8) -> TrainerServiceCategory {
    match state {
        trainer_spell_state::GRAY => TrainerServiceCategory::Used,
        trainer_spell_state::GREEN => TrainerServiceCategory::Available,
        _ => TrainerServiceCategory::Unavailable,
    }
}

/// `GetTrainerServiceIcon 0x4d8f50`: at a tradeskill trainer, the item the wire spell's first learn
/// effect (`0x4d8ff5`/`0x4d8ffa`) teaches to create (`0x4d906a`); otherwise the wire spell's own icon
/// (`0x4d9008`), never the taught spell's (`0x4d8fd7`). An uncached template reads `None` until its
/// answer repaints the row, as the client's cache callback does (`0x4d9140`).
fn service_icon(
    wire_spell: u32,
    trainer_type: u32,
    spells: &SpellCatalog,
    cats: &Catalogs,
) -> Option<String> {
    let wire = spells.get(wire_spell)?;
    if trainer_type == TRAINER_TYPE_TRADESKILL {
        // The first learn slot wins; a zero trigger falls to the wire icon, not the next slot.
        let taught = wire
            .effects
            .iter()
            .position(|&e| e == SPELL_EFFECT_LEARN_SPELL || e == SPELL_EFFECT_LEARN_PET_SPELL)
            .map(|i| wire.effect_trigger_spell[i])
            .filter(|&t| t != 0);
        // The taught spell's product item, slot 0 only.
        if let Some(product) = taught
            .and_then(|t| spells.get(t))
            .map(|d| d.effect_item_type[0])
            .filter(|&e| e != 0)
        {
            let Some(display) = net::ui_item_template(product).map(|t| t.display_info_id) else {
                // The reference's cache callback re-fires `TRAINER_UPDATE` when the template lands;
                // the ask is what makes it land.
                net::ask_item_template(product);
                return None;
            };
            return cats
                .items
                .as_ref()
                .and_then(|c| c.get(display))
                .and_then(|d| norm_icon(d.icon.clone()));
        }
    }
    wire.icon.clone()
}

/// `SetTrainerService 0x5338b0` picks the subject a shared tooltip builder describes. An
/// unresolvable trigger moves to the next slot (`0x5339f0`), unlike the icon's first match;
/// `Attributes & 0x20` alone decides item or spell, as the spell builder `0x52e610` redirects on the
/// same bit (`0x52e6d2`), and `Effect[0] == 24` only picks the item's slot.
fn service_tooltip(wire_spell: u32, spells: &SpellCatalog) -> TrainerTooltip {
    let wire_only = TrainerTooltip::Spell {
        spell_id: wire_spell,
        alt_caster: false,
    };
    let Some(wire) = spells.get(wire_spell) else {
        return wire_only;
    };
    for i in 0..3 {
        let effect = wire.effects[i];
        if effect != SPELL_EFFECT_LEARN_SPELL && effect != SPELL_EFFECT_LEARN_PET_SPELL {
            continue;
        }
        let trigger = wire.effect_trigger_spell[i];
        // An unresolvable trigger moves to the next slot, not the fallback.
        let Some(taught) = spells.get(trigger) else {
            continue;
        };
        if taught.attributes & SPELL_ATTR_IS_TRADESKILL != 0 {
            let slot = usize::from(taught.effects[0] == SPELL_EFFECT_CREATE_ITEM);
            return TrainerTooltip::Item(taught.effect_item_type[slot]);
        }
        return TrainerTooltip::Spell {
            spell_id: trigger,
            alt_caster: effect == SPELL_EFFECT_LEARN_PET_SPELL,
        };
    }
    wire_only
}

/// `GetTrainerServiceDescription 0x4d9b40`: the text the stock window shows under the service's
/// cost — the `Spell.dbc` Description column with its `$`-tokens expanded (`0x5075f0` at `0x4d9d6f`).
/// Which record is expanded depends on the row: the wire spell's own text when it has one
/// (`0x4d9c32`), else the spell the first learn effect teaches, whether or not its trigger resolves
/// (`0x4d9bdd`-`0x4d9c18`), with that spell's own text, else, for a tradeskill recipe, the
/// description of the item the taught spell creates (`0x4d9cd0`-`0x4d9d22`, returned verbatim, never
/// expanded). A used row at a mount trainer skips its own text (`0x4d9c29`), and every failure falls
/// back to the wire text again (`0x4d9d39`). `None` is the nil the binding pushes (`0x4d9d90`).
///
/// Deviation: the expansion runs over the active player's reads, including for a `LEARN_PET_SPELL`
/// row, whose caster the reference picks as the pet (`0x6e3130`'s selector); this host reads no pet
/// skill values.
fn service_description(
    wire: &TrainerSpell,
    trainer_type: u32,
    spells: &SpellCatalog,
    tables: &TooltipTables,
) -> Option<String> {
    let d = spells.get(wire.spell)?;
    let learn = (0..3).find(|&i| {
        matches!(
            d.effects[i],
            SPELL_EFFECT_LEARN_SPELL | SPELL_EFFECT_LEARN_PET_SPELL
        )
    });
    let wire_text = d.description.as_deref().filter(|t| !t.is_empty());
    if !(trainer_type == TRAINER_TYPE_MOUNT && wire.state == trainer_spell_state::GRAY) {
        if let Some(t) = wire_text {
            return Some(
                tables
                    .spell_text(wire.spell)
                    .unwrap_or_else(|| t.to_string()),
            );
        }
    }
    if let Some(slot) = learn {
        let taught = d.effect_trigger_spell[slot];
        if let Some(t) = tables.spell_text(taught) {
            return Some(t);
        }
        // The recipe's product carries the only text a `CREATE_ITEM` spell has.
        if spells.get(taught).is_some_and(|t| {
            t.attributes & SPELL_ATTR_IS_TRADESKILL != 0 && t.effects[0] == SPELL_EFFECT_CREATE_ITEM
        }) {
            if let Some(t) = spells
                .get(taught)
                .and_then(|t| net::ui_item_template(t.effect_item_type[0]))
                .map(|item| item.description)
                .filter(|t| !t.is_empty())
            {
                return Some(t);
            }
        }
    }
    wire_text.map(|t| {
        tables
            .spell_text(wire.spell)
            .unwrap_or_else(|| t.to_string())
    })
}

/// The list builder `0x4d7560`'s group key (`0x4d7786`). Type 2 resolves no skill line, so no row
/// drops: 1 when the wire spell steps a skill (`0x4d77b6`), else 2, labelled from the table at
/// `0x807520`. Type 1 puts a known service in the signed `-1` group (`0x4d77e8`). The rest key on
/// the taught spell's skill line (`0x4d7c60` → `0x60c920`), and 0 drops the service (`0x4d7807`).
fn service_group(
    wire_spell: u32,
    taught: u32,
    trainer_type: u32,
    category: TrainerServiceCategory,
    spells: &SpellCatalog,
    skill_lines: &SkillLineCatalog,
    tables: &TooltipTables,
) -> (u32, String) {
    if trainer_type == TRAINER_TYPE_TRADESKILL {
        let step = spells
            .get(wire_spell)
            .is_some_and(|d| d.effects.contains(&SPELL_EFFECT_SKILL_STEP));
        return if step {
            (
                1,
                tables.global("TRADESKILL_SERVICE_STEP").unwrap_or_default(),
            )
        } else {
            (
                2,
                tables
                    .global("TRADESKILL_SERVICE_LEARN")
                    .unwrap_or_default(),
            )
        };
    }
    if trainer_type == TRAINER_TYPE_MOUNT && category == TrainerServiceCategory::Used {
        return (
            TRAINER_GROUP_KNOWN,
            tables.global("KNOWN_TALENTS_HEADER").unwrap_or_default(),
        );
    }
    let line = skill_lines.spell_to_line(taught).unwrap_or(0);
    if line == 0 {
        return (0, String::new());
    }
    let name = skill_lines
        .line(line)
        .map(|l| l.name.clone())
        .unwrap_or_else(|| format!("Skill {line}"));
    (line, name)
}

/// `GetTrainerServiceStepIncrease`'s text (`0x4da030`) for a wire spell's first skill-step effect:
/// `INCREASE_POTENTIAL` over the effect's skill line name and five times its step. Nothing when
/// there is no such effect, the step is 0, or the line has no row; the binding answers nil for a
/// used service whatever this holds.
fn step_increase(
    wire_spell: u32,
    spells: &SpellCatalog,
    skill_lines: &SkillLineCatalog,
    tables: &TooltipTables,
) -> Option<String> {
    let (skill, step) = spells
        .learn_effects(wire_spell)
        .iter()
        .find_map(|e| match *e {
            LearnEffect::SkillStep { skill, step } => Some((skill, step)),
            _ => None,
        })?;
    if step == 0 {
        return None;
    }
    let line = skill_lines.line(skill)?;
    let template = tables.global("INCREASE_POTENTIAL")?;
    Some(benilla_ui::strings::fill(
        &template,
        &[Arg::S(&line.name), Arg::D(5 * i64::from(step))],
    ))
}
