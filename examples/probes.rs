//! Probe counts, sizes and time per rendition for the default plan, every
//! file built now. For before and after comparisons of the quality search.
//! Arguments: a picture, then formats (jpeg,webp,avif, or all), then
//! worker threads for the job (0: one per core; ignored by trees that
//! build one rendition at a time).
use media_forge::{Config, Format};
fn main() {
    media_forge::worker::run_if_worker();
    let a: Vec<String> = std::env::args().collect();
    let bytes = std::fs::read(&a[1]).expect("read picture");
    let mut config = Config::default();
    if let Some(n) = a.get(3) {
        config.workers = n.parse().expect("workers");
    }
    if let Some(f) = a.get(2).filter(|f| *f != "all") {
        config.image.formats = f
            .split(',')
            .map(|n| match n {
                "jpeg" => Format::Jpeg,
                "webp" => Format::WebP,
                "avif" => Format::Avif,
                _ => panic!("format {n}"),
            })
            .collect();
    }
    let t = std::time::Instant::now();
    let out = media_forge::image::bench_process(&bytes, &config, true).expect("process");
    let secs = t.elapsed().as_secs_f64();
    let (mut probes, mut bytes_all) = (0u32, 0u64);
    for r in &out.renditions {
        probes += r.probes;
        bytes_all += r.bytes.len() as u64;
        println!(
            "{:<5} {:>4} q{:<3} score {:>6.2} met {:<5} probes {} bytes {}",
            r.format.name(),
            r.width,
            r.encoder_quality,
            r.score.unwrap_or(f32::NAN),
            r.target_met,
            r.probes,
            r.bytes.len()
        );
    }
    println!(
        "TOTAL files {} probes {} per-file {:.2} bytes {} seconds {:.1}",
        out.renditions.len(),
        probes,
        f64::from(probes) / out.renditions.len() as f64,
        bytes_all,
        secs
    );
}
