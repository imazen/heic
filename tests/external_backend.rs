#![cfg(all(feature = "backend-external", feature = "backend-rust"))]

use heic::heif::HevcDecoderConfig;
use heic::hevc::DecodedFrame;
use heic::{
    Backend, BackendError, DecoderConfig, ExternalHevcBackend, HvccParams, PixelLayout, Stop,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

const EXAMPLE: &[u8] = include_bytes!("../testdata/libheif-examples/example.heic");
const GRID: &[u8] = include_bytes!("../testdata/features/grid.heic");

#[derive(Debug, Default)]
struct Calls {
    probes: AtomicUsize,
    decodes: AtomicUsize,
}

#[derive(Debug)]
struct BackendFixture {
    supports_grid: bool,
    invalid_frame: bool,
    calls: Arc<Calls>,
}

impl ExternalHevcBackend for BackendFixture {
    fn supports_config(
        &self,
        _config: &HevcDecoderConfig,
        params: &HvccParams<'_>,
        _stop: &dyn Stop,
    ) -> Result<bool, BackendError> {
        self.calls.probes.fetch_add(1, Relaxed);
        assert!(params.width > 0 && params.height > 0);
        assert!(!params.nal_units.is_empty());
        Ok(self.supports_grid)
    }

    fn decode_hevc(
        &self,
        config: &HevcDecoderConfig,
        _params: &HvccParams<'_>,
        data: &[u8],
        stop: &dyn Stop,
    ) -> Result<DecodedFrame, BackendError> {
        self.calls.decodes.fetch_add(1, Relaxed);
        let mut frame = heic::hevc::decode_with_config_stop(config, data, stop)
            .map_err(|error| BackendError::Decode(error.to_string()))?;
        if self.invalid_frame {
            frame.y_plane.pop();
        }
        Ok(frame)
    }
}

fn with_host(supports_grid: bool, invalid_frame: bool) -> (DecoderConfig, Arc<Calls>) {
    let calls = Arc::new(Calls::default());
    let config = DecoderConfig::new()
        .with_backend(Backend::Rust)
        .with_external_backend(BackendFixture {
            supports_grid,
            invalid_frame,
            calls: Arc::clone(&calls),
        });
    (config, calls)
}

#[test]
fn external_backend_decodes_through_the_normal_request() {
    let (config, calls) = with_host(true, false);
    let expected = DecoderConfig::new()
        .with_backend(Backend::Rust)
        .decode(EXAMPLE, PixelLayout::Rgba8)
        .unwrap();
    let delegated = config
        .clone()
        .with_backend(Backend::External)
        .decode(EXAMPLE, PixelLayout::Rgba8)
        .unwrap();
    assert_eq!(
        (delegated.width, delegated.height),
        (expected.width, expected.height)
    );
    assert_eq!(delegated.data, expected.data);
    assert!(calls.decodes.load(Relaxed) > 0);

    let before = calls.decodes.load(Relaxed);
    let output = config
        .with_backends(&[Backend::Rust, Backend::External])
        .decode(EXAMPLE, PixelLayout::Rgba8)
        .unwrap();
    assert_eq!(output.data, expected.data);
    assert_eq!(calls.decodes.load(Relaxed), before);
}

#[test]
fn unsupported_grid_falls_back_before_any_tile_is_submitted() {
    let container = heic::heif::parse(GRID, &heic::Unstoppable).unwrap();
    assert_eq!(
        container.primary_item().unwrap().item_type,
        heic::heif::ItemType::Grid
    );

    let (config, calls) = with_host(false, false);
    let expected = DecoderConfig::new()
        .with_backend(Backend::Rust)
        .decode(GRID, PixelLayout::Rgba8)
        .unwrap();
    let output = config.decode(GRID, PixelLayout::Rgba8).unwrap();
    assert_eq!(output.data, expected.data);
    assert_eq!(calls.probes.load(Relaxed), 1);
    assert_eq!(calls.decodes.load(Relaxed), 0);

    let mut buffer = vec![0u8; expected.data.len()];
    let dimensions = config
        .decode_request(GRID)
        .with_output_layout(PixelLayout::Rgba8)
        .decode_into(&mut buffer)
        .unwrap();
    assert_eq!(dimensions, (expected.width, expected.height));
    assert_eq!(buffer, expected.data);
    assert_eq!(calls.probes.load(Relaxed), 2);
    assert_eq!(calls.decodes.load(Relaxed), 0);
}

#[test]
fn malformed_external_frame_is_rejected_and_can_fall_back() {
    let (config, calls) = with_host(true, true);
    let expected = DecoderConfig::new()
        .with_backend(Backend::Rust)
        .decode(EXAMPLE, PixelLayout::Rgba8)
        .unwrap();
    let output = config.decode(EXAMPLE, PixelLayout::Rgba8).unwrap();
    assert_eq!(output.data, expected.data);
    assert!(calls.decodes.load(Relaxed) > 0);

    let error = config
        .with_backend(Backend::External)
        .decode(EXAMPLE, PixelLayout::Rgba8)
        .unwrap_err();
    assert!(error.to_string().contains("external HEVC frame"));
}

#[derive(Debug)]
struct CancelledProbe;

impl ExternalHevcBackend for CancelledProbe {
    fn supports_config(
        &self,
        _config: &HevcDecoderConfig,
        _params: &HvccParams<'_>,
        _stop: &dyn Stop,
    ) -> Result<bool, BackendError> {
        Err(BackendError::Cancelled)
    }

    fn decode_hevc(
        &self,
        _config: &HevcDecoderConfig,
        _params: &HvccParams<'_>,
        _data: &[u8],
        _stop: &dyn Stop,
    ) -> Result<DecodedFrame, BackendError> {
        panic!("a cancelled capability check must stop the request");
    }
}

#[test]
fn cancelling_grid_capability_check_stops_the_request() {
    let error = DecoderConfig::new()
        .with_backend(Backend::Rust)
        .with_external_backend(CancelledProbe)
        .decode(GRID, PixelLayout::Rgba8)
        .unwrap_err();
    assert!(error.to_string().to_ascii_lowercase().contains("cancel"));
}

#[test]
fn decoder_configuration_remains_unwind_safe() {
    fn accepts_unwind_safe<T: std::panic::RefUnwindSafe + std::panic::UnwindSafe>() {}
    accepts_unwind_safe::<DecoderConfig>();
}
