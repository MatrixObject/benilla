// Does the kobold's candle flame ride the pose the body is drawn with?
//
// The emitter is bone-anchored (file flag 0x01, not model space), so bn_model_particles
// answers it at the candle bone. Sampling the same clock with the swing as whole-body clip,
// as upper-body overlay and as nothing but Stand is the numeric version of "the flame follows
// the candle".
use benilla::*;
use std::ffi::CString;

fn centroid(
    world: *const BnWorld,
    path: &CString,
    t: f32,
    anim: u32,
    overlay: u32,
    w: f32,
) -> (u32, [f32; 3]) {
    let mut buf = vec![model_particles::BnParticleQuad::default(); 8192];
    let n = model_particles::bn_model_particles(
        world,
        path.as_ptr(),
        t,
        anim,
        t,
        overlay,
        t as u32,
        w,
        0.0,
        0.0,
        buf.as_mut_ptr(),
        buf.len() as u32,
    );
    let drawn = (n as usize).min(buf.len());
    if drawn == 0 {
        return (0, [0.0; 3]);
    }
    let mut c = [0.0f64; 3];
    for q in &buf[..drawn] {
        c[0] += q.x as f64;
        c[1] += q.y as f64;
        c[2] += q.z as f64;
    }
    (
        n,
        [
            (c[0] / drawn as f64) as f32,
            (c[1] / drawn as f64) as f32,
            (c[2] / drawn as f64) as f32,
        ],
    )
}

fn dist(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

fn main() {
    let data_dir = std::env::args()
        .nth(1)
        .unwrap_or_else(|| r#"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data"#.to_string());
    let token = std::env::args()
        .nth(2)
        .unwrap_or_else(|| r"Creature\Kobold\Kobold.m2".to_string());
    let world = bn_init(CString::new(data_dir.clone()).unwrap().as_ptr());
    assert!(!world.is_null(), "bn_init");
    let cworld = world as *const BnWorld;
    let path = CString::new(token.clone()).unwrap();

    let anims = bn_model_anim_count(cworld, path.as_ptr());
    let mut chain = benilla_formats::open_chain(std::path::Path::new(&data_dir)).expect("chain");
    let bytes = chain
        .read_file(&token)
        .unwrap_or_else(|_| panic!("read {token}"));
    let ids: Vec<u32> = benilla_formats::parse_m2_animations(&bytes)
        .iter()
        .map(|a| u32::from(a.anim_id))
        .collect();
    println!("== {token}: {anims} clips, ids={ids:?}");

    let t = 2500.0f32;
    let (n0, base) = centroid(cworld, &path, t, 0, 0, 0.0);
    println!(
        "== stand  anim0 overlay0 weight0 -> n={n0} centroid={base:?} (id {})",
        ids.first().copied().unwrap_or(999)
    );

    println!("-- whole-body clip (anim_idx=a, no overlay): the flame's true home at each pose");
    for a in 0..anims {
        let (n, c) = centroid(cworld, &path, t, a, 0, 0.0);
        if n == 0 {
            continue;
        }
        println!(
            "   anim{a:<3} id{:<5} n={n:<5} move={:>7.3}  {c:?}",
            ids.get(a as usize).copied().unwrap_or(999),
            dist(base, c)
        );
    }

    println!("-- upper-body overlay (anim0 + clip o at weight 1): what the draw path feeds in");
    let mut moved = 0usize;
    for o in 0..anims {
        let (n, c) = centroid(cworld, &path, t, 0, o, 1.0);
        if n == 0 {
            continue;
        }
        let d = dist(base, c);
        if d > 0.01 {
            moved += 1;
        }
        println!(
            "   ovl{o:<3} id{:<5} n={n:<5} move={:>7.3}  {c:?}",
            ids.get(o as usize).copied().unwrap_or(999),
            d
        );
    }
    println!("-- swept over each clip's own timeline: the most the flame ever moves");
    for a in 0..anims {
        let (mut worst, mut at) = (0.0f32, 0.0f32);
        let mut c_at = base;
        for k in 0..21 {
            let ms = k as f32 * 120.0;
            let (_, whole) = centroid(cworld, &path, ms, a, 0, 0.0);
            let (_, over) = centroid(cworld, &path, ms, 0, a, 1.0);
            for (d, c) in [(dist(base, whole), whole), (dist(base, over), over)] {
                if d > worst {
                    worst = d;
                    at = ms;
                    c_at = c;
                }
            }
        }
        let id = ids.get(a as usize).copied().unwrap_or(999);
        println!("   seq{a:<3} id{id:<5} worst={worst:>7.3} at {at:>5.0} ms  {c_at:?}");
    }
}
