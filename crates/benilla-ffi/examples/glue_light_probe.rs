// What the login backdrop actually authors: its own light rig (LIGHT chunk) and,
// per render submesh, the reference's fixed-function state - blend mode, the
// render flag 0x01 "unlit" (`0x70c190`), and the vertex colours that carry the
// tint. The host routes opaque batches by blend alone, so a batch the client
// draws unlit lands under UE lighting here and reads dark.
use benilla_formats::{parse_m2_lights, parse_m2_render_submeshes, ModelBlend};
use benilla_mpq::Archive;

fn base(p: &Option<String>) -> String {
    p.as_deref()
        .map(|s| s.rsplit(['\\', '/']).next().unwrap_or(s).to_string())
        .unwrap_or_else(|| "<none>".into())
}

fn blend_name(b: &ModelBlend) -> &'static str {
    match b {
        ModelBlend::Opaque => "opaque",
        ModelBlend::AlphaTest => "atest",
        ModelBlend::Blend => "blend",
        ModelBlend::Mod => "mod",
        ModelBlend::Mod2x => "mod2x",
    }
}

fn main() {
    let data_dir = std::env::args()
        .nth(1)
        .unwrap_or_else(|| r#"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data"#.to_string());
    let rel = std::env::args()
        .nth(2)
        .unwrap_or_else(|| "Interface\\Glues\\Models\\UI_MainMenu\\UI_MainMenu.m2".to_string());

    let mut bytes: Option<Vec<u8>> = None;
    let mut from = String::new();
    for e in std::fs::read_dir(&data_dir).expect("read Data") {
        let Ok(e) = e else { continue };
        let mpq = e.path();
        if !mpq.to_string_lossy().to_lowercase().ends_with(".mpq") {
            continue;
        }
        let Ok(a) = Archive::open(&mpq) else { continue };
        if a.contains(&rel) {
            if let Ok(b) = a.read_file(&rel) {
                bytes = Some(b);
                from = format!("{rel} in {}", mpq.display());
            }
            break;
        }
    }
    let Some(bytes) = bytes else {
        eprintln!("no {rel} under {data_dir}");
        std::process::exit(1);
    };
    println!("== file: {from} ({} bytes)", bytes.len());

    let subs = parse_m2_render_submeshes(&bytes, "", &[]).expect("submeshes");
    println!("== render submeshes: {}", subs.len());
    let mut unlit = 0;
    for (i, s) in subs.iter().enumerate() {
        if s.emissive {
            unlit += 1;
        }
        // Vertex colour mean: the tint the client multiplies the texel by.
        let n = s.vertex_colors.len().max(1);
        let mut acc = [0.0f32; 4];
        for c in &s.vertex_colors {
            for (k, v) in acc.iter_mut().enumerate() {
                *v += c[k];
            }
        }
        println!(
            "[{i:2}] geo={:<4} {:<6} lit={:<2} 2s={:<2} verts={:<6} vcol=({:.2},{:.2},{:.2},{:.2}) {}",
            s.geoset_id,
            blend_name(&s.blend),
            if s.emissive { "NO" } else { "yes" },
            if s.two_sided { "yes" } else { "no" },
            s.positions.len(),
            acc[0] / n as f32,
            acc[1] / n as f32,
            acc[2] / n as f32,
            acc[3] / n as f32,
            base(&s.texture),
        );
    }
    println!(
        "== unlit (render flag 0x01) submeshes: {unlit} of {}",
        subs.len()
    );

    let lights = parse_m2_lights(&bytes);
    println!("== lights: {}", lights.len());
    let mut ambient = [0.0f32; 3];
    for (i, l) in lights.iter().enumerate() {
        for (a, c) in ambient.iter_mut().zip(l.ambient_color) {
            *a += c * l.ambient_intensity;
        }
        println!(
            "[{i:2}] type={} bone={} off={} amb={:?}x{:.2} dif={:?}x{:.2} pos={:?} z={:?}",
            l.light_type,
            l.bone,
            l.visibility_off,
            l.ambient_color,
            l.ambient_intensity,
            l.diffuse_color,
            l.diffuse_intensity,
            l.position,
            l.bone_z,
        );
    }
    println!("== summed ambient = {ambient:?}");
}
