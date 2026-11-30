//! The zone texts and the `ZONE_CHANGED` family: the FFI port of the updater `0x494780`
//! (`crates/benilla-app/src/area.rs`), whose caches the stock `ZoneText.xml` splash reads and whose
//! event puts the zone's name on the screen. The naming and the event election are the app's law,
//! imported (`benilla_app::zone_signal` / `elect_zone_event`) — this file answers the questions the
//! law asks and writes the slots it fills.
//!
//! - The leaf area is the MCNK id under the body, asked only when the body crosses a chunk; the
//!   zone is that row's single-hop parent (`AreaTable` field 2, itself when 0).
//! - Indoors the body's WMO group answers a second pair of names: the whole-WMO row overrides the
//!   zone slot and the group's own row refills the subzone (`0x67e670`), which is what makes the
//!   abbey read "Northshire Abbey / Main Hall" and the valley outside it read "Northshire Valley".
//! - A zone id change fires `ZONE_CHANGED_NEW_AREA` alone; else a text change fires
//!   `ZONE_CHANGED_INDOORS` indoors and `ZONE_CHANGED` outside. The first world-enter is a zone id
//!   change from the empty cache, which is why the zone name splashes on login.
//! - `GetMinimapZoneText` is subzone-else-zone (`0xb4da28`) with its own `MINIMAP_ZONE_CHANGED`
//!   (`0x494970`), elected independently of the zone event.
//!
//! Two gaps remain:
//! - `GetZonePVPInfo`'s type and faction, which the reference gates on the realm's PvP flag; the
//!   login path holds no realm flags, so both stay nil and the splash keeps its plain colour. The
//!   arena test is the leaf row's own `0x80` and needs no realm, so it is kept.
//! - The reference's poll is an engine update tick, which only runs once the world is on screen;
//!   this lane resolves on the first UI tick after `bn_ui_load`, so the login splash's 3.5 s runs
//!   while the host's loading overlay is still up. An area change mid-session is on screen and
//!   reads the same.

use std::cell::RefCell;
use std::sync::Arc;

use benilla_app::{elect_zone_event, zone_signal, ZoneCache, ZoneSignal};
use benilla_formats::{AreaTableCatalog, WmoArea, WmoAreaCatalog};
use benilla_ui::script::{UiScript, ZoneTexts};

use crate::exterior::BodyRoom;
use crate::net;

/// The law's cache plus this lane's read memo: the chunk the leaf area was read under, and the body
/// and ground the last indoor cast ran at with the room it found. It lives per VM, so every login
/// starts empty and its first resolve is a NEW_AREA.
#[derive(Default)]
struct ZoneState {
    cache: ZoneCache,
    chunk: Option<(u32, u32)>,
    leaf: Option<u32>,
    /// `(feet, terrain z)` for [`Self::room`]; re-cast only when one of them moves.
    cast: Option<([f32; 3], Option<f32>)>,
    room: Option<BodyRoom>,
}

/// Whether this process has read `WMOAreaTable.dbc` yet, and what it got.
enum Interiors {
    Unknown,
    Absent,
    Loaded(Arc<WmoAreaCatalog>),
}

thread_local! {
    static STATE: RefCell<ZoneState> = RefCell::new(ZoneState::default());
    static INTERIORS: RefCell<Interiors> = const { RefCell::new(Interiors::Unknown) };
}

/// Drop the cache with the VM: every world enter is a first enter, and its zone id change splashes.
/// The interior table is data, not VM state, so it survives.
pub(crate) fn clear() {
    STATE.with(|s| *s.borrow_mut() = ZoneState::default());
}

/// Read `WMOAreaTable.dbc` once per process (`0x69d830`'s table). Without it an interior keeps the
/// outdoor zone's names, which is what a client with no table reads; the attempt is not repeated.
fn read_interiors(chain: &mut benilla_formats::Chain) {
    INTERIORS.with(|slot| {
        let fresh = matches!(*slot.borrow(), Interiors::Unknown);
        if fresh {
            *slot.borrow_mut() = match benilla_formats::load_wmo_area_catalog(chain) {
                Ok(cat) => Interiors::Loaded(Arc::new(cat)),
                Err(_) => Interiors::Absent,
            };
        }
    });
}

/// The room's two rows, each by exact key (`0x69d830` and `0x69d8f0`): the hit group's own row and
/// the whole-WMO `-1` row. `None` outdoors or with no table, which leaves the law's outdoor pair.
fn interior_rows(room: Option<&BodyRoom>) -> Option<(u32, u32, Option<WmoArea>, Option<WmoArea>)> {
    let room = room?;
    let cat = INTERIORS.with(|s| match &*s.borrow() {
        Interiors::Loaded(cat) => Some(cat.clone()),
        _ => None,
    })?;
    Some((
        room.wmo_id,
        room.group_area_id,
        cat.group_row(room.wmo_id, room.name_set, room.group_area_id)
            .cloned(),
        cat.default_row(room.wmo_id, room.name_set).cloned(),
    ))
}

/// The leaf row's zone, names and arena bit, `None` when the id has no row — the resolver keeps the
/// last state for areaId 0 rather than naming nothing.
fn leaf_reading(areas: &AreaTableCatalog, leaf: u32) -> Option<(u32, String, String, bool)> {
    let row = areas.get(leaf)?;
    let zone = if row.zone_id == 0 { leaf } else { row.zone_id };
    Some((
        zone,
        areas.name(zone).unwrap_or_default().to_string(),
        row.name.clone(),
        row.flags & 0x80 != 0,
    ))
}

