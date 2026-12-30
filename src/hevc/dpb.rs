//! Decoded Picture Buffer (DPB) management (H.265 C.5)
//!
//! The DPB holds reference frames needed for inter prediction and reorders
//! output frames into display (POC) order within each Coded Video Sequence.
//! Each entry shares its decoded planes and motion maps via [`Arc`] so
//! reference list setup never clones pixel buffers.

use crate::error::HevcError;
use alloc::sync::Arc;
use alloc::vec::Vec;
use whereat::at;

use super::VideoFrame;
use super::inter::{MAX_NUM_REF_PICS, PbMotion};
use super::picture::DecodedFrame;
use super::slice::PredMode;

/// Maximum DPB size (H.265 A.4.1: max_dpb_size = MaxDpbSize from level limits)
pub const MAX_DPB_SIZE: usize = 16;

/// A single entry in the Decoded Picture Buffer
pub struct DpbEntry {
    /// The decoded frame (YCbCr planes), shared with reference lists and output
    pub frame: Arc<DecodedFrame>,
    /// Coded Video Sequence identifier (isolates POC across IDR/BLA/EOS boundaries)
    pub cvs_id: u64,
    /// Picture Order Count within this CVS
    pub poc: i32,
    /// Caller-supplied opaque tag (e.g. packet PTS) preserved through reordering
    pub tag: u64,
    /// Whether this picture is currently marked as a reference picture
    pub is_reference: bool,
    /// Whether this picture is a long-term reference picture (valid when `is_reference`)
    pub is_long_term: bool,
    /// Whether this picture still needs to be emitted in display order
    pub needed_for_output: bool,
    /// H.265 C.5.2.3 `PicLatencyCount` for latency-based DPB bumping
    pub pic_latency_count: u32,
    /// Motion vector information at min-PU granularity (for temporal MVP)
    /// Indexed as `[y_pu * mv_stride + x_pu]`
    pub mv_info: Arc<[PbMotion]>,
    /// Stride of `mv_info` in min-PU units
    pub mv_stride: u32,
    /// Prediction mode map at min-PU granularity (Intra/Inter/Skip)
    pub pred_mode_map: Arc<[PredMode]>,
    /// Reference picture list POCs from this frame's slice `[L0/L1][ref_idx]`
    /// Needed for temporal MVP: `colPocDiff = ColPic.POC - ColPic.RefPicList[listCol][refIdxCol]`
    pub ref_poc: [[i32; MAX_NUM_REF_PICS]; 2],
    /// Whether each reference in `ref_poc` was a long-term reference
    pub ref_is_long_term: [[bool; MAX_NUM_REF_PICS]; 2],
}

impl DpbEntry {
    /// Create a new DPB entry from a decoded frame and optional motion maps
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        frame: Arc<DecodedFrame>,
        cvs_id: u64,
        poc: i32,
        tag: u64,
        needed_for_output: bool,
        min_pu_size: u32,
        mv_info: Option<Vec<PbMotion>>,
        pred_mode_map: Option<Vec<PredMode>>,
        ref_poc: [[i32; MAX_NUM_REF_PICS]; 2],
        ref_is_long_term: [[bool; MAX_NUM_REF_PICS]; 2],
    ) -> super::Result<Self> {
        let pu_width = frame.width.div_ceil(min_pu_size);
        let pu_height = frame.height.div_ceil(min_pu_size);
        let pu_count = (pu_width * pu_height) as usize;

        let mv_info: Arc<[PbMotion]> = match mv_info {
            Some(v) => Arc::from(v),
            None => Arc::from(
                try_vec![PbMotion::UNAVAILABLE; pu_count]
                    .map_err(|_| at!(HevcError::AllocationFailed))?,
            ),
        };
        let pred_mode_map: Arc<[PredMode]> = match pred_mode_map {
            Some(v) => Arc::from(v),
            None => Arc::from(
                try_vec![PredMode::Intra; pu_count]
                    .map_err(|_| at!(HevcError::AllocationFailed))?,
            ),
        };

        Ok(Self {
            frame,
            cvs_id,
            poc,
            tag,
            is_reference: true,
            is_long_term: false,
            needed_for_output,
            pic_latency_count: 0,
            mv_info,
            mv_stride: pu_width,
            pred_mode_map,
            ref_poc,
            ref_is_long_term,
        })
    }

    fn to_video_frame(&self) -> VideoFrame {
        VideoFrame {
            frame: Arc::clone(&self.frame),
            poc: self.poc,
            tag: self.tag,
        }
    }
}

/// Decoded Picture Buffer
///
/// Manages a pool of reference frames and pending output pictures. The current
/// picture being decoded lives *outside* the DPB (owned by `VideoDecoder`).
/// After decoding and loop filtering, it is wrapped in an [`Arc`] and inserted
/// into the DPB without cloning pixel planes.
pub struct Dpb {
    /// DPB slots (`None` = empty)
    entries: Vec<Option<DpbEntry>>,
    /// Maximum DPB size
    max_size: usize,
}

