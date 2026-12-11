//! The nameplates: `CGNamePlateFrame`'s health-bar plate hung over a unit, ported across the FFI
//! boundary from `crates/benilla-app/src/vplates.rs`. The dll owns the world side — gate, anchor,
//! projection, seat — and hands the result to the widget layer as [`PlateState`]s, so the stock
//! `NAMEPLATES_ON` verbs drive real `CGNamePlateFrame` widgets in the VM and the host paints them
//! out of the dump it already pulls. The host adds nothing.
//!
//! - Toggles: the `[0xc4da34]` bitmask, bit `0x1` enemy and bit `0x8` friendly, both off at boot and
//!   written only by the four plate verbs, folded in [`fold_bits`].
//! - Gate: never our own unit, never a `NOT_SELECTABLE` one, never a ghost; health above 0; 20 yd;
//!   the `0x200` created-by rule; enemy or friendly by the category test below.
//! - Name leg: `0x6070a0`'s target test — the current target shows its name whatever the two
//!   switches say, on a name-only frame when its side carries no plates. The mask's other legs
//!   (`UnitNameOwn`, `UnitNamePlayer`, `UnitNameNPC`) are not ported, so an untargeted unit names
//!   nothing.
//! - Anchor: the overhead head point (`0x608640`) plus 2/3 yd (`[0x80abfc]`), projected through the
//!   same cone the host renders, the plate's top centre on it (`0x509ec0`), sized in gx units of the
//!   screen diagonal (`0x41ad10`), outside `UIParent`'s scale.
//! - Seat: squared distance from gx (0.4, 0.3) (`0x608870`), then [`crate::smart_rect`] off the
//!   plates already claimed.
//!
//! Three gaps, all from machinery the dll does not carry, each a rung that only bites outside a
//! first zone:
//! - [`is_enemy`] reduces `CanAttack` (`0x606980`) to the victim's flag refusals and the
//!   `FactionTemplate.dbc` comparator (`0x606640`) that [`crate::selection_ring`] already answers
//!   the ring colour with, because the dll holds no reputation standings and no at-war walk. The
//!   attacker's side of the cross-flag test (`0x606a05`-`0x606a8a`) is not run because it keys on
//!   whether the victim has a controlling owner, which the dll does not resolve.
//! - The anchor is the authored PlayerName attachment at the rest pose, not the posed one the
//!   reference reads (`0x608640`): no dll export answers another model's bone pose, so a unit whose
//!   animation lifts or drops its head hangs its plate at the bind height.
//! - [`held_bucket`] seats on the UI root's rect, which the host letterboxes inside the window; the
//!   reference's `WorldFrame` is the whole window.
//!
//! Two deviations of the name leg, both from riding the plate pool: the name-only frame is one of
//! the `WorldFrame` children an addon walks, and it seats through the plate bucket, where the
//! reference's name descriptor hangs fixed on the anchor.

use std::cell::{Cell, RefCell};

use benilla_formats::{FactionCatalog, Reaction};
use benilla_protocol::messages::ObjectFields;
use benilla_ui::script::{
    unit_is_grey, PlateGeometry, PlateState, UiScript, PLATE_BIT_ENEMY, PLATE_BIT_FRIEND,
};
use glam::Vec2;

use crate::creature::{catalog, m2_path};
use crate::net;
use crate::selection_ring::{factions, own_template, template_of};
use crate::smart_rect::{Seat, SmartBucket};
use crate::ui_font;
use crate::BnWorld;

/// The plate frame in gx units (`[0x87d9cc]`, `[0x87d9d0]`); child offsets from `0x7cb250` and
/// `0x7cb6d0`.
const PLATE_W: f32 = 0.1;
const PLATE_H: f32 = 0.025;
/// The health bar: BOTTOMLEFT at the plate's BOTTOMLEFT plus the offset.
const BAR_OFF_X: f32 = 0.0031;
const BAR_OFF_Y: f32 = 0.003125;
const BAR_W: f32 = 0.0804;
const BAR_H: f32 = 0.007025;
/// The name's BOTTOM sits at the plate CENTER; the level's CENTER at plate BOTTOMRIGHT plus
/// (-0.0092, +0.0071); the skull overlays the level. Deviation: `LEVEL_H` is 0.0086, one em under
/// the reference's 0.009, because the level number read too large.
const NAME_H: f32 = 0.01;
const LEVEL_H: f32 = 0.0086;
const LEVEL_OFF_X: f32 = 0.0092;
const LEVEL_OFF_Y: f32 = 0.0071;
const SKULL_SIZE: f32 = 0.01;
/// The raid-target icon (`0x7cb250`): its RIGHT on the border's LEFT, hanging off the plate's left
/// edge.
const RAID_ICON_SIZE: f32 = 0.02;
/// `[0x80abfc]`.
const PLATE_LIFT: f32 = 2.0 / 3.0;

