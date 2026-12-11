//! CWater0Ripple foam and the underwater DriftCloud, ported from benilla-world.
//!
//! The FFI owns the reference's simulation and texgen; the host only uploads the three BLPs and
//! draws the returned world-space quads.

use benilla_formats::LiquidKind;

use crate::selection_ring::BnEffectVertex;
use crate::{net, player::Player, BnWorld};

const FOAM_POOL: usize = 128;
const RING_TEXTURE: usize = 0;
const WAKE_TEXTURE: usize = 1;
const RING_INTERVAL: (f32, f32) = (0.4, 0.45);
const ONESHOT_DEPTH_FRAC: f32 = 0.4;
const GATE_DEPTH_FRAC: f32 = 2.0;
const COLLISION_HEIGHT: f32 = 2.027_777_7;
const MOVE_EPSILON: f32 = 0.5;
const TURN_EPSILON: f32 = 0.35;

const COUNT: usize = 4000;
const BOX_EDGE: f32 = 30.0;
const BOX_HALF: f32 = BOX_EDGE * 0.5;
const SCALE_WATER: f32 = 1.0 / 36.0;
const SCALE_MAGMA: f32 = 1.0 / 9.0;
const GUST_FREQ_UNIT: f32 = 0.0125;
const GUST_AMP_UNIT: f32 = 0.005;
const GUST_RISE: f32 = 0.25;
const GUST_REF_HZ: f32 = 60.0;
const SUBMIT_CAP: usize = 666;
const MAGMA_SINK: f32 = -0.02;
const CELL: f32 = 51.0 / 256.0;
const ATLAS: [(f32, f32); 13] = [
    (0.0, 0.0),
    (1.0, 0.0),
    (2.0, 0.0),
    (3.0, 0.0),
    (0.0, 1.0),
    (1.0, 1.0),
    (2.0, 1.0),
    (3.0, 1.0),
    (4.0, 0.0),
    (0.0, 2.0),
    (1.0, 2.0),
    (2.0, 2.0),
    (3.0, 2.0),
];
const CELLS_WATER: [usize; 8] = [0, 1, 2, 3, 4, 5, 6, 7];
const CELLS_MAGMA: [usize; 8] = [9, 10, 11, 12, 9, 10, 11, 12];

#[derive(Clone, Copy)]
struct Foam {
    center: [f32; 2],
    surface: f32,
    heading: f32,
    size0: f32,
    growth: f32,
    lifetime: f32,
    peak: f32,
    born: f32,
    texture: usize,
}

#[derive(Clone, Copy, Default)]
struct Mote {
    pos: [f32; 3],
    edge: f32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DriftMode {
    Water,
    Magma,
}

impl DriftMode {
    fn base(self) -> f32 {
        match self {
            Self::Water => SCALE_WATER,
            Self::Magma => SCALE_MAGMA,
        }
    }

    fn cells(self) -> &'static [usize; 8] {
        match self {
            Self::Water => &CELLS_WATER,
            Self::Magma => &CELLS_MAGMA,
        }
    }
}

pub struct State {
    foam: Vec<Foam>,
    cursor: usize,
    last_pos: Option<[f32; 3]>,
    last_yaw: Option<f32>,
    ready: f32,
    wading: bool,
    now: f32,
    rng: u32,
    motes: Vec<Mote>,
    last_cam: [f32; 3],
    drift_mode: Option<DriftMode>,
    drift_was: Option<Option<LiquidKind>>,
    gust_dir: [f32; 3],
    gust_freq: f32,
    gust_phase: f32,
    gust_amp: f32,
}

