//! Opening a store again, while another handle writes, breaks no write and
//! touches no file that is not the store's.
#![cfg(feature = "hash")]

use std::sync::atomic::Ordering::Relaxed;

use media_forge::{LocalStore, Store};

/// Two processes (or handles) on one store: opening it must not delete
/// what another is writing, nor files that are not the store's.
#[test]
fn opening_a_store_leaves_other_files_alone() {
    let d = std::env::temp_dir().join(format!("mf-store-open-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    let first = LocalStore::open(&d).unwrap();
    std::fs::create_dir_all(d.join("notes")).unwrap();
    std::fs::write(d.join("notes").join(".mine.tmp"), b"not the store's").unwrap();
    let k = media_forge::OriginalKey::of(b"x");
    first.put_original(&k, b"x").unwrap();
    let _second = LocalStore::open(&d).unwrap();
    let kept = d.join("notes").join(".mine.tmp").exists();
    // A writer in the first handle while others open the store.
    let stop = std::sync::atomic::AtomicBool::new(false);
    let mut errs = Vec::new();
    std::thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(Relaxed) {
                let _ = LocalStore::open(&d);
            }
        });
        for i in 0..400u32 {
            let b = vec![i as u8; 200_000 + i as usize];
            if let Err(e) = first.put_original(&media_forge::OriginalKey::of(&b), &b) {
                errs.push(format!("{} {e}", e.code()));
            }
        }
        stop.store(true, Relaxed);
    });
    println!(
        "{} of 400 writes failed while the store was opened again: {:?}; other file kept: {kept}",
        errs.len(),
        errs.first()
    );
    let _ = std::fs::remove_dir_all(&d);
    assert!(errs.is_empty() && kept);
}
