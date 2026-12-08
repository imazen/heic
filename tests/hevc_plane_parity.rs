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