impl Default for State {
    fn default() -> Self {
        Self {
            foam: Vec::with_capacity(FOAM_POOL),
            cursor: 0,
            last_pos: None,
            last_yaw: None,
            ready: 0.0,
            wading: false,
            now: 0.0,
            rng: 0x5eed_f0a5,
            motes: vec![Mote::default(); COUNT],
            last_cam: [0.0; 3],
            drift_mode: None,
            drift_was: None,
            gust_dir: [1.0, 0.0, 0.0],
            gust_freq: GUST_FREQ_UNIT,
            gust_phase: 0.0,
            gust_amp: GUST_AMP_UNIT,
        }
    }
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

fn wake_cooldown(speed: f32, rng: &mut u32) -> f32 {
    (0.9 + 0.2 * rand01(rng)) * 0.625 / speed.clamp(0.1, 20.0)
}

fn foam_params(
    translating: Option<(f32, f32)>,
    oneshot: bool,
    scale: f32,
    gate: f32,
    depth: f32,
    rng: &mut u32,
) -> Option<(f32, f32, f32, f32, usize)> {
    if depth <= 0.0 || depth >= gate {
        return None;
    }
    let mut uni = |a: f32, b: f32| a + (b - a) * rand01(rng);
    let mut size0 = (scale * (1.0 / 3.0) * uni(0.9, 1.1)).clamp(1.0 / 3.0, 5.0 / 3.0);
    let mut lifetime = uni(0.6, 0.7);
    let mut growth = uni(1.0, 1.5);
    let mut alpha = 1.0 / 6.0;
    let ring = oneshot || translating.is_none();
    if let Some((speed, _)) = translating {
        growth *= speed.min(20.0) / 2.5;
    } else if !oneshot {
        alpha *= 0.8;
        growth *= 0.25;
        size0 *= 0.6;
    }
    let half = gate * 0.5;
    if depth > half {
        let k = 0.5 + 0.5 * (gate - depth) / half;
        alpha *= k;
        lifetime *= k;
        size0 *= k;
    }
    let texture = if ring { RING_TEXTURE } else { WAKE_TEXTURE };
    Some((size0, growth, lifetime, (6.0 * alpha).min(1.0), texture))
}

fn record_size(f: &Foam, now: f32) -> f32 {
    f.size0 + f.growth * (now - f.born)
}

fn record_alpha(f: &Foam, now: f32) -> f32 {
    let age = (now - f.born) / f.lifetime;
    if age <= 0.4 {
        f.peak * (age / 0.4).max(0.0)
    } else {
        f.peak * (1.0 - (age - 0.4) / 0.6).max(0.0)
    }
}

fn foam_uv(f: &Foam, size: f32, p: [f32; 2]) -> [f32; 2] {
    let dx = p[0] - f.center[0];
    let dy = p[1] - f.center[1];
    let (s, c) = f.heading.sin_cos();
    let inv = 1.0 / (2.0 * size);
    [
        (-s * dx + c * dy) * inv + 0.5,
        (-c * dx - s * dy) * inv + 0.5,
    ]
}

impl State {
    fn update_foam(&mut self, player: Option<&Player>, dt: f32) {
        self.now += dt.max(0.0);
        let now = self.now;
        self.foam.retain(|f| now - f.born < f.lifetime);
        let Some(player) = player else {
            return;
        };
        let contact = player.water_contact();
        let pos = player.water_position();
        let yaw = player.water_yaw();
        let previous = self.last_pos.replace(pos);
        let previous_yaw = self.last_yaw.replace(yaw);
        let speed = previous.map_or(0.0, |p| {
            ((pos[0] - p[0]).powi(2) + (pos[1] - p[1]).powi(2)).sqrt() / dt.max(1.0e-4)
        });
        let turning = previous_yaw.is_some_and(|y| (yaw - y).abs() > TURN_EPSILON);
        let Some((kind, surface)) = contact else {
            self.wading = false;
            return;
        };
        if !matches!(
            kind,
            LiquidKind::Still | LiquidKind::Ocean | LiquidKind::Rapids
        ) {
            return;
        }
        let depth = surface - pos[2];
        let gate = (GATE_DEPTH_FRAC * COLLISION_HEIGHT).max(1.0);
        let wading_now = depth > ONESHOT_DEPTH_FRAC * COLLISION_HEIGHT;
        let oneshot = wading_now != self.wading;
        self.wading = wading_now;
        if !oneshot && self.now < self.ready {
            return;
        }
        let translating = if player.is_swimming() && speed > MOVE_EPSILON {
            let heading =
                (pos[1] - previous.unwrap_or(pos)[1]).atan2(pos[0] - previous.unwrap_or(pos)[0]);
            Some((speed, heading))
        } else {
            None
        };
        let scale = net::ui_self_fields()
            .and_then(|f| f.object_scale_x())
            .filter(|s| *s > 0.0)
            .unwrap_or(1.0);
        let Some((size0, growth, lifetime, peak, texture)) =
            foam_params(translating, oneshot, scale, gate, depth, &mut self.rng)
        else {
            return;
        };
        let heading =
            translating.map_or_else(|| rand01(&mut self.rng) * std::f32::consts::TAU, |(_, h)| h);
        if self.foam.len() == FOAM_POOL {
            self.foam[self.cursor] = Foam {
                center: [pos[0], pos[1]],
                surface,
                heading,
                size0,
                growth,
                lifetime,
                peak,
                born: self.now,
                texture,
            };
            self.cursor = (self.cursor + 1) % FOAM_POOL;
        } else {
            self.foam.push(Foam {
                center: [pos[0], pos[1]],
                surface,
                heading,
                size0,
                growth,
                lifetime,
                peak,
                born: self.now,
                texture,
            });
        }
        self.ready = if oneshot {
            self.now
        } else if translating.is_none() && !turning {
            self.now + RING_INTERVAL.0 + (RING_INTERVAL.1 - RING_INTERVAL.0) * rand01(&mut self.rng)
        } else if turning {
            self.now + RING_INTERVAL.0 + (RING_INTERVAL.1 - RING_INTERVAL.0) * rand01(&mut self.rng)
        } else {
            self.now + wake_cooldown(translating.map_or(0.0, |(s, _)| s), &mut self.rng)
        };
    }

