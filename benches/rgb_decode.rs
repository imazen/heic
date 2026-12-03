//! End-to-end RGB8 decode from in-memory HEIC bytes.
use heic::heif::{ItemType, parse};
use heic::{Backend, DecoderConfig, PixelLayout};
use zenbench::prelude::*;

fn bench_rgb(suite: &mut Suite) {
    let inputs = std::env::var_os("HEIC_BENCH_INPUTS").expect("set HEIC_BENCH_INPUTS");
    for path in std::env::split_paths(&inputs) {
        let data = std::fs::read(&path).expect("read HEIC fixture");
        let decoder = DecoderConfig::new().with_backends(&[Backend::Rust]);
        let container = parse(&data, &enough::Unstoppable).expect("parse fixture");
        let primary = container.primary_item().expect("primary item");
        let tiles = if primary.item_type == ItemType::Grid {
            container
                .get_item_references(primary.id, heic::heif::FourCC(*b"dimg"))
                .len()
        } else {
            0
        };
        let serial = decoder
            .decode_request(&data)
            .with_output_layout(PixelLayout::Rgb8)
            .with_max_threads(1)
            .decode()
            .expect("serial RGB8 decode");
        let parallel = decoder
            .decode(&data, PixelLayout::Rgb8)
            .expect("parallel RGB8 decode");
        assert_eq!(
            (serial.width, serial.height),
            (parallel.width, parallel.height)
        );
        assert_eq!(serial.data, parallel.data);
        #[cfg(all(feature = "backend-vaapi", target_os = "linux"))]
        let native = if std::env::var_os("HEIC_BENCH_VAAPI").is_some() {
            let native = DecoderConfig::new().with_backend(Backend::Vaapi);
            let hardware = native
                .decode(&data, PixelLayout::Rgb8)
                .expect("VA-API RGB8 decode");
            assert_eq!(
                (serial.width, serial.height),
                (hardware.width, hardware.height)
            );
            assert!(
                serial.data == hardware.data,
                "VA-API differs from Rust RGB8"
            );
            Some(native)
        } else {
            None
        };
        let pixels = u64::from(serial.width) * u64::from(serial.height);
        let name = path.file_name().unwrap().to_string_lossy();
        eprintln!(
            "{name}: {} x {}, {tiles} grid tiles",
            serial.width, serial.height
        );
        suite.compare(format!("rgb8/{name}"), move |g| {
            g.throughput(Throughput::Elements(pixels));
            let data: std::sync::Arc<[u8]> = data.into();
            #[cfg(all(feature = "backend-vaapi", target_os = "linux"))]
            if let Some(native) = native {
                let data = data.clone();
                g.bench("vaapi", move |b| {
                    let data = data.clone();
                    let native = native.clone();
                    b.with_input(|| ())
                        .run(move |_| native.decode(&data, PixelLayout::Rgb8).unwrap());
                });
            }
            for (name, threads) in [("one-thread", Some(1)), ("rayon", None)] {
                let data = data.clone();
                let decoder = decoder.clone();
                g.bench(name, move |b| {
                    let data = data.clone();
                    let decoder = decoder.clone();
                    b.with_input(|| ()).run(move |_| {
                        let request = decoder
                            .decode_request(&data)
                            .with_output_layout(PixelLayout::Rgb8);
                        match threads {
                            Some(n) => request.with_max_threads(n).decode().unwrap(),
                            None => request.decode().unwrap(),
                        }
                    });
                });
            }
        });
    }
}

zenbench::main!(bench_rgb);
