//! The minimap's nearest-capital marker: which way the closest capital city lies, in the
//! client's own facing convention.
//!
//! 1.12 marks a capital in `AreaTable.dbc` by its flags alone: exactly the six city rows carry
//! `0x138` (the two continents' Alliance and Horde capitals), and each row has a
//! `WorldMapArea.dbc` rect — the world box the zone map's art covers, which `0x4a7360` projects a
//! player position through. The rect's centre is therefore the city's own position in its
//! continent's world space, so nothing here is a hand-tuned coordinate.
//!
//! WoW's world axes are +X north and +Y west (`player`'s WASD basis), so the bearing to a target
//! is `atan2(dy, dx)`: 0 due north, growing counterclockwise exactly as the client's `Orientation`
//! does, which is the angle the host's baked minimap arrow is bucketed by.

use benilla_formats::{AreaTableCatalog, Chain};

use crate::{net, BnWorld};

/// `AreaTable.dbc` flags of a capital city row: the six in 1.12 are Undercity, Stormwind,
/// Ironforge, Orgrimmar, Thunder Bluff and Darnassus.
const CAPITAL_FLAGS: u32 = 0x138;
/// The outdoor continents, `Map.dbc` ids 0 Eastern Kingdoms and 1 Kalimdor. A body on an
/// instance map has no capital on its map, which is why the marker hides indoors.
const OUTDOOR_MAPS: [u32; 2] = [0, 1];

/// One capital: its continent, its `AreaTable` id (the zone the player is in when he is there) and
/// its world centre.
struct Capital {
    map_id: u32,
    area_id: u32,
    x: f32,
    y: f32,
}

/// The two DBCs, read once per session.
pub(crate) struct Capitals {
    areas: AreaTableCatalog,
    rows: Vec<Capital>,
}

impl Capitals {
    pub(crate) fn load(chain: &mut Chain) -> Option<Self> {
        let areas = benilla_formats::load_area_table_catalog(chain).ok()?;
        let wma = benilla_formats::load_world_map_area_catalog(chain).ok()?;
        let rows: Vec<Capital> = wma
            .iter()
            .filter(|(_, a)| a.area_id != 0)
            .filter(|(_, a)| {
                areas
                    .get(a.area_id)
                    .is_some_and(|r| r.flags == CAPITAL_FLAGS)
            })
            .map(|(_, a)| Capital {
                map_id: a.map_id,
                area_id: a.area_id,
                // `WorldMapArea`'s top/bottom bound world X and its left/right world Y, with the
                // larger value first (the same reading `world_map`'s `zone_rect` uses).
                x: (a.loc_top + a.loc_bottom) * 0.5,
                y: (a.loc_left + a.loc_right) * 0.5,
            })
            .collect();
        if rows.is_empty() {
            return None;
        }
        Some(Self { areas, rows })
    }

    /// The top-level zone the net player stands in, and the continent owning it.
    fn player_zone(&self) -> Option<(u32, u32)> {
        let area = crate::audio::player_area()?;
        let zone = self.areas.top_zone(area)?;
        let map_id = self.areas.get(zone)?.map_id;
        Some((zone, map_id))
    }

    /// `(bearing rad, yards)` to the nearest capital on the player's continent, or `None` while he
    /// is off the two continents (an instance, a battleground) or already in the city the marker
    /// would point at.
    fn nearest(&self) -> Option<(f32, f32)> {
        let (zone, map_id) = self.player_zone()?;
        if !OUTDOOR_MAPS.contains(&map_id) {
            return None;
        }
        let p = net::ui_player()?;
        let squared = |c: &Capital| {
            let (dx, dy) = (c.x - p.pos[0], c.y - p.pos[1]);
            dx * dx + dy * dy
        };
        let Some(best) = self
            .rows
            .iter()
            .filter(|c| c.map_id == map_id && c.area_id != zone)
            .min_by(|a, b| {
                squared(a)
                    .partial_cmp(&squared(b))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
        else {
            return None;
        };
        let (dx, dy) = (best.x - p.pos[0], best.y - p.pos[1]);
        Some((dy.atan2(dx), (dx * dx + dy * dy).sqrt()))
    }
}

/// The nearest capital's bearing and distance: `out = [facing rad, yards]`, in the client's
/// facing convention (`0` north, counterclockwise). Returns 1 with a marker to draw, 0 when there
/// is none (no body, an instance map, or the player is already in the city).
#[no_mangle]
pub extern "C" fn bn_minimap_capital(world: *mut BnWorld, out: *mut f32) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_UI);
    if world.is_null() || out.is_null() {
        return 0;
    }
    let w = unsafe { &mut *world };
    if !w.ensure_capitals() {
        return 0;
    }
    let Some((dir, dist)) = w.capitals.as_ref().and_then(|c| c.nearest()) else {
        return 0;
    };
    unsafe {
        *out.add(0) = dir;
        *out.add(1) = dist;
    }
    1
}