thread_local! {
    /// The host paints every overhead name as its own world-space card, so the stock
    /// `WorldFrame` plate/name widgets retire (the WotLK DLL's `bn_host_nameplates`).
    static HOST_PAINTS: Cell<bool> = const { Cell::new(false) };
}

/// FFI: 1 = the host draws the overhead names; the stock plates retire.
#[no_mangle]
pub extern "C" fn bn_host_nameplates(on: u32) {
    HOST_PAINTS.with(|c| c.set(on != 0));
}

/// How many plates the last `drive` seated. The host polls this to pick its repaint cadence:
/// the plates are unnamed rows the dump's animation fingerprint deliberately ignores.
static LIVE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The guids the last `drive` gave a 2D plate, one per line, so the host's 3D name pass can skip
/// a unit whose name and health bar the plate already carries.
static PLATE_GUIDS: std::sync::Mutex<Vec<u64>> = std::sync::Mutex::new(Vec::new());

#[no_mangle]
pub extern "C" fn bn_nameplate_guids(buf: *mut u8, cap: u32) -> u32 {
    if buf.is_null() || cap == 0 {
        return 0;
    }
    let guids = PLATE_GUIDS.lock().unwrap_or_else(|e| e.into_inner());
    let mut text = String::new();
    for guid in guids.iter() {
        text.push_str(&format!("{guid}\n"));
    }
    let out = text.as_bytes();
    let n = out.len().min(cap as usize - 1);
    unsafe {
        std::ptr::copy_nonoverlapping(out.as_ptr(), buf, n);
        *buf.add(n) = 0;
    }
    n as u32
}

#[no_mangle]
pub extern "C" fn bn_nameplate_count() -> u32 {
    LIVE.load(std::sync::atomic::Ordering::Relaxed)
}
/// 20 yd, hardcoded in the reference.
const MAX_DIST_SQ: f32 = 20.0 * 20.0;
/// Deviation: the reference dims non-target plates to `0x7F`; raised because that fades them too
/// far to read.
const DIM_ALPHA: f32 = 178.0 / 255.0;
/// `0x608640`'s fallback multiplier (`[0x80c5d0]`): a unit whose model names no PlayerName
/// attachment anchors overhead content at `feet + scale × bbox_z × 1.25`.
const OVERHEAD_FALLBACK_FACTOR: f32 = 1.25;
/// The cone the screen is drawn in: benilla-world's `view::CAM_FOVY` (45° vertical), which the
/// host stamps its own camera from every frame, so a plate lands on the body it names.
const CAM_FOVY: f32 = std::f32::consts::FRAC_PI_4;

/// The bar-fill palette, the dwords at `0xcf60d0`/`e8`/`c8`/`dc`, in sRGB.
const PLATE_HOSTILE: [f32; 3] = [1.0, 0.0, 0.0];
const PLATE_NEUTRAL: [f32; 3] = [1.0, 1.0, 0.0];
const PLATE_FRIENDLY: [f32; 3] = [0.0, 1.0, 0.0];
const PLATE_PLAYER: [f32; 3] = [0.0, 0.0, 1.0];

/// `0x7cbaa0`'s test order: reaction 1 or less red, else a player blue, else 4 or more green,
/// else (2 and 3) yellow.
fn plate_tint(rank: u8, is_player: bool) -> [f32; 3] {
    if rank <= 1 {
        PLATE_HOSTILE
    } else if is_player {
        PLATE_PLAYER
    } else if rank >= 4 {
        PLATE_FRIENDLY
    } else {
        PLATE_NEUTRAL
    }
}

/// The level con palette, `0x7cbd50`'s dwords, not FrameXML's `QuestDifficultyColor`.
const CON_RED: [f32; 3] = [1.0, 25.0 / 255.0, 25.0 / 255.0];
const CON_ORANGE: [f32; 3] = [1.0, 127.0 / 255.0, 63.0 / 255.0];
const CON_YELLOW: [f32; 3] = [1.0, 1.0, 0.0];
const CON_GREEN: [f32; 3] = [63.0 / 255.0, 178.0 / 255.0, 63.0 / 255.0];
const CON_GRAY: [f32; 3] = [127.0 / 255.0, 127.0 / 255.0, 127.0 / 255.0];

/// The con colour (`0x7cbd50`): +5 or more red, +3/+4 orange, -2..+2 yellow, then green until the
/// shared grey test says gray.
fn con_color(pl_level: u32, unit_level: u32) -> [f32; 3] {
    let diff = i64::from(unit_level) - i64::from(pl_level);
    if diff >= 5 {
        CON_RED
    } else if diff >= 3 {
        CON_ORANGE
    } else if diff >= -2 {
        CON_YELLOW
    } else if !unit_is_grey(pl_level, unit_level) {
        CON_GREEN
    } else {
        CON_GRAY
    }
}

