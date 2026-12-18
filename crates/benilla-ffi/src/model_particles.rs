// M2 particle emitters for the UE render host (the glue backdrop's flames and
// the converging motes).
//
// benilla simulates emitters in a renderer crate, which this
// crate cannot link. This module reproduces the same birth kernel and closed
// forms its integrator converges to, sampled in a steady loop: every emitter
// holds `rate x lifespan` particles spread evenly over their life, and each
// particle restarts with a fresh jitter roll when it wraps. That is stateless
// per call (cheap enough for a per-frame FFI) and visually identical to a
// emitter that has been running for a while.
//
// Positions come out in the same space bn_model_fill uses: UE axes, model
// units, relative to the model origin. The UE host multiplies by 100 to cm.

use std::collections::HashMap;
use std::ffi::c_char;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// A host that draws billboards only cannot draw a tail streak: the tail quad's cell is the
/// streak texture (often a long horizontal flame), so a plain square of it reads as a large
/// translucent sheet. The 1.12 host keeps `bn.ParticleTail` 0 and switches the tail quads off
/// here; a streaking host sets `bn_model_particle_tail(1)`. Default on = the old behaviour.
static TAIL_QUADS: AtomicBool = AtomicBool::new(true);

/// `on` = emit the extra tail quad for `head_tail == 2` (and the tail-only `head_tail == 1`).
pub fn set_tail_quads(on: bool) {
    TAIL_QUADS.store(on, Ordering::Relaxed);
}

fn tail_quads() -> bool {
    TAIL_QUADS.load(Ordering::Relaxed)
}

use benilla_formats::{parse_m2_particle_emitters, ParamsNow, ParticleEmitterDef, ParticleShape};

use crate::{cstr_to_str, wow_vec_to_ue, BnWorld};

/// One camera-facing particle quad. Fields mirror the client's draw record:
/// centre + half-extent + colour + one atlas cell + in-plane spin.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct BnParticleQuad {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    /// Half-extent (model units); corners are centre ± (right, up) * size.
    pub size: f32,
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
    pub u0: f32,
    pub v0: f32,
    pub u1: f32,
    pub v1: f32,
    /// In-plane rotation (radians), signed like the client's spin·age.
    pub spin: f32,
    /// (texture x raw blend) group index; see bn_model_particle_group.
    pub group: u32,
    /// File flag 0x1000: the head quad lies flat in the emitter's model XY plane, spinning
    /// about its normal, instead of facing the camera (a fish pool's swirl). Kept in lockstep
    /// with the host's BnParticleQuad and the 3.3.5 build, which share this ABI.
    pub flat: u32,
    /// The tail streak's offset from the centre, in the same model-space UE axes and units as
    /// `x/y/z`. All zero draws the camera-facing square; a tail emitter (`head_tail` 1 or 2)
    /// writes the streak `|velocity| * tail_time` long behind the particle's motion (`0x7b3041`).
    pub tx: f32,
    pub ty: f32,
    pub tz: f32,
}

/// One v2 particle quad: the 72-byte legacy record plus `half_y` (76 bytes, matching the host's
/// `BnParticleQuad`). The legacy `bn_model_particles` export keeps writing the 72-byte
/// [`BnParticleQuad`] so an older host's buffer is never overrun.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct BnParticleQuadV2 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    /// Half-extent along the quad's local X axis (model units).
    pub size: f32,
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
    pub u0: f32,
    pub v0: f32,
    pub u1: f32,
    pub v1: f32,
    pub spin: f32,
    pub group: u32,
    pub flat: u32,
    pub tx: f32,
    pub ty: f32,
    pub tz: f32,
    /// Half-extent along the quad's local Y axis (model units). 1.12 samples a single size per
    /// axis, so this equals `size`; a zero value tells the host to fall back to `size`.
    pub half_y: f32,
}

struct ParticleModel {
    defs: Vec<ParticleEmitterDef>,
    /// Per emitter: index into `groups`; None = no texture, not drawn.
    group_of: Vec<Option<u32>>,
    /// Deduped (BLP path, raw blend, emitter no-fog flag) groups.
    groups: Vec<(String, u8, bool)>,
    /// Skeleton: emitters ride a bone joint (the client parents each emitter
    /// to `rig.anchor(bone)`), so their local cloud is posed by that joint.
    bones: Vec<crate::BnBone>,
    /// The parsed M2 (for the billboard-bone palette replacement, so an emitter under a
    /// camera-facing disc turns with it) and the bones the card split keeps skinned.
    cached: Option<Arc<crate::M2Cached>>,
    non_separable: Vec<u16>,
}

static CACHE: std::sync::OnceLock<Mutex<HashMap<String, Option<Arc<ParticleModel>>>>> =
    std::sync::OnceLock::new();

fn cache() -> &'static Mutex<HashMap<String, Option<Arc<ParticleModel>>>> {
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

const HDR_PTR: usize = 0x140;
const STRIDE: usize = 0x1f8;

