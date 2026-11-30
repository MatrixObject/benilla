//! The spell tooltip views the stock spell, talent and action tooltips build from.
//!
//! The reference builds a spell tooltip synchronously from its spell cache (`0x52e610`); the VM's
//! builder draws the name line alone until the middle layer answers its asks
//! (`Model::spell_tooltip_asks`), so a talent icon hovers with nothing but its rank cell. This is
//! `benilla-app`'s `ui_tooltip::spell_feed` lane over the catalogs [`Catalogs`] already loads,
//! minus the cells a live caster moves: spell modifiers, reputation, the worn-item search and the
//! chance-to-X stat.

use std::collections::HashSet;

use benilla_formats::SpellDisplay;
use benilla_protocol::messages::{power_display_scale, ObjectFields, PLAYER_SKILL_SLOTS};
use benilla_ui::script::{SpellTooltipView, UiScript};
use benilla_ui::strings::Arg;

use crate::item_vm::{spell_skill_value, TooltipTables};
use crate::net;
use crate::ui_feed::Catalogs;

/// `Targets` bit `0x10` (name inferred): set, the required-item line is skipped (`0x52eeaa`).
const TARGET_ITEM: u32 = 0x10;

/// One load's spell-tooltip state: the ids answered and the player state their views read. Reset
/// with the VM (`ui_feed::attach` builds a new `Feed`).
#[derive(Default)]
pub(crate) struct SpellVm {
    /// The ids whose view has been pushed, kept so a change of the inputs re-answers them.
    answered: HashSet<u32>,
    /// The level, gender and skill values the views were built against.
    key: Option<(u32, u8, Vec<(u32, u32)>)>,
}

impl SpellVm {
    /// Answer the VM's spell-tooltip asks, and re-answer every answered id when the player state
    /// they read has moved. Called from the UI tick, where the VM lives.
    pub(crate) fn feed(&mut self, script: &mut UiScript, cats: &Catalogs, own: &ObjectFields) {
        let level = own.unit_level().unwrap_or(0);
        let gender = own.unit_gender().unwrap_or(0);
        let mut skills: Vec<(u32, u32)> = (0..PLAYER_SKILL_SLOTS)
            .filter_map(|slot| own.player_skill(slot))
            .filter(|s| s.skill_id != 0)
            .map(|s| (u32::from(s.skill_id), u32::from(s.value)))
            .collect();
        skills.sort_unstable();
        let key = (level, gender, skills);
        let changed = self.key.as_ref() != Some(&key);
        self.key = Some(key);
        let mut ids: Vec<u32> = script.take_spell_tooltip_asks();
        if changed {
            ids.extend(self.answered.iter().copied());
        }
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            return;
        }
        // The views read the VM's own `GlobalStrings.lua`, so they build under one immutable
        // borrow of the VM and push after it ends.
        let views: Vec<(u32, SpellTooltipView)> = {
            let skill = |spell_id: u32| spell_skill_value(cats, own, spell_id);
            let tables = TooltipTables::new(cats, script, &skill, gender, level);
            ids.iter()
                .filter_map(|&id| {
                    let d = cats.spells.as_ref()?.get(id)?;
                    Some((id, build_view(d, cats, &tables, own)))
                })
                .collect()
        };
        for (id, view) in views {
            self.answered.insert(id);
            script.set_spell_tooltip(id, view);
        }
    }
}

/// `SStrPrintf` for one `GlobalStrings.lua` key; `None` when the VM has no such row.
fn keyed(tables: &TooltipTables, key: &str, args: &[Arg]) -> Option<String> {
    let template = tables.global(key)?;
    Some(benilla_ui::strings::fill(&template, args))
}

/// The range cell's `{min, max}` with no modifier table: `GetMinMaxRange` (`0x6e3480`) for a caster
/// that stands still, with no target passed (`0x52e9c2` pushes null) and no auto-attack target to
/// hand. Op 5's range modifier, which the app's live caster would apply, is not.
fn range_bounds(cats: &Catalogs, d: &SpellDisplay, own: &ObjectFields) -> Option<(f32, f32)> {
    let row = cats.spell_ranges.as_ref()?.get(d.range_index);
    let (min, max) = benilla_formats::min_max_range(
        d,
        row,
        benilla_formats::RangeUnit::still(own.unit_combat_reach()),
        benilla_formats::RangeTargets::default(),
    )?;
    (max > 0.0).then_some((min, max))
}