    pub fn fill_foam(&self, player: Option<&Player>, out: *mut BnEffectVertex, cap: u32) -> u32 {
        if out.is_null() || cap == 0 {
            return (self.foam.len() * 6) as u32;
        }
        let mut written = 0usize;
        for f in &self.foam {
            let size = record_size(f, self.now);
            let alpha = record_alpha(f, self.now);
            if alpha <= 0.0 {
                continue;
            }
            let (s, c) = f.heading.sin_cos();
            let corners = [
                [f.center[0] - c * size, f.center[1] - s * size],
                [f.center[0] + s * size, f.center[1] - c * size],
                [f.center[0] + c * size, f.center[1] + s * size],
                [f.center[0] - s * size, f.center[1] + c * size],
            ];
            for i in [0, 1, 2, 0, 2, 3] {
                if written >= cap as usize {
                    return written as u32;
                }
                let p = corners[i];
                let mut uv = foam_uv(f, size, p);
                if f.texture == WAKE_TEXTURE {
                    uv[0] += 2.0;
                }
                let surface = player
                    .and_then(|player| player.liquid_at(p[0], p[1], f.surface + 1.0))
                    .map_or(f.surface, |(_, z)| z);
                unsafe {
                    *out.add(written) = BnEffectVertex {
                        pos: [p[0], p[1], surface + 0.02],
                        uv,
                        color: [1.0, 1.0, 1.0, alpha],
                    };
                }
                written += 1;
            }
        }
        written as u32
    }

    fn scatter(&mut self, mode: DriftMode) {
        let base = mode.base();
        let lo = base * 0.5;
        let span = base;
        for m in &mut self.motes {
            m.pos = [
                rand01(&mut self.rng) * BOX_EDGE - BOX_HALF,
                rand01(&mut self.rng) * BOX_EDGE - BOX_HALF,
                rand01(&mut self.rng) * BOX_EDGE - BOX_HALF,
            ];
            m.edge = rand01(&mut self.rng) * span + lo;
        }
        self.drift_mode = Some(mode);
    }

