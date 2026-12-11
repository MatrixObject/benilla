use benilla_formats::{LockCatalog, GO_STATE_ACTIVE, LOCK_KEY_ITEM, LOCK_KEY_SKILL};
use benilla_protocol::messages::ObjectFields;
use benilla_protocol::world::WorldSession;

use super::{ask_item_template, inventory_rows, ui_item_template, wire_pos_for_row, Cmd, Shared};
use crate::{item_vm, ui_feed};

pub(super) fn flush_templates(session: &mut WorldSession, sh: &Shared) {
    let mut asked = Vec::new();
    {
        let units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
        let mut seen = sh.go_asked.lock().unwrap_or_else(|e| e.into_inner());
        let cached = sh.go_templates.lock().unwrap_or_else(|e| e.into_inner());
        for (guid, rec) in units.iter() {
            if asked.len() == 2 {
                break;
            }
            if rec.kind != 5 {
                continue;
            }
            let Some(entry) = rec.fields.object_entry().filter(|&e| e != 0) else {
                continue;
            };
            if !cached.contains_key(&entry) && seen.insert(entry) {
                asked.push((entry, *guid));
            }
        }
    }
    for (entry, guid) in asked {
        let _ = session.gameobject_query(entry, guid);
    }
}

pub(super) fn insert_template(
    sh: &Shared,
    entry: u32,
    type_id: u32,
    data: &[i32; 24],
    name: String,
) {
    let lock_id = lock_slot(type_id)
        .and_then(|slot| data.get(slot))
        .map(|&v| v.max(0) as u32)
        .unwrap_or(0);
    // A readable plaque's page chain starts at `data[0]` (`GAMEOBJECT_TYPE_TEXT`); the
    // reference reads it from the template, never from a page packet.
    let page_id = if type_id == super::GO_TYPE_TEXT {
        data.first().copied().unwrap_or(0).max(0) as u32
    } else {
        0
    };
    // The mouseover-eligibility column (`0x621b00(type, semantic 0x12)`), the same law
    // `benilla-app/src/go_templates.rs` derives: GENERIC reads `data[1]`, CAPTURE_POINT `data[19]`,
    // every other type's slot answers from its own predicate instead of the template.
    let highlight = match type_id {
        5 => data.get(1).is_some_and(|&v| v != 0),
        29 => data.get(19).is_some_and(|&v| v != 0),
        _ => false,
    };
    sh.go_templates
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            entry,
            super::GoTemplate {
                lock_id,
                type_id,
                page_id,
                highlight,
                name,
            },
        );
}

pub(super) fn action(sh: &Shared, fields: &ObjectFields, guid: u64) -> (Cmd, u32) {
    let use_object = || (Cmd::GameObjUse(guid), 5);
    let Some(entry) = fields.object_entry().filter(|&e| e != 0) else {
        return use_object();
    };
    let Some(lock_id) = sh
        .go_templates
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&entry)
        .map(|t| t.lock_id)
    else {
        return use_object();
    };
    let own = sh
        .units
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&sh.self_guid.load(std::sync::atomic::Ordering::SeqCst))
        .map(|rec| rec.fields.clone());
    let Some(own) = own else {
        return use_object();
    };
    let known = sh.spells.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let action = ui_feed::with_catalogs(|cats| {
        let locks = cats.locks.as_ref()?;
        resolve(locks, lock_id, &known, cats, &own, fields, sh)
    });
    match action.flatten() {
        Some(Action::Spell(spell)) => (
            Cmd::Cast {
                spell,
                target: guid,
            },
            10,
        ),
        Some(Action::Key { entry }) => {
            let Some(row) = find_key(sh, entry) else {
                return use_object();
            };
            let Some(template) = ui_item_template(entry) else {
                ask_item_template(entry);
                return (Cmd::GameObjUse(guid), 0);
            };
            let Some(spell) = template.use_spell_index() else {
                return (Cmd::GameObjUse(guid), 0);
            };
            let (bag, slot) = wire_pos_for_row(row.bag, row.slot);
            (
                Cmd::UseItem {
                    bag,
                    slot,
                    spell,
                    target: guid,
                },
                11,
            )
        }
        None => use_object(),
        Some(Action::Unmet) => (Cmd::GameObjUse(guid), 0),
    }
}

enum Action {
    Spell(u32),
    Key { entry: u32 },
    Unmet,
}

fn resolve(
    locks: &LockCatalog,
    lock_id: u32,
    known: &[u32],
    cats: &ui_feed::Catalogs,
    own: &ObjectFields,
    go: &ObjectFields,
    sh: &Shared,
) -> Option<Action> {
    let slots = locks.slots(lock_id).filter(|_| lock_id != 0)?;
    let spells = cats.spells.as_ref()?;
    let state = go.gameobject_state().unwrap_or(GO_STATE_ACTIVE);
    let locked = go.gameobject_flags() & 0x2 != 0;
    let mut real = false;
    for slot in slots {
        match slot.key_type {
            LOCK_KEY_SKILL => {
                real = true;
                if !slot.available(state, locked) {
                    continue;
                }
                for &id in known {
                    let Some(spell) = spells.get(id) else {
                        continue;
                    };
                    if spell.open_lock_type() != Some(slot.index) {
                        continue;
                    }
                    let skill = item_vm::spell_skill_value(cats, own, id);
                    let required = if slot.skill == 0 {
                        (go.gameobject_level() * 5) as i32
                    } else {
                        slot.skill as i32
                    };
                    if spell.open_lock_skill(skill).unwrap_or(0) >= required {
                        return Some(Action::Spell(id));
                    }
                }
            }
            LOCK_KEY_ITEM => {
                real = true;
                if slot.available(state, locked) && find_key(sh, slot.index).is_some() {
                    return Some(Action::Key { entry: slot.index });
                }
            }
            _ => {}
        }
    }
    real.then_some(Action::Unmet)
}

fn find_key(sh: &Shared, entry: u32) -> Option<super::BnNetInvItem> {
    if let Some(row) = inventory_rows(sh).into_iter().find(|r| r.entry == entry) {
        return Some(row);
    }
    let units = sh.units.lock().unwrap_or_else(|e| e.into_inner());
    let own = units.get(&sh.self_guid.load(std::sync::atomic::Ordering::SeqCst))?;
    for i in 0..32u8 {
        let Some(guid) = own.fields.player_keyring_slot(i) else {
            continue;
        };
        let Some(rec) = units.get(&guid) else {
            continue;
        };
        if rec.fields.object_entry() == Some(entry) {
            return Some(super::BnNetInvItem {
                guid,
                entry,
                bag: 255,
                slot: 81 + i,
                ..Default::default()
            });
        }
    }
    None
}

fn lock_slot(type_id: u32) -> Option<usize> {
    match type_id {
        0 | 1 => Some(1),
        2 | 3 | 6 | 10 | 12 | 13 | 24 | 26 => Some(0),
        25 => Some(4),
        _ => None,
    }
}
