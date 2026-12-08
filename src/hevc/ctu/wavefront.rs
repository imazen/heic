//! Reconstruction of an intra picture from independently addressed WPP rows.
//!
//! A row reads the reconstructed boundary after the preceding row advances one
//! CTU ahead. Loop filters run on the assembled picture after reconstruction.

use core::mem::size_of;
use core::ops::Range;
use core::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};
#[cfg(not(heic_wasi_threads))]
use std::thread;

use super::super::sao::SaoInfo;
use super::{ContextModel, DecodedFrame, HevcError, Pps, Result, SliceHeader, Sps, at, context};
use super::{SaoMap, SliceContext, ebsp_offset_to_rbsp};

#[cfg(heic_wasi_threads)]
mod wasi;

const WORKER_STACK_BYTES: usize = 1024 * 1024;
const MAX_WORKERS: usize = 16;

// The handoff only needs the bottom samples, neighbor syntax and SAO parameters
// of each CTU. The CABAC state from the second CTU is sent once per row.
struct North {
    luma: [u16; 64],
    chroma: [[u16; 32]; 2],
    depths: [u8; 8],
    modes: [u8; 16],
    chroma_modes: [u8; 16],
    sao: SaoInfo,
}

struct CabacSync {
    models: [ContextModel; context::NUM_CONTEXTS],
    rice: [u8; 4],
}

struct BorderState {
    packets: Vec<North>,
    sync: Option<CabacSync>,
    closed: bool,
    row: Option<usize>,
}

struct Border {
    state: Mutex<BorderState>,
    ready: Condvar,
}

impl Border {
    fn new(columns: usize) -> Result<Self> {
        let mut packets = Vec::new();
        packets
            .try_reserve_exact(columns)
            .map_err(|_| at!(HevcError::AllocationFailed))?;
        Ok(Self {
            state: Mutex::new(BorderState {
                packets,
                sync: None,
                closed: false,
                row: None,
            }),
            ready: Condvar::new(),
        })
    }

    fn publish(&self, packet: North, sync: Option<CabacSync>) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.packets.push(packet);
        if sync.is_some() {
            state.sync = sync;
        }
        drop(state);
        self.ready.notify_one();
    }

    fn begin_row(&self, row: usize) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.row = Some(row);
        state.packets.clear();
        state.sync = None;
    }

    fn wait_through(&self, row: usize, columns: Range<usize>, strip: &mut Strip<'_>) -> Result<()> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let state = self
            .ready
            .wait_while(state, |state| {
                (state.packets.len() < columns.end || state.row != Some(row)) && !state.closed
            })
            .unwrap_or_else(PoisonError::into_inner);
        if state.closed {
            return Err(at!(HevcError::InvalidBitstream(
                "wavefront reconstruction stopped"
            )));
        }
        let packets = state.packets.get(columns.clone()).ok_or_else(|| {
            at!(HevcError::InvalidBitstream(
                "incomplete wavefront dependency"
            ))
        })?;
        for (col, packet) in columns.clone().zip(packets) {
            strip.import(col, packet);
        }
        if columns.start == 0 {
            let sync = state
                .sync
                .as_ref()
                .ok_or_else(|| at!(HevcError::InvalidBitstream("missing wavefront CABAC state")))?;
            strip.context.ctx = sync.models;
            strip.context.stat_coeff = sync.rice;
        }
        Ok(())
    }

    fn close(&self) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed = true;
        self.ready.notify_all();
    }
}

struct Pipeline {
    borders: Vec<Border>,
    stopped: AtomicBool,
    failure: Mutex<Option<whereat::At<HevcError>>>,
}

impl Pipeline {
    fn new(rows: usize, columns: usize, workers: usize) -> Result<Self> {
        let count = (rows - 1).min(workers + 1);
        let mut borders = Vec::new();
        borders
            .try_reserve_exact(count)
            .map_err(|_| at!(HevcError::AllocationFailed))?;
        for _ in 0..count {
            borders.push(Border::new(columns)?);
        }
        Ok(Self {
            borders,
            stopped: AtomicBool::new(false),
            failure: Mutex::new(None),
        })
    }