/// One spell's tooltip view: the cells the reference's builder (`0x52e610`) fills from the
/// `Spell.dbc` row, the player's own level, gender and skill, and the VM's `GlobalStrings.lua`.
/// Mirrors `benilla-app`'s `ui_tooltip::spell_feed::build_view`.
fn build_view(
    d: &SpellDisplay,
    cats: &Catalogs,
    tables: &TooltipTables,
    own: &ObjectFields,
) -> SpellTooltipView {
    let description = tables.spell_text(d.id).unwrap_or_default();
    let aura_description = tables
        .spell_aura_text(d.id)
        .unwrap_or_else(|| description.clone());
    // The cost cell (`0x52e8ad`): the row's flat cost named by power type (keys at `0x85416c`) and
    // Health for a type outside 0..=4 (`0x52e8fc`), never a percentage. Rage shows wire ÷ 10.
    let div = power_display_scale(d.power_type).max(1);
    let unit = match d.power_type {
        0 => "Mana",
        1 => "Rage",
        2 => "Focus",
        3 => "Energy",
        4 => "Happiness",
        _ => "Health",
    };
    let cost = if d.mana_cost == 0 && d.mana_per_second == 0 {
        None
    } else if d.mana_per_second > 0 {
        Some(format!(
            "{} {unit}, plus {} per sec",
            d.mana_cost / div,
            d.mana_per_second / div
        ))
    } else {
        Some(format!("{} {unit}", d.mana_cost / div))
    };
    // The range cell, after the attribute gate and `max <= 0`. There is no melee wording: the melee
    // row (row 2) resolves to `max(reach + casterReach + 1.3333334, 5.0)` and prints like any
    // other, usually "5 yd range".
    let range = (!d.tooltip_omits_range_line())
        .then(|| {
            let (min, max) = range_bounds(cats, d, own)?;
            let yd = |v: f32| f64::from(v).round_ties_even() as i64;
            let yards = if min > 0.0 {
                format!("{}-{}", yd(min), yd(max))
            } else {
                format!("{}", yd(max))
            };
            keyed(tables, "SPELL_RANGE", &[Arg::S(&yards)])
        })
        .flatten();
    // The cast line: the gate `0x52eb15` also omits it for a TRADE_SKILL or ATTACK `Effect[0]`;
    // then the ladder `0x52eb45`-`0x52ec90` over `GetCastTime(1)` (`52eb4d`), unclamped, where a
    // negative time is "Instant cast" (`0x52ebce`) and a zero one is only for a mana cost (`52ec4b`).
    let base = cats
        .spell_cast_times
        .as_ref()
        .and_then(|c| c.get(d.casting_time_index))
        .map_or(0, |row| {
            row.resolved_ms(tables.caster_level(), d.base_level)
        });
    let cast_time = if d.tooltip_omits_cast_line() {
        None
    } else if base > 0 {
        let (key, v) = if base >= 60_000 {
            ("SPELL_CAST_TIME_MIN", f64::from(base) / 60_000.0)
        } else {
            ("SPELL_CAST_TIME_SEC", f64::from(base) / 1000.0)
        };
        keyed(tables, key, &[Arg::F(v)])
    } else {
        let key = if base < 0 {
            "SPELL_CAST_TIME_INSTANT"
        } else if d.on_next_swing() {
            "SPELL_ON_NEXT_SWING"
        } else if d.tooltip_on_next_ranged() {
            "SPELL_ON_NEXT_RANGED"
        } else if d.tooltip_channeled() {
            "SPELL_CAST_CHANNELED"
        } else if d.power_type == 0 && d.mana_cost > 0 {
            "SPELL_CAST_TIME_INSTANT"
        } else {
            "SPELL_CAST_TIME_INSTANT_NO_MANA"
        };
        keyed(tables, key, &[])
    };
    // The larger recovery column (`0x52eada`): the row's own, its category plus the caster's ranged
    // attack time when the cooldown follows the swing speed.
    let ranged_ms = d
        .ranged_speed_cooldown()
        .then(|| own.unit_ranged_attack_time().unwrap_or(0))
        .unwrap_or(0);
    let recovery_ms = d
        .recovery_ms
        .max(d.category_recovery_ms.saturating_add(ranged_ms));
    let cooldown = (recovery_ms > 0)
        .then(|| {
            let secs = f64::from(recovery_ms) / 1000.0;
            let (key, v) = if secs >= 60.0 {
                ("SPELL_RECAST_TIME_MIN", secs / 60.0)
            } else {
                ("SPELL_RECAST_TIME_SEC", secs)
            };
            keyed(tables, key, &[Arg::F(v)])
        })
        .flatten();
    // Reagents (`SPELL_REAGENTS`, `0x854e54`), named from the template cache the item lane fills.
    // Deviation: with no bag search, none of them reads red.
    let reagents = {
        let parts: Vec<String> = d
            .reagents
            .iter()
            .copied()
            .filter(|&(entry, _)| entry != 0)
            .filter_map(|(entry, count)| {
                let name = net::ui_item_template(entry).map(|t| t.name)?;
                Some(if count > 1 {
                    format!("{name} ({count})")
                } else {
                    name
                })
            })
            .collect();
        (!parts.is_empty()).then(|| format!("Reagents: {}", parts.join(", ")))
    };
    SpellTooltipView {
        name: d.name.clone(),
        rank: d.rank.clone(),
        dispel_type: cats
            .spells
            .as_ref()
            .and_then(|c| c.dispel_name(d))
            .map(str::to_string),
        cost,
        range,
        cast_time,
        cooldown,
        recovery_ms,
        requires_item: (d.targets & TARGET_ITEM == 0 && d.equipped_item_class >= 0)
            .then(|| {
                cats.item_sub_classes
                    .as_ref()?
                    .requirement_name(d.equipped_item_class as u32, d.equipped_item_subclass_mask)
            })
            .flatten()
            .and_then(|name| keyed(tables, "SPELL_EQUIPPED_ITEM", &[Arg::S(&name)])),
        // Deviation: the ffi session keeps no worn-item or shapeshift snapshot, so neither the
        // required-item nor the required-form line ever reads red.
        item_met: true,
        requires_form: (d.stances != 0 && !d.form_mask_is_permissive())
            .then(|| {
                let names: Vec<&str> = (0..32u32)
                    .filter(|b| d.stances & (1 << b) != 0)
                    .filter_map(|b| cats.forms.get(&(b + 1)).map(|f| f.name.as_str()))
                    .filter(|n| !n.is_empty())
                    .collect();
                (!names.is_empty())
                    .then(|| keyed(tables, "SPELL_REQUIRED_FORM", &[Arg::S(&names.join(", "))]))
                    .flatten()
            })
            .flatten(),
        form_met: true,
        reagents,
        // Deviation: the chance-to-X line is the player's live dodge, parry or block stat, which
        // the ffi session does not push.
        chance: None,
        description,
        aura_description,
    }
}
