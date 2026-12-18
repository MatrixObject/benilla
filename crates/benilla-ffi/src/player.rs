//! Middle-layer player: benilla's locomotion, collision probe and camera.
//!
//! The client owns movement (`state`, `mover`)
//! and the third-person camera (`camera`) inside the Bevy app, which
//! cannot be called from here (it pulls the whole engine). This module keeps
//! the same constants, units (WoW yards) and laws - run 7 yd/s, backpedal
//! 4.5/7, walk 2.5/7, gravity 19.29, jump 7.96, terminal 60.15, 50 deg ground
//! slope, 1 yd step-up, ±89 deg pitch, 0.003 rad per mouse unit - and answers
//! the ground with the same ADT/WMO geometry benilla loads, so the UE host is
//! a pure renderer that just applies the returned transform.
//!
//! Player position is raw WoW world yards - the same space the ADT chunks and
//! MODF placements use - so `(x, -y, z) * 100` is the UE transform.

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use benilla_formats::{adt_to_tile_mesh, world_to_chunk};

use crate::{placement_quat, q_rot, BnWorld};

// ---- state constants (read-only port) ----
use benilla_app::{MoverMesh, MoverSession};
const RUN_SPEED: f32 = 7.0;
const WALK_RATIO: f32 = 2.5 / 7.0;
const RUN_BACK_RATIO: f32 = 4.5 / 7.0;
const GRAVITY: f32 = 19.291_105;
const JUMP_SPEED: f32 = 7.955_547;
const TERMINAL_VELOCITY: f32 = 60.148_003;

/// `bn.SweptMover` (host CVar, default on): the horizontal travel is swept in
/// passes no longer than half a capsule radius, so a long frame (a streaming
/// hitch) cannot hand the mover a step that lands past a wall the point test
/// never saw. `0` restores the old one-destination point test exactly; kept as
/// the one-line rollback for comparison.
static SWEPT_MOVER: AtomicBool = AtomicBool::new(true);
/// `bn.CollisionSolver`：0 = 本文件的自写求解，1 = 玩家步进整段交给 benilla 的
/// `MoverSession::step`（默认）。
///
/// 翻默认的理由：本层抄写的滑移在 7 个实测冻结姿态上全部走不出去（45 帧位移
/// 0.000），而 benilla 原装步进同一批姿态全部脱困（0.19–1.4 yd/12 帧）。原装
/// lane 当年的 1.5–2.3 s/帧是每帧重建 avian 世界：`install` 按 cell 的当前长度触发，
/// 而且旧的碰撞实体从不摘除，越装越厚。逐块增删之后实测 600 帧连走（10 秒、四次转弯）
/// 平均 1.84 ms/帧，无一帧超过 30 ms，世界重建只在阶段完成与 tile 进出的那一帧。
/// `bn.CollisionSolver 0` 仍可回到自写求解。
static COLLISION_SOLVER: AtomicBool = AtomicBool::new(true);
/// `bn.CollisionSolver` 的当前值：宿主 CVar 优先，其次上面的默认（1 = benilla 原装 mover）。
fn collision_solver_on() -> bool {
    match crate::video_cvar("bn.CollisionSolver") {
        Some(v) => !matches!(v.trim(), "0" | "false" | "off"),
        None => COLLISION_SOLVER.load(Ordering::Relaxed),
    }
}
/// Frames each solver spent in the "the world under me is not built yet" hold
/// rather than in a collision: [0] = this file's solver, [1] = `MoverSession`.
/// A walk that travels 0.000 reads the same either way, and only one of the two
/// is the reported wall-corner freeze.
static HOLD_FRAMES: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
/// 原装 mover 这条 lane 的普查：步进帧数、整世界重建次数、最后一次重建拷走的三角数。
/// 内存曲线的归因靠这三个数（宿主侧 `bn.MemLog` 把它们和进程占用一起打）。
static MOVER_FRAMES: AtomicU64 = AtomicU64::new(0);
static MOVER_INSTALLS: AtomicU64 = AtomicU64::new(0);
static MOVER_TRIS: AtomicU64 = AtomicU64::new(0);
/// 自身施法期间真正交给宿主的 overlay 动画，按变化打印（低 4 位是遮挡门禁，高位是动画号）。
static OVERLAY_TRACE: AtomicU32 = AtomicU32::new(u32::MAX);
/// How far below the last real floor the void guard lets a body fall before it
/// is restored there (yd). A real floor anywhere below is found by `ground`
/// long before this; only a true hole in the collision data gets here.
const VOID_GUARD_DEPTH: f32 = 100.0;
const GROUND_COS: f32 = 0.642_788;
const STEP_UP_HEIGHT: f32 = 1.0;
const CREATURE_STEP_UP_HEIGHT: f32 = 2.0;
/// The one-sided window a server ride probes for the surface under its path, from the server's own
/// Z (benilla-app `server_ride::ride_ground`).
const RIDE_GROUND_UP: f32 = 2.5;
const RIDE_GROUND_DOWN: f32 = 4.0;
/// The step-vs-slide slope ratio, `[0x80c740]` (atan ≈ 61.6°): the foot cone's
/// bevels rise `radius · ratio` from the foot, and the step-up certifies its
/// landing `H · tan 50°` ahead (`benilla-app`'s `STEP_SLOPE_RATIO`).
const STEP_SLOPE_RATIO: f32 = 1.849_399;
/// The foot cone's height (yd): the solid is a cone below this and a box above
/// it, so an edge inside the cone is ridden up its skirt instead of blocking
/// (`0x631440`, `0x635c00`); a higher one takes the step-up. 0.616 yd with the
/// placeholder capsule radius (`benilla-app`'s `FOOT_CONE_HEIGHT`).
const FOOT_CONE_HEIGHT: f32 = CAPSULE_RADIUS * STEP_SLOPE_RATIO;
/// The step-up's certify advance (yd): `H · tan 50°`, 1.1918 at `H` = 1. The
/// reference sweeps this far along the travel to find the landing
/// (`benilla-app`'s `STEP_UP_ADVANCE`).
const STEP_UP_ADVANCE: f32 = STEP_UP_HEIGHT * 1.191_753_6;
/// The step-down snap's fixed slack (yd), `[0x7ff9d0]` = 1/36: a descent
/// reaches `travel · STEP_SLOPE_RATIO + slack` below the feet and settles only
/// onto a floor inside it; anything deeper is a drop, not a step
/// (`benilla-app`'s `STEP_SNAP_SLACK`).
const STEP_SNAP_SLACK: f32 = 1.0 / 36.0;
/// The one-sided facing band (`0x632700`: a face the motion approaches from
/// its back is skipped; `benilla-world`'s `one_sided::FACING_EPS`). The
/// downward probe and the wall test read it the same way, so a beam's
/// underside is a ceiling to the head and no floor to the feet.
const FACE_FACING_EPS: f32 = 1.0e-5;
/// The backface band, 1/36 yd (`one_sided::BACKFACE_BAND`, `[0x7ff9c8]`): a
/// face the capsule already overlaps is a contact only while not every one of
/// its vertices is deeper than this behind the sweep's leading plane. When all
/// three are behind it the face is behind the body and is walked through - the
/// reference's `behind_the_band` for a penetrating hit.
const BACKFACE_BAND: f32 = 1.0 / 36.0;
/// avian's shape-cast skin width (`benilla-app`'s `SKIN_WIDTH`, yd): the
/// sweep stops this far short of the surface, so the next frame starts free
/// of it instead of resolving the same face twice.
const SKIN_WIDTH: f32 = 0.02;
/// avian's `MoveAndSlideConfig::default()`, the set the reference's slide runs on
/// (`benilla-app`'s `mover.rs:488` passes `MoveAndSlideConfig::default()` to
/// `one_sided::move_and_slide`): 4 iterations, planes pruned at `COS_5_DEGREES`,
/// at most 20 of them, and contacts gathered at `2 · skin_width`.
const SLIDE_ITERATIONS: usize = 4;
const SLIDE_PLANE_SIMILARITY: f32 = 0.996_194_7;
const SLIDE_MAX_PLANES: usize = 20;
const SLIDE_CONTACT_PREDICTION: f32 = SKIN_WIDTH * 2.0;
/// avian's `DOT_EPSILON` (`one_sided.rs:40`): the floor under the skin term's
/// divisor, so a grazing face backs the contact off by at most `skin/0.005`.
const SLIDE_DOT_EPSILON: f32 = 0.005;
/// avian's `MIN_DISTANCE` in the slide loop: a budget below this is spent.
const SLIDE_MIN_TRAVEL: f32 = 1.0e-4;
/// How long the mover waits on a WMO collision set that is not advancing. The reference's settle
/// hold releases on the destination's residency with every collider attached, and its
/// `SETTLE_TIMEOUT` is a *stall* budget: while the stream moves the deadline is pushed, and only
/// a stream that changes nothing for the whole budget lets the body go
/// (`benilla-app/src/player/world_focus.rs:127-146`). A gate that instead counts wall clock cuts
/// a cold city load mid-fold and answers with the ADT under the pavement — the body drops through
/// its own street and is unrecoverable.
const WMO_GATE_MAX_S: f32 = 6.0;
/// The water kinds' accept margin for a submerged point (yd): the reference's camera probe
/// compares `z < surface + 0.01` at `0x69ba23` (the f32 `0x3c23d70a`), so the view turns
/// submerged as the near rectangle's lowest corner reaches the surface. Magma and slime
/// compare strictly (`benilla-world`'s `SUBMERSION_EPS`).
const SUBMERSION_EPS: f32 = 0.01;
// The capsule the client traces with (`CAPSULE_RADIUS`/`CAPSULE_HEIGHT`);
// the probe below is a point at the feet plus the step window, which is the
// same corridor for a walker on the floors this data ships.
#[allow(dead_code)]
const CAPSULE_RADIUS: f32 = 1.0 / 3.0;
#[allow(dead_code)]
const CAPSULE_HEIGHT: f32 = 2.027_777_7;

// ---- camera ----
const CAM_PITCH_LIMIT: f32 = 89.0 * std::f32::consts::PI / 180.0;
/// The reference's mouse-look law (`0x50fee0`), per axis: `Δyaw° = cameraYawMoveSpeed × Δx / 800`
/// and `Δpitch° = cameraPitchMoveSpeed × Δy / 600`, in the OS pointer pixels of `WM_MOUSEMOVE`
/// (`0x42d31c`). `crates/benilla-app/src/player/camera.rs` keeps the same shape; this lane has the
/// client's own unit, since the host reports `GetCursorPos` travel, which the OS already ran
/// through `mouseSpeed` (`mousespeed`) — so that knob needs no factor here.
const LOOK_YAW_DIVISOR: f32 = 800.0;
const LOOK_PITCH_DIVISOR: f32 = 600.0;
/// `cameraYawMoveSpeed` (the MOUSE_LOOK_SPEED slider) and `cameraPitchMoveSpeed`, which the stock
/// Save writes as half of it (`UIOptionsFrame.lua:356`). Used before the CVar store exists.
const LOOK_YAW_SPEED: f32 = 180.0;
const LOOK_PITCH_SPEED: f32 = 90.0;
/// The validator's own range (`0x50c000` → `0x50b330`): a row outside it is refused there, so a
/// stored value outside it is ignored here and the shipped default stands.
const LOOK_SPEED_RANGE: std::ops::RangeInclusive<f32> = 0.1..=360.0;

/// Radians of camera rotation per pointer pixel for one look axis, its move-speed CVar and the
/// reference's divisor.
fn look_rate(name: &str, default_speed: f32, divisor: f32) -> f32 {
    let speed = crate::video_cvar(name)
        .and_then(|text| text.trim().parse::<f32>().ok())
        .filter(|v| LOOK_SPEED_RANGE.contains(v))
        .unwrap_or(default_speed);
    speed.to_radians() / divisor
}

/// The frame's two look rates, radians per pixel: the yaw axis turns 1.5× the pitch axis at the
/// reference's own defaults, which is what makes its orbit feel like the client's.
fn look_rates() -> (f32, f32) {
    (
        look_rate("cameraYawMoveSpeed", LOOK_YAW_SPEED, LOOK_YAW_DIVISOR),
        look_rate("cameraPitchMoveSpeed", LOOK_PITCH_SPEED, LOOK_PITCH_DIVISOR),
    )
}

const CAM_DIST_DEFAULT: f32 = 15.0; // camera_zoom's deviation, for a wider view
/// `benilla-world`'s `CAMERA_PROBE_RADIUS` (collision.rs): the camera's sweep
/// sphere, which keeps the near plane out of the surface it stops at.
const CAM_PROBE_RADIUS: f32 = 0.3;
/// `cameraYawSmoothSpeed` default 180°/s: the smart follow's return rate.
const FOLLOW_RATE: f32 = std::f32::consts::PI;
/// `creature_anim::select::STRAFE_BLEND_RATE`: the body heading eases to the
/// strafe offset at this rate (/s).
const STRAFE_BLEND_RATE: f32 = 17.26;
/// `TURN_RATE`: the keyboard turn rate, π rad/s (the server's own
/// value; the client ships no default).
const TURN_RATE: f32 = std::f32::consts::PI;
/// `TURN_RATE_MOVING`: the scale while translating or falling.
const TURN_RATE_MOVING: f32 = 0.75;
/// Once steering stops, the standing body closes on the aim at
/// `turnRate × 8` rad/s, clamped to the gap (`0x607ed0`); while steering,
/// only the 90° ceiling moves it (`0x60818a`-`0x6081bf`).
const STATIONARY_CHASE_RATE: f32 = 8.0;
/// Terrain conform (`entities/conform.rs`): the downward probe starts this far
/// above the feet, and only a face whose world-up component reaches
/// `TILT_WALKABLE_UP` (cos 89°) counts as ground at all - a miss or anything
/// steeper tilts the model back to world up. Between that and
/// `TILT_FREEZE_UP` (cos 69°) the previous pose is held, so a ledge lip never
/// flips the body; past it the face's normal is the target. The smoothed
/// normal closes 10% per frame at 60 fps (`0.0018^dt`), the reference's own
/// soft follow.
const TILT_PROBE_UP: f32 = 2.0;
const TILT_WALKABLE_UP: f32 = 0.0175;
const TILT_FREEZE_UP: f32 = 0.3572;
const TILT_DECAY: f32 = 0.0018;
/// The model the host renders for a local preview mount (no server display):
/// `EnsureMountBody` falls back to it, so the conform mode is read from the
/// same file.
const PREVIEW_MOUNT_MODEL: &str = "Creature\\RidingHorse\\RidingHorse.m2";
/// Roam-mode flight speed (yd/s): a zone tour without waiting on terrain.
const FLY_SPEED: f32 = 30.0;

// ---- the upper-body one-shots ----
/// AnimationData ids: Death (the swing clip comes from the armed main hand:
/// `net::self_swing_anim`, the reference's `swing_anim_main`).
const ANIM_DEATH: u32 = 1;
/// Loot (50): the kneel while a loot session is open on a kneelable target
/// (`0x5fd260`, ahead of the Stand/Ready idles).
const ANIM_LOOT: u32 = 50;
/// The swing one-shot's visible window (s), the unarmed clip's own length.
const SWING_WINDOW: f32 = 0.7;
/// The overlay's blend time constant (s): the vanilla masked layer's ease.
const OVERLAY_BLEND: f32 = 0.12;

// ---- camera pivot presets ----
/// A scale-1 Human Male's framing pivot: standing 1.9002692, swimming
/// 0.3882572 lower (`model_pivot_height`, `cam+0x124`).
const CAM_PIVOT_STAND: f32 = 1.900_269_2;
const CAM_PIVOT_SWIM: f32 = 1.512_012;
/// The pivot channel eases at 1.2 yd/s (the client's `|Δh| / 1.2` s).
const CAM_PIVOT_SMOOTH: f32 = 1.2;
/// `model_pivot_height`'s `[5/6, 15]` band.
const CAM_PIVOT_FLOOR: f32 = 5.0 / 6.0;
const CAM_PIVOT_CEIL: f32 = 15.0;

// ---- camera_water ----
/// The resting corridor floor, and the pivot's depth under the surface while
/// submerged.
const WATER_REST: f32 = 5.0 / 6.0;
/// The surface band's width, and the pivot's lift above the waterline in it
const WATER_SURFACE_BAND: f32 = 2.0 / 9.0;
/// The submerge band's outer edge.
const WATER_SUBMERGE_EDGE: f32 = 5.0 / 9.0;
/// The least head-room the pivot keeps above the corridor floor.
const WATER_MIN_HEADROOM: f32 = 1.0 / 9.0;

/// Mount speed bonus in 1.12: +60% (the client's riding speed).
const MOUNT_SPEED_RATIO: f32 = 1.6;

// ---- swim (read-only port) ----
/// Stock `MOVE_SWIM` (yd/s), vmangos `Unit.cpp:71`.
const SWIM_SPEED: f32 = 4.722_222;
/// Stock `MOVE_SWIM_BACK` (yd/s), vmangos `Unit.cpp:72`.
const SWIM_BACK_SPEED: f32 = 2.5;
/// The swim jump's seed (yd/s), about 14 % over the land jump.
const SWIM_JUMP_SPEED: f32 = 9.096_748;
/// The share of the collision height the water must cover to swim.
const SWIM_DEPTH_FRAC: f32 = 0.75;
/// The enter/leave band: hold between `0.75·h - 1/36` and `0.75·h`.
const SWIM_HYSTERESIS: f32 = 1.0 / 36.0;

/// The clips whose rate is the mover's live speed over the sequence's authored `moveSpeed`
/// (`0x5fe2f0`, the same set benilla-app's `creature_anim::select::RATE_SCALED` names): Walk, Run,
/// the turn shuffles, WalkBackwards, the jump bracket, the swim set and the flight/pedals. Every
/// other clip keeps its authored 1×.
pub(crate) const RATE_SCALED_ANIMS: [u16; 15] =
    [4, 5, 11, 12, 13, 37, 38, 39, 42, 43, 44, 45, 135, 143, 187];

// ---- airborne bracket (`player::arc` + `creature_anim::select`) ----
/// The launch vertical speed above which an arc is a jump and not a step-off
/// (`benilla-app`'s `JUMP_ARC_MIN_UP`, the split `0x60e480` makes).
const JUMP_ARC_MIN_UP: f32 = 0.5;
/// How far below the launch a jumped arc has to drop before the fall counts as
/// far (`benilla-app`'s `FALL_FAR_DROP`, `[0x633240]`). A flat jump's arc comes
/// back to within a hand-span of its takeoff, so it never latches: the whole
/// jump stays in the Jump bracket and only a real descent takes the Fall clip.
const FALL_FAR_DROP: f32 = 0.111_11;
/// ... and for a step-off, the time airborne that does the same (`FALL_FAR_TIME`).
const FALL_FAR_TIME: f32 = 0.5;
/// JumpStart's authored length (ms). Every shipped player and mount M2 authors
/// 833 for it (`HumanMale`, `OrcMale`, `RidingHorse` all read seq start/end at
/// 833 through `bn_model_anim_by_id`), which is why a flat jump - 825 ms of arc -
/// shows the launch pose through the whole flight.
const JUMP_ENTER_MS: f32 = 833.0;
/// Shortest time off the ground that counts as a landing. The capsule sweep
/// misses the floor for a single frame on a slope, and treating every such gap
/// as a takeoff+landing restarted the gait ~20x/s (the `5 -> 187 -> 5` burst);
/// a real hop or step-off is far longer than this.
const LAND_MIN_AIR_S: f32 = 0.08;

/// The state the host applies (plain C; yaw/pitch radians, positions yards).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct BnPlayerState {
    /// Feet position in WoW world yards.
    pub pos: [f32; 3],
    /// Rendered body facing (aim plus the eased strafe twist): 0 looks along
    /// +X, π/2 along +Y.
    pub yaw: f32,
    /// Camera eye in WoW world yards.
    pub cam_eye: [f32; 3],
    /// Camera look-at point (the framing pivot).
    pub cam_target: [f32; 3],
    pub cam_pitch: f32,
    pub cam_distance: f32,
    /// Horizontal speed, yd/s.
    pub speed: f32,
    /// 0/1.
    pub grounded: u32,
    /// 0/1.
    pub mounted: u32,
    /// The mount's CreatureDisplayInfo id (`UNIT_FIELD_MOUNTDISPLAYID`), 0
    /// standing. The host resolves the model and its DBC scale from it; a
    /// preview mount (no server behind it) reports 0 and the host falls back.
    pub mount_display: u32,
    /// The mount's own AnimationData id while mounted (0 Stand, 4 Walk, 5
    /// Run): the rider holds Mount (91) and the mount walks beneath it. 0
    /// when standing or unmounted.
    pub mount_anim: u32,
    /// AnimationData.dbc id to play (0 Stand, 4 Walk, 5 Run, 13 WalkBackwards,
    /// 16 AttackUnarmed, 37 JumpStart, 38 Jump, 39 JumpEnd, 40 Fall, 91 Mount,
    /// 187 JumpLandRun). A one-shot action the lower body cannot show (an attack
    /// or a cast while running) rides the overlay instead.
    pub anim: u32,
    /// The upper-body overlay's AnimationData id (the swing's clip, or the
    /// cast's precast hold), or 0 for none: the vanilla masked SpineLow split.
    pub overlay_anim: u32,
    /// The overlay's blend weight, 0..1.
    pub overlay_weight: f32,
    /// How far into the one-shot the overlay is, ms. A locomotion request
    /// mid-swing moves the clip to the torso at its elapsed position
    /// (`driver::transplant_up`, `0x5fe919`), so the swing finishes there
    /// instead of restarting from its first frame.
    pub overlay_anim_ms: u32,
    /// The strafe counter-twist, radians: how far SpineLow (key bone 4) turns
    /// the upper body back toward the aim, and Head (key bone 6) the rest
    /// (`0x607ed0`'s tail into the `0x711f10` bone channels). WoW yaw sign,
    /// capped at ±π/4 each; 0 when the body faces its aim. A mounted rider's
    /// spine share is 0 and only the head turns.
    pub twist_spine: f32,
    pub twist_head: f32,
    /// The aim the body chases, radians: [`Self::yaw`] plus the gap the twist
    /// spends. Readback for probes, never applied.
    pub aim_yaw: f32,
    /// The camera's own heading, radians (the smart follow's channel).
    pub cam_yaw: f32,
    /// The held axes this frame (forward, strafe, turn), readback for probes.
    pub axes: [f32; 3],
    /// The mount node's terrain conform, radians, UE FRotator sign: pitch only
    /// for a model whose `GlobalModelFlags & 3` is 1 (a horse), pitch and roll
    /// for 3 (kodo-like), and 0 for everything else (`entities/conform.rs`).
    /// The rider is not tilted on its own: it hangs off the mount's seat, so
    /// the mount node carries the whole combination.
    pub mount_pitch: f32,
    pub mount_roll: f32,
    /// Playback rate of the base clip (`0x5fe2f0`): the body's horizontal speed over the sequence's
    /// authored `moveSpeed` × its rendered scale, 1× for every clip the law does not scale. The host
    /// multiplies its animation clock step by it, so a gait's legs run at the speed they mean.
    pub anim_rate: f32,
    /// The same rate for the ridden model's gait clip, over the mount file's authored speeds: the
    /// body plays clip 91 (`Mount`, not rate-scaled) while the mount plays the walk or run.
    pub mount_anim_rate: f32,
}

/// Wrap an angle to (-π, π].
fn wrap_pi(a: f32) -> f32 {
    let mut a = a % std::f32::consts::TAU;
    if a > std::f32::consts::PI {
        a -= std::f32::consts::TAU;
    } else if a <= -std::f32::consts::PI {
        a += std::f32::consts::TAU;
    }
    a
}

/// The water corridor's pivot height (`camera_water::classify` + `corridor` +
/// `pivot_height`), in yards above the feet. `target` is the model preset, `live`
/// the eased channel value; the client's head-room probe is not built, so the
/// reach is full. A surface swimmer's pivot rises to `surface + 2/9` and a diver's
/// sits `5/6` under the surface, which is what keeps the boom out of the water.
fn camera_pivot_height(target: f32, live: f32, surface: Option<f32>, feet: f32) -> f32 {
    let (floor, cap) = match surface {
        None => (WATER_REST, live),
        Some(s) => {
            let d = s - feet;
            let excess = d - target;
            // A tie at 2/9 lands in the submerge band and one at 5/9 in clear,
            // the client's own tie-breaks.
            if excess < WATER_SURFACE_BAND {
                let floor = d + WATER_SURFACE_BAND;
                (floor, live.max(floor))
            } else if excess < WATER_SUBMERGE_EDGE {
                (WATER_REST, (d - WATER_REST).max(WATER_REST))
            } else {
                (WATER_REST, live)
            }
        }
    };
    let reach = (target.max(live) - floor).max(WATER_MIN_HEADROOM);
    (floor + reach)
        .min(cap)
        .clamp(CAM_PIVOT_FLOOR, CAM_PIVOT_CEIL)
}

/// The counter-twist's shares of the aim-to-body gap (`creature_anim::twist`'s
/// `twist_shares`, the reference's `0x711f10` bone channels off `0x607ed0`'s
/// tail): SpineLow (key bone 4) takes half the gap and Head (key bone 6) the
/// rest, each capped at π/4, so a pure strafe's head lands back on the aim.
fn twist_shares(gap: f32) -> (f32, f32) {
    use std::f32::consts::FRAC_PI_4;
    let spine = (gap * 0.5).clamp(-FRAC_PI_4, FRAC_PI_4);
    let head = (gap - spine).clamp(-FRAC_PI_4, FRAC_PI_4);
    (spine, head)
}

/// [`twist_shares`] with the mount gate: the `0x607ed0` tail arms SpineLow only
/// while the unit has no mount model (`CGUnit+0xdc` null), and Head always, so a
/// rider's head keeps its share and stops short of the aim.
fn armed_twist_shares(gap: f32, mounted: bool) -> (f32, f32) {
    let (spine, head) = twist_shares(gap);
    (if mounted { 0.0 } else { spine }, head)
}

/// `conform.rs`'s `tilt_target`: `Some(normal)` when the sampled face is
/// walkable, `Some(world up)` for a miss or a face steeper than 89°, and
/// `None` inside the freeze band (cos 69°..cos 89°) so the previous pose holds.
fn tilt_target(sampled: Option<[f32; 3]>) -> Option<[f32; 3]> {
    match sampled {
        Some(n) if n[2] >= TILT_WALKABLE_UP => {
            if n[2] < TILT_FREEZE_UP {
                None
            } else {
                Some(n)
            }
        }
        _ => Some([0.0, 0.0, 1.0]),
    }
}

/// The mount node's pitch/roll from the smoothed ground normal, in the host's
/// UE axes: forward +X, right +Y, up +Z (WoW (x, y, z) maps to (x, -y, z), so
/// a WoW yaw `y` looks along `(cos y, -sin y)`). `mode` is
/// `GlobalModelFlags & 3`: 1 = pitch only (`conform.rs`'s mode 1), 3 = pitch
/// and roll, anything else = upright.
fn conform_angles(mode: u32, yaw: f32, up: [f32; 3]) -> (f32, f32) {
    if mode == 0 {
        return (0.0, 0.0);
    }
    let (s, c) = (yaw.sin(), yaw.cos());
    let len = (up[0] * up[0] + up[1] * up[1] + up[2] * up[2])
        .sqrt()
        .max(1.0e-6);
    let (nx, ny, nu) = (up[0] / len, -up[1] / len, up[2] / len);
    // Forward is `(cos y, -sin y)`, right is `(sin y, cos y)` in these axes.
    let f = nx * c - ny * s;
    let r = nx * s + ny * c;
    // A `FRotator(P, Y, R)` puts the local up at
    // `(-cosR·sinP, -sinR, cosR·cosP)`: the reference's mode 1
    // `Quat::from_rotation_x(atan2(n_local.z, n_local.y))` in UE's axes.
    let pitch = (-f).atan2(nu);
    let roll = if mode == 3 {
        -r.clamp(-1.0, 1.0).asin()
    } else {
        0.0
    };
    (pitch, roll)
}

/// The standing body's own turn for one frame (`player/gait.rs`'s stationary
/// chase, `0x60818a`-`0x6081bf`): while the aim is steered the body holds a
/// 90° ceiling and only the excess moves it; once the steer stops it sweeps
/// onto the aim at [`STATIONARY_CHASE_RATE`] times the mover's turn rate,
/// never past the gap. `delta` is `wrap(aim − body)`.
fn stationary_chase_step(delta: f32, steering: bool, dt: f32) -> f32 {
    use std::f32::consts::FRAC_PI_2;
    let mut step = (delta.abs() - FRAC_PI_2).max(0.0);
    if !steering {
        step += dt * TURN_RATE * STATIONARY_CHASE_RATE;
    }
    step.min(delta.abs()).copysign(delta)
}

/// Ease the rendered yaw toward `aim + offset` through the aim-relative
/// offset, which swings round the front where the shortest arc ties at the
/// ±90° strafe flip (`creature_anim::select::ease_strafe_yaw`).
fn ease_strafe_yaw(current_yaw: f32, aim: f32, offset: f32, dt: f32) -> f32 {
    let cur = wrap_pi(current_yaw - aim);
    let eased = cur + (offset - cur) * (1.0 - (-STRAFE_BLEND_RATE * dt).exp());
    wrap_pi(aim + eased)
}

/// The strafe body offset from the aim (`creature_anim::select::strafe_body_offset`):
/// ±π/2 for a pure strafe, ±π/4 with forward or back, mirrored backpedaling,
/// left positive in WoW axes.
fn strafe_body_offset(forward: f32, strafe: f32) -> f32 {
    use std::f32::consts::{FRAC_PI_2, FRAC_PI_4};
    let left = strafe < -0.01; // A = -1 (left of the facing)
    let right = strafe > 0.01;
    if left == right {
        return 0.0;
    }
    let diagonal = forward.abs() > 0.01;
    let magnitude = if diagonal { FRAC_PI_4 } else { FRAC_PI_2 };
    let back = forward < -0.01;
    if left != back {
        magnitude
    } else {
        -magnitude
    }
}

/// One triangle in WoW world coords, with a computed unit normal.
#[derive(Clone, Copy)]
struct Tri {
    v: [[f32; 3]; 3],
    n: [f32; 3],
    /// The triangle's XY extent: a point probe rejects with four compares before
    /// the divide, which is the difference between a cell scan and a cell skip.
    box_xy: [f32; 4],
}

impl Tri {
    fn new(a: [f32; 3], b: [f32; 3], c: [f32; 3]) -> Self {
        let u = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
        let w = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
        let n = [
            u[1] * w[2] - u[2] * w[1],
            u[2] * w[0] - u[0] * w[2],
            u[0] * w[1] - u[1] * w[0],
        ];
        let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
        let n = if len > 1.0e-9 {
            [n[0] / len, n[1] / len, n[2] / len]
        } else {
            [0.0, 0.0, 0.0]
        };
        Self {
            v: [a, b, c],
            n,
            box_xy: [
                a[0].min(b[0]).min(c[0]),
                a[1].min(b[1]).min(c[1]),
                a[0].max(b[0]).max(c[0]),
                a[1].max(b[1]).max(c[1]),
            ],
        }
    }

    /// Height of the triangle under (x, y); `None` outside it or above `ceil`.
    fn height_at(&self, x: f32, y: f32, ceil: f32) -> Option<f32> {
        if x < self.box_xy[0] || x > self.box_xy[2] || y < self.box_xy[1] || y > self.box_xy[3] {
            return None;
        }
        let (ax, ay) = (self.v[0][0], self.v[0][1]);
        let (bx, by) = (self.v[1][0], self.v[1][1]);
        let (cx, cy) = (self.v[2][0], self.v[2][1]);
        let d = (by - cy) * (ax - cx) + (cx - bx) * (ay - cy);
        if d.abs() < 1.0e-9 {
            return None; // vertical (a wall, never a floor)
        }
        let l1 = ((by - cy) * (x - cx) + (cx - bx) * (y - cy)) / d;
        let l2 = ((cy - ay) * (x - cx) + (ax - cx) * (y - cy)) / d;
        let l3 = 1.0 - l1 - l2;
        if l1 < -1.0e-4 || l2 < -1.0e-4 || l3 < -1.0e-4 {
            return None;
        }
        let z = l1 * self.v[0][2] + l2 * self.v[1][2] + l3 * self.v[2][2];
        (z <= ceil).then_some(z)
    }
}

/// WMO triangle grid over one ADT tile: the tile's own 32x32 half-chunk cells
/// plus a one-cell margin on each side, so geometry placed just across a tile
/// border still answers when the player stands on the neighbour.
const WMO_GRID: i32 = 34;
const WMO_MARGIN: i32 = 1;
/// One map cell is half a chunk (16.67 yd); the map corner is -17066.67.
const WMO_CELL: f32 = 33.333_336 / 2.0;
/// The terrain fan grid: an ADT chunk is 8x8 quads of `CHUNK_SIZE/8` on the same
/// corner lattice its vertices are snapped to, so a cell is named by a point's own
/// index and never by the chunk's header.
const TERRAIN_CELL: f32 = benilla_formats::CHUNK_SIZE / 8.0;
const TERRAIN_CELL_AXIS: i32 = 8;
const TERRAIN_CELLS: usize = 64;
/// A triangle whose box straddles a cell border goes to this slot and every probe
/// tests it: the grid is an index, never a filter.
const TERRAIN_TAIL: usize = TERRAIN_CELLS;
/// An exactly cell-sized box (every terrain fan) keys to its own cell despite the
/// float noise at the map corner, where one ulp of a world coordinate is ~0.001 yd.
const TERRAIN_CELL_INSET: f32 = 0.02;
/// `[UNINDEXED; _]` means the bucket was never indexed and a probe scans it whole.
const TERRAIN_UNINDEXED: u16 = u16::MAX;
/// How far outside the grid the origin of a WMO-internal prop may sit and still
/// be folded into this tile: one building WMO spans several tiles, and a prop
/// reaches this grid only if its origin is within a few cells of the border.
const HULL_SLACK_CELLS: i32 = 8;

// ---- doodad collision hulls ----
// A map doodad collides by its M2 collision hull (the header's coarse
// `bounding_vertices`/`bounding_triangles`), never by its render mesh:
// `benilla-world`'s `placement_collider_data` traces exactly this gather. A
// grass tuft or a canopy ships no hull and is walked through; a trunk's hull is
// a handful of triangles the mover can certify a step onto. The old base-slice
// box stood in for every model alike - grass became solid, a trunk became a
// wall its canopy's footprint wide, and nothing could be stepped on.

fn parked_doodad_hulls(
) -> &'static std::sync::Mutex<HashMap<String, Option<benilla_formats::CollisionMesh>>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<HashMap<String, Option<benilla_formats::CollisionMesh>>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn parked_wmo_cols() -> &'static std::sync::Mutex<HashMap<String, benilla_formats::CollisionMesh>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<HashMap<String, benilla_formats::CollisionMesh>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// The camera/LOS meshes, parked the same way and taken once by the body tile.
fn parked_wmo_cams() -> &'static std::sync::Mutex<HashMap<String, benilla_formats::CollisionMesh>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<HashMap<String, benilla_formats::CollisionMesh>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Park one model's collision hull (`None` = the model ships none).
pub(crate) fn doodad_hull_park(path: &str, hull: Option<benilla_formats::CollisionMesh>) {
    if let Ok(mut m) = parked_doodad_hulls().lock() {
        m.insert(path.to_string(), hull);
    }
}

fn doodad_hull_parked(path: &str) -> Option<Option<benilla_formats::CollisionMesh>> {
    parked_doodad_hulls().lock().ok()?.get(path).cloned()
}

/// A doodad's hull, parsed here when the tile worker never parked it.
fn m2_collision_hull(
    chain: &mut benilla_formats::Chain,
    raw_path: &str,
) -> Option<benilla_formats::CollisionMesh> {
    let hull = benilla_formats::load_m2_collision_hull(chain, raw_path).ok()?;
    (!hull.is_empty()).then_some(hull)
}

/// Park one WMO's collision mesh for the body tile that lists it.
pub(crate) fn wmo_collision_park(path: &str, mesh: benilla_formats::CollisionMesh) {
    if let Ok(mut m) = parked_wmo_cols().lock() {
        m.insert(path.to_string(), mesh);
    }
}

pub(crate) fn wmo_collision_parked(path: &str) -> bool {
    parked_wmo_cols()
        .lock()
        .map(|m| m.contains_key(path))
        .unwrap_or(false)
}

/// Whether the tile worker already parked this model's camera/LOS mesh.
pub(crate) fn wmo_camera_parked(path: &str) -> bool {
    parked_wmo_cams()
        .lock()
        .map(|m| m.contains_key(path))
        .unwrap_or(false)
}

fn wmo_collision_take(path: &str) -> Option<benilla_formats::CollisionMesh> {
    parked_wmo_cols().lock().ok()?.remove(path)
}

/// Park one WMO's camera/LOS collision mesh for the body tile that lists it:
/// `benilla-assets`' `collision_camera` (every face but `NOCAMCOLLIDE`).
pub(crate) fn wmo_camera_park(path: &str, mesh: benilla_formats::CollisionMesh) {
    if let Ok(mut m) = parked_wmo_cams().lock() {
        m.insert(path.to_string(), mesh);
    }
}

fn wmo_camera_take(path: &str) -> Option<benilla_formats::CollisionMesh> {
    parked_wmo_cams().lock().ok()?.remove(path)
}

/// One ADT tile's collision: terrain triangles bucketed by the chunk they
/// came from (16x16 buckets = the chunks), plus the WMO floors once built.
pub(crate) struct TileCol {
    /// Terrain triangles by chunk bucket - `buckets.len == 256`.
    buckets: Vec<Vec<Tri>>,
    /// Per chunk, where each [`TERRAIN_CELLS`] run starts inside its `buckets`
    /// entry: `[c]..[c+1]` are the triangles whose box lies in cell `c` and
    /// `[TERRAIN_TAIL]..len` the ones no cell holds. A point probe reads its own
    /// cell plus the tail instead of the chunk's whole list.
    terrain_cells: Vec<[u16; TERRAIN_CELLS + 1]>,
    /// WMO triangles bucketed on a [`WMO_GRID`] grid of the tile; a triangle
    /// lands in every cell its XY bounds overlap, so the huge city floors
    /// answer from any point instead of a full-scan every frame.
    wmo_cells: Vec<Vec<Tri>>,
    /// The camera's own triangles on the same grid: every face but `NOCAMCOLLIDE`,
    /// `DETAIL` included (`benilla-assets`' `collision_camera`). The camera sweeps a
    /// sphere against this set, never against the walking one - a `DETAIL` beam or
    /// eave stops the eye although the body walks under it.
    cam_cells: Vec<Vec<Tri>>,
    /// Doodad collision-hull triangles on the same grid: each placement's M2
    /// hull, placed and scaled (`load_m2_collision_hull`).
    doodad_cells: Vec<Vec<Tri>>,
    /// MODF placements, kept from the ADT so the WMO floors can be built once.
    wmos: Vec<benilla_formats::WmoInstance>,
    /// MDDF placements, whose M2 collision hulls become world triangles.
    doodads: Vec<benilla_formats::Doodad>,
    /// MCLQ surfaces, sampled for the swim latch and the floating resolver.
    liquids: Vec<benilla_formats::LiquidMesh>,
    /// WMO MLIQ surfaces (the canals and fountains) with their placement, in
    /// model space: a query is mirrored into model space instead of baking.
    wmo_liquids: Vec<(benilla_formats::WmoInstance, benilla_formats::LiquidMesh)>,
    wmo_ready: bool,
    /// WMO fold cursor: instances are baked into the grid a budgeted slice at
    /// a time, so adopting a city tile never spends 40 ms in one tick. The
    /// vertex transform is sliced by `wmo_vtx` for the same reason (a city
    /// WMO's collision mesh runs to tens of thousands of vertices).
    wmo_inst: usize,
    wmo_tri: usize,
    wmo_vtx: usize,
    wmo_world: Vec<[f32; 3]>,
    /// Camera-set fold cursor, mirrored from the walking one: `cam_inst` is the
    /// instance, `cam_tri`/`cam_vtx` the slices, `cam_world` the transformed
    /// vertices of the instance in flight. `cam_ready` latches when every
    /// instance is folded (then `boom_hit` stops falling back to `wmo_cells`).
    cam_inst: usize,
    cam_tri: usize,
    cam_vtx: usize,
    cam_world: Vec<[f32; 3]>,
    cam_ready: bool,
    /// WMO MLIQ cursor: one model's water groups per slice (each is an MPQ
    /// read and parse; a city tile holds a dozen).
    wmo_mliq: usize,
    /// Doodad cursor: hulls are folded in a few models at a time (the first
    /// cold parse of ~200 unique M2 meshes costs half a second), so the frame
    /// never stalls on a tile load.
    doodad_next: usize,
    /// WMO-internal (MODD) placements of this tile's WMOs, resolved once;
    /// `modd_next` is the fold cursor and `modd_done` the resolve latch.
    modd: Vec<crate::WmoDoodadInst>,
    modd_next: usize,
    modd_done: bool,
}

/// tile 的碰撞面按折叠阶段分成这几块装进物理世界，`MoverSession::apply_slots` 的
/// 块 id 由 tile 键加阶段号拼成。
///
/// 相机那叠面（`cam_cells`）不在其中：`MoverSession` 只对外给 `step`，而步进用的过滤是
/// `WorldCollision::body_filter`（`benilla-world/src/collision.rs:122-128`）= Default|Walk，
/// layer 2 的 Camera 面被它排除。装进去的那一块在一座城里实测有 95 万面、一次 530 毫秒，
/// 身体一帧也没查过它；boom 走的是 ffi 自己的 ray lane（`boom_hit` 读 `cam_cells`）。
const MOVER_KIND_TERRAIN: usize = 0;
const MOVER_KIND_DOODAD: usize = 2;
/// 仍按 tile 装的阶段。WMO 面不在这里：见 [`WmoBlock`]，它按 placement 装 —— 1.12 把一座跨
/// tile 的建筑列进它压到的每一个 ADT 的 MODF（`unique_id` 相同），按 tile 装就是把同一座城
/// 在物理世界里重装几份。
const MOVER_TILE_KINDS: [usize; 2] = [MOVER_KIND_TERRAIN, MOVER_KIND_DOODAD];

/// tile 键 + 阶段 → 块 id。tile 行列（含越界的 -1 邻格）在 u16 里互不相同。
fn mover_slot_id(k: (i32, i32), kind: usize) -> u64 {
    let (x, y) = ((k.0 as u16) as u64, (k.1 as u16) as u64);
    (x << 18) | (y << 2) | kind as u64
}

/// 这一叠面折完了没有。完成后它不再变化，所以一块面至多构建一次 trimesh；未完成的阶段
/// 一次都不建（分片折叠每片都改长度，按长度触发等于折叠多少帧就重建多少次世界）。
fn mover_fold_ready(t: &TileCol, kind: usize) -> bool {
    match kind {
        // ADT 面随 tile 一起装载，本身就是完整的。
        MOVER_KIND_TERRAIN => true,
        // 道具面：MDDF 与 MODD 两条光标都走完 —— 两者写进同一叠 `doodad_cells`。
        MOVER_KIND_DOODAD => {
            t.doodad_next >= t.doodads.len() && t.modd_done && t.modd_next >= t.modd.len()
        }
        _ => false,
    }
}

/// 把 tile 某一阶段的面拷成一块 `MoverMesh`；空集不建实体。
///
/// 折叠按 XY 包围盒把一张面塞进它重叠的每一格（WMO 见 `build_wmo_collision`:911，道具面
/// 同一条），那是 ray lane 的查询索引。物理世界要的是不重复的一张网格：benilla-app 喂
/// mover 的是模型的原生碰撞面（`benilla-app/src/player/setup.rs`），一张面一份。按顶点位
/// 样去重与参考那份集合相同；实测一块省 5~10%（4.7 万→4.0 万），省的不是大头，大头是根本
/// 不该装的相机面与按 tile 重装的整城几何，见 [`WmoBlock`]。
fn mover_slot_mesh(kind: usize, t: &TileCol) -> Option<MoverMesh> {
    let src: &[Vec<Tri>] = match kind {
        MOVER_KIND_TERRAIN => &t.buckets,
        MOVER_KIND_DOODAD => &t.doodad_cells,
        _ => return None,
    };
    let mut mesh = MoverMesh {
        layer: 0,
        verts: Vec::new(),
        tris: Vec::new(),
    };
    let mut seen: HashSet<[[u32; 3]; 3]> = HashSet::new();
    let mut raw = 0usize;
    for tri in src.iter().flatten() {
        raw += 1;
        let unique = seen.insert([
            tri.v[0].map(f32::to_bits),
            tri.v[1].map(f32::to_bits),
            tri.v[2].map(f32::to_bits),
        ]);
        if !unique {
            continue;
        }
        let b = mesh.verts.len() as u32;
        mesh.verts.extend_from_slice(&tri.v);
        mesh.tris.push([b, b + 1, b + 2]);
    }
    if mesh.tris.len() != raw {
        eprintln!(
            "bn_mover: block#{kind} faces={raw} unique={}",
            mesh.tris.len()
        );
    }
    (!mesh.tris.is_empty()).then_some(mesh)
}

/// 一份 WMO placement 在 mover 世界里的账：benilla 的 `Placements::by_id` 加 `Placement::refs`
/// （`benilla-world/src/terrain_stream.rs:933-938`，`register_wmo` 撞见已注册的 `uniqueId` 只
/// `refs += 1`，一份模型几何永远只有一份 collider）。
///
/// 1.12 把一个跨 tile 的建筑写进它压到的每一个 ADT 的 MODF 表，`unique_id` 相同
/// （`benilla-world/src/liquid/real_data.rs:69`，[`benilla_formats::WmoInstance::unique_id`]
/// 的注释同此）。按 tile 装块就是把同一座城重装 N 次：实测同一次暴风城之行里两块行走面
/// 441,768 与 447,569 —— 第二次单帧 338 毫秒，两份几何同时活在物理世界里。
struct WmoBlock {
    /// 窗内列到这一 placement 的 tile 数；归零才摘块。
    refs: u32,
    /// 放置：MODF 的模型根文件与位姿，装块时按 `placement_collider_data` 变换。
    model: String,
    quat: [f32; 4],
    base: [f32; 3],
    /// 已装入物理世界的块 id；[`WmoBlock::NONE`] = 还欠着，[`WmoBlock::EMPTY`] = 这模型没有
    /// 可行走的面（账关掉，门不为它一直按着）。
    slot: u64,
    /// 面已拷好、在这一帧的 `apply_slots` 里交给物理世界：排队不等于装好，[`Self::slot`]
    /// 只在真的交出去那一帧才写，门的判据始终是「在物理世界里」。
    queued: bool,
}

impl WmoBlock {
    const NONE: u64 = u64::MAX;
    /// 没有面可装：与 [`Self::NONE`] 的区别是这一份永远不会再来。
    const EMPTY: u64 = u64::MAX - 1;
}

/// placement 块的 id：低两位 0b01，与按 tile 的块（低两位是阶段号 0 或 2）永不重合。
fn mover_wmo_slot_id(uid: u32) -> u64 {
    ((uid as u64) << 2) | 1
}

struct GoBlock {
    model: String,
    pos: [f32; 3],
    quat: [f32; 4],
    scale: f32,
    slot: u64,
}

impl GoBlock {
    const NONE: u64 = u64::MAX;
    const EMPTY: u64 = u64::MAX - 1;
}

const GO_COLLIDER_YD: f32 = 100.0;
const GO_COLLIDER_CAP: usize = 256;

enum GoHull {
    Some(benilla_formats::CollisionMesh),
    Nothing,
    Later,
}

fn go_hull(
    chain: &mut Option<benilla_formats::Chain>,
    cache: &mut HashMap<String, benilla_formats::CollisionMesh>,
    model: &str,
    started: std::time::Instant,
) -> GoHull {
    let spent = started.elapsed() >= std::time::Duration::from_millis(2);
    let lower = model.to_ascii_lowercase();
    if lower.ends_with(".wmo") {
        if let Some(col) = wmo_collision_take(model) {
            let out = if col.is_empty() {
                GoHull::Nothing
            } else {
                GoHull::Some(col.clone())
            };
            cache.insert(model.to_string(), col);
            return out;
        }
        if let Some(hit) = cache.get(model) {
            return if hit.is_empty() {
                GoHull::Nothing
            } else {
                GoHull::Some(hit.clone())
            };
        }
        if spent {
            return GoHull::Later;
        }
        let Some(chain) = chain.as_mut() else {
            return GoHull::Later;
        };
        let col = benilla_formats::load_wmo_collision_tris(chain, model).unwrap_or_default();
        let out = if col.is_empty() {
            GoHull::Nothing
        } else {
            GoHull::Some(col.clone())
        };
        cache.insert(model.to_string(), col);
        out
    } else {
        match doodad_hull_parked(model) {
            Some(Some(hull)) => {
                if hull.is_empty() {
                    GoHull::Nothing
                } else {
                    GoHull::Some(hull)
                }
            }
            Some(None) => GoHull::Nothing,
            None if spent => GoHull::Later,
            None => {
                let Some(chain) = chain.as_mut() else {
                    return GoHull::Later;
                };
                let hull = m2_collision_hull(chain, model);
                doodad_hull_park(model, hull.clone());
                match hull {
                    Some(h) if !h.is_empty() => GoHull::Some(h),
                    _ => GoHull::Nothing,
                }
            }
        }
    }
}

fn mover_go_slot_id(seq: u32) -> u64 {
    ((seq as u64) << 2) | 3
}

pub(crate) struct GoItem {
    pub guid: u64,
    pub pos: [f32; 3],
    pub quat: [f32; 4],
    pub scale: f32,
    pub model: String,
}

fn mover_go_mesh(
    col: &benilla_formats::CollisionMesh,
    pos: [f32; 3],
    quat: [f32; 4],
    scale: f32,
) -> Option<MoverMesh> {
    let mut mesh = MoverMesh {
        layer: 0,
        verts: Vec::with_capacity(col.positions.len()),
        tris: Vec::with_capacity(col.indices.len() / 3),
    };
    for p in &col.positions {
        let r = crate::q_rot(quat, *p);
        mesh.verts.push([
            r[0] * scale + pos[0],
            r[1] * scale + pos[1],
            r[2] * scale + pos[2],
        ]);
    }
    for t in col.indices.chunks_exact(3) {
        mesh.tris.push([t[0], t[1], t[2]]);
    }
    (!mesh.tris.is_empty()).then_some(mesh)
}

/// 一份 placement 的面：模型的原生行走碰撞集合（`load_wmo_collision_tris`，与 tile 的 grid
/// 折叠同一个来源、同一份 cache）套上 MODF 位姿。模型的集合还没进 cache 时返回 `None`，
/// 下一帧再试：不为装一块面在这一帧去读 MPQ。
fn mover_wmo_mesh(
    b: &WmoBlock,
    cache: &HashMap<String, benilla_formats::CollisionMesh>,
) -> Option<MoverMesh> {
    let col = cache.get(&b.model)?;
    let mut mesh = MoverMesh {
        layer: 0,
        verts: Vec::with_capacity(col.positions.len()),
        tris: Vec::with_capacity(col.indices.len() / 3),
    };
    for p in &col.positions {
        let r = crate::q_rot(b.quat, *p);
        mesh.verts
            .push([r[0] + b.base[0], r[1] + b.base[1], r[2] + b.base[2]]);
    }
    for t in col.indices.chunks_exact(3) {
        mesh.tris.push([t[0], t[1], t[2]]);
    }
    (!mesh.tris.is_empty()).then_some(mesh)
}

impl TileCol {
    /// Bytes this tile's collision really holds: the grid cells and the
    /// triangles in them, plus the placements they were folded from. The
    /// collision cache budgets against this rather than the tile count, so one
    /// city tile's hundred thousand triangles cannot carry the whole ring's
    /// worth of plains tiles out of the heap.
    pub(crate) fn bytes(&self) -> usize {
        use std::mem::{size_of, size_of_val};

        fn cells<T>(v: &[Vec<T>]) -> usize {
            size_of_val(v)
                + v.iter()
                    .map(|c| size_of::<Vec<T>>() + c.capacity() * size_of::<T>())
                    .sum::<usize>()
        }
        fn holds<T>(v: &[T]) -> usize {
            size_of_val(v) + v.len() * size_of::<T>()
        }
        size_of::<Self>()
            + cells(&self.buckets)
            + cells(&self.wmo_cells)
            + cells(&self.cam_cells)
            + cells(&self.doodad_cells)
            + holds(&self.wmos)
            + holds(&self.doodads)
            + holds(&self.liquids)
            + holds(&self.wmo_liquids)
            + holds(&self.modd)
            + holds(&self.wmo_world)
            + holds(&self.cam_world)
    }

    fn new() -> Self {
        Self {
            buckets: (0..256).map(|_| Vec::new()).collect(),
            terrain_cells: (0..256)
                .map(|_| [TERRAIN_UNINDEXED; TERRAIN_CELLS + 1])
                .collect(),
            wmo_cells: (0..(WMO_GRID * WMO_GRID) as usize)
                .map(|_| Vec::new())
                .collect(),
            cam_cells: (0..(WMO_GRID * WMO_GRID) as usize)
                .map(|_| Vec::new())
                .collect(),
            doodad_cells: (0..(WMO_GRID * WMO_GRID) as usize)
                .map(|_| Vec::new())
                .collect(),
            wmos: Vec::new(),
            doodads: Vec::new(),
            liquids: Vec::new(),
            wmo_liquids: Vec::new(),
            wmo_ready: false,
            wmo_inst: 0,
            wmo_tri: 0,
            wmo_vtx: 0,
            wmo_world: Vec::new(),
            cam_inst: 0,
            cam_tri: 0,
            cam_vtx: 0,
            cam_world: Vec::new(),
            cam_ready: false,
            wmo_mliq: 0,
            doodad_next: 0,
            modd: Vec::new(),
            modd_next: 0,
            modd_done: false,
        }
    }

    /// Cell of a world point on the terrain fan grid, as an absolute index whose
    /// low three bits name the cell inside its chunk. The same function keys a
    /// triangle's box at index time, so which run a probe reads follows from
    /// geometry alone: a triangle containing the point always has its box in the
    /// point's cell.
    fn terrain_cell(x: f32, y: f32) -> usize {
        let ax = ((17066.666 - x) / TERRAIN_CELL).floor() as i32;
        let ay = ((17066.666 - y) / TERRAIN_CELL).floor() as i32;
        (ax.rem_euclid(TERRAIN_CELL_AXIS) * TERRAIN_CELL_AXIS
            + ay.rem_euclid(TERRAIN_CELL_AXIS)) as usize
    }

    /// The cell a triangle's own XY box lies in, or [`TERRAIN_TAIL`] when it
    /// crosses a border - which is every fence quad and nothing the ADT fans emit.
    fn terrain_cell_of(t: &Tri) -> usize {
        let minx = t.v[0][0].min(t.v[1][0]).min(t.v[2][0]) + TERRAIN_CELL_INSET;
        let maxx = t.v[0][0].max(t.v[1][0]).max(t.v[2][0]) - TERRAIN_CELL_INSET;
        let miny = t.v[0][1].min(t.v[1][1]).min(t.v[2][1]) + TERRAIN_CELL_INSET;
        let maxy = t.v[0][1].max(t.v[1][1]).max(t.v[2][1]) - TERRAIN_CELL_INSET;
        if Self::terrain_cell(maxx, maxy) != Self::terrain_cell(minx, miny) {
            return TERRAIN_TAIL;
        }
        Self::terrain_cell(maxx, maxy)
    }

    /// Sort each chunk's terrain triangles by [`Self::terrain_cell_of`] and record
    /// where the runs start, so a point probe reads the handful of fans of its own
    /// cell instead of the chunk's whole list. The emission order is already
    /// cell-major, so this is a pass over the bucket, not a real sort.
    fn index_terrain_cells(&mut self) {
        for b in 0..self.buckets.len() {
            let (bucket, cells) = (&mut self.buckets[b], &mut self.terrain_cells[b]);
            if bucket.is_empty() || bucket.len() > u16::MAX as usize {
                continue;
            }
            bucket.sort_by_key(|t| Self::terrain_cell_of(t));
            let mut i = 0usize;
            for (c, start) in cells.iter_mut().enumerate() {
                *start = i as u16;
                if c < TERRAIN_CELLS {
                    while i < bucket.len() && Self::terrain_cell_of(&bucket[i]) == c {
                        i += 1;
                    }
                }
            }
        }
    }

    /// Tile-local grid coordinate of a world point (`WMO_MARGIN` outside the
    /// tile is still inside the grid). Grid X follows world Y and grid Y
    /// follows world X, as `world_to_chunk` names its axes.
    fn wmo_local(tx: i32, ty: i32, x: f32, y: f32) -> (i32, i32) {
        let gx = ((17066.666 - y) / WMO_CELL).floor() as i128;
        let gy = ((17066.666 - x) / WMO_CELL).floor() as i128;
        let lx = gx
            .saturating_sub(i128::from(tx) * 32)
            .saturating_add(i128::from(WMO_MARGIN));
        let ly = gy
            .saturating_sub(i128::from(ty) * 32)
            .saturating_add(i128::from(WMO_MARGIN));
        (
            lx.clamp(i128::from(i32::MIN), i128::from(i32::MAX)) as i32,
            ly.clamp(i128::from(i32::MIN), i128::from(i32::MAX)) as i32,
        )
    }

    /// Cell index of a world point, `None` outside this tile's grid.
    fn wmo_cell(tx: i32, ty: i32, x: f32, y: f32) -> Option<usize> {
        let (lx, ly) = Self::wmo_local(tx, ty, x, y);
        if !(0..WMO_GRID).contains(&lx) || !(0..WMO_GRID).contains(&ly) {
            return None;
        }
        Some((ly * WMO_GRID + lx) as usize)
    }

    /// Every grid cell a triangle's XY bounds overlap, clamped to the grid.
    fn wmo_span(tx: i32, ty: i32, t: &Tri) -> (i32, i32, i32, i32) {
        let (ax, ay, bx, by) = Self::wmo_bounds_local(tx, ty, t);
        (
            ax.min(bx).clamp(0, WMO_GRID - 1),
            ay.min(by).clamp(0, WMO_GRID - 1),
            ax.max(bx).clamp(0, WMO_GRID - 1),
            ay.max(by).clamp(0, WMO_GRID - 1),
        )
    }

    /// The same range, `None` when the triangle lies wholly outside the grid:
    /// a triangle from a far placement is dropped, not clamped into the border
    /// cell, whose query would then scan every dropped triangle.
    fn wmo_span_in_grid(tx: i32, ty: i32, t: &Tri) -> Option<(i32, i32, i32, i32)> {
        let (ax, ay, bx, by) = Self::wmo_bounds_local(tx, ty, t);
        let (x0, x1) = (ax.min(bx), ax.max(bx));
        let (y0, y1) = (ay.min(by), ay.max(by));
        if x1 < 0 || y1 < 0 || x0 >= WMO_GRID || y0 >= WMO_GRID {
            return None;
        }
        Some((
            x0.clamp(0, WMO_GRID - 1),
            y0.clamp(0, WMO_GRID - 1),
            x1.clamp(0, WMO_GRID - 1),
            y1.clamp(0, WMO_GRID - 1),
        ))
    }

    /// Grid coordinates of a triangle's XY bounds, unclamped.
    fn wmo_bounds_local(tx: i32, ty: i32, t: &Tri) -> (i32, i32, i32, i32) {
        let minx = t.v[0][0].min(t.v[1][0]).min(t.v[2][0]);
        let maxx = t.v[0][0].max(t.v[1][0]).max(t.v[2][0]);
        let miny = t.v[0][1].min(t.v[1][1]).min(t.v[2][1]);
        let maxy = t.v[0][1].max(t.v[1][1]).max(t.v[2][1]);
        let (ax, ay) = Self::wmo_local(tx, ty, minx, miny);
        let (bx, by) = Self::wmo_local(tx, ty, maxx, maxy);
        (ax, ay, bx, by)
    }
}

/// Bake WMO walking triangles + MLIQ surfaces into the tile's grid, one
/// budgeted slice per tick. A city tile's floors are tens of thousands of
/// triangles and folding them all in one tick was a 38-47 ms frame on the
/// tick the body adopted the tile; the cursor resumes next tick.
/// Returns true when this step contributed geometry (the caller then re-snaps
/// the body so it does not start under a floor).
fn build_wmo_collision_step(
    t: &mut TileCol,
    tx: i32,
    ty: i32,
    chain: &mut benilla_formats::Chain,
    cache: &mut HashMap<String, benilla_formats::CollisionMesh>,
    budget: std::time::Duration,
) -> bool {
    let start = std::time::Instant::now();
    let mut built = false;
    while t.wmo_inst < t.wmos.len() {
        let model = t.wmos[t.wmo_inst].model.clone();
        if !cache.contains_key(&model) {
            // The tile worker parks this model's collision mesh beside the
            // tile; a parse here runs on the tick that adopts the tile, so it
            // waits for a fresh slice instead of overrunning the budget.
            let mesh = match wmo_collision_take(&model) {
                Some(m) => m,
                None => {
                    if start.elapsed() >= budget {
                        break;
                    }
                    match benilla_formats::load_wmo_collision_tris(chain, &model) {
                        Ok(m) => m,
                        // 载入失败与模型本就无面记同一张账：一份空集合（相机那一叠
                        // 已经这么办，`unwrap_or_default`）。跳过而不入账，下面按
                        // placement 的账就永远等一份不会来的面。
                        Err(_) => Default::default(),
                    }
                }
            };
            cache.insert(model.clone(), mesh);
        }
        let total = cache[&model].indices.len() / 3;
        if total == 0 || cache[&model].positions.is_empty() {
            t.wmo_inst += 1;
            t.wmo_tri = 0;
            t.wmo_vtx = 0;
            t.wmo_world.clear();
            continue;
        }
        // Start the instance: transform its vertices once, in slices (a city
        // WMO runs to tens of thousands), then fold its triangles in chunks.
        if t.wmo_tri == 0 {
            let mesh = &cache[&model];
            if t.wmo_vtx == 0 {
                t.wmo_world.clear();
                t.wmo_world.reserve(mesh.positions.len());
            }
            let (q, base) = {
                let inst = &t.wmos[t.wmo_inst];
                (placement_quat(inst.rotation), inst.position)
            };
            let end = (t.wmo_vtx + 4096).min(mesh.positions.len());
            for p in &mesh.positions[t.wmo_vtx..end] {
                let r = q_rot(q, *p);
                t.wmo_world
                    .push([r[0] + base[0], r[1] + base[1], r[2] + base[2]]);
            }
            t.wmo_vtx = end;
            if t.wmo_vtx < mesh.positions.len() {
                break; // more vertices next tick
            }
        }
        let mut i = t.wmo_tri;
        {
            let world = &t.wmo_world;
            let mesh = &cache[&model];
            let cells = &mut t.wmo_cells;
            while i < total {
                let mesh_i = &mesh.indices[i * 3..i * 3 + 3];
                let (a, b, c) = (mesh_i[0] as usize, mesh_i[1] as usize, mesh_i[2] as usize);
                let (Some(&va), Some(&vb), Some(&vc)) = (world.get(a), world.get(b), world.get(c))
                else {
                    i += 1;
                    continue;
                };
                let tri_c = Tri::new(va, vb, vc);
                let (x0, y0, x1, y1) = TileCol::wmo_span(tx, ty, &tri_c);
                for ly in y0..=y1 {
                    for lx in x0..=x1 {
                        cells[(ly * WMO_GRID + lx) as usize].push(tri_c);
                    }
                }
                built = true;
                i += 1;
                if i % 128 == 0 && start.elapsed() >= budget {
                    break;
                }
            }
        }
        t.wmo_tri = i;
        if i < total {
            break; // budget spent mid-instance
        }
        t.wmo_inst += 1;
        t.wmo_tri = 0;
        t.wmo_vtx = 0;
        t.wmo_world.clear();
        if start.elapsed() >= budget {
            break;
        }
    }
    if t.wmo_inst >= t.wmos.len() && !t.wmo_ready {
        // WMO MLIQ: the canals' and fountains' water, model space + placement
        // (a rotation-safe query, so an arbitrary yaw still samples). The
        // worker parks each model's groups, so this is a cache hit in the
        // normal path; a tile nobody prefetched reads one model here.
        let mliq = std::time::Instant::now();
        while t.wmo_mliq < t.wmos.len() {
            if mliq.elapsed() >= budget {
                break;
            }
            let inst = t.wmos[t.wmo_mliq].clone();
            let key = crate::wmo_key(&inst.model);
            let meshes = match crate::wmo_liquid_lookup(&key) {
                Some(m) => m,
                None => {
                    let meshes = std::sync::Arc::new(crate::read_wmo_group_liquids(
                        Some(&mut *chain),
                        &inst.model,
                    ));
                    crate::wmo_liquid_store(&key, meshes.clone());
                    meshes
                }
            };
            for m in meshes.iter() {
                t.wmo_liquids.push((inst.clone(), m.clone()));
            }
            t.wmo_mliq += 1;
        }
        if t.wmo_mliq >= t.wmos.len() {
            t.wmo_ready = true;
            t.wmo_world = Vec::new();
        }
    }
    // The camera's own set: every face but `NOCAMCOLLIDE`, `DETAIL` included
    // (`benilla-assets`' `collision_camera`), folded on the same budget. It runs
    // after the floor set so the body's spawn snap is never delayed by it, and
    // `boom_hit` keeps reading `wmo_cells` until `cam_ready` latches.
    while t.cam_inst < t.wmos.len() {
        let model = t.wmos[t.cam_inst].model.clone();
        let key = format!("cam:{model}");
        if !cache.contains_key(&key) {
            if start.elapsed() >= budget {
                break;
            }
            let mesh = wmo_camera_take(&model).unwrap_or_else(|| {
                benilla_formats::load_wmo_camera_tris(chain, &model).unwrap_or_default()
            });
            cache.insert(key.clone(), mesh);
        }
        let total = cache[&key].indices.len() / 3;
        if total == 0 || cache[&key].positions.is_empty() {
            t.cam_inst += 1;
            t.cam_tri = 0;
            t.cam_vtx = 0;
            t.cam_world.clear();
            continue;
        }
        if t.cam_tri == 0 {
            let mesh = &cache[&key];
            if t.cam_vtx == 0 {
                t.cam_world.clear();
                t.cam_world.reserve(mesh.positions.len());
            }
            let (q, base) = {
                let inst = &t.wmos[t.cam_inst];
                (placement_quat(inst.rotation), inst.position)
            };
            let end = (t.cam_vtx + 4096).min(mesh.positions.len());
            for p in &mesh.positions[t.cam_vtx..end] {
                let r = q_rot(q, *p);
                t.cam_world
                    .push([r[0] + base[0], r[1] + base[1], r[2] + base[2]]);
            }
            t.cam_vtx = end;
            if t.cam_vtx < mesh.positions.len() {
                break;
            }
        }
        let mut i = t.cam_tri;
        {
            let world = &t.cam_world;
            let mesh = &cache[&key];
            let cells = &mut t.cam_cells;
            while i < total {
                let mesh_i = &mesh.indices[i * 3..i * 3 + 3];
                let (a, b, c) = (mesh_i[0] as usize, mesh_i[1] as usize, mesh_i[2] as usize);
                let (Some(&va), Some(&vb), Some(&vc)) = (world.get(a), world.get(b), world.get(c))
                else {
                    i += 1;
                    continue;
                };
                let tri_c = Tri::new(va, vb, vc);
                let (x0, y0, x1, y1) = TileCol::wmo_span(tx, ty, &tri_c);
                for ly in y0..=y1 {
                    for lx in x0..=x1 {
                        cells[(ly * WMO_GRID + lx) as usize].push(tri_c);
                    }
                }
                i += 1;
                if i % 128 == 0 && start.elapsed() >= budget {
                    break;
                }
            }
        }
        t.cam_tri = i;
        if i < total {
            break;
        }
        t.cam_inst += 1;
        t.cam_tri = 0;
        t.cam_vtx = 0;
        t.cam_world.clear();
        if start.elapsed() >= budget {
            break;
        }
    }
    if t.cam_inst >= t.wmos.len() {
        t.cam_ready = true;
        t.cam_world = Vec::new();
    }
    built
}

/// The liquid surface height under (x, y) in one liquid mesh, sampled
/// bilinearly over the containing cell as the client does.
/// `None` outside the mesh or over a dry cell.
///
/// The cell axes are taken from the vertex grid itself (vertex 0 to vertex 1
/// along the columns, vertex 0 to vertex `cols` along the rows), so the ADT's
/// south/east stepping grid and the WMO's north/west stepping one both sample
/// correctly, in any placement rotation.
fn liquid_height(m: &benilla_formats::LiquidMesh, x: f32, y: f32) -> Option<f32> {
    let cols = m.grid[0] as usize;
    let rows = m.grid[1] as usize;
    if cols < 2 || rows < 2 || m.positions.len() < cols * rows {
        return None;
    }
    let p0 = m.positions[0];
    let pc = m.positions[1];
    let pr = m.positions[cols];
    let proj = |v: [f32; 3]| -> f32 {
        let (dx, dy) = (x - p0[0], y - p0[1]);
        let (ax, ay) = (v[0] - p0[0], v[1] - p0[1]);
        let len2 = ax * ax + ay * ay;
        if len2 < 1.0e-9 {
            return -1.0;
        }
        (dx * ax + dy * ay) / len2
    };
    let (fc, fr) = (proj(pc), proj(pr));
    if fr < 0.0 || fc < 0.0 {
        return None;
    }
    let (row, col) = (fr.floor(), fc.floor());
    let (row, col) = (row as usize, col as usize);
    if row + 1 >= rows || col + 1 >= cols {
        return None;
    }
    if !m.wet[row * (cols - 1) + col] {
        return None;
    }
    let (u, v) = (fr - row as f32, fc - col as f32);
    let tl = m.positions[row * cols + col][2];
    let tr = m.positions[row * cols + col + 1][2];
    let bl = m.positions[(row + 1) * cols + col][2];
    let br = m.positions[(row + 1) * cols + col + 1][2];
    Some(tl * (1.0 - u) * (1.0 - v) + tr * (1.0 - u) * v + bl * u * (1.0 - v) + br * u * v)
}

/// Ray/triangle intersection (Möller-Trumbore, both faces): the ray length to
/// the hit, if any.
fn ray_tri(o: [f32; 3], d: [f32; 3], t: &Tri) -> Option<f32> {
    let [a, b, c] = t.v;
    let e1 = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
    let e2 = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
    let cross = |u: [f32; 3], v: [f32; 3]| {
        [
            u[1] * v[2] - u[2] * v[1],
            u[2] * v[0] - u[0] * v[2],
            u[0] * v[1] - u[1] * v[0],
        ]
    };
    let dot = |u: [f32; 3], v: [f32; 3]| u[0] * v[0] + u[1] * v[1] + u[2] * v[2];
    let pv = cross(d, e2);
    let det = dot(e1, pv);
    if det.abs() < 1.0e-8 {
        return None; // parallel
    }
    let inv = 1.0 / det;
    let tv = [o[0] - a[0], o[1] - a[1], o[2] - a[2]];
    let u = dot(tv, pv) * inv;
    if !(0.0..=1.0).contains(&u) {
        return None;
    }
    let qv = cross(tv, e1);
    let v = dot(d, qv) * inv;
    if v < 0.0 || u + v > 1.0 {
        return None;
    }
    let dist = dot(e2, qv) * inv;
    (dist > 1.0e-4).then_some(dist)
}

/// Keep the nearer of two candidate hit distances, within `max`.
fn keep_nearest(best: &mut Option<f32>, d: Option<f32>, max: f32) {
    if let Some(d) = d {
        if d <= max && best.map_or(true, |b| d < b) {
            *best = Some(d);
        }
    }
}

/// Slab test: does the segment `a..b` touch the axis-aligned box `mn..mx`?
fn segment_hits_box(a: [f32; 3], b: [f32; 3], mn: [f32; 3], mx: [f32; 3]) -> bool {
    let (mut t0, mut t1) = (0.0f32, 1.0f32);
    for k in 0..3 {
        let d = b[k] - a[k];
        if d.abs() < 1.0e-9 {
            if a[k] < mn[k] || a[k] > mx[k] {
                return false;
            }
        } else {
            let inv = 1.0 / d;
            let mut ta = (mn[k] - a[k]) * inv;
            let mut tb = (mx[k] - a[k]) * inv;
            if ta > tb {
                std::mem::swap(&mut ta, &mut tb);
            }
            t0 = t0.max(ta);
            t1 = t1.min(tb);
            if t0 > t1 {
                return false;
            }
        }
    }
    true
}

/// The distance along `d` (a unit vector) at which the probe sphere of radius
/// `r`, starting at `o`, first touches `t`, within `max` - the query
/// `benilla-world`'s `cast_camera` asks `parry`: a ball swept against the
/// triangle, not a ray. A ray misses a wall it passes beside; the ball grazes
/// its edge, which is the "turning against a wall" frame the eye has to stop on.
///
/// `f(s) = |o + s*d - closest_on_tri(o + s*d)|² - r²` is convex (squared
/// distance to a convex set), so the first crossing is found in two steps: when
/// the ray itself crosses the face the hit is a bisection on `[0, ray_t]`;
/// otherwise a ternary search over the boom finds the closest approach and a
/// bisection finds the crossing before it.
///
/// An origin that already overlaps the ball is the reference's
/// `ignore_origin_penetration` case (`avian3d` `move_and_slide.rs:798-800`,
/// `shape_caster.rs:255-261`): the cast keeps going while the boom will
/// eventually free the ball from the face, and only stops at `0` when the whole
/// arm stays inside the penetration. Without that split a head grazing a camera
/// face (a WMO DETAIL face the walk capsule skips) pins the eye to the head for
/// as long as the player stands there - the arm never gets out.
fn sphere_hit(o: [f32; 3], d: [f32; 3], t: &Tri, r: f32, max: f32) -> Option<f32> {
    let f = |s: f32| {
        let p = [o[0] + d[0] * s, o[1] + d[1] * s, o[2] + d[2] * s];
        let q = closest_on_tri(p, t);
        let dx = p[0] - q[0];
        let dy = p[1] - q[1];
        let dz = p[2] - q[2];
        dx * dx + dy * dy + dz * dz - r * r
    };
    if f(0.0) <= 0.0 {
        // parry discards a t = 0 impact only while the cast is *separating* from
        // the face at the origin (`stop_at_penetration: false`,
        // `shape_cast.rs:115-118`), which is the reference's camera sweep
        // (`avian3d` `move_and_slide.rs:798-800`). Moving away the arm keeps
        // going - a head grazing a surface still casts outward - while a boom
        // driving into the face stays at the head.
        let q = closest_on_tri(o, t);
        let out = [o[0] - q[0], o[1] - q[1], o[2] - q[2]];
        let sep = if out[0] * out[0] + out[1] * out[1] + out[2] * out[2] > 1.0e-12 {
            out[0] * d[0] + out[1] * d[1] + out[2] * d[2]
        } else {
            // Centre exactly on the face: the outward direction is the triangle's
            // own normal, as parry's contact normal is there.
            t.n[0] * d[0] + t.n[1] * d[1] + t.n[2] * d[2]
        };
        return if sep > 0.0 { None } else { Some(0.0) };
    }
    // A face the ray crosses: the sphere touched it earlier, still on the ray.
    if let Some(t_ray) = ray_tri(o, d, t) {
        if t_ray <= max {
            let (mut lo, mut hi) = (0.0f32, t_ray);
            for _ in 0..18 {
                let mid = (lo + hi) * 0.5;
                if f(mid) <= 0.0 {
                    hi = mid;
                } else {
                    lo = mid;
                }
            }
            return Some(hi);
        }
    }
    // No crossing: the boom can still graze the face. Reject by the segment's
    // distance to the triangle before spending the search on it.
    let end = [o[0] + d[0] * max, o[1] + d[1] * max, o[2] + d[2] * max];
    let (mut mn, mut mx) = ([f32::MAX; 3], [f32::MIN; 3]);
    for v in &t.v {
        for k in 0..3 {
            mn[k] = mn[k].min(v[k] - r);
            mx[k] = mx[k].max(v[k] + r);
        }
    }
    if !segment_hits_box(o, end, mn, mx) {
        return None;
    }
    let (p, q, inside) = capsule_tri_closest(o, end, t);
    if !inside {
        let dx = p[0] - q[0];
        let dy = p[1] - q[1];
        let dz = p[2] - q[2];
        if dx * dx + dy * dy + dz * dz >= r * r {
            return None;
        }
    }
    let (mut lo, mut hi) = (0.0f32, max);
    for _ in 0..18 {
        let m1 = lo + (hi - lo) / 3.0;
        let m2 = hi - (hi - lo) / 3.0;
        if f(m1) < f(m2) {
            hi = m2;
        } else {
            lo = m1;
        }
    }
    let t_min = (lo + hi) * 0.5;
    if f(t_min) > 0.0 {
        return None;
    }
    let (mut lo, mut hi) = (0.0f32, t_min);
    for _ in 0..18 {
        let mid = (lo + hi) * 0.5;
        if f(mid) <= 0.0 {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    Some(hi)
}

/// Closest point on a triangle to `p` (Ericson's barycentric regions).
fn closest_on_tri(p: [f32; 3], t: &Tri) -> [f32; 3] {
    let [a, b, c] = t.v;
    let sub = |u: [f32; 3], v: [f32; 3]| [u[0] - v[0], u[1] - v[1], u[2] - v[2]];
    let dot = |u: [f32; 3], v: [f32; 3]| u[0] * v[0] + u[1] * v[1] + u[2] * v[2];
    let ab = sub(b, a);
    let ac = sub(c, a);
    let ap = sub(p, a);
    let d1 = dot(ab, ap);
    let d2 = dot(ac, ap);
    if d1 <= 0.0 && d2 <= 0.0 {
        return a;
    }
    let bp = sub(p, b);
    let d3 = dot(ab, bp);
    let d4 = dot(ac, bp);
    if d3 >= 0.0 && d4 <= d3 {
        return b;
    }
    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        let v = d1 / (d1 - d3);
        return [a[0] + ab[0] * v, a[1] + ab[1] * v, a[2] + ab[2] * v];
    }
    let cp = sub(p, c);
    let d5 = dot(ab, cp);
    let d6 = dot(ac, cp);
    if d6 >= 0.0 && d5 <= d6 {
        return c;
    }
    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        let w = d2 / (d2 - d6);
        return [a[0] + ac[0] * w, a[1] + ac[1] * w, a[2] + ac[2] * w];
    }
    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
        let w = (d4 - d3) / ((d4 - d3) + (d5 - d6));
        return [
            b[0] + (c[0] - b[0]) * w,
            b[1] + (c[1] - b[1]) * w,
            b[2] + (c[2] - b[2]) * w,
        ];
    }
    let denom = 1.0 / (va + vb + vc);
    let v = vb * denom;
    let w = vc * denom;
    [
        a[0] + ab[0] * v + ac[0] * w,
        a[1] + ab[1] * v + ac[1] * w,
        a[2] + ab[2] * v + ac[2] * w,
    ]
}

/// A face the horizontal sweep meets, in the reference's shape-cast terms
/// (`benilla-world::collision::one_sided::cast_move`): how far the axis may
/// travel before the capsule touches it, the face's own normal, and its top
/// for the step-up certificate. There is no depenetration - the reference's
/// resolver is a sweep with no push-out, so a body inside geometry walks out
/// through the faces wound away from it rather than being shoved sideways.
struct WallContact {
    /// Travel along the sweep to contact (yd, >= 0).
    dist: f32,
    /// Unit horizontal face normal, out of the solid.
    n: [f32; 2],
    /// The face's highest vertex, for the step-up certificate.
    top: f32,
}

/// The reference's `steep_contact_shear` (`benilla-app`'s `mover.rs:677`) for a
/// horizontal travel: with the contact's 3D normal `n` and a travel that has no
/// vertical part, `v - (v·n / |n_xy|²)·n_xy` is the same shear on the unit
/// horizontal normal kept here. A contact the motion is already leaving is not
/// this response's business, and only a steep face gets one - the wall sweep
/// reports nothing else (`one_sided.rs:86`, floors and ceilings are the vertical
/// mover's).
fn shear_steep_contact(vel: &mut [f32; 2], n: [f32; 2]) {
    let nv = n[0] * vel[0] + n[1] * vel[1];
    if nv >= 0.0 {
        return;
    }
    vel[0] -= nv * n[0];
    vel[1] -= nv * n[1];
}

/// Keep the slide's plane set the way avian prunes it inside
/// `move_and_slide`: a normal within `COS_5_DEGREES` of one already kept is not
/// a new constraint, and of those two the more blocking one (the smaller
/// `n·v`) is the one that stays. Beyond `max_planes` the set simply stops
/// growing.
fn push_slide_plane(planes: &mut Vec<[f32; 2]>, n: [f32; 2], vel: [f32; 2]) {
    let into = |m: [f32; 2]| m[0] * vel[0] + m[1] * vel[1];
    for existing in planes.iter_mut() {
        if n[0] * existing[0] + n[1] * existing[1] >= SLIDE_PLANE_SIMILARITY {
            if into(n) < into(*existing) {
                *existing = n;
            }
            return;
        }
    }
    if planes.len() < SLIDE_MAX_PLANES {
        planes.push(n);
    }
}

/// avian's `project_velocity` for a horizontal travel: the direction closest to
/// `v` that points into none of the planes. In 2D the candidates are `v` itself,
/// `v` projected onto one plane, or the apex - avian's edge case degenerates to
/// the apex, which is why a body with two faces shut against it stops instead
/// of jittering between them.
fn project_travel_2d(v: [f32; 2], planes: &[[f32; 2]]) -> [f32; 2] {
    if planes.is_empty() {
        return v;
    }
    let inside = |w: [f32; 2]| {
        planes
            .iter()
            .all(|n| n[0] * w[0] + n[1] * w[1] >= -SLIDE_DOT_EPSILON)
    };
    if inside(v) {
        return v;
    }
    let mut best = [0.0f32; 2];
    let mut best_d2 = f32::INFINITY;
    for n in planes {
        let nv = n[0] * v[0] + n[1] * v[1];
        if nv >= -SLIDE_DOT_EPSILON {
            continue;
        }
        let p = [v[0] - nv * n[0], v[1] - nv * n[1]];
        let d2 = (p[0] - v[0]) * (p[0] - v[0]) + (p[1] - v[1]) * (p[1] - v[1]);
        if d2 < best_d2 && inside(p) {
            best_d2 = d2;
            best = p;
        }
    }
    if best_d2.is_finite() {
        best
    } else {
        [0.0, 0.0]
    }
}

/// A contact of the capsule swept straight up or down (`Player::capsule_sweep_z`).
struct VerticalHit {
    /// Travel along the sweep to contact (yd, >= 0).
    dist: f32,
    /// The face's own world up component.
    nz: f32,
}

/// Closest points between segments `p1-q1` and `p2-q2` (Ericson).
fn closest_seg_seg(p1: [f32; 3], q1: [f32; 3], p2: [f32; 3], q2: [f32; 3]) -> ([f32; 3], [f32; 3]) {
    let sub = |u: [f32; 3], v: [f32; 3]| [u[0] - v[0], u[1] - v[1], u[2] - v[2]];
    let dot = |u: [f32; 3], v: [f32; 3]| u[0] * v[0] + u[1] * v[1] + u[2] * v[2];
    let d1 = sub(q1, p1);
    let d2 = sub(q2, p2);
    let r = sub(p1, p2);
    let a = dot(d1, d1);
    let e = dot(d2, d2);
    let f = dot(d2, r);
    let eps = 1.0e-9;
    let (s, t);
    if a <= eps && e <= eps {
        return (p1, p2);
    }
    if a <= eps {
        s = 0.0;
        t = (f / e).clamp(0.0, 1.0);
    } else {
        let c = dot(d1, r);
        if e <= eps {
            t = 0.0;
            s = (-c / a).clamp(0.0, 1.0);
        } else {
            let b = dot(d1, d2);
            let denom = a * e - b * b;
            let mut ss = if denom.abs() > eps {
                ((b * f - c * e) / denom).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let mut tt = (b * ss + f) / e;
            if tt < 0.0 {
                tt = 0.0;
                ss = (-c / a).clamp(0.0, 1.0);
            } else if tt > 1.0 {
                tt = 1.0;
                ss = ((b - c) / a).clamp(0.0, 1.0);
            }
            s = ss;
            t = tt;
        }
    }
    (
        [p1[0] + d1[0] * s, p1[1] + d1[1] * s, p1[2] + d1[2] * s],
        [p2[0] + d2[0] * t, p2[1] + d2[1] * t, p2[2] + d2[2] * t],
    )
}

/// Whether `p`, known to lie on the triangle's plane, is inside it.
fn on_tri(p: [f32; 3], t: &Tri) -> bool {
    let sub = |u: [f32; 3], v: [f32; 3]| [u[0] - v[0], u[1] - v[1], u[2] - v[2]];
    let cross = |u: [f32; 3], v: [f32; 3]| {
        [
            u[1] * v[2] - u[2] * v[1],
            u[2] * v[0] - u[0] * v[2],
            u[0] * v[1] - u[1] * v[0],
        ]
    };
    let dot = |u: [f32; 3], v: [f32; 3]| u[0] * v[0] + u[1] * v[1] + u[2] * v[2];
    let e = |i: usize, j: usize| cross(sub(t.v[j], t.v[i]), sub(p, t.v[i]));
    dot(e(0, 1), t.n) >= -1.0e-6 && dot(e(1, 2), t.n) >= -1.0e-6 && dot(e(2, 0), t.n) >= -1.0e-6
}

/// Closest pair between the capsule's axis segment `a-b` and the triangle.
/// Returns (axis point, surface point, axis crosses the face). The crossing
/// arm is what catches a vertical capsule standing in a near-vertical wall,
/// where every endpoint/edge pair is farther than the radius.
fn capsule_tri_closest(a: [f32; 3], b: [f32; 3], t: &Tri) -> ([f32; 3], [f32; 3], bool) {
    let sub = |u: [f32; 3], v: [f32; 3]| [u[0] - v[0], u[1] - v[1], u[2] - v[2]];
    let dot = |u: [f32; 3], v: [f32; 3]| u[0] * v[0] + u[1] * v[1] + u[2] * v[2];
    let mut best_p = a;
    let mut best_q = closest_on_tri(a, t);
    let mut best_d2 = {
        let d = sub(best_p, best_q);
        dot(d, d)
    };
    let mut consider = |p: [f32; 3], q: [f32; 3]| {
        let d = sub(p, q);
        let d2 = dot(d, d);
        if d2 < best_d2 {
            best_d2 = d2;
            best_p = p;
            best_q = q;
        }
    };
    consider(b, closest_on_tri(b, t));
    for i in 0..3 {
        let v = t.v[i];
        let p = {
            let ab = sub(b, a);
            let len2 = dot(ab, ab);
            if len2 <= 1.0e-12 {
                a
            } else {
                let s = (dot(sub(v, a), ab) / len2).clamp(0.0, 1.0);
                [a[0] + ab[0] * s, a[1] + ab[1] * s, a[2] + ab[2] * s]
            }
        };
        consider(p, v);
        let (p2, q2) = closest_seg_seg(a, b, t.v[i], t.v[(i + 1) % 3]);
        consider(p2, q2);
    }
    // The axis crossing the face: full-radius overlap, pushed along the authored
    // winding. `a` is at the feet and `b` at the shoulders, so a floor cannot
    // reach here (the caller's band filter has already dropped it).
    let n = t.n;
    if n[0] * n[0] + n[1] * n[1] + n[2] * n[2] > 0.5 {
        let ab = sub(b, a);
        let denom = dot(n, ab);
        if denom.abs() > 1.0e-9 {
            let s = dot(n, sub(t.v[0], a)) / denom;
            if (0.0..=1.0).contains(&s) {
                let p = [a[0] + ab[0] * s, a[1] + ab[1] * s, a[2] + ab[2] * s];
                if on_tri(p, t) {
                    return (p, p, true);
                }
            }
        }
    }
    (best_p, best_q, false)
}

/// Input held this frame (axes -1..1, buttons as 0/1).
#[derive(Default)]
struct Input {
    forward: f32,
    strafe: f32,
    /// The keyboard turn axis, left-positive (`TURN_LEFT` keys); the host sends
    /// it only while the right mouse button is up, when A/D turn instead of
    /// strafing.
    turn: f32,
    jump: bool,
    walk: bool,
    /// Vertical axis for roam/fly mode (-1..1): Space up, Ctrl down.
    up: f32,
}

/// A cast's `SpellVisual` kits, resolved to `AnimationData` ids: the precast
/// kit's clip is the hold the caster keeps for the whole cast, the cast kit's
/// is the one-shot the GO plays (`0x60f34c`, `creature_anim::route_cast_visuals`).
/// A kit row with no anim holds nothing (`None`).
#[derive(Clone)]
pub(crate) struct CastKit {
    pub hold: Option<u32>,
    pub release: Option<u32>,
    /// The cast kit's populated effect slots, `(M2 attach tag, model path)`: the
    /// GO spawns them all (`0x60edf0`). A summon's hand slots (0x15, 0x16) carry
    /// the orb the caster shows on success; the field-12 world plant is not an
    /// attachment and is left to the app's dest-fx path.
    pub release_fx: Vec<(u16, String)>,
}

pub struct Player {
    map: String,
    /// The WMO-only map's one placement (`bn_load_wmo_map`): the map has no
    /// ADT, so the body's tile is the building itself and its floor set folds
    /// from this placement like a city WMO's.
    wmo_map: Option<benilla_formats::WmoInstance>,
    /// Feet, WoW world yards.
    pos: [f32; 3],
    /// Body facing (the aim): 0 looks along +X, π/2 along +Y. Only the right
    /// mouse button and the turn keys move it - WASD never does.
    yaw: f32,
    /// Rendered body heading: `yaw` plus the eased strafe counter-twist.
    model_yaw: f32,
    vel: [f32; 3],
    grounded: bool,
    /// Latched by the water depth over the feet; gravity is
    /// bypassed while set and the feet float at `0.75·h` under the surface.
    swimming: bool,
    /// Seconds since the last swim breach. A launch keeps the swim latch off
    /// until it halves (`0x7c5de0`: `vel_y > 0` within `speed/(2·g)`), so a
    /// deep breach hops and re-latches instead of flying a whole land arc.
    swim_hop_s: f32,
    input: Input,
    /// The talk walk taken from the click's `StartAutoMoveToObject(&guid, 5)` (`0x611130`): the body
    /// walks to a unit past the service reach and the service runs at the stop (`0x60fa20`). 0 is no
    /// walk. The player's own movement axes cancel it (`0x60fb60`), as does a target that dies,
    /// leaves on a taxi, or leashes past 80 yd (`0x60e5d1`).
    talk_walk: u64,
    jump_was_down: bool,
    /// Camera yaw in the UE convention (0 = +X, clockwise positive) and pitch
    /// up-positive, radians.
    cam_yaw: f32,
    cam_pitch: f32,
    cam_distance: f32,
    cam_target_distance: f32,
    /// The framing pivot's live height above the feet, easing between the
    /// standing and swimming presets (`cam+0xfc`, 1.2 yd/s).
    pivot_height: f32,
    /// The liquid surface under the feet sampled this tick, kept for the
    /// camera's water corridor and boom clip.
    surface: Option<f32>,
    /// The live boom length: snaps in when geometry intrudes, eases back out.
    cam_live: f32,
    /// `UNIT_FIELD_MOUNTDISPLAYID` for our own guid, re-read each tick: the
    /// mount the server rides us on, 0 standing.
    server_mount: u32,
    /// The M key's preview mount, for a run with no server behind it.
    mount_preview: bool,
    mounted: bool,
    /// Seconds left on the swing one-shot, armed by the swing packet
    /// (`SMSG_ATTACKERSTATEUPDATE` through [`bn_player_swing`]). The attacker's clip
    /// comes from that record (`0x6246a0`), never from the attack latch, so starting
    /// or stopping auto-attack does not replay it.
    attack_left: f32,
    /// The loot latch resolves to a kneelable target this tick: the reference's
    /// `0x6126b0` session plus `0x612710`'s kind test, read off the open window.
    loot_kneel: bool,
    /// The live cast the server started for us: (spell, elapsed, duration).
    cast: Option<(u32, f32, f32)>,
    /// The spell whose `SpellVisual` kits were last looked up, and those kits
    /// (`None` when the spell or its visual row is not in the tables): the
    /// precast kit's clip is held for the cast, the cast kit's plays once at GO.
    cast_kit_spell: u32,
    cast_kit: Option<CastKit>,
    /// Our own descriptor reads dead: the Death anim, and no locomotion.
    dead: bool,
    /// The overlay's eased weight, 0..1.
    overlay_weight: f32,
    /// The stock UI's held movement (forward, strafe, turn) while a binding owns
    /// the axes: `None` hands them back to the host's raw key state.
    ui_input: Option<[f32; 3]>,
    /// The host's raw movement axes as last forwarded by `bn_player_input`, kept apart from
    /// `input` so a synthetic leg can tell a hand on the keys from its own write.
    host_axes: [f32; 3],
    /// A `Jump()` binding's one-shot, spent on the next tick.
    ui_jump: bool,
    /// Held swim vertical command from the binding layer, independent of roam's raw axis.
    ui_vertical: f32,
    /// A `SitOrStand()` press (the X key, `/sit`, the Lua verb): resolved against the
    /// stand state on the next tick, as the reference's one setter `0x5ed430` is.
    sit_ask: bool,
    /// Our own `UNIT_FIELD_BYTES_1` byte 0 as the server's update carried it: 0 stand,
    /// 1 sit, 3 sleep, 8 kneel. The echo every body's pose reads.
    server_stand: u8,
    /// The local commit over the echo (`[player+0x1d68]`, written by the reference's
    /// `0x6127b0`), cleared once the echo lands on it.
    stand_pending: Option<u8>,
    /// The posture gate's death test: `unit_is_dead` or the feign-death dynflag
    /// (`0x5ed4ac`, `0x5ed4b2`) — not `dead`, which also reads stand state 7.
    posture_dead: bool,
    /// `bn_player_tick` resolves the self `UNIT_FIELD_DISPLAYID`'s body M2 for
    /// `body_model_display` (0 = none yet), the file the host animates and therefore the one that
    /// authors the posture clips.
    body_model_display: u32,
    /// The authored length, in seconds, of each posture one-shot on the body M2 behind
    /// [`Self::body_model_display`], in `pose_clip_slot`'s order (enter then exit for sit, sleep and
    /// kneel); 0 = not authored, when the loop takes over at once.
    pose_clips: [f32; 6],
    /// The authored length, in seconds, of the two landing one-shots on the body M2 behind
    /// [`Self::body_model_display`]: `[JumpEnd 39, JumpLandRun 187]`. A landing holds its own clip,
    /// not a fixed window: cutting short (`OrcMale` authors 1500) or holding the last frame past
    /// the end (`HumanMale` authors 833) is what reads as a stumble at the handover back to the
    /// gait. 0 = the body does not author it, when the client's ownership test misses and the gait
    /// takes the landing (`0x711960`).
    land_clips: [f32; 2],
    /// `moveSpeed` × the body's rendered scale of each [`RATE_SCALED_ANIMS`] clip on the body M2
    /// behind [`Self::body_model_display`], in that order: the divisor a move-set clip's playback
    /// rate is taken over (`0x5fe2f0`).
    rate_move_speed: [f32; RATE_SCALED_ANIMS.len()],
    /// The get-down or get-up one-shot in flight (`posture_enter_anim`/`posture_exit_anim`) and the
    /// seconds of its clip left; benilla-app brackets the pose loop by the clip's own length
    /// (`creature_anim::driver::mode`'s `Mode::Entering` and `Mode::Exiting`).
    pose_anim: u32,
    pose_left_s: f32,
    /// The posture the bracket last saw, for the edge test.
    pose_prev: u8,
    /// 起身交还镜头: a body that leaves a posture commits the camera's facing at the next mouse
    /// sample, a snap rather than a delta (`0x5103e0`).
    pose_stand_snap: bool,
    /// The last level the server's update carried for us, 0 until the first: a body's first read of
    /// its own level is an arrival, and the app's `UNIT_FIELD_LEVEL` edge stream skips creation.
    level_seen: u32,
    /// A level edge owed the ding's effect, spent by `bn_player_tick` on the frame it lands.
    ding_owed: bool,
    // ---- the airborne arc and its animation bracket (`player::arc`) ----
    /// Feet Z at the arc's launch (`StartFalling`'s `+0x7c`): the pre-step height,
    /// so a flat jump's descent never reads as a far fall.
    fall_start_z: f32,
    /// The arc's launch vertical speed (`+0xa0`): the jump speed, or 0 for a
    /// step-off, which is what splits the Jump bracket from a kept gait.
    jump_zspeed: f32,
    /// Seconds spent airborne on this arc.
    airborne_s: f32,
    /// The `FALLINGFAR` latch: `FALL_FAR_DROP` under the launch for a jumped arc,
    /// `FALL_FAR_TIME` airborne for a step-off; only a landing clears it.
    fall_far: bool,
    /// Seconds of this arc inside JumpStart's clip; past it the Jump hang plays.
    jump_t: f32,
    /// An arc is running (its rising and falling edges).
    airborne: bool,
    /// The landing one-shot's id (`jump_land_pick`'s 39 or 187), 0 when none.
    land_id: u32,
    /// Seconds of it left to play.
    land_left_s: f32,
    /// The walk toggle's state, `None` until a `ToggleRun()` binding sets it.
    ui_walk: Option<bool>,
    tiles: HashMap<(i32, i32), TileCol>,
    /// Tiles a net unit stands in but the body does not: their WMO floor set is
    /// folded early so a unit across a tile boundary lands on the pavement it
    /// stands on instead of the wire Z (see `bn_collision_focus`).
    focus_tiles: Vec<(i32, i32)>,
    /// Doodad collision hulls, parsed once per model path (`None` = the model
    /// ships no hull, like grass or a canopy).
    hulls: HashMap<String, Option<benilla_formats::CollisionMesh>>,
    /// Tiles already asked for and found missing in the archives.
    missing: Vec<(i32, i32)>,
    /// Set when a tile's WMO floors are built: the spawn sits on the terrain
    /// under a city, so climb to the lowest walkable WMO floor over it.
    snap_pending: bool,
    /// Last feet position that stood on a floor. The void guard restores it if
    /// the body ever falls far below: a hole in the collision data must never
    /// drop the player out of the world.
    last_ground: [f32; 3],
    /// Seconds spent falling with no floor under the feet (diagnostics).
    void_time: f32,
    /// Seconds since the last falling-trace line (diagnostics).
    fall_time: f32,
    /// Seconds the current tile has waited for its WMO collision fold to land
    /// (`collision_folding_here`). The reference's stall budget: it restarts every frame the
    /// fold's ledger moves, so [`WMO_GATE_MAX_S`] only bites on a fold that is not advancing.
    wmo_gate_wait: f32,
    /// The tile `wmo_gate_wait` is charged to.
    wmo_gate_tile: (i32, i32),
    /// 上一帧折叠的账（[`Self::wmo_gate_counters`]）：与这一帧不同就是流还在动。
    wmo_gate_seen: [u64; 5],
    /// Roam mode (F8): no gravity, no collision, no water - free flight for
    /// inspecting the world. The ICC/M2 body still follows the pose.
    fly: bool,
    /// A mouse button was held for a look drag this frame: the smart follow
    /// must not fight the drag by swinging the camera back behind the body.
    look_active: bool,
    /// The drag that owns the body this frame: the TurnOrAction channel (right
    /// button or `MouselookStart`), the reference's `mouselook`. Together with
    /// a keyboard turn it is the `steering` the standing chase freezes on.
    look_steer: bool,
    /// The body's own turn this frame (WoW yaw radians, left-positive), from
    /// the standing chase; 0 unless standing. The shuffle animation keys on
    /// it (`0x5fd3f0`), not on the turn keys.
    body_turn_step: f32,
    /// The mount model's terrain-conform mode (`GlobalModelFlags & 3`): 1 =
    /// pitch only, 3 = pitch + roll, 0 = upright. Resolved by
    /// `bn_player_tick` when the display changes.
    mount_tilt_mode: u32,
    /// The display the mode was resolved for (a preview mount reports its
    /// fallback file as `u32::MAX`); 0 = nothing mounted / no answer yet.
    mount_tilt_display: u32,
    /// [`Self::rate_move_speed`]'s table for the ridden model instead of the body: the divisor of a
    /// mounted gait's rate (`0x5fe2f0` plays the clip on the mount).
    mount_rate_speed: [f32; RATE_SCALED_ANIMS.len()],
    /// The smoothed ground normal under the mount (WoW world axes, up = +Z).
    tilt_up: [f32; 3],
    /// The mount node's pitch/roll for the host, radians (UE FRotator sign).
    mount_pitch: f32,
    mount_roll: f32,
    /// Phase 2: benilla 自己的玩家步进（无窗口物理世界 + `MoverSession::step`）。
    /// `bn.CollisionSolver` = 1 时由它解析水平/竖直/台阶/贴地，0 时走本文件的自写求解。
    mover: MoverSession,
    /// 碰撞面集合变了（换图/登录），下一帧整块重装一次。
    mover_dirty: bool,
    /// 物理世界里已装了哪几块：tile 键 → (已装的阶段, 已折完的阶段)，各一位一个阶段。
    /// 只覆盖 [`MOVER_TILE_KINDS`]；WMO 面按 placement 记账，见 [`WmoBlock`]。
    mover_slots: HashMap<(i32, i32), (u8, u8)>,
    /// WMO placement 的账，按 MODF `unique_id`：benilla 的 `Placements::by_id`。
    wmo_blocks: HashMap<u32, WmoBlock>,
    /// 欠着没装的 placement，按登记顺序（tile 由近及远装载，所以近处的先装）。
    wmo_unbuilt: std::collections::VecDeque<u32>,
    /// 面已拷好、等物理世界收的块：一次 `apply_slots` 全交给它。
    wmo_to_install: Vec<(u64, MoverMesh)>,
    /// tile 卸载时摘掉的 placement 块 id，下一帧的 `sync_mover_slots` 一并交给物理世界。
    wmo_released: Vec<u64>,
    go_blocks: HashMap<u64, GoBlock>,
    go_seq: u32,
    go_to_install: Vec<(u64, MoverMesh)>,
    go_released: Vec<u64>,
    /// 步进体上一帧自己的脚底（WoW 轴）。宿主直接写了 `pos`（测试、登录/传送、游泳段交回）
    /// 时用它发现漂移，并按传送重新 `set_pose`，避免两套位姿各走各的。
    mover_pose: [f32; 3],
}

impl Player {
    pub fn new(map: &str, x: f32, y: f32) -> Self {
        let mut p = Self {
            map: map.to_string(),
            wmo_map: None,
            pos: [x, y, 0.0],
            yaw: 0.0,
            model_yaw: 0.0,
            vel: [0.0; 3],
            grounded: false,
            swimming: false,
            swim_hop_s: f32::MAX,
            input: Input::default(),
            talk_walk: 0,
            jump_was_down: false,
            // UE yaw of "facing +X" is 0; looking down the +X axis in WoW.
            cam_yaw: 0.0,
            cam_pitch: 0.0,
            cam_distance: CAM_DIST_DEFAULT,
            cam_target_distance: CAM_DIST_DEFAULT,
            pivot_height: CAM_PIVOT_STAND,
            surface: None,
            cam_live: f32::MAX,
            server_mount: 0,
            mount_preview: false,
            mounted: false,
            attack_left: 0.0,
            loot_kneel: false,
            cast: None,
            cast_kit_spell: 0,
            cast_kit: None,
            dead: false,
            overlay_weight: 0.0,
            ui_input: None,
            host_axes: [0.0; 3],
            ui_jump: false,
            ui_vertical: 0.0,
            sit_ask: false,
            server_stand: 0,
            stand_pending: None,
            posture_dead: false,
            body_model_display: 0,
            pose_clips: [0.0; 6],
            land_clips: [0.0; 2],
            rate_move_speed: [0.0; RATE_SCALED_ANIMS.len()],
            pose_anim: 0,
            pose_left_s: 0.0,
            pose_prev: 0,
            pose_stand_snap: false,
            level_seen: 0,
            ding_owed: false,
            fall_start_z: 0.0,
            jump_zspeed: 0.0,
            airborne_s: 0.0,
            fall_far: false,
            jump_t: 0.0,
            airborne: false,
            land_id: 0,
            land_left_s: 0.0,
            ui_walk: None,
            tiles: HashMap::new(),
            focus_tiles: Vec::new(),
            hulls: HashMap::new(),
            missing: Vec::new(),
            snap_pending: false,
            last_ground: [x, y, 0.0],
            void_time: 0.0,
            fall_time: 0.0,
            wmo_gate_wait: 0.0,
            wmo_gate_tile: (i32::MIN, i32::MIN),
            wmo_gate_seen: [0; 5],
            fly: false,
            look_active: false,
            look_steer: false,
            body_turn_step: 0.0,
            mount_tilt_mode: 0,
            mount_tilt_display: 0,
            mount_rate_speed: [0.0; RATE_SCALED_ANIMS.len()],
            tilt_up: [0.0, 0.0, 1.0],
            mount_pitch: 0.0,
            mount_roll: 0.0,
            mover: MoverSession::new(),
            mover_dirty: true,
            mover_slots: HashMap::new(),
            wmo_blocks: HashMap::new(),
            wmo_unbuilt: std::collections::VecDeque::new(),
            wmo_to_install: Vec::new(),
            wmo_released: Vec::new(),
            go_blocks: HashMap::new(),
            go_seq: 0,
            go_to_install: Vec::new(),
            go_released: Vec::new(),
            mover_pose: [x, y, 0.0],
        };
        // 步进体与宿主出生位姿对齐。否则 `MoverSession` 内部的脚底停在 Bevy 原点，
        // 第一帧 `step` 会把角色从出生点搬到 (0,0,0)（登录走 `set_server_pose`，测试/构造不经过它）。
        p.mover.set_pose(p.pos);
        p
    }

    fn tile_of(x: f32, y: f32) -> (i32, i32) {
        let (cx, cy) = world_to_chunk(x, y);
        ((cx / 16) as i32, (cy / 16) as i32)
    }

    /// The continent this body's tiles were resolved against.
    pub(crate) fn map_of(&self) -> &str {
        &self.map
    }

    /// Adopt a WMO-only map's single placement: the body's own tile becomes a
    /// collision tile whose `wmos` list is that building, so `ensure_wmo` folds
    /// its floors and camera set exactly like a city placement's. The map has
    /// no ADT, so without this every wanted tile stays in `missing` and the
    /// body falls through the world.
    pub(crate) fn attach_wmo_map(&mut self, inst: benilla_formats::WmoInstance) {
        self.wmo_map = Some(inst.clone());
        let k = Self::tile_of(self.pos[0], self.pos[1]);
        self.missing.retain(|m| *m != k);
        match self.tiles.get_mut(&k) {
            Some(t) if t.wmos.is_empty() => t.wmos = vec![inst],
            Some(_) => {}
            None => {
                let mut col = TileCol::new();
                col.wmos = vec![inst];
                self.tiles.insert(k, col);
            }
        }
        self.reconcile_wmo_blocks();
    }

    /// Adopt a server-authoritative pose: feet, heading, and a clean predictor
    /// (no carried velocity, no stale grounded/water latch).
    fn set_server_pose(&mut self, pos: [f32; 3], yaw: f32) {
        self.pos = pos;
        self.yaw = yaw;
        self.model_yaw = yaw;
        self.vel = [0.0; 3];
        self.grounded = false;
        self.swimming = false;
        // The server's feet can sit under the surface (an old saved pose, a
        // teleport into a spot the maps cut a step below); the snap lifts the
        // body once the floor set under it is whole.
        self.snap_pending = true;
        self.last_ground = pos;
        self.void_time = 0.0;
        // benilla 的步进体也重seat：清速度与贴地状态，下一帧由它重新分类。
        self.mover.set_pose(pos);
        self.mover_pose = pos;
        // 同图传送只重设位姿；整块碰撞面重装会丢 WMO 安装队列并造成秒级卡顿。
        // 换图由 Player::new 立脏，tile 变化由 sync_mover_slots 逐帧跟进。
    }

    /// 整块重装当前 tile 集的碰撞面：登录/传送换图，以及单元测试手工搭的场景。先把账上
    /// 已装的块全部摘掉再逐块装一遍；未折完的阶段也先按当前内容装上，折完那一帧再替换。
    fn rebuild_mover_world(&mut self) {
        let mut down: Vec<u64> = Vec::new();
        for (k, (have, _)) in self.mover_slots.drain() {
            for &kind in &MOVER_TILE_KINDS {
                if have & (1 << kind) != 0 {
                    down.push(mover_slot_id(k, kind));
                }
            }
        }
        for (_, row) in self.wmo_blocks.drain() {
            if row.slot != WmoBlock::NONE && row.slot != WmoBlock::EMPTY {
                down.push(row.slot);
            }
        }
        for (_, row) in self.go_blocks.drain() {
            if row.slot != GoBlock::NONE && row.slot != GoBlock::EMPTY {
                down.push(row.slot);
            }
        }
        self.wmo_unbuilt.clear();
        self.wmo_to_install.clear();
        self.wmo_released.clear();
        self.go_to_install.clear();
        self.go_released.clear();
        self.mover_dirty = false;
        self.sync_mover_slots(down, true);
        // placement 的账按当前窗子重列：世界刚被清空，欠的块由后面的 `fold_wmo_blocks` 补上。
        self.reconcile_wmo_blocks();
    }

    /// 逐帧同步碰撞块：tile 装载即装它的 ADT 面，每个折叠阶段走完那一帧装上那一块，tile
    /// 卸载那一帧摘掉它的全部块。其余帧只做几次位判等，不碰物理世界。
    ///
    /// 触发只看「阶段完成没有」，绝不看 cell 的当前长度：折叠是分片的，长度每片都变，按
    /// 它触发等于折叠要多少帧就重建多少次世界（实测一次拷 110 万→160 万三角、0.6 秒）。
    /// `force` = 整块重建，未折完的阶段也先装上。
    fn sync_mover_slots(&mut self, mut down: Vec<u64>, force: bool) {
        let t_sync = std::time::Instant::now();
        let mut up: Vec<(u64, MoverMesh)> = Vec::new();
        let mut next: Vec<((i32, i32), (u8, u8))> = Vec::new();
        // placement 的块：账在 [`Self::reconcile_wmo_blocks`] 与 [`Self::fold_wmo_blocks`] 里
        // 记，这里只把欠的交给物理世界、把出窗的摘掉。
        down.append(&mut self.wmo_released);
        up.append(&mut self.wmo_to_install);
        down.append(&mut self.go_released);
        up.append(&mut self.go_to_install);
        // 卸载的 tile：它装过的块全部摘掉，账本丢掉这一行。
        let tiles = &self.tiles;
        self.mover_slots.retain(|k, (have, _)| {
            if tiles.contains_key(k) {
                return true;
            }
            for &kind in &MOVER_TILE_KINDS {
                if (*have & (1 << kind)) != 0 {
                    down.push(mover_slot_id(*k, kind));
                }
            }
            false
        });
        for (&k, t) in &self.tiles {
            let (have, done) = self.mover_slots.get(&k).copied().unwrap_or((0, 0));
            let (mut h, mut d) = (have, done);
            for &kind in &MOVER_TILE_KINDS {
                if (d & (1 << kind)) != 0 {
                    continue; // 这一叠面已经完整而且装过了
                }
                let ready = mover_fold_ready(t, kind);
                if !ready && !force {
                    continue;
                }
                match mover_slot_mesh(kind, t) {
                    Some(mesh) => {
                        up.push((mover_slot_id(k, kind), mesh));
                        h |= 1 << kind;
                    }
                    None => h &= !(1 << kind),
                }
                if ready {
                    d |= 1 << kind;
                }
            }
            if (h, d) != (have, done) {
                next.push((k, (h, d)));
            }
        }
        for (k, v) in next {
            self.mover_slots.insert(k, v);
        }
        if down.is_empty() && up.is_empty() {
            return;
        }
        let n_tris: usize = up.iter().map(|(_, m)| m.tris.len()).sum();
        let (n_up, n_down) = (up.len(), down.len());
        self.mover.apply_slots(&down, &up);
        // 交出去的那一帧才算装上：placement 块的低两位是 0b01，按 tile 的块是 0b00/0b10，
        // 所以这一趟只认领 placement 的账。门的判据（[`Self::wmo_blocks_owed`]）读的是
        // `slot`，它必须回答「物理世界里有这一份几何」，不是「排了队」。
        for &(slot, _) in &up {
            if slot & 3 != 1 {
                continue;
            }
            if let Some(row) = self.wmo_blocks.get_mut(&((slot >> 2) as u32)) {
                row.slot = slot;
                row.queued = false;
            }
        }
        // 普查：一次同步装/摘了几块、拷走多少三角、用了多久。
        let n = MOVER_INSTALLS.fetch_add(1, Ordering::Relaxed) + 1;
        MOVER_TRIS.store(n_tris as u64, Ordering::Relaxed);
        eprintln!(
            "bn_mover: sync#{n} up={n_up} down={n_down} tris={n_tris} ms={:.1} tiles={}",
            t_sync.elapsed().as_secs_f64() * 1000.0,
            self.tiles.len()
        );
    }

    fn diag(line: &str) {
        eprintln!("{line}");
        crate::mem_count::log(&format!("{line}\n"));
    }

    fn sync_gameobjects(
        &mut self,
        chain: &mut Option<benilla_formats::Chain>,
        cache: &mut HashMap<String, benilla_formats::CollisionMesh>,
        items: &[GoItem],
    ) {
        let t_go = std::time::Instant::now();
        let mut owed = 0usize;
        let mut released: Vec<u64> = Vec::new();
        for (guid, b) in self.go_blocks.iter() {
            if items.iter().any(|it| it.guid == *guid) {
                continue;
            }
            if b.slot != GoBlock::NONE && b.slot != GoBlock::EMPTY {
                Self::diag(&format!("bn_go: - {:016X} slot={} 出窗/消失", guid, b.slot));
                released.push(b.slot);
            }
        }
        self.go_blocks
            .retain(|guid, _| items.iter().any(|it| it.guid == *guid));
        self.go_released.append(&mut released);
        for it in items {
            let settled = self.go_blocks.get(&it.guid).is_some_and(|b| {
                b.slot != GoBlock::NONE
                    && b.model == it.model
                    && b.pos == it.pos
                    && b.quat == it.quat
                    && b.scale == it.scale
            });
            if settled {
                continue;
            }
            if let Some(old) = self.go_blocks.get(&it.guid) {
                if old.slot != GoBlock::NONE && old.slot != GoBlock::EMPTY {
                    Self::diag(&format!(
                        "bn_go: - {:016X} slot={} 位姿变了",
                        it.guid, old.slot
                    ));
                    self.go_released.push(old.slot);
                }
            }
            let slot = match go_hull(chain, cache, &it.model, t_go) {
                GoHull::Nothing => {
                    Self::diag(&format!("bn_go: 0 {:016X} 没有面 {}", it.guid, it.model));
                    GoBlock::EMPTY
                }
                GoHull::Later => GoBlock::NONE,
                GoHull::Some(col) => match mover_go_mesh(&col, it.pos, it.quat, it.scale) {
                    Some(mesh) => {
                        let tris = mesh.tris.len();
                        let aabb =
                            mesh.verts
                                .iter()
                                .fold(([f32::MAX; 3], [f32::MIN; 3]), |mut acc, v| {
                                    for i in 0..3 {
                                        acc.0[i] = acc.0[i].min(v[i]);
                                        acc.1[i] = acc.1[i].max(v[i]);
                                    }
                                    acc
                                });
                        self.go_seq += 1;
                        let slot = mover_go_slot_id(self.go_seq);
                        Self::diag(&format!(
                            "bn_go: + {:016X} slot={} tris={tris} 面 {:?} 盒 ({:.1},{:.1},{:.1})-({:.1},{:.1},{:.1}) 位 {:.1} {:.1} {:.1} {}",
                            it.guid,
                            slot,
                            it.quat,
                            aabb.0[0],
                            aabb.0[1],
                            aabb.0[2],
                            aabb.1[0],
                            aabb.1[1],
                            aabb.1[2],
                            it.pos[0],
                            it.pos[1],
                            it.pos[2],
                            it.model
                        ));
                        self.go_to_install.push((slot, mesh));
                        slot
                    }
                    None => GoBlock::EMPTY,
                },
            };
            if slot == GoBlock::NONE {
                owed += 1;
            }
            self.go_blocks.insert(
                it.guid,
                GoBlock {
                    model: it.model.clone(),
                    pos: it.pos,
                    quat: it.quat,
                    scale: it.scale,
                    slot,
                },
            );
        }
        let installs = self.go_to_install.len();
        if installs != 0 || !self.go_released.is_empty() {
            Self::diag(&format!(
                "bn_go: book={} up={installs} down={} owed={owed} ms={:.1}",
                self.go_blocks.len(),
                self.go_released.len(),
                t_go.elapsed().as_secs_f64() * 1000.0
            ));
        }
    }

    /// 一帧步进交给 benilla：本帧速度折成 `dir/speed`，位置、竖直速度与着地全部取回。
    /// `hold` = 登录/传送的座位保持或 WMO 折层未完成，冻结一帧（不步进、重力关闭）。
    fn mover_tick(&mut self, dt: f32, jump: bool, hold: bool) {
        if hold {
            HOLD_FRAMES[1].fetch_add(1, Ordering::Relaxed);
            // benilla 的 settle 保持（`benilla-app/src/player/mover.rs:109-112`）：世界还没
            // 驻留完时身体冻结、重力关闭、座位不动。宿主这边同样的等待是折层/登录。
            self.mover.set_pose(self.pos);
            self.mover_pose = self.pos;
            self.vel[2] = 0.0;
            self.void_time = 0.0;
            self.tick_arc(dt, jump, self.pos[2]);
            return;
        }
        if self.pos != self.mover_pose {
            // 宿主直接写了位姿（构造后摆位、旧路径的游泳段交回、安全守卫）：按传送重新入座，
            // 与 `MoverSession::set_pose`（`benilla-app/src/player/mover.rs:2495`）同一语义。
            self.mover.set_pose(self.pos);
            self.mover_pose = self.pos;
        }
        let prev_z = self.pos[2];
        let dir = [self.vel[0], self.vel[1]];
        let speed = (dir[0] * dir[0] + dir[1] * dir[1]).sqrt();
        // 水面行走在本宿主恒关（UE 端没有 water walking 模式），液体高度一律不喂；
        // 游泳由 ffi 自己的泳道处理，见 `use_mover`。
        let t_step = std::time::Instant::now();
        let before = self.pos;
        let frame = self.mover.step(dt, dir, speed, jump, None);
        // 普查：非重建帧的步进成本（`install` 自己有单独一行），每 20 帧一行。
        let f = MOVER_FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
        if f % 20 == 0 {
            eprintln!(
                "bn_mover: f#{f} step={:.1}ms installs={} tris={}",
                t_step.elapsed().as_secs_f64() * 1000.0,
                MOVER_INSTALLS.load(Ordering::Relaxed),
                MOVER_TRIS.load(Ordering::Relaxed)
            );
        }
        self.pos = frame.pos;
        if speed > 0.5 {
            let want = speed * dt;
            let got =
                ((self.pos[0] - before[0]).powi(2) + (self.pos[1] - before[1]).powi(2)).sqrt();
            if want > 0.05 && got < want * 0.35 {
                static LAST_BLOCK_FRAME: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                let fnow = MOVER_FRAMES.load(Ordering::Relaxed);
                let last = LAST_BLOCK_FRAME.swap(fnow, Ordering::Relaxed);
                if fnow - last >= 20 {
                    let near = self
                        .go_blocks
                        .iter()
                        .filter(|(_, b)| b.slot != GoBlock::NONE && b.slot != GoBlock::EMPTY)
                        .map(|(guid, b)| {
                            (
                                ((b.pos[0] - self.pos[0]).powi(2)
                                    + (b.pos[1] - self.pos[1]).powi(2))
                                .sqrt(),
                                *guid,
                                b.model.as_str(),
                            )
                        })
                        .min_by(|a, c| a.0.partial_cmp(&c.0).unwrap_or(std::cmp::Ordering::Equal));
                    match near {
                        Some((d, guid, model)) if d < 6.0 => Self::diag(&format!(
                            "bn_block: 令 {want:.2} 得 {got:.2} 位 {:.1} {:.1} {:.1} 近GO {:016X} 距 {d:.2} {}",
                            self.pos[0], self.pos[1], self.pos[2], guid, model
                        )),
                        _ => Self::diag(&format!(
                            "bn_block: 令 {want:.2} 得 {got:.2} 位 {:.1} {:.1} {:.1} 无近邻GO（挡人是 tile/WMO）",
                            self.pos[0], self.pos[1], self.pos[2]
                        )),
                    }
                }
            }
        }
        self.mover_pose = frame.pos;
        self.vel = [frame.horiz_vel[0], frame.horiz_vel[1], frame.vel_y];
        // benilla 的起跳帧 `grounded` 仍为 true（`benilla-app/src/player/mover.rs:130` 的
        // `on_floor` 在跳跃分支之前判定，`mover.rs:164-172` 只置 `jumped`；`mover.rs:341`
        // 也是用 `jumped || !grounded` 写 `airborne_prev`）。照抄 `grounded` 会让 `tick_arc`
        // 在本帧把它当落地，起跳弧整个丢掉。
        self.grounded = frame.grounded && !frame.jumped && !frame.knocked;
        if self.grounded {
            self.last_ground = self.pos;
            self.void_time = 0.0;
        }
        self.tick_arc(dt, jump || frame.jumped, prev_z);
    }

    /// Load the tile under the player plus its neighbours, at most one new ADT
    /// per call (a full 3x3 would hitch on the first frame), then evict
    /// anything more than one tile away.
    /// Bytes the walking window keeps: every collision tile it holds, folded.
    /// Diagnostic (the `bn_mem` census); the window is not a cache and has no
    /// budget, so its weight is only ever printed, never trimmed.
    pub(crate) fn mem_bytes(&self) -> usize {
        self.tiles.values().map(TileCol::bytes).sum()
    }

    fn ensure_tiles(&mut self, archives: &[benilla_mpq::Archive]) {
        let _src = crate::mem_count::in_tag(crate::mem_count::T_COL);

        let (tx, ty) = Self::tile_of(self.pos[0], self.pos[1]);
        let mut wanted = Vec::new();
        for dx in -1..=1 {
            for dy in -1..=1 {
                let k = (tx + dx, ty + dy);
                if k.0 < 0 || k.1 < 0 || k.0 > 63 || k.1 > 63 {
                    continue;
                }
                if self.tiles.contains_key(&k) || self.missing.contains(&k) {
                    continue;
                }
                wanted.push(k);
            }
        }
        // Closest first.
        wanted.sort_by_key(|k| (k.0 - tx).abs() + (k.1 - ty).abs());
        let mut adopted = false;
        if let Some(&k) = wanted.first() {
            // The tile worker parks the collision tile beside the render one;
            // only a tile it never saw (spawn, teleport) is parsed here.
            let t0 = std::time::Instant::now();
            match crate::collision_tile_take(&self.map, k.0, k.1) {
                Some(t) => {
                    eprintln!("bn_player: collision tile ({},{}) parked", k.0, k.1);
                    crate::mem_count::watch("mover_parked");
                    self.tiles.insert(k, t);
                    adopted = true;
                }
                None => match load_tile(archives, &self.map, k.0, k.1) {
                    Some(t) => {
                        eprintln!(
                            "bn_player: collision tile ({},{}) SYNC {:.1}ms",
                            k.0,
                            k.1,
                            t0.elapsed().as_secs_f64() * 1000.0
                        );
                        crate::mem_count::watch("mover_sync");
                        self.tiles.insert(k, t);
                        adopted = true;
                    }
                    None => self.missing.push(k),
                },
            }
        }
        // A WMO-only map has no ADT to parse: the one building the WDT places
        // is the whole world, so the body's own tile is that placement and its
        // floor set folds from `col.wmos`.
        let own = (tx, ty);
        if !self.tiles.contains_key(&own) {
            if let Some(inst) = self.wmo_map.clone() {
                self.missing.retain(|m| *m != own);
                let mut col = TileCol::new();
                col.wmos = vec![inst];
                self.tiles.insert(own, col);
                adopted = true;
            }
        }
        let evicted: Vec<(i32, i32)> = self
            .tiles
            .keys()
            .copied()
            .filter(|k| (k.0 - tx).abs() > 1 || (k.1 - ty).abs() > 1)
            .collect();
        let changed = !evicted.is_empty();
        for k in evicted {
            // Parked again for a walk back across the border.
            if let Some(t) = self.tiles.remove(&k) {
                crate::collision_tile_put(&self.map, k.0, k.1, t);
            }
        }
        if adopted || changed {
            self.reconcile_wmo_blocks();
        }
    }

    /// 把窗内 tile 的 MODF 表重算成 placement 的引用账：同一个 `unique_id` 被几个 tile 列到
    /// 就是几个 `refs`，归零才摘块 —— benilla 的 `register_wmo` 在 tile 装载时 `refs += 1`
    /// （`benilla-world/src/terrain_stream.rs:933-938`），这里是同一张账的整窗重算，只在
    /// tile 集变化的那一帧跑。
    fn reconcile_wmo_blocks(&mut self) {
        let mut listed: HashMap<u32, (u32, &benilla_formats::WmoInstance)> = HashMap::new();
        for t in self.tiles.values() {
            for w in &t.wmos {
                listed
                    .entry(w.unique_id)
                    .and_modify(|(refs, _)| *refs += 1)
                    .or_insert((1, w));
            }
        }
        let dropped: Vec<u32> = self
            .wmo_blocks
            .iter()
            .filter(|(uid, _)| !listed.contains_key(*uid))
            .map(|(uid, row)| {
                if row.slot != WmoBlock::NONE && row.slot != WmoBlock::EMPTY {
                    self.wmo_released.push(row.slot);
                }
                *uid
            })
            .collect();
        for uid in &dropped {
            self.wmo_blocks.remove(uid);
        }
        self.wmo_unbuilt.retain(|uid| !dropped.contains(uid));
        // 出窗的块若还排在待交的那一叠里，面要一起甩掉：物理世界不收一份没有主人
        // 记账的几何，否则它成为一份谁也摘不掉的块。
        self.wmo_to_install
            .retain(|(slot, _)| !dropped.contains(&((slot >> 2) as u32)));
        for (uid, (refs, w)) in listed {
            match self.wmo_blocks.get_mut(&uid) {
                Some(row) => row.refs = refs,
                None => {
                    self.wmo_blocks.insert(
                        uid,
                        WmoBlock {
                            refs,
                            model: w.model.clone(),
                            quat: placement_quat(w.rotation),
                            base: w.position,
                            slot: WmoBlock::NONE,
                            queued: false,
                        },
                    );
                    self.wmo_unbuilt.push_back(uid);
                }
            }
        }
    }

    /// 拷出欠着的 placement 的面，按 2 毫秒一帧的预算（benilla 的 `finish_colliders`：
    /// attach 每帧 2 毫秒，超了的那一块留到下一帧，`terrain_stream/collider.rs:17`）。
    /// 模型的行走面集合还没进 cache 的那些放回队尾，不为一块面在这一帧去读 MPQ。
    /// 面在这里只是「拷好、排队」；[`Self::slot`] 由 [`Self::sync_mover_slots`] 在交给物理
    /// 世界那一帧才写 —— 门问的是在不在物理世界里，不是排没排队。
    fn fold_wmo_blocks(&mut self, cache: &HashMap<String, benilla_formats::CollisionMesh>) {
        let start = std::time::Instant::now();
        let mut passes = self.wmo_unbuilt.len();
        while passes > 0 {
            passes -= 1;
            let Some(uid) = self.wmo_unbuilt.pop_front() else {
                break;
            };
            let Some(row) = self.wmo_blocks.get(&uid) else {
                continue; // 窗子已经把它甩掉了
            };
            if row.slot != WmoBlock::NONE || row.queued {
                continue;
            }
            let known = cache.contains_key(&row.model);
            let Some(mesh) = mover_wmo_mesh(row, cache) else {
                if known {
                    // 集合进过 cache 却是空的：这模型没有可行走的面（载入失败或本就无面）。
                    // 参考那份的 collider 任务也是这样「完成」的，不是永远吊着 —— 记 EMPTY，
                    // 门不再为一份不会来的几何按着身体。
                    if let Some(row) = self.wmo_blocks.get_mut(&uid) {
                        row.slot = WmoBlock::EMPTY;
                    }
                } else {
                    self.wmo_unbuilt.push_back(uid);
                }
                continue;
            };
            let refs = row.refs;
            let faces = mesh.tris.len();
            let slot = mover_wmo_slot_id(uid);
            if let Some(row) = self.wmo_blocks.get_mut(&uid) {
                row.queued = true;
            }
            self.wmo_to_install.push((slot, mesh));
            if refs > 1 {
                // 普查：这一份几何被窗子里 `refs` 个 tile 同时列到 —— 按 tile 装块的老路子
                // 就是把它装 `refs` 遍（实测暴风城两块 441,768 与 447,569 面）。
                eprintln!("bn_mover: wmo uid={uid} faces={faces} tiles={refs}");
            }
            if start.elapsed() >= std::time::Duration::from_millis(2) {
                break;
            }
        }
    }

    /// 这一格 tile 列到的 placement 里还有没装进物理世界的。benilla 在 `colliders_pending`
    /// 清零前不放身体离开 settle（`terrain_stream/collider.rs:89-95`）：一座城的路面还没进
    /// 世界时，身体答的是它底下的 ADT，比不答更坏。tile 自己的折叠一完成（`wmo_inst` 走完）
    /// 它列到的模型就全进了 cache，欠的块几帧内补齐；有界门见 [`Self::collision_folding_here`]。
    fn wmo_blocks_owed(&self, tile: (i32, i32)) -> bool {
        let Some(t) = self.tiles.get(&tile) else {
            return false;
        };
        t.wmos.iter().any(|w| {
            !self
                .wmo_blocks
                .get(&w.unique_id)
                .is_some_and(|b| b.slot != WmoBlock::NONE)
        })
    }

    /// 窗子里所有 placement 的行走面集合，按离身体由近到远补进 `cache`，每帧 2 毫秒。
    ///
    /// 参考那份把碰撞体交给异步池建、按帧预算装上，靠的是「流式窗口装得足够远，身体走
    /// 不到还没装好的那一格」（`terrain_stream/collider.rs:15-17`）。这里 `cache` 原先只
    /// 由脚下那一格的折叠填 —— 身体一跨进新格，那份模型才第一次被解析，`fold_wmo_blocks`
    /// 排不上队，装块门就把身体按住（实测暴风城门口与雕像处各冻住约 1 秒）。这一趟只补
    /// `cache`，不折任何网格：面进了 `cache`，`fold_wmo_blocks` 就能提前把整窗的块排好、
    /// `sync_mover_slots` 提前交给物理世界，门到身体跟前时已经没有欠账。
    fn prefetch_wmo_models(
        &mut self,
        chain: &mut Option<benilla_formats::Chain>,
        cache: &mut HashMap<String, benilla_formats::CollisionMesh>,
    ) {
        let Some(chain) = chain.as_mut() else {
            return;
        };
        let (tx, ty) = Self::tile_of(self.pos[0], self.pos[1]);
        // 由近到远：身体脚下那一格的模型先有一份，门才可能在身体走到邻居之前就先松开。
        let mut models: Vec<String> = Vec::new();
        {
            let mut seen: HashSet<String> = HashSet::new();
            let mut keys: Vec<(i32, i32)> = self.tiles.keys().copied().collect();
            keys.sort_by_key(|k| (k.0 - tx).abs() + (k.1 - ty).abs());
            for k in keys {
                let Some(t) = self.tiles.get(&k) else {
                    continue;
                };
                for w in &t.wmos {
                    if cache.contains_key(&w.model) || !seen.insert(w.model.clone()) {
                        // 一座城的一个 WMO 被几个 tile 列到，解析一次就够。
                        continue;
                    }
                    models.push(w.model.clone());
                }
            }
        }
        let start = std::time::Instant::now();
        for model in models {
            if cache.contains_key(&model) {
                continue;
            }
            // 与折叠同一份账：tile worker 停放在旁边的直接用，没有的才在本帧解析；
            // 载入失败与本就无面记同一张账（空集合），否则门永远在等一份不会来的面。
            let mesh = match wmo_collision_take(&model) {
                Some(m) => m,
                None => {
                    if start.elapsed() >= std::time::Duration::from_millis(2) {
                        break;
                    }
                    match benilla_formats::load_wmo_collision_tris(chain, &model) {
                        Ok(m) => m,
                        Err(_) => Default::default(),
                    }
                }
            };
            cache.insert(model, mesh);
            if start.elapsed() >= std::time::Duration::from_millis(2) {
                break;
            }
        }
    }

    /// Fold the floor set of a tile a net unit stands in but the body does not.
    /// Such a tile is never the player's own, so its WMO floors would wait for
    /// the body to walk into it and the unit would hang on the wire Z until
    /// then; one 1 ms slice per tick lets it land wherever it stands.
    fn fold_focus_tiles(
        &mut self,
        chain: &mut Option<benilla_formats::Chain>,
        cache: &mut HashMap<String, benilla_formats::CollisionMesh>,
    ) {
        if self.focus_tiles.is_empty() {
            return;
        }
        let Some(chain) = chain.as_mut() else { return };
        let mut fi = 0;
        while fi < self.focus_tiles.len() {
            let key = self.focus_tiles[fi];
            let Some(ft) = self.tiles.get_mut(&key) else {
                self.focus_tiles.swap_remove(fi);
                continue;
            };
            if ft.wmo_inst >= ft.wmos.len() {
                self.focus_tiles.swap_remove(fi);
                continue;
            }
            build_wmo_collision_step(
                ft,
                key.0,
                key.1,
                chain,
                cache,
                std::time::Duration::from_millis(1),
            );
            if ft.wmo_inst >= ft.wmos.len() {
                self.focus_tiles.swap_remove(fi);
            }
            break;
        }
    }

    /// Fill the player tile's WMO floor/wall triangles once, from the same
    /// walking-collision gather benilla traces (every face but MOPY `DETAIL`),
    /// cached per model path.
    fn ensure_wmo(
        &mut self,
        chain: &mut Option<benilla_formats::Chain>,
        cache: &mut HashMap<String, benilla_formats::CollisionMesh>,
    ) {
        // placement 的面进物理世界：与本 tile 的 grid 折叠无关，所以放在早退之前 —— 窗子里
        // 欠着的块要在身体走到它跟前之前装好（benilla 的 `colliders_pending` 门）。
        self.prefetch_wmo_models(chain, cache);
        self.fold_wmo_blocks(cache);
        let (tx, ty) = Self::tile_of(self.pos[0], self.pos[1]);
        let Some(t) = self.tiles.get_mut(&(tx, ty)) else {
            return;
        };
        let Some(chain) = chain.as_mut() else { return };
        if !t.wmo_ready || !t.cam_ready {
            let owed = t.wmo_inst < t.wmos.len();
            build_wmo_collision_step(t, tx, ty, chain, cache, std::time::Duration::from_millis(2));
            // The spawn snap is one decision, taken when the floor set is whole.
            // Re-running it on every folded slice climbed a body placed inside a
            // building onto its roof, one floor at a time.
            if owed && t.wmo_inst >= t.wmos.len() {
                self.snap_pending = true;
            }
        }
        // Doodad hulls: each placement folds its model's M2 collision hull in
        // as world triangles, the gather `placement_collider_data` builds. A
        // model with no hull (grass, a canopy) is walked through and stepped
        // under; a trunk's hull is solid and its sloped faces can be climbed.
        // The first tile cold-parses ~200 unique models, so this runs on a 2ms
        // budget per tick instead of all at once.
        let start = std::time::Instant::now();
        while t.doodad_next < t.doodads.len() {
            let i = t.doodad_next;
            if !self.hulls.contains_key(&t.doodads[i].model) {
                let parked = doodad_hull_parked(&t.doodads[i].model);
                if parked.is_none() && start.elapsed().as_millis() >= 2 {
                    // A cold model with nothing parked: leave the cursor on it
                    // for the next tick instead of parsing mid-frame.
                    break;
                }
                let model = t.doodads[i].model.clone();
                let hull = parked.unwrap_or_else(|| m2_collision_hull(chain, &model));
                self.hulls.insert(model, hull);
            }
            t.doodad_next = i + 1;
            let d = &t.doodads[i];
            let Some(Some(hull)) = self.hulls.get(&d.model) else {
                continue;
            };
            let q = placement_quat(d.rotation);
            let s = d.scale;
            let world: Vec<[f32; 3]> = hull
                .positions
                .iter()
                .map(|p| {
                    let r = q_rot(q, [p[0] * s, p[1] * s, p[2] * s]);
                    [
                        r[0] + d.position[0],
                        r[1] + d.position[1],
                        r[2] + d.position[2],
                    ]
                })
                .collect();
            for tri in hull.indices.as_chunks::<3>().0 {
                let (Some(&va), Some(&vb), Some(&vc)) = (
                    world.get(tri[0] as usize),
                    world.get(tri[1] as usize),
                    world.get(tri[2] as usize),
                ) else {
                    continue;
                };
                let tri_c = Tri::new(va, vb, vc);
                let (x0, y0, x1, y1) = TileCol::wmo_span(tx, ty, &tri_c);
                for ly in y0..=y1 {
                    for lx in x0..=x1 {
                        t.doodad_cells[(ly * WMO_GRID + lx) as usize].push(tri_c);
                    }
                }
            }
            if start.elapsed().as_millis() >= 2 {
                break;
            }
        }
        // WMO-internal doodads (MODD): the city's trees, barrels and lamps are
        // placed inside the building WMO, not in the ADT's MDDF - Stormwind's
        // main WMO carries ~4800 such props. The renderer draws them
        // (`resolve_wmo_doodads`); fold the same placements so they collide.
        if t.modd_next == 0 && !t.modd_done {
            t.modd = crate::resolve_wmo_doodads(Some(chain), &t.wmos.clone());
            t.modd_done = true;
        }
        // One WMO spans many tiles, so most of its props belong to a neighbour's
        // copy of the same placement: a far one is dropped before its hull is
        // transformed, and a triangle outside the grid is dropped instead of
        // clamped into the border cell - the clamp would flood that cell with
        // the whole city and turn its query into a full scan.
        let grid_range = -(HULL_SLACK_CELLS)..(WMO_GRID + HULL_SLACK_CELLS);
        while t.modd_next < t.modd.len() {
            let i = t.modd_next;
            let d = &t.modd[i];
            let (gx, gy) = TileCol::wmo_local(tx, ty, d.position[0], d.position[1]);
            if !grid_range.contains(&gx) || !grid_range.contains(&gy) {
                t.modd_next = i + 1;
                continue;
            }
            if !d.model.is_empty() && !self.hulls.contains_key(&d.model) {
                let parked = doodad_hull_parked(&d.model);
                if parked.is_none() && start.elapsed().as_millis() >= 2 {
                    // A cold model with nothing parked waits for a fresh slice.
                    break;
                }
                let model = d.model.clone();
                let hull = parked.unwrap_or_else(|| m2_collision_hull(chain, &model));
                self.hulls.insert(model, hull);
            }
            t.modd_next = i + 1;
            let d = &t.modd[i];
            let Some(Some(hull)) = self.hulls.get(&d.model) else {
                continue;
            };
            let s = d.scale;
            let world: Vec<[f32; 3]> = hull
                .positions
                .iter()
                .map(|p| {
                    let r = q_rot(d.quat, [p[0] * s, p[1] * s, p[2] * s]);
                    [
                        r[0] + d.position[0],
                        r[1] + d.position[1],
                        r[2] + d.position[2],
                    ]
                })
                .collect();
            for tri in hull.indices.as_chunks::<3>().0 {
                let (Some(&va), Some(&vb), Some(&vc)) = (
                    world.get(tri[0] as usize),
                    world.get(tri[1] as usize),
                    world.get(tri[2] as usize),
                ) else {
                    continue;
                };
                let tri_c = Tri::new(va, vb, vc);
                let Some((x0, y0, x1, y1)) = TileCol::wmo_span_in_grid(tx, ty, &tri_c) else {
                    continue;
                };
                for ly in y0..=y1 {
                    for lx in x0..=x1 {
                        t.doodad_cells[(ly * WMO_GRID + lx) as usize].push(tri_c);
                    }
                }
            }
            if start.elapsed().as_millis() >= 2 {
                break;
            }
        }
        if t.modd_next >= t.modd.len() {
            if !t.modd.is_empty() {
                let folded: usize = t.doodad_cells.iter().map(Vec::len).sum();
                eprintln!(
                    "bn_player: tile ({},{}) modd: {} placements, {folded} doodad grid tris",
                    tx,
                    ty,
                    t.modd.len()
                );
            }
            // Folded: the placement list (a city's runs to thousands) is dead weight.
            t.modd = Vec::new();
        }
        // The rest of the walking window folds too, nearest tile first, once the
        // body's own tile is whole. `bn_ground_clamp_z` answers "no floor yet"
        // while a tile owes its WMO set, and a remote unit's floor is that same
        // cast: a neighbour that never folds leaves every unit inside it on the
        // server's Z, which reads as an NPC hanging above the grass until the
        // player crosses the tile line. The work is finite, the models are
        // already in `cache`, and a whole window costs this two `wmo_ready`
        // checks, so it is not a per-frame cost.
        let owed: Vec<(i32, i32)> = self
            .tiles
            .iter()
            .filter(|(k, t)| **k != (tx, ty) && !(t.wmo_ready && t.cam_ready))
            .map(|(k, _)| *k)
            .collect();
        if !owed.is_empty() {
            let fold_start = std::time::Instant::now();
            for k in owed {
                let Some(t) = self.tiles.get_mut(&k) else {
                    continue;
                };
                build_wmo_collision_step(
                    t,
                    k.0,
                    k.1,
                    chain,
                    cache,
                    std::time::Duration::from_millis(2),
                );
                if fold_start.elapsed().as_millis() >= 8 {
                    break;
                }
            }
        }
    }

    /// Run `f` over the terrain triangles in the chunk under (x, y) and its
    /// eight neighbours. A tile's buckets hold only their own chunks, and the
    /// capsule is a third of a yard wide, so it sits on both sides of a chunk
    /// seam; the reference's queries span every chunk the shape touches. With
    /// a single bucket the floor (or the surface over the head) vanished for
    /// the last fraction of a yard before a seam - the `-8800` chunk edge is
    /// exactly on such a seam, where a body walked into terrain standing 2.5
    /// yd over its head.
    fn for_each_terrain_tri(&self, x: f32, y: f32, mut f: impl FnMut(&Tri)) {
        let (cx, cy) = world_to_chunk(x.clamp(-17066.0, 17066.0), y.clamp(-17066.0, 17066.0));
        for dy in -1..=1i32 {
            for dx in -1..=1i32 {
                // `world_to_chunk` names its first component after world y.
                let gx = cx as i32 + dx;
                let gy = cy as i32 + dy;
                if gx < 0 || gy < 0 {
                    continue;
                }
                let k = (gx / 16, gy / 16);
                let Some(tile) = self.tiles.get(&k) else {
                    continue;
                };
                let b = ((gy % 16) * 16 + (gx % 16)) as usize;
                let bucket = &tile.buckets[b];
                let cells = tile.terrain_cells[b];
                if cells[0] == TERRAIN_UNINDEXED {
                    for t in bucket {
                        f(t);
                    }
                    continue;
                }
                let c = TileCol::terrain_cell(x, y);
                for t in &bucket[cells[c] as usize..cells[c + 1] as usize] {
                    f(t);
                }
                for t in &bucket[cells[TERRAIN_TAIL] as usize..] {
                    f(t);
                }
            }
        }
    }

    /// The highest walkable surface under (x, y) at or below `ceil`, with the
    /// triangle's own world normal (WoW axes, up = +Z).
    pub(crate) fn ground_with_normal(&self, x: f32, y: f32, ceil: f32) -> Option<(f32, [f32; 3])> {
        let (tx, ty) = Self::tile_of(x, y);
        let mut best: Option<(f32, [f32; 3])> = None;
        let mut consider = |t: &Tri| {
            // The reference's one-sided trace (`0x632700`): a downward probe
            // keeps only faces wound up at it. A beam's underside is a ceiling
            // to the head, never the ground under the feet.
            if t.n[2] < -FACE_FACING_EPS {
                return;
            }
            if let Some(z) = t.height_at(x, y, ceil) {
                if best.map_or(true, |(bz, _)| z > bz) {
                    best = Some((z, t.n));
                }
            }
        };
        self.for_each_terrain_tri(x, y, |t| consider(t));
        if let Some(tile) = self.tiles.get(&(tx, ty)) {
            if let Some(i) = TileCol::wmo_cell(tx, ty, x, y) {
                for t in &tile.wmo_cells[i] {
                    consider(t);
                }
                for t in &tile.doodad_cells[i] {
                    consider(t);
                }
            }
        } else {
            // Crossing a border before the neighbour finished loading: any
            // loaded tile's WMO still answers in world coords.
            for (&(k0, k1), tile) in &self.tiles {
                if let Some(i) = TileCol::wmo_cell(k0, k1, x, y) {
                    for t in &tile.wmo_cells[i] {
                        consider(t);
                    }
                    for t in &tile.doodad_cells[i] {
                        consider(t);
                    }
                }
            }
        }
        best
    }

    /// The highest walkable surface under (x, y) at or below `ceil`.
    pub(crate) fn ground(&self, x: f32, y: f32, ceil: f32) -> Option<(f32, f32)> {
        self.ground_with_normal(x, y, ceil).map(|(z, n)| (z, n[2]))
    }

    /// The lowest downward-facing surface at or above `above` over (x, y): the
    /// head's ceiling. The same one-sided law from the other side, an upward
    /// probe keeping only faces wound down at it (`0x632700`), so a floor is
    /// never a ceiling and a beam's underside is always one. The mover itself
    /// sweeps the capsule ([`Self::capsule_sweep_z`]); this point probe stays
    /// for the beam tests.
    #[cfg(test)]
    fn ceiling(&self, x: f32, y: f32, above: f32) -> Option<f32> {
        let (tx, ty) = Self::tile_of(x, y);
        let mut best: Option<f32> = None;
        let mut consider = |t: &Tri| {
            if t.n[2] > -FACE_FACING_EPS {
                return;
            }
            if let Some(z) = t.height_at(x, y, f32::MAX) {
                if z >= above && best.is_none_or(|b| z < b) {
                    best = Some(z);
                }
            }
        };
        self.for_each_terrain_tri(x, y, |t| consider(t));
        if let Some(tile) = self.tiles.get(&(tx, ty)) {
            if let Some(i) = TileCol::wmo_cell(tx, ty, x, y) {
                for t in &tile.wmo_cells[i] {
                    consider(t);
                }
                for t in &tile.doodad_cells[i] {
                    consider(t);
                }
            }
        } else {
            for (&(k0, k1), tile) in &self.tiles {
                if let Some(i) = TileCol::wmo_cell(k0, k1, x, y) {
                    for t in &tile.wmo_cells[i] {
                        consider(t);
                    }
                    for t in &tile.doodad_cells[i] {
                        consider(t);
                    }
                }
            }
        }
        best
    }

    /// Whether the tile under (x, y) still owes its WMO floor set.
    /// `build_wmo_collision_step` folds a big model over many ticks (the
    /// 4096-vertex transform slice binds), and the terrain under an interior
    /// is holed in the ADT: until the fold finishes, a room's floor is not in
    /// the set and the probe answers with whatever lies below the building.
    /// A tile the archives lack never arrives, and is not owed.
    fn floors_folding(&self, x: f32, y: f32) -> bool {
        let k = Self::tile_of(x, y);
        match self.tiles.get(&k) {
            // 这个 tile 的 WMO 面还没折完（`wmo_inst < wmos.len()`）时，墙脚/街面
            // 还不在 `wmo_cells` 里：此时落座会坐到建筑下面的 ADT（暴风城 75.1 对
            // 街面 93.8），只能等到折完。以前这里只等 doodad 外壳，`bn_player_reset`
            // 的循环因此一跳就退，座位直接取到地形。
            Some(t) => t.wmo_inst < t.wmos.len() || !mover_fold_ready(t, MOVER_KIND_DOODAD),
            None => !self.missing.contains(&k),
        }
    }

    /// The terrain surface under (x, y): the ADT's own triangles, never a WMO
    /// floor or a doodad's hull. The portal cull's seed races this against the
    /// building floor (`0x6822a2`), so an interior under a hill stays inside
    /// while one below the open ground is dropped.
    pub(crate) fn terrain_z(&self, x: f32, y: f32) -> Option<f32> {
        let mut best: Option<f32> = None;
        let mut consider = |t: &Tri| {
            // One-sided like `ground`: an overhanging face is a ceiling.
            if t.n[2] < -FACE_FACING_EPS {
                return;
            }
            if let Some(z) = t.height_at(x, y, f32::MAX) {
                best = Some(best.map_or(z, |bz| bz.max(z)));
            }
        };
        self.for_each_terrain_tri(x, y, |t| consider(t));
        best
    }

    /// The floor a step-up would land on, advanced `STEP_UP_ADVANCE` from
    /// (`x`, `y`) along the travel: the reference's certify sweep (`0x636147`),
    /// settled onto a walkable floor higher than the feet. `None` means the
    /// steep face is a wall, not a step.
    fn step_up_landing(&self, x: f32, y: f32, dirx: f32, diry: f32) -> Option<f32> {
        if dirx == 0.0 && diry == 0.0 {
            return None;
        }
        let (ax, ay) = (x + dirx * STEP_UP_ADVANCE, y + diry * STEP_UP_ADVANCE);
        let (z, nz) = self.ground(ax, ay, self.pos[2] + STEP_UP_HEIGHT)?;
        if nz < GROUND_COS {
            return None; // only a standable floor certifies the step
        }
        (z - self.pos[2] > 0.05).then_some(z)
    }

    /// The destination's floor gate, the reference's walk resolver: a floor
    /// more than a step above the feet is a wall, unless the travel rides it
    /// (the foot cone, `0x631440`) or certifies a step-up landing ahead
    /// (`0x636147`). A drop never blocks - walking off a ledge is the snap's
    /// business (`0x6367b0`).
    fn floor_blocks(&self, x: f32, y: f32, dirx: f32, diry: f32) -> bool {
        let Some((z, nz)) = self.ground(x, y, self.pos[2] + STEP_UP_HEIGHT) else {
            // Nothing within reach. If the terrain there stands above the step
            // reach, it is a face too steep to climb and the body must not
            // enter it: walking it in sinks the capsule under the surface,
            // where `ground` finds no floor above the feet and the body drops
            // out of the world. Impassable chunks add a fence for the same
            // reason (`0x6aae2a`). A destination over a drop answers below the
            // feet instead, so walking off a cliff still falls.
            return self
                .terrain_z(x, y)
                .is_some_and(|t| t > self.pos[2] + STEP_UP_HEIGHT);
        };
        let rise = z - self.pos[2];
        if rise > STEP_UP_HEIGHT - 1.0e-3 {
            return true;
        }
        // A walkable face never blocks, and neither does a steep one at or
        // under the feet: walking off a kerb follows its bevel down.
        if nz >= GROUND_COS || rise <= 0.0 {
            return false;
        }
        // A steep edge rising inside the foot cone is ridden up its skirt; a
        // higher one must certify a step-up landing ahead.
        rise > FOOT_CONE_HEIGHT && self.step_up_landing(x, y, dirx, diry).is_none()
    }

    /// A steep destination floor inside the foot cone: the skirt the body
    /// rides up (`0x631440`, `0x635c00`), so a wall test at the destination
    /// does not stop the travel.
    fn destination_ride(&self, x: f32, y: f32) -> bool {
        let Some((z, nz)) = self.ground(x, y, self.pos[2] + STEP_UP_HEIGHT) else {
            return false;
        };
        let rise = z - self.pos[2];
        nz < GROUND_COS && rise > 0.0 && rise <= FOOT_CONE_HEIGHT
    }

    /// Run `f` over every liquid surface under (x, y) with its kind and world
    /// height: the ADT's MCLQ blocks plus every WMO's MLIQ, sampled from the
    /// body's own tile (or every loaded tile while its own is still arriving).
    fn for_each_liquid(&self, x: f32, y: f32, mut f: impl FnMut(benilla_formats::LiquidKind, f32)) {
        let (tx, ty) = Self::tile_of(x, y);
        let mut consider = |tile: &TileCol| {
            for m in &tile.liquids {
                if let Some(z) = liquid_height(m, x, y) {
                    f(m.kind, z);
                }
            }
            for (inst, m) in &tile.wmo_liquids {
                // Mirror the query into the model, sample there, and rotate the
                // surface point back out: rotation-independent, so a building
                // placed at any yaw still answers.
                let q = placement_quat(inst.rotation);
                let local = q_rot(
                    [-q[0], -q[1], -q[2], q[3]],
                    [x - inst.position[0], y - inst.position[1], 0.0],
                );
                if let Some(lz) = liquid_height(m, local[0], local[1]) {
                    let wz = q_rot(q, [local[0], local[1], lz])[2] + inst.position[2];
                    f(m.kind, wz);
                }
            }
        };
        match self.tiles.get(&(tx, ty)) {
            Some(tile) => consider(tile),
            // Border frame with the neighbour still loading.
            None => self.tiles.values().for_each(consider),
        }
    }

    /// The liquid surface over (x, y), the lowest of any stacked blocks
    /// so a stream over the sea reads as the
    /// stream). Magma and slime are swum in like water.
    fn water(&self, x: f32, y: f32) -> Option<f32> {
        let mut best: Option<f32> = None;
        self.for_each_liquid(x, y, |_, z| best = Some(best.map_or(z, |b: f32| b.min(z))));
        best
    }

    /// The liquid a point at (x, y, z) is submerged in, and that surface's
    /// height: the lowest surface over its XY that the point sits under, as
    /// `benilla-world`'s `submersion_claim_at` resolves the app camera. A
    /// water kind accepts a point up to [`SUBMERSION_EPS`] above the surface,
    /// since the probe tests the near rectangle's lowest corner; magma and
    /// slime compare strictly.
    pub(crate) fn liquid_at(
        &self,
        x: f32,
        y: f32,
        z: f32,
    ) -> Option<(benilla_formats::LiquidKind, f32)> {
        let mut best: Option<(benilla_formats::LiquidKind, f32)> = None;
        self.for_each_liquid(x, y, |kind, surface| {
            let eps = if kind.is_fullbright() {
                0.0
            } else {
                SUBMERSION_EPS
            };
            if z < surface + eps && best.is_none_or(|(_, b)| surface < b) {
                best = Some((kind, surface));
            }
        });
        best
    }

    /// Run `f` over every collision triangle within reach of `p`: the WMO and
    /// doodad cells around it, and the terrain chunks (the body's own tile, or
    /// every loaded tile while its own is still arriving). `true` stops the
    /// scan. The reference's body trace sees one audience - terrain, WMO walk
    /// faces and doodad hulls alike - so every test below reads this one.
    fn any_tri_near(&self, p: [f32; 3], mut f: impl FnMut(&Tri) -> bool) -> bool {
        let (tx, ty) = Self::tile_of(p[0], p[1]);
        let mut probe = |ktx: i32, kty: i32, tile: &TileCol| -> bool {
            let Some(i) = TileCol::wmo_cell(ktx, kty, p[0], p[1]) else {
                return false;
            };
            let (lx, ly) = (
                (i % WMO_GRID as usize) as i32,
                (i / WMO_GRID as usize) as i32,
            );
            for gy in (ly - 1)..=(ly + 1) {
                for gx in (lx - 1)..=(lx + 1) {
                    if !(0..WMO_GRID).contains(&gx) || !(0..WMO_GRID).contains(&gy) {
                        continue;
                    }
                    let cell = (gy * WMO_GRID + gx) as usize;
                    if tile.wmo_cells[cell].iter().any(&mut f)
                        || tile.doodad_cells[cell].iter().any(&mut f)
                    {
                        return true;
                    }
                }
            }
            // Terrain, and the fences of its impassable chunks, live in the
            // chunk buckets: the three-by-three chunks around the body.
            let (cx, cy) =
                world_to_chunk(p[0].clamp(-17066.0, 17066.0), p[1].clamp(-17066.0, 17066.0));
            let (cx, cy) = (cx as i32, cy as i32);
            for y in (cy - 1)..=(cy + 1) {
                for x in (cx - 1)..=(cx + 1) {
                    // The west/south map edge has no neighbour chunk, and the
                    // neighbour tile answers for its own chunks.
                    if x < 0 || y < 0 || x / 16 != ktx || y / 16 != kty {
                        continue;
                    }
                    let b = ((y % 16) * 16 + (x % 16)) as usize;
                    if tile.buckets[b].iter().any(&mut f) {
                        return true;
                    }
                }
            }
            false
        };
        if let Some(tile) = self.tiles.get(&(tx, ty)) {
            return probe(tx, ty, tile);
        }
        // Border frame with the tile still loading: scan what is loaded.
        self.tiles
            .iter()
            .any(|(&(k0, k1), tile)| probe(k0, k1, tile))
    }

    /// A steep solid face within `radius` of `p` (a wall; floors are excluded).
    /// Faces entirely below `step_base + STEP_UP_HEIGHT` are steps, not walls:
    /// the client's mover climbs them, so its wall test must not see them.
    #[cfg(test)]
    fn hit_steep(&self, p: [f32; 3], radius: f32, step_base: f32) -> bool {
        let r2 = radius * radius;
        self.any_tri_near(p, |t| {
            if t.n[2].abs() >= GROUND_COS {
                return false;
            }
            let top = t.v[0][2].max(t.v[1][2]).max(t.v[2][2]);
            if top <= step_base + STEP_UP_HEIGHT {
                return false;
            }
            let q = closest_on_tri(p, t);
            let d = [p[0] - q[0], p[1] - q[1], p[2] - q[2]];
            d[0] * d[0] + d[1] * d[1] + d[2] * d[2] < r2
        })
    }

    /// Horizontal blocking by a steep solid face, direction-blind: the
    /// capsule's three rings against walls. Kept for the probes; the mover
    /// itself asks [`Self::wall_normal`], which reads the travel.
    #[cfg(test)]
    fn wall_hit(&self, x: f32, y: f32, feet: f32) -> bool {
        let lo = feet + CAPSULE_RADIUS;
        let hi = feet + CAPSULE_HEIGHT - CAPSULE_RADIUS;
        (0..3).any(|k| {
            self.hit_steep(
                [x, y, lo + (hi - lo) * (k as f32 / 2.0)],
                CAPSULE_RADIUS,
                feet,
            )
        })
    }

    /// The horizontal normal of a steep face the travel enters at (`x`, `y`),
    /// and that face's top, or `None`. One-sided (`0x632700`): a face the motion
    /// approaches from its back is skipped, so walking along or away from a wall
    /// is not a hit and only the faces before the body stop it. Faces entirely
    /// below `feet + STEP_UP_HEIGHT` are steps, not walls. The top lets the
    /// caller tell a step it may climb (`top` at or under the landing) from a
    /// wall a floor behind a table must not certify a climb over.
    fn wall_normal(
        &self,
        x: f32,
        y: f32,
        feet: f32,
        dirx: f32,
        diry: f32,
    ) -> Option<([f32; 2], f32)> {
        let lo = feet + CAPSULE_RADIUS;
        let hi = feet + CAPSULE_HEIGHT - CAPSULE_RADIUS;
        let r2 = CAPSULE_RADIUS * CAPSULE_RADIUS;
        for k in 0..3 {
            let p = [x, y, lo + (hi - lo) * (k as f32 / 2.0)];
            let mut found: Option<([f32; 2], f32)> = None;
            self.any_tri_near(p, |t| {
                if t.n[2].abs() >= GROUND_COS {
                    return false; // a floor or a ceiling
                }
                let top = t.v[0][2].max(t.v[1][2]).max(t.v[2][2]);
                if top <= feet + STEP_UP_HEIGHT {
                    return false; // a curb the mover steps over
                }
                let hl = (t.n[0] * t.n[0] + t.n[1] * t.n[1]).sqrt();
                if hl < 1.0e-6 {
                    return false;
                }
                let n = [t.n[0] / hl, t.n[1] / hl];
                // The reference skips a face whose winding points along the
                // cast (`n·dir > FACING_EPS`): its back is toward the motion.
                if n[0] * dirx + n[1] * diry >= -FACE_FACING_EPS {
                    return false;
                }
                let q = closest_on_tri(p, t);
                let d = [p[0] - q[0], p[1] - q[1], p[2] - q[2]];
                if d[0] * d[0] + d[1] * d[1] + d[2] * d[2] >= r2 {
                    return false;
                }
                found = Some((n, top));
                true
            });
            if found.is_some() {
                return found;
            }
        }
        None
    }

    /// Whether the face hit at (`nx`, `ny`) may be climbed instead of blocking:
    /// a foot-cone ride or a certified step-up clears it only when the landing
    /// is at or above the face's own top. A floor *behind* a table or a railing
    /// certifies a step the reference's swept certify volume would reject, so
    /// without the top check the body climbs into the face and wedges.
    fn climb_clears_face(
        &self,
        nx: f32,
        ny: f32,
        dirx: f32,
        diry: f32,
        feet: f32,
        top: f32,
    ) -> bool {
        if let Some(z) = self.step_up_landing(nx, ny, dirx, diry) {
            if z + 0.05 >= top {
                return true;
            }
        }
        if self.destination_ride(nx, ny) {
            if let Some((z, nz)) = self.ground(nx, ny, feet + STEP_UP_HEIGHT) {
                if nz >= GROUND_COS && z + 0.05 >= top {
                    return true;
                }
            }
        }
        false
    }

    fn horizontal_step(&mut self, step: [f32; 2]) -> bool {
        if SWEPT_MOVER.load(Ordering::Relaxed) {
            self.horizontal_step_swept(step)
        } else {
            self.horizontal_step_point(step)
        }
    }

    /// The first face the capsule's horizontal sweep meets within `span` along
    /// (`dirx`,`diry`): the reference's shape cast (`0x632700`), the same
    /// one-sided gates as [`Self::capsule_sweep_z`] (floors and ceilings by
    /// their up component, a face approached from its back skipped) run over a
    /// conservative advance. There is no height gate here: the reference's sweep
    /// does not know a step from a railing, and which low face the body may walk
    /// past is the step certificate's answer, in the caller. The nearest contact
    /// wins, not the deepest overlap: the reference stops at the first face and
    /// never pushes the body out of one it already overlaps.
    fn sweep_wall_contact(
        &self,
        feet: [f32; 3],
        dirx: f32,
        diry: f32,
        span: f32,
    ) -> Option<WallContact> {
        let mut adv = 0.0f32;
        let mut prev_adv = 0.0f32;
        for _ in 0..8 {
            let x = feet[0] + dirx * adv;
            let y = feet[1] + diry * adv;
            let a = [x, y, feet[2] + CAPSULE_RADIUS];
            let b = [x, y, feet[2] + CAPSULE_HEIGHT - CAPSULE_RADIUS];
            let mut touch: Option<([f32; 2], f32, f32)> = None;
            let mut bound = span - adv;
            let mut closed: Option<([f32; 2], f32)> = None;
            self.any_tri_near([x, y, feet[2] + CAPSULE_HEIGHT * 0.5], |t| {
                if t.n[2].abs() >= GROUND_COS {
                    return false; // a floor or a ceiling (the vertical sweep's)
                }
                let top = t.v[0][2].max(t.v[1][2]).max(t.v[2][2]);
                let hl = (t.n[0] * t.n[0] + t.n[1] * t.n[1]).sqrt();
                if hl < 1.0e-6 {
                    return false;
                }
                let n2 = [t.n[0] / hl, t.n[1] / hl];
                if n2[0] * dirx + n2[1] * diry > -FACE_FACING_EPS {
                    return false; // approached from its back
                }
                let (ap, sp, inside) = capsule_tri_closest(a, b, t);
                let dx = sp[0] - ap[0];
                let dy = sp[1] - ap[1];
                let dz = sp[2] - ap[2];
                // The capsule's own reach is the full 3D gap to the axis. Only
                // the horizontal part tracks the sweep, but a face the body can
                // only reach by rising - the wall above a doorway, an eave
                // overhead - sits directly over the axis with the horizontal
                // gap under the radius, and the 2D test called it a wall at
                // dist 0: the body stopped dead in the door frame. `top` is
                // still read 2D, for the one-sided band below.
                let d2 = dx * dx + dy * dy;
                let gap = (d2 + dz * dz).sqrt();
                let along = dx * dirx + dy * diry;
                let closing = -(n2[0] * dirx + n2[1] * diry);
                // Where the contact is reported: the advance at which this face's
                // gap equals the radius. The march's own time of impact is exact
                // only for the closest feature pair at the position it measured,
                // and that pair changes mid-sweep (the perpendicular foot
                // entering the triangle), so a pass can land with the radius
                // already inside the face. A contact reported at that position
                // pins the body: the caller shortens the step to it, the next
                // frame starts overlapping the same face, and the one-sided law
                // then refuses every heading - measured live on the inn, 147-288
                // frames at 0.035-0.070 yd with the speed at zero. Backing the
                // contact off to the true touch point is what avian's shape cast
                // answers, and there is nothing to back off when the landing is
                // clean, so a face met head-on still stops the step at r+skin.
                let touch_dist = |gap: f32| -> f32 {
                    let rate = if closing > 1.0e-4 { closing } else { 1.0 };
                    let back = ((CAPSULE_RADIUS - gap) / rate).max(0.0) + 1.0e-4;
                    (adv - back).max(prev_adv)
                };
                if inside {
                    // The axis is through the face: deeper than any back-off
                    // computed from a gap, so the last probed-clear advance is
                    // the answer. The reference keeps it because the travel gate
                    // above already says this sweep drives into the plane, which
                    // is parry's `normal_vel < 0` for a straddling body.
                    touch = Some((n2, top, prev_adv));
                    return true;
                }
                if gap < CAPSULE_RADIUS {
                    // A face the travel is moving away from cannot be this
                    // sweep's contact. avian's cast starts overlapping here, and
                    // parry then answers `None` outright
                    // (`shape_cast_support_map_support_map.rs:38-40`: with
                    // `stop_at_penetration` off - `one_sided::cast_move:105` -
                    // `normal_vel = normal1 . vel12 >= 0.0` is separating and
                    // there is no hit). `normal1` runs from the face to the body,
                    // so `normal_vel` is this file's `-along`: a body seated in
                    // geometry walks out through the faces behind it, since the
                    // reference resolver has no push-out to do it any other way.
                    // Without this, the seam ribbon 0.186 yd west of the axis at
                    // (-9479.55,19.06) is reported as a wall at dist 0 while the
                    // walk heads east: the step is eaten, the caller zeroes the
                    // velocity and the walk creeps - the reported corner stick,
                    // where benilla's own mover covers 4.99 yd in two seconds and
                    // this lane covered 0.20.
                    if along <= 0.0 {
                        return false;
                    }
                    // Already within the capsule: the reference keeps this face
                    // only when a vertex is not more than `BACKFACE_BAND` behind
                    // the leading plane (`one_sided::behind_the_band`, run for a
                    // penetrating hit). Measured on the triangle's vertices, not
                    // on the nearest point: taking the closest point - or the
                    // capsule radius - as the band turns a seam sliver grazing
                    // the side into a wall, and the step then stops at dist 0 and
                    // the caller zeroes the velocity. That is the seam grab.
                    let lead = ap[0] * dirx + ap[1] * diry + CAPSULE_RADIUS;
                    let ahead =
                        t.v.iter()
                            .fold(f32::MIN, |m, v| m.max(v[0] * dirx + v[1] * diry - lead));
                    if ahead >= -BACKFACE_BAND {
                        touch = Some((n2, top, touch_dist(gap)));
                        return true;
                    }
                    return false;
                }
                // The radius closes at `-n·dir`; the marching rate is that
                // plane's own, never the current nearest point's track position.
                if closing <= 1.0e-4 {
                    return false;
                }
                // Which feature closes decides the time of impact, and the two
                // close differently enough that mixing them costs the walk. If
                // the shortest segment is perpendicular to the face, the
                // triangle's closest point is the foot of that perpendicular: it
                // slides with the body, so the gap shuts at the face's own rate
                // and the foot's own track position says nothing about the reach.
                // Capping that by `along` - the body-to-foot segment projected on
                // the travel - reports the wall at the foot's distance ahead, and
                // a face a couple yards to the side, angled 8 degrees off
                // parallel, has a foot a few microns ahead: the reach is then
                // `advance ~ 1e-5`, the zero-impact fallback names it as the
                // contact, and the body is told a wall 2.4 yd away is at distance
                // zero. Measured at (-9473.92,36.93,57.70) heading north, where
                // `gap=2.396`, `n=(+0.989,-0.148)`, closing 0.148, reach `along` =
                // 1e-5: a frozen frame, and the second wall of a corner supplies
                // the other one. If the closest point is an edge or a vertex
                // instead, the feature is fixed in space and the sweep passes it
                // the way a line passes a point - `|d - dir t| = r`, which has no
                // solution unless that line comes within the radius - and there
                // `along` is a real bound, since the feature cannot slide.
                let dn = dx * t.n[0] + dy * t.n[1] + dz * t.n[2];
                let reach = if dn * dn >= gap * gap * (1.0 - 1.0e-6) {
                    (gap - CAPSULE_RADIUS) / closing
                } else {
                    if along <= 0.0 {
                        return false; // the fixed feature is not ahead of the sweep
                    }
                    let miss = along * along - (gap * gap - CAPSULE_RADIUS * CAPSULE_RADIUS);
                    if miss < 0.0 {
                        return false; // this sweep never brings the capsule to it
                    }
                    along - miss.sqrt()
                };
                if reach < bound {
                    bound = reach;
                    closed = Some((n2, top));
                }
                false
            });
            if let Some((n, top, dist)) = touch {
                return Some(WallContact { dist, n, top });
            }
            let advance = bound.min(span - adv);
            if advance <= 1.0e-5 {
                // avian's shape cast answers a hit whose time of impact is zero,
                // never a miss: the face that closed the sweep here is the
                // contact. Reporting free travel instead drives the body through
                // it - a diagonal into an indoor corner ended 0.059 yd from the
                // wall, inside the 0.333 radius, where the one-sided sweep then
                // refuses every heading and the body is wedged for good.
                return closed.map(|(n, top)| WallContact { dist: adv, n, top });
            }
            if adv + advance >= span - 1.0e-6 {
                return None;
            }
            prev_adv = adv;
            adv += advance;
        }
        None
    }

    /// The capsule swept straight up or down by `delta` (negative falls): the
    /// reference's shape cast (`0x632700`), the axis closed against the
    /// one-sided set in one pass instead of sampling the height under one
    /// point. The point probe misses two things a sweep meets: a floor only the
    /// capsule's rim overhangs, and a floor the feet cross between two ticks on
    /// a long frame (a streaming hitch at terminal velocity jumps six yards).
    ///
    /// Each pass asks every face near the body for the closest distance from the
    /// capsule's axis. A face already within the radius is the contact; the
    /// others bound how far the capsule may go before any of them could be
    /// touched, `(gap - radius) / |n_z|`, capped by the vertical distance to
    /// that face's closest point (which no fall can pass unseen), and the
    /// closest bound is taken. A plane settles in one pass; an edge or a vertex
    /// needs a few.
    fn capsule_sweep_z(&self, feet: [f32; 3], delta: f32) -> Option<VerticalHit> {
        if delta.abs() < 1.0e-6 {
            return None;
        }
        let down = delta < 0.0;
        let span = delta.abs();
        let r = CAPSULE_RADIUS;
        let lo = feet[2] + r;
        let hi = feet[2] + CAPSULE_HEIGHT - r;
        let mid = [feet[0], feet[1], feet[2] + CAPSULE_HEIGHT * 0.5];
        let mut d = 0.0f32;
        for _ in 0..8 {
            let (a, b) = if down {
                ([feet[0], feet[1], lo - d], [feet[0], feet[1], hi - d])
            } else {
                ([feet[0], feet[1], lo + d], [feet[0], feet[1], hi + d])
            };
            let mut advance = span - d;
            let mut lim_nz = 0.0f32;
            let mut hit: Option<VerticalHit> = None;
            self.any_tri_near(mid, |t| {
                // The one-sided law from the cast's own side: a falling body
                // keeps the faces wound up at it and a rising one the faces
                // wound down, so a floor is never the head's ceiling and a
                // beam's underside is never ground. A near-vertical face is a
                // wall the horizontal pass owns, not something a vertical
                // sweep can end on.
                let nz = t.n[2];
                if down {
                    if nz < 0.15 {
                        return false;
                    }
                } else if nz > -0.15 {
                    return false;
                }
                let top = t.v[0][2].max(t.v[1][2]).max(t.v[2][2]);
                let bot = t.v[0][2].min(t.v[1][2]).min(t.v[2][2]);
                // A face entirely outside the swept capsule's band cannot be
                // touched; the cheap test saves the closest-point scan.
                if bot > feet[2] + CAPSULE_HEIGHT || top < feet[2] - span {
                    return false;
                }
                let (ap, sp, inside) = capsule_tri_closest(a, b, t);
                let gap = {
                    let dx = ap[0] - sp[0];
                    let dy = ap[1] - sp[1];
                    let dz = ap[2] - sp[2];
                    (dx * dx + dy * dy + dz * dz).sqrt()
                };
                // Only the cap facing the travel can be touched: a face whose
                // nearest point is level with or above the bottom sphere's
                // centre is a graze, not support. Walking off a kerb, the ledge
                // corner sat exactly at the sphere's equator (gap == r), the
                // advance converged to zero and the body rested on its own edge
                // instead of falling.
                let cap_ok = if down {
                    sp[2] <= feet[2] + CAPSULE_RADIUS + 1.0e-4
                } else {
                    sp[2] >= feet[2] + CAPSULE_HEIGHT - CAPSULE_RADIUS - 1.0e-4
                };
                if !inside && !cap_ok {
                    return false;
                }
                if inside || gap <= r {
                    if inside || cap_ok {
                        hit = Some(VerticalHit { dist: d, nz });
                        return true;
                    }
                    return false;
                }
                // The vertical gap to the closest feature caps the advance:
                // whatever the feature's own normal says, the capsule cannot
                // pass a point it is falling toward without covering that.
                let vgap = if down { ap[2] - sp[2] } else { sp[2] - ap[2] };
                let closing = nz.abs().max(0.15);
                // A feature level with or beside the capsule bounds nothing.
                let cap = if vgap > 0.0 { vgap } else { f32::MAX };
                let bound = ((gap - r) / closing * 0.9).min(cap);
                if bound < advance {
                    advance = bound;
                    lim_nz = nz;
                }
                false
            });
            if let Some(h) = hit {
                return Some(h);
            }
            if advance <= 1.0e-6 {
                // The passes converged onto a face without entering its
                // radius: that is the contact.
                return Some(VerticalHit {
                    dist: d,
                    nz: lim_nz,
                });
            }
            d += advance;
            if d >= span - 1.0e-6 {
                // The whole travel is clear. (Returning a contact here made
                // every fall and every jump end on its first frame.)
                return None;
            }
        }
        None
    }

    /// Whether this tile's own WMO collision set is still folding: the world
    /// query gate ([`Self::capsule_sweep_z`]'s `may_resolve` counterpart). The
    /// reference loads a model's collision before the body can move into it;
    /// ours is folded over several ticks, and until it lands a query under the
    /// building answers with the terrain below it - a worse answer than none.
    ///
    /// The bound is the reference's *stall* budget, not wall clock
    /// (`benilla-app/src/player/world_focus.rs:127-146`): the deadline is pushed every frame the
    /// fold's ledger changes, so a cold city load keeps the body held while its geometry is
    /// arriving, and only a fold that changes nothing for the whole budget releases. Cutting a
    /// progressing fold at a fixed time is what drops a body through the street it is standing on.
    fn collision_folding_here(&mut self, dt: f32, mover_lane: bool) -> bool {
        let here = Self::tile_of(self.pos[0], self.pos[1]);
        // 门问的是「这一条道要读的那叠几何到齐没有」，两本账各归各的道：
        // * mover 道只查物理世界，一帧也没读过 tile 的 grid（见 [`MOVER_TILE_KINDS`] 上方那段），
        //   要等的是 placement 块进没进世界。
        // * 旧道（水面、游泳起跳的弹道窗口，以及 `bn.CollisionSolver` = 0）查的是 ffi 自己的
        //   ray 面集合，要等的是脚下这格的折叠光标。
        let folding = if mover_lane {
            self.wmo_blocks_owed(here)
        } else {
            matches!(self.tiles.get(&here), Some(t) if t.wmo_inst < t.wmos.len())
        };
        let counters = self.wmo_gate_counters(here);
        let progressed = counters != self.wmo_gate_seen;
        self.wmo_gate_seen = counters;
        if !folding {
            self.wmo_gate_wait = 0.0;
            self.wmo_gate_tile = here;
            return false;
        }
        if self.wmo_gate_tile != here {
            self.wmo_gate_tile = here;
            self.wmo_gate_wait = 0.0;
            return true;
        }
        if progressed {
            self.wmo_gate_wait = 0.0;
        } else {
            self.wmo_gate_wait += dt;
        }
        self.wmo_gate_wait < WMO_GATE_MAX_S
    }

    /// 折叠这一帧的账，用来回答「流还在不在动」：参考那份看六个流计数器
    /// （`world_focus.rs:127`），这里能看见的是窗子大小、脚下 tile 的折叠光标、列到的
    /// placement 数、真进了物理世界的块数、排在待交那一叠里的块数。
    fn wmo_gate_counters(&self, here: (i32, i32)) -> [u64; 5] {
        let t = self.tiles.get(&here);
        [
            self.tiles.len() as u64,
            t.map_or(u64::MAX, |t| t.wmo_inst as u64),
            self.wmo_blocks.len() as u64,
            self.wmo_blocks
                .values()
                .filter(|b| b.slot != WmoBlock::NONE)
                .count() as u64,
            self.wmo_to_install.len() as u64,
        ]
    }

    /// One frame's horizontal travel through the collision set: the reference's
    /// `one_sided::move_and_slide`, transcribed to the mover's 2D travel. A
    /// sweep, the faces it meets kept as an accumulating set of slide planes
    /// (this pass's contact *and* every face the capsule already touches), the
    /// travel re-projected onto all of them at once, and the frame's budget
    /// spent on what was actually travelled - so a junction resolves into a
    /// slide along the second face instead of a re-sweep against the first. No
    /// depenetration, and no height gate: only a certified step-up or foot-cone
    /// ride (`climb_clears_face`, the reference's `step_probe`) walks past a low
    /// face; everything else is a face. Returns whether the body moved.
    fn horizontal_step_swept(&mut self, step: [f32; 2]) -> bool {
        let start = [self.pos[0], self.pos[1]];
        // The frame's step is the reference's `delta_time * velocity`: it is the
        // travel direction and the whole budget at once, so `time_left` counts
        // the fraction of it still unspent.
        let mut vel = step;
        let mut time_left = 1.0f32;
        for _ in 0..SLIDE_ITERATIONS {
            // The reference re-seeds the plane set every pass
            // (`one_sided::move_and_slide:285`, `planes = config.planes.clone()`):
            // the faces that shut the previous direction do not hold the slide.
            let mut planes: Vec<[f32; 2]> = Vec::new();
            let speed = (vel[0] * vel[0] + vel[1] * vel[1]).sqrt();
            let dist = time_left * speed;
            if dist < SLIDE_MIN_TRAVEL {
                break;
            }
            let (dirx, diry) = (vel[0] / speed, vel[1] / speed);
            let Some(c) = self.sweep_wall_contact(self.pos, dirx, diry, dist) else {
                let nx = self.pos[0] + vel[0] * time_left;
                let ny = self.pos[1] + vel[1] * time_left;
                if self.floor_blocks(nx, ny, dirx, diry) {
                    break;
                }
                self.pos[0] = nx;
                self.pos[1] = ny;
                break;
            };
            // avian's skin pull-back, `skin / max(-n·dir, DOT_EPSILON)` short of
            // the surface and never negative (`one_sided::cast_move:168`).
            let closing = (-(c.n[0] * dirx + c.n[1] * diry)).max(SLIDE_DOT_EPSILON);
            let travel = (c.dist - SKIN_WIDTH / closing).max(0.0);
            // A face the step certificate clears is ridden, not stopped at: the
            // reference's `on_hit` turns the velocity up over a certified low
            // edge (`mover.rs:496`, `foot_cone_ride`) and keeps its travel - the
            // rise is the vertical mover's job. Only a body on its feet has a
            // step to certify, so this is also what stops a jump crossing a
            // fence's upper rail.
            if self.grounded
                && self.climb_clears_face(
                    self.pos[0] + dirx * dist,
                    self.pos[1] + diry * dist,
                    dirx,
                    diry,
                    self.pos[2],
                    c.top,
                )
            {
                self.pos[0] += dirx * dist;
                self.pos[1] += diry * dist;
                break;
            }
            // The budget is spent on what was travelled; the rest of the frame
            // slides along the planes the rest of the loop collects.
            time_left -= time_left * (travel / dist);
            self.pos[0] += dirx * travel;
            self.pos[1] += diry * travel;
            // The reference's `on_hit` runs before the plane is pushed and
            // shears the velocity on every steep contact it meets
            // (`benilla-app`'s `mover.rs:677-688`, `steep_contact_shear`): the
            // into-face horizontal component is taken out exactly, so the next
            // pass's cast gate (`n·dir > FACING_EPS`, `one_sided.rs:92`) sees a
            // tangent face and no hit at all. The plane projection below cannot
            // do this on its own - its cone test tolerates `n·v` down to
            // `-DOT_EPSILON` (`velocity_project.rs:36`), while the cast rejects
            // a face from `n·dir = -1e-5` on: inside that band a face the body
            // already touches blocks the sweep at distance zero and spends no
            // budget, and the frame ends with nothing moved. Measured on the
            // Trade District bevel at (-8625.03, 656.25), where the walk dead-
            // locked in exactly this band.
            shear_steep_contact(&mut vel, c.n);
            push_slide_plane(&mut planes, c.n, vel);
            for n in self.slide_planes_at(self.pos, vel) {
                if planes.len() >= SLIDE_MAX_PLANES {
                    break;
                }
                shear_steep_contact(&mut vel, n);
                push_slide_plane(&mut planes, n, vel);
            }
            vel = project_travel_2d(vel, &planes);
        }
        self.pos[0] != start[0] || self.pos[1] != start[1]
    }

    /// The faces the capsule touches at `feet` that are slide planes for a
    /// travel of `vel`: the reference's contact pass (`one_sided::for_each_contact`)
    /// with avian's prediction of `2 · skin`. Its gates, in this file's terms:
    /// no floor or ceiling, the authored normal not pointing along the travel
    /// (`n·dir > FACING_EPS` is its back), a face the body is already past the
    /// band of is no plane either - the sweep never reports it, so the slide
    /// must not invent it.
    fn slide_planes_at(&self, feet: [f32; 3], vel: [f32; 2]) -> Vec<[f32; 2]> {
        let mut out = Vec::new();
        let speed = (vel[0] * vel[0] + vel[1] * vel[1]).sqrt();
        if speed < 1.0e-6 {
            return out;
        }
        let (dirx, diry) = (vel[0] / speed, vel[1] / speed);
        let a = [feet[0], feet[1], feet[2] + CAPSULE_RADIUS];
        let b = [feet[0], feet[1], feet[2] + CAPSULE_HEIGHT - CAPSULE_RADIUS];
        self.any_tri_near([feet[0], feet[1], feet[2] + CAPSULE_HEIGHT * 0.5], |t| {
            if t.n[2].abs() >= GROUND_COS {
                return false; // a floor or a ceiling
            }
            let hl = (t.n[0] * t.n[0] + t.n[1] * t.n[1]).sqrt();
            if hl < 1.0e-6 {
                return false;
            }
            let n2 = [t.n[0] / hl, t.n[1] / hl];
            if n2[0] * dirx + n2[1] * diry > -FACE_FACING_EPS {
                return false; // the travel runs along its back
            }
            let (ap, sp, inside) = capsule_tri_closest(a, b, t);
            let dx = sp[0] - ap[0];
            let dy = sp[1] - ap[1];
            let dz = sp[2] - ap[2];
            let gap = (dx * dx + dy * dy + dz * dz).sqrt();
            if !inside && gap >= CAPSULE_RADIUS + SLIDE_CONTACT_PREDICTION {
                return false; // not a contact within the prediction
            }
            // The reference's front-side law, run on every contact of this pass
            // (`one_sided::for_each_contact:409`: `if c.normal1.dot(n) <= 0.0
            // { continue }`, "behind a face, its plane does not exist for
            // movement"). `normal1` is the contact normal pointing from the face
            // to the mover, so a body seated past the winding sees it oppose `n`
            // and the slide gains no plane from that face; an axis-through pair
            // reports the authored normal itself, so it stays.
            let closing_side = dx * t.n[0] + dy * t.n[1] + dz * t.n[2];
            if !inside && closing_side >= 0.0 {
                return false;
            }
            if inside || gap < CAPSULE_RADIUS {
                // Penetrating: `one_sided::behind_the_band`, on the vertices.
                let lead = ap[0] * dirx + ap[1] * diry + CAPSULE_RADIUS;
                let ahead =
                    t.v.iter()
                        .fold(f32::MIN, |m, v| m.max(v[0] * dirx + v[1] * diry - lead));
                if ahead < -BACKFACE_BAND {
                    return false;
                }
            }
            if !out.contains(&n2) {
                out.push(n2);
            }
            false
        });
        out
    }

    /// The one-destination point test the mover used before `bn.SweptMover`:
    /// the whole frame's step is tested only at its end, so a step longer than
    /// the capsule radius can land beyond a wall and be waved through. Kept
    /// verbatim as the rollback.
    fn horizontal_step_point(&mut self, step: [f32; 2]) -> bool {
        let start = [self.pos[0], self.pos[1]];
        let mut rem = step;
        for _ in 0..3 {
            let len = (rem[0] * rem[0] + rem[1] * rem[1]).sqrt();
            if len < 1.0e-6 {
                break;
            }
            let (dirx, diry) = (rem[0] / len, rem[1] / len);
            let (nx, ny) = (self.pos[0] + rem[0], self.pos[1] + rem[1]);
            if let Some((n, _top)) = self.wall_normal(nx, ny, self.pos[2], dirx, diry) {
                if self.destination_ride(nx, ny)
                    || self.step_up_landing(nx, ny, dirx, diry).is_some()
                {
                    self.pos[0] = nx;
                    self.pos[1] = ny;
                    return true;
                }
                let into = rem[0] * n[0] + rem[1] * n[1];
                rem = [rem[0] - into * n[0], rem[1] - into * n[1]];
                continue;
            }
            if self.floor_blocks(nx, ny, dirx, diry) {
                break;
            }
            self.pos[0] = nx;
            self.pos[1] = ny;
            return true;
        }
        self.pos[0] != start[0] || self.pos[1] != start[1]
    }

    /// The framing pivot for this frame: the standing/swimming preset above
    /// the feet, run through the water corridor.
    fn camera_pivot(&self) -> [f32; 3] {
        let target = if self.swimming {
            CAM_PIVOT_SWIM
        } else {
            CAM_PIVOT_STAND
        }
        .clamp(CAM_PIVOT_FLOOR, CAM_PIVOT_CEIL);
        let h = camera_pivot_height(target, self.pivot_height, self.surface, self.pos[2]);
        [self.pos[0], self.pos[1], self.pos[2] + h]
    }

    /// The orbit's forward (up-positive pitch) in WoW axes: the eye sits at
    /// `pivot - fwd * boom`.
    pub(crate) fn camera_fwd(&self) -> [f32; 3] {
        let (sp, cp) = self.cam_pitch.sin_cos();
        let (sy, cy) = self.cam_yaw.sin_cos();
        [cp * cy, -cp * sy, sp]
    }

    pub(crate) fn water_position(&self) -> [f32; 3] {
        self.pos
    }

    pub(crate) fn water_yaw(&self) -> f32 {
        self.yaw
    }

    pub(crate) fn is_swimming(&self) -> bool {
        self.swimming
    }

    pub(crate) fn water_contact(&self) -> Option<(benilla_formats::LiquidKind, f32)> {
        self.liquid_at(self.pos[0], self.pos[1], self.pos[2])
    }

    /// Where the boom first meets something solid, `max` yards out. Every WMO
    /// face counts, a roof exactly like a wall: leaving ceilings to a floor
    /// probe let the eye rise through a roof (and through the city wall's
    /// arch stones) instead of stopping under it. The terrain buckets and the
    /// doodads' hulls are solid the same way, so the camera's ray sweeps one
    /// world, not just the building the player stands in.
    fn boom_hit(&self, from: [f32; 3], dir: [f32; 3], max: f32) -> Option<f32> {
        let end = [
            from[0] + dir[0] * max,
            from[1] + dir[1] * max,
            from[2] + dir[2] * max,
        ];
        let mut best: Option<f32> = None;
        let mut scan = |tx: i32, ty: i32, tile: &TileCol| {
            let (ax, ay) = TileCol::wmo_local(tx, ty, from[0], from[1]);
            let (bx, by) = TileCol::wmo_local(tx, ty, end[0], end[1]);
            for gy in ay.min(by).saturating_sub(WMO_MARGIN)..=ay.max(by).saturating_add(WMO_MARGIN)
            {
                for gx in
                    ax.min(bx).saturating_sub(WMO_MARGIN)..=ax.max(bx).saturating_add(WMO_MARGIN)
                {
                    if !(0..WMO_GRID).contains(&gx) || !(0..WMO_GRID).contains(&gy) {
                        continue;
                    }
                    let i = (gy * WMO_GRID + gx) as usize;
                    for t in &tile.cam_cells[i] {
                        keep_nearest(
                            &mut best,
                            sphere_hit(from, dir, t, CAM_PROBE_RADIUS, max),
                            max,
                        );
                    }
                    // The camera set folds after the floor set; until it latches,
                    // the walking faces still stop the eye (a superset is safe,
                    // an empty set would let the boom through the building).
                    if !tile.cam_ready {
                        for t in &tile.wmo_cells[i] {
                            keep_nearest(
                                &mut best,
                                sphere_hit(from, dir, t, CAM_PROBE_RADIUS, max),
                                max,
                            );
                        }
                    }
                    for d in &tile.doodad_cells[i] {
                        keep_nearest(
                            &mut best,
                            sphere_hit(from, dir, d, CAM_PROBE_RADIUS, max),
                            max,
                        );
                    }
                }
            }
        };
        let k0 = Self::tile_of(from[0], from[1]);
        let k1 = Self::tile_of(end[0], end[1]);
        match self.tiles.get(&k0) {
            Some(tile) => {
                scan(k0.0, k0.1, tile);
                if k1 != k0 {
                    if let Some(tile) = self.tiles.get(&k1) {
                        scan(k1.0, k1.1, tile);
                    }
                }
            }
            // Border frame with the tile still loading: scan what is loaded.
            None => {
                for (&(tx, ty), tile) in &self.tiles {
                    scan(tx, ty, tile);
                }
            }
        }
        // Terrain: the chunks the segment's XY span crosses, in whichever
        // tile owns them. A hillside stops the eye like a wall does.
        let (c0x, c0y) = world_to_chunk(
            from[0].clamp(-17066.0, 17066.0),
            from[1].clamp(-17066.0, 17066.0),
        );
        let (c1x, c1y) = world_to_chunk(
            end[0].clamp(-17066.0, 17066.0),
            end[1].clamp(-17066.0, 17066.0),
        );
        for cy in c0y.min(c1y)..=c0y.max(c1y) {
            for cx in c0x.min(c1x)..=c0x.max(c1x) {
                let (tx, ty) = (cx / 16, cy / 16);
                let Some(tile) = self.tiles.get(&(tx as i32, ty as i32)) else {
                    continue;
                };
                let b = ((cy % 16) * 16 + (cx % 16)) as usize;
                for t in &tile.buckets[b] {
                    keep_nearest(
                        &mut best,
                        sphere_hit(from, dir, t, CAM_PROBE_RADIUS, max),
                        max,
                    );
                }
            }
        }
        best
    }

    /// The camera arm as benilla lays it out: from the capsule's top hemisphere
    /// centre (`benilla-app`'s `head`) to the seat behind the pivot. The eye is
    /// `head + boom * frac`, so a fully pulled-in arm sits on the head, never on
    /// the pivot.
    fn camera_boom(&self) -> ([f32; 3], [f32; 3], f32) {
        let pivot = self.camera_pivot();
        let fwd = self.camera_fwd();
        let head = [
            self.pos[0],
            self.pos[1],
            self.pos[2] + CAPSULE_HEIGHT - CAPSULE_RADIUS,
        ];
        let seat = [
            pivot[0] - fwd[0] * self.cam_distance,
            pivot[1] - fwd[1] * self.cam_distance,
            pivot[2] - fwd[2] * self.cam_distance,
        ];
        let boom = [seat[0] - head[0], seat[1] - head[1], seat[2] - head[2]];
        (
            head,
            seat,
            (boom[0] * boom[0] + boom[1] * boom[1] + boom[2] * boom[2]).sqrt(),
        )
    }

    /// `benilla-world`'s `cast_camera`: the solid sphere sweep, then the
    /// waterline ray, whichever is nearer. The waterline has no radius in the
    /// reference, so the eye parks exactly on the surface.
    fn camera_hit(&self, from: [f32; 3], boom: [f32; 3], len: f32) -> Option<f32> {
        if len <= 0.0 {
            return Some(0.0);
        }
        let dir = [boom[0] / len, boom[1] / len, boom[2] / len];
        let mut best = self.boom_hit(from, dir, len);
        if let Some(s) = self.surface {
            if from[2] > s {
                let end_z = from[2] + boom[2];
                if end_z < s {
                    keep_nearest(
                        &mut best,
                        Some((from[2] - s) / (from[2] - end_z) * len),
                        len,
                    );
                }
            }
        }
        best
    }

    /// The lowest upward-facing WMO surface over (x, y) between `floor` and
    /// `floor + max_rise`: the street a spawn under a city should stand on
    /// (ADT terrain under a WMO footprint is holed, so the raw terrain height
    /// leaves the player below the city).
    fn lowest_floor_above(&self, x: f32, y: f32, floor: f32, max_rise: f32) -> Option<f32> {
        let (tx, ty) = Self::tile_of(x, y);
        let tile = self.tiles.get(&(tx, ty))?;
        let i = TileCol::wmo_cell(tx, ty, x, y)?;
        let mut best: Option<f32> = None;
        for t in &tile.wmo_cells[i] {
            if t.n[2] < GROUND_COS {
                continue; // a ceiling or a wall is not a street
            }
            if let Some(z) = t.height_at(x, y, floor + max_rise) {
                if z > floor + 0.1 && best.map_or(true, |b| z < b) {
                    best = Some(z);
                }
            }
        }
        best
    }

    /// Roam mode: fly where the body faces (the mouse still turns the aim),
    /// W/A/S/D level, Space/Ctrl vertical, with no gravity, collision or water.
    /// The camera keeps the third-person framing but skips the boom probe, so
    /// walls and floors never pull it into the body.
    fn tick_fly(&mut self, dt: f32, look_held: bool) {
        let forward = self.input.forward.clamp(-1.0, 1.0);
        let strafe = self.input.strafe.clamp(-1.0, 1.0);
        let up = self.input.up.clamp(-1.0, 1.0);
        let turn = self.input.turn.clamp(-1.0, 1.0);
        if turn != 0.0 {
            let d = turn * TURN_RATE * TURN_RATE_MOVING * dt;
            self.yaw = wrap_pi(self.yaw + d);
            if !look_held {
                self.cam_yaw = wrap_pi(self.cam_yaw - d);
            }
        }
        let (sy, cy) = self.yaw.sin_cos();
        let mut v = [cy * forward + sy * strafe, sy * forward - cy * strafe, up];
        let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
        if len > 1.0 {
            for c in &mut v {
                *c /= len;
            }
        }
        for i in 0..3 {
            self.pos[i] += v[i] * FLY_SPEED * dt;
        }
        self.vel = [0.0; 3];
        self.grounded = false;
        self.swimming = false;
        self.surface = None;
        self.void_time = 0.0;
        self.fall_time = 0.0;
        // Body: the aim plus the walking side-step swing; a level flight
        // otherwise faces where it flies.
        let offset = strafe_body_offset(forward, strafe);
        if offset != 0.0 {
            self.model_yaw = ease_strafe_yaw(self.model_yaw, self.yaw, offset, dt);
        } else {
            self.model_yaw = self.yaw;
        }
        self.body_turn_step = 0.0;
        // Smart follow behind the aim, as on the ground; a held drag freezes
        // it (`camera`'s `FollowRig::advance` cancels while `look_held`).
        if forward.abs() + strafe.abs() > 0.01 && !look_held {
            let target = wrap_pi(-self.yaw);
            let d = wrap_pi(target - self.cam_yaw);
            let max = FOLLOW_RATE * dt;
            self.cam_yaw = wrap_pi(self.cam_yaw + d.clamp(-max, max));
        }
        let glide = CAM_PIVOT_SMOOTH * dt;
        self.pivot_height += (CAM_PIVOT_STAND - self.pivot_height).clamp(-glide, glide);
        self.attack_left = (self.attack_left - dt).max(0.0);
        let step_d = 8.33 * dt;
        self.cam_distance += (self.cam_target_distance - self.cam_distance).clamp(-step_d, step_d);
        self.cam_live = self.camera_boom().2;
    }

    /// Read the server's combat, cast and death state for our own guid, and
    /// advance the swing cycle and the overlay's weight.
    fn sample_server_state(&mut self, dt: f32) {
        // The mount is the server's (`UNIT_FIELD_MOUNTDISPLAYID`); the local
        // M-key preview only stands in when no server field does.
        self.server_mount = crate::net::ui_self_mount_display();
        self.mounted = self.server_mount != 0 || self.mount_preview;
        self.cast = crate::net::ui_self_cast();
        let fields = crate::net::ui_self_fields();
        self.dead = fields.as_ref().is_some_and(|f| f.unit_is_dead());
        // The stand byte rides the same record: it is the echo the local commit waits for.
        self.server_stand = fields.as_ref().map_or(0, |f| f.unit_stand_state());
        self.posture_dead = fields
            .as_ref()
            .is_some_and(|f| f.unit_is_dead() || f.unit_dynflag_dead());
        // `0x6045b0`: the ding rides the `UNIT_FIELD_LEVEL` edge, not `SMSG_LEVELUP_INFO`, which
        // only carries the chat's gains and can land on either side of the update.
        if let Some(level) = fields.as_ref().and_then(|f| f.unit_level()) {
            self.ding_owed |= self.level_seen != 0 && level != self.level_seen;
            self.level_seen = level;
        }
        // What is committed picks the mask, never whether the clip plays: the cast
        // rides the torso over the legs (`0x60f34c`, `creature_anim::route_cast_visuals`)
        // and owns the whole body when the legs are doing nothing.
        let want = if !self.dead
            && !self.mounted
            && self.grounded
            && (self.cast_active() || self.swing_active())
        {
            1.0
        } else {
            0.0
        };
        self.overlay_weight += (want - self.overlay_weight) * (1.0 - (-dt / OVERLAY_BLEND).exp());
        if self.overlay_weight < 0.01 {
            self.overlay_weight = 0.0;
        }
    }

    /// 服务端自指 spline 的一帧（冲锋、taxi 落地、恐惧）：XY 走它给的路径，地面路径的 Z 取路径
    /// 脚下那层（`0x616cec` 抹掉 Δz、`0x634040` 重新落地），朝向取切线；步态按路径速度与其
    /// `SPLINEFLAG_RUNMODE`。返回 `false` 表示这条路径已结束，本帧交回常规的落地与镜头解析。
    ///
    /// 这里刻意不置 `mover_dirty`：那面旗要重建碰撞世界，每帧立它就是在路径上反复重装，冲锋
    /// 因此一顿一顿的。步进体由 `mover_tick` 的 `pos != mover_pose` 自己重新入座。
    fn tick_self_ride(&mut self, ride: &crate::net::SelfRide) -> bool {
        let mut pos = ride.pos;
        if ride.grounded {
            pos[2] = self
                .ground(pos[0], pos[1], pos[2] + RIDE_GROUND_UP)
                .filter(|(z, _)| pos[2] - z <= RIDE_GROUND_DOWN)
                .map_or(pos[2], |(z, _)| z);
        }
        self.pos = pos;
        if let Some(facing) = ride.facing {
            self.yaw = facing;
        }
        self.model_yaw = self.yaw;
        self.last_ground = pos;
        self.mover.set_pose(pos);
        self.mover_pose = pos;
        if ride.finished {
            // 路径终点是 ACK 报出去、也是常规控制接手的姿势：速度清零、让本帧剩下的落地解析
            // 去找这一层的地板（`server_ride.rs`  ending a ride the same way）。
            self.input = Input::default();
            self.ui_jump = false;
            self.vel = [0.0; 3];
            self.grounded = false;
            return false;
        }
        // 动画的档位读 `vel` 与 input：路径带着前冲，run_mode 决定跑还是走。
        self.vel = [
            self.yaw.cos() * ride.speed,
            self.yaw.sin() * ride.speed,
            0.0,
        ];
        self.input.forward = 1.0;
        self.input.walk = !ride.run_mode;
        self.grounded = true;
        self.snap_pending = false;
        self.void_time = 0.0;
        true
    }

    /// One frame of the talk walk (`0x611130`'s mode 5): the player's own axes end it before any
    /// synthetic one is read (`0x60fb60`), and while it holds the body turns onto the unit and then
    /// holds forward. The turn is capped to what the frame can spend, so the body lines up on the
    /// bearing instead of orbiting it; the reference turns at `automoveturnspeed*` (800/1200 deg/s),
    /// which is past this mover's own key rate.
    fn tick_talk_walk(&mut self, dt: f32) {
        if self.talk_walk == 0 {
            self.talk_walk = crate::net::take_talk_walk();
        }
        let guid = self.talk_walk;
        if guid == 0 {
            return;
        }
        // The hand is judged on its own sources (`0x60fb60` runs from the keydown), never on
        // `input`, which this walk writes too: reading the merged axes here made the walk's own
        // forward cancel it on the next frame, so the body stuttered instead of approaching.
        let hands = self.ui_input.is_some_and(|[f, s, _]| f != 0.0 || s != 0.0)
            || self.host_axes[0] != 0.0
            || self.host_axes[1] != 0.0
            || self.host_axes[2] != 0.0
            || self.input.jump;
        self.input.forward = 0.0;
        self.input.turn = 0.0;
        if hands {
            crate::net::walk_trace(format_args!("cancel ui={:?} host={:?}", self.ui_input, self.host_axes));
            self.talk_walk = 0;
            return;
        }
        let Some(at) = crate::net::talk_walk_frame(self.pos, guid) else {
            self.talk_walk = 0;
            return;
        };
        let bearing = (at[1] - self.pos[1]).atan2(at[0] - self.pos[0]);
        let delta = wrap_pi(bearing - self.yaw);
        if delta.abs() > 0.05 {
            self.input.turn = (delta / (TURN_RATE * TURN_RATE_MOVING * dt)).clamp(-1.0, 1.0);
            return;
        }
        self.input.forward = 1.0;
    }

    /// One frame: integrate benilla's locomotion, resolve the floor, then place
    /// the camera. `dt` is clamped like the client's frame slice.
    fn tick(&mut self, dt: f32) {
        // Consume the drag latch first: the host reports the held look button
        // on every frame, including frames with no pointer delta.
        let looking = self.look_active;
        self.look_active = false;
        let look_steer = self.look_steer;
        self.look_steer = false;
        let dt = dt.clamp(0.0, 0.1);
        if dt <= 0.0 {
            return;
        }
        self.sample_server_state(dt);
        // 服务器把我们挂上它自己的 spline（冲锋、taxi 落地、恐惧）时，这一帧的位姿归那条路径，
        // 本地输入与预测器全部让位（benilla-app `player/server_ride.rs`）。
        if !self.dead {
            if let Some(ride) = crate::net::sample_self_ride() {
                if self.tick_self_ride(&ride) {
                    return;
                }
            }
        }
        // The open loot window is the session (`player+0x1d28`); its guid's kind
        // decides whether the body may kneel (`0x612710`).
        self.loot_kneel = crate::net::self_loot_kneel();
        self.swim_hop_s += dt;
        if self.dead {
            // A corpse neither walks nor jumps; the camera still follows.
            self.input = Input::default();
            self.talk_walk = 0;
            self.vel = [0.0; 3];
            self.attack_left = 0.0;
            self.ui_jump = false;
            self.ui_vertical = 0.0;
        } else {
            // The stock UI's bindings own the movement axes while they hold one:
            // the world frame runs their Start/Stop bodies, and the host's raw
            // key state only fills in when none is held.
            if let Some([forward, strafe, turn]) = self.ui_input {
                self.input.forward = forward;
                self.input.strafe = strafe;
                self.input.turn = turn;
            }
            if let Some(walk) = self.ui_walk {
                self.input.walk = walk;
            }
            if self.ui_jump {
                self.input.jump = true;
                self.ui_jump = false;
            }
            self.tick_talk_walk(dt);
        }
        if self.fly {
            self.tick_fly(dt, looking);
            return;
        }
        // The spawn snap waits for the floor set under the body: at login the
        // tile is still streaming, and a one-shot taken on a missing tile
        // lifts nothing and is then lost.
        if self.snap_pending && !self.floors_folding(self.pos[0], self.pos[1]) {
            self.snap_pending = false;
            // A body with a floor within a step under its feet is inside the
            // building, not under it: the idle cast settles it onto that floor
            // and the climb would take it to the next storey up. The server's
            // own feet can sit a hand under that floor (an old saved pose on a
            // pavement the maps cut higher), and a body standing still skips
            // the idle cast, so settle it here.
            let seat = self
                .ground(self.pos[0], self.pos[1], self.pos[2] + STEP_UP_HEIGHT)
                .filter(|(z, _)| self.pos[2] - z <= STEP_UP_HEIGHT);
            if let Some((z, _)) = seat.filter(|(z, _)| *z > self.pos[2]) {
                self.pos[2] = z;
                self.vel[2] = 0.0;
                self.grounded = true;
                self.last_ground = self.pos;
            } else if seat.is_none() {
                // The street over a spawn under a city is the lowest WMO floor;
                // over open ground the surface itself is the terrain. Take the
                // lower of the two, so a spawn under a bridge does not climb
                // onto its deck when the bank beside it is nearer.
                let lift = [
                    self.lowest_floor_above(self.pos[0], self.pos[1], self.pos[2], 60.0),
                    self.terrain_z(self.pos[0], self.pos[1])
                        .filter(|z| *z > self.pos[2] + 0.1 && *z < self.pos[2] + 60.0),
                ]
                .into_iter()
                .flatten()
                .min_by(f32::total_cmp);
                if let Some(z) = lift {
                    self.pos[2] = z;
                    self.vel[2] = 0.0;
                    self.grounded = true;
                    self.last_ground = self.pos;
                } else if self.ground(self.pos[0], self.pos[1], f32::MAX).is_none() {
                    // Nothing under the spot at any depth - a hole in the
                    // collision data, not a body in the air: the seat the
                    // server gave is all there is, so stand on it.
                    self.grounded = true;
                    self.last_ground = self.pos;
                }
            }
        }
        let feet = self.pos;
        let forward = self.input.forward.clamp(-1.0, 1.0);
        let strafe = self.input.strafe.clamp(-1.0, 1.0);

        // The swim latch: the depth over the feet against
        // `0.75·h`, held in a 1/36-yd band. A launch is not caught while it is
        // still rising inside `speed/(2·g)` of the take-off (`0x7c5de0`), so a
        // breach from just under the surface does not re-latch on the way up.
        let surface = self.water(self.pos[0], self.pos[1]);
        let enter = SWIM_DEPTH_FRAC * CAPSULE_HEIGHT;
        let hop_blocked = self.vel[2] > 0.0 && self.swim_hop_s < SWIM_JUMP_SPEED / (2.0 * GRAVITY);
        self.swimming = match surface {
            None => false,
            Some(s) => {
                let depth = s - self.pos[2];
                if self.swimming {
                    depth >= enter - SWIM_HYSTERESIS
                } else {
                    depth > enter && !hop_blocked
                }
            }
        };
        if self.swimming {
            // The client dismounts on entering deep water. A server mount is
            // cleared through its own field; only the preview drops here.
            self.mount_preview = false;
            self.mounted = false;
        }
        // The pivot channel: the standing preset, the swim drop in
        // water, eased at 1.2 yd/s.
        let pivot_target = if self.swimming {
            CAM_PIVOT_SWIM
        } else {
            CAM_PIVOT_STAND
        }
        .clamp(CAM_PIVOT_FLOOR, CAM_PIVOT_CEIL);
        let glide = CAM_PIVOT_SMOOTH * dt;
        self.pivot_height += (pivot_target - self.pivot_height).clamp(-glide, glide);
        self.surface = surface;
        // `CMovement::GetCurrentSpeed 0x7c4c90` caps a mover by its flag bits alone: a negative
        // forward axis sets BACKWARD whatever the strafe bit does (`player::flags` takes the
        // signum of the netted forward axis), and BACKWARD is the branch that takes
        // `min(run_back, run)`. So a diagonal back travels at the backpedal speed, not at run.
        let backpedal = forward < 0.0;

        // The 1.12 control model: A/D turn the character unless the
        // right mouse button is held, when the host reports them as strafe. A
        // keyboard turn is left-positive and carries the aim and the camera
        // rigidly (`camera`), unless a look session is held: `seat_camera` takes
        // no carry while the drag owns the camera, so the body turns under a
        // view the pointer keeps. The rendered body is the standing chase's and
        // lags behind (`player/gait.rs`); translating or falling scales the
        // turn by 0.75.
        let turn = self.input.turn.clamp(-1.0, 1.0);
        if turn != 0.0 {
            let rate = TURN_RATE
                * if forward != 0.0 || strafe != 0.0 || !self.grounded {
                    TURN_RATE_MOVING
                } else {
                    1.0
                };
            let d = turn * rate * dt;
            self.yaw = wrap_pi(self.yaw + d);
            if !looking {
                self.cam_yaw = wrap_pi(self.cam_yaw - d);
            }
        }

        // WASD moves in the aim's basis, as the client does (`state`:
        // "the facing... is the basis WASD move in"); orbiting the camera
        // does not steer the body. WoW axes: +X north, +Y west, so facing
        // yaw gives forward (cos, sin) and the player's right (sin, -cos).
        let (sy, cy) = self.yaw.sin_cos();
        let fwd = [cy, sy];
        let right = [sy, -cy];
        let mag;
        if self.swimming {
            // The stock travel basis pitches forward by the aim. The host's held ascent keeps
            // level translation and adds a vertical stroke, as 3.3.5's vertical channel does.
            let mut v = if self.ui_vertical != 0.0 {
                [
                    fwd[0] * forward + right[0] * strafe,
                    fwd[1] * forward + right[1] * strafe,
                    self.ui_vertical,
                ]
            } else {
                let (sp, cp) = self.cam_pitch.sin_cos();
                [
                    fwd[0] * cp * forward + right[0] * strafe,
                    fwd[1] * cp * forward + right[1] * strafe,
                    sp * forward,
                ]
            };
            let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
            if len > 1.0 {
                for c in &mut v {
                    *c /= len;
                }
            }
            mag = len.min(1.0);
            let speed = if forward < -0.01 {
                SWIM_BACK_SPEED
            } else {
                SWIM_SPEED
            };
            self.vel = [v[0] * speed, v[1] * speed, v[2] * speed];
            // The rise cap: the stroke's upward speed is clamped
            // to what reaches the rest line this frame; the surplus turns into
            // level travel at the same speed.
            if let Some(s) = surface {
                let cap = ((s - enter - self.pos[2]) / dt).max(0.0);
                if self.vel[2] > cap {
                    let speed = (self.vel[0] * self.vel[0]
                        + self.vel[1] * self.vel[1]
                        + self.vel[2] * self.vel[2])
                        .sqrt();
                    let hl = (self.vel[0] * self.vel[0] + self.vel[1] * self.vel[1]).sqrt();
                    let level = (speed * speed - cap * cap).max(0.0).sqrt();
                    if hl > 1.0e-6 {
                        self.vel[0] *= level / hl;
                        self.vel[1] *= level / hl;
                    } else {
                        self.vel[0] = 0.0;
                        self.vel[1] = 0.0;
                    }
                    self.vel[2] = cap;
                }
            }
        } else {
            let mut dir = [
                fwd[0] * forward + right[0] * strafe,
                fwd[1] * forward + right[1] * strafe,
            ];
            let len = (dir[0] * dir[0] + dir[1] * dir[1]).sqrt();
            if len > 1.0 {
                dir[0] /= len;
                dir[1] /= len;
            }
            mag = len.min(1.0);
            let mut speed = RUN_SPEED;
            if self.mounted {
                speed *= MOUNT_SPEED_RATIO;
            } else if self.input.walk {
                speed *= WALK_RATIO;
            } else if backpedal {
                speed *= RUN_BACK_RATIO;
            }
            self.vel[0] = dir[0] * speed;
            self.vel[1] = dir[1] * speed;
        }

        // Smart follow (`cameraSmoothStyle` default): while the character is
        // driven, the camera returns behind the aim at `cameraYawSmoothSpeed`.
        if mag > 0.01 && !looking {
            let target = wrap_pi(-self.yaw); // UE yaw is the mirror of WoW yaw
            let d = wrap_pi(target - self.cam_yaw);
            let max = FOLLOW_RATE * dt;
            self.cam_yaw = wrap_pi(self.cam_yaw + d.clamp(-max, max));
        }

        // Jump: an edge. A held swim ascent consumes the press instead of breaching; otherwise
        // `0x7c6230` takes a swimmer at any depth with the swim seed, and the depth test re-arms
        // the latch once the arc halves (`0x7c5de0`).
        let jump =
            self.input.jump && !self.jump_was_down && !(self.swimming && self.ui_vertical > 0.0);
        self.jump_was_down = self.input.jump;
        // Posture. `SetStandState` (`0x5ed430`) is the one setter the X key, `/sit` and the
        // AFK sit share: the field echo lands the local prediction, the server's own update
        // applies ahead of it with no gate and no packet back, and `SitOrStand` toggles
        // against the state as it now reads.
        if self.stand_pending == Some(self.server_stand) {
            self.stand_pending = None;
        }
        if let Some(s) = crate::net::take_stand_state_update() {
            self.apply_stand_locally(s);
        }
        let stand_now = self.stand_state();
        let mut request_stand = self.sit_ask.then(|| u8::from(stand_now == 0));
        self.sit_ask = false;
        use benilla_app::move_flags as mf;
        let flags = self.posture_move_flags();
        // Movement stands us up volunteered, as the server never does: translation, a
        // keyboard turn, a jump and water each reach the stand wrapper `0x60be30(0)` from
        // their own handler (`0x514e0c`, `0x514ef4`, `0x514fb3`, `0x513d1f`). A camera
        // orbit is not among them.
        if stand_now != 0 && request_stand.is_none() {
            let moved = flags & (mf::ANY_MOVE | mf::TURN_LEFT | mf::TURN_RIGHT | mf::SWIMMING) != 0;
            if moved || jump {
                request_stand = Some(0);
            }
        }
        // The silent refusal, before any packet: benilla's gate for the health, movement
        // and SLEEP-while-turning tests, over this frame's word.
        let refused = request_stand
            .is_some_and(|s| benilla_app::stand_state_refused(self.posture_dead, flags, s))
            // `0x5ed430`'s mount-display guard, which refuses in both directions.
            || self.mounted;
        if refused {
            request_stand = None;
        }
        if let Some(s) = request_stand.filter(|&s| s != stand_now) {
            // `0x5ed430` sends at `0x5ed501`, then calls the local apply at `0x5ed53f`.
            let _ = crate::net::send_cmd(crate::net::Cmd::StandStateChange {
                state: u32::from(s),
            });
            self.apply_stand_locally(s);
        }
        self.bracket_posture(dt);
        // The world query gate, `benilla-app/src/player/edge.rs`'s
        // `may_resolve`: ... (see the old-path comment below)
        // 送碰撞块是独立的流式阶段，与本帧走哪条泳道无关（benilla 把 collider 的装上放在
        // `finish_colliders` 这一独立阶段，`terrain_stream/collider.rs:64`）。原先它只长在
        // `mover_tick` 里：身体一进水道（旧路径）队列就停摆，门等的那笔账永远不会偿还 ——
        // 实测暴风城 y=-875 一带水陆交界处因此冻满 6.0 秒的门封顶。
        if self.mover_dirty {
            self.rebuild_mover_world();
        } else {
            self.sync_mover_slots(Vec::new(), false);
        }
        // 游泳起跳的弹道窗口（`0x7c5de0`：整条弧 `2·speed/g`）仍由 ffi 的旧路径解析：
        // 它要的是 `SWIM_JUMP_SPEED` 的竖直初速，而 `MoverSession::step` 从零竖直速度起步。
        // 窗口覆盖到回落/重新入水为止，窗口内 `swimming` 一旦重新拉闩也会走旧路径。
        let swim_breach = self.swim_hop_s < 2.0 * SWIM_JUMP_SPEED / GRAVITY;
        let use_mover = collision_solver_on() && !self.swimming && !swim_breach;
        // 门问的是「本帧这一条道真要读的那叠几何到齐没有」：mover 道读物理世界的
        // placement 块，旧道读 ffi 自己的 ray 面集合（脚下这格的折叠光标）。
        let gated = self.collision_folding_here(dt, use_mover);
        if use_mover {
            // `bn.CollisionSolver` = 1：水平、台阶、贴地吸附、重力与竖直扫描整段交给
            // benilla 的 `MoverSession::step`；jump 由它起跳，这里不再自己写 `vel[2]`。
            self.mover_tick(dt, jump, gated || self.snap_pending);
        } else {
            if jump {
                if self.swimming {
                    self.swimming = false;
                    self.vel[2] = SWIM_JUMP_SPEED;
                    self.grounded = false;
                    self.swim_hop_s = 0.0;
                    self.pos[2] += 0.05;
                } else if self.grounded {
                    self.vel[2] = JUMP_SPEED;
                    self.grounded = false;
                    self.pos[2] += 0.05;
                }
            }

            // The world query gate, `benilla-app/src/player/edge.rs`'s
            // `may_resolve`: the reference grows a swept box over the step, gathers
            // the world inside it, and resolves nothing when the query cannot be
            // answered (a chunk that is not resident). The body keeps its pose, its
            // speed and its fall clock; the next frame asks again. Our collision
            // set is folded asynchronously (the reference's WMO set is complete
            // before the body can move into it), so the same gate has to cover the
            // tile's own fold: until the room's floor is in, a query under the
            // building answers with the terrain below it, which is a worse answer
            // than none. This replaces the old `stale`/`hang` freezes, which only
            // reacted after a hole had already been found and never held the
            // horizontal step. `gated` is computed above the solver fork so both
            // paths share the same answer this frame.

            // Horizontal step with the client's wall response: a face the travel
            // enters stops the step and the rest slides along it (`0x632700`'s
            // one-sided trace + avian's move-and-slide). The old direction-blind
            // test held a body walking along a kerb, whose bevel is inside the
            // capsule's radius from either side.
            let step = [self.vel[0] * dt, self.vel[1] * dt];
            if !gated && (step[0] != 0.0 || step[1] != 0.0) && !self.horizontal_step(step) {
                self.vel[0] = 0.0;
                self.vel[1] = 0.0;
            }

            if self.swimming {
                // The floating resolver: no gravity, the vertical only
                // from the stroke. The feet sink to the rest line
                // `surface - 0.75·h` when the surface falls, a shallow bottom still
                // holds them higher, and the bed is solid from either side: a dive
                // stops on its surface instead of sinking through the terrain.
                let mut z = self.pos[2] + self.vel[2] * dt;
                if let Some(s) = surface {
                    let rest = s - enter;
                    // Read the bed from the surface's ceiling, not the feet's: a body
                    // the latch already put at `surface - 0.75·h` over a bed only a
                    // hand's width under the surface sits *below* that bed, and
                    // `feet + STEP_UP_HEIGHT` cannot see it, so it stayed sunk and
                    // kept swimming on dry land. The surface is always above the
                    // feet, so a fast dive cannot carry the candidate past the bed
                    // either. A bed above the surface is not under the water.
                    let bed = self
                        .ground(self.pos[0], self.pos[1], s + STEP_UP_HEIGHT)
                        .map(|(b, _)| b)
                        .filter(|b| *b <= s);
                    z = z.min(rest);
                    if let Some(b) = bed {
                        z = z.max(b);
                    }
                }
                self.pos[2] = z;
                self.grounded = false;
                self.vel[2] = 0.0;
                // Water ends the arc: the swim picks are their own clips and the
                // bracket clock (`tick_arc`) does not run here.
                self.airborne = false;
            } else if gated || self.snap_pending {
                HOLD_FRAMES[0].fetch_add(1, Ordering::Relaxed);
                // The query is owed (the gate above) - or the spawn snap is still
                // waiting for the tile's floor set (`snap_pending` is cleared only
                // once `floors_folding` is false). `gated` is bounded by
                // `WMO_GATE_MAX_S` so an unlanded fold cannot freeze the mover; the
                // spawn hold must outlive that bound, or the body falls through a
                // floor that is not in the set yet (2026-11-09: login at 63.82 fell
                // into the under-storey crawlspace while `built=0`, then every
                // heading but one was walled). Horizontal travel still follows
                // `gated` above, so R6 (walking after the bound) is untouched.
                // The pose, the speed and the fall clock are kept, so a body caught
                // mid-air resumes its arc from where it hung once the tile's set
                // lands, and a standing body keeps its seat.
                self.void_time = 0.0;
                self.tick_arc(dt, jump, self.pos[2]);
            } else {
                // Vertical: gravity, then a capsule sweep of the whole travel.
                // The sweep is the reference's shape cast (`0x632700`); the old code
                // sampled the height under one point, which misses a floor only the
                // capsule's rim overhangs and, on a hitched frame, a floor the feet
                // cross between two ticks - the "jumped the fence and dropped
                // through the room" report.
                let prev_z = self.pos[2];
                let was_grounded = self.grounded;
                self.vel[2] = (self.vel[2] - GRAVITY * dt).max(-TERMINAL_VELOCITY);
                let dz = self.vel[2] * dt;
                // A grounded body also looks `travel · slope + slack` down, the
                // reference's step-vs-fall election (`0x6367b0`); an airborne one
                // only as far as it falls, so the arc ends where the slide meets
                // the floor.
                let travel =
                    ((self.pos[0] - feet[0]).powi(2) + (self.pos[1] - feet[1]).powi(2)).sqrt();
                let cone = travel * STEP_SLOPE_RATIO + STEP_SNAP_SLACK;
                let reach = if self.grounded { (-dz).max(cone) } else { -dz };
                let mut floor_z: Option<f32> = None;
                if dz > 0.0 {
                    // Rising: the head is solid too. The up-sweep stops where the
                    // capsule's top meets a downward-facing face, and the arc falls
                    // back from there.
                    if let Some(hit) = self.capsule_sweep_z(self.pos, dz) {
                        self.pos[2] += hit.dist;
                        if hit.dist <= dz {
                            self.vel[2] = 0.0;
                        }
                    } else {
                        self.pos[2] += dz;
                    }
                    self.grounded = false;
                } else if let Some(hit) = self.capsule_sweep_z(self.pos, -reach) {
                    let contact = self.pos[2] - hit.dist;
                    // The sweep already keeps only faces with a real up component,
                    // so whatever it meets is a surface to stand on. A sweep that
                    // starts already overlapping (`dist` 0) means the body is
                    // inside the face: push it out onto the surface it crosses
                    // instead of leaving it buried, the walk-out the reference's
                    // one-sided law gives.
                    floor_z = Some(if hit.dist <= 1.0e-4 {
                        // An overlap on a face steeper than the walk limit
                        // (`one_sided` keeps `nz >= 0.15`, so a bank's wall is a
                        // vertical contact) is the horizontal pass's business, not
                        // support: pinning the feet to it leaves the body buried in
                        // the slope it is walking up. Measured on the Crystal Lake
                        // bank at (-9372.2, -202.0), where a 0.65-tall face answered
                        // the sweep at `dist 0` every frame and the feet stayed
                        // 0.05 yd under the terrain. The reference seats a mover on
                        // a walkable floor only (`GROUND_COS`, `0x636a4e`'s
                        // standability test), so take the floor the walkable probe
                        // finds at the feet, up to the step-up it certifies.
                        self.ground(self.pos[0], self.pos[1], self.pos[2] + STEP_UP_HEIGHT)
                            .filter(|(z, nz)| *nz >= GROUND_COS && *z > contact)
                            .map_or(contact, |(z, _)| z)
                    } else {
                        contact
                    });
                } else {
                    // The cast can crawl to a stop on a face the capsule only
                    // grazes at the rim (a kerb beside the feet), running out of
                    // its passes before the floor the body is standing on. That is
                    // the reference's step-vs-fall election, not a fall: while the
                    // body was already seated, re-seat it on the height under it
                    // when that is inside the same step cone. A real ledge is
                    // deeper than the cone and still falls.
                    let reseat = if was_grounded {
                        self.ground(self.pos[0], self.pos[1], self.pos[2] + STEP_UP_HEIGHT)
                            .filter(|(z, nz)| {
                                *nz >= GROUND_COS && *z <= prev_z && prev_z - *z <= cone
                            })
                            .map(|(z, _)| z)
                    } else {
                        None
                    };
                    if let Some(z) = reseat {
                        floor_z = Some(z);
                    } else {
                        self.pos[2] += dz;
                        self.grounded = false;
                    }
                }
                if let Some(z) = floor_z {
                    self.pos[2] = z;
                    self.vel[2] = 0.0;
                    self.grounded = true;
                    self.last_ground = self.pos;
                    self.void_time = 0.0;
                }
                if !self.grounded {
                    // No floor this frame: a hole in the terrain (a tunnel mouth),
                    // a tile that has not streamed in yet, or a body that is
                    // already below the world. Never keep falling forever - report
                    // the spot once and restore the last floor when the fall is
                    // clearly out of the map.
                    self.void_time += dt;
                    if self.void_time > 0.5 && self.void_time - dt <= 0.5 {
                        let (tx, ty) = Self::tile_of(self.pos[0], self.pos[1]);
                        let state = match self.tiles.get(&(tx, ty)) {
                            None => "missing",
                            Some(t) if t.wmo_ready => "ready",
                            Some(_) => "loading",
                        };
                        eprintln!(
                            "bn_player: no ground at ({:.1},{:.1}) z={:.1} tile=({tx},{ty}) \
                     {state} resident={} reach={reach:.2}",
                            self.pos[0],
                            self.pos[1],
                            self.pos[2],
                            self.tiles.len()
                        );
                    }
                    // A body with the terrain standing over its head and no floor
                    // under its feet is buried, not falling: a login pose saved
                    // inside a hill, or a hole in the data. Lift it onto the
                    // surface above it. Only a surface *above* the feet qualifies,
                    // so an ordinary fall off a cliff is never touched.
                    let buried = self.void_time > 0.5
                        && !self.floors_folding(self.pos[0], self.pos[1])
                        && self.ground(self.pos[0], self.pos[1], self.pos[2]).is_none()
                        && self
                            .terrain_z(self.pos[0], self.pos[1])
                            .is_some_and(|t| t > self.pos[2] + 1.0e-3);
                    if self.pos[2] < self.last_ground[2] - VOID_GUARD_DEPTH || buried {
                        let seat = if buried {
                            let z = self
                                .terrain_z(self.pos[0], self.pos[1])
                                .unwrap_or(self.pos[2]);
                            [self.pos[0], self.pos[1], z]
                        } else {
                            // The last seat may itself be in the void - a login
                            // pose saved under the terrain by a client that had
                            // already left the map - so restore onto a floor
                            // that is still real there, not blindly there.
                            self.ground(
                                self.last_ground[0],
                                self.last_ground[1],
                                self.last_ground[2] + STEP_UP_HEIGHT,
                            )
                            .or_else(|| {
                                self.ground(self.last_ground[0], self.last_ground[1], f32::MAX)
                            })
                            .map_or(self.last_ground, |(z, _)| {
                                [self.last_ground[0], self.last_ground[1], z]
                            })
                        };
                        eprintln!(
                        "bn_player: void guard restored ({:.1},{:.1},{:.1}) -> ({:.1},{:.1},{:.1})",
                        self.pos[0], self.pos[1], self.pos[2],
                        seat[0], seat[1], seat[2]
                    );
                        self.pos = seat;
                        self.last_ground = seat;
                        self.vel = [0.0; 3];
                        self.grounded = true;
                        self.void_time = 0.0;
                    }
                }
                self.tick_arc(dt, jump, prev_z);
                // Falling-trace: a body that drops through a city floor lands on the
                // terrain, where `ground` still answers - so the no-ground warning
                // never fires. Log the trajectory (with the tile's WMO cell count)
                // every half second instead, so a "fell through here" report has
                // coordinates and tells us whether the cell held any geometry.
                self.fall_time = if self.grounded {
                    0.0
                } else {
                    self.fall_time + dt
                };
                if !self.grounded && self.vel[2] < -10.0 && self.fall_time >= 0.5 {
                    self.fall_time = 0.0;
                    let (tx, ty) = Self::tile_of(self.pos[0], self.pos[1]);
                    let (ready, wmos, cell_tris) = match self.tiles.get(&(tx, ty)) {
                        Some(t) => (
                            t.wmo_ready,
                            t.wmos.len(),
                            TileCol::wmo_cell(tx, ty, self.pos[0], self.pos[1])
                                .map_or(0, |i| t.wmo_cells[i as usize].len()),
                        ),
                        None => (false, 0, 0),
                    };
                    eprintln!(
                        "bn_player: falling ({:.1},{:.1}) z={:.2} floor={:?} tile=({tx},{ty}) \
                     wmo_ready={ready} wmos={wmos} celltris={cell_tris}",
                        self.pos[0], self.pos[1], self.pos[2], floor_z
                    );
                }
            }
        }

        // The rendered body heading (`player/gait.rs`'s `drive_body_heading`,
        // the `0x607ed0` tail): a swimmer faces its aim; a strafing body
        // eases to the aim plus the side-step offset (±π/2 pure, ±π/4
        // diagonal, mirrored backpedaling); forward/back travel and a fall
        // snap it; standing, it holds a 90° ceiling behind a steered aim and
        // sweeps onto it at 8× the turn rate once the steer stops. Run after
        // the floor resolve, on this frame's airborne state, as the reference
        // does.
        let strafe_offset = strafe_body_offset(forward, strafe);
        if self.swimming {
            self.model_yaw = self.yaw;
            self.body_turn_step = 0.0;
        } else if strafe_offset != 0.0 {
            self.model_yaw = ease_strafe_yaw(self.model_yaw, self.yaw, strafe_offset, dt);
            self.body_turn_step = 0.0;
        } else if forward.abs() > 0.01 || strafe.abs() > 0.01 || !self.grounded {
            self.model_yaw = self.yaw;
            self.body_turn_step = 0.0;
        } else {
            self.body_turn_step = stationary_chase_step(
                wrap_pi(self.yaw - self.model_yaw),
                turn != 0.0 || look_steer,
                dt,
            );
            self.model_yaw = wrap_pi(self.model_yaw + self.body_turn_step);
        }

        // The mount's terrain conform (`entities/conform.rs`), on this frame's
        // heading and floor.
        self.update_mount_tilt(dt);

        self.attack_left = (self.attack_left - dt).max(0.0);

        // Zoom glide (`camera_zoom`: constant 8.33 yd/s toward the target).
        let step_d = 8.33 * dt;
        self.cam_distance += (self.cam_target_distance - self.cam_distance).clamp(-step_d, step_d);

        // Boom collision: snap in at once when geometry intrudes (a wall the
        // player turns into), ease back out at the zoom glide's 8.33 yd/s. The
        // cast is `benilla-world`'s `cast_camera`: a sphere sweep from the head
        // against the camera set, so a wall the boom only grazes still stops it.
        let (head, seat, len) = self.camera_boom();
        let boom = [seat[0] - head[0], seat[1] - head[1], seat[2] - head[2]];
        let want = self.camera_hit(head, boom, len).unwrap_or(len);
        self.cam_live = if want <= self.cam_live {
            want
        } else {
            (self.cam_live + 8.33 * dt).min(want)
        };
    }

    /// The camera eye/target for this frame: the eye on the arm from the capsule's head to the
    /// seat behind the framing pivot, at the fraction the collision sweep settled on - `head +
    /// boom * frac`, exactly as `benilla-app` seats it - and a point on the view axis in front of
    /// it. The axis is the orbit's own yaw and pitch (`seat_camera`'s
    /// `Quat::from_euler(YXZ, cam.yaw, arm_pitch)`), not the eye-to-pivot line: at zoom 0, or with
    /// the boom parked on the head, that line is the 0.2 yd from the head to the pivot, and the
    /// view would face straight up and stop answering the mouse. The waterline is part of the
    /// sweep, not a clip.
    pub(crate) fn camera(&self) -> ([f32; 3], [f32; 3]) {
        let pivot = self.camera_pivot();
        let (head, seat, len) = self.camera_boom();
        let frac = if len > 0.0 {
            (self.cam_live / len).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let eye = [
            head[0] + (seat[0] - head[0]) * frac,
            head[1] + (seat[1] - head[1]) * frac,
            head[2] + (seat[2] - head[2]) * frac,
        ];
        // The seat-to-pivot span, held to a yard so the point stays outside the near plane at the
        // shortest zoom. Unclipped, this is the pivot itself.
        let fwd = self.camera_fwd();
        let gap = ((pivot[0] - eye[0]).powi(2)
            + (pivot[1] - eye[1]).powi(2)
            + (pivot[2] - eye[2]).powi(2))
        .sqrt()
        .max(1.0);
        (
            eye,
            [
                eye[0] + fwd[0] * gap,
                eye[1] + fwd[1] * gap,
                eye[2] + fwd[2] * gap,
            ],
        )
    }

    /// Mouse look: `dx`/`dy` are the frame's OS pointer pixels, turned by the reference's
    /// per-axis law (`0x50fee0`). Called every frame a button is held, so a still drag latches
    /// `look_active`. With `turn_body` the aim turns with the camera, as
    /// `camera` does on the turn-and-action button; the rendered body is the
    /// standing chase's to move (`player/gait.rs`), so it lags here. Without
    /// it only the orbit moves.
    fn look(&mut self, dx: f32, dy: f32, turn_body: bool) {
        // The button is held this frame (the host calls even for a zero
        // delta), so the smart follow yields to the drag.
        self.look_active = true;
        // `0x5145e0`: the hand-off needs turning allowed and a standing body, benilla-app's
        // `mouse_hands_off_to_body`. A drag on a seated, sleeping or kneeling body orbits the
        // camera alone and does not stand it up; a corpse turns by neither keys nor mouse.
        let turn_body =
            benilla_app::mouse_hands_off_to_body(turn_body && !self.dead, self.stand_state());
        self.look_steer = turn_body;
        let (yaw_rate, pitch_rate) = look_rates();
        let turn = dx * yaw_rate;
        if turn_body {
            if std::mem::take(&mut self.pose_stand_snap) {
                // 起身后的第一个采样整条交还镜头朝向 (`0x5103e0` commits the facing, not a delta).
                self.yaw = wrap_pi(-self.cam_yaw);
            }
            // `cam_yaw` is UE yaw, the mirror of the WoW aim: the same turn
            // has the opposite sign, so the camera stays locked to the aim.
            self.yaw = wrap_pi(self.yaw - turn);
        }
        self.cam_yaw = wrap_pi(self.cam_yaw + turn);
        // `mouseInvertPitch` is off by default, so a downward drag gives a negative
        // pitch and the view drops: `let d_pitch = -dy * pitch_rate`
        // (`player/camera.rs`'s look rotation).
        self.cam_pitch =
            (self.cam_pitch - dy * pitch_rate).clamp(-CAM_PITCH_LIMIT, CAM_PITCH_LIMIT);
    }

    /// Whether the lower body is committed to locomotion, the vanilla
    /// `ROUTE_COMMITTED_MOVE` gate that masks a one-shot onto the upper body:
    /// translating, turning, swimming or airborne.
    pub(crate) fn lower_body_committed(&self) -> bool {
        self.swimming
            || !self.grounded
            || self.input.forward.abs() > 0.01
            || self.input.strafe.abs() > 0.01
            || self.input.turn.abs() > 0.01
            || (self.vel[0] * self.vel[0] + self.vel[1] * self.vel[1]).sqrt() > 0.1
    }

    /// The swing one-shot: armed by the swing packet (`SMSG_ATTACKERSTATEUPDATE`),
    /// whose record carries the attacker's own clip (`0x6246a0`). The attack latch
    /// plays nothing by itself, so the auto-attack toggle never replays a swing.
    fn swing_active(&self) -> bool {
        self.attack_left > 0.0
    }

    /// The loot kneel (`0x5fd260`): a loot session is open on a corpse or a
    /// non-bobber GameObject, the body is on its feet, and no direction bit
    /// outranks it. Turning in place keeps the kneel (the shuffle is the stand
    /// mode's own special, and loot is picked ahead of it). A mount declines it.
    fn loot_kneeling(&self) -> bool {
        self.loot_kneel
            && !self.mounted
            && self.grounded
            && !self.swimming
            && self.input.forward.abs() <= 0.01
            && self.input.strafe.abs() <= 0.01
            && (self.vel[0] * self.vel[0] + self.vel[1] * self.vel[1]).sqrt() <= 0.1
    }

    /// A cast with a cast time, still running.
    fn cast_active(&self) -> bool {
        matches!(self.cast, Some((_, elapsed, duration)) if duration > 0.0 && elapsed < duration)
    }

    /// Whether the kits of `spell` still have to be looked up (once per cast).
    pub(crate) fn needs_cast_kit(&self, spell: u32) -> bool {
        self.cast_kit_spell != spell
    }

    /// Record the kits resolved for the running cast's spell.
    pub(crate) fn set_cast_kit(&mut self, spell: u32, kit: Option<CastKit>) {
        self.cast_kit_spell = spell;
        self.cast_kit = kit;
    }

    /// The clip held for the whole cast: the precast kit's anim. 0 (Stand)
    /// when the spell's visual names no precast anim - the reference arms no
    /// hold at all there, so a caster with no kit clip simply stands.
    fn cast_hold_anim(&self) -> u32 {
        let Some((spell, _, _)) = self.cast else {
            return 0;
        };
        if self.cast_kit_spell != spell {
            return 0; // its visual is looked up on the next tick
        }
        self.cast_kit
            .as_ref()
            .and_then(|k| k.hold)
            .unwrap_or_default()
    }

    /// The cast kit's clip for `spell`: the one-shot the GO plays, once the
    /// hold is released (`0x60f34c`). `None` when its visual names no cast anim.
    pub(crate) fn cast_kit_release(&self, spell: u32) -> Option<u32> {
        if self.cast_kit_spell != spell {
            return None;
        }
        self.cast_kit.as_ref().and_then(|k| k.release)
    }

    /// The cast kit's attached effect models `(tag, path)` for `spell`, spawned
    /// at the GO alongside the clip (`0x60edf0`: every populated slot).
    pub(crate) fn cast_kit_fx(&self, spell: u32) -> Option<&[(u16, String)]> {
        if self.cast_kit_spell != spell {
            return None;
        }
        self.cast_kit.as_ref().map(|k| k.release_fx.as_slice())
    }

    pub(crate) fn mounted(&self) -> bool {
        self.mounted
    }

    /// The upper-body overlay `(anim, weight, elapsed)`: a one-shot the
    /// committed lower body cannot play full-body rides the masked spine
    /// subtree instead, resumed at `elapsed` seconds into the clip. The clock
    /// is the one that drove the whole-body clip (the swing's spent window or
    /// the cast's elapsed), so the torso picks the swing up where the legs
    /// interrupted it.
    fn overlay(&self) -> (u32, f32, f32) {
        let gating =
            (self.dead as u32) | ((self.mounted as u32) << 1) | ((!self.grounded) as u32) << 2;
        let gate = |anim: u32, gates: u32| {
            if crate::net::cast_trace() && self.cast_active() {
                let key = (anim << 4) | gates;
                if OVERLAY_TRACE.swap(key, Ordering::Relaxed) != key {
                    eprintln!("BnCastLane: overlay anim={anim} gates={gates}");
                }
            }
        };
        if gating != 0 {
            gate(0, gating);
            return (0, 0.0, 0.0);
        }
        let (anim, elapsed) = if self.cast_active() {
            (self.cast_hold_anim(), self.cast.map_or(0.0, |(_, e, _)| e))
        } else if self.swing_active() {
            let elapsed = (SWING_WINDOW - self.attack_left).max(0.0);
            (crate::net::self_swing_anim(), elapsed)
        } else {
            return (0, 0.0, 0.0);
        };
        gate(anim, 0);
        if anim == 0 {
            // No clip to ride the torso: a kit with no anim masks nothing.
            return (0, 0.0, 0.0);
        }
        (anim, self.overlay_weight, elapsed)
    }

    /// The airborne arc and its bracket clock, once per non-swim frame after the
    /// mover has written `pos` and `grounded` (`player::arc::advance_airborne_arc`).
    /// `launch_z` is the pre-step feet, the true takeoff height: the post-step one
    /// would read a flat jump's descent as a far fall.
    fn tick_arc(&mut self, dt: f32, jumped: bool, launch_z: f32) {
        let airborne = !self.grounded;
        // The arc starts at the launch, not only at the airborne edge: on broken
        // ground a jump can land and relaunch within one frame.
        if airborne && (!self.airborne || jumped) {
            self.airborne = true;
            self.airborne_s = 0.0;
            self.jump_t = 0.0;
            // `StartFalling`'s `+0xa0`: the jump speed for a launch, exactly 0 for
            // a step-off, which is the split the selector makes.
            self.jump_zspeed = if jumped { JUMP_SPEED } else { 0.0 };
            self.fall_start_z = launch_z;
            self.fall_far = false;
            self.land_id = 0;
            self.land_left_s = 0.0;
        } else if !airborne && self.airborne {
            // How long the body was actually off the ground. On sloping ADT
            // ground the capsule sweep misses the floor for a frame here and
            // there, and a takeoff/landing pair per blip restarted the run clip
            // about twenty times a second (`BnCharacter: anim 5 -> 187 -> 5`).
            let arc_s = self.airborne_s;
            self.airborne = false;
            self.jump_zspeed = 0.0;
            self.fall_far = false;
            self.airborne_s = 0.0;
            // Touchdown from a bracketed arc takes `jump_land_pick`'s one-shot
            // (`0x602c60`): JumpEnd 39 stopped, JumpLandRun 187 running forward,
            // nothing backpedaling or walking; an arc that kept its gait lands in it.
            // A chair or posture touchdown is not a fall the body took: the server's
            // seat teleport snaps the body off the ground for a frame, and the landing
            // one-shot (JumpEnd 39) then played over the chair loop - the stray
            // "stand up" seen right after sitting down.
            let seated = matches!(self.stand_state(), 1 | 3 | 4 | 5 | 6 | 8);
            self.land_id = if jumped || seated || arc_s < LAND_MIN_AIR_S {
                0
            } else {
                let hs = (self.vel[0] * self.vel[0] + self.vel[1] * self.vel[1]).sqrt();
                if hs < 0.1 {
                    39
                } else if self.input.forward > 0.01 && !self.input.walk {
                    187
                } else {
                    0
                }
            };
            // The window is the clip's own authored length (`bracket_posture` does the same for the
            // postures): a body that does not author it loses the landing to the gait at once.
            self.land_left_s = match self.land_id {
                39 => self.land_clips[0],
                187 => self.land_clips[1],
                _ => 0.0,
            };
            if self.land_left_s <= 0.0 {
                self.land_id = 0;
            }
        }
        if airborne {
            self.airborne_s += dt;
            if self.jump_zspeed > JUMP_ARC_MIN_UP {
                self.jump_t += dt;
            }
            // FALLINGFAR splits on the launch: a jump by the drop below its
            // takeoff, a step-off by the time airborne. Only a landing clears it.
            self.fall_far |= if self.jump_zspeed != 0.0 {
                self.pos[2] <= self.fall_start_z - FALL_FAR_DROP
            } else {
                self.airborne_s >= FALL_FAR_TIME
            };
        } else if self.land_left_s > 0.0 {
            self.land_left_s -= dt;
            if self.land_left_s <= 0.0 {
                self.land_id = 0;
                self.land_left_s = 0.0;
            }
        }
    }

    /// The mount node's terrain conform, from `entities/conform.rs`: only a
    /// model whose `GlobalModelFlags & 3` is 1 (pitch; mounts, quadrupeds) or 3
    /// (pitch and roll; kodo-like) tilts at all. The rider is not tilted on its
    /// own - it hangs off the mount's seat, so this rotation carries the whole
    /// combination (`entities/attach/mod.rs:485`).
    fn update_mount_tilt(&mut self, dt: f32) {
        if !self.mounted || self.mount_tilt_mode == 0 {
            self.tilt_up = [0.0, 0.0, 1.0];
            self.mount_pitch = 0.0;
            self.mount_roll = 0.0;
            return;
        }
        // The probe the reference casts from just above the feet: the body's
        // own XY over the floor it stands on, on the same collision triangles
        // the floor resolve walks.
        let sampled =
            self.ground_with_normal(self.pos[0], self.pos[1], self.pos[2] + TILT_PROBE_UP);
        // `tilt_target`: a miss or a face too steep to stand on snaps to world
        // up; inside the freeze band the previous pose is kept; past it the
        // face's normal is the target.
        if let Some(t) = tilt_target(sampled.map(|(_, n)| n)) {
            let decay = TILT_DECAY.powf(dt);
            for i in 0..3 {
                self.tilt_up[i] = t[i] + (self.tilt_up[i] - t[i]) * decay;
            }
        }
        // The local frame the host applies (see [`conform_angles`]).
        let (pitch, roll) = conform_angles(self.mount_tilt_mode, self.model_yaw, self.tilt_up);
        self.mount_pitch = pitch;
        self.mount_roll = roll;
    }

    /// The mount's own gait: the rider holds Mount (91) while the mount walks
    /// or runs beneath it, on the same speed split the walk cycle uses.
    fn mount_anim(&self) -> u32 {
        if !self.mounted {
            return 0;
        }
        let hs = (self.vel[0] * self.vel[0] + self.vel[1] * self.vel[1]).sqrt();
        if hs < 0.1 {
            // Turning in place plays the shuffle, keyed on the body's own turn
            // (`creature_anim/select.rs:398-405`: TURN_LEFT -> 11, TURN_RIGHT
            // -> 12, falling back to Stand). The mount child reads its host's
            // movement flags, so the host's step is the mount's.
            if self.body_turn_step > 1.0e-5 {
                return 11;
            }
            if self.body_turn_step < -1.0e-5 {
                return 12;
            }
            return 0;
        } else if hs > 2.0 * 2.5 {
            5 // Run
        } else {
            4 // Walk
        }
    }

    /// The stand state the body is in: the local commit over the server's echo, which
    /// is what the pose and the sheath guard read.
    fn stand_state(&self) -> u8 {
        self.stand_pending.unwrap_or(self.server_stand)
    }

    /// The owed level-up ding, spent: resolving its model needs the archives, which only
    /// `bn_player_tick` holds.
    fn take_level_ding(&mut self) -> bool {
        std::mem::take(&mut self.ding_owed)
    }

    /// The movement word `SetStandState` (`0x5ed430`) gates on — `[[this+0x118]+0x40]`,
    /// in the bits [`benilla_app::move_flags`] names. The turn bits are the keyboard's
    /// axes; a camera orbit turns the eye, not the body.
    fn posture_move_flags(&self) -> u32 {
        use benilla_app::move_flags as f;
        let mut w = 0;
        if self.input.forward > 0.01 {
            w |= f::FORWARD;
        } else if self.input.forward < -0.01 {
            w |= f::BACKWARD;
        }
        if self.input.strafe > 0.01 {
            w |= f::STRAFE_RIGHT;
        } else if self.input.strafe < -0.01 {
            w |= f::STRAFE_LEFT;
        }
        // The body's turn axis reads left-positive; the wire's reads right-positive.
        if self.input.turn > 0.01 {
            w |= f::TURN_LEFT;
        } else if self.input.turn < -0.01 {
            w |= f::TURN_RIGHT;
        }
        if self.swimming {
            w |= f::SWIMMING;
        }
        w
    }

    /// The reference's local apply (`0x6127b0`), reached after the send and by the
    /// server's own update: the prediction is written on a change, and nothing is sent.
    /// Its stow-a-drawn-weapon half (`0x6127cc`) is the sheath byte, which a sit of
    /// itself does not move here.
    fn apply_stand_locally(&mut self, s: u8) {
        if s != self.stand_state() {
            self.stand_pending = Some(s);
        }
    }

    /// `pose_clips`' base slot for a posture stand state: sit 0, sleep 2, kneel 4, the enter length
    /// at the base and the get-up one past it. Any other byte has no posture clips to bracket.
    fn pose_clip_slot(state: u8) -> Option<usize> {
        match state {
            1 => Some(0),
            3 => Some(2),
            8 => Some(4),
            _ => None,
        }
    }

    /// Arm the posture bracket on an edge: the get-down one-shot ahead of the hold and the get-up
    /// one-shot ahead of the gait, each held for its clip's authored length on this body's model,
    /// which is benilla-app's `Mode::Entering` and `Mode::Exiting` (`oneshot_finished`). Leaving a
    /// posture also owes the camera's facing to the body at the next mouse sample (`0x5103e0`).
    fn bracket_posture(&mut self, dt: f32) {
        let now = self.stand_state();
        if now != self.pose_prev {
            let enter = Self::pose_clip_slot(now);
            let leave = Self::pose_clip_slot(self.pose_prev);
            self.pose_anim = match (enter, leave) {
                (Some(_), _) => u32::from(benilla_app::posture_enter_anim(now)),
                (None, Some(_)) => u32::from(benilla_app::posture_exit_anim(self.pose_prev)),
                _ => 0,
            };
            self.pose_left_s = match (enter, leave) {
                (Some(i), _) => self.pose_clips[i],
                (None, Some(i)) => self.pose_clips[i + 1],
                _ => 0.0,
            };
            if self.pose_left_s <= 0.0 {
                // The body's model does not author the clip: the client's ownership test misses and
                // the posture's own pick takes over at once.
                self.pose_anim = 0;
            }
            self.pose_stand_snap = enter.is_none() && leave.is_some();
            self.pose_prev = now;
        }
        if self.pose_left_s > 0.0 {
            self.pose_left_s = (self.pose_left_s - dt).max(0.0);
            if self.pose_left_s == 0.0 {
                self.pose_anim = 0;
            }
        }
    }

    fn anim(&self) -> u32 {
        if self.dead {
            return ANIM_DEATH;
        }
        if self.mounted {
            return 91; // Mount
        }
        let f = self.input.forward;
        let s = self.input.strafe;
        let turning = self.input.turn;
        if self.swimming {
            // `creature_anim::select`'s swim picks: turn -> SwimIdle 41,
            // strafe -> SwimLeft 43 / SwimRight 44, back -> SwimBackwards 45,
            // forward -> Swim 42.
            if turning != 0.0 {
                return 41;
            }
            if s < -0.01 {
                return 43;
            }
            if s > 0.01 {
                return 44;
            }
            if f < -0.01 {
                return 45;
            }
            if f > 0.01 {
                return 42;
            }
            return 41;
        }
        // A one-shot with the legs free plays full-body; with them committed
        // it moves to `overlay()` and the locomotion anim stays the base.
        if !self.lower_body_committed() {
            if self.cast_active() {
                return self.cast_hold_anim();
            }
            if self.swing_active() {
                return crate::net::self_swing_anim();
            }
        }
        if self.airborne {
            // `creature_anim::select::current_special`: the Fall loop plays only
            // once the fall is far; a jumped arc stays in the Jump bracket for its
            // whole arc - JumpStart (37) until that clip's authored length, then
            // the Jump hang (38) - and a step-off that is not yet far keeps its
            // gait (`0x5fd8e8`), so it falls through to the pick below.
            if self.fall_far {
                return 40;
            }
            if self.jump_zspeed > JUMP_ARC_MIN_UP {
                return if self.jump_t * 1000.0 < JUMP_ENTER_MS {
                    37
                } else {
                    38
                };
            }
        } else if self.land_id != 0 {
            return self.land_id;
        }
        // The loot leg (`0x5fd260`) sits after locomotion and the airborne
        // freeze, ahead of the Stand/Ready idles and their shuffle.
        if self.loot_kneeling() {
            return ANIM_LOOT;
        }
        // A posture the server has the body in enters on its get-down clip, holds the posture loop
        // while nothing translates it, and leaves on its get-up clip (benilla-app's
        // `Special::Pose`, whose `interruptible_by_move` lets the gait cut the get-up short). The
        // clips' lengths come from this body's own model (`bracket_posture`); a keyboard turn keeps
        // the sit loop rather than answering with the shuffle below.
        let posture = self.stand_state();
        let still = self.posture_move_flags() & benilla_app::move_flags::ANY_MOVE == 0;
        // A chair is a standing override in the reference, not a `Special::Pose`: the low,
        // medium and high chair loops (102/103/104) play in place, with no get-down/get-up
        // bracket. Mapping 4..6 onto the SIT pose played SitGround at the character origin,
        // which read as squatting on the floor under the chair.
        if still {
            match posture {
                4 => return 102,
                5 => return 103,
                6 => return 104,
                _ => {}
            }
        }
        let in_pose = matches!(posture, 1 | 3 | 8);
        if in_pose && still {
            if self.pose_anim != 0 {
                return self.pose_anim;
            }
            return u32::from(benilla_app::posture_loop_anim(posture));
        }
        if !in_pose && still && self.pose_anim != 0 {
            return self.pose_anim;
        }
        let hs = (self.vel[0] * self.vel[0] + self.vel[1] * self.vel[1]).sqrt();
        if hs < 0.1 {
            // Turning in place plays the shuffle (11 left, 12 right), keyed on
            // the body's own rotation (`0x5fd3f0`), not the turn keys: the
            // body is planted below the 90° ceiling, and the release sweep
            // keeps shuffling until it lands on the aim.
            if self.body_turn_step > 1.0e-5 {
                return 11;
            }
            if self.body_turn_step < -1.0e-5 {
                return 12;
            }
            return 0; // Stand
        }
        if f < -0.01 {
            13 // WalkBackwards dominates strafe
        } else if hs > 2.0 * 2.5 {
            5 // Run above twice the walk speed
        } else {
            4 // Walk
        }
    }

    /// The base clip's playback rate, `0x5fe2f0`'s `current speed / (moveSpeed · ‖scale‖)`: only a
    /// [`RATE_SCALED_ANIMS`] clip takes it, and only over a divisor above zero - a signed backwards
    /// or swimming gait stays 1×, as benilla-app's `scaled_rate` guards.
    fn anim_rate(&self, anim: u32) -> f32 {
        self.rate_over(anim, &self.rate_move_speed)
    }

    /// The same rate for the ridden model, whose own clips and scale the mount table holds.
    fn mount_anim_rate(&self) -> f32 {
        if !self.mounted {
            return 1.0;
        }
        self.rate_over(self.mount_anim(), &self.mount_rate_speed)
    }

    fn rate_over(&self, anim: u32, table: &[f32; RATE_SCALED_ANIMS.len()]) -> f32 {
        let Some(idx) = RATE_SCALED_ANIMS.iter().position(|&id| id as u32 == anim) else {
            return 1.0;
        };
        let divisor = table[idx];
        if divisor <= 0.0 {
            return 1.0;
        }
        let hs = (self.vel[0] * self.vel[0] + self.vel[1] * self.vel[1]).sqrt();
        hs / divisor
    }

    fn state(&self) -> BnPlayerState {
        let (eye, target) = self.camera();
        let (overlay_anim, overlay_weight, overlay_elapsed) = self.overlay();
        let (twist_spine, twist_head) =
            armed_twist_shares(wrap_pi(self.yaw - self.model_yaw), self.mounted);
        BnPlayerState {
            pos: self.pos,
            yaw: self.model_yaw,
            cam_eye: eye,
            cam_target: target,
            cam_pitch: self.cam_pitch,
            cam_distance: self.cam_distance,
            speed: (self.vel[0] * self.vel[0] + self.vel[1] * self.vel[1]).sqrt(),
            grounded: self.grounded as u32,
            mounted: self.mounted as u32,
            mount_display: self.server_mount,
            mount_anim: self.mount_anim(),
            anim: self.anim(),
            overlay_anim,
            overlay_weight,
            overlay_anim_ms: (overlay_elapsed * 1000.0) as u32,
            twist_spine,
            twist_head,
            aim_yaw: self.yaw,
            cam_yaw: self.cam_yaw,
            axes: [self.input.forward, self.input.strafe, self.input.turn],
            mount_pitch: self.mount_pitch,
            mount_roll: self.mount_roll,
            anim_rate: self.anim_rate(self.anim()),
            mount_anim_rate: self.mount_anim_rate(),
        }
    }
}

/// Parse one ADT into collision triangles (world coords), bucketed by chunk.
fn load_tile(archives: &[benilla_mpq::Archive], map: &str, tx: i32, ty: i32) -> Option<TileCol> {
    let path = format!("World\\Maps\\{map}\\{map}_{tx}_{ty}.adt");
    let bytes = archives.iter().rev().find_map(|a| {
        if a.contains(&path) {
            a.read_file(&path).ok()
        } else {
            None
        }
    })?;
    Some(tile_col_from_mesh(&adt_to_tile_mesh(&bytes).ok()?))
}

/// The collision half of an ADT, from the mesh the tile worker already parsed.
pub(crate) fn tile_col_from_mesh(mesh: &benilla_formats::TileMesh) -> TileCol {
    let mut col = TileCol::new();
    col.wmos = mesh.wmos.clone();
    col.doodads = mesh.doodads.clone();
    for c in &mesh.chunks {
        col.liquids.extend(c.liquids.iter().cloned());
        if c.impassable {
            add_impassable_fences(c, &mut col);
        }
        if c.positions.len() < 3 || c.indices.len() < 3 {
            continue;
        }
        for tri in c.indices.chunks_exact(3) {
            let ia = tri[0] as usize;
            let ib = tri[1] as usize;
            let ic = tri[2] as usize;
            let (Some(a), Some(b), Some(cc)) = (
                c.positions.get(ia).copied(),
                c.positions.get(ib).copied(),
                c.positions.get(ic).copied(),
            ) else {
                continue;
            };
            let t = Tri::new(a, b, cc);
            let mx = (a[0] + b[0] + cc[0]) / 3.0;
            let my = (a[1] + b[1] + cc[1]) / 3.0;
            let (cx, cy) = world_to_chunk(mx, my);
            col.buckets[((cy % 16) * 16 + (cx % 16)) as usize].push(t);
        }
    }
    col.index_terrain_cells();
    col
}

/// How far an impassable chunk's fence rises from the chunk AABB's min z
/// (`chunk+0x4c`): the reference's `(0, 0, 32000.0)` (`0x46fa0000` at
/// `0x6ab599`, emitter `0x6ab530`). Nothing extends below, so a mover under the
/// chunk floor (a mine, the sea bed) passes beneath.
const FENCE_REACH: f32 = 32000.0;

/// The four side quads of an impassable chunk (`MCNK` header bit 1, read at
/// `0x6aae2a`): without them the mover walks straight into a mountain chunk,
/// sinks under its surface and is left inside the world. Built from the 9x9
/// outer grid's corners (row `r` starts at `r·17`) from the chunk's min z up
/// [`FENCE_REACH`]; vertical, so they never answer as a floor.
fn add_impassable_fences(c: &benilla_formats::ChunkMesh, col: &mut TileCol) {
    let Some(floor) = c.positions.iter().map(|p| p[2]).reduce(f32::min) else {
        return; // a chunk with no vertices has no AABB to stand a fence on
    };
    const SIDES: [[usize; 2]; 4] = [
        [8, 0],     // north (row 0), walked east → west
        [136, 144], // south (row 8), walked west → east
        [0, 136],   // west (col 0), walked north → south
        [144, 8],   // east (col 8), walked south → north
    ];
    // The chunk's own bucket, from its centre vertex (row 4, col 4).
    let Some(centre) = c.positions.get(72) else {
        return;
    };
    let (cx, cy) = world_to_chunk(centre[0], centre[1]);
    let bucket = ((cy % 16) * 16 + (cx % 16)) as usize;
    let top = floor + FENCE_REACH;
    for [from, to] in SIDES {
        let (Some(a), Some(b)) = (c.positions.get(from), c.positions.get(to)) else {
            continue;
        };
        col.buckets[bucket].push(Tri::new(
            [a[0], a[1], floor],
            [b[0], b[1], floor],
            [b[0], b[1], top],
        ));
        col.buckets[bucket].push(Tri::new(
            [a[0], a[1], floor],
            [b[0], b[1], top],
            [a[0], a[1], top],
        ));
    }
}

// ---- C ABI ----

fn player_mut(world: *mut BnWorld) -> Option<&'static mut Player> {
    if world.is_null() {
        return None;
    }
    // SAFETY: the host owns the handle and calls from one thread.
    let w = unsafe { &mut *world };
    w.player.as_mut()
}

/// Start the middle-layer player: `map`, feet position in WoW yards (X, Y).
/// Loads the ADT under it and drops the feet on the first floor found.
#[no_mangle]
pub extern "C" fn bn_player_reset(
    world: *mut BnWorld,
    map: *const std::ffi::c_char,
    x: f32,
    y: f32,
) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NAV);
    if world.is_null() || map.is_null() {
        return 0;
    }
    let Some(map) = crate::cstr_to_str(map) else {
        return 0;
    };
    let w = unsafe { &mut *world };
    let mut p = Player::new(map, x, y);
    if w.wmo_map_dir.eq_ignore_ascii_case(map) {
        if let Some(inst) = w.wmo_map.clone() {
            p.attach_wmo_map(inst);
        }
    }
    p.ensure_tiles(&w.archives);
    // A city's floors enter the set with its WMO fold, which runs in 2 ms slices
    // after this call. The drop below is a one-shot, so taken early it seats the
    // body on the ADT under the pavement (Stormwind: 75.1 against a street at
    // 93.8), and the mover's snap cannot lift a body a whole storey down - its
    // seat filter only trusts a floor within a step. Fold this tile first, and
    // bound the wait the way the reference bounds its settle hold: the clock only
    // runs while the fold stops advancing (`WMO_GATE_MAX_S`), never against a
    // fold that is still bringing geometry in.
    let tile = Player::tile_of(x, y);
    let mut cursor = p
        .tiles
        .get(&tile)
        .map(|t| (t.wmo_inst, t.wmos.len(), p.tiles.len()));
    let mut stalled = std::time::Instant::now();
    while p.floors_folding(x, y) {
        p.ensure_tiles(&w.archives);
        p.ensure_wmo(&mut w.chain, &mut w.wmo_collision);
        let now = p
            .tiles
            .get(&tile)
            .map(|t| (t.wmo_inst, t.wmos.len(), p.tiles.len()));
        if now != cursor {
            cursor = now;
            stalled = std::time::Instant::now();
        }
        if stalled.elapsed() >= std::time::Duration::from_secs_f64(WMO_GATE_MAX_S as f64) {
            break;
        }
    }
    // 落座用参考那份 spawn snap 的律：地形面之上第一张可行走面（街面），不是整根射线上
    // 最高的那张 —— 城里最高面是屋顶，把它当座位就是把身体写进屋顶（实测 116.06）。
    // 没有地形参照（室内/缺 ADT）时退回最高可行走面，与那份的 `seat.is_none()` 一支同义。
    let seat = p
        .terrain_z(x, y)
        .and_then(|tz| p.lowest_floor_above(x, y, tz, 60.0))
        .or_else(|| p.ground(x, y, f32::MAX).map(|(z, _)| z));
    if let Some(z) = seat {
        p.pos[2] = z;
        p.grounded = true;
        p.last_ground = p.pos;
    }
    // Warm the window's collision meshes while the loading screen still covers
    // the seat. The fold above only waits for this tile's own set, so the
    // neighbouring placements' models were first parsed on the step into them -
    // Stormwind's 441,768-face WMO froze one tick ~0.5 s, then the body jumped
    // the accumulated distance. Unbudgeted on purpose: this runs behind the
    // load, before the body is released, and `wmo_blocks_owed` still gates it.
    {
        let mut rounds = 0;
        while rounds < 4096 {
            let before = w.wmo_collision.len();
            p.prefetch_wmo_models(&mut w.chain, &mut w.wmo_collision);
            rounds += 1;
            if w.wmo_collision.len() == before {
                break;
            }
        }
    }
    w.player = Some(p);
    1
}

/// Place the middle layer's body at a server position (feet, WoW yards) and
/// heading. Unlike `bn_player_reset` the feet keep the server Z (the client's
/// own `MSG_MOVE_TELEPORT_ACK` path does the same) and the local predictor's
/// velocity is dropped so the next tick starts clean. The map is switched when
/// it differs from the resident one (a login can land in another continent).
#[no_mangle]
pub extern "C" fn bn_player_teleport(
    world: *mut BnWorld,
    map: *const std::ffi::c_char,
    x: f32,
    y: f32,
    z: f32,
    yaw: f32,
) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NAV);
    if world.is_null() {
        return 0;
    }
    let Some(map) = crate::cstr_to_str(map) else {
        return 0;
    };
    let w = unsafe { &mut *world };
    let Some(mut p) = w.player.take() else {
        return 0;
    };
    if p.map_of() != map {
        p = Player::new(map, x, y);
        if w.wmo_map_dir.eq_ignore_ascii_case(map) {
            if let Some(inst) = w.wmo_map.clone() {
                p.attach_wmo_map(inst);
            }
        }
    }
    p.set_server_pose([x, y, z], yaw);
    p.ensure_tiles(&w.archives);
    w.player = Some(p);
    1
}

/// Held movement input: forward/strafe/turn -1..1 (in the aim's basis; turn is
/// left-positive and the host sends it only while the right button is up), jump
/// and walk as 0/1, and `up` (-1..1) for roam mode's Space/Ctrl. The host
/// forwards the raw key state each frame.
#[no_mangle]
pub extern "C" fn bn_player_input(
    world: *mut BnWorld,
    forward: f32,
    strafe: f32,
    turn: f32,
    jump: u32,
    walk: u32,
    up: f32,
) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NAV);
    let Some(p) = player_mut(world) else { return 0 };
    p.input.forward = forward;
    p.input.strafe = strafe;
    p.input.turn = turn;
    p.host_axes = [forward, strafe, turn];
    p.input.jump = jump != 0;
    p.input.walk = walk != 0;
    p.input.up = up;
    1
}

/// The stock UI's held movement axes, and whether a binding owns them at all:
/// the world frame's `MoveForwardStart`/... bodies drive this instead of the
/// host's raw key state, as the 1.12 bindings drive the real client.
pub(crate) fn ui_move(world: *mut BnWorld, forward: f32, strafe: f32, turn: f32, held: bool) {
    if let Some(p) = player_mut(world) {
        p.ui_input = held.then_some([forward, strafe, turn]);
    }
}

/// A `Jump()` binding's press: spent on the next locomotion tick.
pub(crate) fn ui_jump(world: *mut BnWorld) {
    if let Some(p) = player_mut(world) {
        p.ui_jump = true;
    }
}

/// The binding layer's held vertical command for swimming.
pub(crate) fn ui_vertical(world: *mut BnWorld, direction: f32) {
    if let Some(p) = player_mut(world) {
        p.ui_vertical = direction.clamp(-1.0, 1.0);
    }
}

/// A `SitOrStand()` press — the X binding, `/sit` and the Lua verb all come through here —
/// spent on the next locomotion tick against the stand state it then reads.
pub(crate) fn ui_sit_or_stand(world: *mut BnWorld) {
    if let Some(p) = player_mut(world) {
        p.sit_ask = true;
    }
}

/// A `ToggleRun()` binding's press: the walk flag the tick then holds.
pub(crate) fn ui_toggle_walk(world: *mut BnWorld) {
    if let Some(p) = player_mut(world) {
        let next = !p.input.walk;
        p.ui_walk = Some(next);
        p.input.walk = next;
    }
}

/// A `CameraZoomIn`/`CameraZoomOut` binding: positive notches pull the eye in.
pub(crate) fn ui_zoom(world: *mut BnWorld, notches: f32) {
    if let Some(p) = player_mut(world) {
        p.cam_target_distance = (p.cam_target_distance - notches).clamp(0.0, CAM_DIST_DEFAULT);
    }
}

/// The body's feet position, for the UI's nearest-unit picks.
pub(crate) fn ui_pos(world: *mut BnWorld) -> Option<[f32; 3]> {
    unsafe { world.as_ref() }.and_then(|w| w.player.as_ref().map(|p| p.pos))
}

pub(crate) fn ui_emote_state(world: *mut BnWorld) -> Option<(u8, u32)> {
    unsafe { world.as_ref() }
        .and_then(|w| w.player.as_ref())
        .map(|p| (p.stand_state(), p.posture_move_flags()))
}

/// The reference's up-edge click predicate (`0x514ae0`), as
/// `crates/benilla-app/src/player/camera.rs` states it: a click is a release within
/// 200 ms, or within 800 ms while the drag has asked for under 2.25° of yaw and
/// 2.0° of pitch. Travel sums absolute motion per axis (`0x514400`), charged before
/// any clamp, so a drag pinned at the pitch limit still spends the budget.
const CLICK_FREE_WINDOW: f32 = 0.200;
const CLICK_HOLD_CEILING: f32 = 0.800;
const CLICK_YAW_TRAVEL: f32 = 2.25 * std::f32::consts::PI / 180.0;
const CLICK_PITCH_TRAVEL: f32 = 2.0 * std::f32::consts::PI / 180.0;

/// An undecided primary press: the reference's `[0xbe1148]` word, press time at
/// `+0x14` and the two travel accumulators.
#[derive(Clone, Copy)]
struct PressGesture {
    at: f32,
    yaw_travel: f32,
    pitch_travel: f32,
}

impl PressGesture {
    fn new(at: f32) -> Self {
        Self {
            at,
            yaw_travel: 0.0,
            pitch_travel: 0.0,
        }
    }

    fn is_click(&self, now: f32) -> bool {
        let elapsed = now - self.at;
        elapsed < CLICK_FREE_WINDOW
            || (elapsed < CLICK_HOLD_CEILING
                && self.yaw_travel < CLICK_YAW_TRAVEL
                && self.pitch_travel < CLICK_PITCH_TRAVEL)
    }
}

/// The mouse buttons the world owns, latched at the press
/// (`crates/benilla-app/src/player/camera.rs`'s `WorldMouse`). 1.12 reads the
/// `TURNORACTION` and `CAMERAORSELECTORMOVE` bindings through the world frame, and a press a UI
/// frame captured never dispatches one: no look session, no turn channel. The world's down sets a
/// held bit and that button's up clears it, so a frame appearing under the cursor cannot steal it.
#[derive(Default)]
pub(crate) struct WorldMouse {
    /// `[0]` the left button's, `[1]` the right's: held by the world right now.
    held: [bool; 2],
    /// `MouselookStart` holds the TurnOrAction channel (`0x514231`) with no button held.
    scripted: bool,
    /// One undecided press per primary button, settled by its release
    /// (`0x514ae0`): the world only picks what this says is a click.
    clicks: [Option<PressGesture>; 2],
}

impl WorldMouse {
    fn slot(button: &str) -> Option<usize> {
        match button {
            "LeftButton" => Some(0),
            "RightButton" => Some(1),
            _ => None,
        }
    }

    /// The TurnOrAction channel, `[InputControl+4] & 1`, which `IsMouselooking()` reads: the
    /// world's right button, or a `MouselookStart` with none.
    pub(crate) fn turn(&self) -> bool {
        self.held[1] || self.scripted
    }

    /// Both primaries held: a chord, never a select (`0x514ac1`).
    fn both(&self) -> bool {
        self.turn() && self.held[0]
    }

    /// One button edge. A down edge belongs to the world when no frame took it, or when a look
    /// session already owns the cursor: a chord's second button is the world's too. The press
    /// arms its click test unless the other channel is held (`0x51491f` engages, the release
    /// decides), and the release answers with the settled click as `[1 << slot]`.
    pub(crate) fn edge(&mut self, button: &str, down: bool, frame_took: bool, now: f32) -> u32 {
        let Some(i) = Self::slot(button) else {
            return 0;
        };
        if !down {
            self.held[i] = false;
            return match self.clicks[i].take() {
                Some(gesture) if gesture.is_click(now) => 1 << i,
                _ => 0,
            };
        }
        if !frame_took || self.turn() || self.held[0] {
            self.held[i] = true;
        }
        if self.both() {
            self.clicks = [None, None];
        } else {
            // The other channel owns the gesture: a right press with left held and a
            // left press on the turn channel each arm nothing (`0x514ac1`, `0x51481a`).
            let other_held = if i == 1 { self.held[0] } else { self.turn() };
            self.clicks[i] = (!frame_took && !other_held).then(|| PressGesture::new(now));
        }
        0
    }

    /// Charge this frame's travel to every undecided press (`0x514400`), in the same radians the
    /// rotation law spends.
    fn note_travel(&mut self, dx: f32, dy: f32) {
        let (yaw_rate, pitch_rate) = look_rates();
        let (yaw, pitch) = (dx.abs() * yaw_rate, dy.abs() * pitch_rate);
        for gesture in self.clicks.iter_mut().flatten() {
            gesture.yaw_travel += yaw;
            gesture.pitch_travel += pitch;
        }
    }

    /// The TurnOrAction channel's rise or fall. A `MouselookStart`/`Stop` the VM ran (`disarm`)
    /// also drops the undecided presses (`0x514810(0)` stores mode 0 unguarded), which is why a
    /// stop's release and the button after it select nothing; the right button's own binding does
    /// not, or a right click could never attack.
    fn set_channel(&mut self, on: bool, disarm: bool) {
        if disarm {
            self.clicks = [None, None];
        }
        if on {
            self.scripted = true;
        } else {
            self.scripted = false;
            self.held[1] = false;
        }
    }
}

thread_local! {
    static BN_LOOK: RefCell<WorldMouse> = const { RefCell::new(WorldMouse {
        held: [false; 2],
        scripted: false,
        clicks: [None; 2],
    }) };
    static BN_LOOK_AT: std::time::Instant = std::time::Instant::now();
    /// `CameraControl::cursor_released`, for the host's window: the look session outlives a
    /// deactivate (`0x514490` keeps the mouse bits), and while the window is not the foreground
    /// one the pointer belongs to the other applications.
    static BN_LOOK_RELEASED: Cell<bool> = const { Cell::new(false) };
}

/// Seconds since this thread's first look event, the clock the press predicate
/// measures on (`GetTickCount` in the reference).
fn look_now() -> f32 {
    BN_LOOK_AT.with(|t| t.elapsed().as_secs_f32())
}

/// Whether a look session owns the cursor at all: the right button's channel or
/// a left drag the world took. With neither, the pointer belongs to the UI and a
/// delta moves nothing.
pub(crate) fn look_session() -> bool {
    BN_LOOK.with(|l| l.borrow().turn() || l.borrow().held[0])
}

/// A mouse button edge, from `bn_ui_mouse_button`: `frame_took` is that frame's verdict, the one
/// thing that decides whether the world owns the press. The release answers with the click the
/// reference's predicate settles: bit0 the left button's, bit1 the right's.
pub(crate) fn ui_mouse_edge(button: &str, down: bool, frame_took: bool) -> u32 {
    BN_LOOK.with(|l| l.borrow_mut().edge(button, down, frame_took, look_now()))
}

/// Charge this frame's pointer travel to the undecided presses, so a drag spends its click budget
/// (`0x514400`) exactly as it spends the camera's rotation.
pub(crate) fn note_travel(dx: f32, dy: f32) {
    BN_LOOK.with(|l| l.borrow_mut().note_travel(dx, dy));
}

/// Whether the TurnOrAction channel is held: the drag turns the body, not just the camera.
pub(crate) fn look_turn() -> bool {
    BN_LOOK.with(|l| l.borrow().turn())
}

/// The `TURNORACTION` binding's Start/Stop, which is the right button's own channel: it holds the
/// channel without touching the undecided click, or a right click could never attack.
pub(crate) fn ui_turn_held(on: bool) {
    BN_LOOK.with(|l| l.borrow_mut().set_channel(on, false));
}

/// The `MouselookStart`/`Stop` calls the VM made since the last pass, applied in call order, and
/// the channel's state handed to `IsMouselooking` for it to read.
pub(crate) fn drive_mouselook(script: &mut benilla_ui::script::UiScript) {
    for on in script.take_mouselook_calls() {
        // Only `MouselookStop` drops the undecided press (`0x514810(0)` stores
        // mode 0). `MouselookStart` runs from the right button's own
        // `TurnOrActionStart` on the press frame; arming the disarm there wiped
        // the click the release was about to settle, so every right click came
        // out as `BnClick: up ... pair=0 fired=0`.
        BN_LOOK.with(|l| l.borrow_mut().set_channel(on, !on));
    }
    script.set_turn_or_action_held(look_turn());
}

/// `bn.SweptMover` host gate: 1 = the swept mover (passes of at most half a
/// capsule radius, default), 0 = the old one-destination point test. Returns
/// the previous value, so the caller's log line can show what changed.
#[no_mangle]
pub extern "C" fn bn_player_swept_mover(on: u32) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NAV);
    let prev = SWEPT_MOVER.swap(on != 0, Ordering::Relaxed);
    u32::from(prev)
}

/// Roam mode on/off: free flight for touring the map (no gravity, collision or
/// water). Returns 1 with the flag applied. Turning it off leaves the body to
/// gravity from wherever it is, so the void guard still catches a bad drop.
#[no_mangle]
pub extern "C" fn bn_player_fly(world: *mut BnWorld, on: u32) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NAV);
    let Some(p) = player_mut(world) else { return 0 };
    p.fly = on != 0;
    if !p.fly {
        p.vel = [0.0; 3];
        p.grounded = false;
        p.snap_pending = true;
    }
    1
}

/// Mouse look: the frame's OS pointer pixels, turned by the reference's per-axis law
/// (`0x50fee0`): `cameraYawMoveSpeed × Δx / 800` degrees of yaw and
/// `cameraPitchMoveSpeed × Δy / 600` of pitch, so yaw turns 1.5× the pitch axis at the
/// shipped 180/90. Pitch clamped to ±89°.
/// `turn_body` != 0 is the right button: `camera` turns the character with
/// the camera, so the aim and the rendered body turn too. The left button
/// only orbits, leaving the aim (and WASD's basis) where it was.
#[no_mangle]
pub extern "C" fn bn_player_mouse(world: *mut BnWorld, dx: f32, dy: f32) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NAV);
    // The host reports the pointer's travel every frame, in the pixels the law is
    // measured in. It is charged to an undecided press before anything else, as the
    // reference does: a drag spends its click budget whether or not it turns.
    note_travel(dx, dy);
    // Only a look session the world owns moves anything.
    if !look_session() {
        return 0;
    }
    let Some(p) = player_mut(world) else { return 0 };
    // Which channel the drag runs on is the world mouse's, not the host's: the
    // TurnOrAction bit turns the body, a left drag only orbits the camera.
    p.look(dx, dy, look_turn());
    1
}

/// Whether a look session owns the cursor right now. The host has no window
/// grab, so it hides and pins the pointer for the session the way
/// `engage_look`'s `take_cursor` does, and a drag that reaches the window edge
/// keeps turning instead of stalling.
#[no_mangle]
pub extern "C" fn bn_player_look_session() -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NAV);
    look_session() as u32
}

/// The window's focus edge, read once per frame, mirroring `sync_look_focus`
/// (`crates/benilla-app/src/player/camera.rs`): a session outlives a deactivate, so the pointer
/// is handed back to the other applications while the window is not the foreground one and taken
/// again when it comes back. Returns whether the session holds the pointer through this whole
/// frame: the host pins and hides it only then, and drops the frame's travel otherwise, so the
/// view does not jolt on the frame the window returns.
#[no_mangle]
pub extern "C" fn bn_player_look_focus(focused: u32) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NAV);
    let focused = focused != 0;
    if !look_session() {
        return focused as u32;
    }
    BN_LOOK_RELEASED.with(|r| match (focused, r.get()) {
        (false, false) => {
            r.set(true);
            0
        }
        (true, true) => {
            // `take_cursor` again: the anchor moves to where the player brought the
            // pointer back, so the next frame's travel is measured from there.
            r.set(false);
            0
        }
        _ => focused as u32,
    })
}

/// Whether the pointer was handed back during the session that just ended: `disengage_look`
/// restores the stash only when it was still ours, otherwise the pointer stays wherever the
/// player left it. Reads and clears, like the reference's `mem::take`.
#[no_mangle]
pub extern "C" fn bn_player_look_released() -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NAV);
    BN_LOOK_RELEASED.with(|r| r.replace(false) as u32)
}

/// Wheel zoom: `notches` positive = closer (CameraZoomIn 1.0 per notch).
#[no_mangle]
pub extern "C" fn bn_player_zoom(world: *mut BnWorld, notches: f32) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NAV);
    let Some(p) = player_mut(world) else { return 0 };
    p.cam_target_distance = (p.cam_target_distance - notches).clamp(0.0, CAM_DIST_DEFAULT);
    1
}

/// Our body's swing one-shot (`0x6246a0`): the host calls it for every
/// `SMSG_ATTACKERSTATEUPDATE` that names us, a whiff as much as a hit. Ignored in
/// the air or mounted, where the body cannot play it whole.
///
/// Returns the clip the body swings - the equipped main hand's, the same table
/// the server's `GetWeapon` (`0x6246a0`) reads at each swing - so the host can
/// rewind it on that packet. The reference re-arms the sequence every hit; a
/// dedupe on the base id alone would swallow the second swing while the first
/// window is still open.
#[no_mangle]
pub extern "C" fn bn_player_swing(world: *mut BnWorld) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NAV);
    let Some(p) = player_mut(world) else { return 0 };
    if !p.grounded || p.mounted {
        return 0;
    }
    crate::net::refresh_self_swing_anim();
    p.attack_left = SWING_WINDOW;
    crate::net::self_swing_anim()
}

/// Mount / dismount preview (the same flag drives speed and the Mount idle).
/// A server mount is the server's to end: while `UNIT_FIELD_MOUNTDISPLAYID`
/// is set the key changes nothing.
#[no_mangle]
pub extern "C" fn bn_player_toggle_mount(world: *mut BnWorld) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NAV);
    let Some(p) = player_mut(world) else { return 0 };
    if p.server_mount != 0 {
        return 1;
    }
    p.mount_preview = !p.mount_preview;
    p.mounted = p.mount_preview;
    if p.mounted {
        p.attack_left = 0.0;
    }
    p.mounted as u32
}

/// The cast in flight's `SpellVisual` kits as `AnimationData` ids: the precast
/// kit's anim is held for the cast, the cast kit's plays once at its GO
/// (`creature_anim::spell_visual::route_cast_visuals`). `None` when the world's
/// tables cannot be read yet (the tick retries), `Some(None)` when the spell or
/// its visual row is not in them (no kit to hold or play).
fn resolve_cast_kit(w: &mut BnWorld, spell_id: u32) -> Option<Option<CastKit>> {
    if w.spells.is_none() {
        w.spells = w
            .chain
            .as_mut()
            .and_then(|c| benilla_formats::load_spell_catalog(c).ok());
    }
    w.spells.as_ref()?;
    let visuals = crate::fx::visual_catalog(w)?;
    let visual = w
        .spells
        .as_ref()
        .and_then(|s| s.get(spell_id))
        .map_or(0, |d| d.visual);
    Some(visuals.stages(visual).map(|stages| {
        let anim = |kit: u32| visuals.kit(kit).and_then(|k| k.anim_id).map(u32::from);
        let release_fx = visuals
            .kit(stages.cast)
            .map(|kit| {
                kit.effects()
                    .filter(|(tag, _)| *tag != benilla_formats::WORLD_EFFECT_TAG)
                    .filter_map(|(tag, effect)| {
                        visuals
                            .effect_path(effect)
                            .map(|path| (tag, crate::creature::m2_path(path)))
                    })
                    .collect()
            })
            .unwrap_or_default();
        CastKit {
            hold: anim(stages.precast),
            release: anim(stages.cast),
            release_fx,
        }
    }))
}

/// Which stage of a spell's visual chain a unit plays, the `SpellVisual.dbc` row's fields 1-3.
#[derive(Clone, Copy)]
pub(crate) enum KitStage {
    /// Field 1, played on the caster at `SMSG_SPELL_START` (`0x6e7700` -> `0x6ec220`).
    Precast,
    /// Field 2, played on the caster at `SMSG_SPELL_GO` (`0x6e807b`).
    Cast,
    /// Field 3, played on each hit unit at `SMSG_SPELL_GO` (`0x6e8bf0`).
    Impact,
}

/// The kit `spell` asks of any unit at `stage`: the clip its `SpellVisualKit` field 2 names, which
/// `0x60edf0` hands to `0x5fe2f0`, and its populated effect slots as `(attach tag, M2 path)`.
/// `None` while the tables cannot be read yet, so the tick retries; a stage with no kit row is
/// `Some((None, []))`, as the client plays nothing for it.
pub(crate) fn unit_spell_kit(
    w: &mut BnWorld,
    spell: u32,
    stage: KitStage,
) -> Option<(Option<u32>, Vec<(u16, String)>)> {
    let trace = crate::net::cast_trace();
    if w.spells.is_none() {
        w.spells = w
            .chain
            .as_mut()
            .and_then(|c| benilla_formats::load_spell_catalog(c).ok());
    }
    let Some(spell_row) = w.spells.as_ref().and_then(|c| c.get(spell)) else {
        if trace {
            eprintln!("BnCastLane: no Spell.dbc row spell={spell}");
        }
        return None;
    };
    let visual = spell_row.visual;
    let Some(visuals) = crate::fx::visual_catalog(w) else {
        if trace {
            eprintln!("BnCastLane: no visual catalog spell={spell}");
        }
        return None;
    };
    let Some(stages) = visuals.stages(visual) else {
        if trace {
            eprintln!("BnCastLane: no SpellVisual row spell={spell} visual={visual}");
        }
        return None;
    };
    let (name, kit_id) = match stage {
        KitStage::Precast => ("precast", stages.precast),
        KitStage::Cast => ("cast", stages.cast),
        KitStage::Impact => ("impact", stages.impact),
    };
    let Some(kit) = visuals.kit(kit_id) else {
        if trace {
            eprintln!("BnCastLane: stage={name} spell={spell} visual={visual} kit={kit_id} absent");
        }
        return Some((None, Vec::new()));
    };
    let fx: Vec<(u16, String)> = kit
        .effects()
        .filter(|(tag, _)| *tag != benilla_formats::WORLD_EFFECT_TAG)
        .filter_map(|(tag, effect)| {
            visuals
                .effect_path(effect)
                .map(|path| (tag, crate::creature::m2_path(path)))
        })
        .collect();
    let anim = kit.anim_id.map(u32::from);
    if trace {
        eprintln!(
            "BnCastLane: stage={name} spell={spell} visual={visual} kit={kit_id} anim={} fx={}",
            anim.unwrap_or(0),
            fx.len()
        );
    }
    Some((anim, fx))
}

/// The authored length, in seconds, of each posture one-shot on the body M2 the host animates, in
/// `Player::pose_clip_slot`'s order: enter then exit for sit, sleep and kneel. `0.0` where the
/// archives, the `CreatureDisplayInfo` row or the clip is missing, when the posture's own pick
/// takes over at once. benilla-app reads the same file, through its `AnimationPlayer`, at
/// `oneshot_finished`.
fn posture_clips(w: &BnWorld, body_model: Option<&str>) -> [f32; 6] {
    let mut out = [0.0f32; 6];
    let Some(path) = body_model else {
        return out;
    };
    for (state, base) in [(1u8, 0usize), (3, 2), (8, 4)] {
        for (slot, id) in [
            (base, benilla_app::posture_enter_anim(state)),
            (base + 1, benilla_app::posture_exit_anim(state)),
        ] {
            out[slot] = crate::char_body::anim_window(w, path, id)
                .map_or(0.0, |(_, _, _, dur, _)| dur as f32 / 1000.0);
        }
    }
    out
}

/// The authored lengths, in seconds, of the two landing one-shots (`[JumpEnd 39, JumpLandRun
/// 187]`) on the body M2. A 0 reads as "not authored", the same miss [`posture_clips`] reports.
fn land_clips(w: &BnWorld, body_model: Option<&str>) -> [f32; 2] {
    let mut out = [0.0f32; 2];
    let Some(path) = body_model else {
        return out;
    };
    for (slot, id) in [(0usize, 39u16), (1, 187)] {
        out[slot] = crate::char_body::anim_window(w, path, id)
            .map_or(0.0, |(_, _, _, dur, _)| dur as f32 / 1000.0);
    }
    out
}

fn check_area_triggers(w: &mut BnWorld) {
    let Some(map_id) = crate::net::current_map_id() else {
        return;
    };
    let Some(player) = w.player.as_ref() else {
        return;
    };
    let pos = player.pos;
    let Some(triggers) = w.area_triggers.as_ref() else {
        return;
    };
    if let Some((latched_map, id)) = w.inside_area_trigger {
        let still_inside = latched_map == map_id
            && triggers
                .on_map(map_id)
                .iter()
                .find(|trigger| trigger.id == id)
                .is_some_and(|trigger| trigger.contains(pos));
        if still_inside {
            return;
        }
    }
    w.inside_area_trigger = None;
    let Some(trigger_id) = triggers
        .first_containing(map_id, pos)
        .map(|trigger| trigger.id)
    else {
        return;
    };
    w.inside_area_trigger = Some((map_id, trigger_id));
    if crate::net::send_cmd(crate::net::Cmd::AreaTrigger(trigger_id)) {
        crate::net::push_event(format!(
            "area_trigger|{trigger_id}|{map_id}|{:.2}|{:.2}|{:.2}",
            pos[0], pos[1], pos[2]
        ));
    }
}

/// Step the player and fill `out` with the pose the host renders.
#[no_mangle]
pub extern "C" fn bn_player_tick(world: *mut BnWorld, dt: f32, out: *mut BnPlayerState) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NAV);
    if out.is_null() {
        return 0;
    }
    if world.is_null() {
        return 0;
    }
    let w = unsafe { &mut *world };
    crate::spell_visual::tick(w, dt);
    // A 300-400 ms bn_player_tick is the mine's fps dip; the tile/mover split
    // alone did not account for it, so every block of the tick is marked.
    let t_all = std::time::Instant::now();
    // Ask the tile worker for the body's own 3x3 window before touching the
    // player: the host's stream window can lag the tile the body walks into,
    // and a sync ADT parse in the tick that adopts it is the border hitch.
    if let Some(p) = w.player.as_ref() {
        let (tx, ty) = Player::tile_of(p.pos[0], p.pos[1]);
        let map = p.map.clone();
        crate::player_prefetch_window(w, &map, tx, ty);
    }
    let t_pre = t_all.elapsed();
    // The cast's kits are looked up once per cast, before the tick that reads
    // the hold: the precast clip is held for the cast, the cast clip is kept
    // for the GO's one-shot. The arm rides the wire's START, so an instant
    // spell with no cast bar still gets its kit (`0x6e7700`).
    let self_spell = crate::net::take_self_cast_arm()
        .or_else(|| crate::net::ui_self_cast().map(|(spell, _, _)| spell));
    if let Some(spell) = self_spell {
        if w.player.as_ref().is_some_and(|p| p.needs_cast_kit(spell)) {
            if let Some(kit) = resolve_cast_kit(w, spell) {
                // `0x60edf0` fires every populated slot of the kit it plays, so the
                // held precast kit glows on our own body too.
                let (hold_anim, hold_fx) =
                    unit_spell_kit(w, spell, KitStage::Precast).unwrap_or((None, Vec::new()));
                // An instant cast has no hold to release, so its precast clip goes out
                // as a one-shot here: `0x6e7700` calls `play_kit` DISCRETE at cast time 0.
                let instant = !w.player.as_ref().is_some_and(|p| p.cast_active());
                if crate::net::cast_trace() {
                    OVERLAY_TRACE.store(u32::MAX, Ordering::Relaxed);
                    eprintln!(
                        "BnCastLane: self kit spell={spell} hold={} release={} fx={} precast_fx={}",
                        kit.as_ref().and_then(|k| k.hold).unwrap_or(0),
                        kit.as_ref().and_then(|k| k.release).unwrap_or(0),
                        kit.as_ref().map_or(0, |k| k.release_fx.len()),
                        hold_fx.len()
                    );
                }
                if let Some(p) = w.player.as_mut() {
                    p.set_cast_kit(spell, kit);
                }
                let guid = crate::net::ui_self_guid();
                if instant && hold_anim.unwrap_or(0) != 0 {
                    let full = u32::from(
                        w.player
                            .as_ref()
                            .is_some_and(|p| !p.lower_body_committed() && !p.mounted()),
                    );
                    crate::net::push_event(format!(
                        "react|{guid}|{}|{full}",
                        hold_anim.unwrap_or(0)
                    ));
                }
            }
        }
    }
    let t_kit = t_all.elapsed();
    // The mount's terrain-conform mode is model data (`GlobalModelFlags & 3`),
    // so it is resolved only when what is ridden changes. A preview mount has
    // no display and reads the host's fallback horse; `0` = nothing mounted.
    let display = crate::net::ui_self_mount_display();
    let preview = w.player.as_ref().is_some_and(|p| p.mount_preview);
    let key = if display != 0 {
        display
    } else if preview {
        u32::MAX
    } else {
        0
    };
    if w.player
        .as_ref()
        .is_some_and(|p| p.mount_tilt_display != key)
    {
        let mount_model = match key {
            0 => None,
            u32::MAX => Some(PREVIEW_MOUNT_MODEL.to_string()),
            _ => crate::creature::catalog(w)
                .and_then(|cat| cat.model(key))
                .map(|m| crate::creature::m2_path(&m.model_path)),
        };
        let mode = mount_model
            .as_deref()
            .map_or(0, |path| crate::model_terrain_tilt(&w.archives, path));
        // The ridden model is the one playing the gait clips, so its `moveSpeed` table and its own
        // rendered scale (`0x5fe2f0`'s `‖row0‖` = `OBJECT_FIELD_SCALE_X` × the display's scale) are
        // what a mounted rate divides by.
        let mount_scale = crate::net::ui_self_fields()
            .and_then(|f| f.object_scale_x())
            .filter(|s| *s > 0.0)
            .unwrap_or(1.0)
            * if key == 0 || key == u32::MAX {
                1.0
            } else {
                crate::selection_ring::display_bounds(w, key).1
            };
        let speeds = mount_model
            .as_deref()
            .map_or([0.0; RATE_SCALED_ANIMS.len()], |path| {
                let mut table = [0.0; RATE_SCALED_ANIMS.len()];
                for (slot, speed) in crate::char_body::anim_move_speeds(w, path, &RATE_SCALED_ANIMS)
                    .into_iter()
                    .enumerate()
                {
                    table[slot] = speed * mount_scale;
                }
                table
            });
        if let Some(p) = w.player.as_mut() {
            p.mount_tilt_display = key;
            p.mount_tilt_mode = mode;
            p.mount_rate_speed = speeds;
        }
    }
    let t_mount = t_all.elapsed();
    // The posture one-shots are bracketed by their authored lengths on the body this display wears:
    // the self `UNIT_FIELD_DISPLAYID`'s `CreatureDisplayInfo` model, the file the host animates.
    // Resolved when the display changes, as the mount's conform mode above is.
    let self_display = crate::net::ui_self_fields()
        .and_then(|f| f.unit_displayid())
        .unwrap_or(0)
        .max(0) as u32;
    if w.player
        .as_ref()
        .is_some_and(|p| p.body_model_display != self_display)
    {
        let body = crate::creature::catalog(w)
            .and_then(|cat| cat.model(self_display))
            .map(|m| crate::creature::m2_path(&m.model_path));
        let clips = posture_clips(w, body.as_deref());
        let land = land_clips(w, body.as_deref());
        // The divisor `0x5fe2f0` takes is the sequence's `moveSpeed` times the rendered scale of the
        // model playing it (`‖row0‖`), so the body's `OBJECT_FIELD_SCALE_X` folds in here.
        let scale = crate::net::ui_self_fields()
            .and_then(|f| f.object_scale_x())
            .filter(|s| *s > 0.0)
            .unwrap_or(1.0);
        let gait = body
            .as_deref()
            .map_or([0.0; RATE_SCALED_ANIMS.len()], |path| {
                let mut table = [0.0; RATE_SCALED_ANIMS.len()];
                for (slot, speed) in crate::char_body::anim_move_speeds(w, path, &RATE_SCALED_ANIMS)
                    .into_iter()
                    .enumerate()
                {
                    table[slot] = speed * scale;
                }
                table
            });
        if let Some(p) = w.player.as_mut() {
            p.body_model_display = self_display;
            p.pose_clips = clips;
            p.land_clips = land;
            p.rate_move_speed = gait;
        }
    }
    let t_body = t_all.elapsed();
    // The level-up ding, on the tick after its `UNIT_FIELD_LEVEL` edge landed: the hardcoded pillar
    // the client arms at the same 0x13 record the corpse sparkle holds (`0x6208e0` replaces the
    // record, so a sparkle and a ding never share the body). benilla-app dings every streamed unit's
    // edge; the bodies this DLL drives are our own. The sound is the model's own `$SND` event, which
    // the host's particle path has no reader for yet.
    let ding = w.player.as_mut().is_some_and(|p| p.take_level_ding());
    if ding {
        if let Some(path) = crate::fx::level_up_model(w) {
            let guid = crate::net::ui_self_guid();
            crate::net::push_event(format!(
                "fx|kit|{guid}|{}|{path}",
                crate::fx::HARDCODED_FX_ATTACH
            ));
            // The model's `$SND` event names the `LevelUp` kit; with no reader for the
            // event block yet, the kit the event would ask for is asked for here.
            crate::audio::play_kit("LevelUp");
        }
    }
    let t_ding = t_all.elapsed();
    // `0x6e7700` and `0x6e7a70` hand every caster to the same kit player, and `0x6e8bf0` hands the
    // hit list to the impact kit: a boss's wind-up models, its cast clip and the model that lands
    // on us go out on the `react|`/`fx|kit|` verbs the host already takes for our own body.
    for (caster, spell) in crate::net::take_precast_kits() {
        if let Some((anim, _)) = unit_spell_kit(w, spell, KitStage::Precast) {
            // `0x60edf0` plays the kit's animation for every kind; kind 4 is the precast loop, and
            // only an animation id below zero skips the leg.
            if let Some(anim) = anim {
                crate::net::push_event(format!("react|{caster}|{anim}|1"));
            }
        }
    }
    for (caster, spell) in crate::net::take_release_kits() {
        if let Some((anim, fx)) = unit_spell_kit(w, spell, KitStage::Cast) {
            if let Some(anim) = anim {
                crate::net::push_event(format!("react|{caster}|{anim}|1"));
            }
            for (tag, path) in fx {
                crate::net::push_event(format!("fx|kit|{caster}|{tag}|{path}"));
            }
        }
    }
    // Split borrows: the tile load reads the archives, the WMO build the chain
    // and its shared model cache.
    let go_from = w.player.as_ref().map(|p| p.pos).unwrap_or([0.0; 3]);
    let mut go_items: Vec<GoItem> = Vec::new();
    static NO_GO: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let no_go = *NO_GO.get_or_init(|| std::env::var("BN_NO_GO").ok().as_deref() == Some("1"));
    for c in crate::net::go_colliders(go_from, GO_COLLIDER_YD, GO_COLLIDER_CAP)
        .into_iter()
        .filter(|_| !no_go)
    {
        let Some(model) = crate::gameobject::model_of(w, c.display_id) else {
            continue;
        };
        go_items.push(GoItem {
            guid: c.guid,
            pos: c.pos,
            quat: c.quat,
            scale: c.scale,
            model: model.path,
        });
    }
    let Some(p) = w.player.as_mut() else { return 0 };
    // Our own same-map teleport (`MSG_MOVE_TELEPORT_ACK`): benilla-app's
    // `SessionEvent::Teleport` branch, landed here. `set_server_pose` drops the
    // predictor's velocity and adopts the server's feet; the tick's spawn hold
    // keeps that Z until the tile's floor set is whole.
    let mut teleported = false;
    if let Some((pos, yaw)) = crate::net::take_self_teleport() {
        p.set_server_pose(pos, yaw);
        teleported = true;
    }
    let t0 = std::time::Instant::now();
    p.ensure_tiles(&w.archives);
    let t1 = std::time::Instant::now();
    p.ensure_wmo(&mut w.chain, &mut w.wmo_collision);
    p.fold_focus_tiles(&mut w.chain, &mut w.wmo_collision);
    let t2 = std::time::Instant::now();
    p.sync_gameobjects(&mut w.chain, &mut w.wmo_collision, &go_items);
    let t3 = std::time::Instant::now();
    p.tick(dt);
    // The GO's cast kit: `play_kit` DISCRETE once the hold is released
    // (`0x60f34c`): full-body on a standing caster, a masked one-shot on a
    // moving one. A mounted body pins Mount (91) as its base and plays the
    // clip on the torso instead (`0x5fe7b5`, `0x5fed90`), so it is masked too.
    if let Some(spell) = crate::net::take_self_cast_release() {
        let fx = p.cast_kit_fx(spell).unwrap_or_default();
        if crate::net::cast_trace() {
            eprintln!(
                "BnCastLane: self release spell={spell} anim={} fx={} full={}",
                p.cast_kit_release(spell).unwrap_or(0),
                fx.len(),
                u32::from(!p.lower_body_committed() && !p.mounted())
            );
        }
        if let Some(anim) = p.cast_kit_release(spell) {
            let full = u32::from(!p.lower_body_committed() && !p.mounted());
            crate::net::push_event(format!(
                "react|{}|{}|{}",
                crate::net::ui_self_guid(),
                anim,
                full
            ));
        }
        // The cast kit's effect slots are part of that same GO play (`0x60edf0`):
        // a summon's hand orb (`Spells\Summon_PreCast_Hand.mdx` at tags 0x15 and
        // 0x16) lands when the mount does. The host hangs them on the body.
        let guid = crate::net::ui_self_guid();
        for (tag, path) in fx {
            crate::net::push_event(format!("fx|kit|{guid}|{tag}|{path}"));
        }
    }
    let t4 = std::time::Instant::now();
    let total_ms = t_all.elapsed().as_secs_f64() * 1000.0;
    let tiles_ms = (t1 - t0).as_secs_f64() * 1000.0;
    let wmo_ms = (t2 - t1).as_secs_f64() * 1000.0;
    let go_ms = (t3 - t2).as_secs_f64() * 1000.0;
    let tick_ms = (t4 - t3).as_secs_f64() * 1000.0;
    // A packaged UE launch detaches the process's std handles, so this reaches
    // the file sink (`BENILLA_MEMLOG`) and not stderr: a 200-470 ms call here is
    // the mine's fps dip and the split names which block pays it.
    if total_ms > 30.0 {
        let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
        crate::mem_count::log(&format!(
            "bn_tick: total={total_ms:.1} pre={} kit={} mount={} body={} ding={} tp={} tiles={tiles_ms:.1} wmo={wmo_ms:.1} go={go_ms:.1} mover={tick_ms:.1}\n",
            ms(t_pre),
            ms(t_kit - t_pre),
            ms(t_mount - t_kit),
            ms(t_body - t_mount),
            ms(t_ding - t_body),
            u32::from(teleported),
        ));
    }
    let s = p.state();
    unsafe {
        *out = s;
    }
    check_area_triggers(w);
    1
}

/// Current pose without stepping `dt`.
#[no_mangle]
pub extern "C" fn bn_player_state(world: *const BnWorld, out: *mut BnPlayerState) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NAV);
    if world.is_null() || out.is_null() {
        return 0;
    }
    let w = unsafe { &*world };
    let Some(p) = w.player.as_ref() else { return 0 };
    unsafe {
        *out = p.state();
    }
    1
}

/// Collision evidence probe for the indoor-leak report: at a WoW-space point,
/// write the tile's WMO bookkeeping, the cell triangle counts, the nearest
/// steep face and a four-direction blocked mask. `out` layout (18 f32):
///   [0] wmos, [1] wmo_inst built, [2] wmo_ready, [3] wmo_mliq built,
///   [4] cell WMO tris, [5] cell doodad tris, [6] nearest steep distance (yd, -1 none),
///   [7..10] nearest steep normal, [10] nearest steep top z,
///   [11..15] blocked toward +X, +Y, -X, -Y,
///   [15] placement 块的账（窗内列到多少个）, [16] 其中真进了物理世界的, [17] 装块门已等秒数
#[no_mangle]
pub extern "C" fn bn_player_collision_probe(
    world: *const BnWorld,
    x: f32,
    y: f32,
    z: f32,
    out: *mut f32,
    cap: u32,
) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NAV);
    if world.is_null() || out.is_null() || cap < 18 {
        return 0;
    }
    let w = unsafe { &*world };
    let Some(p) = w.player.as_ref() else { return 0 };
    let (tx, ty) = Player::tile_of(x, y);
    let mut o = [0.0f32; 18];
    o[6] = -1.0;
    // 装块门的三列：窗内列到多少个 placement、其中真进了物理世界的（`slot` 只在
    // `sync_mover_slots` 交出去那一帧写，排队不算）、门已经等了多久。
    o[15] = p.wmo_blocks.len() as f32;
    o[16] = p
        .wmo_blocks
        .values()
        .filter(|b| b.slot != WmoBlock::NONE && b.slot != WmoBlock::EMPTY)
        .count() as f32;
    o[17] = p.wmo_gate_wait;
    if let Some(t) = p.tiles.get(&(tx, ty)) {
        o[0] = t.wmos.len() as f32;
        o[1] = t.wmo_inst as f32;
        o[2] = i32::from(t.wmo_ready) as f32;
        o[3] = t.wmo_mliq as f32;
        if let Some(i) = TileCol::wmo_cell(tx, ty, x, y) {
            o[4] = t.wmo_cells[i].len() as f32;
            o[5] = t.doodad_cells[i].len() as f32;
        }
    }
    let lo = z + CAPSULE_RADIUS;
    let hi = z + CAPSULE_HEIGHT - CAPSULE_RADIUS;
    let mut best = f32::MAX;
    let mut best_n = [0.0f32; 3];
    let mut best_top = 0.0f32;
    for k in 0..3 {
        let q = [x, y, lo + (hi - lo) * (k as f32 / 2.0)];
        p.any_tri_near(q, |t| {
            if t.n[2].abs() >= GROUND_COS {
                return false;
            }
            let c = closest_on_tri(q, t);
            let d = ((q[0] - c[0]).powi(2) + (q[1] - c[1]).powi(2) + (q[2] - c[2]).powi(2)).sqrt();
            if d < best {
                best = d;
                best_n = t.n;
                best_top = t.v[0][2].max(t.v[1][2]).max(t.v[2][2]);
            }
            false
        });
    }
    if best < f32::MAX {
        o[6] = best;
        o[7] = best_n[0];
        o[8] = best_n[1];
        o[9] = best_n[2];
        o[10] = best_top;
    }
    for (k, (dx, dy)) in [(1.0f32, 0.0f32), (0.0, 1.0), (-1.0, 0.0), (0.0, -1.0)]
        .iter()
        .enumerate()
    {
        o[11 + k] = f32::from(u8::from(p.wall_normal(x, y, z, *dx, *dy).is_some()));
    }
    // SAFETY: the caller passes room for 16 floats.
    unsafe {
        for (i, v) in o.iter().enumerate() {
            *out.add(i) = *v;
        }
    }
    1
}

/// Read-only penetration probe for the leak matrix: the deepest overlap of the
/// capsule's three rings with any steep face around the body, in yards, counted
/// with no one-sided filter so both windings answer. `out` layout (10 f32):
/// [0] max penetration depth (0 = clear), [1] nearest ring-to-face distance
/// (-1 = none), [2..5] the deepest face's world normal, [5] its top z, [6] faces
/// within one radius, [7] feet z, [8] dead flag, [9] stock-binding latch flag.
/// Writes nothing into the player and no movement decision reads it.
#[no_mangle]
pub extern "C" fn bn_player_penetration(world: *const BnWorld, out: *mut f32, cap: u32) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NAV);
    if world.is_null() || out.is_null() || cap < 10 {
        return 0;
    }
    let w = unsafe { &*world };
    let Some(p) = w.player.as_ref() else { return 0 };
    let feet = p.pos[2];
    let lo = feet + CAPSULE_RADIUS;
    let hi = feet + CAPSULE_HEIGHT - CAPSULE_RADIUS;
    let r = CAPSULE_RADIUS;
    let mut max_depth = 0.0f32;
    let mut nearest = f32::MAX;
    let mut best_n = [0.0f32; 3];
    let mut best_top = 0.0f32;
    let mut faces = 0usize;
    for k in 0..3 {
        let q = [p.pos[0], p.pos[1], lo + (hi - lo) * (k as f32 / 2.0)];
        p.any_tri_near(q, |t| {
            if t.n[2].abs() >= GROUND_COS {
                return false; // a floor or a ceiling
            }
            let top = t.v[0][2].max(t.v[1][2]).max(t.v[2][2]);
            // The live sweep has no height gate, so neither may the instrument
            // that measures it: a railing the body walked through is a leak
            // whether or not it stands under the step height. Only a face the
            // feet are already above is geometry the mover legitimately rode.
            if top <= feet {
                return false;
            }
            let c = closest_on_tri(q, t);
            let d = ((q[0] - c[0]).powi(2) + (q[1] - c[1]).powi(2) + (q[2] - c[2]).powi(2)).sqrt();
            if d < nearest {
                nearest = d;
            }
            if d < r {
                faces += 1;
            }
            let depth = r - d;
            if depth > max_depth {
                max_depth = depth;
                best_n = t.n;
                best_top = top;
            }
            false
        });
    }
    let mut o = [0.0f32; 10];
    o[0] = max_depth;
    o[1] = if nearest < f32::MAX { nearest } else { -1.0 };
    o[2..5].copy_from_slice(&best_n);
    o[5] = best_top;
    o[6] = faces as f32;
    o[7] = feet;
    // Diagnostics for the matrix driver: whether the body is a corpse and
    // whether a stock binding owns the axes this frame (both zero the input).
    o[8] = if p.dead { 1.0 } else { 0.0 };
    o[9] = if p.ui_input.is_some() { 1.0 } else { 0.0 };
    // SAFETY: the caller passes room for 10 floats.
    unsafe {
        for (i, v) in o.iter().enumerate() {
            *out.add(i) = *v;
        }
    }
    1
}

/// Drop the stock UI's parked movement latch (measurement driver only). With
/// no binding started the UI writes `[0,0,0]` every tick and that latch wins
/// over the raw axes, so a scripted matrix cell could never move. Returns 1
/// when a player exists. No movement rule reads this.
#[no_mangle]
pub extern "C" fn bn_player_ui_release(world: *mut BnWorld) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NAV);
    let Some(p) = player_mut(world) else { return 0 };
    p.ui_input = None;
    p.ui_walk = None;
    p.ui_jump = false;
    1
}

/// One WMO instance of the tile under a WoW point: `out` gets 8 f32
/// `[collision triangles, min x,y,z, max x,y,z]`, `name` the model path (UTF-8,
/// up to `name_cap` bytes). Returns 1 when instance `i` exists in that tile.
#[no_mangle]
pub extern "C" fn bn_player_collision_model(
    world: *const BnWorld,
    x: f32,
    y: f32,
    i: u32,
    out: *mut f32,
    name: *mut u8,
    name_cap: u32,
) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NAV);
    if world.is_null() || out.is_null() {
        return 0;
    }
    let w = unsafe { &*world };
    let Some(p) = w.player.as_ref() else { return 0 };
    let (tx, ty) = Player::tile_of(x, y);
    let Some(t) = p.tiles.get(&(tx, ty)) else {
        return 0;
    };
    let Some(inst) = t.wmos.get(i as usize) else {
        return 0;
    };
    let mut o = [0.0f32; 8];
    if let Some(mesh) = w.wmo_collision.get(&inst.model) {
        o[0] = (mesh.indices.len() / 3) as f32;
        if !mesh.positions.is_empty() {
            let (mut mn, mut mx) = ([f32::MAX; 3], [f32::MIN; 3]);
            for v in &mesh.positions {
                for k in 0..3 {
                    mn[k] = mn[k].min(v[k]);
                    mx[k] = mx[k].max(v[k]);
                }
            }
            o[1..4].copy_from_slice(&mn);
            o[4..7].copy_from_slice(&mx);
        }
    }
    // SAFETY: the caller passes room for 8 floats.
    unsafe {
        for (k, v) in o.iter().enumerate() {
            *out.add(k) = *v;
        }
        if !name.is_null() && name_cap > 0 {
            let bytes = inst.model.as_bytes();
            let n = bytes.len().min(name_cap as usize);
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), name, n);
        }
    }
    1
}

/// The ADT terrain height under (x, y) in WoW yards, `NaN` where no tile answers: the portal
/// cull's seed races this against the building floor (`0x6822a2`).
#[no_mangle]
pub extern "C" fn bn_terrain_wow_z(world: *const BnWorld, x: f32, y: f32) -> f32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NAV);
    if world.is_null() {
        return f32::NAN;
    }
    let w = unsafe { &*world };
    w.player
        .as_ref()
        .and_then(|p| p.terrain_z(x, y))
        .unwrap_or(f32::NAN)
}

/// The liquid a WoW-space point sits in, for the host's underwater atmosphere: the lowest
/// surface over its XY that the point is under (a water kind accepts +0.01 yd, magma and slime
/// strictly). Writes `out[0]` = surface Z and `out[1]` = depth below it, both in WoW yards, and
/// returns the kind: 1 water, 2 ocean, 3 magma, 4 slime, 0 dry (nothing written).
#[no_mangle]
pub extern "C" fn bn_liquid_at(
    world: *const BnWorld,
    x: f32,
    y: f32,
    z: f32,
    out: *mut f32,
) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NAV);
    if world.is_null() || out.is_null() {
        return 0;
    }
    let w = unsafe { &*world };
    let Some(p) = w.player.as_ref() else { return 0 };
    let Some((kind, surface)) = p.liquid_at(x, y, z) else {
        return 0;
    };
    // SAFETY: the caller passes room for two floats.
    unsafe {
        *out = surface;
        *out.add(1) = surface - z;
    }
    match kind {
        benilla_formats::LiquidKind::Still | benilla_formats::LiquidKind::Rapids => 1,
        benilla_formats::LiquidKind::Ocean => 2,
        benilla_formats::LiquidKind::Magma => 3,
        benilla_formats::LiquidKind::Slime => 4,
    }
}

/// The Z a body standing at (`x`, `y`) with its seat at `seat_z` ends at, in WoW yards, or `NaN`
/// where the cast finds no floor and the seat stands. This is the reference's idle ground cast
/// (`0x636dcd`-`0x636e45`) over this body's own surface set (ADT walking faces, WMO floors, doodad
/// hulls): the ray starts 1/36 above the seat and reaches 1/36 + 4 yd down, one-sided. A creature
/// behind a counter, on a dock or inside a building lands on that floor instead of the terrain
/// below it, and a unit on a floor the set is missing (an upper storey, a balcony) holds the
/// server's Z rather than falling to the ground under the building.
#[no_mangle]
pub extern "C" fn bn_ground_clamp_z(world: *const BnWorld, x: f32, y: f32, seat_z: f32) -> f32 {
    checked_ground_clamp(world, x, y, seat_z, 1.0 / 36.0)
}

/// Ask the collision fold to take the tile under (x, y) even though the body is
/// not standing in it. A net unit on the far side of a tile boundary otherwise
/// waits for the player to walk over there before its floor exists, so it hangs
/// on the wire Z until then. One tile is folded per tick, on a 1 ms slice.
#[no_mangle]
pub extern "C" fn bn_collision_focus(world: *mut BnWorld, x: f32, y: f32) -> u32 {
    if world.is_null() || !x.is_finite() || !y.is_finite() {
        return 0;
    }
    let w = unsafe { &mut *world };
    let Some(p) = w.player.as_mut() else {
        return 0;
    };
    let key = Player::tile_of(x, y);
    if !p.focus_tiles.contains(&key) {
        if p.focus_tiles.len() >= 8 {
            p.focus_tiles.remove(0);
        }
        p.focus_tiles.push(key);
    }
    p.focus_tiles.len() as u32
}

// Spawn takes the creature step-up once; idle casts retain the reference's 1/36 yd band.
#[no_mangle]
pub extern "C" fn bn_ground_clamp_spawn_z(
    world: *const BnWorld,
    x: f32,
    y: f32,
    seat_z: f32,
) -> f32 {
    checked_ground_clamp(world, x, y, seat_z, CREATURE_STEP_UP_HEIGHT)
}

/// The continuing-walk arm of `ground_clamp_creatures`: sweep from the feet
/// already displayed, keep the server's XZ, and take only the resolved floor Z.
#[no_mangle]
pub extern "C" fn bn_ground_step_z(
    world: *mut BnWorld,
    from_x: f32,
    from_y: f32,
    from_z: f32,
    to_x: f32,
    to_y: f32,
) -> f32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NAV);
    if world.is_null()
        || ![from_x, from_y, from_z, to_x, to_y]
            .into_iter()
            .all(f32::is_finite)
    {
        return f32::NAN;
    }
    let w = unsafe { &mut *world };
    w.player
        .as_mut()
        .filter(|p| !p.floors_folding(to_x, to_y))
        .and_then(|p| {
            p.mover
                .ground_step_z([from_x, from_y, from_z], [to_x, to_y])
        })
        .unwrap_or(f32::NAN)
}

fn checked_ground_clamp(world: *const BnWorld, x: f32, y: f32, seat_z: f32, up_band: f32) -> f32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NAV);
    if world.is_null() || !seat_z.is_finite() {
        return f32::NAN;
    }
    let w = unsafe { &*world };
    w.player
        .as_ref()
        .filter(|p| !p.floors_folding(x, y))
        .and_then(|p| p.ground(x, y, seat_z + up_band).map(|(z, _)| z))
        .filter(|&z| z >= seat_z - 4.0)
        .unwrap_or(f32::NAN)
}

/// `ground_clamp_creatures`' idle arm (benilla-app/src/net/motion/spline.rs): one cast from
/// `IDLE_UP_BAND` above the seat, reaching `IDLE_UP_BAND + GROUND_CLAMP_DOWN` down. The band is
/// also the airborne gate, so nothing further below the seat answers.
pub(crate) fn ground_clamp(p: &Player, x: f32, y: f32, seat_z: f32) -> Option<f32> {
    const IDLE_UP_BAND: f32 = 1.0 / 36.0;
    const GROUND_CLAMP_DOWN: f32 = 4.0;
    p.ground(x, y, seat_z + IDLE_UP_BAND)
        .map(|(z, _)| z)
        .filter(|&z| z >= seat_z - GROUND_CLAMP_DOWN)
}

/// The feet a creature is drawn at: [`ground_clamp`]'s answer, or its seat where the cast finds
/// nothing. `bn_ground_clamp_z` hands the host the same Z, so anything that must sit on the body's
/// floor - the selection ring at its feet - reads this rather than the wire's seat.
pub(crate) fn clamped_feet(p: &Player, pos: [f32; 3]) -> [f32; 3] {
    match ground_clamp(p, pos[0], pos[1], pos[2]) {
        Some(z) => [pos[0], pos[1], z],
        None => pos,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wmo_local_saturates_extreme_grid_inputs() {
        assert_eq!(
            TileCol::wmo_local(i32::MIN, i32::MIN, f32::MAX, f32::MAX),
            (i32::MIN, i32::MIN)
        );
        assert_eq!(
            TileCol::wmo_local(i32::MAX, i32::MAX, f32::MIN, f32::MIN),
            (i32::MAX, i32::MAX)
        );
    }

    /// A player with one vertical wall at x = -8800 spanning y -810..-790,
    /// 4 yd tall.
    fn player_with_wall() -> Player {
        let mut p = Player::new("Azeroth", -8800.0, -800.0);
        let (tx, ty) = Player::tile_of(p.pos[0], p.pos[1]);
        let mut col = TileCol::new();
        let wall = Tri::new(
            [-8800.0, -810.0, 0.0],
            [-8800.0, -790.0, 0.0],
            [-8800.0, -810.0, 4.0],
        );
        let (x0, y0, x1, y1) = TileCol::wmo_span(tx, ty, &wall);
        for ly in y0..=y1 {
            for lx in x0..=x1 {
                col.wmo_cells[(ly * WMO_GRID + lx) as usize].push(wall);
            }
        }
        p.tiles.insert((tx, ty), col);
        p
    }

    #[test]
    fn the_capsule_stops_at_a_wall() {
        let p = player_with_wall();
        assert!(
            p.wall_hit(-8799.7, -800.0, 0.0),
            "within the capsule radius"
        );
        assert!(!p.wall_hit(-8798.0, -800.0, 0.0), "clear of the wall");
        assert!(!p.wall_hit(-8799.7, -800.0, 5.0), "above the wall top");
    }

    #[test]
    fn floors_are_not_walls() {
        let mut p = Player::new("Azeroth", -8800.0, -800.0);
        let (tx, ty) = Player::tile_of(p.pos[0], p.pos[1]);
        let mut col = TileCol::new();
        let floor = Tri::new(
            [-8810.0, -810.0, 0.0],
            [-8790.0, -810.0, 0.0],
            [-8810.0, -790.0, 0.0],
        );
        let (x0, y0, x1, y1) = TileCol::wmo_span(tx, ty, &floor);
        for ly in y0..=y1 {
            for lx in x0..=x1 {
                col.wmo_cells[(ly * WMO_GRID + lx) as usize].push(floor);
            }
        }
        p.tiles.insert((tx, ty), col);
        assert!(!p.wall_hit(-8800.0, -800.0, 0.0), "a floor never blocks");
        assert_eq!(p.ground(-8800.0, -800.0, 100.0), Some((0.0, 1.0)));
    }

    #[test]
    fn a_floor_out_of_the_cast_s_band_holds_the_seat() {
        // The idle cast reaches 4 yd below the seat and no further: a unit on a surface the
        // collision set is missing holds the server's Z instead of falling to the ground.
        let mut p = Player::new("Azeroth", -8800.0, -800.0);
        let (tx, ty) = Player::tile_of(p.pos[0], p.pos[1]);
        let mut col = TileCol::new();
        let floor = Tri::new(
            [-8810.0, -810.0, 0.0],
            [-8790.0, -810.0, 0.0],
            [-8810.0, -790.0, 0.0],
        );
        let (x0, y0, x1, y1) = TileCol::wmo_span(tx, ty, &floor);
        for ly in y0..=y1 {
            for lx in x0..=x1 {
                col.wmo_cells[(ly * WMO_GRID + lx) as usize].push(floor);
            }
        }
        p.tiles.insert((tx, ty), col);
        assert_eq!(ground_clamp(&p, -8800.0, -800.0, 3.9), Some(0.0));
        assert_eq!(ground_clamp(&p, -8800.0, -800.0, 5.0), None);
    }

    /// benilla 的步进没有虚空护栏：脚下没有任何面就是一次自由落体，`fall_step`
    /// (`benilla-app/src/player/mover.rs:590`) 只推进竖直速度，`step` (:58) 从不把
    /// 身体搬回上一个落脚点。旧用例的"永不出图"是 ffi 自写求解的护栏语义
    /// （`void_time`/`last_ground` 恢复），随 `bn.CollisionSolver=1` 整段移除。
    #[test]
    fn a_hole_in_the_collision_data_is_a_fall_not_a_floor() {
        // benilla 的步进没有虚空护栏：脚下没有任何面就是自由落体。
        // 显式切到 solver=1（MoverSession），因为默认 solver=0 的自写求解
        // 有 `void_time`/`last_ground` 护栏会把身体搬回上一个落脚点。
        let prev = COLLISION_SOLVER.load(Ordering::Relaxed);
        COLLISION_SOLVER.store(true, Ordering::Relaxed);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut p = Player::new("Azeroth", -8800.0, -800.0);
            p.pos[2] = 10.0;
            p.last_ground = [p.pos[0], p.pos[1], 10.0];
            p.grounded = true;
            p.tiles
                .insert(Player::tile_of(p.pos[0], p.pos[1]), TileCol::new());
            for _ in 0..400 {
                p.tick(0.1);
            }
            assert!(!p.grounded, "a hole is not a floor");
            assert!(
                p.pos[2] < -100.0,
                "the body falls through it, as benilla: {}",
                p.pos[2]
            );
        }));
        COLLISION_SOLVER.store(prev, Ordering::Relaxed);
        result.unwrap();
    }

    /// benilla 的探针是单向的，也没有"头顶以上的面算墙"这条规则：地表在头顶之上
    /// 时胶囊整段在面下方，`cast_mover` 的 one-sided 过滤
    /// (`benilla-world/src/collision.rs:23-57`) 把背面丢弃，身体照样在水下走。
    /// 旧用例要求"挡住 + 抬回地表"来自 ffi 自写求解的 `lowest_floor_above` 护栏，
    /// 随 `bn.CollisionSolver=1` 移除；`MoverSession` 没有这个恢复动作
    /// (`benilla-app/src/player/mover.rs:58`)。
    #[test]
    fn a_body_under_the_terrain_walks_under_the_surface() {
        let mut p = Player::new("Azeroth", -8800.0, -800.0);
        let (tx, ty) = Player::tile_of(p.pos[0], p.pos[1]);
        let (cx, cy) = world_to_chunk(p.pos[0], p.pos[1]);
        let b = ((cy % 16) * 16 + (cx % 16)) as usize;
        let mut col = TileCol::new();
        col.buckets[b].push(Tri::new(
            [-8820.0, -820.0, 0.0],
            [-8780.0, -820.0, 0.0],
            [-8780.0, -780.0, 0.0],
        ));
        col.buckets[b].push(Tri::new(
            [-8820.0, -820.0, 0.0],
            [-8780.0, -780.0, 0.0],
            [-8820.0, -780.0, 0.0],
        ));
        // 身体要有一块自己的地板才走得动：benilla 空中没有自由横向输入
        // (`benilla-app/src/player/mover.rs:173-178,202-211`)。地表（z=0）在头顶之上，
        // 只用来验证它既不是墙也不是地板。
        col.buckets[b].push(Tri::new(
            [-8820.0, -820.0, -2.5],
            [-8780.0, -820.0, -2.5],
            [-8780.0, -780.0, -2.5],
        ));
        col.buckets[b].push(Tri::new(
            [-8820.0, -820.0, -2.5],
            [-8780.0, -780.0, -2.5],
            [-8820.0, -780.0, -2.5],
        ));
        p.tiles.insert((tx, ty), col);
        p.pos[2] = -2.5; // more than a step under the surface
        p.grounded = true;
        p.last_ground = p.pos;
        p.yaw = 0.0;
        p.model_yaw = 0.0;
        p.input.forward = 1.0;
        for _ in 0..30 {
            p.tick(1.0 / 60.0);
        }
        assert!(
            p.pos[0] > -8799.5,
            "the surface over the head is no wall: {}",
            p.pos[0]
        );
        assert!(
            p.pos[2] < -1.0,
            "the body is never lifted onto the surface: {}",
            p.pos[2]
        );
        assert!(p.grounded, "standing on its own floor below the surface");
    }

    #[test]
    fn the_mount_is_the_servers_and_the_preview_reports_no_display() {
        // `UNIT_FIELD_MOUNTDISPLAYID` picks the creature the host draws; the
        // M-key preview has no server row behind it and reports 0 so the host
        // can fall back to its stock horse.
        let mut p = Player::new("Azeroth", -8800.0, -800.0);
        p.mount_preview = true;
        p.mounted = true;
        let s = p.state();
        assert_eq!(s.mounted, 1);
        assert_eq!(s.mount_display, 0);
        p.mount_preview = false;
        p.server_mount = 14374;
        let s = p.state();
        assert_eq!(s.mounted, 1);
        assert_eq!(s.mount_display, 14374);
        assert_eq!(s.mount_anim, 0, "a standing mount keeps its stand clip");
        p.vel = [0.0, 11.2, 0.0];
        assert_eq!(p.state().mount_anim, 5, "a moving mount runs");
        p.vel = [0.0, 2.5, 0.0];
        assert_eq!(p.state().mount_anim, 4, "a walk-paced mount walks");
    }

    #[test]
    fn a_pure_strafe_twists_the_spine_half_and_the_head_the_rest() {
        use std::f32::consts::{FRAC_PI_2, FRAC_PI_4};
        let (spine, head) = twist_shares(-FRAC_PI_2);
        assert!((spine + FRAC_PI_4).abs() < 1.0e-6, "half the gap: {spine}");
        assert!((head + FRAC_PI_4).abs() < 1.0e-6, "the rest: {head}");
        assert!(
            (spine + head + FRAC_PI_2).abs() < 1.0e-6,
            "the head lands on the aim"
        );
    }

    #[test]
    fn a_diagonal_gap_is_split_evenly_and_a_wide_one_is_capped() {
        use std::f32::consts::{FRAC_PI_2, FRAC_PI_4};
        let (spine, head) = twist_shares(FRAC_PI_4);
        assert!((spine - FRAC_PI_4 * 0.5).abs() < 1.0e-6);
        assert!((head - FRAC_PI_4 * 0.5).abs() < 1.0e-6);
        // A gap past a pure strafe caps each channel at 45°, so the head stops
        // short of the aim.
        let (spine, head) = twist_shares(FRAC_PI_2 + 0.3);
        assert!((spine - FRAC_PI_4).abs() < 1.0e-6);
        assert!((head - FRAC_PI_4).abs() < 1.0e-6);
    }

    #[test]
    fn a_mounted_rider_keeps_only_the_head_share() {
        use std::f32::consts::{FRAC_PI_2, FRAC_PI_4};
        let (spine, head) = armed_twist_shares(FRAC_PI_2, true);
        assert_eq!(spine, 0.0, "SpineLow disarms under a mount");
        assert!((head - FRAC_PI_4).abs() < 1.0e-6, "the head still turns");
        let (spine, head) = armed_twist_shares(FRAC_PI_2, false);
        assert!((spine - FRAC_PI_4).abs() < 1.0e-6);
        assert!((head - FRAC_PI_4).abs() < 1.0e-6);
    }

    #[test]
    fn a_room_whose_floor_set_is_still_folding_holds_the_body() {
        // Walking into an interior before the tile's WMO fold finishes: the
        // room's floor is not in the set yet and the terrain under it is holed,
        // so the body holds its seat instead of dropping out of the room.
        let mut p = Player::new("Azeroth", -8800.0, -800.0);
        p.pos[2] = 63.8;
        p.last_ground = p.pos;
        p.grounded = true;
        let mut col = TileCol::new();
        col.wmos.push(benilla_formats::WmoInstance {
            model: "world\\wmo\\test\\room.wmo".to_string(),
            position: [-8800.0, -800.0, 56.5],
            rotation: [0.0; 3],
            unique_id: 1,
            doodad_set: 0,
            name_set: 0,
        });
        p.tiles.insert(Player::tile_of(p.pos[0], p.pos[1]), col);
        // 折叠门有界（`WMO_GATE_MAX_S = 6.0`），但那是参考那份的**停顿**预算：账在动的每一帧
        // 都重新计时（`collision_folding_here` 的 `progressed`），只有整段预算里什么都没动才
        // 放行。一个永不落地的折叠不许永久冻住身体（`player.rs:2721-2725` 的文档），但一次
        // 还在装载的暴风城不许在半途把身体交给路面底下的 ADT。这 15 帧 (1.5 s) 里账没动。
        for _ in 0..15 {
            p.tick(0.1);
            assert!(
                (p.pos[2] - 63.8).abs() < 1.0e-3,
                "held the seat at {}",
                p.pos[2]
            );
        }
        assert!(p.grounded, "still standing");
    }

    #[test]
    fn a_login_inside_a_room_holds_the_server_z_until_the_floor_set_bakes() {
        // `set_server_pose` leaves the body airborne, and a fresh tile's WMO
        // fold has not run: the room's floor is absent and the terrain under it
        // is holed. The body holds the server's Z, then settles on the floor
        // once the set bakes.
        let mut p = Player::new("Azeroth", -8800.0, -800.0);
        p.set_server_pose([-8800.0, -800.0, 63.8], 0.0);
        let (tx, ty) = Player::tile_of(p.pos[0], p.pos[1]);
        let mut col = TileCol::new();
        col.wmos.push(benilla_formats::WmoInstance {
            model: "world\\wmo\\test\\room.wmo".to_string(),
            position: [-8800.0, -800.0, 56.5],
            rotation: [0.0; 3],
            unique_id: 1,
            doodad_set: 0,
            name_set: 0,
        });
        p.tiles.insert((tx, ty), col);
        // The gate is bounded (`WMO_GATE_MAX_S`): an unbounded one froze the
        // mover forever on a tile whose fold never finished. Stay inside it.
        for _ in 0..18 {
            p.tick(0.1);
            assert!(
                (p.pos[2] - 63.8).abs() < 1.0e-3,
                "held the server Z at {}",
                p.pos[2]
            );
        }
        // The fold reaches the floor: the set is no longer owed, and the body
        // settles onto the room's floor.
        let floor = Tri::new(
            [-8810.0, -810.0, 63.8],
            [-8790.0, -810.0, 63.8],
            [-8810.0, -790.0, 63.8],
        );
        let col = p.tiles.get_mut(&(tx, ty)).unwrap();
        col.wmo_inst = col.wmos.len();
        let (x0, y0, x1, y1) = TileCol::wmo_span(tx, ty, &floor);
        for ly in y0..=y1 {
            for lx in x0..=x1 {
                col.wmo_cells[(ly * WMO_GRID + lx) as usize].push(floor);
            }
        }
        p.tick(0.1);
        assert!(p.grounded, "settled on the floor");
        assert!((p.pos[2] - 63.8).abs() < 1.0e-3, "feet on it: {}", p.pos[2]);
    }

    #[test]
    fn a_terminal_velocity_fall_lands_instead_of_tunnelling() {
        // A hitched frame (dt clamped to 0.1) at terminal velocity drops 6 yd:
        // probing only `pos.z + STEP_UP_HEIGHT` misses the floor once the feet
        // pass it by more than that, and the body leaves the map.
        let mut p = Player::new("Azeroth", -8800.0, -800.0);
        let (tx, ty) = Player::tile_of(p.pos[0], p.pos[1]);
        let mut col = TileCol::new();
        let a = Tri::new(
            [-8820.0, -820.0, 0.0],
            [-8780.0, -820.0, 0.0],
            [-8820.0, -780.0, 0.0],
        );
        let b = Tri::new(
            [-8780.0, -820.0, 0.0],
            [-8780.0, -780.0, 0.0],
            [-8820.0, -780.0, 0.0],
        );
        for t in [a, b] {
            let (x0, y0, x1, y1) = TileCol::wmo_span(tx, ty, &t);
            for ly in y0..=y1 {
                for lx in x0..=x1 {
                    col.wmo_cells[(ly * WMO_GRID + lx) as usize].push(t);
                }
            }
        }
        p.tiles.insert((tx, ty), col);
        p.pos[2] = 500.0;
        p.vel[2] = -TERMINAL_VELOCITY;
        p.grounded = false;
        for _ in 0..120 {
            p.tick(0.1);
        }
        assert!(p.grounded, "landed, not still falling at {}", p.pos[2]);
        // benilla 的落点带 SKIN 间隙（`benilla-app/src/player/state.rs:115` `SKIN_WIDTH = 0.02`）：
        // `mover.rs:420` 的 cast 传 skin，`mover.rs:523-555` 的 step-down snap 用同一次带 skin 的
        // cast 取 distance，所以静止脚底停在 `+0.015859127` 而不是 0。旧求解"贴面即 0"的 1e-3
        // 是它自己的语义，不是 benilla 的。
        assert!(p.pos[2].abs() < 0.03, "feet on the floor: {}", p.pos[2]);
    }

    #[test]
    fn the_boom_snaps_in_at_a_wall_and_eases_back_out() {
        // Facing +X with the wall 3 yd west of the feet, the default 15 yd boom
        // would put the eye behind the wall: it must stop just short of it, and
        // never shrink to zero (that would put the eye inside the body).
        let mut p = player_with_wall();
        p.pos = [-8797.0, -800.0, 0.0];
        p.tick(0.1);
        assert!(
            (p.cam_live - 2.7).abs() < 0.2,
            "the boom stops one probe radius short of the wall: {}",
            p.cam_live
        );
        assert!(p.cam_live > 0.0, "never past the wall");
        // Turn the orbit away from the wall: the boom eases out at 8.33 yd/s,
        // not in one frame.
        p.cam_yaw = std::f32::consts::FRAC_PI_2;
        p.tick(0.1);
        assert!(p.cam_live > 2.6, "released from the wall");
        assert!(p.cam_live < CAM_DIST_DEFAULT, "eased, not snapped");
    }

    #[test]
    fn a_wall_against_the_head_cuts_the_boom_but_never_past_the_wall() {
        // Walking into the wall leaves the body's centre about a capsule radius
        // from it, inside the camera probe's own sphere: the roomy boom stops
        // short of zero and the eye would sit behind the surface. The PVS seed
        // is the camera, so an eye inside the wall seeds nothing and the flood
        // culls the room the player is standing in - the blanked view and the
        // flicker as the orbit crosses the plane. The boom must fall to the
        // floor and stay on the player's side.
        let mut p = player_with_wall();
        p.pos = [-8799.7, -800.0, 0.0];
        p.tick(0.1);
        assert!(
            p.cam_live.abs() < 1.0e-6,
            "a probe already on the wall parks the eye on the head: {}",
            p.cam_live
        );
        let (eye, _) = p.camera();
        assert!(
            eye[0] > -8800.0,
            "the eye stays on the player's side of the wall: {}",
            eye[0]
        );
    }

    /// A head already inside a camera-set face (a WMO `DETAIL` panel the walk
    /// capsule skips) used to be a hit at `0` from `sphere_hit`, so `want` was
    /// 0 every frame, `cam_live` snapped to 0 and the eye parked on the head -
    /// inside the model's head - for as long as the player stood there. The
    /// reference's cast ignores origin penetration while the motion frees the
    /// ball (`avian3d` `move_and_slide.rs:798-800`), so the arm must keep going.
    #[test]
    fn a_head_inside_a_camera_face_still_casts_the_boom_out() {
        let head = [0.0f32, 0.0, CAPSULE_HEIGHT - CAPSULE_RADIUS];
        let len = CAM_DIST_DEFAULT + 10.0;
        // A thin DETAIL panel 0.1 yd *behind* the head, tall enough that the
        // 0.3-yd probe overlaps it at the origin; the boom runs away from it,
        // which is the frame that used to stay pinned to the head.
        let panel = Tri::new([-0.1, -2.0, 0.0], [-0.1, 2.0, 0.0], [-0.1, -2.0, 4.0]);
        let dir = [1.0, 0.0, 0.0];
        let before = 0.0f32; // the old `f(0) <= 0 { Some(0.0) }` branch
        let after = sphere_hit(head, dir, &panel, CAM_PROBE_RADIUS, len).unwrap_or(len);
        println!(
            "camera self-lock: boom={len:.3} want_before={before:.3} frac_before={:.3} \
             want_after={after:.3} frac_after={:.3}",
            before / len,
            after / len
        );
        assert!(
            (after - len).abs() < 1.0e-3,
            "the cast leaves the face and reaches the seat: {after}"
        );
    }

    /// The same origin overlap with the whole arm staying inside the
    /// penetration is a real `open = 0` (the reference stops immediately when
    /// the sweep never frees the shape), so the fix must not push the eye
    /// through geometry.
    #[test]
    fn an_arm_that_never_leaves_the_penetration_still_stops_on_the_head() {
        let head = [0.0f32, 0.0, CAPSULE_HEIGHT - CAPSULE_RADIUS];
        let len = CAM_DIST_DEFAULT + 10.0;
        let z = head[2] - 0.1;
        let slab = [
            Tri::new([-100.0, -100.0, z], [100.0, -100.0, z], [100.0, 100.0, z]),
            Tri::new([-100.0, -100.0, z], [100.0, 100.0, z], [-100.0, 100.0, z]),
        ];
        let dir = [1.0, 0.0, 0.0];
        let mut want = len;
        for t in &slab {
            if let Some(s) = sphere_hit(head, dir, t, CAM_PROBE_RADIUS, len) {
                want = want.min(s);
            }
        }
        println!(
            "camera head-on: boom={len:.3} want={want:.3} frac={:.3}",
            want / len
        );
        assert_eq!(
            want, 0.0,
            "the arm never leaves the slab, eye stays on the head"
        );
    }

    /// World x of the profiles' own x = 0; every profile is authored around it.
    const PROFILE_X0: f32 = -8800.0;

    /// A `(x, z)` profile extruded across y, the shape benilla-app's mover tests
    /// build their kerbs from: each segment is a quad in the tile's WMO grid, so
    /// `ground` and `wall_hit` see the same triangles the reference walks.
    fn terrain_profile(profile: &[(f32, f32)]) -> TileCol {
        let (tx, ty) = Player::tile_of(PROFILE_X0, -800.0);
        let mut col = TileCol::new();
        let mut add = |t: Tri| {
            let (x0, y0, x1, y1) = TileCol::wmo_span(tx, ty, &t);
            for ly in y0..=y1 {
                for lx in x0..=x1 {
                    col.wmo_cells[(ly * WMO_GRID + lx) as usize].push(t);
                }
            }
        };
        for w in profile.windows(2) {
            let ((x0, z0), (x1, z1)) = (w[0], w[1]);
            let (x0, x1) = (x0 + PROFILE_X0, x1 + PROFILE_X0);
            add(Tri::new(
                [x0, -900.0, z0],
                [x1, -900.0, z1],
                [x0, -700.0, z0],
            ));
            add(Tri::new(
                [x1, -900.0, z1],
                [x1, -700.0, z1],
                [x0, -700.0, z0],
            ));
        }
        col
    }

    /// A body on a flat synthetic floor, standing at the profile's origin.
    fn player_on_flat() -> Player {
        let mut p = Player::new("Azeroth", PROFILE_X0, -800.0);
        let flat = [(-2.0f32, 0.0f32), (60.0, 0.0)];
        p.tiles
            .insert(Player::tile_of(p.pos[0], p.pos[1]), terrain_profile(&flat));
        p.pos[2] = p.ground(p.pos[0], -800.0, f32::MAX).map_or(0.0, |(z, _)| z);
        p.grounded = true;
        p.last_ground = p.pos;
        p
    }

    /// `player::arc` + `creature_anim::select::current_special`: a jump stays in
    /// the Jump bracket for its whole arc, because a flat jump never drops
    /// `FALL_FAR_DROP` below its takeoff and so never arms the Fall loop at all.
    /// The arc is shorter than JumpStart's own clip (825 ms of 833), so the launch
    /// pose plays through and the hang (38) only shows on a longer arc; touchdown
    /// standing still takes JumpEnd (39), then the gait.
    #[test]
    fn a_flat_jump_plays_the_jump_bracket_not_the_fall_loop() {
        let mut p = player_on_flat();
        let z0 = p.pos[2];
        let dt = 1.0 / 60.0;
        p.input.jump = true;
        p.tick(dt);
        p.input.jump = false;
        assert_eq!(p.anim(), 37, "JumpStart at the launch");
        let mut ids: Vec<u32> = vec![p.anim()];
        let mut apex = 0.0f32;
        let mut frames = 1;
        while p.airborne && frames < 200 {
            p.tick(dt);
            frames += 1;
            apex = apex.max(p.pos[2] - z0);
            if p.airborne {
                ids.push(p.anim());
            }
        }
        let air_s = frames as f32 * dt;
        assert!(
            ids.iter().all(|a| *a == 37 || *a == 38),
            "a jump's own arc never takes the Fall loop: {ids:?}"
        );
        assert!(
            ids.iter().all(|a| *a == 37),
            "the arc is shorter than JumpStart's clip, so the hang (38) waits for \
             a longer one: {ids:?}"
        );
        assert!(
            (apex - JUMP_SPEED * JUMP_SPEED / (2.0 * GRAVITY)).abs() < 0.1,
            "apex {apex:.3} yd over 0.825 s, not {air_s:.3} s"
        );
        assert!(
            (air_s - 2.0 * JUMP_SPEED / GRAVITY).abs() < 0.1,
            "airtime {air_s:.3} s"
        );
        assert_eq!(p.anim(), 39, "JumpEnd on touchdown");
        p.land_id = 0;
        assert_eq!(p.anim(), 0, "and then the gait, standing still");
    }

    /// The transplant (`creature_anim::driver::transplant_up`, `0x5fe919`): a
    /// locomotion request mid-swing moves the clip onto the torso at its id,
    /// rate and elapsed position with no cross-fade, so the swing finishes
    /// there instead of restarting from its first frame.
    #[test]
    fn a_swing_moved_to_the_torso_resumes_where_it_played() {
        let mut p = player_on_flat();
        let dt = 0.1;
        p.attack_left = SWING_WINDOW;
        for _ in 0..3 {
            p.tick(dt);
        }
        assert_eq!(
            p.anim(),
            crate::net::self_swing_anim(),
            "the free-legged body plays the swing whole"
        );
        assert_eq!(p.overlay().0, 0, "and needs no torso layer");
        // The legs take a walk request mid-swing: the clip moves to the torso.
        p.input.forward = 1.0;
        p.tick(dt);
        let (id, weight, elapsed) = p.overlay();
        assert_eq!(
            id,
            crate::net::self_swing_anim(),
            "the swing rides the torso"
        );
        assert!(weight > 0.0, "and is armed: {weight}");
        let spent = SWING_WINDOW - p.attack_left;
        assert!(spent > 0.3, "the swing had played before the walk: {spent}");
        assert!(
            (elapsed - spent).abs() < 1.0e-4,
            "resumed where it played ({elapsed} vs {spent}), not from the top"
        );
        assert_eq!(
            p.state().overlay_anim_ms,
            (spent * 1000.0) as u32,
            "the host reads the same position in ms"
        );
    }

    /// A step-off is not a jump: no bracket, so the gait keeps playing, and Fall
    /// (40) only after `FALL_FAR_TIME` airborne (`0x5fd8e8`, `[0x633240]`).
    #[test]
    fn a_step_off_keeps_its_gait_until_the_fall_is_far() {
        let mut p = player_on_flat();
        // A ledge at the profile's origin with an 8 yd drop behind it.
        let cliff = [(-2.0f32, 0.0f32), (0.0, 0.0), (0.002, -8.0), (60.0, -8.0)];
        p.tiles
            .insert(Player::tile_of(p.pos[0], p.pos[1]), terrain_profile(&cliff));
        p.pos[2] = 0.0;
        p.grounded = true;
        p.last_ground = p.pos;
        p.input.forward = 1.0;
        p.yaw = 0.0;
        p.model_yaw = 0.0;
        let dt = 1.0 / 60.0;
        let mut air = 0;
        let mut at_the_edge = 0;
        let mut after_the_latch = 0;
        for _ in 0..200 {
            p.tick(dt);
            if p.grounded {
                continue;
            }
            air += 1;
            if air == 1 {
                at_the_edge = p.anim();
            }
            if p.airborne_s > FALL_FAR_TIME + 0.02 {
                after_the_latch = p.anim();
                break;
            }
        }
        assert!(air > 30, "the drop is long enough to pass the latch");
        assert_eq!(at_the_edge, 5, "a step-off at a run keeps the Run clip");
        assert_eq!(after_the_latch, 40, "the far fall takes the Fall loop");
    }

    /// Walk `frames` frames along the profile, reporting (feet z, x, grounded).
    fn walk_profile(
        profile: &[(f32, f32)],
        start_x: f32,
        yaw: f32,
        frames: usize,
    ) -> Vec<(f32, f32, bool)> {
        let start_x = PROFILE_X0 + start_x;
        let mut p = Player::new("Azeroth", start_x, -800.0);
        p.tiles.insert(
            Player::tile_of(p.pos[0], p.pos[1]),
            terrain_profile(profile),
        );
        p.pos[2] = p.ground(start_x, -800.0, f32::MAX).map_or(0.0, |(z, _)| z);
        p.grounded = true;
        p.last_ground = p.pos;
        p.yaw = yaw;
        p.model_yaw = yaw;
        p.input.forward = 1.0;
        let mut out = Vec::new();
        for _ in 0..frames {
            p.tick(1.0 / 60.0);
            out.push((p.pos[2], p.pos[0], p.grounded));
        }
        out
    }

    /// A Stormwind Trade District kerb: a 0.28 yd sidewalk behind a ~61° bevel
    /// (benilla-app's `world_with_kerb`).
    const KERB: [(f32, f32); 4] = [(-2.0, 0.0), (0.29, 0.0), (0.446, 0.28), (3.0, 0.28)];
    /// Booty Bay's 0.40 yd vertical riser onto a ~22° ramp (benilla-app's
    /// `world_with_vertical_step`).
    const RISER: [(f32, f32); 4] = [(-2.0, 0.0), (0.30, 0.0), (0.302, 0.40), (3.0, 1.48)];
    /// A Stormwind step: a 0.91 yd top behind a 66° bevel (benilla-app's
    /// `a_tall_step_behind_an_unwalkable_face_is_climbed`).
    const TALL_STEP: [(f32, f32); 4] = [(-2.0, -0.02), (0.28, -0.02), (0.694, 0.91), (3.0, 0.91)];
    /// A 66° face walked off at a run (benilla-app's steep-face descent).
    const STEEP_DROP: [(f32, f32); 4] = [(-2.0, 0.0), (0.60, 0.0), (1.0, -0.91), (3.0, -0.91)];

    #[test]
    fn a_kerb_bevel_is_climbed_not_blocked() {
        let frames = walk_profile(&KERB, -1.6, 0.0, 24);
        println!("kerb up: {frames:?}");
        assert!(
            frames.iter().any(|f| f.0 > 0.27 && f.1 > PROFILE_X0 + 0.5),
            "the body must reach the sidewalk past the bevel: {frames:?}"
        );
    }

    #[test]
    fn stepping_off_a_kerb_follows_the_surface_down() {
        let frames = walk_profile(&KERB, 1.6, std::f32::consts::PI, 45);
        println!("kerb down: {frames:?}");
        assert!(
            frames.last().unwrap().0 < 0.05,
            "the walk-off must reach the street: {frames:?}"
        );
    }

    #[test]
    fn a_vertical_step_is_climbed_not_stalled() {
        let frames = walk_profile(&RISER, -1.6, 0.0, 45);
        println!("riser up: {frames:?}");
        assert!(
            frames.last().unwrap().0 > 0.40,
            "the body must finish on the step: {frames:?}"
        );
    }

    #[test]
    fn a_tall_step_behind_a_steep_face_is_climbed() {
        let frames = walk_profile(&TALL_STEP, -1.6, 0.0, 24);
        println!("tall step up: {frames:?}");
        assert!(
            frames.iter().any(|f| f.0 > 0.88 && f.1 > PROFILE_X0 + 0.7),
            "the body must reach the 0.91 yd top: {frames:?}"
        );
    }

    #[test]
    fn a_steep_face_is_walked_off_not_held() {
        let frames = walk_profile(&STEEP_DROP, -0.8, 0.0, 40);
        println!("steep drop: {frames:?}");
        assert!(
            frames.last().unwrap().0 < -0.85,
            "the walk-off must descend the face: {frames:?}"
        );
    }

    /// A 0.9 yd ledge on a bevel so steep it is a drop, not a slope.
    const LEDGE: [(f32, f32); 4] = [(-2.0, 0.9), (0.0, 0.9), (0.05, 0.0), (3.0, 0.0)];

    /// Walking off a ledge must not snap the feet the whole way down in one
    /// frame - the capsule then wedges in the face and the body never moves
    /// again. The reference follows the surface one cone's worth a frame
    /// (`0x6367b0`), so the walk continues, and the same face is climbable
    /// back: the "up but cannot get down" report.
    #[test]
    fn a_ledge_is_walked_off_and_climbed_back() {
        let start_x = PROFILE_X0 - 1.0;
        let mut p = Player::new("Azeroth", start_x, -800.0);
        p.tiles
            .insert(Player::tile_of(start_x, -800.0), terrain_profile(&LEDGE));
        p.pos[2] = 0.9;
        p.grounded = true;
        p.last_ground = p.pos;
        p.yaw = 0.0;
        p.model_yaw = 0.0;
        p.input.forward = 1.0;
        for _ in 0..30 {
            p.tick(1.0 / 60.0);
        }
        println!("ledge off: {:?} grounded={}", p.pos, p.grounded);
        assert!(
            p.pos[0] > PROFILE_X0 + 1.0,
            "the walk must continue past the edge: {:?}",
            p.pos
        );
        assert!(p.pos[2] < 0.05, "and reach the lower ground: {:?}", p.pos);
        p.yaw = std::f32::consts::PI;
        p.model_yaw = p.yaw;
        for _ in 0..30 {
            p.tick(1.0 / 60.0);
        }
        println!("ledge back: {:?} grounded={}", p.pos, p.grounded);
        assert!(
            p.pos[2] > 0.85,
            "the same face must be climbable back: {:?}",
            p.pos
        );
    }

    #[test]
    fn a_doodad_hull_is_a_wall_and_its_cap_is_a_floor() {
        let mut p = Player::new("Azeroth", -8800.0, -800.0);
        let (tx, ty) = Player::tile_of(p.pos[0], p.pos[1]);
        let (cx, cy) = (p.pos[0] + 2.0, p.pos[1]);
        let mut tile = TileCol::new();
        let ci = TileCol::wmo_cell(tx, ty, cx, cy).unwrap();
        // A trunk's hull quad, standing on the ground: the vertical faces of a
        // placed `bounding_triangles` mesh land in the doodad grid exactly so.
        let wall = |y0: f32, y1: f32, z0: f32, z1: f32| {
            [
                Tri::new([cx, y0, z0], [cx, y1, z0], [cx, y1, z1]),
                Tri::new([cx, y0, z0], [cx, y1, z1], [cx, y0, z1]),
            ]
        };
        tile.doodad_cells[ci].extend(wall(cy - 1.0, cy + 1.0, 0.0, 3.0));
        p.tiles.insert((tx, ty), tile);
        assert!(p.wall_hit(cx, cy, 0.0), "the trunk face stops the capsule");
        assert!(!p.wall_hit(cx + 2.0, cy, 0.0), "clear of it");
        assert!(!p.wall_hit(cx, cy + 4.0, 0.0), "past its end");

        // A stump cap half a yard up is a step the mover certifies, not a
        // wall: the reference walks a short way onto a trunk's hull.
        let (sx, sy) = (cx + 6.0, cy);
        let si = TileCol::wmo_cell(tx, ty, sx, sy).unwrap();
        let tile = p.tiles.get_mut(&(tx, ty)).unwrap();
        tile.doodad_cells[si].push(Tri::new(
            [sx - 0.5, sy - 0.5, 0.5],
            [sx + 0.5, sy - 0.5, 0.5],
            [sx + 0.5, sy + 0.5, 0.5],
        ));
        tile.doodad_cells[si].push(Tri::new(
            [sx - 0.5, sy - 0.5, 0.5],
            [sx + 0.5, sy + 0.5, 0.5],
            [sx - 0.5, sy + 0.5, 0.5],
        ));
        let (z, nz) = p.ground(sx, sy, 5.0).expect("the cap answers as a floor");
        assert!(
            (z - 0.5).abs() < 1.0e-5 && nz >= GROUND_COS,
            "caps are floors"
        );
        assert!(
            !p.wall_hit(sx, sy, 0.0),
            "a half-yard cap is climbed, not blocked"
        );
    }

    #[test]
    fn right_drag_turns_the_aim_and_the_body_lags() {
        let mut p = player_on_flat();
        p.look(100.0, 0.0, true);
        let turn = 100.0 * look_rates().0;
        assert!(
            (p.cam_yaw - turn).abs() < 1.0e-5,
            "cam_yaw follows the drag"
        );
        assert!(
            (p.yaw + turn).abs() < 1.0e-5,
            "the aim is the mirror of cam_yaw"
        );
        assert!(
            p.model_yaw.abs() < 1.0e-6,
            "the look does not turn the body"
        );
        // Under the 90° ceiling a steering frame leaves the body planted.
        p.tick(1.0 / 60.0);
        assert!(
            p.model_yaw.abs() < 1.0e-6,
            "the body holds while the aim is steered"
        );
        assert_eq!(p.anim(), 0, "and does not shuffle below the ceiling");
        // The Smart follow sees the camera already behind, so it does not move.
        let target = wrap_pi(-p.yaw);
        assert!(wrap_pi(target - p.cam_yaw).abs() < 1.0e-5);
    }

    #[test]
    fn left_drag_only_orbits() {
        let mut p = Player::new("Azeroth", -8800.0, -800.0);
        p.look(100.0, 0.0, false);
        assert!(p.yaw.abs() < 1.0e-6, "the aim stays put");
        assert!(p.model_yaw.abs() < 1.0e-6);
        assert!((p.cam_yaw - 100.0 * look_rates().0).abs() < 1.0e-5);
    }

    #[test]
    fn a_seated_drag_orbits_the_camera_alone() {
        // `0x5145e0`: the mouse hands the facing to the body only when the body stands.
        let mut p = Player::new("Azeroth", -8800.0, -800.0);
        p.server_stand = 1;
        p.look(100.0, 0.0, true);
        assert!(p.yaw.abs() < 1.0e-6, "a seated body keeps its facing");
        assert!(p.model_yaw.abs() < 1.0e-6);
        assert!(
            (p.cam_yaw - 100.0 * look_rates().0).abs() < 1.0e-5,
            "the camera still orbits"
        );
        assert!(!p.pose_stand_snap, "an orbit does not owe a hand-back");
    }

    #[test]
    fn standing_hands_the_orbit_back_as_a_snap() {
        // `0x5103e0`: the seated orbit is committed whole at the next motion sample, not replayed
        // as the deltas the body was not allowed to take.
        let mut p = Player::new("Azeroth", -8800.0, -800.0);
        p.server_stand = 1;
        p.pose_prev = 1;
        // 400 px is a quarter turn at the reference's 0.225 deg/px yaw rate.
        p.look(400.0, 0.0, true);
        let cam = p.cam_yaw;
        p.server_stand = 0;
        p.bracket_posture(0.1);
        assert!(
            p.pose_stand_snap,
            "the body left a posture under the camera"
        );
        p.look(0.0, 0.0, true);
        assert!(
            (p.yaw - wrap_pi(-cam)).abs() < 1.0e-5,
            "the aim takes the camera's facing"
        );
        assert!((p.cam_yaw - cam).abs() < 1.0e-5, "the camera does not jump");
        p.look(0.0, 0.0, true);
        assert!(
            (p.yaw - wrap_pi(-cam)).abs() < 1.0e-5,
            "the hand-back is one sample"
        );
    }

    #[test]
    fn sitting_brackets_its_loop_by_the_get_down_clip() {
        // benilla-app's `Mode::Entering`: the one-shot holds until the model's own clip ends.
        let mut p = Player::new("Azeroth", -8800.0, -800.0);
        p.pose_clips[Player::pose_clip_slot(1).unwrap()] = 1.0;
        p.stand_pending = Some(1);
        p.bracket_posture(0.5);
        assert_eq!(p.pose_anim, u32::from(benilla_app::posture_enter_anim(1)));
        assert_eq!(p.anim(), 96, "SitDown plays over the seat");
        p.bracket_posture(0.5);
        assert_eq!(p.pose_anim, 0, "the authored clip has run out");
        assert_eq!(p.anim(), u32::from(benilla_app::posture_loop_anim(1)));
    }

    #[test]
    fn standing_brackets_the_gait_by_the_get_up_clip() {
        let mut p = Player::new("Azeroth", -8800.0, -800.0);
        p.server_stand = 1;
        p.pose_prev = 1;
        p.pose_clips[Player::pose_clip_slot(1).unwrap() + 1] = 0.5;
        p.server_stand = 0;
        p.bracket_posture(0.25);
        assert_eq!(p.pose_anim, u32::from(benilla_app::posture_exit_anim(1)));
        assert_eq!(p.anim(), 98, "SitUp plays on the feet");
        p.bracket_posture(0.25);
        assert_eq!(p.pose_anim, 0);
        assert_ne!(p.anim(), 98, "and the standing pick takes over");
    }

    #[test]
    fn an_unauthored_posture_clip_takes_the_loop_at_once() {
        // The ownership test (`0x711960`) misses on a model without the clip: the bracket does not
        // hold a sequence the body cannot show.
        let mut p = Player::new("Azeroth", -8800.0, -800.0);
        p.stand_pending = Some(1);
        p.bracket_posture(0.1);
        assert_eq!(p.pose_anim, 0);
        assert_eq!(p.anim(), u32::from(benilla_app::posture_loop_anim(1)));
    }

    #[test]
    fn a_held_look_session_freezes_the_camera_under_a_keyboard_turn() {
        // The host reports the held look button every frame, zero delta
        // included, so the latch is armed before each tick.
        let mut p = player_on_flat();
        let cam = p.cam_yaw;
        p.input.turn = 1.0;
        for _ in 0..10 {
            p.look(0.0, 0.0, false);
            p.tick(0.05);
        }
        let d = TURN_RATE * 0.5;
        assert!(
            (p.yaw - d).abs() < 1.0e-4,
            "the body turns under the drag: {}",
            p.yaw
        );
        assert!(
            (p.cam_yaw - cam).abs() < 1.0e-5,
            "a held drag takes no carry (`seat_camera`): {}",
            p.cam_yaw
        );
        // Released, the next keyboard turn carries the camera again.
        p.tick(0.05);
        assert!(
            (p.cam_yaw - (cam - TURN_RATE * 0.05)).abs() < 1.0e-4,
            "the carry returns on release: {}",
            p.cam_yaw
        );
    }

    #[test]
    fn keyboard_turn_carries_the_aim_and_the_camera_but_the_body_holds() {
        let mut p = player_on_flat();
        p.input.turn = 1.0;
        p.tick(0.1);
        let d = TURN_RATE * 0.1;
        assert!((p.yaw - d).abs() < 1.0e-5, "turning left grows the WoW yaw");
        assert!(
            p.model_yaw.abs() < 1.0e-6,
            "the body is planted below the ceiling"
        );
        assert!((p.cam_yaw + d).abs() < 1.0e-5, "the camera mirrors the yaw");
        // The smart follow sees the camera already behind.
        assert!(wrap_pi(wrap_pi(-p.yaw) - p.cam_yaw).abs() < 1.0e-5);
    }

    #[test]
    fn the_standing_chase_freezes_below_the_ceiling_and_sweeps_on_release() {
        use std::f32::consts::FRAC_PI_2;
        // Below the ceiling a steer moves the body not at all.
        assert_eq!(stationary_chase_step(0.5, true, 0.05), 0.0);
        // Past it, only the excess moves it, leaving a 90° trail.
        let step = stationary_chase_step(2.0, true, 0.05);
        assert!((step - (2.0 - FRAC_PI_2)).abs() < 1.0e-6);
        // A released 90° gap closes at 8× the turn rate, clamped to the gap.
        let step = stationary_chase_step(FRAC_PI_2, false, 0.01);
        assert!((step - 0.01 * TURN_RATE * STATIONARY_CHASE_RATE).abs() < 1.0e-6);
        assert_eq!(stationary_chase_step(0.05, false, 1.0), 0.05);
        // Turning right mirrors it.
        assert!(stationary_chase_step(-2.0, true, 0.05) < 0.0);
        assert!(stationary_chase_step(-FRAC_PI_2, false, 0.01) < 0.0);
    }

    #[test]
    fn a_standing_turn_holds_the_ninety_degree_ceiling_then_sweeps_back() {
        use std::f32::consts::FRAC_PI_2;
        let mut p = player_on_flat();
        p.input.turn = 1.0;
        for _ in 0..15 {
            p.tick(0.05); // 0.75 s at π rad/s: the aim passes the ceiling
        }
        let gap = wrap_pi(p.yaw - p.model_yaw);
        assert!(
            (gap.abs() - FRAC_PI_2).abs() < 1.0e-4,
            "the body trails the aim by exactly 90°: {gap}"
        );
        assert_eq!(p.anim(), 11, "the body following its ceiling shuffles left");
        // Release: no key, no look. The body sweeps onto the aim at 8× the
        // turn rate and keeps shuffling although nothing is held.
        let held = p.model_yaw;
        p.input.turn = 0.0;
        p.tick(0.01);
        let step = 0.01 * TURN_RATE * STATIONARY_CHASE_RATE;
        assert!(
            (wrap_pi(p.model_yaw - held) - step).abs() < 1.0e-4,
            "the sweep runs at 8× the turn rate"
        );
        assert_eq!(p.anim(), 11, "and still shuffles mid-sweep");
        for _ in 0..20 {
            p.tick(0.01);
        }
        assert!(
            wrap_pi(p.yaw - p.model_yaw).abs() < 1.0e-5,
            "the body lands on the aim"
        );
        assert_eq!(p.anim(), 0, "then stands");
    }

    #[test]
    fn turning_in_place_shuffles_once_the_body_moves_and_a_turn_in_water_is_the_swim_idle() {
        let mut p = player_on_flat();
        p.input.turn = 1.0;
        p.tick(0.05);
        assert_eq!(p.anim(), 0, "the planted body does not shuffle");
        for _ in 0..15 {
            p.tick(0.05);
        }
        assert_eq!(p.anim(), 11, "ShuffleLeft once the ceiling moves it");
        let mut q = player_on_flat();
        q.input.turn = -1.0;
        for _ in 0..15 {
            q.tick(0.05);
        }
        assert_eq!(q.anim(), 12, "ShuffleRight");
        q.swimming = true;
        assert_eq!(q.anim(), 41, "SwimIdle");
    }

    #[test]
    fn the_camera_pivot_lifts_to_the_surface_band_and_sinks_when_diving() {
        // A surface swimmer's feet 1.52 under the surface lands in the surface
        // band: the corridor lifts the pivot to `surface + 2/9`.
        let surface = 1.52;
        let pivot = camera_pivot_height(CAM_PIVOT_SWIM, CAM_PIVOT_SWIM, Some(surface), 0.0);
        assert!((pivot - (surface + WATER_SURFACE_BAND)).abs() < 1.0e-5);
        // The submerge band puts it `5/6` under the surface.
        let surface = 1.8;
        let pivot = camera_pivot_height(CAM_PIVOT_SWIM, CAM_PIVOT_SWIM, Some(surface), 0.0);
        assert!((pivot - (surface - WATER_REST)).abs() < 1.0e-5);
        // Dry land keeps the standing preset.
        let pivot = camera_pivot_height(CAM_PIVOT_STAND, CAM_PIVOT_STAND, None, 0.0);
        assert!((pivot - CAM_PIVOT_STAND).abs() < 1.0e-5);
    }

    #[test]
    fn forward_moves_along_the_aim() {
        // 脚下必须有地面：benilla 空中没有自由横向输入，静止悬空的步落帧会把
        // `arc_dirs_set = moving`（`benilla-app/src/player/mover.rs:173-178`），空中 nudge 只在
        // `moving && !arc_dirs_set` 时给一次 `AIR_NUDGE_SPEED`（`mover.rs:202-211`），无地面时
        // 身体只动一帧、跑不到 `RUN_SPEED·0.9`。原用例是无地面的世界，测的是旧求解。
        let mut p = player_on_flat();
        // Aim to WoW yaw π/2 (+Y), then run forward for a second (the tick
        // clamps dt to the client's frame slice, so step in slices).
        p.yaw = std::f32::consts::FRAC_PI_2;
        p.input.forward = 1.0;
        for _ in 0..10 {
            p.tick(0.1);
        }
        assert!(p.pos[0] > -8800.1, "no drift along the old facing");
        assert!(p.pos[0] < -8799.9);
        assert!(p.pos[1] > -800.0 + RUN_SPEED * 0.9, "run up +Y");
    }

    #[test]
    fn strafing_twists_the_body_but_not_the_aim() {
        let mut p = Player::new("Azeroth", -8800.0, -800.0);
        p.input.strafe = 1.0; // D: right of the facing
        for _ in 0..120 {
            p.tick(1.0 / 60.0);
        }
        assert!(p.yaw.abs() < 1.0e-6, "the aim never follows WASD");
        let offset = wrap_pi(p.model_yaw - p.yaw);
        assert!(
            (offset + std::f32::consts::FRAC_PI_2).abs() < 0.05,
            "a pure right strafe turns the body a quarter left in WoW yaw"
        );
    }

    /// One wet 2×2 liquid block at `z`, over the world's north-west corner.
    const LIQUID_UNIT: f32 = 33.333_336 / 8.0;

    fn flat_liquid(z: f32) -> benilla_formats::LiquidMesh {
        let mut positions = Vec::new();
        for r in 0..2 {
            for c in 0..2 {
                positions.push([
                    17066.666 - r as f32 * LIQUID_UNIT,
                    17066.666 - c as f32 * LIQUID_UNIT,
                    z,
                ]);
            }
        }
        benilla_formats::LiquidMesh {
            grid: [2, 2],
            wet: vec![true],
            shared: vec![false],
            positions,
            uvs: vec![[0.0, 0.0]; 4],
            depths: vec![0.0; 4],
            indices: vec![0, 1, 2, 1, 3, 2],
            sound_nibble: 0,
            material_id: None,
            kind: benilla_formats::LiquidKind::Still,
        }
    }

    fn swimmer(surface: f32, feet: f32) -> Player {
        let mut p = Player::new("Azeroth", 17064.0, 17064.0);
        p.pos[2] = feet;
        let mut tile = TileCol::new();
        tile.liquids.push(flat_liquid(surface));
        p.tiles.insert(Player::tile_of(p.pos[0], p.pos[1]), tile);
        p
    }

    #[test]
    fn water_samples_bilinearly_and_only_over_wet_cells() {
        let m = flat_liquid(12.0);
        let x = 17066.666 - 0.5 * LIQUID_UNIT;
        let y = 17066.666 - 0.5 * LIQUID_UNIT;
        assert!((liquid_height(&m, x, y).unwrap() - 12.0).abs() < 1.0e-4);
        assert_eq!(
            liquid_height(&m, 17066.666 + LIQUID_UNIT, y),
            None,
            "dry corner"
        );
    }

    fn liquid_player(meshes: Vec<benilla_formats::LiquidMesh>) -> Player {
        let mut p = Player::new("Azeroth", 17064.0, 17064.0);
        let mut tile = TileCol::new();
        tile.liquids = meshes;
        p.tiles.insert(Player::tile_of(p.pos[0], p.pos[1]), tile);
        p
    }

    #[test]
    fn liquid_at_reads_the_lowest_surface_and_its_kind() {
        let mut ocean = flat_liquid(20.0);
        ocean.kind = benilla_formats::LiquidKind::Ocean;
        let p = liquid_player(vec![flat_liquid(12.0), ocean]);
        let (x, y) = (p.pos[0], p.pos[1]);
        assert_eq!(
            p.liquid_at(x, y, 0.0),
            Some((benilla_formats::LiquidKind::Still, 12.0)),
            "the lowest surface over the XY wins"
        );
        assert_eq!(
            p.liquid_at(x, y, 15.0),
            Some((benilla_formats::LiquidKind::Ocean, 20.0)),
            "above the stream's surface, only the sea over it still holds the point"
        );
        assert_eq!(p.liquid_at(x, y, 25.0), None, "above every surface is dry");
    }

    #[test]
    fn water_takes_the_probe_margin_and_magma_does_not() {
        let water = liquid_player(vec![flat_liquid(12.0)]);
        let (x, y) = (water.pos[0], water.pos[1]);
        assert!(
            water.liquid_at(x, y, 12.005).is_some(),
            "the near rectangle's corner still reads submerged"
        );
        assert!(
            water.liquid_at(x, y, 12.02).is_none(),
            "above the 0.01 yard margin is dry"
        );
        let mut magma = flat_liquid(12.0);
        magma.kind = benilla_formats::LiquidKind::Magma;
        let lava = liquid_player(vec![magma]);
        assert!(lava.liquid_at(x, y, 11.99).is_some());
        assert!(
            lava.liquid_at(x, y, 12.0).is_none(),
            "magma compares strictly, with no margin"
        );
    }

    #[test]
    fn deep_water_latches_the_swim_and_freezes_gravity() {
        // 1.6 yd over the feet is past the 0.75·h = 1.521 entry depth.
        let mut p = swimmer(0.0, -1.6);
        p.tick(0.1);
        assert!(p.swimming);
        assert!(!p.grounded);
        assert!(
            (p.pos[2] + 1.6).abs() < 1.0e-4,
            "an idle swimmer keeps its depth"
        );
        assert_eq!(p.anim(), 41, "SwimIdle");
    }

    #[test]
    fn shallow_water_is_waded() {
        let mut p = swimmer(0.0, -1.0);
        p.tick(0.1);
        assert!(!p.swimming, "1.0 yd is under the 0.75·h entry depth");
    }

    #[test]
    fn the_stroke_rises_to_the_rest_line_and_stops() {
        let mut p = swimmer(0.0, -3.0);
        p.cam_pitch = 1.4; // steep up
        p.input.forward = 1.0;
        for _ in 0..8 {
            p.tick(0.1);
        }
        assert!(p.swimming);
        let rest = -(SWIM_DEPTH_FRAC * CAPSULE_HEIGHT);
        assert!(
            (p.pos[2] - rest).abs() < 0.02,
            "held just under the surface: {}",
            p.pos[2]
        );
    }

    #[test]
    fn space_is_the_swim_jump() {
        let mut p = swimmer(0.0, -1.6);
        p.input.jump = true;
        p.tick(0.1);
        assert!(!p.swimming, "the launch clears the latch");
        assert!(p.vel[2] > 0.0, "rising");
    }

    #[test]
    fn leaving_the_water_releases_the_latch() {
        let mut p = swimmer(0.0, -1.6);
        p.tick(0.1);
        assert!(p.swimming);
        // The surface falls a yard: the 1/36 band lets go.
        p.pos[2] = -2.0;
        p.tiles.clear();
        p.tick(0.1);
        assert!(!p.swimming);
    }

    #[test]
    fn a_dive_stops_on_the_lakebed() {
        // Open water 8 yd deep over a flat bed: the capsule solver stops a dive
        // on the bed's surface, so the swimmer can never sink through the
        // terrain and out of the world.
        let mut p = swimmer(0.0, -1.6);
        let (tx, ty) = Player::tile_of(p.pos[0], p.pos[1]);
        let (cx, cy) = world_to_chunk(p.pos[0], p.pos[1]);
        let b = ((cy % 16) * 16 + (cx % 16)) as usize;
        // The wet block and the bed both reach well past the swim: a dive
        // travels forward while it sinks, and leaving either one mid-test would
        // measure the fall, not the bed's hold.
        let mut wide = flat_liquid(0.0);
        wide.positions = vec![
            [17200.0, 17200.0, 0.0],
            [17200.0, 16900.0, 0.0],
            [16900.0, 17200.0, 0.0],
            [16900.0, 16900.0, 0.0],
        ];
        let tile = p.tiles.get_mut(&(tx, ty)).unwrap();
        tile.liquids.clear();
        tile.liquids.push(wide);
        tile.buckets[b].push(Tri::new(
            [16900.0, 16900.0, -8.0],
            [17200.0, 16900.0, -8.0],
            [17200.0, 17200.0, -8.0],
        ));
        tile.buckets[b].push(Tri::new(
            [16900.0, 16900.0, -8.0],
            [17200.0, 17200.0, -8.0],
            [16900.0, 17200.0, -8.0],
        ));
        p.cam_pitch = -1.2; // steep down
        p.input.forward = 1.0;
        let mut lowest = f32::INFINITY;
        for _ in 0..600 {
            p.tick(1.0 / 60.0);
            lowest = lowest.min(p.pos[2]);
        }
        assert!(p.swimming, "still in the water");
        assert!(
            lowest >= -8.0 - 1.0e-3,
            "the bed is solid from above: lowest {lowest}"
        );
        assert!(
            (p.pos[2] + 8.0).abs() < 0.05,
            "the dive settles on the bed: {}",
            p.pos[2]
        );
    }

    #[test]
    fn a_submerged_press_surges_and_re_latches_the_swim() {
        // `0x7c6230`: Space takes a swimmer at any depth. The launch is ballistic
        // for `speed/(2·g)` (`0x7c5de0`), which is only ~1.6 yd of the arc, so a
        // deep press is a surge that re-latches the swim under the surface - never
        // a breach out of the water.
        let mut p = swimmer(0.0, -5.0);
        p.tick(1.0 / 60.0);
        assert!(p.swimming);
        p.input.jump = true;
        p.tick(1.0 / 60.0);
        assert!(!p.swimming, "the launch clears the latch");
        assert!(p.vel[2] > 0.0, "rising");
        p.input.jump = false;
        let takeoff = p.pos[2];
        let mut apex = takeoff;
        let mut relatched = None;
        for i in 0..90 {
            p.tick(1.0 / 60.0);
            apex = apex.max(p.pos[2]);
            if p.swimming {
                relatched = Some(i);
                break;
            }
        }
        let rise = apex - takeoff;
        assert!(
            (1.2..2.2).contains(&rise),
            "a surge of about the arc's half: {takeoff} -> {apex}"
        );
        assert!(apex < -1.6, "the body stays under the waterline: {apex}");
        assert!(
            relatched.is_some(),
            "the arc's half re-enters the swim latch: {}",
            p.pos[2]
        );
    }

    #[test]
    fn the_surface_leap_hops_out_and_re_latches_the_swim() {
        // `0x7c5de0`: the latch stays off while the launch rises inside
        // `speed/(2·g)`; the leap leaves the water, falls back, and the swim
        // re-latches at the rest line with the fall's velocity dropped.
        let mut p = swimmer(0.0, -1.6);
        // A lakebed under the wet block: the leap leaves the water, and a body
        // over no floor at all is the void guard's business, not the jump's.
        let (tx, ty) = Player::tile_of(p.pos[0], p.pos[1]);
        let (cx, cy) = world_to_chunk(p.pos[0], p.pos[1]);
        let b = ((cy % 16) * 16 + (cx % 16)) as usize;
        let tile = p.tiles.get_mut(&(tx, ty)).unwrap();
        tile.buckets[b].push(Tri::new(
            [16900.0, 16900.0, -12.0],
            [17200.0, 16900.0, -12.0],
            [17200.0, 17200.0, -12.0],
        ));
        tile.buckets[b].push(Tri::new(
            [16900.0, 16900.0, -12.0],
            [17200.0, 17200.0, -12.0],
            [16900.0, 17200.0, -12.0],
        ));
        p.tick(1.0 / 60.0);
        assert!(p.swimming);
        p.input.jump = true;
        p.tick(1.0 / 60.0);
        assert!(!p.swimming, "the surface press breaches");
        let takeoff = p.pos[2];
        p.input.jump = false;
        let mut apex = takeoff;
        let mut relatched = None;
        for i in 0..90 {
            p.tick(1.0 / 60.0);
            apex = apex.max(p.pos[2]);
            if p.swimming {
                relatched = Some(i);
                break;
            }
        }
        assert!(
            relatched.is_some(),
            "the fall re-enters the water: z {}",
            p.pos[2]
        );
        assert!(
            (1.8..2.1).contains(&(apex - takeoff)),
            "a jump of about 2 yd out of the water: {takeoff} -> {apex}"
        );
        // The latch reads the depth at the top of the tick, so the fall is a
        // frame past the rest line when the swim re-enters.
        let rest = -(SWIM_DEPTH_FRAC * CAPSULE_HEIGHT);
        assert!(
            ((rest - 0.25)..(rest + 0.05)).contains(&p.pos[2]),
            "back in the swim at the rest line: {}",
            p.pos[2]
        );
        assert!(p.vel[2].abs() < 1.0e-6, "the fall's velocity is dropped");
    }

    #[test]
    fn a_login_pose_under_the_terrain_is_lifted_onto_it() {
        // The server's saved pose can sit a few feet under the surface. Once
        // the floor set under the body is whole, the spawn snap puts the feet
        // on the surface instead of letting gravity carry them out of the map.
        let mut p = Player::new("Azeroth", -8800.0, -800.0);
        let (tx, ty) = Player::tile_of(-8800.0, -800.0);
        let (cx, cy) = world_to_chunk(-8800.0, -800.0);
        let b = ((cy % 16) * 16 + (cx % 16)) as usize;
        let mut col = TileCol::new();
        col.buckets[b].push(Tri::new(
            [-8820.0, -820.0, 10.0],
            [-8780.0, -820.0, 10.0],
            [-8780.0, -780.0, 10.0],
        ));
        col.buckets[b].push(Tri::new(
            [-8820.0, -820.0, 10.0],
            [-8780.0, -780.0, 10.0],
            [-8820.0, -780.0, 10.0],
        ));
        p.tiles.insert((tx, ty), col);
        p.set_server_pose([-8800.0, -800.0, 8.0], 0.0);
        p.tick(1.0 / 60.0);
        assert!(
            (p.pos[2] - 10.0).abs() < 1.0e-3,
            "lifted onto the surface: {}",
            p.pos[2]
        );
        for _ in 0..120 {
            p.tick(1.0 / 60.0);
        }
        assert!(p.grounded, "and standing there");
        assert!((p.pos[2] - 10.0).abs() < 1.0e-3, "no fall afterwards");
    }

    /// A Stormwind street's pavement is ~1.1 yd above the ADT under it, more
    /// than `STEP_UP_HEIGHT`, so a body that settles on the terrain while the
    /// tile's WMO set is still folding can never step back onto the street.
    #[test]
    #[ignore = "needs the installed 1.12.1 data"]
    fn login_seat_on_a_city_street() {
        let dir =
            std::ffi::CString::new(r"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data").unwrap();
        let w = crate::bn_init(dir.as_ptr());
        assert!(!w.is_null());
        let w = unsafe { &mut *w };
        let (sx, sy, sz) = (-9065.09f32, 423.11f32, 92.82f32);
        let mut p = Player::new("Azeroth", sx, sy);
        p.set_server_pose([sx, sy, sz], 0.0);
        for i in 0..900 {
            p.ensure_tiles(&w.archives);
            p.ensure_wmo(&mut w.chain, &mut w.wmo_collision);
            p.tick(1.0 / 60.0);
            if i % 120 == 119 {
                println!(
                    "t{i} z={:.2} grounded={} folding={} seat={:?}",
                    p.pos[2],
                    p.grounded,
                    p.floors_folding(sx, sy),
                    p.ground(sx, sy, 1000.0)
                );
            }
        }
        assert!(
            p.pos[2] > 92.9,
            "feet on the street, not the ADT under it: {}",
            p.pos[2]
        );
        crate::bn_shutdown(w);
    }

    #[test]
    #[ignore = "needs the installed 1.12.1 data"]
    fn probe_city_fall_spot() {
        use crate::bn_init;
        let dir =
            std::ffi::CString::new(r"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data").unwrap();
        let w = bn_init(dir.as_ptr());
        assert!(!w.is_null());
        let w = unsafe { &mut *w };
        let (sx, sy) = (-8975.69f32, 783.32f32);
        let (tx, ty) = Player::tile_of(sx, sy);
        println!("spot ({sx},{sy}) z=98.14 tile ({tx},{ty})");
        let mut tiles: HashMap<(i32, i32), TileCol> = HashMap::new();
        for dy in -1..=1 {
            for dx in -1..=1 {
                match load_tile(&w.archives, "Azeroth", tx + dx, ty + dy) {
                    Some(col) => {
                        println!(
                            "tile ({},{}) wmos={} doodads={}",
                            tx + dx,
                            ty + dy,
                            col.wmos.len(),
                            col.doodads.len()
                        );
                        for inst in &col.wmos {
                            println!(
                                "    wmo uid={} {} at {:?} rot {:?}",
                                inst.unique_id, inst.model, inst.position, inst.rotation
                            );
                        }
                        tiles.insert((tx + dx, ty + dy), col);
                    }
                    None => println!("tile ({},{}) MISSING", tx + dx, ty + dy),
                }
            }
        }
        let (cx, cy) = world_to_chunk(sx.clamp(-17066.0, 17066.0), sy.clamp(-17066.0, 17066.0));
        let b = ((cy % 16) * 16 + (cx % 16)) as usize;
        // Terrain-only floor at the spot: a fresh tile with no WMO baked.
        let terrain_only = {
            let mut q = Player::new("Azeroth", sx, sy);
            if let Some(c) = load_tile(&w.archives, "Azeroth", tx, ty) {
                q.tiles.insert((tx, ty), c);
            }
            q.ground(sx, sy, 1000.0)
        };
        println!("terrain-only z {terrain_only:?}");
        let mut cache = HashMap::new();
        let chain = w.chain.as_mut().unwrap();
        for (&(k0, k1), t) in tiles.iter_mut() {
            let mut built = false;
            let mut steps = 0;
            while t.wmo_inst < t.wmos.len() || !t.wmo_ready {
                built |= build_wmo_collision_step(
                    t,
                    k0,
                    k1,
                    chain,
                    &mut cache,
                    std::time::Duration::from_secs(3600),
                );
                steps += 1;
                if steps > 1000 {
                    break;
                }
            }
            println!(
                "baked tile ({k0},{k1}) built={built} steps={steps} wmo={} ready={}",
                t.wmos.len(),
                t.wmo_ready
            );
        }
        for (model, mesh) in cache.iter() {
            if !mesh.indices.is_empty() {
                continue;
            }
            println!("EMPTY collision {model}");
        }
        let mut p = Player::new("Azeroth", sx, sy);
        p.tiles = tiles;
        let tile = p.tiles.get(&(tx, ty)).unwrap();
        let cell = TileCol::wmo_cell(tx, ty, sx, sy);
        println!(
            "spot cell {:?} wmo tris {:?} terrain tris {}",
            cell,
            cell.map(|i| tile.wmo_cells[i as usize].len()),
            tile.buckets[b].len()
        );
        println!("collision z {:?}", p.ground(sx, sy, 1000.0));
        println!("collision z ceil 64 {:?}", p.ground(sx, sy, 64.0));
        let mut hits: Vec<f32> = cell
            .map(|i| {
                tile.wmo_cells[i as usize]
                    .iter()
                    .filter_map(|t| t.height_at(sx, sy, 1000.0))
                    .collect()
            })
            .unwrap_or_default();
        hits.sort_by(|a, b| a.partial_cmp(b).unwrap());
        hits.dedup_by(|a, b| (*a - *b).abs() < 0.01);
        println!("wmo floors at the spot: {:?}", hits);
        for ceil in [1000.0f32, 64.0] {
            println!("raster ceil {ceil}");
            for gy in (-40..=40).step_by(2) {
                let mut row = String::new();
                for gx in (-40..=40).step_by(2) {
                    let z = p.ground(sx + gx as f32, sy + gy as f32, ceil);
                    row.push_str(&match z {
                        Some((z, _)) => format!("{z:7.1}"),
                        None => "   none".to_string(),
                    });
                }
                println!("y{gy:+04}: {row}");
            }
        }
    }

    #[test]
    #[ignore = "needs the installed 1.12.1 data"]
    fn doodad_hulls_on_city_tiles() {
        use crate::{bn_doodad_count, bn_doodad_model_path, bn_init, bn_load_tile};
        let dir =
            std::ffi::CString::new(r"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data").unwrap();
        let w = bn_init(dir.as_ptr());
        assert!(!w.is_null());
        let map = std::ffi::CString::new("Azeroth").unwrap();
        let (tx, ty) = Player::tile_of(-8800.0, -800.0);
        let mut buf = [0i8; 260];
        let mut paths: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut placed = 0;
        for dx in -1..=1 {
            for dy in -1..=1 {
                if bn_load_tile(w, map.as_ptr(), tx + dx, ty + dy) == 0 {
                    continue;
                }
                for i in 0..bn_doodad_count(w) {
                    if bn_doodad_model_path(w, i, buf.as_mut_ptr(), buf.len() as u32) == 0 {
                        continue;
                    }
                    placed += 1;
                    let path = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()).to_str().unwrap() };
                    if seen.insert(path.to_string()) {
                        paths.push(path.to_string());
                    }
                }
            }
        }
        // The body traces exactly the M2 collision hull (`0x6bc9f0` gathers
        // `bounding_vertices`/`bounding_triangles`); a model that ships none -
        // grass, a canopy, a hanging lamp - is walked through.
        let start = std::time::Instant::now();
        let (mut solid, mut bare, mut tris) = (0usize, 0usize, 0usize);
        let mut biggest: Vec<(usize, String)> = Vec::new();
        for path in &paths {
            let chain = unsafe { (*w).chain.as_mut().unwrap() };
            let hull = benilla_formats::load_m2_collision_hull(chain, path).ok();
            match hull.filter(|h| !h.is_empty()) {
                Some(h) => {
                    solid += 1;
                    let n = h.indices.len() / 3;
                    tris += n;
                    biggest.push((n, path.clone()));
                }
                None => bare += 1,
            }
        }
        biggest.sort_by_key(|(n, _)| std::cmp::Reverse(*n));
        println!(
            "placed {placed}, unique models {}, with hull {solid}, without {bare}, \
             {tris} hull triangles, parsed in {:?}",
            paths.len(),
            start.elapsed()
        );
        for (n, p) in biggest.iter().take(5) {
            println!("  {n} tris {p}");
        }
        assert!(solid > 0, "a city tile's props must carry hulls");
        assert!(bare > 0, "and hull-less props (grass) must appear too");
        crate::bn_shutdown(w);
    }

    #[test]
    #[ignore = "needs the installed 1.12.1 data"]
    fn terrain_buckets_answer_like_a_full_scan() {
        let dir =
            std::ffi::CString::new(r"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data").unwrap();
        let w = crate::bn_init(dir.as_ptr());
        assert!(!w.is_null());
        let w = unsafe { &mut *w };
        let (x0, y0) = (-9463.0f32, 63.0f32);
        let (tx, ty) = Player::tile_of(x0, y0);
        let mut p = Player::new("Azeroth", x0, y0);
        for dy in -1..=1 {
            for dx in -1..=1 {
                if let Some(c) = load_tile(&w.archives, "Azeroth", tx + dx, ty + dy) {
                    p.tiles.insert((tx + dx, ty + dy), c);
                }
            }
        }
        let (mut total, mut mism) = (0, 0);
        for iy in -8..=8 {
            for ix in -8..=8 {
                let (x, y) = (x0 + ix as f32 * 5.0, y0 + iy as f32 * 5.0);
                let (tx, ty) = Player::tile_of(x, y);
                let Some(tile) = p.tiles.get(&(tx, ty)) else {
                    continue;
                };
                let mut best: Option<f32> = None;
                for b in &tile.buckets {
                    for t in b {
                        if let Some(z) = t.height_at(x, y, f32::INFINITY) {
                            best = Some(best.map_or(z, |bz: f32| bz.max(z)));
                        }
                    }
                }
                for c in &tile.wmo_cells {
                    for t in c {
                        if let Some(z) = t.height_at(x, y, f32::INFINITY) {
                            best = Some(best.map_or(z, |bz: f32| bz.max(z)));
                        }
                    }
                }
                let via = p.ground(x, y, f32::INFINITY).map(|(z, _)| z);
                total += 1;
                let bad = match (best, via) {
                    (Some(a), Some(b)) => (a - b).abs() > 0.05,
                    (None, None) => false,
                    _ => true,
                };
                if bad {
                    mism += 1;
                    if mism <= 20 {
                        println!("MISMATCH ({x:.1},{y:.1}) scan={best:?} ground={via:?}");
                    }
                }
            }
        }
        println!("samples {total} mismatched {mism}");
        assert!(total > 0, "the probe must land on loaded tiles");
        assert_eq!(mism, 0, "the bucketed ground probe must match a full scan");
        crate::bn_shutdown(w);
    }

    #[test]
    #[ignore = "needs the installed 1.12.1 data"]
    fn goldshire_walk_stays_on_the_terrain() {
        let dir =
            std::ffi::CString::new(r"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data").unwrap();
        let w = crate::bn_init(dir.as_ptr());
        assert!(!w.is_null());
        let w = unsafe { &mut *w };
        let (x0, y0) = (-9463.0f32, 63.0f32);
        let mut p = Player::new("Azeroth", x0, y0);
        p.pos = [x0, y0, 200.0];
        p.snap_pending = true;
        for _ in 0..120 {
            p.ensure_tiles(&w.archives);
            p.tick(1.0 / 60.0);
        }
        println!(
            "settled ({:.1},{:.1},{:.2}) grounded={} floor={:?}",
            p.pos[0],
            p.pos[1],
            p.pos[2],
            p.grounded,
            p.ground(p.pos[0], p.pos[1], f32::INFINITY)
        );
        for leg in 0..8 {
            p.yaw = leg as f32 * std::f32::consts::PI / 4.0;
            p.input.forward = 1.0;
            for i in 0..300 {
                p.ensure_tiles(&w.archives);
                p.tick(1.0 / 60.0);
                if p.grounded {
                    // Grounded means the feet are on the floor: the terrain
                    // and the hulls answer the same probe the mover rides.
                    if let Some((z, _)) = p.ground(p.pos[0], p.pos[1], p.pos[2] + 2.0) {
                        assert!(
                            (z - p.pos[2]).abs() < 0.1,
                            "leg {leg} tick {i}: feet {:.2} vs floor {z:.2}",
                            p.pos[2]
                        );
                    }
                }
                if i % 60 == 0 || i == 299 {
                    println!(
                        "leg {leg} t={:.1}s ({:.1},{:.1},{:.2}) grounded={} floor={:?} vel={:.2}",
                        i as f32 / 60.0,
                        p.pos[0],
                        p.pos[1],
                        p.pos[2],
                        p.grounded,
                        p.ground(p.pos[0], p.pos[1], p.pos[2] + 60.0)
                            .map(|(z, _)| (z, (z - p.pos[2]).round())),
                        p.vel[2]
                    );
                }
            }
            p.input.forward = 0.0;
        }
        crate::bn_shutdown(w);
    }

    /// At Goldshire: a hull-bearing prop's own spot is solid to the body, and a
    /// hull-less one (grass, a canopy) stands in no body's way. Both are read
    /// off the installed tile's own placements, not a synthetic quad.
    #[test]
    #[ignore = "needs the installed 1.12.1 data"]
    fn goldshire_props_collide_by_their_hulls() {
        let dir =
            std::ffi::CString::new(r"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data").unwrap();
        let w = crate::bn_init(dir.as_ptr());
        assert!(!w.is_null());
        let w = unsafe { &mut *w };
        let (x0, y0) = (-9463.0f32, 63.0f32);
        let mut p = Player::new("Azeroth", x0, y0);
        p.pos = [x0, y0, 200.0];
        p.ensure_tiles(&w.archives);
        // Fold every resident tile's doodad hulls and WMO floors: `ensure_wmo`
        // works on the tile the body stands in, so the body visits each one.
        let keys: Vec<(i32, i32)> = p.tiles.keys().copied().collect();
        let mut cache = HashMap::new();
        for k in keys {
            let Some(t) = p.tiles.get(&k) else { continue };
            let Some(d) = t
                .doodads
                .iter()
                .find(|d| Player::tile_of(d.position[0], d.position[1]) == k)
            else {
                continue;
            };
            p.pos[0] = d.position[0];
            p.pos[1] = d.position[1];
            for _ in 0..2000 {
                p.ensure_wmo(&mut w.chain, &mut cache);
                let done = p
                    .tiles
                    .get(&k)
                    .is_some_and(|t| t.wmo_ready && t.doodad_next >= t.doodads.len());
                if done {
                    break;
                }
            }
        }
        let (tx, ty) = Player::tile_of(x0, y0);
        let tile = p.tiles.get(&(tx, ty)).expect("Goldshire tile resident");
        let (mut solid, mut bare) = (0usize, 0usize);
        let mut blocked_rings = 0usize;
        let mut blocked_props = 0usize;
        let mut bare_wrong = 0usize;
        for d in &tile.doodads {
            match p.hulls.get(&d.model) {
                Some(Some(_)) => {
                    solid += 1;
                    // The body approaches at ground level from eight sides: a
                    // trunk's hull has to answer from at least one of them.
                    let Some((feet, _)) = p.ground(d.position[0], d.position[1], f32::INFINITY)
                    else {
                        continue;
                    };
                    let mut hit = false;
                    for k in 0..8 {
                        let a = k as f32 * std::f32::consts::PI / 4.0;
                        for r in [0.4, 1.0, 2.0, 3.0] {
                            let (hx, hy) =
                                (d.position[0] + a.cos() * r, d.position[1] + a.sin() * r);
                            if p.wall_hit(hx, hy, feet) {
                                blocked_rings += 1;
                                hit = true;
                            }
                        }
                    }
                    if hit {
                        blocked_props += 1;
                    }
                }
                // No hull in the model: nothing is folded, so the body walks
                // its spot. A model the hull table missed would be a parsing
                // bug, and every one here would show up in `bare_wrong`.
                None | Some(None) => {
                    bare += 1;
                    if p.hulls.get(&d.model).is_some_and(|h| h.is_some()) {
                        bare_wrong += 1;
                    }
                }
            }
        }
        println!(
            "goldshire: {solid} hulled placements ({blocked_props} stop the body, \
             {blocked_rings} blocked probes), {bare} hull-less ({bare_wrong} wrongly hulled)"
        );
        assert!(solid > 0 && bare > 0, "both kinds must be placed here");
        assert!(blocked_props > 0, "a hulled prop must stop the body");
        assert_eq!(bare_wrong, 0, "a hull-less prop is never solid");
        crate::bn_shutdown(w);
    }

    /// Stormwind's trees, barrels and lamps are MODD placements inside the city
    /// WMO, not the ADT's MDDF. Fold the body's tile the way a live tick does
    /// and ask the capsule: does a hulled prop stop it? Reports the frames the
    /// fold costs at its live 2 ms budget.
    #[test]
    #[ignore = "needs the installed 1.12.1 data"]
    fn stormwind_modd_props_stop_the_body() {
        let dir =
            std::ffi::CString::new(r"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data").unwrap();
        let w = crate::bn_init(dir.as_ptr());
        assert!(!w.is_null());
        let w = unsafe { &mut *w };
        let (x0, y0) = (-8913.0f32, 554.0f32);
        let (tx, ty) = Player::tile_of(x0, y0);
        let k = (tx, ty);
        let mut p = Player::new("Azeroth", x0, y0);
        for dy in -1..=1 {
            for dx in -1..=1 {
                if let Some(c) = load_tile(&w.archives, "Azeroth", tx + dx, ty + dy) {
                    p.tiles.insert((tx + dx, ty + dy), c);
                }
            }
        }
        let mut cache = HashMap::new();
        let mut modd: Vec<crate::WmoDoodadInst> = Vec::new();
        let mut mddf = 0usize;
        let mut ticks = 0usize;
        let clock = std::time::Instant::now();
        loop {
            p.ensure_wmo(&mut w.chain, &mut cache);
            ticks += 1;
            let Some(t) = p.tiles.get(&k) else { break };
            if mddf == 0 {
                mddf = t.doodads.len();
            }
            if modd.is_empty() && t.modd_done {
                modd = t.modd.clone();
            }
            let done = t.wmo_ready
                && t.doodad_next >= t.doodads.len()
                && t.modd_done
                && t.modd_next >= t.modd.len();
            if done || ticks > 200_000 {
                break;
            }
        }
        let folded: usize = p
            .tiles
            .get(&k)
            .map(|t| t.doodad_cells.iter().map(Vec::len).sum())
            .unwrap_or(0);
        println!(
            "tile ({tx},{ty}) resident={} wmos={} mddf={mddf} modd={} fold frames={ticks} \
             in {:?}, doodad grid tris={folded}",
            p.tiles.len(),
            p.tiles.get(&k).map(|t| t.wmos.len()).unwrap_or(0),
            modd.len(),
            clock.elapsed()
        );

        // Each MODD placement of this tile, approached at ground level from
        // eight sides: a trunk's hull has to answer from at least one of them.
        let (mut hulled, mut stopped, mut no_hull) = (0usize, 0usize, 0usize);
        let mut open: Vec<String> = Vec::new();
        for d in &modd {
            let (px, py) = (d.position[0], d.position[1]);
            if Player::tile_of(px, py) != k {
                continue;
            }
            if !p.hulls.get(&d.model).is_some_and(|h| h.is_some()) {
                no_hull += 1;
                continue;
            }
            hulled += 1;
            let Some((feet, _)) = p.ground(px, py, f32::INFINITY) else {
                continue;
            };
            let mut hit = false;
            for a in 0..8 {
                let ang = a as f32 * std::f32::consts::PI / 4.0;
                for r in [0.4, 1.0, 2.0, 3.0] {
                    if p.wall_hit(px + ang.cos() * r, py + ang.sin() * r, feet) {
                        hit = true;
                    }
                }
            }
            if hit {
                stopped += 1;
            } else if open.len() < 10 {
                open.push(format!(
                    "{} at ({px:.1},{py:.1}) feet={feet:.1}",
                    d.model.rsplit('\\').next().unwrap_or("")
                ));
            }
        }
        println!("modd: {hulled} hulled placements in this tile, {stopped} stop the body, {no_hull} hull-less");
        for o in &open {
            println!("  WALKS THROUGH {o}");
        }

        // The same census for the MDDF props, as the control: the fold that has
        // always worked.
        let mut m_stopped = 0usize;
        let mut m_hulled = 0usize;
        if let Some(t) = p.tiles.get(&k) {
            for d in &t.doodads {
                if !p.hulls.get(&d.model).is_some_and(|h| h.is_some()) {
                    continue;
                }
                m_hulled += 1;
                let (px, py) = (d.position[0], d.position[1]);
                if let Some((feet, _)) = p.ground(px, py, f32::INFINITY) {
                    for a in 0..8 {
                        let ang = a as f32 * std::f32::consts::PI / 4.0;
                        if p.wall_hit(px + ang.cos(), py + ang.sin(), feet) {
                            m_stopped += 1;
                            break;
                        }
                    }
                }
            }
        }
        println!("mddf control: {m_hulled} hulled, {m_stopped} stop the body");

        // End to end with the mover the live tick runs (`wall_normal` is
        // one-sided and the step-up gates can forgive a face): walk the body
        // at the city's trees, fences and barrels from 6 yd out, four headings,
        // and ask whether it crosses to the far side of the placement. Blocked
        // the travel ends short of the origin by the hull's radius plus the
        // capsule; through-and-through it comes out the other side.
        let mut samples = 0usize;
        let mut entered = 0usize;
        for d in &modd {
            let name = d
                .model
                .rsplit('\\')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if !(name.contains("tree") || name.contains("fence") || name.contains("barrel")) {
                continue;
            }
            if !p.hulls.get(&d.model).is_some_and(|h| h.is_some()) {
                continue;
            }
            let (px, py) = (d.position[0], d.position[1]);
            if Player::tile_of(px, py) != k {
                continue;
            }
            samples += 1;
            if samples > 12 {
                break;
            }
            let mut crossed = 0usize;
            let mut legs = 0usize;
            let mut closest = f32::MAX;
            let mut near = [0.0f32; 3];
            let mut near_yaw = 0.0f32;
            // The hull measured where the body is: its XY reach at knee height
            // (the model's first 1.2 yd) and its full height. Inside the knee
            // reach is a penetration; the height says whether the mover's step
            // rule can excuse it.
            let (knee, top, zlo) =
                p.hulls
                    .get(&d.model)
                    .and_then(|h| h.as_ref())
                    .map_or((0.0, 0.0, 0.0), |h| {
                        h.positions
                            .iter()
                            .fold((0.0f32, 0.0f32, f32::MAX), |acc, v| {
                                (
                                    if v[2] > 0.0 && v[2] < 1.2 {
                                        acc.0.max((v[0] * v[0] + v[1] * v[1]).sqrt() * d.scale)
                                    } else {
                                        acc.0
                                    },
                                    acc.1.max(v[2] * d.scale),
                                    acc.2.min(v[2] * d.scale),
                                )
                            })
                    });
            for leg in 0..4 {
                let a = leg as f32 * std::f32::consts::FRAC_PI_2;
                let (sx, sy) = (px - a.cos() * 6.0, py - a.sin() * 6.0);
                // Seat the body on the prop's own floor: a city stacks floors 20
                // yd apart, and a leg begun on the wrong one tests nothing.
                let Some((feet, _)) = p.ground(sx, sy, d.position[2] + 3.0) else {
                    continue;
                };
                if (feet - d.position[2]).abs() > 2.0 {
                    continue;
                }
                p.set_server_pose([sx, sy, feet], a);
                p.grounded = true;
                p.input.forward = 1.0;
                legs += 1;
                for _ in 0..150 {
                    p.ensure_tiles(&w.archives);
                    p.ensure_wmo(&mut w.chain, &mut cache);
                    p.tick(1.0 / 60.0);
                    let dx = p.pos[0] - px;
                    let dy = p.pos[1] - py;
                    let dd = (dx * dx + dy * dy).sqrt();
                    if dd < closest {
                        closest = dd;
                        near = p.pos;
                        near_yaw = a;
                    }
                    // Past the origin along the travel: the body got to the far side.
                    if (dx * a.cos() + dy * a.sin()) > 0.6 {
                        break;
                    }
                }
                p.input.forward = 0.0;
            }
            if legs == 0 {
                continue;
            }
            // At the closest approach: the mover's own tests, so the print says
            // which one let the body in.
            let inside = knee > 0.0 && closest < knee;
            let (nx, ny) = if inside {
                ((px - near[0]).signum(), (py - near[1]).signum())
            } else {
                (near_yaw.cos(), near_yaw.sin())
            };
            if inside {
                entered += 1;
                println!(
                    "  INSIDE {name} at ({px:.1},{py:.1}) closest={closest:.2} < knee={knee:.2} \
                     hull z={zlo:.2}..{top:.2} prop z={:.2} body z={:.2} wall={:?} steep={} \
                     ride={} step_up={:?} floor_blocks={}",
                    d.position[2],
                    near[2],
                    p.wall_normal(near[0], near[1], near[2], nx, ny),
                    p.hit_steep([near[0], near[1], near[2] + 1.0], CAPSULE_RADIUS, near[2]),
                    p.destination_ride(near[0], near[1]),
                    p.step_up_landing(near[0], near[1], nx, ny),
                    p.floor_blocks(near[0], near[1], nx, ny),
                );
            } else {
                println!(
                    "  blocked {name} at ({px:.1},{py:.1}) legs={legs} closest={closest:.2} \
                     knee={knee:.2} hull z={zlo:.2}..{top:.2}",
                );
            }
        }
        println!(
            "mover: {samples} tree/fence/barrel placements approached, {entered} walked through"
        );

        // The leak, one tenth of a yard at a time: march the capsule's three
        // rings along -X into the prop the body got inside, and print the
        // nearest steep face each ring sees. `feet` is the prop's own floor, so
        // no fall explains the answer.
        let diag = modd
            .iter()
            .find(|d| (d.position[0] + 8989.1).abs() < 0.2 && (d.position[1] - 556.3).abs() < 0.2)
            .expect("the prop the body got inside");
        let (px, py) = (diag.position[0], diag.position[1]);
        let feet = p.ground(px, py, f32::INFINITY).map_or(0.0, |(z, _)| z);
        println!(
            "scan {} prop z={:.2} floor={feet:.2} rings={:.2},{:.2},{:.2}",
            diag.model.rsplit('\\').next().unwrap_or(""),
            diag.position[2],
            feet + CAPSULE_RADIUS,
            feet + 1.0,
            feet + CAPSULE_HEIGHT - CAPSULE_RADIUS
        );
        for s in 0..18 {
            let off = 1.7 - s as f32 * 0.1;
            let (x, y) = (px - off, py);
            let mut row = format!("  x-off={off:.1} dist={:.2}", off);
            for k in 0..3 {
                let rz = feet
                    + CAPSULE_RADIUS
                    + (CAPSULE_HEIGHT - 2.0 * CAPSULE_RADIUS) * (k as f32 / 2.0);
                let t = [x, y, rz];
                let mut dmin = f32::MAX;
                let mut ncnt = 0usize;
                p.any_tri_near(t, |tr| {
                    if tr.n[2].abs() >= GROUND_COS {
                        return false;
                    }
                    let top = tr.v[0][2].max(tr.v[1][2]).max(tr.v[2][2]);
                    if top <= feet + STEP_UP_HEIGHT {
                        return false;
                    }
                    let q = closest_on_tri(t, tr);
                    let dd = [t[0] - q[0], t[1] - q[1], t[2] - q[2]];
                    let r = (dd[0] * dd[0] + dd[1] * dd[1] + dd[2] * dd[2]).sqrt();
                    if r < 1.0 {
                        ncnt += 1;
                    }
                    if r < dmin {
                        dmin = r;
                    }
                    false
                });
                row.push_str(&format!(
                    " | z{:.2} near={:.2} faces<1yd={} wall={} ride={}",
                    rz,
                    dmin,
                    ncnt,
                    p.wall_normal(x, y, feet, 1.0, 0.0).is_some(),
                    p.hit_steep(t, CAPSULE_RADIUS, feet),
                ));
            }
            println!("{row}");
        }

        // Per model: placements in this tile and the hull's triangle count. The
        // ones with no hull are the ones the body walks through, so this names
        // the models a report of "no collision on the trees" is really about.
        let mut census: HashMap<String, (usize, usize, usize)> = HashMap::new();
        for d in &modd {
            if Player::tile_of(d.position[0], d.position[1]) != k {
                continue;
            }
            let name = d
                .model
                .rsplit('\\')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            let tris = p
                .hulls
                .get(&d.model)
                .and_then(|h| h.as_ref())
                .map_or(0, |h| h.indices.len() / 3);
            let e = census.entry(name).or_insert((0, 0, 0));
            e.0 += 1;
            e.1 = e.1.max(tris);
            if tris == 0 {
                e.2 += 1;
            }
        }
        let mut rows: Vec<_> = census.iter().collect();
        rows.sort_by_key(|(n, (c, t, _))| (std::cmp::Reverse(*c), *t, (*n).clone()));
        for (n, (c, t, bare)) in rows.iter().take(30) {
            println!("  x{c:>4} hull={t:>3} no-hull={bare} {n}");
        }
        let trees: Vec<_> = rows
            .iter()
            .filter(|(n, _)| n.contains("tree") || n.contains("bush") || n.contains("fence"))
            .collect();
        println!("  tree/bush/fence models: {}", trees.len());
        for (n, (c, t, _)) in trees.iter().take(20) {
            println!("    x{c:>4} hull={t:>3} {n}");
        }

        // The walk itself, one tick at a time: what the body's own wall test
        // answers at its own feet, and where the feet actually are.
        p.set_server_pose([px - 6.0, py, feet], 0.0);
        p.grounded = true;
        p.input.forward = 1.0;
        for i in 0..120 {
            p.ensure_tiles(&w.archives);
            p.ensure_wmo(&mut w.chain, &mut cache);
            let d = [p.pos[0] - px, p.pos[1] - py];
            let dist = (d[0] * d[0] + d[1] * d[1]).sqrt();
            let wn = p.wall_normal(p.pos[0] + 0.12, p.pos[1], p.pos[2], 1.0, 0.0);
            p.tick(1.0 / 60.0);
            if dist < 3.0 {
                println!(
                    "  t{i:>3} ({:.2},{:.2}) z={:.2} dist={dist:.2} grounded={} vel={:.2},{:.2} \
                     wall@dest={wn:?} ride={} step={:?}",
                    p.pos[0],
                    p.pos[1],
                    p.pos[2],
                    p.grounded,
                    p.vel[0],
                    p.vel[1],
                    p.destination_ride(p.pos[0] + 0.12, p.pos[1]),
                    p.step_up_landing(p.pos[0] + 0.12, p.pos[1], 1.0, 0.0),
                );
            }
        }
        p.input.forward = 0.0;
        assert!(!modd.is_empty(), "the city WMO must place its own props");
        assert!(
            stopped > 0,
            "a city prop with a hull must stop the body, {hulled} hulled and none did"
        );
        crate::bn_shutdown(w);
    }

    /// The logged fall south of Goldshire (`run_qm24.txt`): the body walked
    /// into Crystal Lake, kept walking its bed under the surface, met the
    /// rising far shore where no floor answered above the feet and dropped out
    /// of the map. The swim latch must carry it instead: from the logged
    /// north-shore heartbeat at (-9404.8, -114.1) the body swims the logged
    /// heading, wades out on the far bank and never leaves the surface.
    #[test]
    fn swimming_carries_the_body_across_crystal_lake() {
        let data = benilla_formats::wow_data_or_skip!();
        let mut archives = Vec::new();
        for e in std::fs::read_dir(&data).expect("data dir").flatten() {
            let path = e.path();
            if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mpq"))
            {
                if let Ok(a) = benilla_mpq::Archive::open(&path) {
                    archives.push(a);
                }
            }
        }
        assert!(!archives.is_empty(), "the install's MPQs open");
        let mut chain = benilla_formats::Chain::open(&data).ok();
        let mut cache = HashMap::new();

        let mut p = Player::new("Azeroth", -9404.8, -114.1);
        p.pos = [-9404.8, -114.1, 57.9];
        p.grounded = true;
        p.last_ground = p.pos;
        for _ in 0..9 {
            p.ensure_tiles(&archives);
        }
        p.input.forward = 1.0;
        p.yaw = (-148.9f32 + 114.1).atan2(-9392.8f32 + 9404.8);
        p.model_yaw = p.yaw;

        let mut swim_ticks = 0;
        let mut min_z = f32::INFINITY;
        for _ in 0..1200 {
            p.ensure_tiles(&archives);
            p.ensure_wmo(&mut chain, &mut cache);
            p.tick(1.0 / 60.0);
            if p.swimming {
                swim_ticks += 1;
            }
            min_z = min_z.min(p.pos[2]);
            if let (Some(t), true) = (p.terrain_z(p.pos[0], p.pos[1]), p.grounded) {
                assert!(
                    p.pos[2] >= t - 0.05,
                    "feet under the terrain at ({:.1},{:.1}): {:.2} < {:.2}",
                    p.pos[0],
                    p.pos[1],
                    p.pos[2],
                    t
                );
            }
        }
        println!("crystal lake: {swim_ticks} swim ticks, min z {min_z:.2}");
        assert!(swim_ticks > 60, "the crossing is a swim, not a bed walk");
        assert!(min_z > 55.0, "the body never sinks toward the void");
        assert!(p.pos[1] < -150.0, "the far shore is reached");
        assert!(p.grounded, "and the body walks out onto it");
    }

    /// Brown Horse (spell 458, `SpellVisual` 1703): the precast kit holds
    /// UseStandingLoop 123 for the whole cast and the cast kit plays
    /// SpellCastOmni 54 once at the GO (`0x60f34c`). The ids are the shipped
    /// `SpellVisualKit.AnimID`s, so a data rebuild that moves them fails here.
    #[test]
    fn brown_horse_cast_holds_the_precast_clip_and_releases_the_cast_kit() {
        let data = benilla_formats::wow_data_or_skip!();
        let dir = std::ffi::CString::new(data.to_string_lossy().as_bytes()).expect("data path");
        let w = crate::bn_init(dir.as_ptr());
        assert!(!w.is_null(), "bn_init");
        // SAFETY: the handle bn_init returned, freed at the end.
        let kit = resolve_cast_kit(unsafe { &mut *w }, 458)
            .expect("the install's tables")
            .expect("Brown Horse's SpellVisual");
        assert_eq!(kit.hold, Some(123), "the precast kit's UseStandingLoop");
        assert_eq!(kit.release, Some(54), "the cast kit's SpellCastOmni");
        // The plain mount's kits name no effect slot, so the GO hangs nothing.
        assert!(kit.release_fx.is_empty(), "Brown Horse's cast kit is bare");
        crate::bn_shutdown(w);
    }

    /// Felsteed (spell 5784): the cast kit's hand slots 0x15 and 0x16 name the
    /// summon orb (`Spells\Summon_PreCast_Hand.mdx`, `SpellVisualEffectName`
    /// 170), the model the GO spawns on the caster's hands (`0x60edf0`). The
    /// middle layer resolves it to the `.m2` path the host's reader opens.
    #[test]
    fn felsteed_cast_kit_carries_the_hand_orb() {
        let data = benilla_formats::wow_data_or_skip!();
        let dir = std::ffi::CString::new(data.to_string_lossy().as_bytes()).expect("data path");
        let w = crate::bn_init(dir.as_ptr());
        assert!(!w.is_null(), "bn_init");
        // SAFETY: the handle bn_init returned, freed at the end.
        let kit = resolve_cast_kit(unsafe { &mut *w }, 5784)
            .expect("the install's tables")
            .expect("Felsteed's SpellVisual");
        let slots: Vec<(u16, &str)> = kit
            .release_fx
            .iter()
            .map(|(tag, path)| (*tag, path.as_str()))
            .collect();
        assert_eq!(
            slots,
            vec![
                (0x13, "Spells\\SummonPet_Cast_Impact_Base.m2"),
                (0x15, "Spells\\Summon_PreCast_Hand.m2"),
                (0x16, "Spells\\Summon_PreCast_Hand.m2"),
            ],
            "the base slot then the two hands, in kit-slot order"
        );
        crate::bn_shutdown(w);
    }

    /// The reference's trace is one-sided (`0x632700`): a wall the travel does
    /// not enter - beside it, or behind it - is no barrier, and the slide
    /// carries the body along it. The direction-blind test held any body whose
    /// destination lay inside the capsule's radius of any face, which is what
    /// stalled walking along the Trade District bevel.
    #[test]
    fn a_wall_beside_the_travel_does_not_hold_it() {
        use std::f32::consts::{FRAC_PI_2, PI};
        let mut p = player_on_flat();
        let (tx, ty) = Player::tile_of(p.pos[0], p.pos[1]);
        // A +X-facing wall 0.3 yd west of the start, four yards tall.
        let wall = Tri::new(
            [PROFILE_X0 - 0.3, -804.0, 0.0],
            [PROFILE_X0 - 0.3, -796.0, 0.0],
            [PROFILE_X0 - 0.3, -804.0, 4.0],
        );
        let (x0, y0, x1, y1) = TileCol::wmo_span(tx, ty, &wall);
        let col = p.tiles.get_mut(&(tx, ty)).unwrap();
        for ly in y0..=y1 {
            for lx in x0..=x1 {
                col.wmo_cells[(ly * WMO_GRID + lx) as usize].push(wall);
            }
        }
        // Only a face before the body is a wall.
        assert!(p.wall_normal(PROFILE_X0, -800.0, 0.0, 1.0, 0.0).is_none());
        assert!(p.wall_normal(PROFILE_X0, -800.0, 0.0, 0.0, 1.0).is_none());
        assert!(p.wall_normal(PROFILE_X0, -800.0, 0.0, -1.0, 0.0).is_some());

        let walk = |p: &mut Player, yaw: f32, frames: usize, from_x: f32| {
            p.pos = [from_x, -800.0, 0.0];
            p.vel = [0.0; 3];
            p.grounded = true;
            p.last_ground = p.pos;
            p.yaw = yaw;
            p.model_yaw = yaw;
            p.input.forward = 1.0;
            p.input.strafe = 0.0;
            let start = [p.pos[0], p.pos[1]];
            for _ in 0..frames {
                p.tick(1.0 / 60.0);
            }
            p.input.forward = 0.0;
            (p.pos[0] - start[0], p.pos[1] - start[1])
        };
        // A body already overlapping a face is the graze the reference drops
        // (`one_sided::behind_the_band`), so the into-the-wall walk starts
        // clear of the capsule and proves the stop on the way in.
        let (dx, dy) = walk(&mut p, PI, 30, PROFILE_X0 + 0.2);
        assert!(
            dx > -0.2 && dx < -0.1 && dy.abs() < 1.0e-3,
            "walking into the wall stops short: ({dx:.3}, {dy:.3})"
        );
        let (dx, dy) = walk(&mut p, FRAC_PI_2, 30, PROFILE_X0);
        assert!(
            dy > 3.0 && dx.abs() < 0.02,
            "along the wall the walk moves: ({dx:.3}, {dy:.3})"
        );
        let (dx, dy) = walk(&mut p, 0.0, 30, PROFILE_X0);
        assert!(
            dx > 3.0 && dy.abs() < 0.02,
            "away from it too: ({dx:.3}, {dy:.3})"
        );
    }

    /// 45° 逼近一面平墙、然后贴着它滑：胶囊中心轴到墙面平面的水平距离全程不得
    /// 小于半径。进了半径以内，one-sided 扫掠对任何带闭合分量的方向都回 dist 0，
    /// 身体就再也出不来（上游 `MoverSession` 同样出不来——它没有脱出）。
    #[test]
    fn a_diagonal_slide_stays_outside_the_wall() {
        let mut p = player_on_flat();
        let (tx, ty) = Player::tile_of(p.pos[0], p.pos[1]);
        let cx = PROFILE_X0 + 20.0;
        let cy = -750.0;
        let west = [
            Tri::new([cx, cy - 20.0, 0.0], [cx, cy, 0.0], [cx, cy - 20.0, 4.0]),
            Tri::new([cx, cy, 0.0], [cx, cy, 4.0], [cx, cy - 20.0, 4.0]),
        ];
        let col = p.tiles.get_mut(&(tx, ty)).unwrap();
        for t in west.iter() {
            let (x0, y0, x1, y1) = TileCol::wmo_span(tx, ty, t);
            for ly in y0..=y1 {
                for lx in x0..=x1 {
                    col.wmo_cells[(ly * WMO_GRID + lx) as usize].push(*t);
                }
            }
        }
        let d = 1.0f32 / 2.0f32.sqrt();
        let step = 0.05f32;
        p.pos = [cx + 2.0, cy - 2.0, 0.0];
        p.grounded = true;
        p.last_ground = p.pos;
        let mut min_gap = f32::MAX;
        for i in 0..220 {
            let gap = p.pos[0] - cx;
            min_gap = min_gap.min(gap);
            let c = p.sweep_wall_contact(p.pos, -d, -d, step);
            let moved = p.horizontal_step([-d * step, -d * step]);
            if i < 6 || i >= 214 || gap < CAPSULE_RADIUS + 0.05 {
                println!(
                    "TRACE {i:3} gap={gap:.4} contact={:?} moved={} pos=({:.4} {:.4})",
                    c.map(|c| (c.dist, c.n)),
                    moved,
                    p.pos[0],
                    p.pos[1]
                );
            }
        }
        println!(
            "DIAG min_gap={min_gap:.4} radius={CAPSULE_RADIUS} skin={SKIN_WIDTH} \
             want at least {CAPSULE_RADIUS}"
        );
        assert!(
            min_gap >= CAPSULE_RADIUS - 1.0e-3,
            "the slide drove {diff:.3} yd inside the wall",
            diff = CAPSULE_RADIUS - min_gap
        );
    }

    /// 屋内护栏（用户报"屋内护栏硬挤能穿过去"）：x=RX 处一块竖直薄板，顶到
    /// `STEP_UP_HEIGHT` 之上一点，两面都朝外。参考律里没有高度豁免这回事：sweep
    /// 报出这块面，能不能过去由台阶认证说了算——护栏背后是地面，不是能达到面顶的
    /// 落点，所以它不通。（旧律把 `top <= feet + STEP_UP_HEIGHT` 的面直接当不存在，
    /// 身体就贴着护栏穿过去了，而 BNLEAK 用的是同一条豁免，所以漏检 frames=0。）
    #[test]
    fn a_railing_is_a_wall_the_body_does_not_walk_through() {
        let mut p = player_on_flat();
        let (tx, ty) = Player::tile_of(p.pos[0], p.pos[1]);
        let rx = PROFILE_X0 + 10.0;
        let (ya, yb) = (-770.0f32, -730.0f32);
        let top = STEP_UP_HEIGHT + 0.1;
        let faces = [
            // 朝 -X 的一面：挡住向东。
            Tri::new([rx, ya, 0.0], [rx, ya, top], [rx, yb, 0.0]),
            Tri::new([rx, yb, 0.0], [rx, ya, top], [rx, yb, top]),
            // 朝 +X 的一面：挡住向西。
            Tri::new([rx, ya, 0.0], [rx, yb, 0.0], [rx, ya, top]),
            Tri::new([rx, yb, top], [rx, ya, top], [rx, yb, 0.0]),
        ];
        for t in faces.iter() {
            assert!(t.n[2].abs() < GROUND_COS, "the rail is a steep face");
        }
        let col = p.tiles.get_mut(&(tx, ty)).unwrap();
        for t in faces.iter() {
            let (x0, y0, x1, y1) = TileCol::wmo_span(tx, ty, t);
            for ly in y0..=y1 {
                for lx in x0..=x1 {
                    col.wmo_cells[(ly * WMO_GRID + lx) as usize].push(*t);
                }
            }
        }
        for (dirx, tag) in [(1.0f32, "east"), (-1.0f32, "west")] {
            p.pos = [rx - 3.0 * dirx, (ya + yb) * 0.5, 0.0];
            p.grounded = true;
            p.last_ground = p.pos;
            for _ in 0..200 {
                if !p.horizontal_step([dirx * 0.05, 0.0]) {
                    break;
                }
            }
            let gap = (p.pos[0] - rx).abs();
            println!(
                "RAIL {tag}: x={:.3} gap={:.3} (want stopped at ~{:.3}, never past)",
                p.pos[0],
                gap,
                CAPSULE_RADIUS + SKIN_WIDTH
            );
            assert!(
                (p.pos[0] - rx) * dirx <= 0.0,
                "walking {tag} crossed the railing plane at x={:.3}",
                p.pos[0]
            );
            assert!(
                gap <= CAPSULE_RADIUS + SKIN_WIDTH + 0.05,
                "walking {tag} stopped {gap:.2} yd short of the rail, not at its face"
            );
        }
    }

    /// 屋内西北墙角（用户报"接近墙角就卡，都不用到角"）：西墙平面 x=CX（法线 +X，
    /// 朝房内）、北墙平面 y=CY（法线 -Y，朝房内），两面在 (CX, CY) 垂直相交，
    /// 房间是 x > CX 且 y < CY 的那个象限。
    ///
    /// 期望（benilla `one_sided::move_and_slide` 的语义）：贴着一面墙走向角点，
    /// 身体一路滑到距该墙平面一个胶囊半径处、并在距另一面墙同样距离上停下，
    /// 停点离角点 ≈ r + skin ≈ 0.353 yd，不是提前几码停死。
    #[test]
    fn an_indoor_corner_is_slid_into_not_blocked_early() {
        let mut p = player_on_flat();
        let (tx, ty) = Player::tile_of(p.pos[0], p.pos[1]);
        let cx = PROFILE_X0 + 20.0;
        let cy = -750.0;
        let west = [
            Tri::new([cx, cy - 20.0, 0.0], [cx, cy, 0.0], [cx, cy - 20.0, 4.0]),
            Tri::new([cx, cy, 0.0], [cx, cy, 4.0], [cx, cy - 20.0, 4.0]),
        ];
        let north = [
            Tri::new([cx, cy, 0.0], [cx + 20.0, cy, 0.0], [cx, cy, 4.0]),
            Tri::new([cx + 20.0, cy, 0.0], [cx + 20.0, cy, 4.0], [cx, cy, 4.0]),
        ];
        for t in west.iter().chain(north.iter()) {
            assert!(
                t.n[2].abs() < GROUND_COS && t.v[0][2].max(t.v[1][2]).max(t.v[2][2]) > 3.0,
                "wall face n={:?}",
                t.n
            );
        }
        // 西墙朝 +X、北墙朝 -Y（都是朝房内的一面），否则 one-sided 直接放过。
        assert_eq!(west[0].n, [1.0, 0.0, 0.0], "west wall faces the room");
        assert_eq!(north[0].n, [0.0, -1.0, 0.0], "north wall faces the room");
        let col = p.tiles.get_mut(&(tx, ty)).unwrap();
        for t in west.iter().chain(north.iter()) {
            let (x0, y0, x1, y1) = TileCol::wmo_span(tx, ty, t);
            for ly in y0..=y1 {
                for lx in x0..=x1 {
                    col.wmo_cells[(ly * WMO_GRID + lx) as usize].push(*t);
                }
            }
        }
        assert!(
            p.ground(cx + 5.0, cy - 5.0, f32::MAX)
                .is_some_and(|(z, _)| z.abs() < 0.05),
            "the room has a floor"
        );

        let r_plus = CAPSULE_RADIUS + SKIN_WIDTH;
        // 一步的水平推进（mover 每帧的就是这个），将身体从房内推向角点。
        let mut nudge = |p: &mut Player, from: [f32; 2], dir: [f32; 2]| -> [f32; 2] {
            p.pos = [from[0], from[1], 0.0];
            p.grounded = true;
            p.last_ground = p.pos;
            for _ in 0..400 {
                if !p.horizontal_step([dir[0] * 0.05, dir[1] * 0.05]) {
                    break;
                }
            }
            p.pos = [p.pos[0], p.pos[1], 0.0];
            [p.pos[0], p.pos[1]]
        };
        // 沿北墙向西（-X）走：贴墙、走向角点。
        let at = nudge(&mut p, [cx + 8.0, cy - CAPSULE_RADIUS], [-1.0, 0.0]);
        println!(
            "CORNER along-north: gap_west_wall={:.3} gap_north_wall={:.3} (want ~{:.3})",
            at[0] - cx,
            cy - at[1],
            r_plus
        );
        // 沿西墙向南（-Y）走：贴墙、走向角点。
        let at = nudge(&mut p, [cx + CAPSULE_RADIUS, cy - 8.0], [0.0, -1.0]);
        println!(
            "CORNER along-west:  gap_west_wall={:.3} gap_north_wall={:.3} (want ~{:.3})",
            at[0] - cx,
            cy - at[1],
            r_plus
        );
        // 斜着走向角点（西北 45°）。
        let d = 1.0f32 / 2.0f32.sqrt();
        let at = nudge(&mut p, [cx + 6.0, cy - 6.0], [-d, -d]);
        println!(
            "CORNER diagonal:    gap_west_wall={:.3} gap_north_wall={:.3} dist_to_apex={:.3}",
            at[0] - cx,
            cy - at[1],
            ((at[0] - cx).powi(2) + (at[1] - cy).powi(2)).sqrt()
        );

        // 角点前 1 yd：16 个方向各推一步，报"能动多少"。全 0 就是用户说的卡死。
        let spots = [
            [cx + 1.0, cy - 1.0],
            [cx + 1.6, cy - 1.6],
            [cx + 2.4, cy - 2.4],
        ];
        for sp in spots {
            let mut line = format!(
                "CORNER hold @({:.2}, {:.2}) (gap {:.2}/{:.2}):",
                sp[0] - cx,
                cy - sp[1],
                sp[0] - cx,
                cy - sp[1]
            );
            for k in 0..16 {
                let a = std::f32::consts::TAU * (k as f32 / 16.0);
                let moved = nudge(&mut p, sp, [a.cos(), a.sin()]);
                let travel = ((moved[0] - sp[0]).powi(2) + (moved[1] - sp[1]).powi(2)).sqrt();
                if travel < 0.2 {
                    line.push_str(&format!(" {:.0}°={:.2}", a.to_degrees(), travel));
                }
            }
            println!("{line}");
        }
    }

    /// 同一件事，跑在真实几何上：`specs/collision-sweep/stuck_spots.csv` 记下的
    /// 狮王之傲旅店室内点 (-9471.08, 28.04, 56.34)，用户报"西北墙之间接近墙角就卡"。
    /// 这里只做测量：报点周围的墙面孔、以及 16 个朝向各跑 2 s 的行程/净位移。
    #[test]
    fn the_reported_indoor_corner_is_measured_not_held() {
        let data = benilla_formats::wow_data_or_skip!();
        let mut archives = Vec::new();
        for e in std::fs::read_dir(&data).expect("data dir").flatten() {
            let path = e.path();
            if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mpq"))
            {
                if let Ok(a) = benilla_mpq::Archive::open(&path) {
                    archives.push(a);
                }
            }
        }
        assert!(!archives.is_empty(), "the install's MPQs open");
        let mut chain = benilla_formats::Chain::open(&data).ok();
        let mut cache = HashMap::new();
        let (x0, y0, z0) = (-9471.08f32, 28.04f32, 56.34f32);
        let mut p = Player::new("Azeroth", x0, y0);
        p.pos = [x0, y0, z0];
        p.grounded = true;
        p.last_ground = p.pos;
        for _ in 0..9 {
            p.ensure_tiles(&archives);
        }
        let k = Player::tile_of(x0, y0);
        for _ in 0..4000 {
            p.ensure_wmo(&mut chain, &mut cache);
            if p.tiles
                .get(&k)
                .is_some_and(|t| t.wmo_ready && t.doodad_next >= t.doodads.len())
            {
                break;
            }
        }
        // 报点所在那一层的地板：从报点上方一个台阶高度向下问，不是从天空向下问
        // （`f32::MAX` 回答的是屋顶，那一层四面皆空，测不出任何东西）。
        let Some((floor, ny)) = p.ground(x0, y0, z0 + STEP_UP_HEIGHT) else {
            println!("INNCORNER: no floor at the reported spot");
            return;
        };
        println!(
            "INNCORNER: floor {floor:.2} ny {ny:.3} wmo_ready {}",
            p.tiles.get(&k).is_some_and(|t| t.wmo_ready)
        );

        // 身体那一截高度上的竖直面：墙面的法线、重心与到报点的水平距离。
        let mut faces: Vec<Tri> = Vec::new();
        p.any_tri_near([x0, y0, floor + 1.0], |t| {
            if t.n[2].abs() < GROUND_COS {
                let top = t.v[0][2].max(t.v[1][2]).max(t.v[2][2]);
                let bot = t.v[0][2].min(t.v[1][2]).min(t.v[2][2]);
                if top > floor + STEP_UP_HEIGHT && bot < floor + CAPSULE_HEIGHT {
                    faces.push(*t);
                }
            }
            false
        });
        faces.sort_by(|a, b| {
            let d = |t: &Tri| {
                let c = [
                    (t.v[0][0] + t.v[1][0] + t.v[2][0]) / 3.0,
                    (t.v[0][1] + t.v[1][1] + t.v[2][1]) / 3.0,
                ];
                ((c[0] - x0).powi(2) + (c[1] - y0).powi(2)).sqrt()
            };
            d(a).partial_cmp(&d(b)).unwrap()
        });
        println!("INNCORNER: {} upright faces around the spot", faces.len());
        for t in faces.iter().take(10) {
            let c = [
                (t.v[0][0] + t.v[1][0] + t.v[2][0]) / 3.0,
                (t.v[0][1] + t.v[1][1] + t.v[2][1]) / 3.0,
            ];
            println!(
                "INNCORNER:   face n ({:+.2},{:+.2},{:+.2}) at ({:.2},{:.2}) gap {:.2} z {:.2}..{:.2}",
                t.n[0],
                t.n[1],
                t.n[2],
                c[0],
                c[1],
                ((c[0] - x0).powi(2) + (c[1] - y0).powi(2)).sqrt(),
                t.v[0][2].min(t.v[1][2]).min(t.v[2][2]),
                t.v[0][2].max(t.v[1][2]).max(t.v[2][2]),
            );
        }

        // 整段 mover：跑 2 s，报累计行程与净位移。贴墙走向角点应当一路滑动到底，
        // 净位移接近 0 而行程也接近 0 就是"接近墙角就卡"。
        println!("INNCORNER: === run 2 s in each of 16 headings from the spot ===");
        for q in 0..16 {
            let a = std::f32::consts::TAU * (q as f32 / 16.0);
            p.pos = [x0, y0, floor];
            p.vel = [0.0; 3];
            p.grounded = true;
            p.last_ground = p.pos;
            p.yaw = a;
            p.model_yaw = a;
            p.input.forward = 1.0;
            p.input.strafe = 0.0;
            let mut travel = 0.0f32;
            for _ in 0..120 {
                let before = [p.pos[0], p.pos[1]];
                p.ensure_wmo(&mut chain, &mut cache);
                p.tick(1.0 / 60.0);
                travel += ((p.pos[0] - before[0]).powi(2) + (p.pos[1] - before[1]).powi(2)).sqrt();
            }
            println!(
                "INNCORNER: {:>5.0}deg travel {travel:>6.2} net ({:>6.2},{:>6.2}) z {:.2}",
                a.to_degrees(),
                p.pos[0] - x0,
                p.pos[1] - y0,
                p.pos[2],
            );
        }
        p.input.forward = 0.0;
    }

    /// 2026-11-10 用户报"每走一步都感觉搁脚"，重点是室内。先离线归因：把三个真实
    /// 落脚点（旅店层 -9471.92 24.93、上线站立列 -9467.28 24.35、实机 leak 列
    /// -9500.00 50.00）都先落稳成 grounded，再各 8 个朝向走 3 s，逐帧问四个判据——
    /// 求解器有没有把水平速度整条清零（`horizontal_step` 返回 false 的那条路）、是否
    /// 在空中、墙扫掠答了什么、地板是否否决整步。只读，不改求解行为。
    #[test]
    #[ignore = "needs the installed 1.12.1 data"]
    fn the_sticky_walk_south_names_the_branch_that_eats_it() {
        let data = benilla_formats::wow_data_or_skip!();
        let mut archives = Vec::new();
        for e in std::fs::read_dir(&data).expect("data dir").flatten() {
            let path = e.path();
            if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mpq"))
            {
                if let Ok(a) = benilla_mpq::Archive::open(&path) {
                    archives.push(a);
                }
            }
        }
        assert!(!archives.is_empty(), "the install's MPQs open");
        let mut chain = benilla_formats::Chain::open(&data).ok();
        let mut cache = HashMap::new();
        let mut p = Player::new("Azeroth", -9471.92, 24.93);
        // (label, x, y, drop-from-z) - the three columns the live reports use.
        let spots: [(&str, f32, f32, f32); 3] = [
            ("inn", -9471.92, 24.93, 61.41),
            ("login", -9467.28, 24.35, 60.0),
            ("leak", -9500.00, 50.00, 82.0),
        ];
        let dt = 1.0f32 / 60.0;
        let want = RUN_SPEED * WALK_RATIO * dt;
        for (label, x, y, z0) in spots {
            p.pos = [x, y, z0];
            for _ in 0..9 {
                p.ensure_tiles(&archives);
            }
            let k = Player::tile_of(x, y);
            for _ in 0..4000 {
                p.ensure_wmo(&mut chain, &mut cache);
                if p.tiles.get(&k).is_some_and(|t| t.wmo_ready) {
                    break;
                }
            }
            // Settle: no input, fall until the resolver says the feet are on a
            // floor. Every heading then starts from a grounded pose, which is
            // the state the player is actually in - not from a teleport in the
            // air, which is what the first live number was measuring.
            p.vel = [0.0; 3];
            p.grounded = false;
            p.input = Input::default();
            p.input.walk = true;
            let mut fell = 0usize;
            for _ in 0..900 {
                p.ensure_wmo(&mut chain, &mut cache);
                p.tick(dt);
                fell += 1;
                if p.grounded {
                    break;
                }
            }
            let settled = p.pos;
            println!(
                "STICKCASE {label} settled=({:.3},{:.3},{:.3}) after {fell} ticks",
                settled[0], settled[1], settled[2]
            );
            for q in 0..8 {
                let a = std::f32::consts::TAU * (q as f32 / 8.0);
                let (fx, fy) = (a.cos(), a.sin());
                p.pos = [settled[0], settled[1], settled[2]];
                p.vel = [0.0; 3];
                p.grounded = true;
                p.last_ground = p.pos;
                p.yaw = a;
                p.model_yaw = a;
                p.input = Input::default();
                p.input.walk = true;
                p.input.forward = 1.0;
                let mut travel = 0.0f32;
                let mut slow = 0usize;
                let mut zeroed = 0usize;
                let mut air = 0usize;
                let mut wall = 0usize;
                let mut floored = 0usize;
                let mut none = 0usize;
                for i in 0..180 {
                    let before = [p.pos[0], p.pos[1]];
                    let bpos = p.pos;
                    let c = p.sweep_wall_contact(bpos, fx, fy, want);
                    let fb = p.floor_blocks(before[0] + fx * want, before[1] + fy * want, fx, fy);
                    p.ensure_wmo(&mut chain, &mut cache);
                    p.tick(dt);
                    let d =
                        ((p.pos[0] - before[0]).powi(2) + (p.pos[1] - before[1]).powi(2)).sqrt();
                    travel += d;
                    if d >= want * 0.6 {
                        continue;
                    }
                    slow += 1;
                    // Independent flags, not a chain: the frame that freezes the
                    // body can answer both, and which one is the cause is the
                    // question this probe exists to settle.
                    let still = p.vel[0] == 0.0 && p.vel[1] == 0.0;
                    if still {
                        zeroed += 1;
                    }
                    if !p.grounded {
                        air += 1;
                    }
                    if c.is_some() {
                        wall += 1;
                    }
                    if fb {
                        floored += 1;
                    }
                    if still && c.is_none() && !fb && p.grounded {
                        none += 1;
                    }
                    if slow <= 10 {
                        println!(
                            "STICK {label} {q} i={i:3} d={d:.4} want={want:.4} \
                             pos=({:.3},{:.3},{:.3}) vel=({:.2},{:.2},{:.2}) g={} \
                             contact={:?} floor_blocks={} ground=({:?},{:?}) terrain={:?}",
                            p.pos[0],
                            p.pos[1],
                            p.pos[2],
                            p.vel[0],
                            p.vel[1],
                            p.vel[2],
                            p.grounded,
                            c.map(|c| (c.dist, c.n, c.top)),
                            fb,
                            p.ground(
                                before[0] + fx * want,
                                before[1] + fy * want,
                                bpos[2] + STEP_UP_HEIGHT
                            ),
                            p.ground(before[0] + fx * want, before[1] + fy * want, f32::MAX),
                            p.terrain_z(before[0] + fx * want, before[1] + fy * want),
                        );
                    }
                }
                println!(
                    "STICKHDR {label} {:>4.0}deg travel {travel:.2} yd / 3 s \
                     (free {:.2}) slow {slow}/180 zeroed {zeroed} air {air} wall {wall} \
                     floor-veto {floored} none {none} end=({:.2},{:.2},{:.2})",
                    a.to_degrees(),
                    want * 180.0,
                    p.pos[0],
                    p.pos[1],
                    p.pos[2],
                );
            }
        }
        p.input = Input::default();
    }

    /// 真实几何上的"走进去"普查：在狮王之傲旅店那层（logged 卡死点 -9471.92, 24.93,
    /// 61.41 周围）的 13×13 网格里取**起点本身就自由**的落脚点（轴距 > 半径 + 贴面余量；
    /// logged 那个点自己已经在墙里，从它起步只能证明出不来，不能证明怎么进去的），每格
    /// 8 个朝向各走 2 s。三条判据按参考律分开，不许合并：
    /// - `pinned`：某格 8 个朝向全部走不到自由值的 25%。这才是玩家说的"卡死"，assert 它
    ///   为 0。单个朝向撞墙不动不是失败——参考律同样不许穿墙。
    /// - `pressed`：轴距比一步行程更贴近面（胶囊皮嵌进面 > 一步）。原装扫掠在 TOI 停，
    ///   贴合与一步以内的嵌入是正常接触，所以这条只报数不 assert。
    /// - `crossed`：`capsule_tri_closest` 报 inside，即胶囊**中轴**与三角形相交——身体
    ///   真的穿到了面的另一侧。与朝向无关的几何穿墙，assert 它为 0。
    /// 之前这版用 3×3 网格 + `|floor - 61.41| <= 1.0`，筛到只剩一个已在墙里的点，
    /// runs=0 让 assert 靠"什么都没测"通过；也用 `gap < 半径` 当穿墙，把 69/1128 行的
    /// 正常贴合（gap 0.30-0.333 = 半径本身）报成穿墙。
    #[test]
    #[ignore = "needs the installed 1.12.1 data"]
    fn walking_indoors_never_wedges_the_capsule_inside_a_wall() {
        let data = benilla_formats::wow_data_or_skip!();
        let mut archives = Vec::new();
        for e in std::fs::read_dir(&data).expect("data dir").flatten() {
            let path = e.path();
            if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mpq"))
            {
                if let Ok(a) = benilla_mpq::Archive::open(&path) {
                    archives.push(a);
                }
            }
        }
        let mut chain = benilla_formats::Chain::open(&data).ok();
        let mut cache = HashMap::new();
        let (kx, ky, kz) = (-9471.92f32, 24.93f32, 61.41f32);
        let mut p = Player::new("Azeroth", kx, ky);
        p.pos = [kx, ky, kz];
        p.grounded = true;
        p.last_ground = p.pos;
        for _ in 0..9 {
            p.ensure_tiles(&archives);
        }
        for _ in 0..4000 {
            p.ensure_wmo(&mut chain, &mut cache);
            if p.tiles
                .get(&Player::tile_of(kx, ky))
                .is_some_and(|t| t.wmo_ready)
            {
                break;
            }
        }
        // 胶囊轴到"它当作墙的面"的真实 3D 间隙，用的就是扫掠自己那套判据（|n.z| 小于
        // 地面阈值、面顶高于台阶高度、面底低于头顶），距离取 `capsule_tri_closest` 的
        // 轴-面最短段：小于半径 = 胶囊已经和这面重叠，也就是"身体在墙里"。之前那版量的是
        // 面重心处的平面距离，会把"轴在面旁边"误报成间隙。
        let axis_gap = |p: &Player, feet: [f32; 3]| -> Option<f32> {
            let mut best: Option<f32> = None;
            let a = [feet[0], feet[1], feet[2] + CAPSULE_RADIUS];
            let b = [feet[0], feet[1], feet[2] + CAPSULE_HEIGHT - CAPSULE_RADIUS];
            p.any_tri_near([feet[0], feet[1], feet[2] + CAPSULE_HEIGHT * 0.5], |t| {
                if t.n[2].abs() >= GROUND_COS {
                    return false;
                }
                let top = t.v[0][2].max(t.v[1][2]).max(t.v[2][2]);
                let bot = t.v[0][2].min(t.v[1][2]).min(t.v[2][2]);
                if top <= feet[2] + STEP_UP_HEIGHT || bot >= feet[2] + CAPSULE_HEIGHT {
                    return false;
                }
                let (ap, sp, inside) = capsule_tri_closest(a, b, t);
                let d = if inside {
                    0.0
                } else {
                    let dx = sp[0] - ap[0];
                    let dy = sp[1] - ap[1];
                    let dz = sp[2] - ap[2];
                    (dx * dx + dy * dy + dz * dz).sqrt()
                };
                if best.is_none_or(|cur| d < cur) {
                    best = Some(d);
                }
                false
            });
            best
        };
        let dt = 1.0f32 / 60.0;
        let frames = 120usize;
        let free = RUN_SPEED * WALK_RATIO * dt * frames as f32;
        let step = RUN_SPEED * WALK_RATIO * dt;
        let mut runs = 0usize;
        let mut skipped = 0usize;
        let mut cells = 0usize;
        let mut slow_rows = 0usize;
        let mut pinned = 0usize;
        let mut pressed = 0usize;
        let mut crossed = 0usize;
        // 落脚点用 FALSEWALL 普查那一套：13×13、每 2 码、地面由这层自己给。之前这里
        // 用 `|floor - 61.41| <= 1.0` 把网格筛到只剩一个已经在墙里的点，runs=0，两条
        // assert 就靠"什么都没测"通过了——一条不量任何东西的门不是门。
        for ix in 0..13 {
            for iy in 0..13 {
                let x = kx - 12.0 + ix as f32 * 2.0;
                let y = ky - 12.0 + iy as f32 * 2.0;
                let Some((floor, _)) = p.ground(x, y, kz + STEP_UP_HEIGHT) else {
                    continue;
                };
                // 起点必须是求解器自己认为"自由"的姿态：logged 的那个点本身已经在墙里
                // （轴距 0.017），从它起步走冻结了只能说明它出不来，不能说明身体是怎么
                // 进去的。
                p.pos = [x, y, floor];
                p.vel = [0.0; 3];
                p.grounded = true;
                p.last_ground = p.pos;
                if axis_gap(&p, p.pos).is_some_and(|g| g <= CAPSULE_RADIUS + SKIN_WIDTH) {
                    skipped += 1;
                    continue;
                }
                cells += 1;
                let mut travels = [0.0f32; 8];
                for q in 0..8 {
                    let a = std::f32::consts::TAU * (q as f32 / 8.0);
                    p.pos = [x, y, floor];
                    p.vel = [0.0; 3];
                    p.grounded = true;
                    p.last_ground = p.pos;
                    p.yaw = a;
                    p.model_yaw = a;
                    p.input = Input::default();
                    p.input.walk = true;
                    p.input.forward = 1.0;
                    let mut travel = 0.0f32;
                    let mut min_gap = f32::MAX;
                    let mut enter_at = usize::MAX;
                    let mut enter_dz = 0.0f32;
                    let mut crossed_row = false;
                    let mut prev = p.pos;
                    runs += 1;
                    // 2 s 走 5 码：够看出"这格能不能走"，又不至于把整层的邻格都测进
                    // 别的落脚点里（那是 FALSEWALL 普查的活）。
                    for i in 0..frames {
                        p.ensure_wmo(&mut chain, &mut cache);
                        p.tick(dt);
                        travel +=
                            ((p.pos[0] - prev[0]).powi(2) + (p.pos[1] - prev[1]).powi(2)).sqrt();
                        if i % 5 == 4 {
                            if let Some(g) = axis_gap(&p, p.pos) {
                                if g < min_gap {
                                    min_gap = g;
                                }
                                // `capsule_tri_closest` 报 inside 时距离就是 0：胶囊的中轴
                                // 线段和这张面相交了，也就是身体真的穿到了面的另一侧。这条
                                // 判据与面的朝向无关，是几何意义上的"穿墙"，不是贴面。
                                if g <= 0.0 {
                                    crossed_row = true;
                                }
                                // 报出来的门槛 = 一步行程：原装扫掠在 TOI 停，一步之内到达
                                // 的贴合是正常接触；比一步还深才是可见的嵌面。
                                if g < CAPSULE_RADIUS - step && enter_at == usize::MAX {
                                    enter_at = i;
                                    enter_dz = p.pos[2] - prev[2];
                                }
                            }
                        }
                        prev = p.pos;
                    }
                    p.input = Input::default();
                    travels[q] = travel;
                    if crossed_row {
                        crossed += 1;
                    }
                    if enter_at != usize::MAX {
                        pressed += 1;
                        println!(
                            "WALKIN press ({:.2},{:.2}) {:>4.0}deg frame {enter_at}/{frames} \
                             dz={enter_dz:+.3} gap {min_gap:.3} (r {CAPSULE_RADIUS:.3}, 一步 \
                             {step:.3}) travel {travel:.2} / free {free:.2} end=({:.2},{:.2},{:.2})",
                            x,
                            y,
                            a.to_degrees(),
                            p.pos[0],
                            p.pos[1],
                            p.pos[2],
                        );
                    }
                    if travel < free * 0.25 {
                        slow_rows += 1;
                    }
                }
                // 判据是整格画像，不是单行：单个朝向撞墙不动是参考律自己的结论，8 个
                // 朝向一起不动才是"卡死"。
                let still = travels.iter().filter(|t| **t < free * 0.25).count();
                if still == 8 {
                    pinned += 1;
                    println!(
                        "WALKIN PIN ({:.2},{:.2},{:.2}) travel [{}] / free {free:.2}",
                        x,
                        y,
                        floor,
                        travels
                            .iter()
                            .map(|t| format!("{t:.2}"))
                            .collect::<Vec<_>>()
                            .join(" ")
                    );
                }
            }
        }
        println!(
            "WALKIN cells={cells} runs={runs} skipped-not-free={skipped} slow-rows={slow_rows} \
             pressed>1step={pressed} axis-through-a-face={crossed} pinned={pinned}"
        );
        assert!(
            cells >= 20,
            "the grid found only {cells} free indoor cells: this gate is measuring nothing"
        );
        assert_eq!(
            crossed, 0,
            "a walk that starts free must never put its axis through a wall face"
        );
        assert_eq!(
            pinned, 0,
            "a cell that starts free must have at least one heading that walks out"
        );
    }

    /// 室内自由落脚点的**朝向画像**普查：每格 8 个朝向各走 45 帧，记录每格的位移。
    /// 出厂道（`MoverSession::step`）上的冻结行要么合法要么是真钉死，判据不是单行
    /// travel，而是同格其它朝向：只有 1-3 个朝向不动 = 撞在那面墙上是正确的（参考律
    /// 也不许穿墙），8 个朝向全部 travel 0 = 这格把身体吃住了，才是玩家说的"卡死"。
    /// 逐帧的接触与近处面判据只在钉死格打印，且那部分是 ffi 自写扫掠的复写视图，用
    /// 来认脸（哪面几何挡着），不能当作求解器的分支证据。
    #[test]
    #[ignore = "needs the installed 1.12.1 data"]
    fn free_starts_name_the_false_wall() {
        let data = benilla_formats::wow_data_or_skip!();
        let mut archives = Vec::new();
        for e in std::fs::read_dir(&data).expect("data dir").flatten() {
            let path = e.path();
            if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mpq"))
            {
                if let Ok(a) = benilla_mpq::Archive::open(&path) {
                    archives.push(a);
                }
            }
        }
        let mut chain = benilla_formats::Chain::open(&data).ok();
        let mut cache = HashMap::new();
        let (kx, ky, kz) = (-9471.92f32, 24.93f32, 61.41f32);
        let mut p = Player::new("Azeroth", kx, ky);
        p.pos = [kx, ky, kz];
        p.grounded = true;
        p.last_ground = p.pos;
        for _ in 0..9 {
            p.ensure_tiles(&archives);
        }
        for _ in 0..4000 {
            p.ensure_wmo(&mut chain, &mut cache);
            if p.tiles
                .get(&Player::tile_of(kx, ky))
                .is_some_and(|t| t.wmo_ready)
            {
                break;
            }
        }
        let axis_gap = |p: &Player, feet: [f32; 3]| -> Option<f32> {
            let mut best: Option<f32> = None;
            let a = [feet[0], feet[1], feet[2] + CAPSULE_RADIUS];
            let b = [feet[0], feet[1], feet[2] + CAPSULE_HEIGHT - CAPSULE_RADIUS];
            p.any_tri_near([feet[0], feet[1], feet[2] + CAPSULE_HEIGHT * 0.5], |t| {
                if t.n[2].abs() >= GROUND_COS {
                    return false;
                }
                let top = t.v[0][2].max(t.v[1][2]).max(t.v[2][2]);
                let bot = t.v[0][2].min(t.v[1][2]).min(t.v[2][2]);
                if top <= feet[2] + STEP_UP_HEIGHT || bot >= feet[2] + CAPSULE_HEIGHT {
                    return false;
                }
                let (ap, sp, inside) = capsule_tri_closest(a, b, t);
                let d = if inside {
                    0.0
                } else {
                    let dx = sp[0] - ap[0];
                    let dy = sp[1] - ap[1];
                    let dz = sp[2] - ap[2];
                    (dx * dx + dy * dy + dz * dz).sqrt()
                };
                if best.is_none_or(|cur| d < cur) {
                    best = Some(d);
                }
                false
            });
            best
        };
        // 起点：这层里身体自己认为自由的格子（轴距 > 半径 + 贴面余量）。
        let mut spots: Vec<[f32; 3]> = Vec::new();
        for ix in 0..13 {
            for iy in 0..13 {
                let x = kx - 12.0 + ix as f32 * 2.0;
                let y = ky - 12.0 + iy as f32 * 2.0;
                let Some((floor, _)) = p.ground(x, y, kz + STEP_UP_HEIGHT) else {
                    continue;
                };
                p.pos = [x, y, floor];
                if axis_gap(&p, p.pos).is_some_and(|g| g <= CAPSULE_RADIUS + SKIN_WIDTH) {
                    continue;
                }
                spots.push([x, y, floor]);
            }
        }
        println!("FALSEWALL free={}", spots.len());
        // 普查跟出厂默认的那条道走：`COLLISION_SOLVER` 不在这里改写。
        let dt = 1.0f32 / 60.0;
        let step = RUN_SPEED * dt;
        let mut rows = 0usize;
        let mut frozen = 0usize;
        let mut hist = [0usize; 6];
        // 每格"不动的朝向数"分布：1=单面墙，2-3=墙角，4-7=夹缝，8=任何朝向都走不了。
        let mut still_hist = [0usize; 5];
        let mut pinned = 0usize;
        for s in &spots {
            let mut dumps = 0usize;
            // 一个格子的 8 个朝向要一起看才分得清"合法的正墙停车"和"钉死"：只有
            // 一个朝向走不动、转 45° 就走 = 撞墙；多个朝向一起不动 = 楔子。
            let mut travels = [0.0f32; 8];
            let mut detail: Vec<String> = Vec::new();
            for q in 0..8 {
                let a = std::f32::consts::TAU * (q as f32 / 8.0);
                let (dirx, diry) = (a.cos(), a.sin());
                let mut buf: Vec<String> = Vec::new();
                let mut travel = 0.0f32;
                let seat = |p: &mut Player| {
                    p.pos = *s;
                    p.vel = [0.0; 3];
                    p.grounded = true;
                    p.last_ground = *s;
                    p.yaw = a;
                    p.model_yaw = a;
                    p.input = Input::default();
                    p.input.forward = 1.0;
                };
                seat(&mut p);
                for f in 0..45 {
                    p.ensure_wmo(&mut chain, &mut cache);
                    let hit = p.sweep_wall_contact(p.pos, dirx, diry, step);
                    let pre = p.pos;
                    let fb = p.floor_blocks(pre[0] + dirx * step, pre[1] + diry * step, dirx, diry);
                    p.tick(dt);
                    let moved = ((p.pos[0] - pre[0]).powi(2) + (p.pos[1] - pre[1]).powi(2)).sqrt();
                    travel += moved;
                    if f < 4 {
                        buf.push(format!(
                            "FW f={f} pos=({:.2},{:.2},{:.2}) dir=({:+.3},{:+.3}) step={step:.4} \
                             hit={} moved={moved:.5} fb={} gap={:?}",
                            pre[0],
                            pre[1],
                            pre[2],
                            dirx,
                            diry,
                            match &hit {
                                Some(c) => format!(
                                    "dist={:.4} n=({:+.3},{:+.3}) top={:.2}",
                                    c.dist, c.n[0], c.n[1], c.top
                                ),
                                None => "none".to_string(),
                            },
                            fb,
                            axis_gap(&p, pre).map(|g| (g * 1000.0).round() / 1000.0),
                        ));
                        // 参考律在贴面上把速度投影一次后按切向再扫一遍；这里把那条
                        // 切向逃逸单独扫出来，看它是被同一面还是别的面吃掉的。
                        if let Some(c) = hit {
                            let dn = dirx * c.n[0] + diry * c.n[1];
                            let (t2x, t2y) = (dirx - dn * c.n[0], diry - dn * c.n[1]);
                            let l2 = (t2x * t2x + t2y * t2y).sqrt();
                            let esc = if l2 > 1.0e-6 {
                                p.sweep_wall_contact(pre, t2x / l2, t2y / l2, step * l2)
                                    .map(|e| {
                                        format!(
                                            "dist={:.4} n=({:+.3},{:+.3}) top={:.2}",
                                            e.dist, e.n[0], e.n[1], e.top
                                        )
                                    })
                                    .unwrap_or_else(|| "none".to_string())
                            } else {
                                "tangent~0".to_string()
                            };
                            buf.push(format!("FW   slide len={l2:.4} hit={esc}"));
                        }
                        // 扫掠对每张近处面的判据，逐条抄自 `sweep_wall_contact` 的闸门。
                        let feet = pre;
                        let aa = [feet[0], feet[1], feet[2] + CAPSULE_RADIUS];
                        let bb = [feet[0], feet[1], feet[2] + CAPSULE_HEIGHT - CAPSULE_RADIUS];
                        let mut faces: Vec<(f32, String)> = Vec::new();
                        p.any_tri_near([feet[0], feet[1], feet[2] + CAPSULE_HEIGHT * 0.5], |t| {
                            let top = t.v[0][2].max(t.v[1][2]).max(t.v[2][2]);
                            let bot = t.v[0][2].min(t.v[1][2]).min(t.v[2][2]);
                            if t.n[2].abs() >= GROUND_COS {
                                return false;
                            }
                            if top <= feet[2] + STEP_UP_HEIGHT {
                                return false;
                            }
                            let hl = (t.n[0] * t.n[0] + t.n[1] * t.n[1]).sqrt();
                            if hl < 1.0e-6 {
                                return false;
                            }
                            let n2 = [t.n[0] / hl, t.n[1] / hl];
                            let (ap, sp, inside) = capsule_tri_closest(aa, bb, t);
                            let dx = sp[0] - ap[0];
                            let dy = sp[1] - ap[1];
                            let dz = sp[2] - ap[2];
                            let gap = (dx * dx + dy * dy + dz * dz).sqrt();
                            if gap > 1.0 && !inside {
                                return false;
                            }
                            let along = dx * dirx + dy * diry;
                            let closing = -(n2[0] * dirx + n2[1] * diry);
                            let h = (dx * dx + dy * dy).sqrt();
                            let lead = ap[0] * dirx + ap[1] * diry + CAPSULE_RADIUS;
                            let ahead =
                                t.v.iter()
                                    .fold(f32::MIN, |m, v| m.max(v[0] * dirx + v[1] * diry - lead));
                            let kind = if n2[0] * dirx + n2[1] * diry > -FACE_FACING_EPS {
                                "BACK"
                            } else if inside {
                                "INSIDE"
                            } else if gap < CAPSULE_RADIUS {
                                if ahead >= -BACKFACE_BAND {
                                    "TOUCH0"
                                } else {
                                    "NEARNO"
                                }
                            } else if along <= 0.0 {
                                "BEHIND"
                            } else if closing <= 1.0e-4 {
                                "PARALLEL"
                            } else {
                                "REACH"
                            };
                            // 排序键 = 扫掠真正会取到的 reach；被闸门吃掉的排到最后。
                            let key = match kind {
                                "TOUCH0" | "INSIDE" => -1.0,
                                "BACK" | "NEARNO" | "BEHIND" | "PARALLEL" => f32::MAX,
                                _ => ((gap - CAPSULE_RADIUS) / closing).min(along),
                            };
                            faces.push((
                                key,
                                format!(
                                    "    n=({:+.3},{:+.3},{:+.3}) z=[{:.2},{:.2}] head={:.2} \
                                     gap={:.4} h={:.4} dz={:+.4} along={:+.3} clos={:+.3} \
                                     ahead={:+.4} reach={key} {kind}",
                                    t.n[0],
                                    t.n[1],
                                    t.n[2],
                                    bot,
                                    top,
                                    feet[2] + CAPSULE_HEIGHT,
                                    gap,
                                    h,
                                    dz,
                                    along,
                                    closing,
                                    ahead,
                                ),
                            ));
                            false
                        });
                        faces.sort_by(|a, b| a.0.total_cmp(&b.0));
                        buf.extend(faces.into_iter().map(|(_, s)| s).take(8));
                    }
                }
                p.input = Input::default();
                rows += 1;
                travels[q] = travel;
                // 速度分布：把"完全冻结"之外的整体降速也量出来，胶感是分布而不是计数。
                let ratio = travel / (RUN_SPEED * dt * 45.0);
                hist[if ratio < 0.05 {
                    0
                } else if ratio < 0.25 {
                    1
                } else if ratio < 0.5 {
                    2
                } else if ratio < 0.75 {
                    3
                } else if ratio < 0.95 {
                    4
                } else {
                    5
                }] += 1;
                if travel < 0.05 {
                    frozen += 1;
                    if dumps < 8 {
                        dumps += 1;
                        detail.push(format!(
                            "FALSEWALL frozen ({:.2},{:.2},{:.2}) {:>4.0}deg travel {travel:.3}",
                            s[0],
                            s[1],
                            s[2],
                            a.to_degrees()
                        ));
                        detail.extend(buf.drain(..));
                    }
                }
            }
            let still = travels.iter().filter(|t| **t < 0.05).count();
            let best = travels.iter().fold(0.0f32, |m, &t| m.max(t));
            if still > 0 {
                let bucket = match still {
                    1 => 0,
                    2 => 1,
                    3 => 2,
                    8 => 4,
                    _ => 3,
                };
                still_hist[bucket] += 1;
                println!(
                    "FALSEWALL profile ({:.2},{:.2},{:.2}) still={still}/8 best={best:.2} {} {}",
                    s[0],
                    s[1],
                    s[2],
                    if still == 8 {
                        "PIN-NOTHING-MOVES"
                    } else {
                        "walls-around"
                    },
                    travels
                        .iter()
                        .map(|t| format!("{t:.2}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                );
                if still == 8 {
                    pinned += 1;
                    for line in &detail {
                        println!("{line}");
                    }
                }
            }
        }
        println!(
            "FALSEWALL rows={rows} frozen={frozen} hist <5%={} 5-25%={} 25-50%={} 50-75%={} \
             75-95%={} >=95%={} | spots={} 有不动朝向的格={} 钉死={} still 分布 1格={} 2格={} \
             3格={} 4-7格={} 8格={}",
            hist[0],
            hist[1],
            hist[2],
            hist[3],
            hist[4],
            hist[5],
            spots.len(),
            still_hist.iter().sum::<usize>(),
            pinned,
            still_hist[0],
            still_hist[1],
            still_hist[2],
            still_hist[3],
            still_hist[4],
        );
    }

    /// One run, both solvers, two open questions. `bn.CollisionSolver` 1 was
    /// retired on a 1.5-2.3 s/frame measurement taken before `install` was
    /// signature-gated, so that number has to be re-taken where the cost is a
    /// number and not an eyeball. And the reported wall-corner freeze has only
    /// ever been reproduced from a pose that is already inside geometry, where
    /// both solvers hold by the reference's own law (its resolver has no
    /// push-out): a walk that STARTS free is the state the player is actually in.
    #[test]
    #[ignore = "needs the installed 1.12.1 data"]
    fn mover_parity_and_frame_cost() {
        let data = benilla_formats::wow_data_or_skip!();
        let mut archives = Vec::new();
        for e in std::fs::read_dir(&data).expect("data dir").flatten() {
            let path = e.path();
            if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mpq"))
            {
                if let Ok(a) = benilla_mpq::Archive::open(&path) {
                    archives.push(a);
                }
            }
        }
        let mut chain = benilla_formats::Chain::open(&data).ok();
        let mut cache = HashMap::new();
        let (kx, ky, kz) = (-9471.92f32, 24.93f32, 61.41f32);
        let mut p = Player::new("Azeroth", kx, ky);
        p.pos = [kx, ky, kz];
        p.grounded = true;
        p.last_ground = p.pos;
        for _ in 0..9 {
            p.ensure_tiles(&archives);
        }
        for _ in 0..4000 {
            p.ensure_wmo(&mut chain, &mut cache);
            if p.tiles
                .get(&Player::tile_of(kx, ky))
                .is_some_and(|t| t.wmo_ready)
            {
                break;
            }
        }
        // True closest distance from the capsule's axis to a face. The plane
        // distance measured through a triangle's centroid reads small for any
        // face whose plane merely passes near the body, which is why the first
        // census found 0 free spots of 81.
        let tri_dist = |q: [f32; 3], t: &Tri| -> f32 {
            let [a, b, c] = t.v;
            let sub = |u: [f32; 3], v: [f32; 3]| [u[0] - v[0], u[1] - v[1], u[2] - v[2]];
            let dot = |u: [f32; 3], v: [f32; 3]| u[0] * v[0] + u[1] * v[1] + u[2] * v[2];
            let ab = sub(b, a);
            let ac = sub(c, a);
            let ap = sub(q, a);
            let d1 = dot(ab, ap);
            let d2 = dot(ac, ap);
            if d1 <= 0.0 && d2 <= 0.0 {
                return dot(ap, ap).sqrt();
            }
            let bp = sub(q, b);
            let d3 = dot(ab, bp);
            let d4 = dot(ac, bp);
            if d3 >= 0.0 && d4 <= d3 {
                return dot(bp, bp).sqrt();
            }
            let cp = sub(q, c);
            let d5 = dot(ab, cp);
            let d6 = dot(ac, cp);
            if d6 >= 0.0 && d5 <= d6 {
                return dot(cp, cp).sqrt();
            }
            let vc = d1 * d4 - d3 * d2;
            if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
                let v = d1 / (d1 - d3);
                let e = sub(q, [a[0] + v * ab[0], a[1] + v * ab[1], a[2] + v * ab[2]]);
                return dot(e, e).sqrt();
            }
            let vb = d5 * d2 - d1 * d6;
            if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
                let w = d2 / (d2 - d6);
                let e = sub(q, [a[0] + w * ac[0], a[1] + w * ac[1], a[2] + w * ac[2]]);
                return dot(e, e).sqrt();
            }
            let va = d3 * d6 - d5 * d4;
            if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
                let w = (d4 - d3) / ((d4 - d3) + (d5 - d6));
                let e = sub(
                    q,
                    [
                        b[0] + w * (c[0] - b[0]),
                        b[1] + w * (c[1] - b[1]),
                        b[2] + w * (c[2] - b[2]),
                    ],
                );
                return dot(e, e).sqrt();
            }
            let hl = (t.n[0] * t.n[0] + t.n[1] * t.n[1] + t.n[2] * t.n[2]).max(1.0e-9);
            (dot(t.n, ap) / hl).abs()
        };
        let wall_gap = |p: &Player, feet: [f32; 3]| -> Option<f32> {
            let mut best: Option<f32> = None;
            p.any_tri_near([feet[0], feet[1], feet[2] + CAPSULE_HEIGHT * 0.5], |t| {
                if t.n[2].abs() >= GROUND_COS {
                    return false;
                }
                let top = t.v[0][2].max(t.v[1][2]).max(t.v[2][2]);
                let bot = t.v[0][2].min(t.v[1][2]).min(t.v[2][2]);
                if top <= feet[2] + STEP_UP_HEIGHT || bot >= feet[2] + CAPSULE_HEIGHT {
                    return false;
                }
                let mut d = f32::MAX;
                for i in 0..5 {
                    let z = feet[2]
                        + CAPSULE_RADIUS
                        + i as f32 * 0.25 * (CAPSULE_HEIGHT - 2.0 * CAPSULE_RADIUS);
                    d = d.min(tri_dist([feet[0], feet[1], z], t));
                }
                if best.is_none_or(|b| d < b) {
                    best = Some(d);
                }
                false
            });
            best
        };
        // A start the capsule is standing in, with no face closer than the
        // capsule's own radius plus the cast skin: not already inside geometry.
        let free_spot = |p: &Player, x: f32, y: f32| -> Option<[f32; 3]> {
            let (floor, _) = p.ground(x, y, kz + STEP_UP_HEIGHT)?;
            match wall_gap(p, [x, y, floor]) {
                None => Some([x, y, floor]),
                Some(g) if g > CAPSULE_RADIUS + SKIN_WIDTH => Some([x, y, floor]),
                Some(_) => None,
            }
        };
        let prev = COLLISION_SOLVER.load(Ordering::Relaxed);

        const FRAMES: usize = 600;
        let spot = free_spot(&p, kx, ky).unwrap_or([kx, ky, kz]);
        let mut install_ms = 0.0f64;
        let mut mover_worst_ms = 0.0f64;
        for mover in [false, true] {
            COLLISION_SOLVER.store(mover, Ordering::Relaxed);
            p.pos = spot;
            p.vel = [0.0; 3];
            p.grounded = true;
            p.last_ground = spot;
            p.yaw = 0.0;
            p.model_yaw = 0.0;
            p.input.forward = 1.0;
            p.input.strafe = 0.0;
            if mover {
                let t = std::time::Instant::now();
                p.rebuild_mover_world();
                install_ms = t.elapsed().as_secs_f64() * 1.0e3;
            }
            let mut sum = 0.0f64;
            let mut worst = 0.0f64;
            for _ in 0..FRAMES {
                let t = std::time::Instant::now();
                p.ensure_wmo(&mut chain, &mut cache);
                p.tick(1.0 / 60.0);
                let ms = t.elapsed().as_secs_f64() * 1.0e3;
                sum += ms;
                worst = worst.max(ms);
            }
            if mover {
                mover_worst_ms = worst;
            }
            println!(
                "COST solver={:>5} install={install_ms:>7.1}ms avg {:>7.3}ms worst {:>7.3}ms \
                 net ({:>7.2},{:>7.2}) z {:.2}",
                if mover { "mover" } else { "ffi" },
                sum / FRAMES as f64,
                worst,
                p.pos[0] - spot[0],
                p.pos[1] - spot[1],
                p.pos[2],
            );
        }

        let mut spots: Vec<[f32; 3]> = Vec::new();
        let mut no_floor = 0usize;
        let mut inside = 0usize;
        for ix in 0..13 {
            for iy in 0..13 {
                let x = kx - 12.0 + ix as f32 * 2.0;
                let y = ky - 12.0 + iy as f32 * 2.0;
                match free_spot(&p, x, y) {
                    Some(s) => spots.push(s),
                    None => {
                        if p.ground(x, y, kz + STEP_UP_HEIGHT).is_none() {
                            no_floor += 1;
                        } else {
                            inside += 1;
                        }
                    }
                }
            }
        }
        println!(
            "PARITY grid=169 free={} no_floor={no_floor} inside={inside}",
            spots.len()
        );
        let mut walk = |p: &mut Player, s: [f32; 3], a: f32, mover: bool| -> (f32, u64) {
            COLLISION_SOLVER.store(mover, Ordering::Relaxed);
            let lane = usize::from(mover);
            let held0 = HOLD_FRAMES[lane].load(Ordering::Relaxed);
            p.pos = s;
            p.vel = [0.0; 3];
            p.grounded = true;
            p.last_ground = s;
            p.yaw = a;
            p.model_yaw = a;
            p.input.forward = 1.0;
            p.input.strafe = 0.0;
            let mut travel = 0.0f32;
            for _ in 0..45 {
                let before = [p.pos[0], p.pos[1]];
                p.ensure_wmo(&mut chain, &mut cache);
                p.tick(1.0 / 60.0);
                travel += ((p.pos[0] - before[0]).powi(2) + (p.pos[1] - before[1]).powi(2)).sqrt();
            }
            p.input.forward = 0.0;
            (travel, HOLD_FRAMES[lane].load(Ordering::Relaxed) - held0)
        };
        let mut rows = 0usize;
        let mut ffi_blocked = 0usize;
        let mut mover_blocked = 0usize;
        let mut ffi_held = 0usize;
        let mut mover_held = 0usize;
        for s in &spots {
            for q in 0..8 {
                let a = std::f32::consts::TAU * (q as f32 / 8.0);
                let (ffi, ffi_h) = walk(&mut p, *s, a, false);
                let (mover, mover_h) = walk(&mut p, *s, a, true);
                rows += 1;
                let f_frozen = ffi < 0.05;
                let m_frozen = mover < 0.05;
                if f_frozen {
                    if ffi_h > 0 {
                        ffi_held += 1;
                    } else {
                        ffi_blocked += 1;
                    }
                }
                if m_frozen {
                    if mover_h > 0 {
                        mover_held += 1;
                    } else {
                        mover_blocked += 1;
                    }
                }
                if f_frozen != m_frozen || (f_frozen && ffi_h != mover_h) {
                    println!(
                        "PARITY diff ({:.2},{:.2},{:.2}) {:>4.0}deg ffi={ffi:.3}/hold{ffi_h} \
                         mover={mover:.3}/hold{mover_h}",
                        s[0],
                        s[1],
                        s[2],
                        a.to_degrees()
                    );
                }
            }
        }
        COLLISION_SOLVER.store(prev, Ordering::Relaxed);
        println!(
            "PARITY free={} rows={rows} ffi: blocked={ffi_blocked} held={ffi_held} | \
             mover: blocked={mover_blocked} held={mover_held} | mover_worst={mover_worst_ms:.3}ms",
            spots.len()
        );
        assert!(
            mover_worst_ms < 40.0,
            "benilla's mover costs {mover_worst_ms:.3} ms on the worst frame of {FRAMES}"
        );
        assert_eq!(
            mover_blocked, 0,
            "benilla's own mover was stopped by a face in {mover_blocked} of {rows} \
             walks that start free (hold frames excluded)"
        );
    }

    /// A beam's underside is a ceiling: the one-sided downward probe (`0x632700`)
    /// never answers a downward-facing face as a floor, and a jump's head stops
    /// on it instead of the body standing on the beam. The reported lock - jumping
    /// on a stair under a beam left the body wedged inside the wall - was the
    /// orientation-blind floor read putting the feet on the beam.
    #[test]
    fn a_beam_over_the_head_is_a_ceiling_and_never_a_floor() {
        let mut p = player_on_flat();
        let floor = p.pos[2];
        let (tx, ty) = Player::tile_of(p.pos[0], p.pos[1]);
        let beam_z = floor + 3.0;
        let beam = Tri::new(
            [PROFILE_X0 - 2.0, -802.0, beam_z],
            [PROFILE_X0 - 2.0, -798.0, beam_z],
            [PROFILE_X0 + 2.0, -802.0, beam_z],
        );
        assert!(beam.n[2] < 0.0, "the beam is wound downward");
        let (x0, y0, x1, y1) = TileCol::wmo_span(tx, ty, &beam);
        let col = p.tiles.get_mut(&(tx, ty)).unwrap();
        for ly in y0..=y1 {
            for lx in x0..=x1 {
                col.wmo_cells[(ly * WMO_GRID + lx) as usize].push(beam);
            }
        }
        assert!(
            p.ground(PROFILE_X0, -800.0, f32::MAX)
                .is_some_and(|(z, _)| (z - floor).abs() < 1.0e-3),
            "the beam is no floor"
        );
        assert_eq!(p.ceiling(PROFILE_X0, -800.0, floor + 0.05), Some(beam_z));

        let clamp = beam_z - CAPSULE_HEIGHT;
        p.input.jump = true;
        p.tick(1.0 / 60.0);
        p.input.jump = false;
        let mut apex = floor;
        for _ in 0..240 {
            p.tick(1.0 / 60.0);
            apex = apex.max(p.pos[2]);
            // 站着的高度容差要盖过 benilla 的落地间隙：空中分类用 `LAND_PROBE = 0.05`
            // （`benilla-app/src/player/state.rs:95`），cast 再留 `SKIN_WIDTH = 0.02`
            // （`state.rs:115`），静止时贴地 snap 只够到 `STEP_SNAP_SLACK = 1/36`
            // （`state.rs:73`、`mover.rs:520`），所以落地静止在
            // `0.0694 - 0.0278 = 0.0416`；合法上界是 `LAND_PROBE + SKIN_WIDTH = 0.07`。
            // 梁在 `floor + 3.0`，0.071 的容差不会漏判"站在梁上"。
            assert!(
                !(p.grounded && p.pos[2] > floor + 0.071),
                "the body must never stand on the beam: z={}",
                p.pos[2]
            );
        }
        assert!(
            (apex - clamp).abs() < 0.05,
            "the head stops at the beam: apex {apex:.3} vs {clamp:.3}"
        );
        assert!(p.grounded, "and the body lands");
        // 落地不回到精确的地面：benilla 的落点分类 `LAND_PROBE = 0.05`
        // （`state.rs:95`）+ cast 的 `SKIN_WIDTH = 0.02`（`state.rs:115`），snap 只补
        // `STEP_SNAP_SLACK = 1/36`（`state.rs:73`），`mover.rs:571-573` 也写明落地会
        // "留一个 SKIN_WIDTH 的栖高"。实测 0.0416，合法上界 `0.05 + 0.02 = 0.07`。
        assert!(
            (p.pos[2] - floor).abs() < 0.071,
            "back on the floor: {}",
            p.pos[2]
        );
    }

    /// The reported Trade District stall at (-8625.03, 656.25, 100.57): a
    /// Stormwind WMO bevel lies inside the capsule's radius of the spot, and
    /// the direction-blind wall test held the body in all sixteen headings
    /// (0.00 yd each). The ceiling 14 yd up also used to answer as "ground".
    /// With the one-sided trace and the slide the pavement is walked.
    #[test]
    fn the_reported_trade_district_pavement_is_walked_not_held() {
        let data = benilla_formats::wow_data_or_skip!();
        let mut archives = Vec::new();
        for e in std::fs::read_dir(&data).expect("data dir").flatten() {
            let path = e.path();
            if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mpq"))
            {
                if let Ok(a) = benilla_mpq::Archive::open(&path) {
                    archives.push(a);
                }
            }
        }
        assert!(!archives.is_empty(), "the install's MPQs open");
        let mut chain = benilla_formats::Chain::open(&data).ok();
        let mut cache = HashMap::new();
        let (x0, y0, z0) = (-8625.03f32, 656.25f32, 100.57f32);
        let mut p = Player::new("Azeroth", x0, y0);
        p.pos = [x0, y0, z0];
        p.grounded = true;
        p.last_ground = p.pos;
        for _ in 0..9 {
            p.ensure_tiles(&archives);
        }
        let k = Player::tile_of(x0, y0);
        for _ in 0..4000 {
            p.ensure_wmo(&mut chain, &mut cache);
            if p.tiles
                .get(&k)
                .is_some_and(|t| t.wmo_ready && t.doodad_next >= t.doodads.len())
            {
                break;
            }
        }
        let (floor, ny) = p
            .ground(x0, y0, z0 + STEP_UP_HEIGHT)
            .expect("the pavement is a floor");
        assert!(ny >= GROUND_COS, "and standable: ny={ny}");
        assert!((floor - 99.7).abs() < 0.2, "pavement at {floor}");
        assert!(
            p.ceiling(x0, y0, floor + 0.05)
                .is_none_or(|c| c > floor + CAPSULE_HEIGHT),
            "nothing at the head here"
        );
        for yaw in [0.0f32, std::f32::consts::PI] {
            p.pos = [x0, y0, floor];
            p.vel = [0.0; 3];
            p.grounded = true;
            p.last_ground = p.pos;
            p.yaw = yaw;
            p.model_yaw = yaw;
            p.input.forward = 1.0;
            p.input.strafe = 0.0;
            let mut moved = 0.0f32;
            for _ in 0..120 {
                let before = [p.pos[0], p.pos[1]];
                p.ensure_wmo(&mut chain, &mut cache);
                p.tick(1.0 / 60.0);
                moved += ((p.pos[0] - before[0]).powi(2) + (p.pos[1] - before[1]).powi(2)).sqrt();
            }
            assert!(
                moved > 5.0,
                "yaw {yaw:.2}: the walk along the bevel must move (got {moved:.2} yd)"
            );
        }
        p.input.forward = 0.0;
    }

    /// The faces around the reported inn corner pose (`bn.Leak` start
    /// (-9473.92, 18.93, 56.96), where the live walk pins at 0.75 yd in seven of
    /// eight headings on both the old and the new mover): what the sweep answers
    /// per heading, and every face within the capsule's reach. Reads the geometry
    /// the body is standing in, so a stick is either a real wall or a false one.
    #[test]
    #[ignore = "geometry probe for the reported inn corner"]
    fn the_inn_corner_pose_lists_its_faces() {
        let data = benilla_formats::wow_data_or_skip!();
        let mut archives = Vec::new();
        for e in std::fs::read_dir(&data).expect("data dir").flatten() {
            let path = e.path();
            if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mpq"))
            {
                if let Ok(a) = benilla_mpq::Archive::open(&path) {
                    archives.push(a);
                }
            }
        }
        let mut chain = benilla_formats::Chain::open(&data).ok();
        let mut cache = HashMap::new();
        let (x0, y0, z0) = (-9473.92f32, 18.93f32, 56.96f32);
        let mut p = Player::new("Azeroth", x0, y0);
        p.pos = [x0, y0, z0];
        p.grounded = true;
        p.last_ground = p.pos;
        for _ in 0..9 {
            p.ensure_tiles(&archives);
        }
        let k = Player::tile_of(x0, y0);
        for _ in 0..6000 {
            p.ensure_wmo(&mut chain, &mut cache);
            if p.tiles
                .get(&k)
                .is_some_and(|t| t.wmo_ready && t.doodad_next >= t.doodads.len())
            {
                break;
            }
        }
        println!(
            "corner pose: ground={:?} ceiling={:?}",
            p.ground(x0, y0, z0 + STEP_UP_HEIGHT),
            p.ceiling(x0, y0, z0 + 0.05)
        );
        for yawdeg in [0, 45, 90, 135, 180, 225, 270, 315] {
            let yaw = yawdeg as f32 * std::f32::consts::PI / 180.0;
            let (dx, dy) = (yaw.cos(), yaw.sin());
            let hit = p
                .sweep_wall_contact(p.pos, dx, dy, 3.0)
                .map(|c| (c.dist, c.n, c.top));
            println!("yaw {yawdeg:3}: hit={hit:?}");
        }
        let mut seen = Vec::new();
        let a = [x0, y0, z0 + CAPSULE_RADIUS];
        let b = [x0, y0, z0 + CAPSULE_HEIGHT - CAPSULE_RADIUS];
        p.any_tri_near([x0, y0, z0 + CAPSULE_HEIGHT * 0.5], |t| {
            let (ap, sp, inside) = capsule_tri_closest(a, b, t);
            let gap = (sp[0] - ap[0]).hypot(sp[1] - ap[1]).hypot(sp[2] - ap[2]);
            if gap < CAPSULE_RADIUS + 0.5 {
                let top = t.v[0][2].max(t.v[1][2]).max(t.v[2][2]);
                let bot = t.v[0][2].min(t.v[1][2]).min(t.v[2][2]);
                seen.push((t.n, top, bot, gap, inside));
            }
            false
        });
        println!("{} faces within radius+0.5:", seen.len());
        for (n, top, bot, gap, inside) in seen {
            let (n0, n1, n2) = (n[0], n[1], n[2]);
            println!(
                "  n=({n0:6.2},{n1:6.2},{n2:6.2}) z=[{bot:6.2},{top:6.2}] gap={gap:5.3} {}",
                if inside { "INSIDE" } else { "" }
            );
        }
    }

    /// Approach-path probe for the reported inn corner: the body walks the
    /// same heading from six yards out, so an arm that pins before B is the
    /// user's C->B, and one that reaches B and stops there is geometry.
    #[test]
    #[ignore = "geometry probe for the reported inn corner"]
    fn the_inn_corner_approach_paths_do_not_pin() {
        let dir =
            std::ffi::CString::new(r"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data").unwrap();
        let w = crate::bn_init(dir.as_ptr());
        assert!(!w.is_null());
        let w = unsafe { &mut *w };
        let mut cache = HashMap::new();
        let b = [-9473.92f32, 18.93f32, 56.96f32];
        for swept in [true, false] {
            bn_player_swept_mover(u32::from(swept));
            println!("--- lane swept={swept} ---");
            for deg in [0, 45, 90, 135, 180, 225, 270, 315] {
                let yaw = deg as f32 * std::f32::consts::PI / 180.0;
                let (ux, uy) = (yaw.cos(), yaw.sin());
                let sx = b[0] - ux * 6.0;
                let sy = b[1] - uy * 6.0;
                let mut p = Player::new("Azeroth", sx, sy);
                p.ensure_tiles(&w.archives);
                let gz = match p.ground(sx, sy, b[2] + STEP_UP_HEIGHT) {
                    Some((z, nz)) if nz >= GROUND_COS => z,
                    _ => {
                        println!("heading {deg:3}: no walkable floor 6 yd back");
                        continue;
                    }
                };
                p.pos = [sx, sy, gz];
                p.grounded = true;
                p.last_ground = p.pos;
                p.yaw = yaw;
                p.input.forward = 1.0;
                let mut path = 0.0f32;
                let mut prev = p.pos;
                let mut trail = Vec::new();
                for i in 0..300 {
                    p.ensure_tiles(&w.archives);
                    p.ensure_wmo(&mut w.chain, &mut cache);
                    p.tick(1.0 / 60.0);
                    path += ((p.pos[0] - prev[0]).powi(2) + (p.pos[1] - prev[1]).powi(2)).sqrt();
                    prev = p.pos;
                    if i % 30 == 29 {
                        trail.push((
                            (i + 1) as f32 / 60.0,
                            p.pos[0],
                            p.pos[1],
                            ((p.pos[0] - b[0]).powi(2) + (p.pos[1] - b[1]).powi(2)).sqrt(),
                        ));
                    }
                }
                p.input.forward = 0.0;
                let end = p.pos;
                let db = ((end[0] - b[0]).powi(2) + (end[1] - b[1]).powi(2)).sqrt();
                let hit = p
                    .sweep_wall_contact(p.pos, ux, uy, 2.0)
                    .map(|c| (c.dist, c.n, c.top));
                println!(
                    "heading {deg:3}: path={path:5.2} end=({0:.2},{1:.2}) distB={db:5.2} hit={hit:?}",
                    end[0], end[1]
                );
                for (t, x, y, d) in trail {
                    println!("   {t:4.2}s ({0:.2},{1:.2}) d={d:5.2}", x, y);
                }
            }
        }
        bn_player_swept_mover(1);
        crate::bn_shutdown(w);
    }

    /// Room plan around the reported corner, read through the same sweep the
    /// mover uses: one glyph per half-yard cell for what blocks the body
    /// eastward and northward. `#` a face over 1.5 yd above that cell's floor,
    /// `-` a lower one (a rail), `.` free, ` ` no walkable floor.
    #[test]
    #[ignore = "geometry probe for the reported inn corner"]
    fn the_inn_room_plan_maps_its_blockers() {
        let dir =
            std::ffi::CString::new(r"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data").unwrap();
        let w = crate::bn_init(dir.as_ptr());
        assert!(!w.is_null());
        let w = unsafe { &mut *w };
        let mut cache = HashMap::new();
        let (cx, cy, cz) = (-9476.0f32, 19.0f32, 56.96f32);
        let mut p = Player::new("Azeroth", cx, cy);
        p.pos = [cx, cy, cz];
        p.grounded = true;
        p.last_ground = p.pos;
        for _ in 0..9 {
            p.ensure_tiles(&w.archives);
        }
        let k = Player::tile_of(cx, cy);
        for _ in 0..3000 {
            p.ensure_wmo(&mut w.chain, &mut cache);
        }
        let ready = p
            .tiles
            .get(&k)
            .is_some_and(|t| t.wmo_ready && t.doodad_next >= t.doodads.len());
        println!("corner tile ready: {ready}");
        for (lx, ly) in [(1.0f32, 0.0f32), (0.0, 1.0)] {
            println!("--- blocked going ({lx},{ly}) ---");
            for row in (0..41).rev() {
                let y = cy - 10.0 + row as f32 * 0.5;
                let mut line = String::new();
                for col in 0..41 {
                    let x = cx - 10.0 + col as f32 * 0.5;
                    let z = match p.ground(x, y, cz + STEP_UP_HEIGHT) {
                        Some((z, nz)) if nz >= GROUND_COS => z,
                        _ => {
                            line.push(' ');
                            continue;
                        }
                    };
                    match p.sweep_wall_contact([x, y, z], lx, ly, 0.5) {
                        None => line.push('.'),
                        Some(c) => line.push(if c.top - z > 1.5 { '#' } else { '-' }),
                    }
                }
                println!("y={y:8.2} {line}");
            }
        }
        crate::bn_shutdown(w);
    }

    /// The approach paths again, but handed to benilla's own `MoverSession`.
    /// It steps over the same triangles this file's sweep reads, so a cell
    /// where the two disagree is a law difference, not a data difference.
    #[test]
    #[ignore = "needs the installed 1.12.1 data"]
    fn the_inn_corner_approach_paths_run_upstream_too() {
        use crate::bn_init;
        COLLISION_SOLVER.store(true, Ordering::Relaxed);
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let dir =
                std::ffi::CString::new(r"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data").unwrap();
            let w = bn_init(dir.as_ptr());
            assert!(!w.is_null());
            let w = unsafe { &mut *w };
            let map = std::ffi::CString::new("Azeroth").unwrap();
            let b = [-9473.92f32, 18.93f32, 56.96f32];
            assert_eq!(bn_player_reset(w, map.as_ptr(), b[0], b[1]), 1);
            let mut st: BnPlayerState = unsafe { std::mem::zeroed() };
            for _ in 0..120 {
                bn_player_tick(w, 1.0 / 60.0, &mut st);
            }
            for deg in [0, 45, 90, 315] {
                let yaw = deg as f32 * std::f32::consts::PI / 180.0;
                let (ux, uy) = (yaw.cos(), yaw.sin());
                let sx = b[0] - ux * 6.0;
                let sy = b[1] - uy * 6.0;
                bn_player_teleport(w, map.as_ptr(), sx, sy, b[2], yaw);
                bn_player_input(w, 0.0, 0.0, 0.0, 0, 0, 0.0);
                for _ in 0..120 {
                    bn_player_tick(w, 1.0 / 60.0, &mut st);
                }
                let start = st.pos;
                bn_player_input(w, 1.0, 0.0, 0.0, 0, 0, 0.0);
                let mut path = 0.0f32;
                let mut prev = st.pos;
                for i in 0..300 {
                    bn_player_tick(w, 1.0 / 60.0, &mut st);
                    path += ((st.pos[0] - prev[0]).powi(2) + (st.pos[1] - prev[1]).powi(2)).sqrt();
                    prev = st.pos;
                    if i % 60 == 59 {
                        println!(
                            "   upstream {deg:3} t={:4.1}s ({0:.2},{1:.2}) z={z:.2}",
                            st.pos[0],
                            st.pos[1],
                            z = st.pos[2],
                        );
                    }
                }
                bn_player_input(w, 0.0, 0.0, 0.0, 0, 0, 0.0);
                println!(
                    "upstream heading {deg:3}: start=({0:.2},{1:.2}) path={path:5.2} \
                     end=({2:.2},{3:.2}) distB={db:5.2}",
                    start[0],
                    start[1],
                    st.pos[0],
                    st.pos[1],
                    db = ((st.pos[0] - b[0]).powi(2) + (st.pos[1] - b[1]).powi(2)).sqrt()
                );
            }
            crate::bn_shutdown(w);
        }));
        COLLISION_SOLVER.store(false, Ordering::Relaxed);
        ran.unwrap();
    }

    /// Reachability under the mover's own sweep: flood the room from the
    /// reported corner one half-yard step at a time, a step allowed when the
    /// sweep gives the body the whole step. `o` = cells the body can stand in,
    /// `.` = has a floor but is sealed off, ` ` = no walkable floor. A `.`
    /// where the player walks in the real client is the phantom wall.
    #[test]
    #[ignore = "geometry probe for the reported inn corner"]
    fn the_inn_room_floods_from_the_corner_under_the_sweep() {
        let dir =
            std::ffi::CString::new(r"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data").unwrap();
        let w = crate::bn_init(dir.as_ptr());
        assert!(!w.is_null());
        let w = unsafe { &mut *w };
        let mut cache = HashMap::new();
        let (cx, cy, cz) = (-9476.0f32, 19.0f32, 56.96f32);
        let mut p = Player::new("Azeroth", cx, cy);
        p.pos = [cx, cy, cz];
        p.grounded = true;
        p.last_ground = p.pos;
        for _ in 0..9 {
            p.ensure_tiles(&w.archives);
        }
        for _ in 0..3000 {
            p.ensure_wmo(&mut w.chain, &mut cache);
        }
        let nx = 41usize;
        let ny = 41usize;
        let step = 0.5f32;
        let cell = |i: usize, j: usize| [cx - 10.0 + i as f32 * step, cy - 10.0 + j as f32 * step];
        let mut floor = [[f32::NAN; 41]; 41];
        for j in 0..ny {
            for i in 0..nx {
                let [x, y] = cell(i, j);
                if let Some((z, nz)) = p.ground(x, y, cz + STEP_UP_HEIGHT) {
                    if nz >= GROUND_COS {
                        floor[i][j] = z;
                    }
                }
            }
        }
        let mut reach = [[false; 41]; 41];
        let mut queue = Vec::new();
        // the reported corner itself
        let b = (
            ((-9473.92f32 - (cx - 10.0)) / step).round() as usize,
            ((18.93f32 - (cy - 10.0)) / step).round() as usize,
        );
        reach[b.0][b.1] = true;
        queue.push(b);
        let dirs = [(1.0, 0.0), (-1.0, 0.0), (0.0, 1.0), (0.0, -1.0)];
        while let Some((i, j)) = queue.pop() {
            let [x, y] = cell(i, j);
            let z = floor[i][j];
            for (dx, dy) in dirs {
                let ni = i as i32 + dx as i32;
                let nj = j as i32 + dy as i32;
                if ni < 0 || nj < 0 || ni as usize >= nx || nj as usize >= ny {
                    continue;
                }
                let (ni, nj) = (ni as usize, nj as usize);
                if reach[ni][nj] || floor[ni][nj].is_nan() {
                    continue;
                }
                let clear = match p.sweep_wall_contact([x, y, z], dx, dy, step) {
                    None => true,
                    Some(c) => c.dist >= step - SKIN_WIDTH,
                };
                if clear {
                    reach[ni][nj] = true;
                    queue.push((ni, nj));
                }
            }
        }
        for j in (0..ny).rev() {
            let y = cy - 10.0 + j as f32 * step;
            let line: String = (0..nx)
                .map(|i| {
                    if floor[i][j].is_nan() {
                        ' '
                    } else if reach[i][j] {
                        'o'
                    } else {
                        '.'
                    }
                })
                .collect();
            println!("y={y:8.2} {line}");
        }
        crate::bn_shutdown(w);
    }

    /// The crawl pose walked through `horizontal_step_swept`'s passes one at a
    /// time: the same code with the intermediate values printed, so the pass
    /// that spends no budget and leaves no slide is named instead of guessed.
    #[test]
    #[ignore = "geometry probe for the reported inn corner"]
    fn the_inn_corner_crawl_traces_its_slide_passes() {
        let dir =
            std::ffi::CString::new(r"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data").unwrap();
        let w = crate::bn_init(dir.as_ptr());
        assert!(!w.is_null());
        let w = unsafe { &mut *w };
        let mut cache = HashMap::new();
        let poses = [
            (-9474.70f32, 16.13f32, 0.0f32, 1.0f32),
            (-9479.55f32, 19.06f32, 1.0f32, 0.0f32),
        ];
        for (px, py, ux, uy) in poses {
            let mut p = Player::new("Azeroth", px, py);
            p.ensure_tiles(&w.archives);
            for _ in 0..3000 {
                p.ensure_wmo(&mut w.chain, &mut cache);
            }
            let z = match p.ground(px, py, 56.96 + STEP_UP_HEIGHT) {
                Some((z, nz)) if nz >= GROUND_COS => z,
                _ => {
                    println!("pose ({px},{py}): no floor");
                    continue;
                }
            };
            p.pos = [px, py, z];
            p.grounded = true;
            println!("=== pose ({px},{py},{z:.2}) dir ({ux},{uy}) ===");
            let mag = 7.0 / 60.0;
            let mut vel = [ux * mag, uy * mag];
            let mut pos = [px, py, z];
            let mut time_left = 1.0f32;
            for pass in 0..SLIDE_ITERATIONS {
                let mut planes: Vec<[f32; 2]> = Vec::new();
                let speed = (vel[0] * vel[0] + vel[1] * vel[1]).sqrt();
                let dist = time_left * speed;
                if dist < SLIDE_MIN_TRAVEL {
                    println!("pass {pass}: budget spent (dist={dist:.6})");
                    break;
                }
                let (dirx, diry) = (vel[0] / speed, vel[1] / speed);
                let c = p.sweep_wall_contact(pos, dirx, diry, dist);
                let hit = c
                    .as_ref()
                    .map(|c| {
                        format!(
                            "dist={:.4} n=({:.4},{:.4}) top={:.2}",
                            c.dist, c.n[0], c.n[1], c.top
                        )
                    })
                    .unwrap_or_else(|| "none".to_string());
                println!(
                    "pass {pass}: pos=({0:.4},{1:.4}) dist={dist:.5} dir=({dirx:.4},{diry:.4}) hit={hit}",
                    pos[0], pos[1]
                );
                let Some(c) = c else {
                    let blocked = p.floor_blocks(
                        pos[0] + vel[0] * time_left,
                        pos[1] + vel[1] * time_left,
                        dirx,
                        diry,
                    );
                    println!("   no hit, floor_blocks={blocked}");
                    break;
                };
                let closing = (-(c.n[0] * dirx + c.n[1] * diry)).max(SLIDE_DOT_EPSILON);
                let travel = (c.dist - SKIN_WIDTH / closing).max(0.0);
                let rides = p.grounded
                    && p.climb_clears_face(
                        pos[0] + dirx * dist,
                        pos[1] + diry * dist,
                        dirx,
                        diry,
                        pos[2],
                        c.top,
                    );
                println!("   n=({0:.4},{1:.4}) cdist={cd:.4} closing={closing:.4} travel={travel:.5} rides={rides}", c.n[0], c.n[1], cd = c.dist);
                time_left -= time_left * (travel / dist);
                pos[0] += dirx * travel;
                pos[1] += diry * travel;
                shear_steep_contact(&mut vel, c.n);
                push_slide_plane(&mut planes, c.n, vel);
                let contacts = p.slide_planes_at(pos, vel);
                println!(
                    "   contacts: {}",
                    contacts
                        .iter()
                        .map(|n| format!("({0:.4},{1:.4}) ", n[0], n[1]))
                        .collect::<Vec<_>>()
                        .join(" ")
                );
                // The same contacts with their authored 3D normals: two faces
                // whose horizontal parts are 9 degrees apart but whose z differ
                // meet in a line in 3D and in a point in this file's 2D.
                let ca = [pos[0], pos[1], pos[2] + CAPSULE_RADIUS];
                let cb = [pos[0], pos[1], pos[2] + CAPSULE_HEIGHT - CAPSULE_RADIUS];
                let mut raw = Vec::new();
                p.any_tri_near([pos[0], pos[1], pos[2] + CAPSULE_HEIGHT * 0.5], |t| {
                    if t.n[2].abs() >= GROUND_COS {
                        return false;
                    }
                    let (ap, sp, inside) = capsule_tri_closest(ca, cb, t);
                    let gap = (sp[0] - ap[0]).hypot(sp[1] - ap[1]).hypot(sp[2] - ap[2]);
                    if !inside && gap > CAPSULE_RADIUS + SLIDE_CONTACT_PREDICTION {
                        return false;
                    }
                    raw.push((t.n, t.v[0][2].max(t.v[1][2]).max(t.v[2][2]), gap, inside));
                    false
                });
                for (n, top, gap, inside) in &raw {
                    let (n0, n1, n2) = (n[0], n[1], n[2]);
                    println!(
                        "   face n=({n0:7.4},{n1:7.4},{n2:7.4}) top={top:6.2} gap={gap:5.3} {}",
                        if *inside { "INSIDE" } else { "" }
                    );
                }
                for n in contacts {
                    if planes.len() >= SLIDE_MAX_PLANES {
                        break;
                    }
                    shear_steep_contact(&mut vel, n);
                    push_slide_plane(&mut planes, n, vel);
                }
                vel = project_travel_2d(vel, &planes);
                println!(
                    "   after: pos=({0:.4},{1:.4}) vel=({2:.5},{3:.5}) |v|={s:.5} time_left={time_left:.4}",
                    pos[0], pos[1], vel[0], vel[1], s = (vel[0]*vel[0]+vel[1]*vel[1]).sqrt()
                );
            }
            println!(
                "   frame travel = {:.5}",
                ((pos[0] - px).powi(2) + (pos[1] - py).powi(2)).sqrt()
            );
        }
        crate::bn_shutdown(w);
    }

    /// One pose, three lanes: the reported crawl position run through
    /// `MoverSession`, through this file's swept step, and through the old
    /// point step, with the same command. Only a per-frame difference at the
    /// same position says which law is wrong; a path difference can always be
    /// the route that got there.
    #[test]
    #[ignore = "needs the installed 1.12.1 data"]
    fn the_inn_corner_crawl_pose_runs_in_all_three_lanes() {
        use crate::bn_init;
        // The three live corner headings first (the `bn.Leak` cells, so a row
        // here is the same walk), then the two pinned poses and the seven
        // headings the 1128-walk census still reports at travel 0.000: every
        // one of them answers frame 0 with `hit=dist=0.0000`, so the question is
        // whether benilla's own mover is pinned in the same place or walks.
        let poses_deg: [(f32, f32, f32, f32); 12] = [
            (-9471.08, 28.04, 56.34, 45.0),
            (-9471.08, 28.04, 56.34, 135.0),
            (-9471.08, 28.04, 56.34, 225.0),
            (-9474.70, 16.13, 56.42, 90.0),
            (-9479.55, 19.06, 56.45, 0.0),
            (-9477.92, 24.93, 57.11, 90.0),
            (-9473.92, 22.93, 56.34, 0.0),
            (-9471.92, 20.93, 57.26, 135.0),
            (-9471.92, 36.93, 57.46, 270.0),
            (-9471.92, 36.93, 57.46, 315.0),
            (-9465.92, 12.93, 56.96, 315.0),
            (-9461.92, 18.93, 57.31, 270.0),
        ];
        for (px, py, pz, deg) in poses_deg {
            let yaw = deg.to_radians();
            println!("=== pose ({px},{py},{pz}) yaw={deg:.0} ===");
            for (name, solver, swept) in [
                ("mover_session", true, 1u32),
                ("ffi_swept", false, 1),
                ("ffi_point", false, 0),
            ] {
                let prev_solver = COLLISION_SOLVER.load(Ordering::Relaxed);
                COLLISION_SOLVER.store(solver, Ordering::Relaxed);
                let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let dir =
                        std::ffi::CString::new(r"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data")
                            .unwrap();
                    let w = bn_init(dir.as_ptr());
                    assert!(!w.is_null());
                    let w = unsafe { &mut *w };
                    let map = std::ffi::CString::new("Azeroth").unwrap();
                    assert_eq!(bn_player_reset(w, map.as_ptr(), px, py), 1);
                    let mut st: BnPlayerState = unsafe { std::mem::zeroed() };
                    for _ in 0..120 {
                        bn_player_tick(w, 1.0 / 60.0, &mut st);
                    }
                    bn_player_swept_mover(swept);
                    bn_player_teleport(w, map.as_ptr(), px, py, pz, yaw);
                    bn_player_input(w, 0.0, 0.0, 0.0, 0, 0, 0.0);
                    for _ in 0..180 {
                        bn_player_tick(w, 1.0 / 60.0, &mut st);
                    }
                    let start = st.pos;
                    bn_player_input(w, 1.0, 0.0, 0.0, 0, 0, 0.0);
                    let mut path = 0.0f32;
                    let mut prev = st.pos;
                    let mut frames = Vec::new();
                    for i in 0..120 {
                        bn_player_tick(w, 1.0 / 60.0, &mut st);
                        let d =
                            ((st.pos[0] - prev[0]).powi(2) + (st.pos[1] - prev[1]).powi(2)).sqrt();
                        path += d;
                        if i % 30 == 29 {
                            frames.push(format!(
                                "t{:3}: ({0:.3},{1:.3}) z={2:.2} spd={3:.2}",
                                st.pos[0], st.pos[1], st.pos[2], st.speed
                            ));
                        }
                        prev = st.pos;
                    }
                    bn_player_input(w, 0.0, 0.0, 0.0, 0, 0, 0.0);
                    println!(
                        "{name:13}: start=({0:.3},{1:.3}) path={path:5.2}",
                        start[0], start[1]
                    );
                    for f in frames {
                        println!("   {f}");
                    }
                    crate::bn_shutdown(w);
                }));
                COLLISION_SOLVER.store(prev_solver, Ordering::Relaxed);
                ran.unwrap();
            }
        }
    }

    /// The two pinned poses, asked face by face: what this file's horizontal
    /// sweep does to every triangle near the body versus what the reference's
    /// `cast_move` does (the same facing gate, and `behind_the_band` for a
    /// penetrating overlap). A row where the two columns disagree is the rule
    /// that pins the body.
    #[test]
    #[ignore = "per-face decision dump for the inn corner pin"]
    fn the_inn_corner_wall_sweep_shows_which_rule_keeps_it() {
        let data = benilla_formats::wow_data_or_skip!();
        let mut archives = Vec::new();
        for e in std::fs::read_dir(&data).expect("data dir").flatten() {
            let path = e.path();
            if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mpq"))
            {
                if let Ok(a) = benilla_mpq::Archive::open(&path) {
                    archives.push(a);
                }
            }
        }
        let mut chain = benilla_formats::Chain::open(&data).ok();
        let mut cache = HashMap::new();
        for (tag, feet, dx, dy) in [
            (
                "east out of the west wall",
                [-9479.55f32, 19.06, 56.45],
                1.0f32,
                0.0f32,
            ),
            (
                "north at the deep pinch",
                [-9474.70, 16.13, 56.42],
                0.0,
                1.0,
            ),
        ] {
            let mut p = Player::new("Azeroth", feet[0], feet[1]);
            p.pos = feet;
            p.grounded = true;
            p.last_ground = feet;
            for _ in 0..9 {
                p.ensure_tiles(&archives);
            }
            let k = Player::tile_of(feet[0], feet[1]);
            for _ in 0..6000 {
                p.ensure_wmo(&mut chain, &mut cache);
                if p.tiles
                    .get(&k)
                    .is_some_and(|t| t.wmo_ready && t.doodad_next >= t.doodads.len())
                {
                    break;
                }
            }
            let a = [feet[0], feet[1], feet[2] + CAPSULE_RADIUS];
            let b = [feet[0], feet[1], feet[2] + CAPSULE_HEIGHT - CAPSULE_RADIUS];
            // The capsule's support point along a horizontal dir: the axis is
            // vertical, so its dot is the axis's dot plus the radius.
            let lead = feet[0] * dx + feet[1] * dy + CAPSULE_RADIUS;
            let mut rows = Vec::new();
            p.any_tri_near([feet[0], feet[1], feet[2] + CAPSULE_HEIGHT * 0.5], |t| {
                let (ap, sp, inside) = capsule_tri_closest(a, b, t);
                let (ex, ey, ez) = (sp[0] - ap[0], sp[1] - ap[1], sp[2] - ap[2]);
                let gap = (ex * ex + ey * ey + ez * ez).sqrt();
                if gap > CAPSULE_RADIUS + 0.6 {
                    return false;
                }
                let hl = (t.n[0] * t.n[0] + t.n[1] * t.n[1]).sqrt();
                let n2 = if hl > 1.0e-6 {
                    [t.n[0] / hl, t.n[1] / hl]
                } else {
                    [0.0, 0.0]
                };
                let facing = n2[0] * dx + n2[1] * dy <= -FACE_FACING_EPS;
                let ahead =
                    t.v.iter()
                        .fold(f32::MIN, |m, v| m.max(v[0] * dx + v[1] * dy - lead));
                let top = t.v[0][2].max(t.v[1][2]).max(t.v[2][2]);
                // The two reference gates this dump is deciding between: the
                // travel's projection on the face-to-body vector (parry's
                // `normal_vel`, the cast's separating test) and the authored
                // normal's projection on it (`for_each_contact:409`).
                let along = ex * dx + ey * dy;
                let dn = ex * t.n[0] + ey * t.n[1] + ez * t.n[2];
                rows.push((t.n, gap, inside, facing, ahead, top, sp, along, dn));
                false
            });
            println!(
                "=== {tag}: pose=({0},{1},{2}) dir=({dx},{dy}) ===",
                feet[0], feet[1], feet[2]
            );
            for (n, gap, inside, facing, ahead, top, sp, along, dn) in rows {
                let (n0, n1, n2) = (n[0], n[1], n[2]);
                let (sx, sy, sz) = (sp[0], sp[1], sp[2]);
                let floor = n2.abs() >= GROUND_COS;
                let mine = if floor {
                    "floor/ceil"
                } else if !facing {
                    "back"
                } else if inside {
                    "KEPT axis-through"
                } else if gap < CAPSULE_RADIUS {
                    if along <= 0.0 {
                        "drop separating"
                    } else if ahead >= -BACKFACE_BAND {
                        "KEPT in band"
                    } else {
                        "drop band"
                    }
                } else {
                    "march"
                };
                let reference = if floor || !facing {
                    "skipped"
                } else if gap < CAPSULE_RADIUS {
                    if along <= 0.0 {
                        "DROPPED separating"
                    } else if ahead < -BACKFACE_BAND {
                        "DROPPED band"
                    } else {
                        "hit at t=0"
                    }
                } else {
                    "cast"
                };
                println!(
                    "  n=({n0:7.3},{n1:7.3},{n2:7.3}) gap={gap:5.3} along={along:7.3} dn={dn:7.3} ahead={ahead:7.3} top={top:6.2} near=({sx:8.2},{sy:6.2},{sz:6.2}) | mine={mine:17} ref={reference}"
                );
            }
            let hit = p.sweep_wall_contact(feet, dx, dy, 3.0);
            match hit {
                Some(c) => println!(
                    "  sweep: dist={:5.3} n=({:7.3},{:7.3}) top={:6.2}",
                    c.dist, c.n[0], c.n[1], c.top
                ),
                None => println!("  sweep: none within 3.0"),
            }
        }
    }

    /// The faces that block the pinned pose, with their vertices and the bucket
    /// they came from (terrain / WMO group / doodad), and what benilla's own
    /// mover costs per frame on this room: `install` (the fold of every loaded
    /// triangle into the avian world) versus `step`. The pinned pose is where the
    /// swept lane stops walking east and benilla's mover walks past it, so the
    /// face list is the divergence and the timing decides whether the adapter can
    /// hand the whole mover to benilla.
    #[test]
    #[ignore = "vertex dump of the pinning face and the reference mover's cost"]
    fn the_inn_corner_blocking_face_is_named_and_the_mover_is_timed() {
        let data = benilla_formats::wow_data_or_skip!();
        let mut archives = Vec::new();
        for e in std::fs::read_dir(&data).expect("data dir").flatten() {
            let path = e.path();
            if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mpq"))
            {
                archives.push(path);
            }
        }
        let archives: Vec<benilla_mpq::Archive> = archives
            .iter()
            .filter_map(|p| benilla_mpq::Archive::open(p).ok())
            .collect();
        let mut chain = benilla_formats::Chain::open(&data).ok();
        let mut cache = HashMap::new();
        let feet = [-9479.55f32, 19.06, 56.45];
        let (dx, dy) = (1.0f32, 0.0f32);
        let mut p = Player::new("Azeroth", feet[0], feet[1]);
        p.pos = feet;
        p.grounded = true;
        p.last_ground = feet;
        for _ in 0..9 {
            p.ensure_tiles(&archives);
        }
        let k = Player::tile_of(feet[0], feet[1]);
        for _ in 0..6000 {
            p.ensure_wmo(&mut chain, &mut cache);
            if p.tiles
                .get(&k)
                .is_some_and(|t| t.wmo_ready && t.doodad_next >= t.doodads.len())
            {
                break;
            }
        }
        let a = [feet[0], feet[1], feet[2] + CAPSULE_RADIUS];
        let b = [feet[0], feet[1], feet[2] + CAPSULE_HEIGHT - CAPSULE_RADIUS];
        let lead = feet[0] * dx + feet[1] * dy + CAPSULE_RADIUS;
        let (mut n_tri, mut n_body) = (0usize, 0usize);
        for t in p.tiles.values() {
            n_tri += t.buckets.iter().map(|c| c.len()).sum::<usize>()
                + t.wmo_cells.iter().map(|c| c.len()).sum::<usize>()
                + t.doodad_cells.iter().map(|c| c.len()).sum::<usize>();
        }
        for (tag, cells) in [
            ("T", &p.tiles[&k].buckets),
            ("W", &p.tiles[&k].wmo_cells),
            ("D", &p.tiles[&k].doodad_cells),
        ] {
            for cell in cells.iter() {
                for t in cell {
                    let (ap, sp, inside) = capsule_tri_closest(a, b, t);
                    let (ex, ey, ez) = (sp[0] - ap[0], sp[1] - ap[1], sp[2] - ap[2]);
                    let gap = (ex * ex + ey * ey + ez * ez).sqrt();
                    if gap >= CAPSULE_RADIUS || t.n[2].abs() >= GROUND_COS {
                        continue;
                    }
                    let hl = (t.n[0] * t.n[0] + t.n[1] * t.n[1]).sqrt();
                    if hl < 1.0e-6 || t.n[0] / hl * dx + t.n[1] / hl * dy > -FACE_FACING_EPS {
                        continue;
                    }
                    let ahead =
                        t.v.iter()
                            .fold(f32::MIN, |m, v| m.max(v[0] * dx + v[1] * dy - lead));
                    let (n0, n1, n2) = (t.n[0], t.n[1], t.n[2]);
                    let (sx, sy, sz) = (sp[0], sp[1], sp[2]);
                    let (v0, v1, v2) = (t.v[0], t.v[1], t.v[2]);
                    n_body += 1;
                    println!(
                        "  {tag} n=({n0:7.3},{n1:7.3},{n2:7.3}) gap={gap:5.3} ahead={ahead:7.3} {} near=({sx:9.2},{sy:6.2},{sz:6.2})",
                        if inside { "AXIS" } else { "    " },
                    );
                    for (i, v) in [v0, v1, v2].iter().enumerate() {
                        let (vx, vy, vz) = (v[0], v[1], v[2]);
                        println!("     v{i}: ({vx:9.2},{vy:8.2},{vz:6.2})");
                    }
                }
            }
        }
        println!(
            "{} blocking faces of {n_tri} in {} tiles",
            n_body,
            p.tiles.len()
        );
        for _ in 0..3 {
            let t0 = std::time::Instant::now();
            p.rebuild_mover_world();
            let install = t0.elapsed();
            p.mover.set_pose(feet);
            let mut step = std::time::Duration::ZERO;
            for _ in 0..30 {
                let t1 = std::time::Instant::now();
                p.mover.step(1.0 / 60.0, [7.0, 0.0], 7.0, false, None);
                step += t1.elapsed();
            }
            println!("install={:?} step/30={:?}", install, step / 30);
        }
    }

    #[test]
    fn tilt_target_follows_the_conform_three_bands() {
        assert_eq!(tilt_target(None), Some([0.0, 0.0, 1.0]));
        assert_eq!(tilt_target(Some([0.17, 0.0, 0.01])), Some([0.0, 0.0, 1.0]));
        // Inside the freeze band the previous pose holds.
        assert_eq!(tilt_target(Some([0.9, 0.0, 0.2])), None);
        // Past it the face's own normal is the target.
        let n = [0.35, 0.0, 0.937];
        assert_eq!(tilt_target(Some(n)), Some(n));
    }

    #[test]
    fn conform_pitch_is_up_on_a_climb_and_down_on_a_descent() {
        let s = 0.5f32;
        let c = (1.0 - s * s).sqrt();
        // A climb toward +X puts the normal backward; a descent forward.
        let (pitch_up, roll_up) = conform_angles(1, 0.0, [-s, 0.0, c]);
        let (pitch_down, _) = conform_angles(1, 0.0, [s, 0.0, c]);
        assert!((pitch_up - s.asin()).abs() < 1.0e-5, "climbing pitches up");
        assert!(
            (pitch_down + s.asin()).abs() < 1.0e-5,
            "descending pitches down"
        );
        assert_eq!(roll_up, 0.0, "mode 1 never rolls");
        // Mode 3 rolls the top toward the low side's opposite (the high side).
        let (_, roll3) = conform_angles(3, 0.0, [0.0, -s, c]);
        assert!((roll3 + s.asin()).abs() < 1.0e-5);
    }

    #[test]
    fn a_mounted_body_shuffles_turning_in_place_and_keeps_its_gait_moving() {
        let mut p = player_on_flat();
        p.mounted = true;
        p.vel = [0.0; 3];
        p.body_turn_step = 0.01;
        assert_eq!(p.mount_anim(), 11, "turning left shuffles left");
        p.body_turn_step = -0.01;
        assert_eq!(p.mount_anim(), 12, "turning right shuffles right");
        p.body_turn_step = 0.0;
        assert_eq!(p.mount_anim(), 0, "standing still");
        p.vel = [3.0, 0.0, 0.0];
        p.body_turn_step = 0.01;
        assert_eq!(p.mount_anim(), 4, "a moving turn keeps the gait");
    }

    /// The reported Goldshire doorway: the body climbs the wooden steps and
    /// must walk through the stone opening into the room. The wall face over
    /// the opening (z 62.24..62.92, 3.9-4.6 yards above the feet) used to stop
    /// it dead in the frame, because `sweep_wall_contact` measured the capsule
    /// gap horizontally only and a face directly overhead read as a wall at
    /// dist 0.
    #[test]
    #[ignore = "needs the installed 1.12.1 data"]
    fn goldshire_doorway_block() {
        let dir =
            std::ffi::CString::new(r"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data").unwrap();
        let w = crate::bn_init(dir.as_ptr());
        assert!(!w.is_null());
        let w = unsafe { &mut *w };
        let mut cache = HashMap::new();

        // The bottom of the wooden steps; walk up them and into the doorway.
        let spawn = [-9459.65f32, 76.00f32, 56.95f32];
        let mut p = Player::new("Azeroth", spawn[0], spawn[1]);
        p.pos = spawn;
        p.grounded = true;
        p.last_ground = spawn;
        p.ensure_tiles(&w.archives);
        let key = Player::tile_of(spawn[0], spawn[1]);
        for _ in 0..6000 {
            p.ensure_wmo(&mut w.chain, &mut cache);
            let done = p
                .tiles
                .get(&key)
                .is_some_and(|t| t.wmo_ready && t.doodad_next >= t.doodads.len());
            if done {
                break;
            }
        }

        p.yaw = std::f32::consts::FRAC_PI_2;
        p.input.forward = 1.0;
        for _ in 0..180 {
            p.ensure_tiles(&w.archives);
            p.ensure_wmo(&mut w.chain, &mut cache);
            p.tick(1.0 / 60.0);
        }
        p.input.forward = 0.0;
        let end = p.pos;
        crate::bn_shutdown(w);
        assert!(end[1] > 85.0, "still stuck at the doorway: {end:?}");
    }

    /// The reported "dragging leg, Space does nothing": running the Goldshire road from the bank
    /// past the fountain pier, the body used to crawl to a stop on a face it only grazed at the
    /// rim. Measured on this spot now: 1140 frames at full run cover 120.8 yd — 6.4 yd a second —
    /// and the 49 airborne frames in 32 brackets are all of 1 to 6 frames, in two clusters (the
    /// pier at x≈-9347 and the kerb step-down at x≈-9345), zero after. Those brackets are the
    /// reference's own settle election, not a stall: the down sweep commits the pier's near-vertical
    /// doodad facet (`n.z≈0.14`) at distance 0.000 while the terrain floor sits 0.006 behind it,
    /// outside the 1/720 contact band `0x632ba0` gathers, so the committed face is the facet, its
    /// slope fails cos 50°, and `0x636100` returns 1 — the no-floor flag (`walking.md`, settle
    /// election). A few frames of gravity then puts the floor inside the reach and it lands.
    ///
    /// So what this guards is the symptom as reported: the road is run at run speed, no bracket is
    /// a real fall, and the body ends standing on the ground.
    #[test]
    #[ignore = "needs the installed 1.12.1 data"]
    fn the_goldshire_road_runs_at_speed_and_never_free_falls() {
        let dir =
            std::ffi::CString::new(r"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data").unwrap();
        let w = crate::bn_init(dir.as_ptr());
        assert!(!w.is_null());
        let w = unsafe { &mut *w };
        let mut cache = HashMap::new();

        let spawn = [-9360.0f32, 0.0f32, 63.51f32];
        let mut p = Player::new("Azeroth", spawn[0], spawn[1]);
        p.pos = spawn;
        p.grounded = true;
        p.last_ground = spawn;
        p.ensure_tiles(&w.archives);
        let key = Player::tile_of(spawn[0], spawn[1]);
        for _ in 0..6000 {
            p.ensure_wmo(&mut w.chain, &mut cache);
            let done = p
                .tiles
                .get(&key)
                .is_some_and(|t| t.wmo_ready && t.doodad_next >= t.doodads.len());
            if done {
                break;
            }
        }

        p.yaw = 0.0;
        p.model_yaw = 0.0;
        p.input.forward = 1.0;
        let mut air = 0u32;
        let mut landings = 0u32;
        let mut bracket = 0u32;
        let mut longest = 0u32;
        let mut was = p.grounded;
        for _ in 0..1200 {
            p.ensure_tiles(&w.archives);
            p.ensure_wmo(&mut w.chain, &mut cache);
            p.tick(1.0 / 60.0);
            if p.grounded != was {
                landings += 1;
                was = p.grounded;
                longest = longest.max(bracket);
                bracket = 0;
            }
            if !p.grounded {
                air += 1;
                bracket += 1;
            }
        }
        longest = longest.max(bracket);
        p.input.forward = 0.0;
        let end = p.pos;
        crate::bn_shutdown(w);
        // 1140 frames at 7 yd a second is 133 yd of road; 110 says it was run and not crawled,
        // which is the reported symptom: the body used to stop at the pier.
        assert!(
            end[0] - spawn[0] > 110.0,
            "the road must be run at speed: {:.1} yd in 19 s, end={end:?}",
            end[0] - spawn[0]
        );
        // The reference's settle election does hop the body for a few frames against a
        // near-vertical doodad facet; 30 frames of gravity is a drop it never elects on this road.
        assert!(
            longest <= 30,
            "{air} airborne frames in {landings} brackets, longest {longest}: {end:?}"
        );
        assert!(p.grounded, "the body must end standing: {end:?}");
    }

    /// 合成斜坡探针（不读安装数据）：ADT 的 2 码面距、沿 +x 均匀下降，身体必须全程贴地。
    /// 0° 与 10° 两组都 `air=0`，所以 Goldshire 那 49 帧离地闪既不是流式空窗、也不是均匀
    /// 下坡的分类律，而是那块具体地形上的贴面判定（见上一条用例的取证）。
    #[test]
    fn a_synthetic_descent_keeps_the_body_on_the_ground() {
        for (deg, label) in [(0.0f32, "flat"), (10.0, "a ten degree descent")] {
            let slope = deg.to_radians().tan();
            let mut p = Player::new("Azeroth", -8800.0, -800.0);
            let (tx, ty) = Player::tile_of(p.pos[0], p.pos[1]);
            let mut col = TileCol::new();
            let surface = |x: f32| -slope * (x + 8800.0);
            let mut x = -8820.0f32;
            while x < -8640.0 {
                let mut y = -820.0f32;
                while y < -780.0 {
                    let a = [x, y, surface(x)];
                    let b = [x + 2.0, y, surface(x + 2.0)];
                    let c = [x + 2.0, y + 2.0, surface(x + 2.0)];
                    let d = [x, y + 2.0, surface(x)];
                    for tri in [Tri::new(a, b, c), Tri::new(a, c, d)] {
                        let mx = (tri.v[0][0] + tri.v[1][0] + tri.v[2][0]) / 3.0;
                        let my = (tri.v[0][1] + tri.v[1][1] + tri.v[2][1]) / 3.0;
                        let (cx, cy) = world_to_chunk(mx, my);
                        col.buckets[((cy % 16) * 16 + (cx % 16)) as usize].push(tri);
                    }
                    y += 2.0;
                }
                x += 2.0;
            }
            p.tiles.insert((tx, ty), col);
            p.pos = [-8800.0, -800.0, surface(-8800.0)];
            p.grounded = true;
            p.last_ground = p.pos;
            p.yaw = 0.0;
            p.model_yaw = 0.0;
            p.input.forward = 1.0;
            let mut air = 0u32;
            let mut landings = 0u32;
            let mut was = p.grounded;
            let mut min_gap = f32::MAX;
            let mut max_gap = 0.0f32;
            for _ in 0..400 {
                p.tick(1.0 / 60.0);
                if p.grounded != was {
                    landings += 1;
                    was = p.grounded;
                }
                if !p.grounded {
                    air += 1;
                }
                let gap = p.pos[2] - surface(p.pos[0]);
                min_gap = min_gap.min(gap);
                max_gap = max_gap.max(gap);
            }
            p.input.forward = 0.0;
            let end = p.pos;
            eprintln!(
                "bn_slope: {label} slope={slope:.3} air={air} landings={landings} \
                 gap=[{min_gap:.3},{max_gap:.3}] end=({:.2},{:.2},{:.2})",
                end[0], end[1], end[2]
            );
            assert_eq!(
                air, 0,
                "the body left the ground {air} frames and landed {landings} times on {label}: \
                 gap=[{min_gap:.3},{max_gap:.3}], end={end:?}"
            );
        }
    }

    /// 合成陡壁探针（不读安装数据）：平地上一面西向的壁，身体跑过去贴住它。三面分别离竖
    /// 直 18°、1.15°、0°——后者就是 Goldshire 现场那个 `dod` 碰撞壳在脚边的近竖直剖面
    /// （`n=(-0.77,-0.64,+0.02)`）。实测每一面都 `air=0 landings=0 grounded=true`，身体停在
    /// 壁前、z 仍是 0：既不升（`climb.md:13-14`：push-out `0x635d80` 写 z=0，一个被挡住的
    /// step 从不抬升）也不丢着地支撑。Goldshire 那段离地闪因此**不是**通用的陡壁分类律。
    #[test]
    fn a_body_pressed_on_a_steep_face_stays_on_the_ground() {
        for (lean, label) in [
            (10.0f32, "18 degrees off vertical"),
            (0.6, "the Goldshire hull: n.z = 0.02"),
            (0.0, "plumb vertical"),
        ] {
            let mut p = Player::new("Azeroth", -8810.0, -800.0);
            let (tx, ty) = Player::tile_of(p.pos[0], p.pos[1]);
            let mut col = TileCol::new();
            let mut add =
                |col: &mut TileCol, a: [f32; 3], b: [f32; 3], c: [f32; 3], d: [f32; 3]| {
                    for tri in [Tri::new(a, b, c), Tri::new(a, c, d)] {
                        let mx = (tri.v[0][0] + tri.v[1][0] + tri.v[2][0]) / 3.0;
                        let my = (tri.v[0][1] + tri.v[1][1] + tri.v[2][1]) / 3.0;
                        let (cx, cy) = world_to_chunk(mx, my);
                        col.buckets[((cy % 16) * 16 + (cx % 16)) as usize].push(tri);
                    }
                };
            // 地板：z=0，从 -8830 铺到 -8700（壁脚后面也要有地，贴住的那一格脚下必须有面）。
            add(
                &mut col,
                [-8830.0, -820.0, 0.0],
                [-8700.0, -820.0, 0.0],
                [-8700.0, -780.0, 0.0],
                [-8830.0, -780.0, 0.0],
            );
            // 壁：底边 x=-8790、z=0，顶边 x=-8790+lean、z=30，面朝西。法向
            // (-30, 0, lean)/|(·)|，即 `n.z = lean/√(900+lean²)`：lean=10 得现场陡壁的
            // 0.316，lean=0.6 得 Goldshire 那具 hull 的 0.02，lean=0 是纯竖直。
            add(
                &mut col,
                [-8790.0, -820.0, 0.0],
                [-8790.0 + lean, -820.0, 30.0],
                [-8790.0 + lean, -780.0, 30.0],
                [-8790.0, -780.0, 0.0],
            );
            p.tiles.insert((tx, ty), col);
            p.pos = [-8810.0, -800.0, 0.0];
            p.grounded = true;
            p.last_ground = p.pos;
            p.yaw = 0.0;
            p.model_yaw = 0.0;
            p.input.forward = 1.0;
            let mut air = 0u32;
            let mut landings = 0u32;
            let mut pressed = 0u32;
            let mut was = p.grounded;
            for _ in 0..600 {
                p.tick(1.0 / 60.0);
                if p.grounded != was {
                    landings += 1;
                    was = p.grounded;
                }
                if !p.grounded {
                    air += 1;
                }
                if p.pos[0] > -8791.0 {
                    pressed += 1;
                }
            }
            p.input.forward = 0.0;
            let end = p.pos;
            eprintln!(
                "bn_wall[{label}]: air={air} landings={landings} pressed={pressed} grounded={} \
                 end=({:.2},{:.2},{:.3})",
                p.grounded, end[0], end[1], end[2]
            );
            assert!(
                pressed > 300,
                "{label}: the body must reach the face and stay against it, got {pressed} frames: \
                 {end:?}"
            );
            assert!(
                end[0] < -8789.0,
                "{label}: the steep face stops the body, it never walks through it: {}",
                end[0]
            );
            assert!(
                end[2].abs() < 0.05,
                "{label}: a blocked step never rises (`0x635d80` writes z = 0): {end:?}"
            );
            assert!(
                p.grounded && air == 0,
                "{label}: a body with its back on a steep face and a floor under it is not \
                 airborne: {air} airborne frames, {landings} transitions, end={end:?}"
            );
        }
    }

    /// A wall that ends: the boom runs past its edge 0.2 yd clear, so the ray
    /// never crosses a face while the 0.3-yd probe sphere grazes the edge.
    /// With a ray probe the eye ran the whole 15 yd through the gap and the
    /// near plane cut the wall; `cast_camera` is a sphere sweep, so it stops.
    #[test]
    fn a_wall_the_ray_misses_still_stops_the_boom() {
        let mut p = Player::new("Azeroth", -8797.0, -799.8);
        let (tx, ty) = Player::tile_of(p.pos[0], p.pos[1]);
        let mut col = TileCol::new();
        // A wall panel that ends at y = -800 (the boom runs at -799.8).
        let quads = [
            Tri::new(
                [-8800.0, -806.0, 0.0],
                [-8800.0, -800.0, 0.0],
                [-8800.0, -800.0, 4.0],
            ),
            Tri::new(
                [-8800.0, -806.0, 0.0],
                [-8800.0, -800.0, 4.0],
                [-8800.0, -806.0, 4.0],
            ),
        ];
        for wall in &quads {
            let (x0, y0, x1, y1) = TileCol::wmo_span(tx, ty, wall);
            for ly in y0..=y1 {
                for lx in x0..=x1 {
                    col.wmo_cells[(ly * WMO_GRID + lx) as usize].push(*wall);
                }
            }
        }
        p.tiles.insert((tx, ty), col);
        p.pos = [-8797.0, -799.8, 0.0];
        p.grounded = true;
        p.cam_yaw = 0.0;
        p.cam_pitch = 0.0;
        p.tick(0.01);
        assert!(
            p.cam_live < 15.0,
            "the probe grazed the wall end, the boom must stop: {}",
            p.cam_live
        );
        let (eye, _) = p.camera();
        assert!(
            eye[0] > -8800.0,
            "the eye stays on the player's side: {}",
            eye[0]
        );
    }

    /// The camera reads its own set (every face but `NOCAMCOLLIDE`, `DETAIL`
    /// kept). With the walking set empty, a wall present only in `cam_cells`
    /// must still cut the boom.
    #[test]
    fn the_camera_set_alone_stops_the_boom() {
        let mut p = Player::new("Azeroth", -8797.0, -800.0);
        let (tx, ty) = Player::tile_of(p.pos[0], p.pos[1]);
        let mut col = TileCol::new();
        col.cam_ready = true;
        let wall = Tri::new(
            [-8800.0, -810.0, 0.0],
            [-8800.0, -790.0, 0.0],
            [-8800.0, -810.0, 4.0],
        );
        let (x0, y0, x1, y1) = TileCol::wmo_span(tx, ty, &wall);
        for ly in y0..=y1 {
            for lx in x0..=x1 {
                col.cam_cells[(ly * WMO_GRID + lx) as usize].push(wall);
            }
        }
        p.tiles.insert((tx, ty), col);
        p.pos = [-8797.0, -800.0, 0.0];
        p.grounded = true;
        p.cam_yaw = 0.0;
        p.cam_pitch = 0.0;
        p.tick(0.01);
        assert!(
            (p.cam_live - 2.7).abs() < 0.2,
            "the camera set's wall stops the boom: {}",
            p.cam_live
        );
    }

    /// Turning the camera through a full circle inside the reported Goldshire
    /// room must never leave the eye inside a wall: the probe sphere keeps the
    /// near plane at least its radius off the surface it stops on.
    #[test]
    #[ignore = "needs the installed 1.12.1 data"]
    fn camera_boom_does_not_enter_the_goldshire_wall() {
        let dir =
            std::ffi::CString::new(r"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data").unwrap();
        let w = crate::bn_init(dir.as_ptr());
        assert!(!w.is_null());
        let w = unsafe { &mut *w };
        let mut cache = HashMap::new();
        let spawn = [-9459.0f32, 90.0f32, 58.30f32];
        let mut p = Player::new("Azeroth", spawn[0], spawn[1]);
        p.pos = spawn;
        p.grounded = true;
        p.last_ground = spawn;
        p.ensure_tiles(&w.archives);
        let key = Player::tile_of(spawn[0], spawn[1]);
        for _ in 0..8000 {
            p.ensure_tiles(&w.archives);
            p.ensure_wmo(&mut w.chain, &mut cache);
            let done = p
                .tiles
                .get(&key)
                .is_some_and(|t| t.cam_ready && t.doodad_next >= t.doodads.len());
            if done {
                break;
            }
        }
        let mut worst = f32::MAX;
        let mut worst_yaw = 0.0f32;
        for step in 0..24 {
            p.cam_yaw = step as f32 * std::f32::consts::TAU / 24.0;
            p.cam_pitch = 0.0;
            for _ in 0..3 {
                p.tick(1.0 / 60.0);
            }
            let (eye, _) = p.camera();
            let Some(t) = p.tiles.get(&key) else { continue };
            let mut near = f32::MAX;
            for t2 in t
                .cam_cells
                .iter()
                .flatten()
                .chain(t.wmo_cells.iter().flatten())
            {
                let q = closest_on_tri(eye, t2);
                let d =
                    ((eye[0] - q[0]).powi(2) + (eye[1] - q[1]).powi(2) + (eye[2] - q[2]).powi(2))
                        .sqrt();
                near = near.min(d);
            }
            if near < worst {
                worst = near;
                worst_yaw = p.cam_yaw;
            }
        }
        crate::bn_shutdown(w);
        assert!(
            worst > 0.25,
            "the eye came {worst} yd from a face at yaw {worst_yaw}"
        );
    }

    /// Offline replay of the 2026-11-09 stuck spot. `Saved/bnfall.log`
    /// 54.518-101.190 s sits at feet (-9471.92, 24.93, 61.41) with
    /// `blocked=1111`, `near=0.10..0.24`, nearest steep face
    /// `n=(-0.99 0.13 -0.11) top=63.12` (and its mirror image). The tile is
    /// loaded from the real data, the body is seated with `bn_player_reset`,
    /// then every steep face the sweep can see is printed and the swept step is
    /// replayed in eight headings.
    #[test]
    #[ignore = "needs the installed 1.12.1 data"]
    fn stuck_pose_replay_20261109() {
        use crate::bn_init;
        let dir =
            std::ffi::CString::new(r"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data").unwrap();
        let w = bn_init(dir.as_ptr());
        assert!(!w.is_null());
        let w = unsafe { &mut *w };
        let map = std::ffi::CString::new("Azeroth").unwrap();
        let (sx, sy, server_z) = (-9471.92f32, 24.93f32, 61.41f32);
        println!(
            "geom radius={CAPSULE_RADIUS} height={CAPSULE_HEIGHT} step={STEP_UP_HEIGHT} \
             facing_eps={FACE_FACING_EPS} band={BACKFACE_BAND}"
        );
        assert_eq!(bn_player_reset(w, map.as_ptr(), sx, sy), 1);
        let mut st: BnPlayerState = unsafe { std::mem::zeroed() };
        for _ in 0..180 {
            bn_player_tick(w, 1.0 / 60.0, &mut st);
        }
        println!(
            "reset seated at ({:.3} {:.3} {:.3}) grounded={}",
            w.player.as_ref().unwrap().pos[0],
            w.player.as_ref().unwrap().pos[1],
            w.player.as_ref().unwrap().pos[2],
            w.player.as_ref().unwrap().grounded
        );
        // The logged pose is under the roof `bn_player_reset` lands on, so put
        // the body back at the feet z the live client had and let it settle.
        bn_player_teleport(w, map.as_ptr(), sx, sy, server_z, 0.0);
        for _ in 0..30 {
            bn_player_tick(w, 1.0 / 60.0, &mut st);
        }
        let p = w.player.as_ref().unwrap();
        println!(
            "stuck pose=({:.3} {:.3} {:.3}) yaw={:.3} grounded={} (server z {server_z})",
            p.pos[0], p.pos[1], p.pos[2], p.yaw, p.grounded
        );
        let feet = p.pos;
        let mut near: Vec<(f32, Tri)> = Vec::new();
        p.any_tri_near([feet[0], feet[1], feet[2] + CAPSULE_HEIGHT * 0.5], |t| {
            let q = closest_on_tri([feet[0], feet[1], feet[2] + CAPSULE_HEIGHT * 0.5], t);
            let d =
                ((q[0] - feet[0]).powi(2) + (q[1] - feet[1]).powi(2) + (q[2] - feet[2]).powi(2))
                    .sqrt();
            if d < 3.0 {
                near.push((d, *t));
            }
            false
        });
        near.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
        println!("near faces (d<3 yd from mid-capsule): {}", near.len());
        for (d, t) in near.iter().take(40) {
            let top = t.v[0][2].max(t.v[1][2]).max(t.v[2][2]);
            let dn = [feet[0] - t.v[0][0], feet[1] - t.v[0][1]];
            println!(
                "d={d:.3} n=({:.4} {:.4} {:.4}) top={:.3} v0=({:.3} {:.3} {:.3}) \
                 v1=({:.3} {:.3} {:.3}) v2=({:.3} {:.3} {:.3}) dx={:.3} dy={:.3}",
                t.n[0],
                t.n[1],
                t.n[2],
                top,
                t.v[0][0],
                t.v[0][1],
                t.v[0][2],
                t.v[1][0],
                t.v[1][1],
                t.v[1][2],
                t.v[2][0],
                t.v[2][1],
                t.v[2][2],
                dn[0],
                dn[1]
            );
        }
        // ---- login-spawn probe: the saved server pose in `bnfall.log` ----
        // t=0 DROP pos=(-9470.76 25.15 63.82) with wmos=9 built=0 ready=0; the
        // body then fell to 61.52 while the fold was still running.
        for (label, (px, py, pz)) in [
            ("log t=0 spawn", (-9470.76f32, 25.15f32, 63.82f32)),
            ("stuck feet", (sx, sy, server_z)),
        ] {
            let p = w.player.as_ref().unwrap();
            let g_step = p.ground(px, py, pz + STEP_UP_HEIGHT);
            let g_any = p.ground(px, py, f32::MAX);
            let lift = p.lowest_floor_above(px, py, pz, 60.0);
            let terr = p.terrain_z(px, py);
            let seat = g_step.filter(|(z, _)| pz - z <= STEP_UP_HEIGHT);
            println!(
                "{label} ({px:.2} {py:.2} {pz:.2}) step-seat={seat:?} ground_any={g_any:?} \
                 lift60={lift:?} terrain={terr:?} folding={}",
                p.floors_folding(px, py)
            );
            // Replay login: teleport to the server pose on the folded set and
            // let the mover run, printing every frame's z for the first second.
            bn_player_teleport(w, map.as_ptr(), px, py, pz, 0.0);
            for n in 0..60 {
                bn_player_tick(w, 1.0 / 60.0, &mut st);
                if n < 20 || n % 10 == 9 {
                    println!(
                        "  {label} f{n} z={:.3} grounded={} speed={:.2}",
                        st.pos[2], st.grounded, st.speed
                    );
                }
            }
        }
        for k in 0..8 {
            let ang = k as f32 * std::f32::consts::FRAC_PI_4;
            let (dx, dy) = (ang.cos(), ang.sin());
            bn_player_teleport(w, map.as_ptr(), sx, sy, server_z, ang);
            bn_player_input(w, 0.0, 0.0, 0.0, 0, 0, 0.0);
            for _ in 0..30 {
                bn_player_tick(w, 1.0 / 60.0, &mut st);
            }
            let p = w.player.as_ref().unwrap();
            let fp = p.pos;
            let c = p.sweep_wall_contact(fp, dx, dy, 1.0);
            println!(
                "dir {k} yaw={:.3} pos=({:.3} {:.3} {:.3}) grounded={} contact={:?}",
                p.yaw,
                fp[0],
                fp[1],
                fp[2],
                p.grounded,
                c.map(|c| (c.dist, c.n, c.top))
            );
            bn_player_input(w, 1.0, 0.0, 0.0, 0, 0, 0.0);
            for n in 0..120 {
                bn_player_tick(w, 1.0 / 60.0, &mut st);
                if n % 30 == 29 {
                    println!(
                        "dir {k} t={:.2}s pos=({:.3} {:.3} {:.3}) grounded={} speed={:.2}",
                        (n + 1) as f32 / 60.0,
                        st.pos[0],
                        st.pos[1],
                        st.pos[2],
                        st.grounded,
                        st.speed
                    );
                }
            }
        }
        bn_player_input(w, 0.0, 0.0, 0.0, 0, 0, 0.0);
        crate::bn_shutdown(w);
    }

    /// 暴风城广场的掉层普查：`bn_player_reset` 把人坐在街面（实测 93.8），静置 90 帧
    /// 后脚底若在 75.08 就是穿过了城地面落到底下的 ADT 地形。两条道各跑一遍：
    /// `MoverSession` 查物理世界，自写求解查 `wmo_cells`。只有前者掉、后者坐得住，
    /// 就说明物理世界那一叠面缺了这块街面，而不是数据里没有面。
    #[test]
    #[ignore = "needs the installed 1.12.1 data"]
    fn stormwind_square_seat_survives_the_city_floor() {
        use crate::bn_init;
        let dir =
            std::ffi::CString::new(r"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data").unwrap();
        let map = std::ffi::CString::new("Azeroth").unwrap();
        let prev = COLLISION_SOLVER.load(Ordering::Relaxed);
        for mover in [true, false] {
            COLLISION_SOLVER.store(mover, Ordering::Relaxed);
            let w = bn_init(dir.as_ptr());
            assert!(!w.is_null());
            let w = unsafe { &mut *w };
            println!("--- lane mover_session={mover} ---");
            for iy in 0..7 {
                for ix in 0..7 {
                    let x = -8916.5 + ix as f32 * 0.5;
                    let y = 552.5 + iy as f32 * 0.5;
                    assert_eq!(bn_player_reset(w, map.as_ptr(), x, y), 1);
                    let mut st: BnPlayerState = unsafe { std::mem::zeroed() };
                    bn_player_tick(w, 1.0 / 60.0, &mut st);
                    let seat = st.pos[2];
                    for _ in 0..89 {
                        bn_player_tick(w, 1.0 / 60.0, &mut st);
                    }
                    println!(
                        "({x:8.1},{y:6.1}) seat={seat:6.2} end=({e0:.2} {e1:.2} {e2:.2}) \
                         grounded={} speed={:.2}",
                        st.grounded,
                        st.speed,
                        e0 = st.pos[0],
                        e1 = st.pos[1],
                        e2 = st.pos[2]
                    );
                }
            }
            crate::bn_shutdown(w);
        }
        COLLISION_SOLVER.store(prev, Ordering::Relaxed);
    }

    /// 冷启动掉层的计时取证：`bn_player_reset` 的入座等在一个 2 秒墙钟的折层界后面，座位
    /// 之后交给物理装块门（`collision_folding_here`）。暴风城那块 42.5 万面的 WMO 要多久
    /// 才进得了物理世界，决定身体是坐在街面还是掉到底下的 ADT 75.08 —— 界一到就不可逆
    /// （入座只救一步高，静置又保持座位）。判据：身体不许停在地形面底下。
    #[test]
    #[ignore = "needs the installed 1.12.1 data"]
    fn stormwind_cold_pavement_fold_outlives_the_gate() {
        use crate::bn_init;
        let dir =
            std::ffi::CString::new(r"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data").unwrap();
        let map = std::ffi::CString::new("Azeroth").unwrap();
        let mut st: BnPlayerState = unsafe { std::mem::zeroed() };
        for (x, y) in [(-8915.0f32, 554.0f32), (-8916.5, 552.5)] {
            let w = unsafe { &mut *bn_init(dir.as_ptr()) };
            let t0 = std::time::Instant::now();
            assert_eq!(bn_player_reset(w, map.as_ptr(), x, y), 1);
            let reset_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let tile = Player::tile_of(x, y);
            let seat = w.player.as_ref().unwrap().pos[2];
            // 路面底下的 ADT：暴风城这一块是一张平的 75.08，身体一旦坐到它就是埋了。
            let adt = w.player.as_ref().unwrap().terrain_z(x, y).unwrap_or(0.0);
            println!("=== ({x},{y}) reset={reset_ms:.0}ms seat={seat:.2} adt={adt:.2} ===");
            for f in 0..300 {
                bn_player_tick(w, 1.0 / 60.0, &mut st);
                let p = w.player.as_ref().unwrap();
                let built = p
                    .wmo_blocks
                    .values()
                    .filter(|b| b.slot != WmoBlock::NONE && b.slot != WmoBlock::EMPTY)
                    .count();
                assert!(
                    p.pos[2] > adt + 1.0,
                    "f{f} 身体掉到路面底下的 ADT：seat={seat:.2} adt={adt:.2} z={:.2} \
                     blocks={built}/{} gate={:.2}",
                    p.pos[2],
                    p.wmo_blocks.len(),
                    p.wmo_gate_wait
                );
                if f < 20 || f % 20 == 0 {
                    println!(
                        "f{f:3} t={:6.0}ms z={:7.2} ray={:7.2} blocks={built}/{} owed={} \
                         gate={:5.2} snap={} grounded={}",
                        t0.elapsed().as_secs_f64() * 1000.0,
                        p.pos[2],
                        p.ground(x, y, f32::MAX).map(|(z, _)| z).unwrap_or(0.0),
                        p.wmo_blocks.len(),
                        p.wmo_blocks_owed(tile),
                        p.wmo_gate_wait,
                        p.snap_pending,
                        st.grounded,
                    );
                }
            }
            crate::bn_shutdown(w);
        }
    }

    /// 另一条道：每帧都来一次 server 位姿（`set_server_pose` 置 `mover_dirty`，下一帧
    /// `rebuild_mover_world` 会把 `wmo_to_install` 整个丢掉）。若城块因此永远进不了物理
    /// 世界，街面就答不出来 —— 实机那 1.5 秒 18.8 码的自由落体正是这个形状。
    #[test]
    #[ignore = "needs the installed 1.12.1 data"]
    fn a_rebuild_every_frame_empties_the_pavement() {
        use crate::bn_init;
        let dir =
            std::ffi::CString::new(r"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data").unwrap();
        let map = std::ffi::CString::new("Azeroth").unwrap();
        let (x, y) = (-8915.0f32, 554.0f32);
        let w = unsafe { &mut *bn_init(dir.as_ptr()) };
        assert_eq!(bn_player_reset(w, map.as_ptr(), x, y), 1);
        let tile = Player::tile_of(x, y);
        let mut st: BnPlayerState = unsafe { std::mem::zeroed() };
        let adt = w.player.as_ref().unwrap().terrain_z(x, y).unwrap_or(0.0);
        for f in 0..200 {
            if f >= 30 {
                let z = w.player.as_ref().unwrap().pos[2];
                bn_player_teleport(w, map.as_ptr(), x, y, z, 0.0);
            }
            bn_player_tick(w, 1.0 / 60.0, &mut st);
            let p = w.player.as_ref().unwrap();
            let built = p
                .wmo_blocks
                .values()
                .filter(|b| b.slot != WmoBlock::NONE && b.slot != WmoBlock::EMPTY)
                .count();
            assert!(
                p.pos[2] > adt + 1.0,
                "t{f} 每帧重装把身体送到了路面底下的 ADT：adt={adt:.2} z={:.2} blocks={built}/{} \
                 gate={:.2} snap={}",
                p.pos[2],
                p.wmo_blocks.len(),
                p.wmo_gate_wait,
                p.snap_pending
            );
            if f < 40 || f % 10 == 0 {
                println!(
                    "t{f:3} z={:7.2} ray={:7.2} blocks={built}/{} owed={} dirty={} gate={:5.2} \
                     grounded={}",
                    p.pos[2],
                    p.ground(x, y, f32::MAX).map(|(z, _)| z).unwrap_or(0.0),
                    p.wmo_blocks.len(),
                    p.wmo_blocks_owed(tile),
                    p.mover_dirty,
                    p.wmo_gate_wait,
                    st.grounded,
                );
            }
        }
        crate::bn_shutdown(w);
    }

    /// The same logged pose through the other solver: `bn.CollisionSolver` 1 hands
    /// the whole step to benilla's `MoverSession`, so this settles whether the
    /// freeze is the ffi's swept solver or a sweep the upstream also runs. The walk
    /// is 60 frames per heading because the upstream rebuilds its physics world
    /// every step.
    #[test]
    #[ignore = "needs the installed 1.12.1 data"]
    fn stuck_pose_upstream_solver_20261109() {
        use crate::bn_init;
        let prev = COLLISION_SOLVER.load(Ordering::Relaxed);
        COLLISION_SOLVER.store(true, Ordering::Relaxed);
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let dir =
                std::ffi::CString::new(r"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data").unwrap();
            let w = bn_init(dir.as_ptr());
            assert!(!w.is_null());
            let w = unsafe { &mut *w };
            let map = std::ffi::CString::new("Azeroth").unwrap();
            let (sx, sy, server_z) = (-9471.92f32, 24.93f32, 61.41f32);
            assert_eq!(bn_player_reset(w, map.as_ptr(), sx, sy), 1);
            let mut st: BnPlayerState = unsafe { std::mem::zeroed() };
            for _ in 0..60 {
                bn_player_tick(w, 1.0 / 60.0, &mut st);
            }
            println!(
                "upstream reset pos=({:.3} {:.3} {:.3}) grounded={}",
                st.pos[0], st.pos[1], st.pos[2], st.grounded
            );
            for k in 0..8 {
                let ang = k as f32 * std::f32::consts::FRAC_PI_4;
                bn_player_teleport(w, map.as_ptr(), sx, sy, server_z, ang);
                bn_player_input(w, 0.0, 0.0, 0.0, 0, 0, 0.0);
                for _ in 0..30 {
                    bn_player_tick(w, 1.0 / 60.0, &mut st);
                }
                let start = st.pos;
                bn_player_input(w, 1.0, 0.0, 0.0, 0, 0, 0.0);
                for _ in 0..60 {
                    bn_player_tick(w, 1.0 / 60.0, &mut st);
                }
                let d = ((st.pos[0] - start[0]).powi(2) + (st.pos[1] - start[1]).powi(2)).sqrt();
                println!(
                    "upstream dir {k} yaw={ang:.3} travel={d:.3} \
                     pos=({:.3} {:.3} {:.3}) grounded={} speed={:.2}",
                    st.pos[0], st.pos[1], st.pos[2], st.grounded, st.speed
                );
            }
            bn_player_input(w, 0.0, 0.0, 0.0, 0, 0, 0.0);
            crate::bn_shutdown(w);
        }));
        COLLISION_SOLVER.store(prev, Ordering::Relaxed);
        ran.unwrap();
    }

    /// 卡点普查（跨格版）：一格 ADT 是 533 码，身体 8 秒只走 46 码，连格子边界都碰不到
    /// —— 用户报的两个卡点都在边界上（进城门、雕像处左转）。每条路线从边界前 30 码起步、
    /// 一路走过去，把每一段「被按住」单独报出来：什么时候开始、多长、当时在第几格、走到
    /// 哪儿才松开。起步那 4 秒的按住是登录/传送的落座保持，另记，不算边界卡点。
    #[test]
    #[ignore = "needs the installed 1.12.1 data"]
    fn stall_census_crossing_the_adt_borders() {
        use crate::bn_init;
        let prev_solver = COLLISION_SOLVER.load(Ordering::Relaxed);
        COLLISION_SOLVER.store(true, Ordering::Relaxed);
        let dir =
            std::ffi::CString::new(r"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data").unwrap();
        let map = std::ffi::CString::new("Azeroth").unwrap();
        // (名字, 起点 x, 起点 y, 朝向弧度)：朝向即前进方向，起点都摆在格子边界前约 30 码。
        let routes: [(&str, f32, f32, f32); 3] = [
            ("+X @y=-875", -9100.0, -875.0, 0.0),
            ("+X @y=-300", -9100.0, -300.0, 0.0),
            (
                "-Y @x=-9180",
                -9180.0,
                -1030.0,
                -std::f32::consts::FRAC_PI_2,
            ),
        ];
        let w = unsafe { &mut *bn_init(dir.as_ptr()) };
        let mut st: BnPlayerState = unsafe { std::mem::zeroed() };
        for (name, x, y, yaw) in routes {
            assert_eq!(bn_player_reset(w, map.as_ptr(), x, y), 1);
            for _ in 0..180 {
                bn_player_tick(w, 1.0 / 60.0, &mut st);
            }
            bn_player_teleport(w, map.as_ptr(), x, y, st.pos[2], yaw);
            for _ in 0..60 {
                bn_player_tick(w, 1.0 / 60.0, &mut st);
            }
            let p0 = w.player.as_ref().unwrap();
            let (snap0, gate0) = (p0.snap_pending, p0.wmo_gate_wait);
            bn_player_input(w, 1.0, 0.0, 0.0, 0, 0, 0.0);
            let mut was = st.pos;
            let mut held = 0usize;
            let mut travel = 0.0f32;
            let mut run = 0usize;
            let mut run_tile = (0i32, 0i32);
            let mut runs: Vec<(usize, usize, (i32, i32), [f32; 2])> = Vec::new();
            for n in 0..2400 {
                bn_player_tick(w, 1.0 / 60.0, &mut st);
                let p = w.player.as_ref().unwrap();
                let here = Player::tile_of(p.pos[0], p.pos[1]);
                let grid = p.tiles.get(&here).map_or(0, |t| t.wmos.len() - t.wmo_inst);
                let owed = p.wmo_blocks_owed(here);
                let step = ((p.pos[0] - was[0]).powi(2) + (p.pos[1] - was[1]).powi(2)).sqrt();
                was = p.pos;
                travel += step;
                let frozen = step < 0.001
                    && (grid > 0
                        || owed
                        || p.snap_pending
                        || p.wmo_gate_wait > 0.0
                        || p.floors_folding(p.pos[0], p.pos[1]));
                if frozen {
                    held += 1;
                    if run == 0 {
                        run_tile = here;
                    }
                    run += 1;
                    // 按住的那一段里每秒报一次欠账：谁没装、cache 里有没有、队列多长。
                    if run % 60 == 1 {
                        let t = p.tiles.get(&here);
                        println!(
                            "  HOLD f{n} pos=({:9.1} {:8.1} {:6.1}) tile={here:?} grid={grid} \
                             owed={owed} gate={:.2} snap={} swim={} floors={} unbuilt={} \
                             to_install={} wmos={} cache={}",
                            p.pos[0],
                            p.pos[1],
                            p.pos[2],
                            p.wmo_gate_wait,
                            p.snap_pending,
                            p.swimming,
                            p.floors_folding(p.pos[0], p.pos[1]),
                            p.wmo_unbuilt.len(),
                            p.wmo_to_install.len(),
                            t.map_or(0, |t| t.wmos.len()),
                            w.wmo_collision.len(),
                        );
                        for tile in [here, (here.0 + 1, here.1), (here.0 - 1, here.1)] {
                            let Some(t) = p.tiles.get(&tile) else {
                                continue;
                            };
                            for wm in &t.wmos {
                                let b = p.wmo_blocks.get(&wm.unique_id);
                                println!(
                                    "    {tile:?} uid={:6} cached={} slot={:?} queued={} \
                                     {}",
                                    wm.unique_id,
                                    w.wmo_collision.contains_key(&wm.model),
                                    b.map(|b| b.slot),
                                    b.map_or(false, |b| b.queued),
                                    wm.model,
                                );
                            }
                        }
                    }
                } else if run > 0 {
                    runs.push((n - run, run, run_tile, [p.pos[0], p.pos[1]]));
                    run = 0;
                }
            }
            if run > 0 {
                runs.push((2400 - run, run, run_tile, [st.pos[0], st.pos[1]]));
            }
            bn_player_input(w, 0.0, 0.0, 0.0, 0, 0, 0.0);
            println!(
                "ROUTE {name}: HELD={held} ({:.2}s of 40.0s) travel={travel:.1}yd \
                 start_snap={snap0} start_gate={gate0:.2}",
                held as f32 / 60.0
            );
            for (start, len, tile, end) in &runs {
                println!(
                    "  RUN t={start:.2}s len={:.2}s tile={tile:?} released_at=({ex:.1} {ey:.1})",
                    *len as f32 / 60.0,
                    ex = end[0],
                    ey = end[1]
                );
            }
            for _ in 0..60 {
                bn_player_tick(w, 1.0 / 60.0, &mut st);
            }
        }
        COLLISION_SOLVER.store(prev_solver, Ordering::Relaxed);
        crate::bn_shutdown(w);
    }
}

/// `bn.CollisionSolver` 的宿主设置入口：1 = benilla 的 `MoverSession::step`，
/// 0 = 本文件的自写求解。返回设置后生效的值。
#[no_mangle]
pub extern "C" fn bn_player_collision_solver(mode: i32) -> i32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_NAV);
    COLLISION_SOLVER.store(mode != 0, Ordering::Relaxed);
    i32::from(collision_solver_on())
}
