//! heic#20 bisect: compare the zencodec adapter's `ReconstructHdr` against
//! the raw composition the hdr-corpus-convert v2 tool used (raw decode +
//! `decode_gain_map` + Apple MakerNote params + `apply_gainmap`), stage by
//! stage, to attribute the ±1 PQ16 LSB divergence measured on
//! `1520_…_ip15pro_…heic`.
//!
//! Usage: gm20_probe <file.heic>

use heic::{DecoderConfig, PixelLayout};
use zencodec::decode::{Decode, DecodeJob, DecoderConfig as _};
use zenmeta::apple::{from_apple_headroom, parse_exif_for_apple_hdr};
use zenpixels::{ColorSpace, GainMapView, PixelBuf, PixelFormat, Primaries, SampleLayout};
use zenpixels_convert::gainmap::{GainMapApplyConfig, apply_gain_map_view_with};

fn f32_diff_summary(label: &str, a: &[u8], b: &[u8]) {
    if a.len() != b.len() {
        println!("{label}: LENGTHS differ ({} vs {})", a.len(), b.len());
        return;
    }
    let fa: Vec<f32> = a
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&c| f32::from_ne_bytes(c))
        .collect();
    let fb: Vec<f32> = b
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&c| f32::from_ne_bytes(c))
        .collect();
    let n = fa.iter().zip(&fb).filter(|(x, y)| x != y).count();
    let maxd = fa
        .iter()
        .zip(&fb)
        .map(|(x, y)| (x - y).abs())
        .fold(0.0f32, f32::max);
    println!(
        "{label}: {n} of {} f32 values differ, max abs {maxd:e}",
        fa.len()
    );
}

fn main() {
    let path = std::env::args()
        .nth(1)
        .expect("usage: gm20_probe <file.heic>");
    let data = std::fs::read(&path).unwrap();

    // ── Raw v2 composition ──────────────────────────────────────────────
    let dec = DecoderConfig::new();
    let prim = dec
        .decode(&data, PixelLayout::Rgb8)
        .expect("raw base decode");
    let (w, h) = (prim.width, prim.height);
    let gm_dec = dec.decode_gain_map(&data).expect("raw gain-map decode");
    let exif = dec
        .extract_exif(&data)
        .ok()
        .flatten()
        .expect("EXIF present");
    let info = parse_exif_for_apple_hdr(&exif).expect("Apple HDR maker tags");
    let params = from_apple_headroom(&info).expect("headroom params");
    let stops = params.alternate_hdr_headroom().to_f64();
    let boost_v2 = 2.0f32.powf(stops as f32);
    let boost_adapter_route = (stops.exp2() as f32).max(1.0);
    println!("stops (f64 log2): {stops:?}  bits={:016x}", stops.to_bits());
    println!(
        "boost  powf(2, stops as f32) = {boost_v2:?} bits={:08x}",
        boost_v2.to_bits()
    );
    println!(
        "boost  linear_alt_headroom() as f32 = {boost_adapter_route:?} bits={:08x}  routes_equal={}",
        boost_adapter_route.to_bits(),
        boost_v2.to_bits() == boost_adapter_route.to_bits()
    );

    let gm_spec = PixelFormat::new_const(
        SampleLayout::GRAY8,
        ColorSpace::untagged(1, zenpixels::AlphaMode::None),
    );
    let gm_buf = PixelBuf::from_bytes(gm_dec.data, gm_dec.width, gm_dec.height, gm_spec)
        .expect("gain-map buffer");
    let sdr_spec = PixelFormat::new(
        SampleLayout::RGB8,
        ColorSpace::SRGB.with_primaries(Primaries::DisplayP3),
    )
    .expect("sdr spec");
    let sdr_buf = PixelBuf::from_bytes(prim.data, w, h, sdr_spec).expect("sdr buffer");
    let dual = GainMapView::new(sdr_buf.as_view(), gm_buf.as_view(), params.clone(), None)
        .expect("gain-map view");
    let raw_v2 = apply_gain_map_view_with(
        &dual,
        &GainMapApplyConfig::from_display_boost_linear(boost_v2),
        None,
    )
    .expect("raw apply (v2 boost)");
    let raw_adapter_boost = apply_gain_map_view_with(
        &dual,
        &GainMapApplyConfig::from_display_boost_linear(boost_adapter_route.max(1.0)),
        None,
    )
    .expect("raw apply (adapter boost)");

    // ── Adapter ReconstructHdr ──────────────────────────────────────────
    let out = heic::HeicDecoderConfig::new()
        .job()
        .with_orientation(zencodec::OrientationHint::Correct)
        .with_gain_map_render(zencodec::decode::GainMapRender::ReconstructHdr {
            target_headroom: None,
        })
        .decoder(data.as_slice().into(), &[])
        .expect("adapter decoder")
        .decode()
        .expect("adapter ReconstructHdr");
    println!(
        "adapter out: {}x{} {:?}",
        out.pixels().width(),
        out.pixels().height(),
        out.pixels().format().layout()
    );

    let adapter_bytes = out
        .pixels()
        .as_contiguous_bytes()
        .expect("packed HDR pixels");
    let raw_v2_bytes = raw_v2
        .as_view()
        .to_contiguous_bytes()
        .expect("raw v2 bytes");
    let raw_adapter_bytes = raw_adapter_boost
        .as_view()
        .to_contiguous_bytes()
        .expect("raw adapter bytes");
    f32_diff_summary(
        "adapter vs raw(v2 boost)        ",
        adapter_bytes,
        &raw_v2_bytes,
    );
    f32_diff_summary(
        "adapter vs raw(adapter boost)   ",
        adapter_bytes,
        &raw_adapter_bytes,
    );
    f32_diff_summary(
        "raw(v2 boost) vs raw(adapter boost)",
        &raw_v2_bytes,
        &raw_adapter_bytes,
    );
}