fn le_u32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn load(w: &BnWorld, path: &str) -> Option<Arc<ParticleModel>> {
    if let Some(hit) = cache().lock().ok()?.get(path) {
        return hit.clone();
    }
    let mut built: Option<Arc<ParticleModel>> = None;
    for a in w.archives.iter().rev() {
        if !a.contains(path) {
            continue;
        }
        let Ok(bytes) = a.read_file(path) else {
            continue;
        };
        let Ok(defs) = parse_m2_particle_emitters(&bytes) else {
            continue;
        };
        let count = if bytes.len() >= HDR_PTR + 4 {
            le_u32(&bytes, 0x13c) as usize
        } else {
            0
        };
        let base = if bytes.len() >= HDR_PTR + 4 {
            le_u32(&bytes, HDR_PTR) as usize
        } else {
            0
        };
        let raw_blend: Vec<u8> = (0..defs.len())
            .map(|i| {
                let e = base + i * STRIDE;
                if e + 0x29 <= bytes.len() && i < count {
                    bytes[e + 0x28]
                } else {
                    0
                }
            })
            .collect();
        let mut groups: Vec<(String, u8, bool)> = Vec::new();
        let mut group_of = Vec::with_capacity(defs.len());
        for (i, d) in defs.iter().enumerate() {
            let Some(tex) = d.texture.as_ref() else {
                group_of.push(None);
                continue;
            };
            let key = (tex.clone(), raw_blend[i], d.flags & 0x8 != 0);
            let g = match groups.iter().position(|x| *x == key) {
                Some(g) => g as u32,
                None => {
                    groups.push(key);
                    (groups.len() - 1) as u32
                }
            };
            group_of.push(Some(g));
        }
        let bones = crate::parse_m2_bones(&bytes).unwrap_or_default();
        let cached = crate::m2_cached(&w.archives, path);
        let non_separable = cached
            .as_ref()
            .map(|c| benilla_formats::non_separable_billboard_bones(&c.bytes))
            .unwrap_or_default();
        built = Some(Arc::new(ParticleModel {
            defs,
            group_of,
            groups,
            bones,
            cached,
            non_separable,
        }));
        break;
    }
    if let Ok(mut c) = cache().lock() {
        c.insert(path.to_string(), built.clone());
    }
    built
}

fn next_u32(state: &mut u32) -> u32 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    *state = x;
    x
}

fn rand01(state: &mut u32) -> f32 {
    (next_u32(state) >> 8) as f32 / (1u32 << 24) as f32
}

fn rand_s11(state: &mut u32) -> f32 {
    rand01(state) * 2.0 - 1.0
}

fn mix_seed(k: u32, epoch: u32, emitter: u32) -> u32 {
    let mut h = k.wrapping_mul(0x9E37_79B9)
        ^ epoch.wrapping_mul(0x85EB_CA6B)
        ^ emitter.wrapping_mul(0xC2B2_AE35);
    h ^= h >> 16;
    h = h.wrapping_mul(0x7FEB_352D);
    h ^= h >> 15;
    h | 1 // xorshift never crosses zero
}

/// The emission kernel benilla simulates with, reproduced
/// here because the crate that owns it cannot be linked.
fn emit_local(def: &ParticleEmitterDef, now: &ParamsNow, rng: &mut u32) -> ([f32; 3], [f32; 3]) {
    let origin = def.position;
    let rot90 = |v: [f32; 3]| [-v[1], v[0], v[2]];
    let mut local = [0.0f32; 3];
    let mut dir;
    if let (ParticleShape::Spline, Some(spline)) = (def.shape, &def.spline) {
        let t0 = now.area_length.clamp(0.0, 1.0);
        let t1 = now.area_width.clamp(0.0, 1.0);
        let t = t0 + rand01(rng) * (t1 - t0);
        local = spline.eval(t);
        dir = if now.z_source != 0.0 {
            let d = [local[0], local[1], local[2] - now.z_source];
            let n = norm_or_z(d);
            n
        } else if now.vertical_range != 0.0 {
            let tangent = norm_or_z(spline.tangent(t));
            let (s, c) = (rand_s11(rng) * now.vertical_range).sin_cos();
            // dir = Z * c + (tangent x Z) * s + tangent * (tangent.z * (1 - c))
            let cross = [
                tangent[1] * 1.0 - tangent[2] * 0.0,
                tangent[2] * 0.0 - tangent[0] * 1.0,
                tangent[0] * 0.0 - tangent[1] * 0.0,
            ];
            let k = tangent[2] * (1.0 - c);
            let d = [
                cross[0] * s + tangent[0] * k,
                cross[1] * s + tangent[1] * k,
                c + cross[2] * s + tangent[2] * k,
            ];
            if now.horizontal_range != 0.0 {
                let j = rand01(rng) * now.horizontal_range;
                local[0] += d[0] * j;
                local[1] += d[1] * j;
                local[2] += d[2] * j;
            }
            norm_or_z(d)
        } else {
            [0.0, 0.0, 0.0]
        };
        return (
            [
                origin[0] + -local[1],
                origin[1] + local[0],
                origin[2] + local[2],
            ],
            rot90(dir),
        );
    }
    let mut shell: Option<[f32; 3]> = None;
    if def.shape == ParticleShape::Sphere {
        let r = now.area_length + rand01(rng) * (now.area_width - now.area_length).max(0.0);
        let lat = rand_s11(rng) * now.vertical_range;
        let lon = rand_s11(rng) * now.horizontal_range;
        let (slat, clat) = lat.sin_cos();
        let (slon, clon) = lon.sin_cos();
        let s = [clat * clon, clat * slon, slat];
        local = [r * s[0], r * s[1], r * s[2]];
        shell = Some(s);
    } else {
        local = [
            rand_s11(rng) * 0.5 * now.area_length,
            rand_s11(rng) * 0.5 * now.area_width,
            0.0,
        ];
    }
    dir = if now.z_source != 0.0 {
        norm_or_z([local[0], local[1], local[2] - now.z_source])
    } else if let Some(s) = shell {
        if def.sphere_up() {
            [0.0, 0.0, 1.0]
        } else {
            s
        }
    } else {
        let theta = rand_s11(rng) * now.vertical_range;
        let phi = rand_s11(rng) * now.horizontal_range;
        let (st, ct) = theta.sin_cos();
        let (sp, cp) = phi.sin_cos();
        [st * cp, st * sp, ct]
    };
    // The fixed R(+Z, 90°) frame every M2 emitter prepends.
    dir = rot90(dir);
    (
        [
            origin[0] + -local[1],
            origin[1] + local[0],
            origin[2] + local[2],
        ],
        dir,
    )
}