    fn finish(self, sao: SaoMap) -> Result<Option<SaoMap>> {
        let failure = self
            .failure
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        failure.map_or(Ok(Some(sao)), Err)
    }

    fn border(&self, row: usize) -> &Border {
        &self.borders[row % self.borders.len()]
    }

    fn stop(&self) {
        if !self.stopped.swap(true, Ordering::Relaxed) {
            for border in &self.borders {
                border.close();
            }
        }
    }

    fn record_failure(&self, error: whereat::At<HevcError>) {
        let mut failure = self.failure.lock().unwrap_or_else(PoisonError::into_inner);
        if failure.is_none() || matches!(error.error(), HevcError::Cancelled(_)) {
            *failure = Some(error);
        }
    }
}

// Any lane that exits before finishing its rows must wake all consumers,
// including consumers waiting for a future row in a reused border slot.
struct Lane<'a>(Option<&'a Pipeline>);

impl Drop for Lane<'_> {
    fn drop(&mut self) {
        if let Some(pipeline) = self.0 {
            pipeline.stop();
        }
    }
}

struct Geometry {
    columns: usize,
    rows: usize,
    side: usize,
    cb_side: usize,
    pu_side: usize,
    width: u32,
    height: u32,
    bit_depth: u8,
}

struct Strip<'a> {
    geometry: &'a Geometry,
    context: SliceContext<'a>,
    pixels: DecodedFrame,
    local_row: usize,
}

impl Geometry {
    fn new(sps: &Sps) -> Self {
        let side = sps.ctb_size() as usize;
        let min_cb = 1usize << sps.log2_min_cb_size();
        Self {
            columns: sps.pic_width_in_ctbs() as usize,
            rows: sps.pic_height_in_ctbs() as usize,
            side,
            cb_side: side / min_cb,
            pu_side: side / (min_cb / 2),
            width: sps.pic_width_in_luma_samples,
            height: sps.pic_height_in_luma_samples,
            bit_depth: sps.bit_depth_y(),
        }
    }

    fn worker_limits(&self, sps: &Sps, requested: usize, memory: Option<u64>) -> (usize, usize) {
        let pool_limit = requested.min(MAX_WORKERS);
        let workers = pool_limit.min(self.rows);
        let Some(bytes) = memory else {
            return (workers, pool_limit);
        };
        let main = crate::DecoderConfig::estimate_memory(
            self.width,
            self.height,
            crate::PixelLayout::Rgba8,
        );
        let strip_height = self.height.min(2 * self.side as u32);
        let strip = crate::DecoderConfig::estimate_memory(
            self.width,
            strip_height,
            crate::PixelLayout::Rgba8,
        );
        let map_cells = |side: u32| {
            u64::from(self.width.div_ceil(side)) * u64::from(strip_height.div_ceil(side))
        };
        let min_cb = 1 << sps.log2_min_cb_size();
        let maps = map_cells(min_cb)
            + 2 * map_cells(min_cb / 2)
            + map_cells(1 << sps.log2_min_tb_size())
            + (2 * self.columns * size_of::<SaoInfo>()) as u64;
        let border = (size_of::<Border>() + self.columns * size_of::<North>()) as u64;
        // Allow one border per worker plus one spare. Reserve 16 KiB per row
        // for scaling matrices and collection overhead. A native caller
        // reconstructs one row itself. The WASI pool supplies all row workers.
        let base = main
            + border
            + (self.rows * self.columns * size_of::<SaoInfo>()) as u64
            + ((self.rows + 1) * size_of::<usize>()) as u64;
        let row = strip + maps + border + 16 * 1024;
        let stack = WORKER_STACK_BYTES as u64;
        let caller_workers = u64::from(!cfg!(heic_wasi_threads));
        let workers = (1..=workers)
            .rev()
            .find(|&count| {
                base + row * count as u64 + stack * (count as u64 - caller_workers) <= bytes
            })
            .unwrap_or(0);
        // Only active lanes allocate row scratch, but every retained worker
        // still owns its stack.
        let stack_budget = bytes.saturating_sub(base + row * workers as u64);
        let pool_limit = (stack_budget / stack).min(pool_limit as u64) as usize;
        (workers, pool_limit)
    }
}