/// Deviation: the reference's plates grow with the diagonal without limit (`0x7705b0`), which reads
/// too big and soft; past this diagonal, where the frame is the border art's native 128x32 px, the
/// basis grows at [`PLATE_GROWTH_DAMP`] of that rate.
const PLATE_DIAG_KNEE: f32 = 1280.0;
/// 0 pins the native size, 1 is the reference's rate.
const PLATE_GROWTH_DAMP: f32 = 0.5;

/// One gx unit in pixels: the screen diagonal (`0x41ad10`), never uiScale, damped past
/// [`PLATE_DIAG_KNEE`].
fn plate_basis(viewport: Vec2) -> f32 {
    let d = viewport.length();
    if d <= PLATE_DIAG_KNEE {
        d
    } else {
        PLATE_DIAG_KNEE + (d - PLATE_DIAG_KNEE) * PLATE_GROWTH_DAMP
    }
}

/// gx units to pixels for frame geometry; text takes [`text_px`].
fn gx_px(v: f32, basis: f32) -> f32 {
    (v * basis).round()
}

/// A plate FontString height to its em, `min(32, round(h * basis))`: the reference's `0x44d040` and
/// `0x5ca030` net `h` times the diagonal, capped at the 32 px atlas cell.
fn text_px(h: f32, basis: f32) -> f32 {
    (h * basis).round().min(32.0)
}

/// The two script bits of `[0xc4da34]`, both off at boot. The verbs clear the word at every world
/// entry (`0x60394b`), which is where the host's own reset lands.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
struct PlateMode {
    enemies: bool,
    friends: bool,
}

impl PlateMode {
    fn bits(self) -> u8 {
        let bit = |on: bool, b: u8| if on { b } else { 0 };
        bit(self.enemies, PLATE_BIT_ENEMY) | bit(self.friends, PLATE_BIT_FRIEND)
    }

    fn from_bits(bits: u8) -> Self {
        Self {
            enemies: bits & PLATE_BIT_ENEMY != 0,
            friends: bits & PLATE_BIT_FRIEND != 0,
        }
    }
}

thread_local! {
    static MODE: Cell<u8> = const { Cell::new(0) };
    /// The UI root's size in root units, off the host's `bn_ui_set_screen_size`.
    static ROOT_UNITS: Cell<[f32; 2]> = const { Cell::new([0.0; 2]) };
    /// The camera's backbuffer in device pixels, off the host's `bn_ui_set_viewport`.
    static SCREEN_PX: Cell<[f32; 2]> = const { Cell::new([0.0; 2]) };
    /// The plate seat bucket, rebuilt every frame; the app's combat text owns the other one.
    static BUCKET: RefCell<SmartBucket> = RefCell::new(SmartBucket::default());
    /// The last overhead height answered per display id and mount state, in WoW yards above the
    /// feet.
    static OVERHEAD: RefCell<std::collections::HashMap<(u32, bool), f32>> =
        RefCell::new(std::collections::HashMap::new());
}

/// Fold the VM's plate verb writes into `[0xc4da34]`, in the order it made them.
fn fold_bits(script: &mut UiScript) -> PlateMode {
    let writes = script.take_nameplate_bit_writes();
    if writes.is_empty() {
        return PlateMode::from_bits(MODE.with(|m| m.get()));
    }
    let now = PlateMode::from_bits(writes.apply(MODE.with(|m| m.get())));
    MODE.with(|m| m.set(now.bits()));
    now
}

/// The engine clears `[0xc4da34]` at every world entry (`0x60394b`, `0x603952`) and a fresh VM holds
/// no plate, so a new load starts with both toggles off.
pub(crate) fn clear_bits() {
    MODE.with(|m| m.set(0));
}

/// The UI root's rect in root units; the host reports it every frame before the tick.
pub(crate) fn set_root_units(w: f32, h: f32) {
    ROOT_UNITS.with(|r| r.set([w, h]));
}

/// The camera's backbuffer in device pixels, so a world point projects where the host draws it.
pub(crate) fn set_screen_px(w: f32, h: f32) {
    SCREEN_PX.with(|s| s.set([w, h]));
}

/// The screen and where the UI root sits inside it, all in device pixels. `None` before the host
/// reports both.
struct SeatScreen {
    /// The backbuffer, the cone's own frame.
    screen: Vec2,
    /// The root's rect inside it: its size and its top-left corner.
    root: Vec2,
    off: Vec2,
    seam: f32,
}

fn seat_screen() -> Option<SeatScreen> {
    let [sw, sh] = SCREEN_PX.with(|s| s.get());
    let [rw, rh] = ROOT_UNITS.with(|r| r.get());
    let seam = ui_font::seam();
    if sw <= 0.0 || sh <= 0.0 || rw <= 0.0 || rh <= 0.0 || seam <= 0.0 {
        return None;
    }
    let root = Vec2::new(rw * seam, rh * seam);
    let raw = (Vec2::new(sw, sh) - root) * 0.5;
    Some(SeatScreen {
        screen: Vec2::new(sw, sh),
        root,
        // The host centres the root, so a window narrower than the root's aspect leaves the bars.
        off: Vec2::new(raw.x.max(0.0), raw.y.max(0.0)),
        seam,
    })
}

