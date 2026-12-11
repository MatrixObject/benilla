//! Scratch probe: does the circus blob equal a neighbouring tile's surface pasted at the same
//! tile-local offset? Prints, for each tile near 31_49, the height at (its centre + local offset).

use benilla_formats::{load_tile_mesh, terrain_height_at, Chain};

fn centre(chunks: &[benilla_formats::ChunkMesh]) -> (f32, f32) {
    let (mut mnx, mut mxx, mut mny, mut mxy) = (f32::MAX, f32::MIN, f32::MAX, f32::MIN);
    for c in chunks {
        for p in &c.positions {
            mnx = mnx.min(p[0]);
            mxx = mxx.max(p[0]);
            mny = mny.min(p[1]);
            mxy = mxy.max(p[1]);
        }
    }
    ((mnx + mxx) * 0.5, (mny + mxy) * 0.5)
}

fn main() {
    let data = "I:\\WOW\\World of Warcraft 1.12.1.5875 zhCN\\Data";
    let mut chain = Chain::open(std::path::Path::new(data)).expect("chain");
    let home = load_tile_mesh(&mut chain, "Azeroth", 31, 49).expect("home");
    let hc = centre(&home.chunks);
    println!("31_49 centre {:.2} {:.2}", hc.0, hc.1);
    // world point, live host height at that point
    let probes = [
        (-9532.0f32, 84.0f32, 59.95f32),
        (-9550.0, 84.0, 61.40),
        (-9532.0, 120.0, 60.50),
        (-9550.0, 100.0, 61.40),
        (-9584.0, 84.0, 60.82),
        (-9504.0, 84.0, 58.94),
        (-9440.0, 84.0, 57.24),
    ];
    for tx in 30..=32 {
        for ty in 48..=50 {
            let Ok(mesh) = load_tile_mesh(&mut chain, "Azeroth", tx, ty) else {
                continue;
            };
            let c = centre(&mesh.chunks);
            let mut row = format!("{tx}_{ty}:");
            for (x, y, want) in probes {
                let local = (x - hc.0, y - hc.1);
                let p = [c.0 + local.0, c.1 + local.1, 0.0];
                match terrain_height_at(&mesh.chunks, p) {
                    Some(h) => row.push_str(&format!(" {:.2}/w{want:.2}", h)),
                    None => row.push_str("      -    "),
                }
            }
            println!("{row}");
        }
    }
    let mut row = String::from("own:");
    for (x, y, want) in probes {
        match terrain_height_at(&home.chunks, [x, y, 0.0]) {
            Some(h) => row.push_str(&format!(" {:.2}/w{want:.2}", h)),
            None => row.push_str("      -    "),
        }
    }
    println!("{row}");
}