fn norm_or_z(v: [f32; 3]) -> [f32; 3] {
    let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if l > 1e-6 {
        [v[0] / l, v[1] / l, v[2] / l]
    } else {
        [0.0, 0.0, 1.0]
    }
}

/// Closed form of the client integrator (pos += v·dt; v.z -= g·dt; drag
/// v -= min(dt·drag,1)·v), drag as exponential decay. `drag` is the authored
/// per-second factor and may be negative (accelerating emitters).
fn integrate(p0: [f32; 3], v0: [f32; 3], g: f32, drag: f32, t: f32) -> [f32; 3] {
    if drag.abs() < 1e-4 {
        return [
            p0[0] + v0[0] * t,
            p0[1] + v0[1] * t,
            p0[2] + v0[2] * t - 0.5 * g * t * t,
        ];
    }
    // v(t) = (v0 + g/d) e^{-d t} - g/d with g_vec = (0, 0, -g)
    let decay = (-drag * t).exp();
    let k = (1.0 - decay) / drag;
    let gd = -g / drag; // the g_vec/d z term
    [
        p0[0] + v0[0] * k,
        p0[1] + v0[1] * k,
        p0[2] + (v0[2] - gd) * k - gd * t,
    ]
}

/// The velocity the same closed form differentiates to: `v += g·dt` then
/// `v -= min(dt·drag,1)·v` per frame (`0x7b2680`), drag as exponential decay.
fn velocity(v0: [f32; 3], g: f32, drag: f32, t: f32) -> [f32; 3] {
    if drag.abs() < 1e-4 {
        return [v0[0], v0[1], v0[2] - g * t];
    }
    let decay = (-drag * t).exp();
    let gd = -g / drag;
    [v0[0] * decay, v0[1] * decay, (v0[2] - gd) * decay + gd]
}

/// Pose by a `crate::bone_matrix_at` row-major 3x4: a point takes the translation row, a
/// vector only the rotation-and-scale 3x3, which is how the reference turns a birth velocity
/// through the emitter matrix without dragging its origin along.
fn pose(j: &[f32; 16], x: f32, y: f32, z: f32, point: bool) -> (f32, f32, f32) {
    let t = if point { 1.0 } else { 0.0 };
    (
        j[0] * x + j[1] * y + j[2] * z + j[3] * t,
        j[4] * x + j[5] * y + j[6] * z + j[7] * t,
        j[8] * x + j[9] * y + j[10] * z + j[11] * t,
    )
}

static TWINKLE: std::sync::OnceLock<[f32; 128]> = std::sync::OnceLock::new();

fn twinkle_noise(speed: f32, age: f32, phase: u32) -> f32 {
    let lut = TWINKLE.get_or_init(|| {
        let mut s = 0xC0FF_EE11u32;
        let mut t = [0.0f32; 128];
        for v in &mut t {
            *v = rand01(&mut s);
        }
        t
    });
    let idx = (((speed * age).clamp(0.0, 255.0) as u32).wrapping_add(phase) as usize) & 0x7f;
    lut[idx]
}

fn cell_uv(def: &ParticleEmitterDef, idx: u16) -> (f32, f32, f32, f32) {
    let cols = def.tile_cols.max(1);
    let rows = def.tile_rows.max(1);
    let cx = (idx & (cols - 1)) as f32;
    let cy = (idx >> cols.trailing_zeros()) as f32;
    let inv_c = 1.0 / cols as f32;
    let inv_r = 1.0 / rows as f32;
    (
        cx * inv_c,
        cy * inv_r,
        (cx + 1.0) * inv_c,
        (cy + 1.0) * inv_r,
    )
}

/// Number of (texture x blend) groups this model's emitters draw with.
#[no_mangle]
pub extern "C" fn bn_model_particle_group_count(
    world: *const BnWorld,
    model_path: *const c_char,
) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_M2);
    if world.is_null() || model_path.is_null() {
        return 0;
    }
    let Some(p) = cstr_to_str(model_path) else {
        return 0;
    };
    let w = unsafe { &*world };
    load(w, p).map_or(0, |m| m.groups.len() as u32)
}

/// Group `g`'s BLP path (NUL-terminated) and raw blend byte. Returns the path
/// length written, 0 on a miss.
#[no_mangle]
pub extern "C" fn bn_model_particle_group(
    world: *const BnWorld,
    model_path: *const c_char,
    g: u32,
    blend: *mut u32,
    out: *mut c_char,
    cap: u32,
) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_M2);
    if world.is_null() || model_path.is_null() || out.is_null() || cap == 0 {
        return 0;
    }
    let Some(p) = cstr_to_str(model_path) else {
        return 0;
    };
    let w = unsafe { &*world };
    let Some(m) = load(w, p) else { return 0 };
    let Some((tex, raw, _)) = m.groups.get(g as usize) else {
        return 0;
    };
    if !blend.is_null() {
        unsafe { *blend = u32::from(*raw) };
    }
    let bytes = tex.as_bytes();
    let n = bytes.len().min(cap as usize - 1);
    unsafe {
        for i in 0..n {
            *out.add(i) = bytes[i] as c_char;
        }
        *out.add(n) = 0;
    }
    n as u32
}