impl Dpb {
    /// Create a new empty DPB
    pub fn new(max_size: usize) -> Self {
        let max_size = max_size.clamp(1, MAX_DPB_SIZE);
        let mut entries = Vec::with_capacity(max_size);
        entries.resize_with(max_size, || None);
        Self { entries, max_size }
    }

    /// Get a reference to a DPB entry by slot index
    pub fn get(&self, index: usize) -> Option<&DpbEntry> {
        self.entries.get(index)?.as_ref()
    }

    /// Get all active reference POC values (for tests and diagnostics)
    #[cfg(test)]
    pub fn active_pocs(&self) -> Vec<i32> {
        self.entries
            .iter()
            .filter_map(|e| e.as_ref().filter(|e| e.is_reference).map(|e| e.poc))
            .collect()
    }

    /// Get active short-term `(slot_index, poc)` pairs in the given CVS for
    /// reference list construction.
    pub fn active_short_term_slots_and_pocs(&self, cvs_id: u64) -> Vec<(usize, i32)> {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                e.as_ref()
                    .filter(|e| e.cvs_id == cvs_id && e.is_reference && !e.is_long_term)
                    .map(|e| (i, e.poc))
            })
            .collect()
    }

    /// Find an active reference DPB entry by exact POC within `cvs_id`.
    pub fn find_ref_by_poc(&self, cvs_id: u64, poc: i32) -> Option<usize> {
        self.entries.iter().position(|e| {
            e.as_ref()
                .is_some_and(|e| e.cvs_id == cvs_id && e.is_reference && e.poc == poc)
        })
    }

    /// Find an active reference DPB entry by POC LSB within `cvs_id` (H.265 8.3.2).
    pub fn find_ref_by_poc_lsb(
        &self,
        cvs_id: u64,
        poc_lsb: u32,
        max_poc_lsb: u32,
    ) -> Option<usize> {
        let mask = max_poc_lsb.wrapping_sub(1);
        self.entries.iter().position(|e| {
            e.as_ref().is_some_and(|e| {
                e.cvs_id == cvs_id && e.is_reference && ((e.poc as u32) & mask) == (poc_lsb & mask)
            })
        })
    }

    /// Evict all non-reference, already-output entries to free DPB slots.
    pub fn evict_unneeded(&mut self) {
        for slot in &mut self.entries {
            if let Some(e) = slot
                && !e.is_reference
                && !e.needed_for_output
            {
                *slot = None;
            }
        }
    }

    /// Increment `pic_latency_count` on all entries currently awaiting output (H.265 C.5.2.3).
    pub fn increment_latency_counts(&mut self) {
        for entry in self.entries.iter_mut().flatten() {
            if entry.needed_for_output {
                entry.pic_latency_count = entry.pic_latency_count.saturating_add(1);
            }
        }
    }

    /// Number of entries currently waiting to be output in display order.
    pub fn needed_for_output_count(&self) -> usize {
        self.entries
            .iter()
            .flatten()
            .filter(|e| e.needed_for_output)
            .count()
    }

    /// Returns true if any picture awaiting output has `pic_latency_count >= max_latency`.
    pub fn any_latency_reached(&self, max_latency: u32) -> bool {
        self.entries
            .iter()
            .flatten()
            .any(|e| e.needed_for_output && e.pic_latency_count >= max_latency)
    }

    /// Bump the single picture awaiting output with the lowest `(cvs_id, poc)` (H.265 C.5.2.4).
    ///
    /// Marks it as no longer needed for output, evicts it if it is not a reference,
    /// and returns the emitted [`VideoFrame`].
    pub fn bump_one(&mut self) -> Option<VideoFrame> {
        let best_idx = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(i, slot)| {
                slot.as_ref()
                    .filter(|e| e.needed_for_output)
                    .map(|e| (i, (e.cvs_id, e.poc)))
            })
            .min_by_key(|&(_, key)| key)
            .map(|(i, _)| i)?;

        let vf = {
            let entry = self.entries[best_idx].as_mut()?;
            entry.needed_for_output = false;
            entry.to_video_frame()
        };

        if self.entries[best_idx]
            .as_ref()
            .is_some_and(|e| !e.is_reference)
        {
            self.entries[best_idx] = None;
        }

        Some(vf)
    }

    /// Bump all remaining pictures awaiting output in ascending `(cvs_id, poc)` order.
    pub fn bump_all(&mut self) -> Vec<VideoFrame> {
        let mut out = Vec::new();
        while let Some(vf) = self.bump_one() {
            out.push(vf);
        }
        out
    }

    /// Mark reference status for all DPB entries based on the active picture's
    /// short-term POCs and resolved long-term DPB slot indices (H.265 8.3.2).
    pub fn mark_references(&mut self, cvs_id: u64, st_pocs: &[i32], lt_slots: &[usize]) {
        for (slot_idx, slot) in self.entries.iter_mut().enumerate() {
            let Some(entry) = slot.as_mut() else {
                continue;
            };
            if entry.cvs_id != cvs_id {
                entry.is_reference = false;
                entry.is_long_term = false;
            } else if lt_slots.contains(&slot_idx) {
                entry.is_reference = true;
                entry.is_long_term = true;
            } else if st_pocs.contains(&entry.poc) {
                entry.is_reference = true;
                entry.is_long_term = false;
            } else {
                entry.is_reference = false;
                entry.is_long_term = false;
            }
        }
    }

    /// Insert a frame into the DPB, returning the slot index.
    ///
    /// Evicts any unneeded entries first. If all slots are still occupied
    /// (e.g., caller configured a smaller `max_dpb_size` than the stream's
    /// SPS buffering), bumps the lowest-POC output picture or evicts the
    /// oldest entry so insertion succeeds.
    pub fn insert(&mut self, entry: DpbEntry, bumped: &mut Vec<VideoFrame>) -> Option<usize> {
        self.evict_unneeded();

        if let Some(idx) = self.entries.iter().position(|e| e.is_none()) {
            self.entries[idx] = Some(entry);
            return Some(idx);
        }

        // Try bumping one picture awaiting output to free a non-reference slot.
        while let Some(vf) = self.bump_one() {
            bumped.push(vf);
            if let Some(idx) = self.entries.iter().position(|e| e.is_none()) {
                self.entries[idx] = Some(entry);
                return Some(idx);
            }
        }

        // Fallback if every single slot is still marked reference: evict lowest (cvs_id, poc).
        let oldest = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.as_ref().map(|e| (i, (e.cvs_id, e.poc))))
            .min_by_key(|&(_, key)| key)
            .map(|(i, _)| i)?;
        self.entries[oldest] = Some(entry);
        Some(oldest)
    }

    /// Clear all entries
    pub fn clear(&mut self) {
        for slot in &mut self.entries {
            *slot = None;
        }
    }

    /// Number of currently occupied slots
    pub fn count(&self) -> usize {
        self.entries.iter().filter(|e| e.is_some()).count()
    }

    /// Maximum number of slots
    pub fn capacity(&self) -> usize {
        self.max_size
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_entry(cvs_id: u64, poc: i32, tag: u64) -> DpbEntry {
        let frame = Arc::new(DecodedFrame::with_params(64, 64, 8, 1).unwrap());
        DpbEntry::new(
            frame,
            cvs_id,
            poc,
            tag,
            true,
            4,
            None,
            None,
            [[0; MAX_NUM_REF_PICS]; 2],
            [[false; MAX_NUM_REF_PICS]; 2],
        )
        .unwrap()
    }

    #[test]
    fn test_dpb_new_empty() {
        let dpb = Dpb::new(6);
        assert_eq!(dpb.count(), 0);
        assert_eq!(dpb.capacity(), 6);
        assert!(dpb.active_pocs().is_empty());
    }

    #[test]
    fn test_dpb_insert_and_bump_order() {
        let mut dpb = Dpb::new(4);
        let mut bumped = Vec::new();
        for (poc, tag) in [(0, 100), (4, 104), (2, 102), (1, 101)] {
            dpb.insert(make_entry(0, poc, tag), &mut bumped).unwrap();
        }
        let out = dpb.bump_all();
        let pocs: Vec<(i32, u64)> = out.iter().map(|v| (v.poc, v.tag)).collect();
        assert_eq!(pocs, vec![(0, 100), (1, 101), (2, 102), (4, 104)]);
    }

    #[test]
    fn test_dpb_cvs_isolation() {
        let mut dpb = Dpb::new(4);
        let mut bumped = Vec::new();
        dpb.insert(make_entry(0, 0, 10), &mut bumped).unwrap();
        dpb.insert(make_entry(0, 1, 11), &mut bumped).unwrap();
        dpb.insert(make_entry(1, 0, 20), &mut bumped).unwrap();
        let out = dpb.bump_all();
        let tags: Vec<u64> = out.iter().map(|v| v.tag).collect();
        assert_eq!(tags, vec![10, 11, 20]);
    }

    #[test]
    fn test_dpb_mark_references() {
        let mut dpb = Dpb::new(4);
        let mut bumped = Vec::new();
        for poc in [0, 1, 2] {
            dpb.insert(make_entry(0, poc, poc as u64), &mut bumped)
                .unwrap();
        }
        dpb.mark_references(0, &[0, 2], &[]);
        let pocs = dpb.active_pocs();
        assert!(pocs.contains(&0));
        assert!(!pocs.contains(&1));
        assert!(pocs.contains(&2));
    }
}
