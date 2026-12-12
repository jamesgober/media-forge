//! Crash-consistency tests for the local store.
//!
//! Run with `RUSTFLAGS="--cfg outage" cargo test --test crash`. Each test
//! records what the store does to a simulated disk, builds every state a
//! power cut could leave, reopens the store on each one and checks that
//! everything the store reported as stored is still there and intact.
#![cfg(all(outage, feature = "hash"))]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use media_forge::{DerivedName, LocalStore, OriginalKey, RecipeId, Store};

#[derive(Debug, Clone)]
enum Ack {
    Original(Vec<u8>),
    Derived(String, Vec<u8>),
    Manifest(u8),
}

fn check_state(dir: &std::path::Path, acked: &[Ack]) -> Result<(), String> {
    // Reopening runs recovery: the stale temporary file sweep.
    let store = LocalStore::open(dir).map_err(|e| format!("open: {e}"))?;
    let mut last_manifest = None;
    for ack in acked {
        match ack {
            Ack::Original(bytes) => {
                let key = OriginalKey::of(bytes);
                let got = store
                    .get_original(&key)
                    .map_err(|e| format!("original {key}: {e}"))?;
                if &got != bytes {
                    return Err(format!("original {key} changed"));
                }
            }
            Ack::Derived(path, bytes) => {
                let name = DerivedName::parse(path).map_err(|e| e.to_string())?;
                let got = store
                    .get_derived(&name)
                    .map_err(|e| format!("derived {path}: {e}"))?;
                if &got != bytes {
                    return Err(format!("derived {path} changed"));
                }
            }
            Ack::Manifest(v) => last_manifest = Some(*v),
        }
    }
    if let Some(v) = last_manifest {
        let key = OriginalKey::of(b"original one");
        let m = store
            .get_manifest(&key)
            .map_err(|e| e.to_string())?
            .ok_or("manifest lost")?;
        // The last acknowledged version, or the one being written at the crash.
        match m.as_slice() {
            [got] if *got >= v => {}
            other => return Err(format!("manifest is {other:?}, acknowledged {v}")),
        }
    }
    Ok(())
}

#[test]
fn test_store_survives_power_cuts() {
    let report = outage::check(
        |dir, acks| {
            let store = LocalStore::open(dir)?;
            let first = b"original one".to_vec();
            let key = OriginalKey::of(&first);
            store.put_original(&key, &first)?;
            acks.push(Ack::Original(first));

            for (i, body) in [b"derived a".as_slice(), b"derived b"]
                .into_iter()
                .enumerate()
            {
                let recipe = RecipeId::new(&key, &format!("recipe {i}"));
                let name = DerivedName::new(&key, "gallery", 1600, &recipe, "avif")?;
                store.put_derived(&name, body)?;
                acks.push(Ack::Derived(name.as_path(), body.to_vec()));
            }

            for v in 1u8..=3 {
                store.put_manifest(&key, &[v])?;
                acks.push(Ack::Manifest(v));
            }

            let second = b"original two, a second upload".to_vec();
            store.put_original(&OriginalKey::of(&second), &second)?;
            acks.push(Ack::Original(second));
            Ok::<(), media_forge::Error>(())
        },
        check_state,
    )
    .unwrap();
    assert!(report.states_checked > 0);
}
