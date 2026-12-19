//! What a derive costs: one 12 MP photograph rendered to each built-in profile.
//!
//! The pure-Rust path (`derive::render`) the worker runs for every format the `image` crate decodes. Each
//! profile decodes the source again, which is what the worker does today, so `all profiles` is the CPU an
//! upload costs before any I/O.
//!
//! The source is generated rather than checked in: a 12 MP JPEG is megabytes, and what matters for the cost
//! is its size and that it is a real baseline JPEG with texture to encode, not what it depicts.
//!
//! ```sh
//! cargo bench -p dam-media --bench derive -- --save-baseline main   # on main
//! cargo bench -p dam-media --bench derive -- --baseline main        # on the branch
//! ```

#![allow(clippy::expect_used, clippy::unwrap_used)]

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use dam_media::derive;
use dam_media::profiles;
use image::{ImageFormat, Rgb, RgbImage};
use std::hint::black_box;
use std::io::Cursor;

/// The size §2's per-rendition budget is stated against.
const WIDTH: u32 = 4000;
const HEIGHT: u32 = 3000;

/// A 12 MP baseline JPEG with enough texture that decode and encode do real work.
///
/// A flat gradient compresses to almost nothing and decodes faster than any photograph, which would make the
/// numbers flattering. A cheap deterministic hash per pixel over a gradient gives high-frequency detail without
/// a random-number dependency, and the same bytes on every run.
fn photograph() -> Vec<u8> {
    let image = RgbImage::from_fn(WIDTH, HEIGHT, |x, y| {
        let noise = (x.wrapping_mul(73_856_093) ^ y.wrapping_mul(19_349_663)) % 64;
        Rgb([
            ((x * 255 / WIDTH) as u8).wrapping_add(noise as u8),
            ((y * 255 / HEIGHT) as u8).wrapping_add((noise / 2) as u8),
            (((x + y) % 256) as u8) ^ (noise as u8),
        ])
    });
    let mut out = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(image)
        .write_to(&mut out, ImageFormat::Jpeg)
        .expect("encode the source");
    out.into_inner()
}

fn derive(c: &mut Criterion) {
    let source = photograph();
    let mut group = c.benchmark_group("derive_12mp_jpeg");
    // Hundreds of milliseconds an iteration; ten samples is enough to see a change of a few percent and keeps
    // a run under a minute.
    group.sample_size(10);
    group.measurement_time(std::time::Duration::from_secs(10));
    group.throughput(Throughput::Bytes(source.len() as u64));

    for profile in profiles::ALL {
        group.bench_function(profile.name, |b| {
            b.iter(|| derive::render(black_box(&source), &profile.rendition).expect("render"));
        });
    }

    group.bench_function("all profiles", |b| {
        b.iter(|| {
            for profile in profiles::ALL {
                black_box(derive::render(black_box(&source), &profile.rendition).expect("render"));
            }
        });
    });
    group.finish();
}

criterion_group!(benches, derive);
criterion_main!(benches);
