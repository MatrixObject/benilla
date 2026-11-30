//! The player's area identity for the UI: the `ZONE_CHANGED` event family and the host globals
//! behind `GetZoneText`, `GetSubZoneText`, `GetRealZoneText`, `GetMinimapZoneText` and
//! `GetZonePVPInfo`, all fired from the one updater `0x494780`.
//!
//! - A zone id change fires `ZONE_CHANGED_NEW_AREA` alone; else a text change fires
//!   `ZONE_CHANGED_INDOORS` or `ZONE_CHANGED` by the indoor bit. The first world-enter is a zone
//!   id change from the zeroed cache.
//! - The zone is the leaf's single-hop parent (AreaTable field 2, itself when 0).
//! - The indoor bit is the faces-only down-ray (`0x6a87f0`): the surface below is a WMO face whose
//!   group lacks MOGP `0x8` EXTERIOR.
//! - Indoor naming (`0x67e670`): while indoors in the same group the whole updater is skipped
//!   (`[0x868608]`, `[0x86860c]`). On a change, the whole-WMO row (`0x69d830`) overrides the zone
//!   slot and nulls the subzone when its name is non-empty and differs from the subzone; an
//!   unnamed row resolves through its `AreaTableID`, a missing row never overrides. Then the
//!   group's own row (`0x69d8f0`) refills the subzone. Both are exact-key lookups.
//! - `GetRealZoneText` reads the zone name before the indoor override.
//! - `GetMinimapZoneText` is subzone-else-zone (`0xb4da28`), with its own `MINIMAP_ZONE_CHANGED`
//!   (`0x494970`).
//!
//! On the first world-enter `0x494780` also sets the world map to the player's zone
//! (`0x4a6650`); that half lives in `crate::ui_world_map::world_enter_selection`.
//!
//! Host globals are written before the event fires, so a handler's `GetZoneText()` sees the new
//! state.
//!
//! Deviation: the indoor dedup keys `(WMOID, MOGP uniqueID)`, not the client's raw per-WMO group
//! index, because the raw index can alias across adjacent buildings.
//!
//! `GetZonePVPInfo`'s type and faction show only on a PvP realm or in one of the six capitals
//! (zone Flags `0x10`); elsewhere they are nil and the stock zone texts stay uncoloured.

use bevy::ecs::system::NonSendMut;
use bevy::prelude::*;

use benilla_formats::{AreaTableCatalog, AreaTableRow, WmoArea};
use benilla_ui::script::UiScript;

use crate::net::{ObjectStore, SelfPlayer};
use crate::target::Factions;
use benilla_assets::{AssetSet, LockRecover, WorldAssets};

/// The shared `AreaTable.dbc` catalog, read by the world map and this module; absent if the DBC
/// failed to read.
#[derive(Resource)]
pub(crate) struct AreaTableRes(pub(crate) AreaTableCatalog);

fn load_area_table(mut commands: Commands, assets: Option<Res<WorldAssets>>) {
    let Some(assets) = assets else { return };
    let loaded = {
        let mut chain = assets.chain.lock_recover();
        benilla_formats::load_area_table_catalog(&mut chain)
    };
    match loaded {
        Ok(cat) => {
            info!("area: {} rows in the shared AreaTable catalog", cat.len());
            commands.insert_resource(AreaTableRes(cat));
        }
        Err(e) => warn!("area: AreaTable catalog failed to load: {e:#}"),
    }
}

/// The client's zone-text cache: the compare targets of `0x494780`, the minimap line's cache
/// (`0x494970`) and the indoor dedup pair (`[0x868608]`, `[0x86860c]`). It lives per VM, so every
/// login starts zeroed and its first resolve is a NEW_AREA. `benilla-ffi`'s zone-text lane keeps
/// one of these: the naming and election below is the law of both runtimes, not a copy.
#[derive(Default)]
pub struct ZoneCache {
    /// `None` until the first resolve.
    pub zone_id: Option<u32>,
    pub zone_text: String,
    pub subzone_text: String,
    pub minimap_text: String,
    /// `[0x868608]`.
    pub indoor: bool,
    /// The previous hit group (`[0x86860c]`, keyed as the module doc's deviation says).
    pub wmo_id: u32,
    pub wmo_group: u32,
}

