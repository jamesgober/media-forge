//! Jobs at once on one original all stay recorded in its manifest.
#![cfg(all(feature = "png", feature = "hash"))]

use media_forge::codec::{Pixels, png};
use media_forge::frame::{Frame, Layout};
use media_forge::{Config, Forge, LocalStore};

/// Two jobs on one original with different presets, at once: both are in
/// the manifest afterwards.
#[test]
fn two_presets_at_once_are_both_recorded() {
    let d = std::env::temp_dir().join(format!("mf-manifest-{}", std::process::id()));
    let mut lost = 0;
    for round in 0..15 {
        let _ = std::fs::remove_dir_all(&d);
        let mut c = Config::default();
        c.set("image.widths", "32").unwrap();
        c.set("image.deferred", "").unwrap();
        c.set("image.formats", "png").unwrap();
        for p in ["a", "b"] {
            c.set(&format!("presets.{p}.widths"), "16").unwrap();
        }
        let f = Forge::builder(c)
            .store(LocalStore::open(&d).unwrap())
            .build()
            .unwrap();
        let v: Vec<u8> = (0..64 * 64 * 3).map(|i| (i * 31 + round) as u8).collect();
        let b = png::encode(
            &Pixels::U8(Frame::from_vec(64, 64, Layout::Rgb, v).unwrap()),
            &Default::default(),
        )
        .unwrap();
        let o = f.ingest(&b).unwrap();
        // Round 0 is the control: one after the other.
        if round == 0 {
            for p in ["a", "b"] {
                f.image(&o).preset(p).run().unwrap();
            }
        } else {
            std::thread::scope(|s| {
                for p in ["a", "b"] {
                    let (f, o) = (&f, &o);
                    s.spawn(move || f.image(o).preset(p).run().unwrap());
                }
            });
        }
        let m = f.manifest(o.key()).unwrap().unwrap();
        let have: std::collections::BTreeSet<_> =
            m.renditions.iter().map(|r| r.preset.clone()).collect();
        if have.len() != 2 {
            assert!(round > 0, "control: {have:?}");
            lost += 1;
        }
    }
    let _ = std::fs::remove_dir_all(&d);
    println!("a preset's record was lost in {lost} of 15 rounds");
    assert_eq!(lost, 0);
}