fn pack<T: Copy + Default, const N: usize>(samples: &[T]) -> [T; N] {
    let mut packed = [T::default(); N];
    packed[..samples.len()].copy_from_slice(samples);
    packed
}

// Skip the partial CTU padding at the right edge. The transmitted north edge
// is always from a full-height CTU row.
fn bottom_span(stride: usize, end_y: usize, col: usize, side: usize) -> Range<usize> {
    let start = (end_y - 1) * stride;
    start + (col * side).min(stride)..start + ((col + 1) * side).min(stride)
}

impl Strip<'_> {
    fn spans(&self, col: usize, end_row: usize) -> [Range<usize>; 4] {
        let geometry = self.geometry;
        [
            bottom_span(
                self.pixels.y_stride(),
                end_row * geometry.side,
                col,
                geometry.side,
            ),
            bottom_span(
                self.pixels.c_stride(),
                end_row * geometry.side / 2,
                col,
                geometry.side / 2,
            ),
            bottom_span(
                self.context.ct_depth_map_stride as usize,
                end_row * geometry.cb_side,
                col,
                geometry.cb_side,
            ),
            bottom_span(
                self.context.intra_mode_map_stride as usize,
                end_row * geometry.pu_side,
                col,
                geometry.pu_side,
            ),
        ]
    }

    fn import(&mut self, col: usize, packet: &North) {
        let [y, c, cb, pu] = self.spans(col, self.local_row);
        let context = &mut self.context;
        self.pixels.y_plane[y.clone()].copy_from_slice(&packet.luma[..y.len()]);
        self.pixels.cb_plane[c.clone()].copy_from_slice(&packet.chroma[0][..c.len()]);
        self.pixels.cr_plane[c.clone()].copy_from_slice(&packet.chroma[1][..c.len()]);
        context.ct_depth_map[cb.clone()].copy_from_slice(&packet.depths[..cb.len()]);
        context.intra_mode_map[pu.clone()].copy_from_slice(&packet.modes[..pu.len()]);
        context.intra_chroma_mode_map[pu.clone()].copy_from_slice(&packet.chroma_modes[..pu.len()]);
        context.sao_map.data[(self.local_row - 1) * self.geometry.columns + col] = packet.sao;
    }

    fn export(&self, col: usize) -> North {
        let [y, c, cb, pu] = self.spans(col, self.local_row + 1);
        let context = &self.context;
        North {
            luma: pack(&self.pixels.y_plane[y]),
            chroma: [
                pack(&self.pixels.cb_plane[c.clone()]),
                pack(&self.pixels.cr_plane[c]),
            ],
            depths: pack(&context.ct_depth_map[cb]),
            modes: pack(&context.intra_mode_map[pu.clone()]),
            chroma_modes: pack(&context.intra_chroma_mode_map[pu]),
            sao: context.sao_map.data[self.local_row * self.geometry.columns + col],
        }
    }

    fn assemble(&self, row: usize, frame: &mut DecodedFrame, sao: &mut SaoMap) {
        fn copy<T: Copy>(dst: &mut [T], src: &[T], stride: usize, row: usize, local: usize) {
            let start = row * stride;
            let end = ((row + 1) * stride).min(dst.len());
            let local_start = local * stride;
            dst[start..end].copy_from_slice(&src[local_start..local_start + end - start]);
        }

        let side = self.geometry.side;
        let luma = frame.y_stride() * side;
        let chroma = frame.c_stride() * side / 2;
        let blocks = frame.deblock_stride as usize * side / 4;
        let local = self.local_row;
        copy(&mut frame.y_plane, &self.pixels.y_plane, luma, row, local);
        copy(
            &mut frame.cb_plane,
            &self.pixels.cb_plane,
            chroma,
            row,
            local,
        );
        copy(
            &mut frame.cr_plane,
            &self.pixels.cr_plane,
            chroma,
            row,
            local,
        );
        copy(
            &mut frame.deblock_flags,
            &self.pixels.deblock_flags,
            blocks,
            row,
            local,
        );
        copy(&mut frame.qp_map, &self.pixels.qp_map, blocks, row, local);
        copy(
            &mut sao.data,
            &self.context.sao_map.data,
            self.geometry.columns,
            row,
            local,
        );
    }
}