/// A world point (WoW yards, z up) to the backbuffer's device pixels, y down from the top: the
/// orbit's screen frame (`fwd`, `right = fwd × world_up`, `up = right × fwd`) and the cone's focal
/// length. `None` behind the camera or looking straight along the vertical, where the frame
/// degenerates.
fn project(eye: [f32; 3], fwd: [f32; 3], point: [f32; 3], screen: Vec2) -> Option<Vec2> {
    let [fx, fy, fz] = fwd;
    let rl = (fx * fx + fy * fy).sqrt();
    if rl < 1.0e-6 {
        return None;
    }
    let (rx, ry) = (fy / rl, -fx / rl);
    let d = [point[0] - eye[0], point[1] - eye[1], point[2] - eye[2]];
    let depth = d[0] * fx + d[1] * fy + d[2] * fz;
    if depth <= 0.0 {
        return None;
    }
    let x = d[0] * rx + d[1] * ry;
    let y = d[0] * (ry * fz) + d[1] * (-rx * fz) + d[2] * (rx * fy - ry * fx);
    let k = (screen.y * 0.5) / (CAM_FOVY * 0.5).tan();
    Some(Vec2::new(
        screen.x * 0.5 + x * k / depth,
        screen.y * 0.5 - y * k / depth,
    ))
}

/// The overhead attachment (`PlayerName`), where the name, combat text and quest marker hang.
const ATTACH_OVERHEAD: u16 = 18;
/// The mounted one (`PlayerNameMounted`, id 29), authored on the RIDER's own body model and
/// preferred while a mount is attached (`0x6074c0`, `0x608640`).
const ATTACH_OVERHEAD_MOUNTED: u16 = 29;

/// The height above its feet a unit's overhead content hangs (`0x608640`): the body model's
/// PlayerName attachment — 29 while mounted, else 18 — whose raw model-space Z is the point,
/// because the rest pose is identity and the pivot chain telescopes. Only a model naming neither
/// takes `[0x80c5d0]`'s box fallback, `bbox_z × 1.25`. The unit's wire scale multiplies at the
/// call site, as the app's entity transform does; the display id's DBC scale sizes the geometry,
/// which neither the app's anchor nor this one applies.
fn overhead_from_model(bytes: &[u8], mounted: bool) -> f32 {
    let slots: &[u16] = if mounted {
        &[ATTACH_OVERHEAD_MOUNTED, ATTACH_OVERHEAD]
    } else {
        &[ATTACH_OVERHEAD]
    };
    let authored = benilla_formats::parse_m2_attachments(bytes)
        .ok()
        .and_then(|list| {
            slots.iter().find_map(|slot| {
                list.iter()
                    .find(|a| a.id == *slot)
                    .map(|a| a.position[2].max(0.0))
            })
        });
    authored.unwrap_or_else(|| {
        benilla_formats::parse_m2_bounds(bytes)
            .map_or(0.0, |b| (b.bbox_max[2] - b.bbox_min[2]).max(0.0))
            * OVERHEAD_FALLBACK_FACTOR
    })
}

/// The same answer cached per model and mount state, since it needs an M2 read. A unit with no
/// loadable model anchors at its feet, as the client does.
fn overhead_height(world: &mut BnWorld, display_id: u32, mounted: bool) -> f32 {
    let key = (display_id, mounted);
    if let Some(h) = OVERHEAD.with(|o| o.borrow().get(&key).copied()) {
        return h;
    }
    let height = catalog(world)
        .as_ref()
        .and_then(|c| c.model(display_id))
        .and_then(|model| {
            crate::doodad_rig::model_bytes(world, &m2_path(&model.model_path))
                .map(|bytes| overhead_from_model(bytes.as_ref(), mounted))
        })
        .unwrap_or(0.0);
    OVERHEAD.with(|o| {
        o.borrow_mut().insert(key, height);
    });
    height
}

/// The victim's `UNIT_FIELD_FLAGS` that each refuse an attack (`0x6069b7`-`0x6069ff`): bits 1, 7,
/// 16, 20 and 25. A server-spawned event unit carries bit 7, which is why it rides no plate.
const CANNOT_BE_ATTACKED: u32 = 0x2 | 0x80 | 0x1_0000 | 0x10_0000 | 0x200_0000;
/// The cross-flag immunity (`0x606a05`-`0x606a8a`): a victim's 0x100 refuses a controlled attacker,
/// which is always the case for the local player. The mirror 0x200 keys on an uncontrolled one.
const IMMUNE_TO_CONTROLLED: u32 = 0x100;