#[no_mangle]
pub extern "C" fn bn_model_particle_group_no_fog(
    world: *const BnWorld,
    model_path: *const c_char,
    g: u32,
    out_no_fog: *mut u32,
) -> u32 {
    if world.is_null() || model_path.is_null() || out_no_fog.is_null() {
        return 0;
    }
    let Some(p) = cstr_to_str(model_path) else {
        return 0;
    };
    let w = unsafe { &*world };
    let Some(m) = load(w, p) else { return 0 };
    let Some((_, _, no_fog)) = m.groups.get(g as usize) else {
        return 0;
    };
    unsafe { *out_no_fog = u32::from(*no_fog) };
    1
}

/// Fill `out` with this model's particle quads at `time_ms` (model space, UE
/// axes). Answers the total count when `out` is null or `cap` is 0, so the host
/// can size its buffer first.
///
/// `anim_idx` / `anim_time_ms` are the animation the host is drawing this model
/// with; an emitter rides a joint of that pose. Left at 0 they fall back to the
/// model's first clip at the particle clock, which is right for a static doodad
/// and wrong for a creature: its candle flame parked at the Stand-pose hand
/// while the body ran.
///
/// `overlay_*` and `twist_*` are the same upper-body layer and strafe
/// counter-twist the skinning pass composes. A swing lives only in the overlay,
/// so without them the flame rides the running arm but never the attack.
#[no_mangle]
pub extern "C" fn bn_model_particles(
    world: *const BnWorld,
    model_path: *const c_char,
    time_ms: f32,
    anim_idx: u32,
    anim_time_ms: f32,
    overlay_anim: u32,
    overlay_ms: u32,
    overlay_weight: f32,
    twist_spine: f32,
    twist_head: f32,
    out: *mut BnParticleQuad,
    cap: u32,
) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_M2);
    if world.is_null() || model_path.is_null() {
        return 0;
    }
    let Some(p) = cstr_to_str(model_path) else {
        return 0;
    };
    let w = unsafe { &*world };
    let Some(m) = load(w, p) else { return 0 };

    let time_s = (time_ms * 0.001).max(0.0);
    // The model plays its Stand sequence; a gseq clock is shared wall time.
    let elapsed = time_s;
    let shared_now = f64::from(time_s);
    let mut written = 0u32;
    let mut total = 0u32;

    for (ei, def) in m.defs.iter().enumerate() {
        let Some(group) = m.group_of[ei] else {
            continue;
        };
        let now = def.params.sample(Some(0), elapsed, shared_now);
        let rate = def.timing.rate(Some(0), elapsed, shared_now);
        let life = now.lifespan.max(0.01);
        let count = ((rate * life).ceil() as u32).min(256);
        if count == 0 {
            continue;
        }
        let g = now.gravity;
        // The reference's two storage modes (`ParticleEmitterDef::model_space`, file flag 0x10):
        // a world-mode emitter bakes each birth through the emitter matrix it has *at that
        // instant* (`0x7b8b0f`, `0x7b8acf`) and integrates in world space from then on, so a
        // moving bone leaves a trail of motes behind it; a model-mode emitter stores the birth
        // locally and the draw re-applies the *live* matrix (`0x7b8aa5`, `0x7b3efb`), so its
        // cloud rides the bone. Sampling the wrong one is what made the login booth's embers
        // clump on the statues instead of hanging in the air they were born into.
        let anchored = !def.model_space();
        // The joint as the host draws it: the live clip at `ms` (a model clock,
        // so a birth `age` ago is the pose `age` ago), or, with no clip given,
        // the model's first sequence at the absolute clock as before.
        let live = anim_time_ms > 0.0;
        let posed = overlay_weight > 0.0 || twist_spine != 0.0 || twist_head != 0.0;
        let joint_at = |ms: u32| -> Option<crate::BnMat4> {
            if def.bone == u16::MAX || def.bone as usize >= m.bones.len() {
                return None;
            }
            let back = ms.saturating_sub(time_ms.max(0.0) as u32);
            let pose_ms = if live {
                (anim_time_ms.max(0.0) as u32).saturating_sub(back)
            } else {
                ms
            };
            if !posed {
                return Some(crate::bone_matrix_at(
                    &m.bones,
                    anim_idx as usize,
                    pose_ms,
                    pose_ms,
                    &[],
                    def.bone as usize,
                ));
            }
            // The body the host actually draws: the swing's overlay over the upper-body
            // subtree and the strafe counter-twist, composed exactly as the skinning pass
            // composes them. The candle rides a bone under SpineLow, so a clip that lifts
            // the hand only reaches the flame through this layer.
            let mut mats = crate::masked_bone_matrices(
                &m.bones,
                &[],
                (anim_idx as usize, pose_ms, pose_ms),
                (
                    overlay_anim as usize,
                    overlay_ms.saturating_sub(back),
                    overlay_ms.saturating_sub(back),
                ),
                overlay_weight,
                &crate::upper_subtree(&m.bones, 4),
            );
            crate::twist_pose(&m.bones, &mut mats, twist_spine, twist_head);
            mats.get(def.bone as usize).copied()
        };
        // The emitter's own clock when the model was posed at `ms` (negative ages clamp to the
        // first cycle, the same clock a looping clip replays).
        let clock_at = |ms: f32| -> (f32, f64) {
            let s = (ms * 0.001).max(0.0);
            (s, f64::from(s))
        };
        // A tail emitter writes a second quad (`CParticleEmitter2::WriteQuads`, flag 0x8): the
        // streak behind the particle, `|velocity| * tail_time` long. `both` writes the square and
        // the streak, four vertices each (`m_vertsPerParticle` is 4 per head or tail). A host
        // that cannot streak gets no tail quads at all (see `TAIL_QUADS`).
        let emit_tail = tail_quads();
        let nquads = match def.head_tail {
            2 if emit_tail => 2,
            1 if emit_tail => 1,
            1 => 0,
            _ => 1,
        };
        for k in 0..count {
            let cycles = time_s / life + k as f32 / count as f32;
            let epoch = cycles.floor() as u32;
            let u_age = (cycles - cycles.floor()).clamp(0.0, 1.0);
            let age = u_age * life;
            let mut rng = mix_seed(k, epoch, ei as u32);

            // Every track is sampled on the frame the particle is born, not the frame it is
            // drawn: the kernel, the speed and the lifetime all come from the birth clock.
            let birth_ms = time_ms - age * 1000.0;
            let (birth_s, birth_g) = clock_at(birth_ms);
            let born = if anchored {
                def.params.sample(Some(0), birth_s, birth_g)
            } else {
                now
            };
            let (p0, dir) = emit_local(def, &born, &mut rng);
            let speed = born.emission_speed * (1.0 + born.speed_variation * rand_s11(&mut rng));
            let v0 = [dir[0] * speed, dir[1] * speed, dir[2] * speed];
            let (p0x, p0y, p0z) = wow_vec_to_ue(p0[0], p0[1], p0[2]);
            let (vx0, vy0, vz0) = wow_vec_to_ue(v0[0], v0[1], v0[2]);
            let (local, vel, joint) = if anchored {
                let j = joint_at(birth_ms.max(0.0) as u32);
                let (bx, by, bz) = match j {
                    Some(j) => pose(&j, p0x, p0y, p0z, true),
                    None => (p0x, p0y, p0z),
                };
                let (ivx, ivy, ivz) = match j {
                    Some(j) => pose(&j, vx0, vy0, vz0, false),
                    None => (vx0, vy0, vz0),
                };
                // The streak runs along the velocity the integrator holds at this age, in the
                // same space the position was integrated in.
                let vel = velocity([ivx, ivy, ivz], g, def.drag, age);
                (
                    integrate([bx, by, bz], [ivx, ivy, ivz], g, def.drag, age),
                    vel,
                    None,
                )
            } else {
                let local = integrate([p0x, p0y, p0z], [vx0, vy0, vz0], g, def.drag, age);
                let vel = velocity([vx0, vy0, vz0], g, def.drag, age);
                (local, vel, joint_at(time_ms.max(0.0) as u32))
            };

            let ol = def.over_life.sample(u_age);
            let noise = twinkle_noise(def.twinkle_speed, age, rng & 0x7f);
            if def.twinkle_percent < 1.0 && noise > def.twinkle_percent {
                continue;
            }
            let half = ol.size * def.twinkle(noise);
            if half <= 0.0 {
                continue;
            }
            total += nquads;
            if out.is_null() || written + nquads > cap {
                continue;
            }
            let (u0, v0c, u1, v1c) = cell_uv(def, ol.head_cell);
            let phase_bit = (rng & 0x20) != 0;
            let mut spin = def.spin * age;
            if spin < 0.0 && phase_bit {
                spin = -spin;
            }
            let (qx, qy, qz) = match joint {
                Some(j) => pose(&j, local[0], local[1], local[2], true),
                None => (local[0], local[1], local[2]),
            };
            // The tail's reach: `+0xb4`, capped at the distance actually travelled under file
            // flag 0x400, so a young particle has a short streak rather than a full-length one.
            let tail_t = if def.tail_time <= 0.0 || def.head_tail == 0 {
                0.0
            } else if def.tail_clamps_to_age() {
                def.tail_time.min(age)
            } else {
                def.tail_time
            };
            let vmag = (vel[0] * vel[0] + vel[1] * vel[1] + vel[2] * vel[2]).sqrt();
            let tmag = vmag * tail_t;
            let (tvx, tvy, tvz) = if tmag > 0.0 {
                let ul = vmag.max(1.0e-6);
                let t = [vel[0] * tmag / ul, vel[1] * tmag / ul, vel[2] * tmag / ul];
                match joint {
                    Some(j) => {
                        let (x, y, z) = pose(&j, t[0], t[1], t[2], false);
                        (x, y, z)
                    }
                    None => (t[0], t[1], t[2]),
                }
            } else {
                (0.0, 0.0, 0.0)
            };
            let (tu0, tv0c, tu1, tv1c) = cell_uv(def, ol.tail_cell);
            let quad = BnParticleQuad {
                x: qx,
                y: qy,
                z: qz,
                size: half,
                r: ol.color[0],
                g: ol.color[1],
                b: ol.color[2],
                a: ol.color[3],
                u0,
                v0: v0c,
                u1,
                v1: v1c,
                spin,
                group,
                flat: u32::from(def.xy_quad()),
                tx: 0.0,
                ty: 0.0,
                tz: 0.0,
            };
            // SAFETY: written + nquads <= cap, so both indices are inside `out`.
            unsafe {
                if def.head_tail != 1 {
                    *out.add(written as usize) = quad;
                    written += 1;
                }
                if def.head_tail != 0 && emit_tail {
                    *out.add(written as usize) = BnParticleQuad {
                        u0: tu0,
                        v0: tv0c,
                        u1: tu1,
                        v1: tv1c,
                        tx: tvx,
                        ty: tvy,
                        tz: tvz,
                        ..quad
                    };
                    written += 1;
                }
            }
        }
    }
    total
}