struct Picture<'a> {
    sps: &'a Sps,
    pps: &'a Pps,
    header: &'a SliceHeader,
    slice: &'a [u8],
    offsets: Vec<usize>,
    geometry: Geometry,
    stop: &'a dyn enough::Stop,
}

impl Picture<'_> {
    fn reconstruct_row(
        &self,
        row: usize,
        north: Option<&Border>,
        outgoing: Option<&Border>,
        stopped: &AtomicBool,
    ) -> Result<Strip<'_>> {
        let geometry = &self.geometry;
        let local_row = usize::from(row != 0);
        let height = (geometry.height as usize - row * geometry.side).min(geometry.side);
        let local_height = (height + local_row * geometry.side) as u32;
        let data = &self.slice[self.offsets[row]..self.offsets[row + 1]];
        let mut strip = Strip {
            geometry,
            // Still-image WPP rows are intra-only. The assembled picture
            // supplies deblocking flags and QPs without inter-picture maps.
            context: SliceContext::with_height(
                self.sps,
                self.pps,
                self.header,
                data,
                local_height,
                false,
            )?,
            pixels: DecodedFrame::with_params(geometry.width, local_height, geometry.bit_depth, 1)
                .map_err(|error| at!(HevcError::from(error)))?,
            local_row,
        };
        strip.context.ctb_y = local_row as u32;
        let mut imported = 0;
        for col in 0..geometry.columns {
            self.stop
                .check()
                .map_err(|reason| at!(HevcError::Cancelled(reason)))?;
            if stopped.load(Ordering::Relaxed) {
                return Err(at!(HevcError::InvalidBitstream(
                    "wavefront reconstruction stopped"
                )));
            }
            // For the rightmost CTU the dependency is the last CTU above.
            let needed = (col + 2).min(geometry.columns);
            if let Some(north) = north
                && imported < needed
            {
                north.wait_through(row - 1, imported..needed, &mut strip)?;
                imported = needed;
            }

            strip.context.ctb_x = col as u32;
            strip.context.decode_ctu(
                (col * geometry.side) as u32,
                (local_row * geometry.side) as u32,
                &mut strip.pixels,
            )?;
            if let Some(border) = outgoing {
                let sync = if col == 1 {
                    Some(CabacSync {
                        models: strip.context.ctx,
                        rice: strip.context.stat_coeff,
                    })
                } else {
                    None
                };
                border.publish(strip.export(col), sync);
            }
            let last = row + 1 == geometry.rows && col + 1 == geometry.columns;
            if (strip.context.cabac.decode_terminate()? != 0) != last {
                return Err(at!(HevcError::InvalidBitstream(
                    "invalid wavefront slice end"
                )));
            }
        }
        if row + 1 < geometry.rows {
            // Consume end_of_subset_one_bit as in ordered WPP reconstruction.
            let _ = strip.context.cabac.decode_terminate()?;
        }
        Ok(strip)
    }

    fn run_lane(
        &self,
        index: usize,
        workers: usize,
        pipeline: &Pipeline,
        output: &Mutex<(&mut DecodedFrame, &mut SaoMap)>,
    ) {
        // With workers + 1 slots, the prior consumer of a reused slot
        // belonged to this same lane and has already finished.
        let mut lane = Lane(Some(pipeline));
        for row in (index..self.geometry.rows).step_by(workers) {
            if pipeline.stopped.load(Ordering::Relaxed) {
                return;
            }
            let north = row.checked_sub(1).map(|above| pipeline.border(above));
            let outgoing = (row + 1 < self.geometry.rows).then(|| pipeline.border(row));
            if let Some(border) = outgoing {
                border.begin_row(row);
            }
            let strip = match self.reconstruct_row(row, north, outgoing, &pipeline.stopped) {
                Ok(strip) => strip,
                Err(error) => {
                    pipeline.record_failure(error);
                    return;
                }
            };
            let mut output = output.lock().unwrap_or_else(PoisonError::into_inner);
            let (frame, sao) = &mut *output;
            strip.assemble(row, frame, sao);
        }
        lane.0 = None;
    }

    #[cfg(not(heic_wasi_threads))]
    fn reconstruct(&self, workers: usize, frame: &mut DecodedFrame) -> Result<Option<SaoMap>> {
        let rows = self.geometry.rows;
        let columns = self.geometry.columns;
        let mut sao = SaoMap::new(columns as u32, rows as u32)?;
        let pipeline = Pipeline::new(rows, columns, workers)?;
        let output = Mutex::new((frame, &mut sao));
        thread::scope(|scope| {
            for index in 1..workers {
                let pipeline = &pipeline;
                let output = &output;
                if thread::Builder::new()
                    .stack_size(WORKER_STACK_BYTES)
                    .spawn_scoped(scope, move || {
                        self.run_lane(index, workers, pipeline, output)
                    })
                    .is_err()
                {
                    pipeline.record_failure(at!(HevcError::AllocationFailed));
                    pipeline.stop();
                    return;
                }
            }
            self.run_lane(0, workers, &pipeline, &output);
        });
        pipeline.finish(sao)
    }
}