/// Push the caches, then fire what changed: host globals are written before the event, so a
/// handler's `GetZoneText()` already reads the new state.
pub(crate) fn sync(world: *mut crate::BnWorld, script: &mut UiScript) {
    let Some(player) = net::ui_player() else {
        return;
    };
    let chunk = benilla_formats::world_to_chunk(player.pos[0], player.pos[1]);
    // The body the eye sees, in WoW yards, and the open ground under it: the subject of the indoor
    // cast and the face its floor races (`0x6a8a20`, `0x6a8b15`).
    let body = crate::player::ui_pos(world).unwrap_or(player.pos);
    let ground = {
        let z = crate::player::bn_terrain_wow_z(world, body[0], body[1]);
        (!z.is_nan()).then_some(z)
    };
    STATE.with(|slot| {
        let mut st = slot.borrow_mut();
        // The MCNK walk runs on a chunk edge, and only once the tile is actually streamed.
        if st.chunk != Some(chunk) {
            if let Some(area) = crate::audio::player_area() {
                st.chunk = Some(chunk);
                st.leaf = Some(area);
            }
        }
        let Some(leaf) = st.leaf else { return };
        // The room under the body: the cast walks the placed buildings, so it runs only where the
        // body or the ground under it moved.
        if st.cast != Some((body, ground)) {
            st.cast = Some((body, ground));
            st.room = unsafe { world.as_mut() }
                .and_then(|w| w.chain.as_mut())
                .and_then(|chain| {
                    read_interiors(chain);
                    crate::exterior::body_room(chain, body, ground)
                });
        }
        crate::world_map::with_areas(|areas| {
            let Some((zone, real_zone_text, leaf_name, is_arena)) = leaf_reading(areas, leaf)
            else {
                return;
            };
            let rows = interior_rows(st.room.as_ref());
            let indoor = st.room.is_some();
            let Some(signal) = zone_signal(
                &mut st.cache,
                areas,
                leaf,
                zone,
                &real_zone_text,
                &leaf_name,
                indoor,
                rows,
            ) else {
                return;
            };
            let minimap_text = if signal.subzone_text.is_empty() {
                signal.zone_text.clone()
            } else {
                signal.subzone_text.clone()
            };
            let event = elect_zone_event(&st.cache, &signal);
            let minimap_changed = st.cache.minimap_text != minimap_text;
            if event.is_none() && !minimap_changed {
                return;
            }
            script.set_zone_texts(ZoneTexts {
                zone: signal.zone_text.clone(),
                real_zone: real_zone_text,
                subzone: signal.subzone_text.clone(),
                minimap: minimap_text.clone(),
                pvp_type: None,
                pvp_faction: None,
                is_arena,
            });
            if let Some(event) = event {
                script.fire_event(event, vec![]);
                eprintln!(
                    "zone: {event} → zone {:?} / sub {:?} indoor {}",
                    signal.zone_text, signal.subzone_text, signal.indoor
                );
            }
            if minimap_changed {
                script.fire_event("MINIMAP_ZONE_CHANGED", vec![]);
            }
            st.cache.zone_id = Some(signal.zone_id);
            st.cache.zone_text = signal.zone_text;
            st.cache.subzone_text = signal.subzone_text;
            st.cache.minimap_text = minimap_text;
            st.cache.indoor = signal.indoor;
            st.cache.wmo_group = signal.wmo_group;
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache(zone_id: Option<u32>, zone: &str, sub: &str) -> ZoneCache {
        ZoneCache {
            zone_id,
            zone_text: zone.to_string(),
            subzone_text: sub.to_string(),
            minimap_text: if sub.is_empty() {
                zone.to_string()
            } else {
                sub.to_string()
            },
            ..ZoneCache::default()
        }
    }

    fn signal(zone_id: u32, zone: &str, sub: &str, indoor: bool) -> ZoneSignal {
        ZoneSignal {
            zone_id,
            zone_text: zone.to_string(),
            subzone_text: sub.to_string(),
            indoor,
            wmo_group: 0,
        }
    }

    /// A zone id change is the splash; a text change inside the zone is the silent re-cache, and
    /// nothing at all fires when both agree with the cache. Indoors the same text change is the
    /// `ZONE_CHANGED_INDOORS` event instead, which is what renames the zone line in a building.
    #[test]
    fn only_a_zone_id_change_is_a_new_area() {
        let old = cache(Some(45), "Northshire", "Northshire Valley");
        assert_eq!(
            elect_zone_event(&old, &signal(139, "Dun Morogh", "", false)),
            Some("ZONE_CHANGED_NEW_AREA")
        );
        assert_eq!(
            elect_zone_event(&old, &signal(45, "Northshire", "The Salt Farm", false)),
            Some("ZONE_CHANGED")
        );
        assert_eq!(
            elect_zone_event(&old, &signal(45, "Northshire Abbey", "Main Hall", true)),
            Some("ZONE_CHANGED_INDOORS")
        );
        assert_eq!(
            elect_zone_event(&old, &signal(45, "Northshire", "Northshire Valley", false)),
            None
        );
    }

    /// The first resolve of a VM is a zone id change from the empty cache, which is why the zone
    /// name splashes on login.
    #[test]
    fn the_first_resolve_splashes() {
        assert_eq!(
            elect_zone_event(&ZoneCache::default(), &signal(45, "Northshire", "", false)),
            Some("ZONE_CHANGED_NEW_AREA")
        );
    }
}
