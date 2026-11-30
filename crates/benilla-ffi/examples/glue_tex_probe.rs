// What `bn_texture` answers for the login backdrop's five particle textures, in the same
// call shape `ABnMapTile::BnDecodeBlpTexture` uses. A zero return is a flat default-texture
// square on screen; a constant alpha is a hard-rimmed glow.
use benilla::*;
use std::ffi::CString;

fn main() {
    let data = std::env::args()
        .nth(1)
        .unwrap_or_else(|| r#"I:\WOW\World of Warcraft 1.12.1.5875 zhCN\Data"#.to_string());
    let cdir = CString::new(data).unwrap();
    let world = unsafe { bn_init(cdir.as_ptr()) };
    if world.is_null() {
        eprintln!("bn_init failed");
        std::process::exit(1);
    }
    let cw = world as *const BnWorld;

    let paths = [
        r#"CREATURE\FIREELEMENTAL\GLOWBALL.BLP"#,
        r#"INTERFACE\GLUES\MODELS\UI_MAINMENU\ENERGY1.BLP"#,
        r#"PARTICLES\DUST3X.BLP"#,
        r#"WORLD\GENERIC\GOBLIN\PASSIVEDOODADS\GOBLINMACHINERY\DUST7ALPHA.BLP"#,
        r#"Interface\Glues\Models\UI_MainMenu\FlameLick.blp"#,
    ];
    let cap: u32 = 4 * 1024 * 1024;
    let mut buf = vec![0u8; cap as usize];

    for p in paths {
        let cp = CString::new(p).unwrap();
        let (mut w, mut h) = (0u32, 0u32);
        let n = unsafe { bn_texture(cw, cp.as_ptr(), &mut w, &mut h, buf.as_mut_ptr(), cap) };
        if n == 0 {
            println!("{p}\n  bytes 0  (host: no texture bound -> flat default square)");
            continue;
        }
        let px = (w as usize) * (h as usize);
        let expect = (px * 4) as u32;
        let alpha: Vec<u32> = (0..px).map(|i| buf[i * 4 + 3] as u32).collect();
        let amin = *alpha.iter().min().unwrap();
        let amax = *alpha.iter().max().unwrap();
        let acorner = alpha[0];
        let centre = (h as usize / 2) * (w as usize) + (w as usize / 2);
        let acenter = alpha[centre];
        let frac_lo = alpha.iter().filter(|&&a| a < 128).count() as f32 / px as f32;
        println!(
            "{p}\n  bytes {n} expect {expect} {}  size {w}x{h}  alpha min {amin} max {amax} corner {acorner} centre {acenter}  frac(a<128) {frac_lo:.2}",
            if n == expect { "OK" } else { "MISMATCH -> host rejects it" }
        );
    }
}
