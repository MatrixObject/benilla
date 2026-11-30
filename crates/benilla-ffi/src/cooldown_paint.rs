//! The cooldown sweep's geometry, taken from benilla-wotlk's `benilla_ui::widget::kinds::cooldown`
//! — the reference `Cooldown` widget's own paint (`0x5ebd20` over the geometry `0x5ec1e0` builds),
//! which is the same indicator the 1.12 client shows as a Model file.
//!
//! 1.12 has no `Cooldown` widget type: its `CooldownFrameTemplate` (`Cooldown.xml`) is a `<Model>`
//! on `Interface\Cooldown\UI-Cooldown-Indicator.mdx`, and the stock `Cooldown.lua` scrubs its
//! sequence 0 to `finished * 1000` and plays sequence 1 (the flash) when the sweep ends. So the
//! widget's numbers are rebuilt here from that play head, and a host that paints the interface
//! draws what benilla computes rather than arithmetic of its own.

/// The finish flash's length, ms: `OnUpdate` re-arms the clock for it (`0x5ec946`).
pub const COOLDOWN_FLASH_MS: u32 = 1000;

/// The flash's tint, `rgb(0x50, 0xa0, 0xff)` (`0x5ec894`..`0x5ec89c`, BGRA).
pub const COOLDOWN_FLASH_RGB: [f32; 3] = [80.0 / 255.0, 160.0 / 255.0, 1.0];

/// The wedge's share of the frame alpha, `a · 160 / 255` (`0x5ec7d4`: `a · 5 << 5`, then `/ 255`).
pub const COOLDOWN_SWIPE_ALPHA: f32 = 160.0 / 255.0;

/// The flash keys, one per sixth of [`COOLDOWN_FLASH_MS`] (`× 0.006`, `0xa1d1fc`), interpolated
/// linearly: its alpha share (`0xad1434`), its rotation in radians (`0xc24254`) and its UV span
/// (`0xad1418`), below 1 a magnified star.
const FLASH_ALPHA: [f32; 7] = [0.0, 0.5, 1.0, 0.75, 0.5, 0.25, 0.0];
const FLASH_ANGLE: [f32; 7] = [
    0.0,
    -0.130_376_1,
    -0.259_181_4,
    -std::f32::consts::FRAC_PI_8,
    -0.518_362_8,
    -0.651_880_5,
    -std::f32::consts::FRAC_PI_4,
];
const FLASH_UV_SPAN: [f32; 7] = [
    1.0,
    0.699_300_7,
    0.540_540_5,
    0.628_930_8,
    0.751_879_7,
    0.625,
    0.869_565_2,
];

/// The rim points clockwise from twelve o'clock, corners and edge midpoints (the octant builders
/// `0x5eb130`, `0x5eb3a0`, `0x5eb670`, `0x5eb9a0`).
const RIM: [[f32; 2]; 9] = [
    [0.5, 0.0],
    [1.0, 0.0],
    [1.0, 0.5],
    [1.0, 1.0],
    [0.5, 1.0],
    [0.0, 1.0],
    [0.0, 0.5],
    [0.0, 0.0],
    [0.5, 0.0],
];

/// The rim's point at `fraction` of the sweep: octant `n = trunc(8·fraction)` and the point `f =
/// 8·fraction − n` of the way along its edge, linear along the square, not by angle (`0x5ec238`).
/// Forward, the dark part runs from that point clockwise back to twelve o'clock.
pub fn swipe_rim(fraction: f32) -> Vec<[f32; 2]> {
    let eighths = (fraction * 8.0).max(0.0);
    let n = (eighths as usize).min(8);
    if n >= 8 {
        return Vec::new();
    }
    let f = eighths - n as f32;
    let (a, b) = (RIM[n], RIM[n + 1]);
    let p = [a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f];
    let mut rim = vec![p];
    rim.extend_from_slice(&RIM[n + 1..]);
    rim
}

/// The corner UVs of a quad spun by `angle` about the texture centre and spanning `span` of it:
/// `0.5 + span · R(angle) · (corner − 0.5)` (`0x5ec344`, `0x5ec611`), corners top-left, top-right,
/// bottom-right, bottom-left.
pub fn rotated_uvs(angle: f32, span: f32) -> [[f32; 2]; 4] {
    let (sin, cos) = angle.sin_cos();
    [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]].map(|[u, v]| {
        let (du, dv) = (u - 0.5, v - 0.5);
        [
            0.5 + span * (cos * du - sin * dv),
            0.5 + span * (sin * du + cos * dv),
        ]
    })
}

/// What one indicator pane draws: the wedge's rim, and the flash's alpha and corners while it runs.
pub struct Paint {
    pub swipe: Vec<[f32; 2]>,
    /// `(alpha share, corner UVs)`; `None` during the sweep.
    pub flash: Option<(f32, [[f32; 2]; 4])>,
}

/// The paint for a scrubbed indicator: sequence 0 is the sweep, its cursor `finished · 1000` ms as
/// the stock `CooldownFrame_OnUpdateModel` leaves it; sequence 1 is the flash, keyed on its own
/// cursor. A pane with no play head draws nothing.
pub fn paint_from_cursor(anim_id: u16, cursor_ms: u32) -> Paint {
    if anim_id == 0 {
        return Paint {
            swipe: swipe_rim(cursor_ms as f32 / COOLDOWN_FLASH_MS.max(1) as f32),
            flash: None,
        };
    }
    let t = cursor_ms as f32 * 0.006;
    let i = (t as usize).min(5);
    let f = t - i as f32;
    let lerp = |k: &[f32; 7]| k[i] + (k[i + 1] - k[i]) * f;
    Paint {
        swipe: Vec::new(),
        flash: Some((
            lerp(&FLASH_ALPHA),
            rotated_uvs(lerp(&FLASH_ANGLE), lerp(&FLASH_UV_SPAN)),
        )),
    }
}
