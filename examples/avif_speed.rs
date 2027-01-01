//! AVIF encoder speed against size and score at one width: at each speed
//! the quality is searched to the library's own target, as a rendition is.
//!
//! Usage: avif_speed <picture> <width> <speed,speed,...>

use std::time::Instant;

use media_forge::codec::{Pixels, avif, jpeg};
use media_forge::image::steps::process_cpu;
use media_forge::quality::{Search, search, ssimulacra2};
use media_forge::resize::{Filter, Transfer, resize};
use media_forge::{Config, Limits};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    media_forge::worker::run_if_worker();
    let a: Vec<String> = std::env::args().skip(1).collect();
    let [path, width, speeds] = a.as_slice() else {
        return Err("usage: avif_speed <picture> <width> <speed,speed,...>".into());
    };
    let width: u32 = width.parse()?;
    let limits = Limits::default();
    let Pixels::U8(src) = jpeg::decode(&std::fs::read(path)?, &limits)?.pixels else {
        return Err("an 8-bit JPEG expected".into());
    };
    let height = (u64::from(src.height()) * u64::from(width) / u64::from(src.width())) as u32;
    let frame = resize(&src, Transfer::Srgb, width, height, Filter::Lanczos3)?;
    let q = Config::default().quality;
    let n = std::thread::available_parallelism().map_or(1, |n| n.get());
    println!(
        "## {path} at {width} x {height}, target {} (+{}), {} probes at most, {n} logical cores, asm {}\n",
        q.target_large,
        q.tolerance,
        q.max_probes,
        if cfg!(feature = "avif-asm") {
            "on"
        } else {
            "off"
        }
    );
    println!(
        "| speed | quality | score | bytes | probes | search s | one encode s | cores used |\n|---|---|---|---|---|---|---|---|"
    );
    for speed in speeds.split(',') {
        let speed: u8 = speed.trim().parse()?;
        let encode = |quality: u8| {
            avif::encode(
                &frame,
                &avif::EncodeOptions {
                    quality: f32::from(quality),
                    speed,
                    ..Default::default()
                },
            )
        };
        let s = Search::new(q.target_large, q.tolerance, q.max_probes).starting_at(65);
        let t = Instant::now();
        let found = search(&s, |quality| {
            let bytes = encode(quality)?;
            let Pixels::U8(back) = avif::decode(&bytes, &limits)?.pixels else {
                panic!("an 8-bit AVIF decode expected");
            };
            let score = ssimulacra2(&frame, &back)?;
            Ok((bytes, score))
        })?;
        let searched = t.elapsed();
        let c0 = process_cpu();
        let t = Instant::now();
        encode(found.quality)?;
        let one = t.elapsed();
        let used = match (c0, process_cpu()) {
            (Some(a), Some(b)) => {
                format!("{:.1}", (b - a).as_secs_f64() / one.as_secs_f64().max(1e-9))
            }
            _ => "-".to_string(),
        };
        println!(
            "| {speed} | {} | {:.2} | {} | {} | {:.2} | {:.2} | {used} |",
            found.quality,
            found.score,
            found.bytes.len(),
            found.probes,
            searched.as_secs_f64(),
            one.as_secs_f64()
        );
    }
    Ok(())
}
