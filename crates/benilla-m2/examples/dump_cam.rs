//! Dump an M2's camera records: `cargo run -p benilla-m2 --example dump_cam <file.m2>`.

use std::io::Cursor;

fn main() {
    let path = std::env::args().nth(1).expect("usage: dump_cam <file.m2>");
    let data = std::fs::read(&path).expect("read m2");
    let m2 = benilla_m2::parse_m2(&mut Cursor::new(data.as_slice())).expect("parse m2");
    let model = m2.model();
    println!(
        "cameras: {}  lookup: {:?}",
        model.cameras.len(),
        model.camera_lookup
    );
    println!("gseq durations (ms): {:?}", model.global_sequences);
    for (i, c) in model.cameras.iter().enumerate() {
        println!(
            "--- camera {i} type {} fov {:.5} far {:.3} near {:.3}",
            c.camera_type, c.fov, c.far_clip, c.near_clip
        );
        println!("   eye base    {:?}", c.position_base);
        println!("   target base {:?}", c.target_base);
        println!(
            "   eye keys    interp {} gseq {} n {}",
            c.positions.interp,
            c.positions.gseq,
            c.positions.keys.len()
        );
        for (t, k) in c.positions.keys.iter().take(12) {
            println!("      {t:7} {:?}", k.value);
        }
        println!(
            "   target keys interp {} gseq {} n {}",
            c.target.interp,
            c.target.gseq,
            c.target.keys.len()
        );
        for (t, k) in c.target.keys.iter().take(12) {
            println!("      {t:7} {:?}", k.value);
        }
        println!(
            "   roll keys   interp {} gseq {} n {}",
            c.roll.interp,
            c.roll.gseq,
            c.roll.keys.len()
        );
        for (t, k) in c.roll.keys.iter().take(12) {
            println!("      {t:7} {:.5}", k.value);
        }
    }
}