/// `BN_PLATE_LOG=1` traces every plate candidate's flags and side to the `BENILLA_MEMLOG` sink,
/// which is how a unit that should not carry a plate gets named. Read once, so the drive loop
/// does not touch the environment per frame.
fn plate_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("BN_PLATE_LOG").is_ok())
}

/// `CanAttack` from the player (`0x606980`). The flag refusals run before any reaction is asked;
/// the mixed player-unit arm (`0x606b7f`) then attacks anything not Friendly, so a neutral unit is
/// on the enemy side of the plates. See the module header for what the reaction leg drops.
fn is_enemy(factions: Option<&FactionCatalog>, target: &ObjectFields, own: &ObjectFields) -> bool {
    // The victim's side of the cross test, which is the only one that can refuse here: the local
    // player is controlled (`UNIT_FIELD_FLAGS` bit 3), so its 0x100 bites and its 0x200 does not.
    // A's own pair is not tested — it needs B's controlling owner, which the dll does not resolve.
    if target.unit_flags() & (CANNOT_BE_ATTACKED | IMMUNE_TO_CONTROLLED) != 0 {
        return false;
    }
    let (Some(t), Some(p)) = (template_of(factions, target), own_template(factions, own)) else {
        return false;
    };
    p.reaction_toward(&t) != Reaction::Friendly
}

/// The plate's category, `0x60f70b`-`0x60f72d`: not attackable from us is the friendly side, and a
/// player subject must also stand with us — which the template comparator alone answers the same
/// way.
fn plate_is_friendly(
    factions: Option<&FactionCatalog>,
    target: &ObjectFields,
    own: &ObjectFields,
) -> bool {
    !is_enemy(factions, target, own)
}

/// The bar colour's rank, `0x606530` by standing: the unit's own reaction toward us, Neutral where
/// either side has no template row.
fn plate_rank(factions: Option<&FactionCatalog>, target: &ObjectFields, own: &ObjectFields) -> u8 {
    template_of(factions, target)
        .zip(own_template(factions, own))
        .map_or(Reaction::Neutral, |(t, p)| t.reaction_toward(&p)) as u8
}

/// The overhead name's colour for `guid`, the reference's name-only target tint (`0x7cbaa0`):
/// the reaction rank (hostile red, neutral yellow, friendly green), a player blue. The host's
/// 3D name card uses it in place of the stock 2D name the 1.12 UI draws. 0 = unknown unit.
pub(crate) fn name_colour(world: *mut BnWorld, guid: u64, out: *mut f32) -> u32 {
    if world.is_null() || out.is_null() {
        return 0;
    }
    // SAFETY: the caller hands over the handle it holds on this thread.
    let world = unsafe { &mut *world };
    let Some(own) = net::ui_self_fields() else {
        return 0;
    };
    let Some(unit) = net::ui_unit(guid) else {
        return 0;
    };
    if unit.kind != 3 && unit.kind != 4 {
        return 0;
    }
    let cats = factions(world);
    let tint = plate_tint(
        plate_rank(cats.as_deref(), &unit.fields, &own),
        unit.kind == 4,
    );
    unsafe {
        *out.add(0) = tint[0];
        *out.add(1) = tint[1];
        *out.add(2) = tint[2];
    }
    1
}

/// FFI: the overhead name colour the host's 3D card paints (see [`name_colour`]).
#[no_mangle]
pub extern "C" fn bn_net_unit_reaction(world: *mut BnWorld, guid: u64, out: *mut f32) -> u32 {
    name_colour(world, guid, out)
}

/// One unit that cleared its lane's gate, in the order the seat needs it.
struct Cand {
    /// Squared distance from the seat sort point (`0x608870`), which orders the seating.
    sort: f32,
    /// The anchor, projected into the root's device pixels, y down from its top-left.
    screen: Vec2,
    /// `0x606530`'s standing, for the bar tint, the con colour and the name colour.
    rank: u8,
    is_player: bool,
    key: u64,
    fields: ObjectFields,
    /// The target's overhead name, not a plate: `0x6070a0`'s target leg, whose gate is the
    /// selectable slot alone.
    name_only: bool,
}

