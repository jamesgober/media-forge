//! Time every step of an image job, one format and width at a time, with
//! the processor time of the whole process beside each step.
//!
//! Usage: steps <picture> <format:width | all>...
//! For example: steps photo.jpg all jpeg:2560 webp:2560 avif:2560

use std::time::{Duration, Instant};

use media_forge::Config;
use media_forge::image::steps::{self, Step};

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn cores(s: &[&Step]) -> String {
    let wall: Duration = s.iter().map(|s| s.wall).sum();
    let cpu: Option<Duration> = s.iter().map(|s| s.cpu).sum();
    match cpu {
        Some(c) if !wall.is_zero() => {
            format!("{:.0} | {:.1}", ms(c), c.as_secs_f64() / wall.as_secs_f64())
        }
        _ => "- | -".to_string(),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    media_forge::worker::run_if_worker();
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .ok_or("usage: steps <picture> <format:width>...")?;
    let bytes = std::fs::read(&path)?;
    let n = std::thread::available_parallelism().map_or(1, |n| n.get());
    let p = media_forge::probe(&bytes)?;
    println!(
        "## {path}: {} x {}, {} bytes, {n} logical cores\n",
        p.width,
        p.height,
        bytes.len()
    );
    let s = media_forge::image::bench_stages(&bytes, &Config::default())?;
    println!(
        "Before encoding, every default width: decode {:.0} ms, to 16-bit sRGB {:.0} ms, upright {:.0} ms, master {:.0} ms, ladder {:.0} ms, quantise {:.0} ms.\n",
        ms(s.decode),
        ms(s.srgb16),
        ms(s.orient),
        ms(s.master),
        ms(s.ladder),
        ms(s.quantise)
    );
    for spec in args {
        // `all`: the default plan with the deferred files, as
        // `image::process` makes it.
        let (f, w) = if spec == "all" {
            ("every format", "every width")
        } else {
            spec.split_once(':').ok_or("expected format:width or all")?
        };
        let mut c = Config::default();
        if spec != "all" {
            c.set_all([("image.formats", f), ("image.widths", w)])?;
            c.image.deferred.clear();
        }
        steps::start();
        let t = Instant::now();
        let out = media_forge::image::bench_process(&bytes, &c, true)?;
        let total = t.elapsed();
        let log = steps::take();
        println!("### {f} at {w}: {:.2} s in all\n", total.as_secs_f64());
        for r in &out.renditions {
            println!(
                "- {} {} x {}: {} bytes, quality {}, score {}, target met {}, {} probes",
                r.format.name(),
                r.width,
                r.height,
                r.bytes.len(),
                r.encoder_quality,
                r.score.map_or("-".to_string(), |s| format!("{s:.2}")),
                r.target_met,
                r.probes
            );
        }
        println!("\n| step | count | wall ms | cpu ms | cores used |\n|---|---|---|---|---|");
        let mut names: Vec<&str> = Vec::new();
        for s in &log {
            if !names.contains(&s.name) {
                names.push(s.name);
            }
        }
        for name in &names {
            let these: Vec<&Step> = log.iter().filter(|s| s.name == *name).collect();
            let wall: Duration = these.iter().map(|s| s.wall).sum();
            println!(
                "| {name} | {} | {:.0} | {} |",
                these.len(),
                ms(wall),
                cores(&these)
            );
        }
        let all: Vec<&Step> = log.iter().collect();
        println!(
            "| all steps | {} | {:.0} | {} |",
            all.len(),
            ms(log.iter().map(|s| s.wall).sum()),
            cores(&all)
        );
        println!(
            "\n| probe quality | bytes | encode ms | decode ms | score ms |\n|---|---|---|---|---|"
        );
        for (i, e) in log
            .iter()
            .enumerate()
            .filter(|(_, s)| s.name.starts_with("encode"))
        {
            let after = |name: &str| {
                log[i + 1..]
                    .iter()
                    .take(2)
                    .find(|s| s.name == name)
                    .map_or("-".to_string(), |s| format!("{:.0}", ms(s.wall)))
            };
            println!(
                "| {}{} | {} | {:.0} | {} | {} |",
                e.quality,
                if e.name == "encode 444" {
                    " (4:4:4)"
                } else {
                    ""
                },
                e.bytes,
                ms(e.wall),
                after("decode back"),
                after("score")
            );
        }
        println!();
    }
    Ok(())
}