/// One resolve's compare inputs.
pub struct ZoneSignal {
    pub zone_id: u32,
    pub zone_text: String,
    pub subzone_text: String,
    pub indoor: bool,
    /// `[0x86860c]`'s second half, 0 outdoors: the caller stores it once the resolve lands.
    pub wmo_group: u32,
}

/// The event election of `0x494780`.
pub fn elect_zone_event(cache: &ZoneCache, next: &ZoneSignal) -> Option<&'static str> {
    if cache.zone_id != Some(next.zone_id) {
        return Some("ZONE_CHANGED_NEW_AREA");
    }
    if cache.zone_text != next.zone_text || cache.subzone_text != next.subzone_text {
        return Some(if next.indoor {
            "ZONE_CHANGED_INDOORS"
        } else {
            "ZONE_CHANGED"
        });
    }
    None
}

/// One resolve of the texts `0x67e670` writes: the outdoor pair from the leaf row — the zone is the
/// leaf's single-hop parent `zone`, its text [`ZoneCache`]'s `real_zone_text` before any override —
/// then the indoor arm. `rows` is the room under the body, `(MOHD.wmoID, MOGP uniqueID, the hit
/// group's own row, the whole-WMO `-1` row)`, and `None` outdoors or where the table has no rows;
/// `indoor` is the down-ray's claim either way, since it is what picks `ZONE_CHANGED_INDOORS`.
///
/// `None` is the client's dedup skip — the same nonzero room as the last indoor resolve, which
/// abandons the updater before it compares. The caller stores `indoor` and the signal's
/// `wmo_group` only when the resolve lands, as the client's `[0x868608]`/`[0x86860c]` writes sit
/// past its early returns.
pub fn zone_signal(
    cache: &mut ZoneCache,
    areas: &AreaTableCatalog,
    leaf: u32,
    zone: u32,
    real_zone_text: &str,
    leaf_name: &str,
    indoor: bool,
    rows: Option<(u32, u32, Option<WmoArea>, Option<WmoArea>)>,
) -> Option<ZoneSignal> {
    let mut zone_text = real_zone_text.to_string();
    let mut subzone_text = if leaf == zone {
        String::new()
    } else {
        leaf_name.to_string()
    };

    let mut wmo_group = 0u32;
    if let Some((wmo_id, group_area_id, group, default)) = rows {
        // The client keys `[groupRec+0x7c]`, nonzero-gated; see the module doc's deviation.
        wmo_group = group_area_id;
        if cache.indoor
            && group_area_id != 0
            && (cache.wmo_id, cache.wmo_group) == (wmo_id, wmo_group)
        {
            return None;
        }
        cache.wmo_id = wmo_id;
        // The whole-WMO -1 row. An unnamed one with `AreaTableID` 0 takes the leaf's name, which
        // is the terrain areaId the client's area-0 arm reads.
        let a_name = default.as_ref().map(|d| {
            if !d.name.is_empty() {
                d.name.clone()
            } else if d.area_table_id != 0 {
                areas.name(d.area_table_id).unwrap_or_default().to_string()
            } else {
                leaf_name.to_string()
            }
        });
        if let Some(a) = a_name.filter(|n| !n.is_empty()) {
            if a != subzone_text {
                zone_text = a;
                subzone_text = String::new();
            }
        }
        // The hit group's own row refills the subzone.
        if let Some(b) = group
            .as_ref()
            .map(|r| r.name.as_str())
            .filter(|n| !n.is_empty())
        {
            subzone_text = b.to_string();
        }
    }
    Some(ZoneSignal {
        zone_id: zone,
        zone_text,
        subzone_text,
        indoor,
        wmo_group,
    })
}