/// Every UI tick: gate the units, seat each plate, and hand the result to the widget layer.
pub(crate) fn drive(world: *mut BnWorld, script: &mut UiScript) {
    // The host owns the overhead names (its 3D cards): retire the stock plate/name widgets. The
    // 2D plates stay live otherwise, and `bn_nameplate_guids` lets the host skip its 3D card on
    // a unit whose name and health bar the plate already carries.
    if HOST_PAINTS.with(|c| c.get()) {
        script.retire_nameplates();
        LIVE.store(0, std::sync::atomic::Ordering::Relaxed);
        return;
    }
    // SAFETY: the caller hands over the handle it holds on this thread, and the game thread owns
    // both the VM and the world it reads.
    let Some(world) = (!world.is_null()).then(|| unsafe { &mut *world }) else {
        script.retire_nameplates();
        return;
    };
    // Both switches off admits nobody to `0x60f600`'s category test, so no plate is built; the pass
    // still runs, because the target's name (`0x6070a0`) does not depend on them.
    let (Some(cam), Some(self_guid), Some(own)) = (
        world.player.as_ref().map(|p| p.camera()),
        (net::ui_self_guid() != 0).then_some(net::ui_self_guid()),
        net::ui_self_fields(),
    ) else {
        script.retire_nameplates();
        return;
    };
    // `Player::camera` answers the orbit's eye and the point it looks at; the cone needs the
    // direction between them, which is what the host's camera rotation is made of.
    let eye = cam.0;
    let look = [
        cam.1[0] - cam.0[0],
        cam.1[1] - cam.0[1],
        cam.1[2] - cam.0[2],
    ];
    let ll = (look[0] * look[0] + look[1] * look[1] + look[2] * look[2]).sqrt();
    let fwd = if ll > 1.0e-6 {
        [look[0] / ll, look[1] / ll, look[2] / ll]
    } else {
        [1.0, 0.0, 0.0]
    };
    let player = (eye, fwd);
    let Some(view) = seat_screen() else {
        script.retire_nameplates();
        return;
    };
    let basis = plate_basis(view.root);
    let gx = |v: f32| gx_px(v, basis);
    let (pw, ph) = (gx(PLATE_W), gx(PLATE_H));
    let my_level = own.unit_level().unwrap_or(1);
    let selection = net::ui_selection();
    let hovered_key = script.hovered_nameplate();
    let clicked = script.take_nameplate_clicks();
    let cats = factions(world);
    let names = net::ui_names();

    // The body's position, for the 20 yd gate: the mover's own feet, which is what the camera and
    // the host draw. `ui_unit_pose` is the wire snapshot, and it lags the local body by the whole
    // distance walked.
    let Some(self_pos) = crate::player::ui_pos(world as *mut BnWorld)
        .or_else(|| net::ui_unit_pose(self_guid))
        .or_else(|| net::ui_unit(self_guid).map(|u| u.pos))
    else {
        script.retire_nameplates();
        return;
    };

    // Plates seat in squared-distance order from the gx point (0.4, 0.3), Y mirrored from the
    // reference's Y-up space (`0x608870`, `0x6089a0`, walked by `0x608ce0`). The undamped diagonal:
    // this is position, not size.
    let sort_pt = Vec2::new(
        0.4 * view.root.length(),
        view.root.y - 0.3 * view.root.length(),
    );
    let mut cands: Vec<Cand> = Vec::new();
    for guid in net::ui_unit_guids() {
        if guid == self_guid {
            continue;
        }
        let Some(unit) = net::ui_unit(guid) else {
            continue;
        };
        // Only a unit and a player: an item, container or game object has no plate.
        if unit.kind != 3 && unit.kind != 4 {
            continue;
        }
        let f = &unit.fields;
        // `NOT_SELECTABLE` (flags bit 25) gets neither, and it is the first test of both lanes
        // (`0x60f622`, `0x6070a0`).
        if f.unit_flags() & (1 << 25) != 0 {
            continue;
        }
        // Only the hostile side carries a 2D plate: the plate is the health bar, and the friendly
        // side reads its names through the host's 3D overhead text. "Hostile side" is `is_enemy` —
        // the reference's CanAttack, flag refusals included, so a unit the player cannot attack
        // rides no bar. Neutral is attackable, so it keeps its plate; a missing FactionTemplate
        // row cannot be told from a friendly one, so it drops the bar rather than hang a friendly
        // one on an enemy.
        let entry = f
            .raw_fields()
            .find(|(i, _)| *i == 3)
            .map(|(_, v)| v)
            .unwrap_or(0);
        let enemy = is_enemy(cats.as_deref(), f, &own);
        if plate_log() {
            let tmpl = net::ui_creature(entry);
            crate::mem_count::log(&format!(
                "plate: guid={guid} kind={} entry={entry} ctype={} name={} flags=0x{:x} \
                 own=0x{:x} enemy={enemy}\n",
                unit.kind,
                tmpl.as_ref().map(|t| t.creature_type).unwrap_or(0),
                tmpl.map(|t| t.name).unwrap_or_default(),
                f.unit_flags(),
                own.unit_flags(),
            ));
        }
        // The category CVars are not consulted: this client registers both at "0" and has no
        // working options panel, so gating on them removed every plate.
        if !enemy {
            continue;
        }
        // A critter (`CreatureType` 8: deer, rabbits) is not attackable, so no health bar rides it.
        if unit.kind == 3 && net::ui_creature(entry).is_some_and(|t| t.creature_type == 8) {
            continue;
        }
        // The friendly names ride the host's 3D cards, so no name-only plate exists here.
        let name_only = false;
        let feet = net::ui_unit_pose(guid).unwrap_or(unit.pos);
        {
            // `0x60f600`'s legs: health, ghost, the 20 yd range, the created-by rule and the
            // enemy-dead test.
            let dropped = f.unit_health().unwrap_or(0) == 0
                || f.unit_is_ghost_visual()
                || {
                    let d = [
                        feet[0] - self_pos[0],
                        feet[1] - self_pos[1],
                        feet[2] - self_pos[2],
                    ];
                    d[0] * d[0] + d[1] * d[1] + d[2] * d[2] > MAX_DIST_SQ
                }
                // A CREATEDBY owner, no SUMMONEDBY owner and flags bit 9 (`0x200`): no plate
                // (`0x60f70b`-`0x60f72d`); the bit's 1.12 name is unknown.
                || (f.unit_created_by().is_some_and(|g| g != 0)
                    && f.unit_summoned_by().is_none_or(|g| g == 0)
                    && f.unit_flags() & 0x200 != 0)
                // Only on the hostile side, a dead-looking unit has no plate (`0x60f733`).
                || f.unit_reads_dead();
            if dropped {
                continue;
            }
        }
        // Behind the camera or outside the root there is no plate: `0x60f600` destroys it before
        // the seat, never clamping it in from off-screen.
        // The anchor is the RIDER's own model, never the mount's: `0x6074c0` re-picks the
        // attachment to `PlayerNameMounted` on the body while a mount display is set. The plate
        // projects the name position plus 2/3 (`0x60f7f0`); the name itself is `0x608640` alone.
        let lift = overhead_height(
            world,
            f.unit_displayid().unwrap_or(0).max(0) as u32,
            f.unit_mount_display_id() != 0,
        ) * f.object_scale_x().unwrap_or(1.0).max(0.01)
            + if name_only { 0.0 } else { PLATE_LIFT };
        let Some(on_screen) = project(
            player.0,
            player.1,
            [feet[0], feet[1], feet[2] + lift],
            view.screen,
        ) else {
            continue;
        };
        // Into the root's own pixel frame, which is where the plate is painted and seated.
        let screen = on_screen - view.off;
        if !(0.0..=view.root.x).contains(&screen.x) || !(0.0..=view.root.y).contains(&screen.y) {
            continue;
        }
        cands.push(Cand {
            sort: screen.distance_squared(sort_pt),
            screen,
            rank: plate_rank(cats.as_deref(), f, &own),
            is_player: unit.kind == 4,
            key: guid,
            fields: f.clone(),
            name_only,
        });
    }
    cands.sort_by(|a, b| a.sort.total_cmp(&b.sort));

    BUCKET.with(|b| b.borrow_mut().clear());
    let mut states: Vec<PlateState> = Vec::with_capacity(cands.len());
    for c in cands {
        let f = &c.fields;
        let alpha = if selection == 0 || selection == c.key {
            1.0
        } else {
            DIM_ALPHA
        };
        let tint = plate_tint(c.rank, c.is_player);
        // The seat (`0x509ec0`): the plate hangs from its top centre on the projected point, is
        // solved off the plates already claimed, then clamped half a plate inside the screen. The
        // name-only frame centres its own line on the anchor instead, since the reference's name
        // descriptor hangs there and is not one of the plates.
        let (min_y, max_y) = if c.name_only {
            (c.screen.y - ph * 0.5, c.screen.y + ph * 0.5)
        } else {
            (c.screen.y, c.screen.y + ph)
        };
        let desired = Seat::new(c.screen.x - pw * 0.5, min_y, c.screen.x + pw * 0.5, max_y);
        let solved = BUCKET.with(|b| b.borrow().resolve(desired, view.root));
        // Snap the left edge, not the centre, which an odd width would put between texels; the
        // claim takes the snapped rect, so later plates dodge what is drawn. The host's canvas
        // pixels are the device pixels, so the snap is the identity.
        let left = solved.min.x.round();
        let top = solved.min.y.round();
        let plate = Seat::new(left, top, left + pw, top + ph);
        BUCKET.with(|b| b.borrow_mut().claim(plate));
        let hover = hovered_key == Some(c.key);
        let level = f.unit_level();
        // The plates hang off `WorldFrame`, outside `UIParent`'s scale, so root units are their own.
        states.push(PlateState {
            key: c.key,
            top_centre: (
                (plate.min.x + plate.max.x) * 0.5 / view.seam,
                (view.root.y - plate.min.y) / view.seam,
            ),
            // Raw health, not a fraction: `healthbar:GetValue()` is `[bar+0x320]` (`0x78f5d0`).
            health: f.unit_health().unwrap_or(0) as f32,
            max_health: f.unit_max_health().unwrap_or(1).max(1) as f32,
            bar_colour: tint,
            name: names
                .get(&c.key)
                .cloned()
                .or_else(|| net::ui_creature_name(c.key))
                .unwrap_or_default(),
            level,
            // The skull (`0x7cbb40`): a boss's rank rung needs `CreatureTemplate::rank`, which this
            // crate's creature cache does not carry; the hostile-ten-or-more rung is here.
            skull: level.is_some_and(|level| {
                c.rank <= 1 && level >= my_level + 10 && !unit_is_grey(my_level, level)
            }),
            level_colour: level.map_or([1.0, 1.0, 1.0], |level| con_color(my_level, level)),
            // The mark rides the raid roster's target list, which the feed does not carry; no raid,
            // no mark, which is what `GetRaidTargetIndex` answers on its own.
            raid_icon: None,
            alpha,
            lit: hover || selection == c.key,
            hovered: hover,
            name_only: c.name_only,
        });
    }

    // A click on a plate is the reference's click slot (`0x7cb910`), ending in the same
    // `SetSelection` as a body click; only the left button selects.
    for click in &clicked {
        if click.button == "LeftButton" {
            net::select(click.key);
        }
    }

    // The widget layer rewrites the static anchors only when this moves, so an addon's own
    // re-anchoring survives between resizes.
    LIVE.store(states.len() as u32, std::sync::atomic::Ordering::Relaxed);
    // The guids behind those plates, so the host can leave their overhead name to the 2D plate
    // and not draw a second 3D one on top of the health bar.
    {
        let mut guids = PLATE_GUIDS.lock().unwrap_or_else(|e| e.into_inner());
        guids.clear();
        guids.extend(states.iter().map(|s| s.key));
    }
    script.sync_nameplates(
        PlateGeometry {
            width: pw / view.seam,
            height: ph / view.seam,
            bar_off_x: gx(BAR_OFF_X) / view.seam,
            bar_off_y: gx(BAR_OFF_Y) / view.seam,
            bar_width: gx(BAR_W) / view.seam,
            bar_height: gx(BAR_H) / view.seam,
            level_off_x: gx(LEVEL_OFF_X) / view.seam,
            level_off_y: gx(LEVEL_OFF_Y) / view.seam,
            skull_size: gx(SKULL_SIZE) / view.seam,
            raid_size: gx(RAID_ICON_SIZE) / view.seam,
            name_height: text_px(NAME_H, basis) / view.seam,
            level_height: text_px(LEVEL_H, basis) / view.seam,
            // Deviation: a constant one-logical-pixel shadow, not the reference's 0.001 gx, which
            // draws 2 px thick and too heavy at larger windows. Divided by the seam, which the
            // shared text arm would otherwise scale it by.
            shadow_offset: 1.0 / view.seam,
        },
        &states,
    );
}