pub(in crate::hevc) struct Request<'a> {
    pub(in crate::hevc) sps: &'a Sps,
    pub(in crate::hevc) pps: &'a Pps,
    pub(in crate::hevc) header: &'a SliceHeader,
    pub(in crate::hevc) slice: &'a [u8],
    pub(in crate::hevc) ep_positions: &'a [u32],
    pub(in crate::hevc) stop: &'a dyn enough::Stop,
}

impl<'a> Request<'a> {
    pub(in crate::hevc) fn try_reconstruct(
        self,
        workers: usize,
        memory: Option<u64>,
        frame: &mut DecodedFrame,
    ) -> Result<Option<SaoMap>> {
        if !self.pps.entropy_coding_sync_enabled_flag
            || self.pps.tiles_enabled_flag
            || self.header.slice_segment_address != 0
            || !self.header.slice_type.is_intra()
            || frame.chroma_format != 1
            || self.sps.ctb_size() > 64
            || self.sps.log2_min_cb_size() < 3
        {
            return Ok(None);
        }
        let geometry = Geometry::new(self.sps);
        // The two-CTU dependency limits concurrency in narrow pictures.
        // Small coded payloads also cost less than starting row workers.
        if geometry.columns < 8
            || self.slice.len() < 4096
            || self.header.entry_point_offsets.len() + 1 != geometry.rows
        {
            return Ok(None);
        }
        let (workers, pool_limit) = geometry.worker_limits(self.sps, workers, memory);
        if workers < 2 {
            return Ok(None);
        }
        #[cfg(not(heic_wasi_threads))]
        let _ = pool_limit;
        match self.picture(geometry)? {
            Some(picture) => picture.reconstruct(
                workers,
                #[cfg(heic_wasi_threads)]
                pool_limit,
                frame,
            ),
            None => Ok(None),
        }
    }

    fn picture(self, geometry: Geometry) -> Result<Option<Picture<'a>>> {
        let mut offsets = Vec::new();
        offsets
            .try_reserve_exact(geometry.rows + 1)
            .map_err(|_| at!(HevcError::AllocationFailed))?;
        offsets.push(0);
        let mut ebsp = 0u32;
        for &delta in &self.header.entry_point_offsets {
            let Some(end) = ebsp.checked_add(delta) else {
                return Ok(None);
            };
            ebsp = end;
            offsets.push(ebsp_offset_to_rbsp(self.ep_positions, ebsp) as usize);
        }
        offsets.push(self.slice.len());
        if !offsets
            .windows(2)
            .all(|pair| pair[1] <= self.slice.len() && pair[1].saturating_sub(pair[0]) >= 2)
        {
            return Ok(None);
        }