    fn roll_gust(&mut self) {
        let angle = |rng: &mut u32| (rand01(rng) * 2.0 - 1.0) * std::f32::consts::PI;
        let (sa, ca) = angle(&mut self.rng).sin_cos();
        let (se, _) = angle(&mut self.rng).sin_cos();
        let dir = [ca * sa, se * sa, (ca * GUST_RISE).abs()];
        let len = (dir[0].powi(2) + dir[1].powi(2) + dir[2].powi(2))
            .sqrt()
            .max(1.0e-6);
        self.gust_dir = [dir[0] / len, dir[1] / len, dir[2] / len];
        self.gust_freq = (1.0 + rand01(&mut self.rng)) * GUST_FREQ_UNIT;
        self.gust_amp = (1.0 + rand01(&mut self.rng)) * GUST_AMP_UNIT;
        self.gust_phase = 0.0;
    }

    fn update_drift(&mut self, player: Option<&Player>, dt: f32) {
        let Some(player) = player else {
            return;
        };
        let (eye, _) = player.camera();
        let current = player.liquid_at(eye[0], eye[1], eye[2]).map(|(k, _)| k);
        if self.drift_was != Some(current) {
            self.drift_was = Some(current);
            match current {
                Some(LiquidKind::Still | LiquidKind::Ocean | LiquidKind::Rapids) => {
                    self.scatter(DriftMode::Water);
                    self.last_cam = eye;
                }
                Some(LiquidKind::Magma) => {
                    self.scatter(DriftMode::Magma);
                    self.last_cam = eye;
                }
                Some(LiquidKind::Slime) | None => {}
            }
        }
        let Some(mode) = self.drift_mode else { return };
        if !matches!(
            current,
            Some(LiquidKind::Still | LiquidKind::Ocean | LiquidKind::Rapids | LiquidKind::Magma)
        ) {
            return;
        }
        let mut delta = [
            self.last_cam[0] - eye[0],
            self.last_cam[1] - eye[1],
            self.last_cam[2] - eye[2],
        ];
        self.last_cam = eye;
        if delta.iter().map(|v| v * v).sum::<f32>() > BOX_EDGE * BOX_EDGE {
            self.scatter(mode);
            delta = [0.0; 3];
        }
        let gust = match mode {
            DriftMode::Magma => [0.0, 0.0, MAGMA_SINK * dt],
            DriftMode::Water => {
                self.gust_phase += dt;
                let mut term = self.gust_phase * self.gust_freq;
                if term > 0.5 {
                    self.roll_gust();
                    term = 0.0;
                }
                let speed = (term * std::f32::consts::TAU).sin() * self.gust_amp;
                let k = speed * dt * GUST_REF_HZ;
                [
                    self.gust_dir[0] * k,
                    self.gust_dir[1] * k,
                    self.gust_dir[2] * k,
                ]
            }
        };
        let add = [delta[0] + gust[0], delta[1] + gust[1], delta[2] + gust[2]];
        for m in &mut self.motes {
            for axis in 0..3 {
                let mut v = m.pos[axis] + add[axis];
                if v > BOX_HALF {
                    v -= BOX_EDGE;
                }
                if v < -BOX_HALF {
                    v += BOX_EDGE;
                }
                m.pos[axis] = v;
            }
        }
    }

