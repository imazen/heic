# <img src="https://raw.githubusercontent.com/imazen/heic/main/assets/icon.svg" width="32" height="32" align="absmiddle" alt=""> heic

<!-- crates.io:skip-start -->
[![crates.io](https://img.shields.io/crates/v/heic?style=flat-square)](https://crates.io/crates/heic)
[![docs.rs](https://img.shields.io/docsrs/heic/latest?style=flat-square)](https://docs.rs/heic/latest/heic/)
[![MSRV](https://img.shields.io/badge/MSRV-1.89-52525b?style=flat-square)](https://github.com/imazen/heic/blob/main/Cargo.toml)
[![crates.io downloads](https://img.shields.io/crates/d/heic?style=flat-square)](https://crates.io/crates/heic)
<!-- crates.io:skip-end -->

<a href="#license--support">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://www.imazen.io/badges/heic-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="https://www.imazen.io/badges/heic-light.svg">
    <img alt="Imazen Support heic spec plate" src="https://www.imazen.io/badges/heic.svg">
  </picture>
</a>

HEIC/HEIF image decoder for Rust with a pure safe-Rust HEVC backend and optional native backends for Windows, Apple platforms, Android, and Linux. Select one or more backends at build time and set their preference order at runtime.

- Pure safe-Rust (`#![forbid(unsafe_code)]`) in `heic` and `heic-core`
- `no_std + alloc` compatible (compiles for wasm32-unknown-unknown)
- Multi-codec: HEVC (built-in), AV1 via [rav1d-safe] (`av1` feature), uncompressed HEIF via [zenflate] (`unci` feature)
- AVX2/SSE4.1/NEON SIMD acceleration with automatic scalar fallback
- Cooperative cancellation via [enough] — all decode paths check `Stop` tokens
- Configurable resource limits (dimensions, pixel count, memory) enforced before allocation
- Optional parallel decoding for image grids and eligible HEVC wavefront rows

## Quick start

```toml
[dependencies]
heic = { version = "0.2.2", features = ["backend-rust"] }
```

```rust
use heic::{DecoderConfig, PixelLayout};

let data = std::fs::read("image.heic")?;
let output = DecoderConfig::new().decode(&data, PixelLayout::Rgba8)?;
println!("{}x{} image, {} bytes", output.width, output.height, output.data.len());
```

Enable at least one HEVC backend. The example selects the portable Rust decoder
and gets runtime SIMD detection through the default `std` feature.

On Apple, Windows, Android, and Linux, optional native backends
use the platform's HEVC decoder. The VideoToolbox, Media Foundation, MediaCodec,
VA-API, and D3D11VA backends each isolate FFI in a separate crate so the parent
crate can forbid unsafe code. See
[Backends](#backends) for the allowlist/fallthrough API.

Delegating HEVC decoding to the operating system may or may not reduce
patent concerns for a given use or distribution.

## Status

The bundled corpus exercises grids, derived images, HDR gain maps, metadata, and malformed inputs. The HEVC conformance suite also exercises inter-picture streams.

### What works
- HEIF container parsing (ISOBMFF boxes, grid images, overlays, identity-derived items)
- HEIF image sequences (msf1/moov — first I-frame extraction from movie structure)
- Multi-codec dispatch: HEVC, AV1 (`av1` feature), uncompressed HEIF (`unci` feature)
- Full HEVC I-frame decoding (VPS/SPS/PPS, CABAC, intra prediction, transforms)
- AV1 still image decoding via rav1d-safe (`av1` feature)
- Uncompressed HEIF (`unci`, ISO/IEC 23001-17) with `cmpd`/`uncC` v0 & v1, 8/9–16-bit byte-aligned unsigned RGB/RGBA/ABGR/Mono/YCbCr (4:4:4, 4:2:2, 4:2:0), inline alpha, interleave modes 0–4, tiling, and deflate/zlib via zenflate (`unci` feature)
- Deblocking filter and SAO (Sample Adaptive Offset)
- YCbCr→RGB with BT.601/BT.709/BT.2020 matrices (full + limited range)
- CICP color info from HEVC VUI and HEIF colr nclx (container overrides codec)
- 10-bit and 12-bit HEVC (including 12-bit RGB 4:4:4) with 8-bit downconvert or 16-bit output preservation
- Alpha plane decoding from auxiliary images (HEVC and AV1)
- HDR gain map extraction (Apple `urn:com:apple:photo:2020:aux:hdrgainmap`)
- EXIF, XMP, and ICC profile extraction (zero-copy where possible)
- Thumbnail decode, image rotation/mirror transforms (ipma ordering)
- HEVC scaling lists (custom dequantization matrices)
- AVX2 SIMD: color conversion, IDCT 8/16/32, residual add, dequantize
- SSE4.1 SIMD: IDST 4x4
- NEON SIMD: color conversion, IDCT 8/16/32, IDST 4x4
- Tile-parallel grid decoding via rayon (`parallel` feature)

### Image collections

Register `HeicCollectionFactory::new(DecoderConfig::new())` with
`zencodec::CodecSet::with_collection` using the `zencodec` feature. The
composited collection enumerates the primary image first, followed by
independent visible images. Thumbnails, auxiliary images and derived-image
inputs are available through `children`. Each `ImageId` selects one item for
full-image decode, preserving its rotation and mirror as orientation metadata.

### Known limitations
- HEVC range-extension (RExt): 4:0:0 / 4:2:0 / 4:2:2 / 4:4:4 at 8, 10, and 12 bit (including 12-bit RGB 4:4:4), `cu_transquant_bypass` + `implicit_rdpcm`, PPS `sao_offset_scale`, `intra_smoothing_disabled_flag`, `log2_max_transform_skip_block_size`, and `transform_skip_rotation_enabled_flag` are implemented. Other RExt coding tools (such as `chroma_qp_offset_list`, `cross_component_prediction`, `explicit_rdpcm`, `extended_precision_processing`, `persistent_rice_adaptation`, `transform_skip_context`, and `cabac_bypass_alignment`) are not yet implemented and streams using them will fail.
- The raw `VideoDecoder` supports P and B slices. Some inter-picture conformance streams still differ from the reference output.
- JPEG and H.264/AVC codecs in HEIF, and `mski` mask items: not decoded
- Uncompressed HEIF (`unci`): Brotli compression, per-tile/per-row compressed streams, floating-point components, and sub-byte bit-packed layouts (such as R5G6B5 / R7G7B7) are not yet supported
- PQ/HLG transfer functions: parsed and exposed via `ImageInfo`, but no EOTF applied — callers handle tone-mapping

## Backends

`heic` defers HEVC bitstream decoding to a pluggable backend. The parent crate parses the HEIF container, manages grid / alpha / gain-map orchestration, and walks a runtime allowlist of backends — falling through when a backend reports unavailable. Default `cargo build` fails with a `compile_error!` directing you to pick at least one.

For `no_std + alloc`, disable the default features and select the Rust backend.

```toml
heic = { version = "0.2.2", default-features = false, features = ["backend-rust"] }
```

| Backend | Cargo feature | Targets | Status |
|---|---|---|---|
| Application-provided HEVC | `backend-external` | `std` targets | Supply an `ExternalHevcBackend` with `DecoderConfig::with_external_backend`. Enable `backend-rust` for software fallback. |
| Pure safe-Rust HEVC | `backend-rust` | all | Runs in the portable corpus and HEVC conformance suites. |
| Media Foundation | `backend-mediafoundation` | Windows | Production. Runtime-CI verified on `windows-11-arm` with HEVC Video Extensions side-loaded. |
| VideoToolbox | `backend-videotoolbox` | macOS, iOS, tvOS, visionOS | Runtime tests on Apple Silicon macOS cover the bundled corpus and exact Main10 sample readback. |
| MediaCodec | `backend-mediacodec` | Android | Runtime CI decodes a still image and a grid in an x86-64 Android emulator. |
| VA-API | `backend-vaapi` | Linux | Runtime FFI implemented (libva HEVC decode). No GPU on hosted CI — compile-only there; validate on a Linux+GPU host via `vaapi-runtime.yml`. |
| D3D11VA | `backend-d3d11va` | Windows | Runtime FFI implemented (DXVA HEVC decode). No HEVC-capable GPU on hosted Windows CI — compile-only there; validate on a Windows+GPU host. |

```rust
use heic::{Backend, DecoderConfig, PixelLayout};

// Single backend.
let output = DecoderConfig::new()
    .with_backend(Backend::MediaFoundation)
    .decode(&data, PixelLayout::Rgba8)?;

// Ordered allowlist with fallthrough.
let output = DecoderConfig::new()
    .with_backends(&[Backend::VideoToolbox, Backend::Rust])
    .decode(&data, PixelLayout::Rgba8)?;

// Auto-pick a sensible order from the compiled-in backends.
let output = DecoderConfig::new()
    .with_backends(&heic::recommended_backends())
    .decode(&data, PixelLayout::Rgba8)?;
```

`BackendError::Unavailable` (driver / DLL / OS support missing) and `BackendError::Decode` (bitstream rejected) both fall through to the next backend; `LimitsExceeded` and `Cancelled` short-circuit.

To guarantee that the bundled software HEVC decoder is completely compiled out and never linked into your binary—even if another dependency in your workspace enables `backend-rust` via Cargo feature unification—enable `forbid-software-backend` alongside at least one native or external backend:

```toml
heic = { version = "0.2.2", features = ["backend-videotoolbox", "forbid-software-backend"] }
```

With `forbid-software-backend` enabled, `recommended_backends()` omits `Backend::Rust`, no software HEVC decoder modules are compiled or referenced regardless of runtime `DecoderConfig`, and builds without an active native or external backend for the target fail at compile time.

## Features

| Feature | Default | Description |
|---------|---------|-------------|
| `backend-rust` | no | Pure safe-Rust HEVC decoder. Always available; runs on every target. |
| `forbid-software-backend` | no | Compile-time override that compiles out and strips the bundled software HEVC decoder completely (even if `backend-rust` is enabled elsewhere in the Cargo dependency graph), regardless of runtime config. Requires a native or external backend for the target OS. |
| `backend-external` | no | Application-provided HEVC backend. Implies `std`. |
| `backend-mediafoundation` | no | Windows Media Foundation HEVC MFT (requires HEVC Video Extensions). |
| `backend-videotoolbox` | no | Apple VideoToolbox HEVC decoder (macOS / iOS / tvOS / visionOS). |
| `backend-mediacodec` | no | Android NDK `AMediaCodec` HEVC decoder (API 21+, with API 28+ required on x86-64). |
| `backend-vaapi` | no | Linux libva HEVC decoder (runtime FFI implemented; needs a GPU + VA-API driver at runtime). |
| `backend-d3d11va` | no | Windows D3D11 DXVA HEVC decoder (runtime FFI implemented; needs an HEVC-capable GPU at runtime). |
| `std` | yes | Standard library support and runtime SIMD feature detection on supported targets. Disable default features for `no_std + alloc`. |
| `fast-transpose` | yes | Shared SIMD kernels for 90° and 270° image rotation. |
| `parallel` | no | Parallel grid decoding and HEVC wavefront reconstruction where supported. Implies `std`. |
| `av1` | no | AV1 codec support via rav1d-safe. Implies `std`. |
| `unci` | no | Uncompressed HEIF (ISO 23001-17) with deflate/zlib decompression via zenflate. |
| `zencodec` | no | Shared decoder traits, streaming, and HDR gain-map rendering. Requires Rust 1.92. |
| `inventory` | no | Structural image and metadata inventory. Implies `zencodec`. |
| `image` | no | Adapter for `image::open` and `image::load_from_memory` hooks. |

## Usage

```rust
use heic::{DecoderConfig, PixelLayout};

let data = std::fs::read("image.heic")?;
let output = DecoderConfig::new().decode(&data, PixelLayout::Rgba8)?;
println!("{}x{} image, {} bytes", output.width, output.height, output.data.len());
```

### Limits and cancellation

`with_limits` rejects oversized inputs *before* allocation; `with_stop` lets you
abort an in-flight decode (request timeout, client disconnect). `Limits::default()`
is the same **safe cap** as `Limits::server_defaults()` — `16384×16384`, 256 MP,
1 GiB, *not* unlimited — and is also what the decoder applies when you pass no
`Limits` at all; set an individual field to `None` to lift only that cap. The stop
parameter is `&dyn enough::Stop`. The no-op token is `enough::Unstoppable`
(both are re-exported as `heic::Unstoppable` / `heic::Stop`); for a *cancellable*
token use `almost_enough::Stopper`, which is `Clone` + `Send` + `Sync` — hand a
clone to a timeout/disconnect watcher and call `.cancel()` to stop the decode,
which then returns `HeicError::Cancelled`.

```toml
# in addition to the `heic` line above:
enough = "0.4.4"          # the Stop trait (re-exported by heic, so optional)
almost-enough = "0.4.4"   # Stopper: a ready-made cancellable Stop
```

```rust
use heic::{DecoderConfig, PixelLayout, Limits};
use almost_enough::Stopper;

let mut limits = Limits::default();
limits.max_width = Some(8192);
limits.max_height = Some(8192);
limits.max_pixels = Some(64_000_000);
limits.max_memory_bytes = Some(512 * 1024 * 1024);

// A cancellable token. Clone it into whatever fires on timeout / disconnect.
let stop = Stopper::new();
{
    let stop = stop.clone();
    // e.g. spawn a watcher: on request timeout or socket close, `stop.cancel();`
    // (here we just show the call you'd make from that watcher)
    let _cancel_from_watcher = move || stop.cancel();
}

let output = DecoderConfig::new()
    .decode_request(&data)
    .with_output_layout(PixelLayout::Rgba8)
    .with_limits(&limits)
    .with_stop(&stop)        // omit this (or pass &heic::Unstoppable) to never cancel
    .decode()?;              // returns Err(HeicError::Cancelled) if `stop.cancel()` fired
```

The one-shot `DecoderConfig::new().decode(&data, layout)` and probe/extract APIs
use `Unstoppable` internally, so they cannot be cancelled — reach for the
`decode_request(..).with_stop(..)` builder when you need to abort.

### Progress observation

Pass `Some(&pulse)` to `DecodeRequest::with_pulse` to observe a native
request. `with_stop` can supply an additional cancellation token. zencodec
jobs retain a `SharedPulse` through one-shot, push, incremental and pull decode.
Use `how_far::WithStop` to combine an owned stop policy with a shared pulse.
The caller completes the root phase.

Native full-frame decode reports parse, primary-image and alpha work. Direct
grid-buffer decode counts converted tiles. Grid row sinks and pull sessions
count converted pixel rows, including a clipped final strip. The adapter
reports base decode and supplements as separate phases.

Cancellation preserves the original stop reason. External backends and
full-frame color conversion observe cancellation at their call boundaries.
Bytes already written to a caller-owned destination remain available.
### Bit depth and HDR — what `PixelLayout::Rgba8` gives you

`PixelLayout` is 8-bit only (`Rgb8`, `Rgba8`, `Bgr8`, `Bgra8`). Decoding a
**10-bit HEIC** (iPhone HDR, BT.2020) to one of these **silently downconverts to
8 bits** by a right-shift of `bit_depth − 8` (i.e. `sample >> 2` for 10-bit) —
the low bits are dropped. The decode succeeds; there is no error or warning.

Just as important: **no transfer function (EOTF) is applied.** If the file is PQ
(`transfer_characteristics == 16`) or HLG (`== 18`), the 8-bit output samples are
still PQ/HLG-encoded code values, *not* tone-mapped SDR. The decoder parses and
exposes the transfer characteristic (`ImageInfo::transfer_characteristics`, and
`DecodedFrame::transfer_characteristics` after `decode_to_frame`) but leaves the
EOTF + tone-mapping to you. So `Rgba8` on an HDR HEIC = "the HDR signal,
quantized to 8 bits, in its original (PQ/HLG) domain" — fine for a quick preview,
wrong if you need correct color without doing the tone-map yourself.

To **keep the full 10-bit precision**, skip `PixelLayout` and use the YCbCr→RGB
`u16` path on the decoded frame, which scales each sample to the full `u16` range
(`val * 65535 / ((1 << bit_depth) − 1)`) instead of truncating:

```rust
use heic::DecoderConfig;

let frame = DecoderConfig::new().decode_to_frame(&data)?; // raw YCbCr, native depth
let rgba16: Vec<u16> = frame.to_rgba16()?;                // 4×u16 per pixel, precision kept
// frame.to_rgb16() for 3×u16. Cropping (conformance window) is applied.
// Still no EOTF — branch on frame.transfer_characteristics (16=PQ, 18=HLG) to
// apply the right transfer + tone-map for your output.
let (w, h) = (frame.cropped_width(), frame.cropped_height());
```

`decode_to_frame` does not take `with_limits` / `with_stop`; if you need limits or
cancellation on a 16-bit path, gate on `ImageInfo::from_bytes` first.

### Errors (for a server)

Decode methods return `Result<_, whereat::At<HeicError>>` — the `At` wrapper
records the source location for your logs (`format!("{e}")`). Borrow the inner
error with `e.error()` (or own it with `e.decompose().0`) and match `HeicError`
to pick an HTTP status. `HeicError` is `#[non_exhaustive]`, so keep a wildcard arm:

```rust
use heic::{DecoderConfig, PixelLayout, HeicError};

let status = match DecoderConfig::new().decode(&data, PixelLayout::Rgba8) {
    Ok(_output) => 200,
    Err(e) => match e.error() {
        HeicError::LimitExceeded(_) | HeicError::OutOfMemory => 413, // Payload Too Large
        HeicError::Unsupported(_) | HeicError::UnsupportedCodec(_) => 415, // Unsupported Media Type
        HeicError::Cancelled(_) => 499, // client closed request
        HeicError::NoBackendSelected => 500, // build misconfigured — enable a `backend-*` feature
        // malformed input: InvalidContainer, InvalidData, NoPrimaryImage, HevcDecode(_), ...
        _ => 400, // Bad Request
    },
};
```

### Probe without decoding

```rust
use heic::ImageInfo;

let info = ImageInfo::from_bytes(&data)?;
println!("{}x{}, bit_depth={}, alpha={}, exif={}",
    info.width, info.height, info.bit_depth, info.has_alpha, info.has_exif);
// CICP color info also available:
// info.color_primaries, info.transfer_characteristics, info.matrix_coefficients, info.video_full_range
```

### Zero-copy into pre-allocated buffer

```rust
let info = ImageInfo::from_bytes(&data)?;
let mut buf = vec![0u8; info.output_buffer_size(PixelLayout::Rgba8).unwrap()];
let (w, h) = DecoderConfig::new()
    .decode_request(&data)
    .with_output_layout(PixelLayout::Rgba8)
    .decode_into(&mut buf)?;
```

For grid images (most iPhone photos), `decode_into` streams tile color conversion directly into the output buffer, avoiding the intermediate full-frame YCbCr allocation.

### Metadata extraction

```rust
use std::borrow::Cow;

let decoder = DecoderConfig::new();
// Zero-copy for single-extent items, owned for multi-extent
let exif: Option<Cow<'_, [u8]>> = decoder.extract_exif(&data)?;  // raw TIFF bytes
let xmp: Option<Cow<'_, [u8]>> = decoder.extract_xmp(&data)?;    // raw XML bytes
let icc: Option<Vec<u8>> = decoder.extract_icc(&data)?;           // ICC profile bytes
let thumb = decoder.decode_thumbnail(&data, PixelLayout::Rgb8)?;  // smaller preview
```

### HDR gain map

```rust
let gainmap = DecoderConfig::new().decode_gain_map(&data)?;
// gainmap.data: interleaved u8 samples, with gainmap.width, gainmap.height, gainmap.channels
// Apply Apple HDR reconstruction:
//   sdr_linear = sRGB_EOTF(sdr_pixel)
//   gain_linear = sRGB_EOTF(gainmap_pixel)
//   scale = 1.0 + (headroom - 1.0) * gain_linear
//   hdr_linear = sdr_linear * scale
```

## Performance

Enable `parallel` to decode independent HEIF grid tiles on Rayon workers.
A HEIC with one coded picture uses one decode thread.

<!-- crates.io:skip-start -->
End-to-end RGB8 decode on a Ryzen 9 7900X with Rust 1.99.1, thin LTO and one
codegen unit. Zenbench interleaved runs with one decode thread and a global
Rayon pool configured for four workers. Inputs were already in memory and each
run included container parsing, HEVC decode, and RGB conversion.

| Fixture | One thread | Four workers |
|---|---:|---:|
| `example.heic`, 1280 × 854, single picture | 44.9 ms | 44.9 ms |
| `grid.heic`, 96 × 96, 4 tiles | 686 µs | 252 µs |
| `image1.heic`, 3992 × 2992, 48 tiles | 440 ms | 135 ms |

The benchmark checks exact RGB8 equality between thread configurations before
timing. Run it with the two bundled inputs, or append a colon-separated path
to your own picture. The 48-tile photo is
`heic-conformance/valid/dsoprea-exif/image1.heic` in the codec corpus.

```sh
HEIC_BENCH_INPUTS=testdata/libheif-examples/example.heic:testdata/features/grid.heic \
RAYON_NUM_THREADS=4 cargo bench --features backend-rust,parallel --bench rgb_decode
```
To include a native backend, enable its Cargo feature and set
`HEIC_BENCH_BACKEND` to `vaapi`, `d3d11va`, `mediafoundation`,
`videotoolbox`, or `mediacodec`. The benchmark checks dimensions and
records the RGB8 digest before timing. It also requires exact RGB8 parity
with Rust for VA-API. `HEIC_BENCH_VAAPI=1` remains accepted.

<!-- crates.io:skip-end -->

SIMD-accelerated on x86-64 (AVX2 for color conversion, IDCT 8/16/32, residual add, dequantize; SSE4.1 for IDST 4x4) and AArch64 (NEON for color conversion, IDCT 8/16/32, IDST 4x4). Scalar fallback when SIMD is unavailable.

## Dependencies

4 runtime crates (default features), none with C/FFI:

```
heic
├── archmage          — SIMD dispatch via CPU feature tokens
│   └── safe_unaligned_simd  — safe wrappers over std::arch intrinsics
├── enough            — cooperative cancellation (0 unsafe)
├── safe_unaligned_simd
└── whereat           — error location tracking (deny(unsafe_code))
```

With `parallel`: adds rayon + crossbeam (6 more crates, all pure Rust).
With `av1`: adds rav1d-safe (pure safe-Rust AV1 decoder with archmage SIMD, zero C/ASM build deps by default; apps can also enable `rav1d-safe/forbid-unsafe` to override optional ASM/untracked across a workspace).
With `unci`: adds zenflate (pure safe-Rust DEFLATE/zlib).

## Memory

Use `DecoderConfig::estimate_memory(width, height, layout)` (probe dimensions first with `ImageInfo::from_bytes`) to size the decode before committing memory. `decode_into()` uses a streaming path for grid images that reduces peak memory by ~60% compared to `decode()`.

## Security

Designed for untrusted input. All decode paths enforce resource limits before allocation, not after.

- **`#![forbid(unsafe_code)]`** — the entire crate, including SIMD dispatch via archmage
- **Pre-decode dimension checks** — `Limits` (max_width, max_height, max_pixels, max_memory_bytes) checked against HEIF ispe box dimensions before any codec allocates frame buffers
- **AV1 resource limits & threading** — `limits.max_pixels` feeds `rav1d-safe`'s `Settings::frame_size_limit`, `limits.max_memory_bytes` feeds `Settings::max_picture_bytes` before plane allocation, `max_frame_delay = 1` keeps still-image decoding synchronous, `threads` honors `max_threads` (strictly `1` without `parallel`), and `Decoder::share_pulse` forwards progress and cooperative cancellation into `rav1d-safe`
- **Decompression bomb protection** — unci decompressor capped at `min(512 MiB, limits.max_memory_bytes)` with expected size validated against declared dimensions
- **Cooperative cancellation** — `enough::Stop` tokens checked in all decode loops (per-CTU for HEVC, per-row for unci, per-tile for grids, inside rav1d, inside zenflate decompression)
- **Checked arithmetic** — all dimension, offset, and size calculations use `checked_mul`/`checked_add` with explicit error returns
- **Fallible allocation** — `try_reserve` / `try_vec!` throughout; OOM returns an error, not a panic
- **Container parser hardening** — resource limits on item count (64K), property count (64K), extents per item (1K), references (64K), sample table entries (1M), string lengths (4K), NAL unit size (16 MiB), ICC profile size (4 MiB)
- **Fuzzing** covers decoding, resource limits, probing, raw HEVC, color conversion, uncompressed HEIF, AV1, and container inventory.

Use `DecoderConfig::estimate_memory(width, height, layout)` to check memory requirements before decoding. Pass `Limits` to reject files that exceed your resource budget. Pass an `enough::Stop` token for cooperative cancellation of long-running decodes.

### Production Supply Chain

The Rust decoder uses `heic-core` for shared frame and backend types,
`archmage` and `magetypes` for SIMD, and `whereat`, `enough` and `how-far`
for errors and cancellation. It also uses `bytemuck`, `memchr`, and
`safe_unaligned_simd`. Default `fast-transpose` uses `zenpixels` and
`zenpixels-convert`. Optional features add Rayon for parallel decoding,
the `zencodec` and HDR metadata stack, `rav1d-safe` for AV1, `zenflate`
for compressed uncompressed-image items. The optional `image` adapter uses
the same native HEIC decoder to serve the `image` crate's decoding hooks.
Native backends use platform bindings in separate crates.

## License & Support
Dual-licensed: [AGPL-3.0](https://github.com/imazen/heic/blob/main/LICENSE-AGPL3) or [commercial](https://github.com/imazen/heic/blob/main/LICENSE-COMMERCIAL).

I've maintained and developed open-source image server software — and the 40+
library ecosystem it depends on — full-time since 2011. Fifteen years of
continual maintenance, backwards compatibility, support, and the (very rare)
security patch. That kind of stability requires sustainable funding, and
dual-licensing is how we make it work without venture capital or rug-pulls.
Support sustainable and secure software; swap patch tuesday for patch leap-year.

[Our open-source products](https://www.imazen.io/open-source)

**Your options:**

- **Startup license** — $1 if your company has under $1M revenue and fewer
  than 5 employees. [Get a key →](https://www.imazen.io/pricing)
- **Commercial subscription** — Governed by the Imazen Site-wide Subscription
  License v1.1 or later. Apache 2.0-like terms, no source-sharing requirement.
  Sliding scale by company size.
  [Pricing & 60-day free trial →](https://www.imazen.io/pricing)
- **AGPL v3** — Free and open. Share your source if you distribute.

See [LICENSE-COMMERCIAL](https://github.com/imazen/heic/blob/main/LICENSE-COMMERCIAL) for details.

## AI-Generated Code Notice

Developed with Claude (Anthropic). Not all code manually reviewed. Review critical paths before production use.

## Part of the Imazen Ecosystem

| | |
|:--|:--|
| **Codecs** ¹ | [zenjpeg] · [zenpng] · [zenwebp] · [zengif] · [zenavif] · [zenjxl] · [zenjxl-decoder] · [jxl-encoder] · [zenbitmaps] · **heic** · [zentiff] · [ultrahdr] |
| Internals & compression | [rav1d-safe] · [zenavif-parse] · [zenavif-serialize] · [zenav1-svt] · [zenflate] · [zenzstd] · [zenhash] |
| Processing & color | [zenresize] · [zenquant] · [zenblend] · [zenfilters] · [zensally] · [zentone] · [zenpixels] · [zenpixels-convert] · [linear-srgb] · [garb] · [zenyuv] · [lcms] |
| Pipeline, metrics & ML | [zenpipe] · [zencodec] · [zencodecs] · [zenlayout] · [zennode] · [zenwasm] · [zensim] · [zensim-regress] · [fast-ssim2] · [butteraugli] · [zenanalyze] · [zenpredict] · [zenpicker] · [zenanalyze-api] · [imazen-26] |
| Rust foundations | [archmage] · [magetypes] · [magemath] · [enough] · [how-far] · [how-far-really] · [whereat] · [zenbench] · [winarm-cpufeatures] · [cargo-copter] · [cargo-read] |
| Products & catalog | [Imageflow] ([.NET][imageflow-dotnet] · [Node][imageflow-node] · [Go][imageflow-go]) · [Imageflow Server] · [ImageResizer] (C#) · [All 80+ crates & support tiers](https://www.imazen.io/open-source) · [All Products Pack](https://www.imazen.io/pricing) |

<sub>¹ 100% safe, pure-Rust codecs</sub>

[Imazen Open Source](https://www.imazen.io/open-source) · [All Products Pack ($1+)](https://www.imazen.io/pricing) · [@imazen](https://github.com/imazen) · [@lilith](https://github.com/lilith) · [lib.rs/~lilith](https://lib.rs/~lilith)

[zenjpeg]: https://github.com/imazen/zenjpeg
[zenpng]: https://github.com/imazen/zenpng
[zenwebp]: https://github.com/imazen/zenwebp
[zengif]: https://github.com/imazen/zengif
[zenavif]: https://github.com/imazen/zenavif
[zenjxl]: https://github.com/imazen/zenjxl
[zenjxl-decoder]: https://github.com/imazen/zenjxl-decoder
[jxl-encoder]: https://github.com/imazen/jxl-encoder
[zenbitmaps]: https://github.com/imazen/zenbitmaps
[zentiff]: https://github.com/imazen/zenextras
[ultrahdr]: https://github.com/imazen/ultrahdr
[rav1d-safe]: https://github.com/imazen/rav1d-safe
[zenavif-parse]: https://github.com/imazen/zenavif
[zenavif-serialize]: https://github.com/imazen/zenavif
[zenav1-svt]: https://github.com/imazen/zenav1-svt
[zenflate]: https://github.com/imazen/zenflate
[zenzstd]: https://github.com/imazen/zenzstd
[zenhash]: https://github.com/imazen/zenhash
[zenresize]: https://github.com/imazen/zenresize
[zenquant]: https://github.com/imazen/zenquant
[zenblend]: https://github.com/imazen/zenblend
[zenfilters]: https://github.com/imazen/zenpipe
[zensally]: https://github.com/imazen/zensally
[zentone]: https://github.com/imazen/zentone
[zenpixels]: https://github.com/imazen/zenpixels
[zenpixels-convert]: https://github.com/imazen/zenpixels
[linear-srgb]: https://github.com/imazen/linear-srgb
[garb]: https://github.com/imazen/garb
[zenyuv]: https://github.com/imazen/zenjpeg
[lcms]: https://github.com/imazen/lcms
[zenpipe]: https://github.com/imazen/zenpipe
[zencodec]: https://github.com/imazen/zencodec
[zencodecs]: https://github.com/imazen/zenpipe
[zenlayout]: https://github.com/imazen/zenpipe
[zennode]: https://github.com/imazen/zennode
[zenwasm]: https://github.com/imazen/zenwasm
[zensim]: https://github.com/imazen/zensim
[zensim-regress]: https://github.com/imazen/zensim
[fast-ssim2]: https://github.com/imazen/fast-ssim2
[butteraugli]: https://github.com/imazen/butteraugli
[zenanalyze]: https://github.com/imazen/zenanalyze
[zenpredict]: https://github.com/imazen/zenanalyze
[zenpicker]: https://github.com/imazen/zenanalyze
[zenanalyze-api]: https://github.com/imazen/zenanalyze
[imazen-26]: https://github.com/imazen/imazen-26
[archmage]: https://github.com/imazen/archmage
[magetypes]: https://github.com/imazen/archmage
[magemath]: https://github.com/imazen/archmage
[enough]: https://github.com/imazen/enough
[how-far]: https://github.com/imazen/how-far
[how-far-really]: https://github.com/imazen/how-far
[whereat]: https://github.com/lilith/whereat
[zenbench]: https://github.com/imazen/zenbench
[winarm-cpufeatures]: https://github.com/imazen/winarm-cpufeatures
[cargo-copter]: https://github.com/imazen/cargo-copter
[cargo-read]: https://github.com/imazen/cargo-read
[Imageflow]: https://github.com/imazen/imageflow
[Imageflow Server]: https://github.com/imazen/imageflow-dotnet-server
[ImageResizer]: https://github.com/imazen/resizer
[imageflow-dotnet]: https://github.com/imazen/imageflow-dotnet
[imageflow-node]: https://github.com/imazen/imageflow-node
[imageflow-go]: https://github.com/imazen/imageflow-go