// ---------------------------------------------------------------------------------------------
// Stateful emitter simulation (`bn_model_particles_v2`): the 1.12 client's own pool law (the
// same simulation `benilla-world::particles` runs: integrate, emission gate, bursts, over-life
// draw sampling), one pool per emitter per placed model instance. The host passes an absolute
// clock; a repeat call at the same clock answers from the cached quads instead of stepping again.
// ---------------------------------------------------------------------------------------------

use glam::Vec3;
use std::sync::atomic::AtomicU64;

/// A backstop cap on one emitter's live particles; a campfire's steady state is about 30 + 24.
const MAX_PARTICLES: usize = 1024;

/// A 3x4 row-major affine in the FFI's model-space UE axes (same layout as `BnMat4`'s top rows).
#[derive(Clone, Copy)]
struct Affine34 {
    r: [[f32; 4]; 3],
}

impl Affine34 {
    fn identity() -> Self {
        Self {
            r: [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
            ],
        }
    }

    fn from_mat(j: &crate::BnMat4) -> Self {
        Self {
            r: [
                [j[0], j[1], j[2], j[3]],
                [j[4], j[5], j[6], j[7]],
                [j[8], j[9], j[10], j[11]],
            ],
        }
    }

    fn point(&self, p: [f32; 3]) -> [f32; 3] {
        [
            self.r[0][0] * p[0] + self.r[0][1] * p[1] + self.r[0][2] * p[2] + self.r[0][3],
            self.r[1][0] * p[0] + self.r[1][1] * p[1] + self.r[1][2] * p[2] + self.r[1][3],
            self.r[2][0] * p[0] + self.r[2][1] * p[1] + self.r[2][2] * p[2] + self.r[2][3],
        ]
    }