#[cfg(test)]
mod tests {
    use super::overhead_from_model;

    /// The wolf's authored `PlayerName` (attachment 18) is 2.365 yd above its feet, well under the
    /// 4.86 its all-animation box would give, so the two rungs are distinguishable on real data.
    #[test]
    fn overhead_prefers_the_authored_playername_attachment() {
        let data = benilla_formats::wow_data_or_skip!();
        let mut chain = benilla_formats::open_chain(&data).expect("open chain");
        let bytes = chain
            .read_file(r"Creature\Wolf\Wolf.m2")
            .expect("read Wolf.m2");
        let h = overhead_from_model(&bytes, false);
        let bbox = benilla_formats::parse_m2_bounds(&bytes).unwrap();
        let fallback = (bbox.bbox_max[2] - bbox.bbox_min[2]) * super::OVERHEAD_FALLBACK_FACTOR;
        assert!(h > 1.0 && h < 3.0, "attachment height {h}");
        assert!(
            h < fallback,
            "{h} should sit under the box fallback {fallback}"
        );
    }

    /// A model that names no `PlayerNameMounted` still takes its `PlayerName` while the unit is
    /// mounted, and one naming neither answers the box: the wolf authors 17 and 18 only, so its
    /// mounted height is its standing one and both sit under the box it would otherwise use.
    #[test]
    fn overhead_keeps_the_attachment_when_the_mounted_slot_is_missing() {
        let data = benilla_formats::wow_data_or_skip!();
        let mut chain = benilla_formats::open_chain(&data).expect("open chain");
        let bytes = chain
            .read_file(r"Creature\Wolf\Wolf.m2")
            .expect("read Wolf.m2");
        let list = benilla_formats::parse_m2_attachments(&bytes).unwrap();
        assert!(list.iter().all(|a| a.id != super::ATTACH_OVERHEAD_MOUNTED));
        let bbox = benilla_formats::parse_m2_bounds(&bytes).unwrap();
        let fallback =
            (bbox.bbox_max[2] - bbox.bbox_min[2]).max(0.0) * super::OVERHEAD_FALLBACK_FACTOR;
        let mounted = overhead_from_model(&bytes, true);
        assert_eq!(mounted, overhead_from_model(&bytes, false));
        assert!(mounted < fallback, "{mounted} vs the box {fallback}");
    }
}
