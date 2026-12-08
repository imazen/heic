// Criterion benchmarks for HEIC decode performance.

use criterion::{Criterion, criterion_group, criterion_main};
use heic::{DecoderConfig, ImageInfo, PixelLayout};
use std::path::{Path, PathBuf};

const EXAMPLE: &[u8] = include_bytes!("../testdata/libheif-examples/example.heic");
const EXIF_SAMPLE: &[u8] = include_bytes!("../testdata/features/exif.heic");

fn read_fixture(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|error| panic!("could not read {}: {error}", path.display()))
}

fn bench_decode(c: &mut Criterion) {
    let corpus = std::env::var_os("HEIC_TEST_DIR").map(PathBuf::from);
    let external_example = corpus
        .as_ref()
        .map(|root| read_fixture(&root.join("libheif/examples/example.heic")));
    let example = external_example.as_deref().unwrap_or(EXAMPLE);
    let decoder = DecoderConfig::new();

    c.bench_function("decode_rgb_1280x854", |b| {
        b.iter(|| decoder.decode(example, PixelLayout::Rgb8).unwrap());
    });
    c.bench_function("decode_rgba_1280x854", |b| {
        b.iter(|| decoder.decode(example, PixelLayout::Rgba8).unwrap());
    });
    c.bench_function("decode_to_frame_1280x854", |b| {
        b.iter(|| decoder.decode_to_frame(example).unwrap());
    });
    c.bench_function("probe_1280x854", |b| {
        b.iter(|| ImageInfo::from_bytes(example).unwrap());
    });
    c.bench_function("decode_thumbnail_320x212", |b| {
        b.iter(|| {
            decoder
                .decode_thumbnail(example, PixelLayout::Rgb8)
                .unwrap()
        });
    });
    c.bench_function("extract_exif_bundled", |b| {
        b.iter(|| decoder.extract_exif(EXIF_SAMPLE).unwrap());
    });

    if let Some(root) = corpus {
        let iphone = read_fixture(&root.join("test-images/classic-car-iphone12pro.heic"));
        c.bench_function("extract_exif", |b| {
            b.iter(|| decoder.extract_exif(&iphone).unwrap());
        });
        c.bench_function("decode_rgb_3024x4032", |b| {
            b.iter(|| decoder.decode(&iphone, PixelLayout::Rgb8).unwrap());
        });
    }
}

criterion_group!(benches, bench_decode);
criterion_main!(benches);