    fn vec(&self, v: [f32; 3]) -> [f32; 3] {
        [
            self.r[0][0] * v[0] + self.r[0][1] * v[1] + self.r[0][2] * v[2],
            self.r[1][0] * v[0] + self.r[1][1] * v[1] + self.r[1][2] * v[2],
            self.r[2][0] * v[0] + self.r[2][1] * v[1] + self.r[2][2] * v[2],
        ]
    }
}

/// One live particle, in the frame file flag `0x10` picks (clear = world mode baked in the
/// emitter joint at birth; set = model mode in WoW model axes, the draw re-applies the joint).
struct Particle {
    pos: Vec3,
    vel: Vec3,
    age: f32,
    life: f32,
    phase: u32,
    fresh: bool,
}

struct EmitterState {
    particles: Vec<Particle>,
    accumulator: f32,
    gate_prev: bool,
    rng: u32,
}

struct InstanceState {
    path: String,
    last_time_ms: f32,
    last_used: u64,
    emitters: Vec<EmitterState>,
    last_quads: Vec<BnParticleQuadV2>,
}

static INSTANCES: std::sync::OnceLock<Mutex<HashMap<(usize, u64), InstanceState>>> =
    std::sync::OnceLock::new();
static INSTANCE_CLOCK: AtomicU64 = AtomicU64::new(1);

fn instances() -> &'static Mutex<HashMap<(usize, u64), InstanceState>> {
    INSTANCES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The full posed palette for one pose clock, with billboard bones turned to the camera exactly
/// as the skinned palette is. Every emitter under a turned bone then inherits the camera-facing
/// frame, which is what keeps an orbiting cloud on the billboard disc (the login screen's
/// `ENERGY1` ring) instead of in the authored vertical plane.
fn pose_palette(
    m: &ParticleModel,
    pose_ms: u32,
    anim_idx: u32,
    overlay_anim: u32,
    overlay_ms: u32,
    overlay_weight: f32,
    twist_spine: f32,
    twist_head: f32,
    posed: bool,
    camera: &[f32],
) -> Vec<crate::BnMat4> {
    let mut mats = if !posed {
        (0..m.bones.len())
            .map(|i| crate::bone_matrix_at(&m.bones, anim_idx as usize, pose_ms, pose_ms, &[], i))
            .collect()
    } else {
        let mut mats = crate::masked_bone_matrices(
            &m.bones,
            &[],
            (anim_idx as usize, pose_ms, pose_ms),
            (overlay_anim as usize, overlay_ms, overlay_ms),
            overlay_weight,
            &crate::upper_subtree(&m.bones, 4),
        );
        crate::twist_pose(&m.bones, &mut mats, twist_spine, twist_head);
        mats
    };
    if camera.len() >= 9 {
        if let Some(cached) = m.cached.as_ref() {
            crate::apply_billboards(
                cached.format.model(),
                &m.non_separable,
                &mut mats,
                camera,
            );
        }
    }
    mats
}

fn copy_quads_v2(quads: &[BnParticleQuadV2], out: *mut BnParticleQuadV2, cap: u32) -> u32 {
    let total = quads.len() as u32;
    if out.is_null() || cap == 0 {
        return total;
    }
    let n = total.min(cap) as usize;
    unsafe {
        std::ptr::copy_nonoverlapping(quads.as_ptr(), out, n);
    }
    total
}