/// Resolves the texts and PvP info, pushes the zone caches, then fires the elected zone event and,
/// independently, `MINIMAP_ZONE_CHANGED`.
fn feed_zone_events(
    script: Option<NonSendMut<UiScript>>,
    world: benilla_world::world_point::WorldPoint,
    areas: Option<Res<AreaTableRes>>,
    factions: Option<Res<Factions>>,
    self_store: Query<&ObjectStore, With<SelfPlayer>>,
    realm_pvp: Option<Res<RealmPvp>>,
    mut cache: Local<crate::ui_script::VmMemo<ZoneCache>>,
) {
    let (Some(mut script), Some(areas)) = (script, areas) else {
        return;
    };
    let cache = cache.get(&script);
    let Some(leaf) = world.area() else { return };
    let Some(leaf_row) = areas.0.get(leaf) else {
        // An unknown id keeps the last state, as the resolver does for areaId 0.
        return;
    };
    let zone = if leaf_row.zone_id == 0 {
        leaf
    } else {
        leaf_row.zone_id
    };
    let real_zone_text = areas.0.name(zone).unwrap_or_default().to_string();
    let indoor = world.area_interior().is_some();
    let rows = world
        .area_interior_rows()
        .map(|(k, group, default)| (k.wmo_id, k.group_area_id, group, default));
    let Some(signal) = zone_signal(
        cache,
        &areas.0,
        leaf,
        zone,
        &real_zone_text,
        &leaf_row.name,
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

    let event = elect_zone_event(cache, &signal);
    let minimap_changed = cache.minimap_text != minimap_text;
    if event.is_none() && !minimap_changed {
        return;
    }

    let zone_row = areas.0.get(zone);
    let template = factions
        .as_ref()
        .zip(self_store.single().ok())
        .and_then(|(f, store)| f.catalog().template(store.0.unit_faction_template()?))
        .map(|t| (t.friend_group_mask, t.enemy_group_mask));
    let realm_pvp = realm_pvp.is_some_and(|r| r.0);
    let (ty, is_arena) = zone_pvp_info(realm_pvp, leaf_row, zone_row, template);
    // factionName is FactionGroup.dbc's Name for the zone's mask bit.
    let pvp = ty.map(|ty| {
        let mask = zone_row.map_or(0, |r| r.faction_group_mask);
        let name = factions
            .as_ref()
            .and_then(|f| f.catalog().faction_group_name(mask))
            .unwrap_or("");
        (ty, name)
    });
    let pvp_type = pvp.map_or("", |(ty, _)| ty);

    script.set_zone_texts(benilla_ui::script::ZoneTexts {
        zone: signal.zone_text.clone(),
        real_zone: real_zone_text,
        subzone: signal.subzone_text.clone(),
        minimap: minimap_text.clone(),
        pvp_type: pvp.map(|(ty, _)| ty.to_string()),
        pvp_faction: pvp_faction_text(pvp),
        is_arena,
    });

    if let Some(event) = event {
        script.fire_event(event, vec![]);
        debug!(
            "area: {event} → zone {:?} / sub {:?} ({pvp_type})",
            signal.zone_text, signal.subzone_text
        );
    }
    if minimap_changed {
        script.fire_event("MINIMAP_ZONE_CHANGED", vec![]);
        debug!("area: minimap zone text → {minimap_text:?}");
    }
    cache.zone_id = Some(signal.zone_id);
    cache.zone_text = signal.zone_text;
    cache.subzone_text = signal.subzone_text;
    cache.minimap_text = minimap_text;
    cache.indoor = signal.indoor;
    cache.wmo_group = signal.wmo_group;
}

/// `GetZonePVPInfo`'s second value: with a type answered, the faction name is always a string,
/// starting as the empty string (`0x48d633`, `0x882748`) and pushed by `lua_pushstring`
/// (`0x48d68f`) whether or not a FactionGroup row supplied one; only the bail (`0x48d6b5`) pushes
/// nil.
fn pvp_faction_text(pvp: Option<(&str, &str)>) -> Option<String> {
    pvp.map(|(_, faction)| faction.to_string())
}

/// `GetZonePVPInfo` (`0x48d540`): `(pvpType, isArena)`. isArena is the leaf's Flags `0x80`, read
/// before any bail. The type is nil with no zone row, no faction template, or the display gate
/// closed: it opens on a PvP realm ([`RealmPvp`]) or in a zone whose Flags carry `0x10`, the six
/// capitals (`0x48d5c2`/`0x48d5cc`). Open, it is the zone's FactionGroupMask against the template's
/// `(friend, enemy)` masks, "contested" when neither, never "arena".
fn zone_pvp_info(
    realm_pvp: bool,
    leaf: &AreaTableRow,
    zone: Option<&AreaTableRow>,
    template: Option<(u32, u32)>,
) -> (Option<&'static str>, bool) {
    let is_arena = leaf.flags & 0x80 != 0;
    let ty = zone
        .filter(|z| realm_pvp || z.flags & 0x10 != 0)
        .zip(template)
        .map(|(z, (friend, enemy))| {
            let mask = z.faction_group_mask;
            if mask & friend != 0 {
                "friendly"
            } else if mask & enemy != 0 {
                "hostile"
            } else {
                "contested"
            }
        });
    (ty, is_arena)
}

/// `[0x88272c]`, the realm's PvP flag the display gate reads: the selected realm's
/// `PlayerKillingAllowed` in `Cfg_Configs.dbc`, stored once per world entry from the character
/// list (`0x4015de` in `0x401570`), so a `/reload` or a far teleport keeps it.
#[derive(Resource, Default)]
pub(crate) struct RealmPvp(bool);

/// Latch [`RealmPvp`] from the realm this session entered the world on.
fn latch_realm_pvp(
    mut latch: ResMut<RealmPvp>,
    roster: Option<Res<crate::glue_session::roster::Roster>>,
    tables: Option<Res<crate::glue_session::realm::RealmTables>>,
) {
    let realm_type = roster.and_then(|r| r.realm.as_ref().map(|realm| realm.realm_type));
    let row = realm_type
        .zip(tables)
        .and_then(|(t, tables)| tables.row_pvp(t));
    latch.0 = latched_realm_pvp(latch.0, row);
}

/// A realm type with no `Cfg_Configs.dbc` row skips the store (`0x4015d2`) and keeps the last
/// world entry's value, which the process starts at 0 (`.data`).
fn latched_realm_pvp(previous: bool, row_pvp: Option<bool>) -> bool {
    row_pvp.unwrap_or(previous)
}

/// The shared area catalog and the zone-event feed.
pub(crate) struct AreaPlugin;

impl Plugin for AreaPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<RealmPvp>()
            .add_systems(Startup, load_area_table.after(AssetSet::Open))
            .add_systems(
                OnEnter(crate::client_state::ClientState::InWorld),
                latch_realm_pvp,
            )
            .add_systems(
                Update,
                // After the leaf authority: leaf, indoor bit and names must come from one frame,
                // as in the client's single-pass resolve (`0x67e510`), or a stale leaf fires a
                // spurious splash.
                feed_zone_events
                    .after(crate::ui_script::UiInput)
                    .after(benilla_world::terrain_stream::AreaAuthoritySet),
            );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sig(zone_id: u32, zone: &str, sub: &str, indoor: bool) -> ZoneSignal {
        ZoneSignal {
            zone_id,
            zone_text: zone.into(),
            subzone_text: sub.into(),
            indoor,
            wmo_group: 0,
        }
    }

    fn cache(zone_id: Option<u32>, zone: &str, sub: &str) -> ZoneCache {
        ZoneCache {
            zone_id,
            zone_text: zone.into(),
            subzone_text: sub.into(),
            ..ZoneCache::default()
        }
    }

    /// The `0x494780` election.
    #[test]
    fn election_matches_the_byte_law() {
        let c = ZoneCache::default();
        assert_eq!(
            elect_zone_event(&c, &sig(12, "Elwynn Forest", "Northshire Valley", false)),
            Some("ZONE_CHANGED_NEW_AREA")
        );

        // Zone hop: NEW_AREA alone, though the texts changed too.
        let c = cache(Some(12), "Elwynn Forest", "");
        assert_eq!(
            elect_zone_event(&c, &sig(40, "Westfall", "The Jansen Stead", false)),
            Some("ZONE_CHANGED_NEW_AREA")
        );

        let c = cache(Some(12), "Elwynn Forest", "");
        assert_eq!(
            elect_zone_event(&c, &sig(12, "Elwynn Forest", "Goldshire", false)),
            Some("ZONE_CHANGED")
        );

        // Inn entry: the indoor override changed the zone text.
        let c = cache(Some(12), "Elwynn Forest", "Goldshire");
        assert_eq!(
            elect_zone_event(&c, &sig(12, "Lion's Pride Inn", "", true)),
            Some("ZONE_CHANGED_INDOORS")
        );

        let c = cache(Some(12), "Lion's Pride Inn", "");
        assert_eq!(
            elect_zone_event(&c, &sig(12, "Elwynn Forest", "Goldshire", false)),
            Some("ZONE_CHANGED")
        );

        let c = cache(Some(12), "Elwynn Forest", "Goldshire");
        assert_eq!(
            elect_zone_event(&c, &sig(12, "Elwynn Forest", "Goldshire", false)),
            None
        );
    }

    fn wmo_row(id: u32, area_table_id: u32, name: &str) -> WmoArea {
        WmoArea {
            id,
            sound_provider: [0; 2],
            ambience: 0,
            zone_music: 0,
            intro_sound: 0,
            area_table_id,
            name: name.to_string(),
        }
    }

    /// `0x67e670`'s indoor arm, the store of `[0x868608]`/`[0x86860c]` included: the whole-WMO row
    /// overrides the zone slot only when its name differs from the subzone, an unnamed one resolves
    /// through its `AreaTableID` and then through the leaf's name, the hit group's own row refills
    /// the subzone, and the same nonzero room twice is the client's dedup skip.
    #[test]
    fn the_indoor_arm_renames_the_zone_slots_and_dedups() {
        let areas = AreaTableCatalog::from_rows(vec![(
            351,
            AreaTableRow {
                name: "The Stockade".into(),
                ..row(0, 0)
            },
        )]);
        let mut c = ZoneCache::default();
        let resolve =
            |cache: &mut ZoneCache,
             leaf: u32,
             zone: u32,
             sub: &str,
             indoor: bool,
             rows: Option<(u32, u32, Option<WmoArea>, Option<WmoArea>)>| {
                zone_signal(
                    cache,
                    &areas,
                    leaf,
                    zone,
                    "Elwynn Forest",
                    sub,
                    indoor,
                    rows,
                )
            };

        // Outdoors: the leaf's own pair, and no room key.
        let s = resolve(&mut c, 45, 12, "Goldshire", false, None).expect("outdoors resolves");
        assert_eq!(
            (s.zone_text.as_str(), s.subzone_text.as_str(), s.wmo_group),
            ("Elwynn Forest", "Goldshire", 0)
        );

        // The abbey: its `-1` row names the zone, the hit group's row the subzone.
        let abbey = || {
            Some((
                59,
                1934,
                Some(wmo_row(1, 0, "Main Hall")),
                Some(wmo_row(2, 0, "Northshire Abbey")),
            ))
        };
        let s =
            resolve(&mut c, 45, 12, "Northshire Valley", true, abbey()).expect("a room resolves");
        assert_eq!(
            (s.zone_text.as_str(), s.subzone_text.as_str(), s.wmo_group),
            ("Northshire Abbey", "Main Hall", 1934)
        );
        // The updater lands: the caller stores what the next compare reads.
        c.indoor = s.indoor;
        c.wmo_group = s.wmo_group;
        assert_eq!(c.wmo_id, 59);

        // The same room again: the dedup abandons the resolve.
        assert!(resolve(&mut c, 45, 12, "Northshire Valley", true, abbey()).is_none());
        // Another group of the same building is a new room; a zero group id never dedups.
        let other = Some((59, 1935, None, Some(wmo_row(2, 0, "Northshire Abbey"))));
        assert!(resolve(&mut c, 45, 12, "Northshire Valley", true, other).is_some());
        let no_key = Some((59, 0, None, Some(wmo_row(2, 0, "Northshire Abbey"))));
        assert!(resolve(&mut c, 45, 12, "Northshire Valley", true, no_key).is_some());

        // An unnamed `-1` row names through its `AreaTableID`, then through the leaf.
        let by_area = Some((7, 9, None, Some(wmo_row(3, 351, ""))));
        let s = resolve(&mut c, 45, 12, "Goldshire", true, by_area).expect("a row resolves");
        assert_eq!(s.zone_text, "The Stockade");
        let by_leaf = Some((7, 9, None, Some(wmo_row(3, 0, ""))));
        let s = resolve(&mut c, 45, 12, "Goldshire", true, by_leaf).expect("a row resolves");
        assert_eq!(s.zone_text, "Goldshire");
        // A missing `-1` row overrides nothing; the group row still fills the subzone.
        let group_only = Some((7, 9, Some(wmo_row(4, 0, "The Guard House")), None));
        let s = resolve(&mut c, 45, 12, "Goldshire", true, group_only).expect("a row resolves");
        assert_eq!(
            (s.zone_text.as_str(), s.subzone_text.as_str()),
            ("Elwynn Forest", "The Guard House")
        );
        // The whole-WMO name equal to the subzone is not an override.
        let same = Some((7, 9, None, Some(wmo_row(5, 0, "Goldshire"))));
        let s = resolve(&mut c, 45, 12, "Goldshire", true, same).expect("a row resolves");
        assert_eq!(
            (s.zone_text.as_str(), s.subzone_text.as_str()),
            ("Elwynn Forest", "Goldshire")
        );
    }

    fn row(flags: u32, faction_group_mask: u32) -> AreaTableRow {
        AreaTableRow {
            map_id: 0,
            zone_id: 0,
            explore_flag: 0,
            flags,
            faction_group_mask,
            exploration_level: 0,
            name: String::new(),
        }
    }

    /// An Alliance player's template: friend Alliance (2), enemy Horde (4).
    const ALLIANCE: Option<(u32, u32)> = Some((2, 4));

    /// The display gate (`0x48d5c2`/`0x48d5cc`): a PvE realm outside a capital gets no type; a
    /// capital's Flags `0x10` opens it there, and a PvP realm opens it everywhere.
    #[test]
    fn the_pvp_type_shows_on_a_pvp_realm_or_in_a_capital() {
        let elwynn = row(0x40, 2);
        let stormwind = row(0x138, 2);
        let orgrimmar = row(0x138, 4);
        let stranglethorn = row(0x40, 0);
        let pvp =
            |realm_pvp, zone: &AreaTableRow| zone_pvp_info(realm_pvp, zone, Some(zone), ALLIANCE).0;

        assert_eq!(pvp(false, &elwynn), None, "PvE realm, outside a capital");
        assert_eq!(
            pvp(false, &stranglethorn),
            None,
            "PvE realm, ownerless zone"
        );
        assert_eq!(
            pvp(false, &stormwind),
            Some("friendly"),
            "PvE realm, own capital"
        );
        assert_eq!(
            pvp(false, &orgrimmar),
            Some("hostile"),
            "PvE realm, enemy capital"
        );

        assert_eq!(pvp(true, &elwynn), Some("friendly"));
        assert_eq!(pvp(true, &stranglethorn), Some("contested"));
        assert_eq!(pvp(true, &orgrimmar), Some("hostile"));
    }

    /// An answered type always carries a faction string, `""` in an ownerless zone such as
    /// Stranglethorn Vale (`0x48d633`); no type, no string (`0x48d6b5`).
    #[test]
    fn an_answered_type_carries_an_empty_faction_name_not_nil() {
        assert_eq!(
            pvp_faction_text(Some(("contested", ""))),
            Some(String::new())
        );
        assert_eq!(
            pvp_faction_text(Some(("friendly", "Alliance"))),
            Some("Alliance".to_string())
        );
        assert_eq!(pvp_faction_text(None), None);
    }

    /// isArena is the leaf's `0x80`, read before any bail, so a closed gate keeps it.
    #[test]
    fn is_arena_survives_a_closed_gate() {
        let battle_ring = row(0xd0, 0);
        let stranglethorn = row(0x40, 0);
        assert_eq!(
            zone_pvp_info(false, &battle_ring, Some(&stranglethorn), ALLIANCE),
            (None, true)
        );
        assert_eq!(
            zone_pvp_info(true, &battle_ring, Some(&stranglethorn), ALLIANCE),
            (Some("contested"), true)
        );
        assert_eq!(
            zone_pvp_info(true, &battle_ring, Some(&stranglethorn), None),
            (None, true),
            "no faction template"
        );
    }

    /// A realm type with no row keeps what the last world entry stored.
    #[test]
    fn a_realm_type_with_no_row_keeps_the_last_latch() {
        assert!(!latched_realm_pvp(false, None));
        assert!(latched_realm_pvp(true, None));
        assert!(!latched_realm_pvp(true, Some(false)));
        assert!(latched_realm_pvp(false, Some(true)));
    }

    /// No zone row is a bail, not an ownerless zone.
    #[test]
    fn a_missing_zone_row_has_no_pvp_type() {
        assert_eq!(
            zone_pvp_info(true, &row(0, 0), None, ALLIANCE),
            (None, false)
        );
    }

    /// On the install's AreaTable the gate opens in exactly the six capitals for a PvE realm.
    #[test]
    fn the_six_capitals_are_the_zones_a_pve_realm_colours() {
        let data = benilla_formats::wow_data_or_skip!();
        let mut chain = benilla_formats::open_chain(&data).expect("chain");
        let cat = benilla_formats::load_area_table_catalog(&mut chain).expect("AreaTable");
        let open: Vec<u32> = (0..=u32::from(u16::MAX))
            .filter(|&id| {
                cat.get(id).is_some_and(|r| {
                    r.zone_id == 0 && zone_pvp_info(false, r, Some(r), ALLIANCE).0.is_some()
                })
            })
            .collect();
        assert_eq!(open, [1497, 1519, 1537, 1637, 1638, 1657]);
    }

    /// The `0x67e670` override skip (abbey) and fire (inn) branches on the install's data.
    #[test]
    fn indoor_naming_matches_the_byte_law_on_real_data() {
        let data = benilla_formats::wow_data_or_skip!();
        let mut chain = benilla_formats::open_chain(&data).expect("chain");
        let cat = benilla_formats::load_wmo_area_catalog(&mut chain).expect("WMOAreaTable");

        // Abbey (WMO 59, name-set 1): the default name equals the yard subzone, so no override.
        let default = cat.default_row(59, 1).expect("abbey default row");
        assert_eq!(default.name, "Northshire Abbey");
        let group = cat.group_row(59, 1, 1934).expect("abbey main hall row");
        assert_eq!(group.name, "Main Hall");
        assert_eq!(
            group.area_table_id, 24,
            "the leaf stays Northshire Abbey (24)"
        );
        // Rooms have distinct rows, so a room hop re-fires the dedup.
        let library = cat.group_row(59, 1, 1943).expect("library row");
        assert_ne!(group.id, library.id, "distinct rows exist per room");

        let unnamed = cat.group_row(59, 1, 1935).expect("unnamed room row");
        assert!(unnamed.name.is_empty());

        // Goldshire inn (WMO 53, name-set 2): only a whole-WMO row, named unlike the street, so
        // the override fires and the subzone stays nulled.
        let inn = cat.default_row(53, 2).expect("the inn's whole-WMO row");
        assert_eq!(inn.name, "Lion's Pride Inn");
        assert_eq!(inn.area_table_id, 0);
        assert!(
            cat.group_row(53, 2, 0).is_none_or(|g| g.name.is_empty()),
            "no named group rows — query B leaves the nulled subzone alone"
        );
    }
}