    pub fn fill_drift(&self, player: Option<&Player>, out: *mut BnEffectVertex, cap: u32) -> u32 {
        let Some(player) = player else {
            return 0;
        };
        let (eye, _) = player.camera();
        let current = player.liquid_at(eye[0], eye[1], eye[2]).map(|(k, _)| k);
        if !matches!(
            current,
            Some(LiquidKind::Still | LiquidKind::Ocean | LiquidKind::Rapids | LiquidKind::Magma)
        ) {
            return 0;
        }
        let Some(mode) = self.drift_mode else {
            return 0;
        };
        let (eye, target) = player.camera();
        let fwd = norm([target[0] - eye[0], target[1] - eye[1], target[2] - eye[2]]);
        let right = norm(cross(fwd, [0.0, 0.0, 1.0]));
        let up = cross(right, fwd);
        let mut submitted = 0usize;
        for (i, m) in self.motes.iter().enumerate() {
            if submitted == SUBMIT_CAP {
                break;
            }
            let rel = [m.pos[0], m.pos[1], m.pos[2]];
            let vz = dot(rel, fwd);
            if vz <= 0.0 || dot(rel, right).abs() >= vz || dot(rel, up).abs() >= vz {
                continue;
            }
            let (col, row) = ATLAS[mode.cells()[i & 7]];
            let (u0, v0) = (col * CELL, row * CELL);
            let r = scale(right, m.edge * 0.5);
            let u = scale(up, m.edge * 0.5);
            let corners = [
                sub(sub(rel, r), u),
                add(sub(rel, r), u),
                add(add(rel, r), u),
                sub(add(rel, r), u),
            ];
            let uvs = [
                [u0, v0 + CELL],
                [u0 + CELL, v0 + CELL],
                [u0 + CELL, v0],
                [u0, v0],
            ];
            // Six vertices per quad: the host expands a lane as two triangles (0,1,2) and
            // (3,4,5), so the perimeter is walked twice - bl,br,tr then bl,tr,tl. The write
            // offset is the slot, not the corner: keying both on the corner list left slots 4
            // and 5 unwritten, and the host's finite check then dropped the whole lane (the
            // 4.2 "no bubbles" frame).
            for (slot, &k) in [0usize, 1, 2, 0, 2, 3].iter().enumerate() {
                if out.is_null() || cap == 0 {
                    continue;
                }
                if submitted * 6 + slot >= cap as usize {
                    return (submitted * 6) as u32;
                }
                let p = corners[k];
                unsafe {
                    *out.add(submitted * 6 + slot) = BnEffectVertex {
                        pos: [eye[0] + p[0], eye[1] + p[1], eye[2] + p[2]],
                        uv: uvs[k],
                        color: [1.0, 1.0, 1.0, 1.0],
                    };
                }
            }
            submitted += 1;
        }
        (submitted * 6) as u32
    }

    pub fn foam(world: &mut BnWorld, dt: f32, out: *mut BnEffectVertex, cap: u32) -> u32 {
        let state = &mut world.water_fx;
        let player = world.player.as_ref();
        state.update_foam(player, dt);
        state.fill_foam(player, out, cap)
    }

    pub fn drift(world: &mut BnWorld, dt: f32, out: *mut BnEffectVertex, cap: u32) -> u32 {
        let state = &mut world.water_fx;
        let player = world.player.as_ref();
        state.update_drift(player, dt);
        state.fill_drift(player, out, cap)
    }
}

fn add(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn scale(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}
fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn norm(a: [f32; 3]) -> [f32; 3] {
    let len = dot(a, a).sqrt().max(1.0e-6);
    scale(a, 1.0 / len)
}

#[no_mangle]
pub extern "C" fn bn_water_foam(
    world: *mut BnWorld,
    dt: f32,
    out: *mut BnEffectVertex,
    cap: u32,
) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_CHAR);
    if world.is_null() {
        return 0;
    }
    State::foam(unsafe { &mut *world }, dt, out, cap)
}

#[no_mangle]
pub extern "C" fn bn_water_drift(
    world: *mut BnWorld,
    dt: f32,
    out: *mut BnEffectVertex,
    cap: u32,
) -> u32 {
    let _src = crate::mem_count::in_tag(crate::mem_count::T_CHAR);
    if world.is_null() {
        return 0;
    }
    State::drift(unsafe { &mut *world }, dt, out, cap)
}