/// Stateful M2 particle simulation, the 1.12 client's pool law: every emitter keeps its own live
/// pool across calls instead of being resampled as a steady ring.
///
/// `instance` is a host-stable key for one placed model (an actor or one doodad placement): the
/// pool persists across calls, so emitters accumulate, integrate and age as they do in the
/// client. `time_ms` is this instance's absolute clock; a repeat call with the same clock returns
/// the cached quads (and the total count when `out` is null / `cap` is 0 or too small). `dt` is
/// derived from consecutive clocks and clamped to 0.1 s like the renderer's frame step.
///
/// `camera` is forward/right/up in the model's own UE axes (the billboard palette replacement);
/// `cam_dist` (yards) scales emission by the reference's emission LOD
/// `clamp(1 − (dist − 50)·0.02, 0.25, 1)`; `alpha` scales particle alpha (the model's render
/// alpha); `flags` bit 0 suppresses tail quads.
#[no_mangle]
pub extern "C" fn bn_model_particles_v2(
    world: *const BnWorld,
    model_path: *const c_char,
    instance: u64,
    time_ms: f32,
    anim_idx: u32,
    anim_time_ms: f32,
    overlay_anim: u32,
    overlay_ms: u32,
    overlay_weight: f32,
    twist_spine: f32,
    twist_head: f32,
    camera: *const f32,
    cam_dist: f32,
    alpha: f32,
    flags: u32,
    out: *mut BnParticleQuadV2,
    cap: u32,
) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_M2);
    if world.is_null() || model_path.is_null() || !time_ms.is_finite() {
        return 0;
    }
    let Some(p) = cstr_to_str(model_path) else {
        return 0;
    };
    let w = unsafe { &*world };
    let Some(m) = load(w, p) else { return 0 };
    let camera: &[f32] = if camera.is_null() {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(camera, 9) }
    };
    let key = (world as usize, instance);
    let stamp = INSTANCE_CLOCK.fetch_add(1, Ordering::Relaxed);
    let Ok(mut map) = instances().lock() else {
        return 0;
    };
    // Drop stale pools now and then so an actor churn cannot grow the map without bound.
    if map.len() > 4096 {
        let mut ages: Vec<((usize, u64), u64)> = map.iter().map(|(k, v)| (*k, v.last_used)).collect();
        ages.sort_by_key(|&(_, used)| used);
        for (k, _) in ages.into_iter().take(map.len() - 2048) {
            map.remove(&k);
        }
    }
    let entry = map.entry(key).or_insert_with(|| InstanceState {
        path: String::new(),
        last_time_ms: f32::NAN,
        last_used: stamp,
        emitters: Vec::new(),
        last_quads: Vec::new(),
    });
    let mut reset = entry.path != p;
    if !reset && entry.last_time_ms.is_finite() && time_ms + 0.5 < entry.last_time_ms {
        reset = true;
    }
    if reset {
        entry.path = p.to_string();
        entry.last_time_ms = f32::NAN;
        entry.emitters = (0..m.defs.len())
            .map(|ei| EmitterState {
                particles: Vec::new(),
                accumulator: 0.0,
                gate_prev: false,
                rng: mix_seed(instance as u32, (instance >> 32) as u32, ei as u32) | 1,
            })
            .collect();
        entry.last_quads.clear();
    }
    let first = !entry.last_time_ms.is_finite();
    // The same clock again: the host's count fallback, answer from the cache.
    if !first && (time_ms - entry.last_time_ms).abs() <= 1e-3 {
        entry.last_used = stamp;
        return copy_quads_v2(&entry.last_quads, out, cap);
    }
    let dt = if first {
        0.0
    } else {
        ((time_ms - entry.last_time_ms) * 0.001).clamp(0.0, 0.1)
    };
    entry.last_time_ms = time_ms;
    entry.last_used = stamp;

    let time_s = (time_ms * 0.001).max(0.0);
    let live = anim_time_ms > 0.0;
    let posed = overlay_weight > 0.0 || twist_spine != 0.0 || twist_head != 0.0;
    let pose_ms = if live {
        anim_time_ms.max(0.0) as u32
    } else {
        time_ms.max(0.0) as u32
    };
    let pose = pose_palette(
        &m,
        pose_ms,
        anim_idx,
        overlay_anim,
        overlay_ms,
        overlay_weight,
        twist_spine,
        twist_head,
        posed,
        camera,
    );
    let alpha = if alpha.is_finite() {
        alpha.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let dist_lod = if cam_dist.is_finite() && cam_dist > 0.0 {
        (1.0 - (cam_dist - 50.0) * 0.02).clamp(0.25, 1.0)
    } else {
        1.0
    };
    let suppress_tails = flags & 1 != 0;
    let (clock_seq, elapsed, shared_now) = if live {
        (
            Some(anim_idx as usize),
            (anim_time_ms * 0.001).max(0.0),
            f64::from(time_s),
        )
    } else {
        (Some(0usize), time_s, f64::from(time_s))
    };

    let mut quads: Vec<BnParticleQuadV2> = Vec::new();
    for (ei, def) in m.defs.iter().enumerate() {
        let es = &mut entry.emitters[ei];
        let joint = if def.bone == u16::MAX {
            Affine34::identity()
        } else {
            pose.get(def.bone as usize)
                .map_or(Affine34::identity(), Affine34::from_mat)
        };
        let model_space = def.model_space();
        let now = def.params.sample(clock_seq, elapsed, shared_now);
        let raw_rate = def.timing.rate(clock_seq, elapsed, shared_now);
        let emitting = def.timing.emitting(clock_seq, elapsed, shared_now);
        let kill_origin = if def.kill_outbound() {
            Some(if model_space {
                Vec3::from(def.position)
            } else {
                let ue = [def.position[0], -def.position[1], def.position[2]];
                Vec3::from(joint.point(ue))
            })
        } else {
            None
        };
        // 1. One integrator step (the 1.12 reference's `0x7b2680` law): age and kill, integrate
        //    along velocity, gravity on Z (both storage frames are Z-up), drag, kill-outbound.
        let g = now.gravity;
        es.particles.retain_mut(|pt| {
            pt.age += dt;
            if pt.age >= pt.life {
                return false;
            }
            pt.fresh = false;
            let step_vel = pt.vel;
            pt.pos += pt.vel * dt;
            pt.pos.z -= 0.5 * g * dt * dt;
            pt.vel.z -= g * dt;
            if def.drag != 0.0 {
                let f = (dt * def.drag).min(1.0);
                pt.vel -= f * pt.vel;
            }
            if let Some(origin) = kill_origin {
                if step_vel.dot(pt.pos - origin) > 0.0 {
                    return false;
                }
            }
            true
        });
        // 2. Emission gate: a continuous emitter pours `rate · dist_lod · dt`; a burst loads
        //    `ftol(rate · dist_lod)` once on the gate's rising edge and re-arms when it falls.
        if !emitting {
            es.accumulator = 0.0;
        }
        let rate = if emitting { raw_rate.max(0.0) } else { 0.0 };
        let gate = rate > 0.0;
        if def.burst() {
            if gate && !es.gate_prev {
                es.accumulator = (rate * dist_lod).trunc();
            }
        } else if gate {
            es.accumulator += rate * dist_lod * dt;
        }
        es.gate_prev = gate;
        while es.accumulator >= 1.0 && es.particles.len() < MAX_PARTICLES {
            es.accumulator -= 1.0;
            let (base, dir) = emit_local(def, &now, &mut es.rng);
            let speed = now.emission_speed * (1.0 + now.speed_variation * rand_s11(&mut es.rng));
            // Model mode stores WoW model space and the draw re-applies the joint; world mode
            // bakes the joint at birth into the output space (UE model axes, Z up) and
            // integrates from there, so a moving bone leaves a trail behind it.
            let (pos, vel) = if model_space {
                (Vec3::from(base), Vec3::from(dir) * speed)
            } else {
                let b = joint.point([base[0], -base[1], base[2]]);
                let d = joint.vec([dir[0] * speed, -dir[1] * speed, dir[2] * speed]);
                (Vec3::from(b), Vec3::from(d))
            };
            let phase = next_u32(&mut es.rng);
            let age = if def.burst() {
                0.0
            } else {
                rand01(&mut es.rng) * dt.min(0.1)
            };
            es.particles.push(Particle {
                pos,
                vel,
                age,
                life: now.lifespan.max(0.001),
                phase,
                fresh: true,
            });
        }
        let Some(group) = m.group_of[ei] else {
            continue;
        };
        // 3. Draw sampling (the 1.12 quad writer): twinkle gate, over-life colour/size/cells,
        //    spin sign, head and tail cells, and the tail reach `-velocity · tail_time`.
        for pt in &es.particles {
            let noise = twinkle_noise(def.twinkle_speed, pt.age, pt.phase);
            if def.twinkle_percent < 1.0 && noise > def.twinkle_percent {
                continue;
            }
            let u_age = (pt.age / pt.life).clamp(0.0, 1.0);
            let ol = def.over_life.sample(u_age);
            let half = ol.size * def.twinkle(noise);
            if half <= 0.0 {
                continue;
            }
            let center = if model_space {
                joint.point([pt.pos.x, -pt.pos.y, pt.pos.z])
            } else {
                pt.pos.to_array()
            };
            let vel = if model_space {
                joint.vec([pt.vel.x, -pt.vel.y, pt.vel.z])
            } else {
                pt.vel.to_array()
            };
            let angle = def.spin * pt.age;
            let spin = if angle < 0.0 && pt.phase & 0x20 != 0 {
                -angle
            } else {
                angle
            };
            let draws_head = def.head_tail != 1;
            let draws_tail = def.head_tail != 0;
            let tail_time = if !draws_tail || def.tail_time <= 0.0 {
                0.0
            } else if def.tail_clamps_to_age() {
                def.tail_time.min(pt.age)
            } else {
                def.tail_time
            };
            let head_quad = BnParticleQuadV2 {
                x: center[0],
                y: center[1],
                z: center[2],
                size: half,
                r: ol.color[0],
                g: ol.color[1],
                b: ol.color[2],
                a: ol.color[3] * alpha,
                u0: 0.0,
                v0: 0.0,
                u1: 1.0,
                v1: 1.0,
                spin: if def.spin != 0.0 { spin } else { 0.0 },
                group,
                flat: u32::from(def.xy_quad()),
                tx: 0.0,
                ty: 0.0,
                tz: 0.0,
                half_y: half,
            };
            if draws_head {
                let (u0, v0c, u1, v1c) = cell_uv(def, ol.head_cell);
                quads.push(BnParticleQuadV2 {
                    u0,
                    v0: v0c,
                    u1,
                    v1: v1c,
                    ..head_quad
                });
            }
            if draws_tail && !suppress_tails {
                let (u0, v0c, u1, v1c) = cell_uv(def, ol.tail_cell);
                quads.push(BnParticleQuadV2 {
                    u0,
                    v0: v0c,
                    u1,
                    v1: v1c,
                    // The streak runs behind the particle along its motion, unrotated.
                    spin: 0.0,
                    // The streak is half_x wide; its degenerate billboard fallback is square.
                    half_y: half,
                    tx: -vel[0] * tail_time,
                    ty: -vel[1] * tail_time,
                    tz: -vel[2] * tail_time,
                    ..head_quad
                });
            }
        }
    }
    entry.last_quads = quads;
    copy_quads_v2(&entry.last_quads, out, cap)
}
