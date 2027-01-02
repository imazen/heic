# Changelog

[![commits since latest release](https://img.shields.io/github/commits-since/imazen/heic/latest?style=flat-square)](https://github.com/imazen/heic/releases)

All notable changes to the `heic` crate are documented in this file. Format follows [Keep a Changelog](https://keepachangelog.com/). This file was backfilled from git history on 2026-04-15; dates for `[0.1.0]`, `[0.1.1]`, and `[0.1.2]` reflect the commit dates of the corresponding release tags (`v0.1.0`, `v0.1.1`, `v0.1.2`) rather than crates.io publish dates.

## [Unreleased]

## [0.2.2] - 2027-01-02

### Added
- **Compile-time software-backend exclusion (`forbid-software-backend` feature):** Compiles out the bundled pure safe-Rust HEVC software decoder completely (`cabac`, `ctu`, `deblock`, `dpb`, `inter`, `intra`, `mc`, `residual`, `sao`, `slice`, `transform*`) even when another crate in the Cargo workspace enables `backend-rust` via feature unification. Guarantees zero software HEVC decoder symbols are compiled or linked regardless of runtime `DecoderConfig`, removes `Backend::Rust` from `recommended_backends()`, and requires at least one native or external backend to be active for the target OS.
- **HEIF image collections via `zencodec` (`HeicCollectionFactory`, #91):** Register `HeicCollectionFactory::new(DecoderConfig::new())` with `zencodec::CodecSet::with_collection` (behind the `zencodec` feature) to enumerate and decode visible still images in resident HEIF collections. Primary images precede other visible items, thumbnails and auxiliary items are exposed through `children`, reference cycles are rejected, and resource limits are enforced.
- **Uncompressed HEIF (`unci`, ISO/IEC 23001-17) format coverage:** Parse `cmpd` component definitions and `uncC` version 1 shorthand profiles (`rgb3`, `rgba`, `abgr`, `mono`), preserve inline alpha components (including reporting `ImageInfo::has_alpha`), and support monochrome, padding components, byte-aligned 8-bit and 9–16-bit unsigned integer samples (big- and little-endian), YCbCr 4:2:2 / 4:2:0 subsampling, all five interleave modes (component, pixel, mixed, row, tile-component), and tiling with row/tile alignment and fixed `pixel_size` strides. Verified pixel-for-pixel against `libheif` `heif-dec`.
- **HEVC 12-bit RGB 4:4:4 verification & RExt coding tools:** Verified Main 4:4:4 12-bit RGB (`matrix_coefficients = 0` GBR, lossy and lossless) sample-for-sample against `ffmpeg` (native 12-bit planes and `to_rgb16()`), and implemented SPS/PPS range-extension `intra_smoothing_disabled_flag`, `log2_max_transform_skip_block_size_minus2` (4×4–32×32 transform skip), and `transform_skip_rotation_enabled_flag` (4×4 intra 180° residual rotation).

### Changed
- **Optional `av1` dependency (`rav1d-safe` `0.6.0` -> `0.8.3`):** Removes `paste` (and default `pastey`), `cc`/`nasm-rs` build dependencies (via upstream `rav1d-asm` split), `zerocopy`/`syn v2`, `parking_lot`, `strum`, `cfg-if`, `aligned`, and `spin` from default production builds. Wires `Limits::max_memory_bytes` into `rav1d_safe::Settings::max_picture_bytes`, honors `Limits::max_pixels = None` in `Settings::frame_size_limit`, sets `max_frame_delay = 1` and `threads` from `max_threads` (strictly `1` without `parallel`), forwards shareable `how-far` pulses into `Decoder::share_pulse`, preserves raw CICP codes via `Frame::raw_color_info()`, and maps AV1 `EPICLIMIT`/`ERANGE` limit refusals, `OutOfMemory`, and `Cancelled` directly to `HeicError::LimitExceeded`, `HeicError::OutOfMemory`, and `HeicError::Cancelled`.

### Fixed
- **`zencodec` probe & memory estimate (#92):** Preserve ICC profiles and color authority in `HeicDecodeJob::probe` while honoring `DecodePolicy`, and report `peak_memory_bytes_max` from `estimate_decode_resources`.
- **`unci` RGB channel order, `colr nclx` handling, and `uncC` field alignment:** Map ISO 23001-17 Red/Green/Blue components to `DecodedFrame`'s H.273 GBR planes (`Cr`/`Y`/`Cb`) instead of `Y`/`Cb`/`Cr`, preserve `matrix_coeffs = 0` on uncompressed RGB items even when `colr nclx` specifies a non-zero matrix, and parse `uncC`'s 4-byte `pixel_size` field at its exact ISO 23001-17 offset (fixing misaligned `row_align_size`, `tile_align_size`, and tile grid counts).

## [0.2.1] - 2026-12-09

- Drop `ultrahdr-core` in favor of `zenpixels 0.6`, `zenpixels-convert 0.6.1`, `linear-srgb 0.7.1`, `zencodec 0.2`, and `zenmeta 0.1` from crates.io, removing all production `[patch.crates-io]` git pins.
- Accept application-provided HEVC decoders with the optional `backend-external`
  feature. Check grid capability before scheduling tiles so unavailable decoders
  can fall back to the parallel Rust path.

- Decode eligible intra HEVC wavefront rows in parallel on native and threaded WASI targets.
  The row workers respect the decode request's thread and memory limits.
- Use NEON widening multiplies and rounded shifts for HEVC inverse
  quantization. Use NEON butterflies for 4×4 and 8×8 inverse DCT and SIMD
  for 4×4 residual adds.
- Look up inverse HEVC coefficient scan positions in precomputed tables.
- Read the final one or two CABAC bypass bins directly.
- Vectorize HEVC edge SAO, pack RGB8 directly from SIMD registers, and
  accelerate 90° and 270° plane rotation on WebAssembly SIMD.
- Expand HEVC scaling matrices once per slice, transform size, and matrix ID.
- Validate HEIF box boundaries, item extents, and property indexes. Preserve
  color and alpha metadata through identity-derived items and shared decode
  paths.
- Reconstruct legacy Apple HDR gain maps with the Apple gain curve. Gain
  maps with ISO rendering parameters continue to use those parameters.
- Read VideoToolbox Main10 output at its native depth and range. Unsupported
  depths can fall through to another enabled backend.
- Assemble software-decoded grids in bounded tile batches. Full-frame decode
  can release each batch before starting the next.
- Honor the HEVC PPS range-extension SAO shifts for luma and chroma. The
  12-bit regression fixtures cover both default and explicitly signaled shifts.
- Keep intra prediction from reading an earlier slice's top reference
  samples at independent, row-aligned slice boundaries in untiled pictures.
- The optional `image` integration remains a decoding hook adapter.

- Enable `std` by default so standard builds detect SIMD features at runtime.
  Select an HEVC backend explicitly. For `no_std + alloc`, disable default
  features and select `backend-rust`.

- Use the shared SIMD transpose kernels for 90° and 270° HEIC plane rotation.

- Pack CABAC context state and decode groups of coefficient sign and Rice
  prefix bins together.

- Streamline intra reference preparation and use AVX2 and NEON for angular
  prediction from top reference samples.

- Decode compatible HEIC grid tiles in a shared native decoder session.
  VA-API queues up to four independent tiles before readback, and D3D11VA
  reuses its staging texture. VA-API now honors the slice loop-filter
  fields for wavefront-coded images, including the bundled Apple HDR grid.

- Restore Linux VA-API HEVC decode by retaining the render node, using the
  libva slice buffer types, and submitting scaling matrices in raster order.
  The hardware gate checks Main and Main10 output. HEIC grids honor the
  backend allowlist and reuse VA-API sessions across compatible tiles.

- Add optional borrowed Pulse observation to native decode requests. Shared
  decoder jobs and pull sessions retain their progress and cancellation controls.

- Fix full- and narrow-range native high-bit YUV conversion, and scale
  auxiliary alpha at its own depth. Register alpha before clean aperture
  and orientation transforms.
- Recognize case-sensitive restricted ICC (`rICC`). Report malformed
  restricted ICC payloads separately from unknown color types.
- Preserve native HDR-base precision on gain-map decode and carry separate
  HDR gain sample and ISO curve arity. Alternate color and measured content
  light levels accompany reconstructed output.
- Use Zenpixels 0.6 in the optional zencodec adapter and gain-map renderer.
  Decoded images retain their source color claims and active RGB color.
  ISO gain-map reconstruction preserves orientation, gain parameters and
  alternate color.
- Push and pull decoding honor Preserve and Correct on transformed images.
  The push adapter respects caller-declared row bounds and destination strides.
  Gain-map components carry an untagged numeric pixel spec.

- Upgrade `archmage` and `magetypes` to `0.9.33`, refresh `fuzz/Cargo.lock`, fix Clippy 1.100 `needless_range_loop` warnings in `src/hevc/`, remove banned Intel macOS runners from `vt-debug.yml`, and set `CROSS_CONTAINER_OPTS: --security-opt seccomp=unconfined` on the `i686` `cross` CI job.

- Correct deblocking QP for zero-residual TUs preceding a CU's coded QP delta.
- Add `DecoderConfig::decode_depth_with_limits` with cancellation, caller
  limits and strict length-prefixed HEVC depth-representation SEI parsing.

- U16 decodes state `ExactDepth` at the frame's depth, so a later step can tell a 10-bit source from full 16-bit samples. Covers `to_rgb16` and `to_rgba16` output through the zencodec adapter.

- HEVC zero-only frame maps and transform buffers request allocator-zeroed storage; nonzero sample and prediction sentinels retain their original fills.

- Reduce CPU HEVC decode work with a single CABAC renormalization shift,
  reusable coefficient storage, precomputed significance contexts, and
  fewer counter updates in the bin decoder. Reuse the significant
  coefficient scan order for level and sign reconstruction. Convert large
  4:2:0 RGB8 software decodes in row bands when using the default Rayon
  pool.

- The source policy explicitly admits the pixel repository already pinned in the manifest, retaining denial of other undeclared Git sources.

- Standalone fuzz builds repeat the shared metadata and pixel patches. Production HEIC and UltraHDR buffers select the same pixel types; legacy metric test dependencies remain separate. All fuzz targets and the root inventory library compile with the repaired lockfiles.

- Uncompressed-item output explicitly uses zeroed byte allocation, independent of zencodec. Forward fallible allocation to shared HEVC frame storage, preserving its nonzero sample sentinel. Standalone builds pin zenmeta to the existing shared-contract revision.

### Fixed

- ICC is now the color authority when a `prof` box and `nclx` are both present, matching zenavif and every color-managed reader measured. `nclx` stays available for the matrix and range.

### Dependency compatibility

- Admit archmage/magetypes 0.9.31-beta.1 in the current-main tool graph while retaining compatible stable requirements (`e46202b1`). Strict library lint and the std/backend-rust library suites pass (84 and 25 tests).

### Added

- `image` feature: `register_decoding_hook()` registers HEIC/HEIF decoding with the `image` crate's hook system (`image::open` by extension; `load_from_memory` for files whose major brand is an HEVC brand). Contributed by SimonIT (#5). Test: `image_hook_pixels_match_direct_decode`.

### Fixed (colour)

- An item with both a `colr prof` (ICC) and a `colr nclx` kept only the last one listed, so with the ICC last the nclx matrix and range no longer drove the YUV-to-RGB conversion (heic#53: 9.6 MAD against libheif on the reported fixture). Decoding, probing and inventory now read the nclx and the profile separately (`HeifContainer::item_nclx` / `item_icc`, crate-private); `Item::color_info` is unchanged. Tests: `both_colr_boxes_are_kept_in_either_order`.

### Dependency integration

- Use zencodec/zenmeta/testkit `d327434b` and ultrahdr `a834b2cc` together so the streaming consumer shares the gain-map parameter type. Native library and policy/inventory tests, workspace lint and standalone inventory fuzz compilation pass (`just contract-pin-check`).

- Align temporary zencodec/zenmeta/testkit pins with the checked fidelity and operation-matrix contracts (`4fda4391`). Replace coordinated git pins with released versions before publication.


### Added

- Incremental decode through zencodec's `WholeFileIncremental`: `dyn_incremental_decoder` reports the header as soon as a prefix probes and decodes once the file is complete (HEIF needs the whole container before HEVC tiles decode). `DecodeCapabilities` declares `incremental`; `tests/sansio.rs` runs the testkit's incremental contract on four fixtures. Pins zencodec `fa49f7ce` and ultrahdr-core `e6abe1cd` so both share one zencodec.
- Shared decoder-policy and inventory contract tests using a native HEIC fixture, with inventory enabled and disabled. The testkit revision remains pinned until its release.

### Metadata integration

- Add default-off `inventory`, reusing the structural walker and mutation/oracle
  tests from PR 57 (`628ebc30`). `DecodeJob::inventory` returns the shared
  zencodec inventory; builds without the feature return typed unsupported.
- Reuse PR 51 (`e8008485`): requested gain-map decode/buffer failures propagate;
  component extraction rejects absent/invalid rendering parameters; present
  ISO 21496-1 data is authoritative and cannot fall back to Apple headroom.
- Apple gain-map inspection delegates to zenmeta's strict parser. Public
  signatures keep zencodec/HEIC types. Native container extraction remains
  available without zenmeta, zencodecs or zenpipe.
- Temporary pinned metadata dependencies share zencodec `702a6260`; ultrahdr
  retains f16 support explicitly. Replace pins before publishing. Existing
  queued breaks below predate this extraction and remain release concerns.
- Reuse container parsing for inventory and decode. Track-role reporting is
  collected only for inspection, and inventory-only helpers are feature-gated.

### QUEUED BREAKING CHANGES

- Set the zencodec adapter's orientation with
  `HeicDecoderConfig::with_orientation(...)`. The `orientation` field is
  private.

- The `std`-gated diagnostic functions `cabac_bin_trace` and
  `enable_deblock_trace` remain callable for existing tools. They are
  hidden from the documented API.

- `HdrGainMap::data` uses `width * height * channels` bytes. Legacy Apple
  maps still have one channel. ISO maps may carry three interleaved
  numeric RGB channels. `DecodedFrame` records optional alpha depth.


- `DecodedFrame` remains re-exported as `heic::DecodedFrame`, but its six
  allocating conversion methods (`to_rgb`, `to_rgba`, `to_bgr`, `to_bgra`,
  `to_rgb16`, `to_rgba16`) now return `heic_core::HevcError` instead of
  `heic::HevcError` after the pre-existing move to heic-core (`0a0b484`).
  The crates.io 0.1.6 audit is recorded in `docs/metadata-api-audit.md`.
<!-- Breaking changes that will ship together in the next major (or minor for 0.x) release.
     Add items here as you discover them. Do NOT ship these piecemeal — batch them. -->

- **Default `cargo build` now fails with a `compile_error!` directing the user to enable a backend feature.** Previously the pure-Rust decoder shipped automatically as `default = ["std"]`; now the user MUST opt into at least one of `backend-rust`, `backend-mediafoundation`, `backend-videotoolbox`, `backend-mediacodec`, `backend-vaapi`, or `backend-d3d11va`. This is the 0.2.0 breaking change. The existing `default` build pulled in `heic`'s entire HEVC implementation unconditionally; the new layout makes the backend explicit and lets callers choose a decoder for their target.
- **`DecoderConfig` gains an allowlist API** (`with_backend`, `with_backends`, `recommended_backends`). Decoding without any backend in the allowlist returns `HeicError::NoBackendSelected`. `DecoderConfig::recommended_backends()` constructs a platform-aware default order from the compiled-in backends.
- **The `zencodec` decode-trait impls (feature `zencodec`) now return `At<zencodec::CodecError>`** (the shared "envelope", Pattern B) instead of `At<HeicError>`. Breaking only for callers that matched the **zencodec-trait** boundary error as `HeicError` — switch to `err.category()` (a `zencodec::ErrorCategory`) / `err.error().codec()` (`Some("heic")`), or the `CodecErrorExt` accessors. The native rich-error API (`DecoderConfig::decode`, `decode_rgba8`, `ImageInfo::from_bytes`, …) is unchanged and still returns `At<HeicError>`.
- **Every public `Result` is now `whereat`-located end to end — `ImageInfo::from_bytes` returns `Result<ImageInfo, At<ProbeError>>` and the raw HEVC entry points return `At<HevcError>`** (`src/lib.rs`, `src/error.rs`, `src/hevc/mod.rs`, `src/hevc/params.rs`, `src/codec.rs`, follow-up to #25). Previously `from_bytes` returned a bare `ProbeError` and `hevc::decode`, `decode_with_config[_stop]`, `get_info[_from_config]`, `params::parse_{vps,sps,pps}` and `VideoDecoder::{decode_nal,decode_annex_b}` returned a bare `HevcError` — the decoder-origin trace #25 added internally was stripped at those boundaries. Now `hevc::Result<T>` (`= Result<T, At<HevcError>>`) is public and every entry point returns it unchanged; `ProbeError::Corrupt` carries a bare `HeicError` (was `At<HeicError>`) with the location on the enclosing `At<ProbeError>` instead of nested; and the `zencodec` grid-tile path in `codec.rs` that used the `#[track_caller] From<HevcError>` hop now keeps the decoder origin too. Migration: `Err(ProbeError::NeedMoreData)` patterns become `Err(e) if matches!(e.error(), ProbeError::NeedMoreData)`; `HevcError` matches become `err.error()` matches; `At::into_inner()` recovers the old bare payload. `DecoderConfig::decode` & co. already returned `At<HeicError>` and are unchanged; the `zencodec` trait boundary still returns `At<zencodec::CodecError>`. Verified: `tests/whereat_hevc_trace.rs` asserts the origin frame of a corrupt probe is in `src/heif/` and of `hevc::get_info` is in `src/hevc/`; the bundled corpus decodes byte-identically before/after (56/56 decodable files, identical sha256 + identical exit codes on all 119 files via `examples/decode`).
- **`HeicError::AllBackendsFailed` changed from a tuple variant (`AllBackendsFailed(String)`) to a struct variant** (`AllBackendsFailed { detail: String, rejected_bitstream: bool }`). The new `rejected_bitstream` field distinguishes "no backend could even be tried" (every backend reported itself unavailable) from "at least one available backend rejected this specific bitstream" — see the `zencodec` category mapping (`error.rs`). Breaking for any exhaustive/tuple-style match on this variant.

### Added
- Typed `HeicError::Inventory` (inventory feature only) preserves shared part
  limits and structural errors; coordinated metadata pins use `c1c3292f`.
- **`feature = "zencodec"`: adopt the zencodec `CategorizedError` / `ErrorCategory` taxonomy (Pattern B, zencodec PR #116's two-level origin-first reshape)** (`src/error.rs`, `src/codec.rs`, `src/backend.rs`). `HeicError`, `HevcError`, and `ProbeError` each implement `zencodec::CategorizedError` (`codec_name() -> Some("heic")`, `category() -> ErrorCategory`), and the `zencodec` decode-trait impls now return the shared `At<zencodec::CodecError>` envelope (see the QUEUED BREAKING CHANGES entry above) instead of the native `At<HeicError>`, so a generic consumer routes on `.category()` (HTTP status, retry policy, logging) without naming heic's own error types, and recovers both the category and the codec name after erasure to `Box<dyn Error>`. The native rich-error API is untouched. New `HeicError` variants: `Truncated`, `NotHeif` (see next entry), `InvalidRequest` (general caller-request-parameter bucket, e.g. an unrecognized future `GainMapRender` variant), and — only with the `zencodec` feature, since they carry a zencodec-typed payload — `ResourceLimit(zencodec::LimitExceeded)` and `UnsupportedOperation(zencodec::UnsupportedOperation)`.
- **`zencodec` bumped to the released `0.1.26`, `zencodec-testkit` to the released `0.1.0`** (`Cargo.toml`, `deny.toml`), which ship the two-level origin-first `ErrorCategory` reshape (PR #116) this feature adopts. Both now resolve from crates.io as plain version deps: the temporary `[patch.crates-io]` zencodec git pin (used while 0.1.26 was unreleased, then briefly retained tag-pinned to `v0.1.26` for graph unification while `zencodec-testkit` was still git-only) is fully removed, along with `deny.toml`'s matching `imazen/zencodec` allow-git entry. The published `zencodec-testkit 0.1.0` declares `zencodec ^0.1.26`, so both deps unify on a single registry crate instance with no patch.

### Changed

- Pin standalone codec/pixel operation dependencies to the verified saliency consumer cohort.
  Full standalone resolution still needs other optional/dev crates to admit SIMD beta.2.

- Accept the archmage and magetypes 0.9.31 stable release.
- `av1` feature: `rav1d-safe` 0.5 → 0.6; `unci` feature: `zenflate` 0.3 → 0.4. Neither appears in heic's public API; both need Rust 1.89, as heic does (ea76e5b).
- Dependency floors raised to the tested versions across the workspace (`archmage`/`magetypes` 0.9.29, `rayon` 1.12.0, `bytemuck` 1.25.2, backend crates' `windows`/`objc2` requirements). `ultrahdr-core` 0.6 needs Rust 1.92 and stays on its git patch (3e49296).
- **`zencodec` / `zencodec-testkit` / `zenpixels` requirements now span the published minor and the next one** (`Cargo.toml`): `zencodec >=0.1.26, <0.3.0`, `zencodec-testkit >=0.1.0, <0.3.0`, `zenpixels >=0.2.11, <0.4.0`. For a `0.x` crate Cargo treats the minor as the major, so the previous plain `"0.1.26"` meant `^0.1.26` = `>=0.1.26, <0.2.0` and a `zencodec 0.2.0` release would have been invisible until this manifest was hand-edited — which is what the `zencodec 0.1.26` rollout cost across every consumer repo. Floors are unchanged and nothing newer is published, so resolution is identical today (verified: `cargo metadata` resolves one `zencodec 0.1.26`, one `zencodec-testkit 0.1.0`, one `zenpixels 0.2.16`). **Caveat recorded in `Cargo.toml`:** the *published* `zencodec-testkit 0.1.0` still declares `zencodec ^0.1.26`, so it must republish with the widened range before `zencodec 0.2.0` ships or this dev-dep graph would carry two `zencodec` copies.
- **HEVC decoder errors now carry the decoder line that detected them, not just the module boundary** (`src/hevc/*.rs`, `src/error.rs`, #25). The decoder's internal `Result` is now `At<HevcError>` (a `whereat`-located error): every `HevcError` origin across `bitstream.rs`, `cabac.rs`, `params.rs`, `slice.rs`, `refpic.rs`, `residual.rs`, `ctu.rs`, `sao.rs`, `dpb.rs`, `intra.rs`, `transforms.rs` and `mod.rs` is now born via `at!()`, and the container/backend boundary (`decode.rs`, `backend.rs`, `codec.rs`, `lib.rs`) converts with `crate::error::hevc_at(..).at()` — so a server trace on a corrupt bitstream points at the failing syntax element (e.g. `src/hevc/ctu.rs`) followed by the boundary frame, instead of starting at the `From<HevcError> for At<HeicError>` conversion site. This entry originally kept the public `hevc::*` signatures at `-> Result<_, HevcError>` (crate-internal `*_at` variants carried the trace; the public wrappers stripped it); that split is gone — see the QUEUED BREAKING CHANGES entry above: the public entry points now return `At<HevcError>` directly. The CABAC hot path keeps a register-sized `Result<_, CabacError>` (a 1-byte enum) so per-bin decoding is not slowed by returning the 40-byte `At<HevcError>`; the `#[track_caller] From<CabacError> for At<HevcError>` records the caller's `?` as the origin. Verified: `tests/whereat_hevc_trace.rs` + `hevc::tests` assert the captured origin file is inside `src/hevc/` for a corrupt SPS / slice and that the boundary frame is recorded (each mutation-verified); whole-image decode is unchanged within noise (example.heic ~44 ms before and after, hyperfine n=20 alternating).

### Fixed
- **Pushes to `main` now cancel their superseded CI runs.** `ci.yml` keyed its concurrency group on `${{ github.head_ref || github.run_id }}`. `github.head_ref` is populated only for `pull_request` events, so on a push it was empty and the group fell through to `github.run_id` — unique per run, so no two pushes ever shared a group and `cancel-in-progress` could never fire. Every push started a full matrix that ran to completion even when several commits landed seconds apart, and this matrix carries both `macos-latest` and `macos-26-intel`, so the waste landed on the scarcest runner pool. Now keyed on `${{ github.ref }}`, which is set for both event types (`refs/heads/main` on push, `refs/pull/N/merge` on a PR): PR cancellation is unchanged and consecutive pushes supersede each other. This matches the form `fuzz.yml`, `d3d11va-runtime.yml` and `mediacodec-runtime.yml` already used correctly.
- **The fuzz-regression harness skipped a missing corpus, never replayed 3 of the 35 committed seeds, and guarded a count 25 lower than the corpus it protects** (`tests/fuzz_regression.rs`). Three separate holes, all in the direction of passing when it should not: (1) all three tests opened with `if !dir.exists() { eprintln!("SKIP: …"); return; }` (the probe test not even printing) — a corpus that failed to check out was a **silent green run**, which is exactly the runtime self-skip the project rules ban, and it is the one outcome every way of losing a corpus produces; (2) the scan was `read_dir` + `if !path.is_file() { continue; }`, so the `fuzz/regression/fuzz_hevc_raw/` subdirectory was stepped over and its 3 seeds — including the two largest raw-HEVC repros in the corpus — were **never replayed by anything**; (3) the guard was `assert!(count >= 10)` against a 35-seed corpus, so 25 seeds could be deleted without the gate noticing. Coverage was short too: the 7 fuzz targets drive only 5 distinct entry points — `fuzz_decode_av1`, `fuzz_decode_unci` and `fuzz_decode_limits` apply the same four caps to the same call chain, differing by a trailing comment and a discarded `let result =` binding, and `fuzz/Cargo.toml` builds every binary from one `heic` with `backend-rust,av1,unci` so features do not separate them either (they are separate binaries so libFuzzer keeps a corpus per input class) — and only 3 of the 5 were replayed — the unlimited `DecoderConfig::decode()` of `fuzz_target_1` and the whole colour-conversion surface of `fuzz_color_transform` were absent. Rewritten around a local `RegressionSuite` that mirrors the `min_seeds` / `RegressionReport` shape of the shared `zenutils-fuzz` crate (kept in-file, not depended on, until that API is released — migration is then a two-line import swap): a missing or unreadable seed directory is a hard failure with a message naming which it was, the walk is recursive, `README`-style meta files (dotfiles, `*.md`, `*.txt`) are excluded, and the seed count is **pinned** to the 35 tracked seeds rather than floored, so a deleted seed fails and says how many went missing. The count reported is produced inside the filter that does the walking, so it cannot drift from what actually ran. Replay went from **32 seeds x 3 entry points = 96 invocations to 35 x 5 = 175**, in 0.05 s. All 35 seeds pass — no seed still reproduces a crash. Mutation-verified, each failing only as intended and each restored: renaming `fuzz/regression/` fails with "does not exist" (previously: silent pass); emptying it fails with "yielded 0 seed(s) … 35 went missing"; deleting one seed fails with "1 seed(s) went missing"; removing just `fuzz_hevc_raw/` yields exactly the 32 seeds the old non-recursive scan saw, which is the direct measurement of hole (2); and a deliberately panicking target is caught and reported with seed path, byte count and target name, proving the replay is not vacuous.
- **`Limits` rustdoc contradicted itself about whether `Limits::default()` is capped** (`src/lib.rs`, #22). The type summary and the `Default` impl both state that `default()` returns exactly `Limits::server_defaults()` (16 384² / 256 MP / 1 GiB) — true since the footgun fix that made it so — but the `# Server safety` section a few lines below still carried the pre-fix text: "`Limits::default()` is **all-`None` (uncapped)** — passing `Some(Limits::default())` to a decode therefore *removes* protection rather than adding it." A reader who trusted that section would steer away from `default()` for exactly the wrong reason, and it was the last surviving statement of the behaviour #22 was filed against. Rewritten to the guarantee that actually holds: `default()` == `server_defaults()` == the fallback the decoder applies when limits are omitted, so `Some(Limits::default())` is never weaker than passing `None`, and only setting a field to `None` explicitly lifts a cap. The guarantee is now pinned rather than asserted: `limits_default_tests::default_matches_the_omitted_limits_decode_fallback` checks `Limits::default()` field-for-field against the internal `decode::DEFAULT_LIMITS` fallback — two separately-written constants that the three existing tests compared only to literals, so neither would have caught the other drifting (mutation-verified: retuning `DEFAULT_LIMITS.max_pixels` fails the new test and only the new test).
- **`feature = "parallel"`: grid tiles were decoded with `Unstoppable`, so a grid decode had no cancellation checkpoint anywhere inside HEVC** (`src/decode.rs`, #22). `decode_tiles_parallel` never took a `Stop` at all — all three of its arms (forced single-thread, bounded pool, global pool) called `hevc::decode_with_config`, which substitutes `Unstoppable`. So on a `parallel` build the caller's token was observed only in the container phase: not between tiles, and not inside any tile's CTU loop. That is the same defect #22 reports for a single frame, reintroduced by a feature flag and hitting grids — the shape most HEIC files actually are (and the shape `example.heic` and every iPhone photo take). The non-`parallel` tile loops were never affected; they `check_stop` between tiles and pass `stop` to `backend::decode_one_tile`. `decode_tiles_parallel` now takes `stop` and decodes each tile through `hevc::decode_with_config_stop`; `enough::Stop` is `Send + Sync`, so the shared `&dyn Stop` crosses into the rayon closures unchanged, and rayon's `collect::<Result<_>>()` stops scheduling further tiles once one returns `Cancelled`. New `parallel_grid_tiles_decode_under_the_callers_stop` budgets a counting token to exactly the 39 container-phase polls that `features/grid.heic` performs and requires the decode to cancel, then requires it to succeed with exactly two more polls per tile (slice entry + the CTU-0 poll, 4 tiles) — pinning the per-tile cost from both sides. Mutation-verified: reverting to `decode_with_config` decodes the whole 96x96 grid inside the container-only budget and fails this test, while both pre-existing cancellation tests stay green.
- **The mid-frame HEVC cancellation added for #22 was covered only by a test that would pass without it** (`tests/cov_decode_orchestration.rs`, #22). `cancellation_aborts_single_image_decode` uses an always-cancelled `Stop`, which fires at the container-level `check_stop` well before any HEVC work begins — so it asserted nothing about the per-CTU poll in `SliceContext::decode_slice` that the issue actually asked for, and would have stayed green if that poll were deleted (verified: with the poll disabled, it and `cancellation_token_aborts_decode` both still pass). New `hevc_ctu_loop_polls_stop_mid_frame` drops to the raw `hevc::decode_with_config_stop` entry point, which has exactly two stop checkpoints — the slice-entry `should_stop()` and the per-CTU poll — and uses a counting `StopAfter(1)` token that lets the entry check through, so only the CTU loop can produce the `Cancelled`; it also asserts the token was polled more than once and pairs the run with an `Unstoppable` control decode so an `Err` cannot be blamed on the bitstream. Mutation-verified: disabling the `ctu_count % STOP_CHECK_CTU_INTERVAL` poll fails this test and only this test.
- **`heic-core`'s `missing_docs` lint was never actually enforced** (`heic-core/Cargo.toml`, `heic-core/src/lib.rs`, #22). It was set to `warn` in both `[lints.rust]` and the crate root, but nothing turned that warning into an error: CI's four clippy jobs all run `cargo clippy --lib … -- -D warnings` against the *root* `heic` package, and a command-line `-D warnings` does not reach a dependency's own compilation, so `heic-core` — which is exactly the crate the six backend implementations code against — could grow undocumented public API silently. Both sites are now `deny`, which `[lints]` applies to the package however it is built, dependency builds included. (Both had to move: a source-level `#![warn(..)]` attribute overrides the level Cargo passes from the manifest, so leaving the crate-root attribute at `warn` would have silently downgraded the manifest's `deny`; a comment at each site records the coupling.) No existing item needed a doc comment — verified clean on all four feature combinations (`--no-default-features` ± `std` ± `fallible-alloc`) and on `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, `i686-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` and `wasm32-unknown-unknown`, which covers the `cfg(target_arch)`-gated `color_convert_neon` / `color_convert_wasm` modules. Mutation-verified in both directions: adding an undocumented `pub struct` to `heic-core` now fails `cargo check -p heic` (the dependency build), and fails only as a warning under the previous `warn` setting.
- **HEVC decoder: 4:2:2 chroma (`chroma_format_idc = 2`, e.g. Fujifilm `.HIF`) now decodes sample-exactly instead of desyncing or returning out-of-range chroma** (`src/hevc/ctu.rs`, `src/hevc/deblock.rs`, #48, 794fd68 + this). The CTU/transform path only distinguished 4:4:4 from "everything else", so 4:2:2 fell through the 4:2:0 branch. 8-bit streams failed with a misleading "truncated bitstream" / `cu_qp_delta` error a few CTBs in; 10-bit streams returned `Ok` with chroma ~17x outside the legal range; and the `53fe923` monochrome entry's "4:2:0/4:2:2/4:4:4 unaffected" claim was wrong for 4:2:2. Fixed, per H.265: (1) `transform_tree` reads the second `cbf_cb`/`cbf_cr` pair that `ChromaArrayType == 2` codes for the bottom chroma block (7.3.8.8; the skipped bins were the CABAC desync); (2) each chroma TB is two square blocks stacked vertically at chroma `(x0/2, y0)` and `(x0/2, y0 + (1 << log2TrafoSizeC))` — `cy = y0`, not `y0/2` — decoded cb0, cb1, cr0, cr1 with the bottom block predicted from the reconstructed top one (7.3.8.10 / 8.4.4.1), in both the leaf and the 8x8→4x4 parent-handled case; (3) `IntraPredModeC` is remapped through Table 8-3 (chroma is half width, full height, so every angle steepens), which also drives the 4x4 scan order; (4) the `cu_qp_delta` chroma-QP re-derivation and the deblocking chroma QP now use `QpC = Min(qPi, 51)` for `ChromaArrayType != 1` (8.6.1 / 8.7.2.5.5) instead of the 4:2:0 Table 8-10 — the slice-init site already did, and this also corrects 4:4:4 at qPi ≥ 30. 794fd68 first landed a fail-fast `HevcError::Unsupported` gate; it is removed. Verification: x265 `--lossless` 8/10-bit raw streams reproduce their i422 sources bit-exactly; heif-enc `chroma=422` 8/10-bit HEICs (q=35 / q=60, so the high-QP chroma table and deblocking are exercised) match libde265 `dec265` sample-exactly; and the ITU RExt conformance streams `ADJUST_IPRED_ANGLE_A_RExt_Mitsubishi_2` (1920x1080 10-bit, all 35 chroma modes at every block size) and `GENERAL_10b_422_RExt_Sony_1` sequence 0 decode sample-exactly against dec265 (which reproduces the official md5s). `Main_422_10_A/B_RExt_Sony_2` and GENERAL sequence 1 still fail: they use the PPS range-extension `chroma_qp_offset_list` (`cu_chroma_qp_offset_flag`), an unimplemented RExt tool independent of the chroma format (README Known limitations). Fixtures: `scripts/gen_422_fixtures.py` (deterministic synthetic content, x265 + heif-enc + dec265), tests: `tests/chroma422.rs` (6 tests, each fix mutation-verified), tool: `examples/annexb_vs_yuv.rs` (Annex-B vs reference YUV, per frame/plane).
- **`probe_error_to_heic` collapsed two distinct probe failures into `Image(Malformed)`** (`src/codec.rs`, `feature = "zencodec"`). `ProbeError::NeedMoreData` and `ProbeError::InvalidFormat` both mapped to `HeicError::InvalidData` at the `zencodec` trait boundary, even though `ProbeError` itself already categorizes them correctly (`NeedMoreData` -> `Image(UnexpectedEof)`, `InvalidFormat` -> `Image(Unsupported(Type))`) — the distinction was lost going through `HeicError`, which the envelope is built from. A truncated input (retry once more bytes arrive) and a non-HEIC input (never valid, wrong format) were both reported as "the image is corrupt" — wrong for both a retry policy and an HTTP status. Added `HeicError::Truncated` / `HeicError::NotHeif` and routed `probe_error_to_heic` through them instead of the shared `InvalidData` variant.
- **4 call sites reported a caller-request-origin failure (pixel-format negotiation, animation decode, an unrecognized `GainMapRender` variant) as an image-bytes-origin one** (`src/codec.rs`, `feature = "zencodec"`). `negotiate_pixel_format` finding no overlap between the caller's `preferred` list and what an image can produce (4 sites: `probe`/`decode`/`streaming_decoder`/grid-tile setup) was reported as `HeicError::InvalidData("pixel format negotiation failed")` (`Image(Malformed)`) — as if the image bytes were corrupt, when the actual fault is the caller's requested pixel-format list. Now routes through `HeicError::UnsupportedOperation(zencodec::UnsupportedOperation::PixelFormat)` (`Request(Unsupported(PixelFormat))`). `animation_frame_decoder`'s "HEIC does not support animation decoding" similarly moved from `HeicError::Unsupported` (`Image(Unsupported(Feature))`) to `UnsupportedOperation::AnimationDecode` (`Request(Unsupported(AnimationDecode))`) — HEIC has no concept of an animation at all; that's an invocation gap, not an image-feature gap. An unrecognized (future, `#[non_exhaustive]`) `GainMapRender` variant now routes through the new `HeicError::InvalidRequest` (`Request(Invalid(Parameters))`) instead of the same `Unsupported` bucket.
- **`AllBackendsFailed` had no way to distinguish "no decoder installed" from "decoder rejected the bitstream"** (`src/backend.rs`, `src/error.rs`). The multi-backend dispatch loop already receives structurally distinct `BackendError::Unavailable` (environment/deployment gap) vs `BackendError::Decode` (the backend actually attempted the bitstream and rejected it) per backend, but collapsed both into the same `last_err: Option<String>` slot before constructing `HeicError::AllBackendsFailed`, discarding which kind occurred. The dispatch loop now tracks `rejected_bitstream: bool` (set only by `BackendError::Decode`) and threads it into the reshaped `AllBackendsFailed` struct variant (see QUEUED BREAKING CHANGES); `category()` routes `rejected_bitstream: true` to `Image(Malformed)` and `false` to `Internal(InternalKind::Dependency)`.
- **`From<heic_core::error::HevcError> for HevcError` silently mapped every future heic-core variant to `AllocationFailed`** (`src/error.rs`). `heic_core::error::HevcError` is `#[non_exhaustive]` with exactly two variants today (`AllocationFailed`, `DimensionOverflow`), both matched explicitly — but the wildcard arm guessed `AllocationFailed` for anything else, which would mislabel a future non-alloc heic-core error as OOM. Added `HevcError::CoreUnclassified(String)` (captures the unmatched variant's `Display` text; categorizes as `Internal(InternalKind::Dependency)` — an honest "unclassified", not a permanent home) and routed the wildcard through it instead.
- **CI: `cargo deny check` (Supply-chain job) green again** (`deny.toml`, `Cargo.toml`). The
  `zensim`/`zensim-regress` dev-dependency git pins (and their own transitive `zenanalyze` git
  dependency, via `zenpredict`) were never added to `[sources].allow-git`, and were declared with no
  `version` requirement (flagged as `bans.wildcards`). Added both git sources to the allowlist and
  pinned `version = "0.3.0"`/`"0.4.0"` (matching the resolved `Cargo.lock` versions at the pinned
  rev) alongside the existing `git`/`rev`; no behavior change, dev-dependencies only.
- **Test: `vec_with_capacity_fallible_oom_returns_err` (and the unci-gated
  `alloc_filled_fallible_oom_returns_err`) no longer flake on i686** (`src/alloc_util.rs`). Both
  requested `usize::MAX / 2` bytes to force a fallible-alloc `Err`; on i686 that's only ~2 GiB,
  which is reservable (not committed) virtual address space and could succeed instead of erroring.
  Now requests `usize::MAX`, which exceeds `isize::MAX` on every target and is rejected as a
  capacity-overflow `Err` before ever reaching the OS allocator — deterministic regardless of host
  address space.
- **HEVC decoder: reject `cu_qp_delta_abs` EGk suffix overflow instead of panicking**
  (`src/hevc/ctu.rs`). `decode_cu_qp_delta_abs` computed `suffix + 5` after an EGk(0) bypass decode
  with no overflow check; `decode_egk_bypass(0)` can legally return up to `u32::MAX - 1` for a
  crafted (non-conforming) bitstream, so the add could overflow `u32` — a panic with overflow
  checks on. Found by code review while auditing the neighboring range-check added for fuzz heic#40
  below. Now uses `checked_add` and returns `InvalidBitstream` on overflow. No change for any value
  a conforming bitstream can produce.
- **HEVC decoder: reject out-of-range `cu_qp_delta` instead of overflowing i32** (fuzz heic#40,
  `src/hevc/ctu.rs`). A crafted CABAC EGk suffix can decode a huge `cu_qp_delta_abs`; the QPY
  reconstruction (`ctu.rs:3665`) then overflowed `i32` on malformed input. Now validates
  `CuQpDeltaVal` against its H.265 §7.4.9.14 range `[-(26+QpBdOffsetY/2), 25+QpBdOffsetY/2]` at
  decode time and returns `InvalidBitstream`. No change for conforming bitstreams.
- **HEVC decoder: validate weighted-prediction weight deltas to their spec range** (fuzz heic#41,
  `src/hevc/slice.rs`). `delta_luma_weight`/`delta_chroma_weight` (list 0 and list 1) were read as
  `se(v) as i16` and added to the denominator, overflowing `i16` on malformed input
  (`slice.rs:811`). Now validates each delta against the H.265 §7.4.7.3 range `[-128, 127]` via a
  shared `read_weight_delta` helper before the add, returning `InvalidBitstream` otherwise. No
  change for conforming bitstreams.
- **HEVC decoder: clamp non-uniform tile boundaries to the picture's CTB extent** (fuzz heic#33,
  heic#37, `src/hevc/ctu.rs`). `compute_tile_boundaries` summed attacker-controlled
  `column_width`/`row_height` values (each up to `u16::MAX`, up to 20 columns / 22 rows) into
  `col_bd`/`row_bd` with no upper bound; a malformed PPS could make a single tile span a
  multi-thousand-CTB range, so `build_tile_scan_order`'s nested boundary loops pushed billions of
  `(u32, u32)` entries into an unbounded `Vec` and OOM'd (`malloc(2 GiB)` observed via both the raw
  HEVC entry point, `fuzz_hevc_raw` #33, and the HEIF container path, `fuzz_decode_unci` #37 — same
  root cause and fix). Each running boundary is now saturated to `pic_width`/`height_in_ctbs`. No
  change for conforming bitstreams (valid streams already partition the picture within its extent).
- **HEVC decoder: bail CABAC decode instead of grinding through a truncated slice's declared CTU
  count** (fuzz heic#34, `src/hevc/cabac.rs` + `src/hevc/ctu.rs`). A truncated slice declaring a
  large picture (up to ~1M CTUs) kept decoding CTUs after its CABAC data was exhausted —
  `decode_bypass`/bit-reads fabricate synthetic zero-bytes past end (standard CABAC tail behavior),
  so `end_of_slice_segment_flag` never fired and the loop ground through every declared CTU (~51s
  wall on a 294-byte input). `CabacDecoder` now counts zero-bytes fabricated past end-of-data
  (`overread_bytes`, reset on `seek_to`/`reinit` for each tile/WPP substream); the CTU loop bails
  with `InvalidBitstream` once that count exceeds the (sub)stream's own length plus slack, well past
  the few-byte final-renorm look-ahead a conformant stream performs. No change for conforming
  bitstreams.
- **HEVC decoder: bound inter-RPS `delta_idx` to avoid a u8 add-overflow panic** (fuzz heic#35,
  heic#36, `src/hevc/refpic.rs` + `src/hevc/slice.rs`). `parse_short_term_rps` computed
  `ref_rps_idx` as `st_rps_idx.checked_sub(delta_idx_minus1 + 1)`, but `delta_idx_minus1` is read as
  `ue(v)` and truncated to `u8`; a malformed slice-header inline RPS with `delta_idx_minus1 == 255`
  overflowed the `u8` `+ 1` and panicked (`refpic.rs:87`). Now computed in `u32` with chained
  `checked_sub`, returning `InvalidBitstream` for any out-of-range value. Reached via both the HEIF
  container decode (`fuzz_decode_unci` #36, x86_64) and the AV1 fuzz dispatch (`fuzz_decode_av1`
  #35, arm64) — same call path (`slice.rs` → `parse_short_term_rps`). No change for valid
  bitstreams.
- Silence a pre-existing `dead_code` clippy error on `AllocPreference::{Fallible,Infallible}`
  in non-`zencodec` builds (those variants are only constructed via the `zencodec` `From`
  impl) with `#[cfg_attr(not(feature = "zencodec"), allow(dead_code))]`.

### Documentation — README overhaul (2026-06-28)
- README split into `README.md` (GitHub, full badge row) + generated `README.crates.md` (crates.io, no badges) via `readme = "README.crates.md"`; added a `## Quick start` section, the MSRV badge, the rendered crosslink footer (placed last), absolute license links, and `crates.io:skip` markers around the perf table. Fixed stale `DecoderConfig::estimate_memory()` references to show the real `(width, height, layout)` signature and documented that `Limits::default()` carries safe server caps.

### Added — honor `AllocPreference` + `estimate_decode_resources` (2026-06-23)
- **`AllocPreference` (3-mode, per-site) is now honored at the untrusted decode
  allocation sites.** Big image-sized buffers (the full-image alpha / gain-map /
  depth-map / auxiliary planes, the concatenated AV1 OBU payload, the `unci`
  decompressed surface) default to the fallible `try_reserve` path (graceful
  `HeicError::OutOfMemory` on a crafted container); small bounded scratch (the
  per-tile overlay-offset list) defaults to the fast infallible path. An
  explicit `Fallible` / `Infallible` overrides every site; `CodecDefault` keeps
  each site's default. Threaded via a new `pub(crate)` field on the internal
  `Limits`, set from `ResourceLimits::prefer_fallible_allocations` at the
  `zencodec` decode boundary; the direct decode API is unchanged. New
  `src/alloc_util.rs` (a local 3-mode mirror enum + helpers, present even
  without the optional `zencodec` feature). Also adds a `checked_mul` overflow
  guard at the auxiliary-grayscale site. (`src/alloc_util.rs`, `src/decode.rs`,
  `src/codec.rs`, `src/lib.rs`.)
- **`HeicDecoderConfig` now implements `estimate_decode_resources`** (zencodec
  `DecoderConfig` trait): peak from the native `estimate_memory` upper bound
  (YCbCr planes + output buffer + deblock metadata, a safe over-count for grids)
  and a `~25 Mpix/s` HEVC-decode wall-time model, reported `SERIAL` and
  core-scaled via `at_cores`. (`src/codec.rs`.) Verified byte-identical decode
  across all three `AllocPreference` modes for the grid + single-image fixtures
  and a peak/time-monotonicity estimate test in `tests/cov_zencodec.rs`.

### Added — heaptrack decode allocation-profiling harness (2026-06-16)
- `examples/heaptrack_decode.rs`: a reusable harness that decodes a HEIC/HEIF
  file from bytes via `DecoderConfig::decode_request(..).decode()` in a loop, for
  profiling heap-allocation behavior under heaptrack/valgrind. Defaults to the
  bundled `example.heic` (1280×854, grid of 6 HEVC tiles) decoded 8×; a path +
  iteration count can be passed. Profiled result is healthy: ~88 allocations and
  ~13 temporaries per decode (O(small constant), not per-pixel or per-CTU), peak
  heap ≈ 9 MiB ≈ 2× the RGBA8 output (O(image)), and the leaked-allocation count
  stays pinned at 2 process statics regardless of iteration count (no per-decode
  leak, no unbounded growth). Driven by `just heaptrack-decode`.

### Fixed — `Limits::default()` footgun + per-CTU cancellation (2026-06-16, heic#29)
- **`Limits::default()` now carries the safe fallback caps** (`16_384 × 16_384`,
  256 MP, 1 GiB — identical to `Limits::server_defaults()`) instead of all-`None`
  (`src/lib.rs`). Previously a caller who passed `Limits::default()` got an
  *unbounded* decode — weaker than passing no limits at all, since the decoder
  applies the same `NO_LIMITS` fallback (`decode.rs:173`) when no `Limits` is
  supplied. A `Limits::default()` decode is now never weaker than the implicit
  bound. Lifting an individual cap is still possible by setting that field to
  `None` explicitly. Behavior change (not an API-signature break): a
  `Limits::default()` decode of a >256 MP / >1 GiB image now returns
  `LimitExceeded` where it previously proceeded. Pinned by
  `cov_public_api.rs::limits_default_carries_safe_fallback` and
  `lib.rs::limits_default_tests` (`default_is_safe_fallback_not_none`,
  `default_rejects_over_256mp_dimension`, `explicit_all_none_is_unbounded`).
- **Per-CTU cancellation in the HEVC slice loop.** `with_stop` was observed only
  at tile entry, so a large single-tile intra frame (e.g. 16384×16384) could not
  be interrupted once HEVC decode began. The CTU loop in
  `SliceContext::decode_slice` (`src/hevc/ctu.rs`) now polls the `Stop` token
  every `STOP_CHECK_CTU_INTERVAL` (256) CTUs — out of the per-sample inner work
  — returning `HevcError::Cancelled` on cancellation. `stop` is threaded through
  `decode_nal_units` → free `decode_slice` → `SliceContext::decode_slice` (the
  still-image HEIC path; the multi-frame video path passes `Unstoppable`).
  Pinned by `cov_decode_orchestration.rs::cancellation_aborts_single_image_decode`.

### Fixed — README: complete server setup, cancellation wiring, Rgba8 HDR behavior (2026-06-15)
- Added one copy-pasteable server `Cargo.toml` line and spelled out the
  `backend-rust` / `std` landmine: empty `default-features` emits a
  `compile_error!`, and `backend-rust` does NOT pull `std`, so a server that
  picks only `backend-rust` silently loses `std::fs` until it adds `std`
  explicitly (`Cargo.toml:56,75,83`). Showed `.with_stop()` wired into the
  decode builder with a real cancellable token — documented that the parameter
  is `&dyn enough::Stop`, the no-op is `enough::Unstoppable`, and
  `almost_enough::Stopper` (`Stopper::new()` + `.cancel()`) is the ready-made
  cancellable token (`src/lib.rs:1320`). Documented that a `PixelLayout::Rgba8`
  request on a 10-bit/HDR HEIC truncates to 8 bits (`sample >> (bit_depth − 8)`)
  with no PQ/HLG EOTF applied, and pointed at the precision-preserving
  `decode_to_frame().to_rgba16()` `u16` path (`heic-core/src/frame.rs:752,1004`).
  Found by an insulated external-developer usability test (README only, no
  source) that concluded the natural server snippet would not compile first-try.

### Fixed — HEVC slice_segment_address OOB panic on malformed input (2026-06-14, heic#26)
- `decode_slice` used the attacker-controlled `slice_segment_address` to index the
  per-CTB `tile_scan_idx` table and to derive `ctb_x`/`ctb_y` without bounds-
  checking it against the picture's CTB count. An address ≥ CTB count panicked
  (`len N index N` at `hevc/ctu.rs`), and a zero-CTB picture would divide by zero —
  a DoS for any code decoding untrusted HEVC/HEIC. Found by the fuzz farm
  (`fuzz_hevc_raw`, 64 distinct inputs, one site). Now rejected as
  `HevcError::InvalidBitstream`. Regression: `fuzz/regression/crash-slice-addr-oob-26`,
  newly exercised by `tests/fuzz_regression.rs::fuzz_regression_hevc_raw` (added —
  the existing harness only drove the HEIF container path, which never reaches the
  raw HEVC decoder where most fuzz bugs live). The `crash-*` gitignore rule now
  exempts `fuzz/regression/` so curated seeds track without a `git add -f` (also
  committing 5 previously-untracked named seeds).

### Fixed — orchestration suite red without the `unci` feature (2026-06-12, heic#21)
- `tests/cov_decode_orchestration.rs` ran its two uncompressed-HEIF decode
  tests unconditionally, so any feature set without `unci` (e.g. the
  documented `--features zencodec,backend-rust`) failed with
  `UnsupportedCodec`. The tests are now gated on `unci`, matching the
  established `parse_testdata.rs` / `cov_multicodec.rs` pattern, and a new
  `not(unci)` regression test (`uncompressed_heif_without_unci_errors_cleanly`,
  pinned on the 2.2 KB `uncompressed_comp_RGB.heif`) asserts the
  without-feature contract: probing still works and `decode` /
  `decode_into` return a clean `UnsupportedCodec` error instead of
  panicking. CI coverage (which always enables `unci`) is unchanged.

### Added — ISO 21496-1 (`tmap`) parameters drive `ReconstructHdr` + gain-map info (2026-06-11)
- The zencodec adapter's gain-map parameter source now mirrors
  `decode_gain_map`'s container precedence: the ISO 21496-1 binary payload
  from a HEIF Amendment 1 `tmap` derived item (iOS 18+ "Adaptive HDR",
  Samsung HDR) is authoritative — it carries the producer's real gain curve
  (gamma, min/max, offsets) — with the EXIF MakerNote headroom as the
  legacy-Apple fallback. Applies to `ReconstructHdr`, `Components`
  (`DecodedGainMap` params), and probe-time `GainMapPresence::Available`
  info. Verified against real iOS 18 captures (ISO gamma 0.65/0.73 ≠ the
  MakerNote-synthesized 1.0) and Samsung files (no XMP, no MakerNote — ISO
  payload is their only source).
- `ReconstructHdr` now decodes the base in display orientation: HEIC
  gain-map items are stored display-oriented while the primary may carry
  `irot`/`imir`, so applying in stored space stretched rotated captures'
  gain maps across the wrong axis. The output reports `Identity`
  orientation; an aspect-mismatch guard refuses inconsistent producers
  rather than silently distorting.
- New diagnostic example `examples/gain_map_info.rs`
  (`--reconstruct` runs the adapter path and reports descriptor / peak
  linear / CLL) for triaging real HDR captures.
- Known issue #19 (pre-existing): the default 1 GiB memory estimate
  rejects ~12.5 MP Samsung HDR files on plain decode.

### Added — native `ReconstructHdr` in the zencodec adapter (2026-06-10)
- `GainMapRender::ReconstructHdr` now reconstructs natively instead of
  downgrading to `Components`: the adapter decodes the SDR base as RGBA8,
  decodes the Apple HDR gain map, derives ISO 21496-1 parameters from the
  EXIF MakerNote headroom (`ultrahdr_core::{parse_exif_for_apple_hdr,
  from_apple_headroom}`), and applies via `ultrahdr_core::gainmap::apply_gainmap`
  into linear f32 (or f16 when preferred) RGBA. `target_headroom: None`
  reconstructs at the gain map's encoded maximum; the output `ImageInfo`
  carries a derived content-light-level + mastering-display envelope
  (primaries follow the base image's CICP). `reconstructs_hdr()` is now
  `true`. A present-but-undecodable gain map or missing headroom metadata
  is an error — never a silent SDR fallback. Tests
  `gain_map_render_reconstruct_*` in `tests/cov_zencodec.rs`.
- Gain-map parameters for `Components` / probe `GainMapInfo` now come from
  the EXIF MakerNote headroom instead of gain-map-item XMP (Apple HEICs
  carry no `hdrgm:` XMP; the previous XMP path silently fell back to
  default params). ultrahdr-core 0.4.1 → 0.5.0 (`GainMapMetadata` is now a
  `zencodec::GainMapParams` alias; the field-by-field converter is gone).
  Temporarily `[patch.crates-io]`-pinned to the imazen/ultrahdr rev carrying
  the MakerNote parser until the next ultrahdr-core release.

### Added — versioned public-API surface snapshots (2026-06-10)
- `docs/public-api/<crate>.txt` snapshots for all seven published crates, regenerated by `tests/public_api_doc.rs` on every `cargo test` run (`ZEN_API_DOC=check` verifies in CI's clippy job, `=off` skips elsewhere). The parent `heic` crate's baseline section is "default features + backend-rust" because the empty default feature set intentionally fails the no-backend `compile_error!` gate. `just api-doc` / `just api-doc-check` recipes added; `just fmt` regenerates.

### Added — `GainMapRender` modes in the zencodec adapter (2026-06-10)
- `HeicDecodeJob::with_gain_map_render` (zencodec 0.1.21): `BaseOnly`
  (default) attaches no gain-map extras; `Components` surfaces the decoded
  Apple HDR gain map both as the canonical
  `zencodec::decode::DecodedGainMap` (gray8 pixels + ISO 21496-1 params)
  and as the native `HdrGainMap`; `ReconstructHdr` applies natively (see
  the entry above). Unknown future modes error. The legacy
  `with_extract_gain_map` flag keeps attaching the native `HdrGainMap`
  only. Deps: zencodec 0.1.19 → 0.1.21, zenpixels 0.2.10 → 0.2.11. Tests
  `gain_map_render_*` in `tests/cov_zencodec.rs` against the committed
  `testdata/apple-hdr/hdr-sample.heic`.

### Added — orientation hint (`irot`/`imir`) honored by the zencodec adapter (2026-06-10)
- The zencodec adapter now honors `OrientationHint` (via `HeicDecodeJob::with_orientation` / `HeicDecoderConfig::with_orientation`), matching zenjpeg so the two codecs report orientation consistently. Previously `HeicDecodeJob` inherited the no-op default and **silently ignored** the hint, always baking the HEIF container orientation into the pixels and reporting display dims with `Orientation::Identity`.
  - **`Preserve` (the zencodec default)**: the decoder keeps the pixels in stored orientation; `ImageInfo` reports the stored (coded) dimensions plus the intrinsic `Orientation` composed from `irot`+`imir`. `display_width()`/`display_height()` recover the upright dims. This is the convention zenjpeg already used.
  - **`Correct`**: the decoder bakes the image upright (the previous behavior) and reports display dims with `Orientation::Identity`.
  - The clean-aperture crop (`clap`) is always applied regardless of the hint.
  - **heic-native API is unchanged**: `heic::DecoderConfig::new().decode(...)` and `ImageInfo::from_bytes` still bake orientation and report display dims by default. A new additive `DecodeRequest::with_apply_orientation(bool)` builder (default `true`) exposes the opt-out for native callers.
  - Adapter `probe`/`probe_full`/`output_info`/`decode` all report consistent dims+orientation for the active hint. Tests: `orientation_*` in `tests/cov_zencodec.rs`; `probe_full_returns_complete_info` updated for the Preserve convention.

### Security — 2026-05-31 deep safety review (untrusted-input hardening)
A 43-agent adversarially-verified review of all crates + native backends. Fixes for crafted-`.heic` panic/DoS/overflow/OOB reachable from the shipping `backend-rust` path and the native FFI:
- **Pure-Rust untrusted input**: reject out-of-range derived transform-block size (inter-CU OOB into the fixed `[i16;1024]` coeff buffer), HEVC tile-grid > 20×22, `scaling_list_dc_coef_minus8` outside `[-7,247]` (overflow), and long-term-RPS counts > DPB (overflow); these all previously panicked or wrote wrong pixels (fa04e6b). NAL length-prefix `checked_add` (32-bit wrap → slice panic) and crop `saturating_sub` (clap+irot crop underflow → panic/OOB) (36e4191, 712db1e). `stsc` sample-resolver iteration clamped to `num_chunks` + zero-sample rejection (a ~650-byte `msf1` file spun ~4.3e9 uncancellable iterations) and clap-crop clamp + iovl negative-offset clipping (63f805c). zencodec streaming grid decoder now enforces the default 16384²/256Mpx/1GiB ceiling when no `Limits` is passed + `checked_mul` strip size (uncapped alloc / 32-bit OOB) (ff839af).
- **Native FFI memory-safety**: VA-API `VAPictureParameterBufferHEVC` field order corrected to the libva ABI (`slice_parsing_fields` was 4 bytes early → driver read every later field wrong; pinned with compile-time `offset_of` asserts) + `unpack_planes` geometry validation against the mapped `VAImage` (OOB read) (9c32be9). D3D11VA bitstream-buffer bound check made width-safe (`as u32` truncation → >4 GiB OOB GPU write) (0e1eae9). MediaFoundation linear-unpack bounds check + IMFSample release-on-retry leak; native backends now reject non-4:2:0 sources (fall through to pure-Rust) instead of mislabeling a 4:2:0 buffer; VideoToolbox crop + plane null-check; MediaCodec NV12/NV21/planar disambiguation + crop bounds; D3D11VA per-slice slice-control + 0xFF ref-pic sentinel (3950d2f).
- **Fuzz-found panics on crafted slice headers / SPS** (nightly `fuzz_decode` + `fuzz_decode_limits`): entry-point byte-offset accumulation now saturates (`ctu.rs` — large `entry_point_offsets` overflowed the `u32` cumulative position); the slice-header `offset_minus1 + 1` saturates (`slice.rs` — `offset_len == 32` could read `u32::MAX`); and the SAO band/edge appliers clamp their region to the actual plane buffer (`sao.rs` — a malformed SPS could make `x_end`/`y_end`/`stride` exceed the plane, OOB-indexing `plane[y*stride+x]`). All three are no-ops for valid images (corpus + feature tests + `example.heic` unchanged) and pinned by regression seeds under `fuzz/regression/`.

### Changed — packaging (2026-06-01)
- Trim `tests/` (29 files, 512 KB) and `benches/` (2 files) from the published tarball; downstream consumers don't build the test suite. Removed dead `/fuzz/regression/**` entry from the include list (fuzz/ is a detached workspace; its files were never packaged anyway). Source, examples, README, CHANGELOG, and licenses are unchanged.

### Added — lossless 4:4:4 decode (2026-06-01)
- **Lossless HEVC (`cu_transquant_bypass`) now decodes** — 10-bit 4:4:4 intra-NxN,
  `matrix_coefficients=0` (GBR), bit-exact vs libheif. Five SE-trace-guided fixes:
  the 4:4:4 `cbf` carve-out at the 4×4 leaf, 4:4:4 NxN per-PB chroma modes, parsing
  the intra transform tree under bypass, the per-quadrant chroma **scan order**
  (Angular 10/26 → vertical/horizontal, the final CABAC desync), and direct
  bypass reconstruction (residual = coeff, + implicit RDPCM gated on the SPS flag).
  Supported by full VUI + `hrd_parameters` + `sps_range_extension` parsing and
  `matrix_coefficients=0` identity color (R=Cr, G=Y, B=Cb). No regression to the
  existing corpus / 4:4:4 (`nokia_444` MAE 1.4) decode.

### Added — per-feature test coverage + CI (2026-05-31)
- **`testdata/features/` — 25 small (<20 KB) per-feature HEIF fixtures** + `tests/cov_features.rs` (24 pixel-verified tests). Covers the `src/decode.rs` orchestration paths the synthetic/uncompressed corpora never reached: derived `grid` (2×2 + Nokia 3×2) / `iden` / `iovl`, `irot`/`imir`/`clap` transforms, auxiliary alpha, thumbnail, monochrome 4:0:0, 10-bit, 4:4:4 (Nokia MIAF003), nclx BT.709/BT.2020 signalling, EXIF/XMP, plus the overlay `version`-reject / canvas-`Limits` / 32-bit large-format / negative-offset `src_skip` branches and the `MAX_DERIVED_DEPTH` iden-chain rejection. Every transform/iden/iovl/4:4:4 golden was cross-checked pixel-for-pixel against libheif `heif-dec` 1.21.2. Reproducible via `scripts/gen_feature_fixtures.py`. This lifts `decode.rs` region coverage from 34.9 % to 51.3 %.
- **CI gating**: the 24 feature tests run on every OS (behavior step) and feed the coverage job; the recursive corpus gate also walks `testdata/features/` (all 6 OSes + i686 + overflow-checks). `heic-backend-mediacodec` is now linted (`clippy -D warnings`, `--target aarch64-linux-android`) — previously the only compile-only backend.
- **VA-API runtime coverage**: `HEIC_VAAPI_HW`-gated `vaapi_decodes_example_on_hardware` + `vaapi_vs_rust_corpus_diff` tests (mirroring the D3D11VA/VideoToolbox pattern), wired into `vaapi-runtime.yml`. Hosted CI keeps the compile-time `offset_of!` ABI gate + clippy; real-GPU decode runs on a self-hosted Linux runner (any vendor — Mesa `radeonsi` incl. RDNA2 iGPU, Intel `iHD`, NVIDIA). `docs/CI.md` updated: VA-API works on native Linux; only WSL + hosted runners (no `/dev/dri`) can't.

### Fixed — 2026-05-31 review (correctness)
- **10/12-bit limited-range YCbCr→RGB was ~4× too dark** — the `9576` Y-scale constant (8-bit fixed-point) was not rescaled as the shift grew with bit depth, clipping 10-bit limited-range white at ~25% brightness (every iPhone HDR / BT.2020 image through the 16-bit path). Now scales with bit depth; regression test covers 8/10/12-bit white→`0xFFFF` / black→0 (36e4191).
- **Monochrome (4:0:0) HEVC decoded ~95% garbage** — the 4:0:0 path read `cbf_cb`/`cbf_cr` and `intra_chroma_pred_mode` syntax that a monochrome bitstream doesn't contain (H.265 gates them on `ChromaArrayType != 0`); each phantom CABAC bin desynced the decode after a few CTBs. The Apple HDR gain map (a 768×432 monochrome image) came out ~95% UNINIT/white; now decodes 0/331776 UNINIT. 4:2:0/4:2:2/4:4:4 unaffected (53fe9234).
- **MediaCodec rejected legitimate decoder-cropped output** — the geometry check demanded the SPS coded height even when MediaCodec emitted the (shorter) cropped buffer, erroring on every HEIC with coded≠visible height (e.g. example.heic 856→854). Caught by the new on-device Android-emulator runtime gate (c600627).
- **Flat dequantize overflowed at high QP + high bit depth** — `scale * (1 << qp_per)` and `coef * combined_scale` overflowed i32 for 10/12/16-bit RExt content (panic under overflow-checks / fuzz, wrapped garbage in release). i64 fallback for the rare overflow-prone case; the perf-tuned i32 SIMD path is unchanged for 8-bit + normal-QP 10-bit (cb827626).

### Added — decode-completeness guard
- The pure-Rust HEVC decoder now **errors on an incomplete decode** instead of returning sentinel pixels: if any coded luma sample remains at the UNINIT marker after slice decode (a truncated/corrupt bitstream the CABAC EOF-tolerance would otherwise let "succeed"), it returns `InvalidBitstream` rather than leaking `u16::MAX` (white) into the output. Verified against the bundled corpus (53fe9234).

### Added — native HEVC backends + workspace
- **`heic-core` workspace member**: shared types (`HevcBackend` trait, `BackendError`, `HvccParams`, `DecodedFrame`) and platform-neutral helpers (NAL conversion, YCbCr→RGB SIMD) used by every backend. `no_std + alloc`, `#![forbid(unsafe_code)]`, minimal dep surface. Lets backend crates depend on the shared contract without pulling in the parent crate. Commits 958925e, edf1c0c.
- **`Backend` enum + allowlist API**: `Backend::{Rust, MediaFoundation, VideoToolbox, MediaCodec, Vaapi, D3d11va}`. `DecoderConfig::with_backend(Backend::MediaFoundation)` or `with_backends(&[Backend::VideoToolbox, Backend::Rust])` configures the ordered allowlist; the dispatcher walks it on every decode and falls through on `BackendError::Unavailable` / `BackendError::Decode`. Commits 8c9ce66, c0ac39c.
- **SPS metadata extraction**: `HvccParams` now carries the bitstream-coded dimensions (`coded_width`, `coded_height`), the conformance-window crop offsets (`crop_left/right/top/bottom`), and the SPS VUI color metadata (`full_range`, `matrix_coeffs`, `color_primaries`, `transfer_characteristics`). The parent crate parses these once from the first SPS NAL — emulation-prevention bytes stripped via `parse_single_nal` — and threads them through every backend. This fixes the example.heic chroma offset (max delta 255 → 0) and corrects every CICP-aware color decision on HDR / BT.2020 streams. Commits e2c9a99, 9d74221.

### Added — `heic-backend-mediafoundation` (Windows)
- Full Media Foundation Transform driver: `MFTEnumEx` → HEVC decoder MFT → `MF_MT_MPEG_SEQUENCE_HEADER` + AU-inline VPS/SPS/PPS for legacy AppX MFTs → `ProcessInput`/`END_OF_STREAM`/`DRAIN`/`ProcessOutput` dance with stream-change renegotiation → `IMF2DBuffer::Lock2D` with `GetContiguousLength`-aware aligned-height + negative-stride rebase → NV12/P010 unpack honoring SPS conformance window. Commits 1307031, f623336, 58f1ded, 9d74221.
- Runtime CI on `windows-11-arm` with HEVC Video Extensions side-loaded; 5/5 dispatch tests pass + a zensim-regress corpus diff vs the Rust backend (every fixture, including example.heic, hits 0 bad pixels). Commits 680fc0a, 4cb9c8e.

### Added — `heic-backend-videotoolbox` (Apple)
- Full VideoToolbox FFI: `CMVideoFormatDescriptionCreateFromHEVCParameterSets` → `VTDecompressionSessionCreate` (cached per-dimensions across decodes) → `CMSampleBuffer`-wrapped hvcC slice → `VTDecompressionSession::decode_frame` with synchronous output callback → `CVPixelBufferLockBaseAddress` + per-plane unpack of NV12 (8-bit) or P010 (10-bit, LSB-aligned, low-10-bit masked — opposite of Windows MF's MSB alignment). Targets macOS, iOS device + simulator, tvOS, visionOS. Commit 6caa9fb, 8764ea7, 626adf6, 04690a8.
- **Fixed CMBlockBuffer ownership: passed `kCFAllocatorNull` for the borrowed `&[u8]` bitstream memory.** The previous `blockAllocator: None` translated to `kCFAllocatorDefault`, so CM tried to `free()` the slice's data pointer on `CMBlockBuffer` release → SIGABRT "Non-aligned pointer 0x...3bd being freed" → entire VT runtime path was unusable. Captured via the new `vt-debug.yml` lldb workflow's full crash backtrace. After the fix, `videotoolbox_vs_rust_corpus_diff` decodes the full bundled corpus on both `macos-latest` (arm64) and `macos-15-intel` — synth files at `max_delta=[21,20,20]` (VT's BT.709 chroma upsampling differs from the rust backend's reference but stays within perceptual tolerance), example.heic at `max_delta=[2,2,1]` similarity 99.05, apple-hdr/hdr-sample at `max_delta=[29,25,34]` arm64 / `[21,21,20]` Intel.

### Added — `vt-debug.yml` workflow_dispatch debug runner
- New manual-trigger workflow that runs the VT test inside `lldb --batch -k` with full thread backtraces + register state + image list + `MallocStackLogging` for offending-pointer alloc/free stacks, then collects every macOS crash report from `~/Library/Logs/DiagnosticReports/` and uploads as a `vt-debug-<os>` artifact. Optional `interactive: true` input opens an `mxschmitt/action-tmate@v3` SSH session after the diagnostic steps so a maintainer can attach lldb / dtrace / Instruments manually. Used to root-cause the CMBlockBuffer ownership bug above; lives in tree as the standing tool for future VT FFI triage.

### Added — `heic-backend-mediacodec` (Android)
- Full NDK `AMediaCodec` FFI: `createDecoderByType("video/hevc")` → `AMediaFormat` with KEY_WIDTH/HEIGHT + KEY_CSD_0 (Annex-B VPS+SPS+PPS) → `configure` with null surface (ByteBuffer mode) → input queue + EOS → output dequeue loop handling `INFO_OUTPUT_FORMAT_CHANGED` / `INFO_TRY_AGAIN_LATER` → per-color-format unpack for `COLOR_FormatYUV420Planar` (I420), `COLOR_FormatYUV420SemiPlanar` + `Flexible` (NV12), and `COLOR_FormatYUVP010` (10-bit). RAII teardown via `Cached`'s Drop. Commit 68b11db.

### Added — `heic-backend-vaapi` (Linux)
- Full libva HEVC decode FFI (dlopen `libva.so.2` / `libva-drm.so.2`): probe → `vaCreateConfig`/`vaCreateContext`/`vaCreateSurfaces` → `VAPictureParameterBufferHEVC` + `VASliceParameterBufferHEVC` + IQ-matrix buffers → `vaBeginPicture`/`vaRenderPicture`/`vaEndPicture` → `vaDeriveImage`/`vaMapBuffer` NV12/P010 readback. Compile-only on hosted CI (no GPU on `ubuntu-latest`); runtime decode validated on a Linux+GPU host via `vaapi-runtime.yml`. Commits 7603de6, 970e656.

### Added — kitchen-sink cross-backend corpus survey
- New `extended_corpus_survey` test gated on `HEIC_EXTENDED_CORPUS=<dir>` walks an arbitrary corpus directory (e.g. block-storage iPhone HEIC dumps) and exercises every compiled-in backend against every `.heic` / `.heif` file. Reports per-backend success counts to stderr. The test verifies decode succeeds + dimensions match — it's a survey-style sanity gate, not a pixel-parity check. Validated on the RTX 5070 + Windows MF: 9/9 iPhone HDR files (12 MP standard photos up to 42 MP panoramas at 11102×3828) decode successfully across all three Windows backends (Rust, MediaFoundation, D3D11VA).

### Added — `heic-backend-d3d11va` real GPU decode (RTX 5070, partial)
- Full DXVA HEVC decode pipeline: `D3D11CreateDevice` → `CheckVideoDecoderFormat` → `GetVideoDecoderConfig` (picks `ConfigBitstreamRaw == 1` short-format per spec) → `CreateVideoDecoder` → cached `DecoderSession` per (coded_w, coded_h, bit_depth) → per-frame `DecoderBeginFrame` → `GetDecoderBuffer` / `ReleaseDecoderBuffer` / `SubmitDecoderBuffers` for PICTURE_PARAMETERS + BITSTREAM + SLICE_CONTROL → `DecoderEndFrame` → staging-texture `CopyResource` + `Map` → NV12 / P010 unpack to planar `u16` with SPS conformance-window crop applied at copy time. Commits 07338a6, 1dfe6d6, 4a6e030, 4c4348b, a4df66a.
- `DxvaPicParamsHevc` populator + `from_sps_pps()` constructor mirror chromium `media/gpu/windows/d3d11_h265_accelerator.cc::PicParamsFromSPS` + `PicParamsFromPPS`. Per-picture overrides (`CurrPic`, `CurrPicOrderCntVal`, `StatusReportFeedbackNumber`, IDR/IRAP/INTRA flags) layered in `Inner::decode`. Commit e22991a, 9a068d5, ed6b466, 7f5b925.
- Bit-exact synthetic-corpus decode verified on the RTX 5070: all 4 `testdata/synthetic/*` files round-trip with `max_delta=0` / `similarity=100.0000` vs the rust backend. Regression test `d3d11va_vs_rust_synthetic_corpus` (`HEIC_D3D11VA_HW=1` gated) locks this in.
- Diagnostic harness behind `HEIC_D3D11VA_DEBUG=1`: prints SPS+PPS flag combinations, NAL framing, and first-pixel samples per decode call. Used to triage the failing fixtures.
- `INVERSE_QUANTIZATION_MATRIX` buffer submission via the new `DxvaQmatrixHevc` struct + `default_qmatrix_hevc()` constructor: when `sps.scaling_list_enabled_flag` is set, the host MUST submit the iq_matrix buffer per DXVA spec section 4.2 (chromium `d3d11_h265_accelerator.cc:559` does the same). Without it NVIDIA drivers silently produce midgray output. Adding the buffer with HEVC default scaling lists (spec tables 7-3 / 7-4) unblocked the entire Main10 P010 path. Verified on RTX 5070 against 9 real-world iPhone HDR files (12-42 MP) — every one decodes via D3D11VA + matches the rust backend's dimensions.
- Custom scaling-list propagation through `ParsedSps::scaling_list` / `ParsedPps::pps_scaling_list` (new `heic_core::sps::HevcScalingListData` type) + `qmatrix_from_parsed()` populator. The parent crate's HEVC parser already reads `scaling_list_data()` into `ScalingListData`; `populate_parsed_sps` / `populate_parsed_pps` now propagate it, and `Inner::decode` prefers the encoder's actual lists over HEVC defaults per spec 7.4.3.3.1 preference order (PPS > SPS > defaults).
- VCL NAL filtering in `Inner::decode`: the `BITSTREAM` buffer now contains only VCL slice NAL units (types 0..=9 and 16..=21 per HEVC spec table 7-1) — SEI prefix / SEI suffix / VPS / SPS / PPS / AUD / FD / EOS / EOB NALs are excluded. Without the filter, when an hvcC slice payload starts with `[SEI prefix][IDR slice]` (as `example.heic`'s full-image item does), the driver's slice parser at `BSNALunitDataLocation = 0` ends up reading the SEI NAL as a slice header → silent midgray output.
- **Net effect: all 6 of 6 bundled corpus files now decode via D3D11VA on the RTX 5070 with `similarity ≥ 99.0` against the rust backend** — synth (4 files bit-exact), apple-hdr/hdr-sample (99.23, max_delta=1), libheif-examples/example (99.05, max_delta=2). The full corpus regression test `d3d11va_vs_rust_corpus_diff` (gated on `HEIC_D3D11VA_HW=1`) is the bit-exact gate; the `d3d11va_vs_rust_synthetic_corpus` subset stays available for environments without GPU access to apple-hdr / example.heic test fixtures.

### Added — test infrastructure
- `tests/common/compare_backends_via_zensim`: shared corpus-sweep harness that drives any pair of `Backend` variants through the testdata corpus and gates inter-decoder drift via `zensim_regress::testing::check_regression`. Replaces the hand-rolled diff loop in `mediafoundation_vs_rust_corpus_diff`; new backend test files reuse it. Commit 08057c7.
- `examples/mf_diff`: per-row max-channel-delta + bad-pixel-count diagnostic for the MF backend. Locally verified that the VUI + crop fix takes example.heic from 4.48 % bad pixels to 0. Commit fdcb379.

### CI
- Per-backend matrix jobs in `.github/workflows/ci.yml`: compile-only on the cross targets (aarch64-pc-windows-msvc, x86_64-pc-windows-msvc, macos-latest, macos-15-intel, ubuntu-latest, aarch64-linux-android) + runtime on `windows-11-arm` for MF. Existing fmt / clippy / msrv / coverage jobs updated for the workspace + backend-rust feature.

## [0.1.6] - 2026-05-19

### Packaging
- Drop `testdata/` from the published crate. The directory is still present in the source repo for developer testing; tests now skip with `SKIP` messages when files are absent, so `cargo test` on the packaged crate stays green. Compressed crate shrinks from 1.2 MiB to 313 KiB (74% reduction); file count drops from 168 to 73.

## [0.1.5] - 2026-05-18

### Added
- HEIF Amendment 1 / ISO 23008-12:2025 `tmap` derived image item support (#8, 707c07a). `decode_gain_map` now detects either the Apple aux-item URN (existing) or a `tmap` derived item with `dimg` references to a base SDR image and a grayscale gain map. The new `HdrGainMap::iso21496` field carries the raw ISO 21496-1 binary metadata (AVIF tmap variant) when the source is `tmap`; `HdrGainMap::origin` (new `GainMapOrigin` enum) names which mechanism the gain map was decoded from. Parse the binary metadata via `zencodec::gainmap::parse_iso21496_fmt(_, Iso21496Format::AvifTmap)`. Probing via `ImageInfo::from_bytes` now reports `has_gain_map = true` for both paths.
- wasm32 SIMD parity for YCbCr→RGB 4:2:0 color conversion (#3, f334fde). The wasm128 path was previously a delegation to scalar; it is now a native `v128` implementation processing 8 pixels per outer iteration with `u32x4_*` arithmetic mirroring the AArch64 NEON layout. Math matches the scalar reference bit-for-bit. Closes the only remaining gap from the SIMD-platform-parity audit.

### Fixed
- Image overlay (`iovl`) descriptor parsing now matches ISO/IEC 23008-12 (f40ee2a): 2-byte version+flags (not 4), always four u16 canvas fill entries (not a variable count derived from descriptor length). Fill values are interpreted as RGB and converted to YCbCr via the first tile's matrix/range before filling the canvas planes, matching libheif's RGB-space compositing. The Nokia `overlay_1000x680.heic` reference jumps from 13.1 dB PSNR to 74.6 dB.
- Convert WPP / tile entry point offsets from EBSP byte space to RBSP before seeking, so HEIC tiles whose slice data contains an emulation prevention byte (`0x000003`) inside a WPP substream no longer produce garbled rows past the first 0x03 byte (#12, 1a89179)
- Reject SPS with `pic_width_in_luma_samples` / `pic_height_in_luma_samples` outside `1..=16384` and conformance-window offsets that exceed picture dimensions, closing a panic / multi-GiB allocation reachable from the default no-limits decode path (security audit CR-1, CR-2, H-3, 13d8663)
- `cropped_width` / `cropped_height` now use `saturating_sub` and `set_crop` clamps oversized offsets, so out-of-range crops cannot wrap to ~`u32::MAX` and reach `Vec::with_capacity` (CR-1, 13d8663)
- Promote pixel-index calculations in `to_bgra` / `to_bgr` / `to_rgba` / `to_rgb` / `get_chroma` 4:4:4 / `get_y` and `decode_alpha_plane` to `usize` before multiplication, defeating u32 overflow on 32-bit targets (H-1, 13d8663)
- Lower derived-image (iden / grid / iovl) recursion depth from 8 to 3 and add a per-request `decode_item` invocation cap of 32 768 to bound CPU cost from crafted fan-out graphs (H-2, 13d8663)
- Cap `parse_moov` track count at 16 so per-track sample / chunk / stsc tables cannot multiply unbounded (H-4, 13d8663)
- Poll the cancellation token inside the `resolve_sample_offset` chunk loop so a 1M-chunk stsc run remains responsive (H-5, 13d8663)
- Apply a sane default `Limits` (16 384×16 384, 256 Mpx, 1 GiB) when the caller does not supply one, replacing the previous all-`None` sentinel that bypassed every dimension and memory check (CR-2, 13d8663)

### Packaging
- Ship `testdata/` and `fuzz/regression/` in the published crate; route developer-corpus tests through `HEIC_TEST_CORPUS_DIR` and skip gracefully when the corpus is absent so `cargo test` is green out of the box on the packaged crate (#7, edfe6d9)

### Tests
- Harden the `#12` WPP-EP regression to sample stable YUV plane locations via `decode_to_frame` rather than 16×16 RGB averages, and clean up clippy warnings (#14, 1a89179)

## [0.1.4] - 2026-04-20

### Documentation

### Dependencies
- Bump minimum `zenpixels` and `zenpixels-convert` to 0.2.10, picking up the TF-change planner fix, `AlphaPolicy::CompositeOnto` correctness on premultiplied sources, and first-class Gamma 2.2 transfer in the fast path (a2c614f)

## [0.1.3] - 2026-04-17

### Added
- Parse Apple HDR gain map metadata into `GainMapPresence::Available` (#10, ee61f66)

### Changed
- Set `ColorAuthority::Cicp` for HEIC nclx precedence (#6, 1b08243)
- Migrate `ThreadingPolicy` handling to the `is_parallel()` helper; prefer `Sequential`/`Parallel` over the deprecated `SingleThread`/`Unlimited` variants (a396f4b)

### Performance
- `memchr`-based NAL start-code scan in `parse_annexb` (#9, 8115b3e, ac428fb)

### Dependencies
- Bump `zencodec` to 0.1.19 (a396f4b)

### Tests
- Probe-vs-decode parity test (6f4934f)

## [0.1.2] - 2026-04-10

Multi-codec HEIF support, image sequences, wasm128 SIMD tier, fallible public API, and extensive fuzz-driven hardening. `0.2.0` was published and immediately yanked after `cargo semver-checks` confirmed no breaking changes versus `0.1.1`; the same code was re-released as `0.1.2` (43cdbb1).

### Added
- AV1 decode via `rav1d-safe` behind the `av1` feature flag (4704c6d, b89239a)
- Uncompressed HEIF (`unci`) decode via `zenflate` behind the `unci` feature (e02e282, 9cbae36)
- Multi-codec dispatch for AV1, `unci`, JPEG, and H.264 item types (0491b45, 5dbb954)
- Accept `mif3`, `mif2`, `avif`, and `avis` brands in the HEIF container parser (83b126a, 45480e5)
- HEIF image sequence (`msf1`/`moov`) parsing and decode support (6900505, eb96408)
- `wasm128` tier added to every SIMD dispatch point, including native `wasm128` implementations for IDST4, IDCT8, dequantize, and color convert (a418ef7, 10294af, d892563, 9259e22)
- `fuzz_color_transform` fuzz target plus HEVC raw fuzzer, HEIF dictionary, and AV1/`unci` fuzz targets (75f327b, e30be8f, 0de104a, 9f54a7b)
- CI fuzz workflow and `justfile` recipes (6881cab)
- Minimized fuzz regression seeds committed to `fuzz/regression/` (79229a6)
- Comprehensive tests for multi-codec HEIF support (fd1bee7, 78e27a8)
- Limits, cancellation, and truncation tests for hardened decode paths (5e0fc99, 53af478)
- Security section in README; intro updated for multi-codec and hardening (74b204d, f8991eb)

### Changed
- `DecodedFrame` public methods are now fallible and return `Result` (3603ee1, 5abda47)
- `zencodec` adapter is allocation-safe and no longer panics (6075148)
- Remaining hot-path allocations converted to `try_vec!` (6e7c3ba)
- Limits and stop-cancellation wired through AV1, `unci`, and alpha decode paths; pre-decode limit check for HEVC tiles (2572e5c, 9fd1c26, 19f8150, ddc8608)
- Fuzz review pass: surface errors instead of silent tolerance (56f14e6)
- Fuzz corpus is now gitignored; minimize artifacts land as corpus seeds (6a8258e)
- `fuzz/Cargo.lock` committed for reproducible fuzz builds (31462ba)
- Gitignore tooling noise and exclude it from published packages (e8e7c0e)

### Dependencies
- Bump `fast-ssim2` to 0.8.0 (094d6f0)
- Bump `zencodec` to 0.1.13 (a9c440c)
- Bump `archmage` and `magetypes` to 0.9.16 (fba9934)

### Fixed
- Guard against arithmetic overflow in HEVC parsing and formatting (ffb4d12, e18841f)
- Validate `minus_one` fields at parse time, error on out-of-bounds tile coordinates (342cba0)
- `num_ref_idx` out-of-bounds in pred weight table (a44096f)
- Scaling list coefficient delta overflow (14df7c7)
- `u8` overflow in `minus_one + 1` patterns (b9c7e23)
- `iinf` `entry_count` read without bounds check (fc6208a)
- `iloc` `item_count` read without bounds check (5bcbfa8)
- Remaining reference-picture POC arithmetic overflows (1473188)
- `delta_poc_minus1 + 1` overflow in reference-picture parsing (a7f0a84)
- Harden SPS parsing and intra prediction bounds (5a804ea)
- Clamp SPS `bit_depth`/`poc_bits` and fix overflow sites (583863c)
- `stsc` zero `first_chunk` underflow in `resolve_sample_offset` (619d531)
- Integer overflows in reference-picture and residual parsing (e5dbe28)
- Dequantize `i32` overflow and multi-extent size cap (ec2452b)
- `cargo fmt` correction in `codec.rs` (e9e3cf6)

### Performance
- Zero-copy `u16` → `Rgb`/`Rgba` conversion via `bytemuck::try_cast_vec` (1cdef81)

## [0.1.1] - 2026-04-01

Security audit follow-up, switchable fallible allocation, libheif comparison tooling, and CI cleanup.

### Added
- `heif-ref` Docker reference tool for comparison testing (afd3765, 101fa21)
- libheif comparison test suite via Docker (5573ae7, 0b16c28)
- In-repo test data and parser tests (892bf96, 6178db8)

### Changed
- `try_vec!` macro for switchable fallible/infallible allocation (8fa2dac)
- Normalized `Cargo.toml` formatting (aa54aa2)
- `cargo fmt` pass (5893bf2, e1d04c3)

### Dependencies
- Bump `zenpixels`/`zenpixels-convert` to 0.2.2 (7770f09)
- Update `zencodec` to 0.1.11 (6ec1c6d)

### Fixed
- Security audit: panic removal, fallible allocation, SAO corruption, bounds checks (b851bbd)
- `heif_ref` API compatibility for libheif 1.18+ auxiliary type free (155a2fe, 3c61e16)
- Restrict clippy and coverage CI to `--lib` to skip debug test files and `heic-wasm-rs` (cc694f2, a8406fb, 9c6080b)
- Clean up CI to remove `sed` patching of path dependencies (363acec)
- Gate 64-bit overflow tests with `cfg(target_pointer_width)` (789ec1b)
- Remove commented `zennode` dep (9a0335d)

## [0.1.0] - 2026-03-29

Initial release of the `heic` crate (renamed from `heic-decoder`). Pure-Rust HEIC/HEIF decoder with SIMD, `no_std + alloc` compatible, integrated with the `zencodec` trait family.

### Added
- Crate renamed from `heic-decoder` to `heic` (df09791)
- `zennode` decode node for the HEIC decoder (f0757b9)
- Extract `cLLi`/`mDCv` HDR metadata from the HEIF container (29383a4)
- Feature permutation CI coverage (763a2ae)
- Standard `.gitignore` exclusions (adcfc0e)

### Changed
- Adapt to `zencodec` `Orientation` unification (6735543)
- Adapt to consuming `DecoderConfig::job(self)` signature (f0757b9, bf0e79e, 9bc2155)
- Archive `zennode_defs.md` as markdown; disable `zennode` (5d9812c, 7e4c62b)
- Standardize dual-license (AGPL-3.0 / Commercial) (328db94)
- Honor `DecodePolicy`, add HDR metadata extraction (905cb8d)
- Make gain map and depth map decode opt-in (ff418ba)
- `zencodec` trait compliance audit fixes (7ef1846)

### Dependencies
- Require `zenpixels` 0.2.1 (gamut matrix, serde, ICC profiles, bug fixes) (ec137bd)
- Bump `archmage` to 0.9.14 (6a768ab)
- Update `zencodec` through 0.1.2 → 0.1.3 → 0.1.4 → 0.1.5 → 0.1.8 (a14f458, 2d4a275, f28195e, c9e1faf, 90f6a03)

### Fixed
- Prepare `heic` crate for publish (8e55c65)
- Declare `threads_supported_range` conditional on the `parallel` feature (14dc61d)
- Add GAT lifetime to `DecoderConfig::Job` type alias and `job` method (423b7b0)
- Stale README, CLAUDE, and CABAC-DEBUG-HANDOFF docs (6c1c07d, 1a378b7, a1f5e7a)
- Rustdoc footnote resolution (d6a10f6)

### Performance
- Reuse MC scratch buffer instead of per-block allocation (856a13c)
