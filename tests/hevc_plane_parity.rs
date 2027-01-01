#![cfg(feature = "backend-rust")]

//! The synthetic HM 18.0 fixtures and reference sample hashes are from the
//! 4:2:2 test suite in Multipad's heic-decoder-rust at 125def5a8c1b.
//! Fixture license: MIT OR Apache-2.0.
//! https://github.com/Multipad-cyber/heic-decoder-rust/tree/125def5a8c1b3b1c45bec16813fe18e0db9d3285/tests/fixtures/422

use heic::{Backend, DecoderConfig};
use sha2::{Digest, Sha256};

#[test]
fn sao_range_extension_offsets_match_hm() {
    for (fixture, encoded, expected) in [
        (
            "default SAO scales",
            include_str!("support/hevc_plane_parity/default.hex"),
            "bc63dbb0d1a84d8c8fe8b98e3998b6e01a2febe93476c3d3f0cebc7a88333528",
        ),
        (
            "explicit luma shift 2 and chroma shift 1",
            include_str!("support/hevc_plane_parity/signaled.hex"),
            "9c85fc2c11e8c35217124f67d87b9473c6033ec8a55085ba955d10b8bec9ade0",
        ),
    ] {
        assert_native_planes(fixture, encoded, (64, 64, 12), expected);
    }
}

#[test]
fn independent_slice_rows_match_hm() {
    assert_native_planes(
        "three independent CTU-row slices",
        include_str!("support/hevc_plane_parity/slices10.hex"),
        (96, 96, 10),
        "fd74d7531ccca8d6d43fe9d3d6aa38ae834c9a08accce4f166b07c8a09058a0e",
    );
}

/// Main 4:4:4 12-bit RGB (`matrix_coefficients = 0` GBR) lossy and lossless
/// streams encoded by `libx265` 12-bit match `ffmpeg` sample-for-sample in both
/// native 12-bit GBR planes and widened `to_rgb16()` output.
#[test]
fn rgb444_12bit_matches_ffmpeg() {
    for (fixture, encoded, expected_planes, expected_rgb16) in [
        (
            "12-bit RGB 4:4:4 lossy (qp=22)",
            include_str!("support/hevc_plane_parity/gbr12_lossy.hex"),
            "6e67987c90dd438d7dbf015b52063da0f88c04f0fc8612c401f796cbac747e8c",
            "2166d6be35f70f07fc787ed37c5bdc2dc77fe8fa74b7f782d0b919d1ec393584",
        ),
        (
            "12-bit RGB 4:4:4 lossless",
            include_str!("support/hevc_plane_parity/gbr12_lossless.hex"),
            "a48d3a5136248ea9d648724d815cbc60ae90f86d200b21a09c5c6695e16007ed",
            "c1ccd61bfaff939b9ace42a75ec15938c1339272662d649a26fad32243d9582f",
        ),
    ] {
        let data: Vec<u8> = encoded
            .lines()
            .flat_map(|line| (0..line.len()).step_by(2).map(move |i| &line[i..i + 2]))
            .map(|pair| u8::from_str_radix(pair, 16).unwrap())
            .collect();
        let frame = heic::hevc::decode(&data).unwrap();
        assert_eq!(
            (
                frame.width,
                frame.height,
                frame.bit_depth,
                frame.chroma_format,
                frame.matrix_coeffs
            ),
            (32, 32, 12, 3, 0),
            "{fixture}"
        );
        let mut plane_hash = Sha256::new();
        for sample in frame
            .y_plane
            .iter()
            .chain(&frame.cb_plane)
            .chain(&frame.cr_plane)
        {
            plane_hash.update(sample.to_le_bytes());
        }
        let actual_planes: String = plane_hash
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(actual_planes, expected_planes, "{fixture} (native planes)");

        let rgb16 = frame.to_rgb16().unwrap();
        let mut rgb16_hash = Sha256::new();
        for sample in &rgb16 {
            rgb16_hash.update(sample.to_le_bytes());
        }
        let actual_rgb16: String = rgb16_hash
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(actual_rgb16, expected_rgb16, "{fixture} (to_rgb16)");
    }
}

fn assert_native_planes(fixture: &str, encoded: &str, geometry: (u32, u32, u8), expected: &str) {
    let data: Vec<u8> = encoded
        .lines()
        .flat_map(|line| (0..line.len()).step_by(2).map(move |i| &line[i..i + 2]))
        .map(|pair| u8::from_str_radix(pair, 16).unwrap())
        .collect();
    let frame = DecoderConfig::new()
        .with_backend(Backend::Rust)
        .decode_to_frame(&data)
        .unwrap();
    assert_eq!((frame.width, frame.height, frame.bit_depth), geometry);
    assert_eq!(frame.chroma_format, 2);
    let mut hash = Sha256::new();
    for sample in frame
        .y_plane
        .iter()
        .chain(&frame.cb_plane)
        .chain(&frame.cr_plane)
    {
        hash.update(sample.to_le_bytes());
    }
    let actual: String = hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(actual, expected, "{fixture}");
}