        Ok(Some(Picture {
            sps: self.sps,
            pps: self.pps,
            header: self.header,
            slice: self.slice,
            offsets,
            geometry,
            stop: self.stop,
        }))
    }
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::thread::{self, ThreadId};

    use crate::{Backend, DecoderConfig, HeicError, Limits, PixelLayout, Stop, StopReason};

    const EXAMPLE: &[u8] = include_bytes!("../../../testdata/libheif-examples/example.heic");

    #[cfg(heic_wasi_threads)]
    static POOL_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct ObserveWorkers {
        checks: AtomicUsize,
        caller: ThreadId,
        cancel_after: Option<usize>,
    }

    impl ObserveWorkers {
        fn new(cancel_after: Option<usize>) -> Self {
            Self {
                checks: AtomicUsize::new(0),
                caller: thread::current().id(),
                cancel_after,
            }
        }
    }

    impl Stop for ObserveWorkers {
        fn check(&self) -> core::result::Result<(), StopReason> {
            if thread::current().id() != self.caller {
                let count = self.checks.fetch_add(1, Ordering::Relaxed);
                if self.cancel_after == Some(count) {
                    return Err(StopReason::TimedOut);
                }
            }
            Ok(())
        }
    }

    #[test]
    fn wavefront_request_preserves_pixels_and_respects_memory() {
        #[cfg(heic_wasi_threads)]
        let _exclusive = POOL_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let config = DecoderConfig::new().with_backend(Backend::Rust);
        pool.install(|| {
            let serial = config
                .decode_request(EXAMPLE)
                .with_max_threads(1)
                .decode_yuv()
                .unwrap();
            let observer = ObserveWorkers::new(None);
            let parallel = config
                .decode_request(EXAMPLE)
                .with_max_threads(4)
                .with_stop(&observer)
                .decode_yuv()
                .unwrap();
            assert!(observer.checks.load(Ordering::Relaxed) > 0);
            assert!(serial.y_plane == parallel.y_plane, "luma");
            assert!(serial.cb_plane == parallel.cb_plane, "Cb");
            assert!(serial.cr_plane == parallel.cr_plane, "Cr");

            let limits = Limits {
                max_memory_bytes: Some(DecoderConfig::estimate_memory(
                    serial.width,
                    serial.height,
                    PixelLayout::Rgba8,
                )),
                ..Limits::default()
            };
            let observer = ObserveWorkers::new(None);
            let limited = config
                .decode_request(EXAMPLE)
                .with_output_layout(PixelLayout::Rgba8)
                .with_limits(&limits)
                .with_stop(&observer)
                .with_max_threads(4)
                .decode()
                .unwrap();
            assert_eq!(observer.checks.load(Ordering::Relaxed), 0);
            assert_eq!((limited.width, limited.height), (1280, 854));
            assert!(limited.data == serial.to_rgba().unwrap());
        });
    }

    #[test]
    fn cancellation_from_a_wavefront_worker_reaches_the_caller() {
        #[cfg(heic_wasi_threads)]
        let _exclusive = POOL_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        pool.install(|| {
            // In the continuous pipeline a later stop also exercises slot reuse.
            for after in [0, 120] {
                let observer = ObserveWorkers::new(Some(after));
                let error = DecoderConfig::new()
                    .with_backend(Backend::Rust)
                    .decode_request(EXAMPLE)
                    .with_max_threads(4)
                    .with_stop(&observer)
                    .decode()
                    .unwrap_err();
                assert!(observer.checks.load(Ordering::Relaxed) > after);
                assert!(matches!(
                    error.error(),
                    HeicError::Cancelled(StopReason::TimedOut)
                ));
            }
        });
    }

    #[test]
    fn malformed_row_wakes_waiters_after_border_reuse() {
        use super::{DecodedFrame, Geometry, HevcError, Request, SliceHeader};
        use crate::hevc::bitstream::{NalType, parse_length_prefixed_ext, parse_single_nal};
        use crate::hevc::{compute_ep_positions_in_slice_data, params};

        #[cfg(heic_wasi_threads)]
        let _exclusive = POOL_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let stop = &enough::Unstoppable;
        let container = crate::heif::parse(EXAMPLE, stop).unwrap();
        let item = container.primary_item().unwrap();
        let config = item.hevc_config.unwrap();
        let parameter = |kind| {
            config
                .nal_units
                .iter()
                .map(|unit| parse_single_nal(unit).unwrap())
                .find(|nal| nal.nal_type == kind)
                .unwrap()
        };
        let sps = params::parse_sps(&parameter(NalType::SpsNut).payload).unwrap();
        let pps = params::parse_pps(&parameter(NalType::PpsNut).payload).unwrap();
        let data = container.get_item_data(item.id).unwrap();
        let nals =
            parse_length_prefixed_ext(&data, config.length_size_minus_one as usize + 1).unwrap();
        let nal = nals.iter().find(|nal| nal.nal_type.is_slice()).unwrap();
        let parsed = SliceHeader::parse(nal, &sps, &pps).unwrap();
        let ep_positions =
            compute_ep_positions_in_slice_data(&nal.ep_byte_positions, parsed.data_offset);
        let mut picture = Request {
            sps: &sps,
            pps: &pps,
            header: &parsed.header,
            slice: &nal.payload[parsed.data_offset..],
            ep_positions: &ep_positions,
            stop,
        }
        .picture(Geometry::new(&sps))
        .unwrap()
        .unwrap();
        let frame = || {
            DecodedFrame::with_params(
                picture.geometry.width,
                picture.geometry.height,
                picture.geometry.bit_depth,
                1,
            )
            .unwrap()
        };
        let bad_row = 9;
        let saved = picture.offsets[bad_row + 1];
        let mut partial = frame();
        let mut retry = frame();
        let mut reference = frame();
        assert!(
            picture
                .reconstruct(
                    8,
                    #[cfg(heic_wasi_threads)]
                    8,
                    &mut reference
                )
                .unwrap()
                .is_some()
        );
        // Row nine fails after four lanes have started reusing slots.
        picture.offsets[bad_row + 1] = picture.offsets[bad_row];
        let error = picture
            .reconstruct(
                4,
                #[cfg(heic_wasi_threads)]
                8,
                &mut partial,
            )
            .err()
            .unwrap();
        assert!(matches!(
            error.error(),
            HevcError::CabacError("data too short")
        ));

        picture.offsets[bad_row + 1] = saved;
        assert!(
            picture
                .reconstruct(
                    4,
                    #[cfg(heic_wasi_threads)]
                    8,
                    &mut retry
                )
                .unwrap()
                .is_some()
        );
        assert!(!retry.y_plane.contains(&crate::hevc::picture::UNINIT_SAMPLE));
        assert_eq!(retry.y_plane, reference.y_plane);
        assert_eq!(retry.cb_plane, reference.cb_plane);
        assert_eq!(retry.cr_plane, reference.cr_plane);
    }

    #[cfg(heic_wasi_threads)]
    #[test]
    fn nested_decode_from_wavefront_worker_completes() {
        use core::sync::atomic::AtomicBool;

        struct Nested<'a> {
            caller: ThreadId,
            ran: AtomicBool,
            expected: &'a [u16],
        }
        impl Stop for Nested<'_> {
            fn check(&self) -> core::result::Result<(), StopReason> {
                if thread::current().id() != self.caller && !self.ran.swap(true, Ordering::Relaxed)
                {
                    let nested = DecoderConfig::new()
                        .with_backend(Backend::Rust)
                        .decode_request(EXAMPLE)
                        .with_max_threads(2)
                        .decode_yuv()
                        .unwrap();
                    assert!(nested.y_plane == self.expected);
                }
                Ok(())
            }
        }

        let _exclusive = POOL_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        pool.install(|| {
            let config = DecoderConfig::new().with_backend(Backend::Rust);
            let serial = config
                .decode_request(EXAMPLE)
                .with_max_threads(1)
                .decode_yuv()
                .unwrap();
            let nested = Nested {
                caller: thread::current().id(),
                ran: AtomicBool::new(false),
                expected: &serial.y_plane,
            };
            let outer = config
                .decode_request(EXAMPLE)
                .with_max_threads(2)
                .with_stop(&nested)
                .decode_yuv()
                .unwrap();
            assert!(nested.ran.load(Ordering::Relaxed));
            assert!(outer.y_plane == serial.y_plane);
        });
    }
}
