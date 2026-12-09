//! NV12 / P010 → planar `u16` readback from a D3D11 decoder output
//! texture.
//!
//! Each session owns a CPU-readable staging texture matching the NV12
//! or P010 decoder surface. After submitting a picture, copy the surface
//! into staging and map it for row-pitched readback. Unmap after unpacking
//! so the same staging texture is available for the next tile.

#![cfg(target_os = "windows")]
#![allow(missing_docs)]

use std::vec;
use std::vec::Vec;

use heic_core::BackendError;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_RESOURCE_MISC_FLAG,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext, ID3D11Resource,
    ID3D11Texture2D, ID3D11VideoContext,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_P010, DXGI_SAMPLE_DESC};
use windows::core::Interface;

/// Three planar `u16` planes read from a staging texture.
///
/// Same layout as `heic-backend-mediafoundation::pixels::OutputPlanes`
/// so the parent crate's color-conversion path consumes both backends'
/// outputs identically.
pub struct OutputPlanes {
    pub y: Vec<u16>,
    pub cb: Vec<u16>,
    pub cr: Vec<u16>,
}

/// CPU-readable staging texture reused for each tile.
pub(crate) struct Readback {
    ctx: ID3D11DeviceContext,
    source: ID3D11Resource,
    destination: ID3D11Resource,
}

impl Readback {
    pub(crate) fn new(
        device: &ID3D11Device,
        video_context: &ID3D11VideoContext,
        output_texture: &ID3D11Texture2D,
        output_format: DXGI_FORMAT,
        coded_w: u32,
        coded_h: u32,
    ) -> Result<Self, BackendError> {
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: coded_w,
            Height: coded_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: output_format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: D3D11_RESOURCE_MISC_FLAG(0).0 as u32,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        // SAFETY: staging_desc lives through the call; out pointer non-null.
        unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
            .map_err(|e| BackendError::Decode(format!("CreateTexture2D(staging): {e}")))?;
        let staging =
            staging.ok_or(BackendError::Decode("CreateTexture2D returned None".into()))?;

        let ctx: ID3D11DeviceContext = video_context.cast().map_err(|e| {
            BackendError::Decode(format!("VideoContext cast to DeviceContext: {e}"))
        })?;
        let src_resource: ID3D11Resource = output_texture
            .cast()
            .map_err(|e| BackendError::Decode(format!("Texture2D cast to Resource (src): {e}")))?;
        let dst_resource: ID3D11Resource = staging
            .cast()
            .map_err(|e| BackendError::Decode(format!("Texture2D cast to Resource (dst): {e}")))?;

        Ok(Self {
            ctx,
            source: src_resource,
            destination: dst_resource,
        })
    }

    pub(crate) fn queue_copy(&self) {
        // SAFETY: both resources are live, the staging destination is unmapped,
        // and this immediate context serializes the copy with decoder submissions.
        unsafe { self.ctx.CopyResource(&self.destination, &self.source) };
    }

    /// Read mapped NV12 or P010 into the visible planar samples.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn read(
        &self,
        output_format: DXGI_FORMAT,
        coded_w: u32,
        coded_h: u32,
        visible_w: u32,
        visible_h: u32,
        crop_x: u32,
        crop_y: u32,
        bit_depth: u8,
    ) -> Result<OutputPlanes, BackendError> {
        let ctx = &self.ctx;
        let dst_resource = &self.destination;

        // 3. Map the staging texture for CPU read.
        // SAFETY: zeroed MAPPED_SUBRESOURCE is a valid initial state; the
        // API fills it on success.
        let mut mapped: D3D11_MAPPED_SUBRESOURCE = unsafe { core::mem::zeroed() };
        // SAFETY: staging is live; Map blocks until the GPU finishes its
        // pending CopyResource.
        unsafe { ctx.Map(dst_resource, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
            .map_err(|e| BackendError::Decode(format!("Map(staging): {e}")))?;

        // Defensive bounds check before the raw-pointer unpack. The
        // staging texture is sized for `coded_h × 3/2 × RowPitch`
        // bytes (Y plane + UV plane); verify the visible region fits.
        // Without this, a vendor driver returning an unexpected
        // RowPitch or output_format combination would let the
        // unpacker read past the mapped buffer. We can't query the
        // actual mapped size directly from D3D11, so use the
        // documented `coded_h * RowPitch * 3 / 2` upper bound that
        // matches the texture creation parameters in
        // [`DecoderSession::new`].
        let result = (|| {
            let row_pitch = mapped.RowPitch as usize;
            let bytes_per_sample: usize = if bit_depth >= 10 { 2 } else { 1 };
            let visible_y_end = (crop_y as usize)
                .checked_add(visible_h as usize)
                .ok_or_else(|| BackendError::Decode("crop_y + visible_h overflow".into()))?;
            let visible_x_end = (crop_x as usize)
                .checked_add(visible_w as usize)
                .ok_or_else(|| BackendError::Decode("crop_x + visible_w overflow".into()))?;
            if mapped.pData.is_null()
                || visible_x_end > coded_w as usize
                || visible_y_end > coded_h as usize
                || visible_x_end.saturating_mul(bytes_per_sample) > row_pitch
            {
                return Err(BackendError::Decode(format!(
                    "visible region ({visible_w}×{visible_h} at +{crop_x},+{crop_y}) \
             exceeds staging texture bounds ({coded_h} rows × {row_pitch} bytes/row)",
                )));
            }

            // 4. Unpack NV12 / P010 from the mapped bytes.
            // SAFETY: mapped.pData is valid for at least RowPitch * Height
            // bytes per the D3D11 docs; the defensive checks above ensure
            // the unpacker's reads stay within (RowPitch × coded_h × 3/2)
            // bytes. Same per-row pattern as
            // heic-backend-mediafoundation/src/pixels.rs.
            Ok(unsafe {
                unpack_nv12_or_p010(
                    mapped.pData as *const u8,
                    row_pitch,
                    coded_h,
                    visible_w,
                    visible_h,
                    crop_x,
                    crop_y,
                    bit_depth,
                    output_format,
                )
            })
        })();

        // 5. Unmap (must pair the Map; do it before returning).
        // SAFETY: same staging resource.
        unsafe { ctx.Unmap(dst_resource, 0) };

        result
    }
}

/// SAFETY: caller guarantees `base` points at the staging texture's
/// NV12 / P010 mapped bytes, `row_stride` is the `RowPitch` from
/// `D3D11_MAPPED_SUBRESOURCE`, and the buffer holds at least
/// `row_stride * coded_h * 3 / 2` bytes (Y plane + half-height UV).
///
/// Output planes are sized `visible_w * visible_h` (and the half-size
/// chroma versions) — the SPS conformance crop is applied during the
/// copy so callers see exactly the ispe-visible region.
#[allow(clippy::too_many_arguments)]
unsafe fn unpack_nv12_or_p010(
    base: *const u8,
    row_stride: usize,
    coded_h: u32,
    visible_w: u32,
    visible_h: u32,
    crop_x: u32,
    crop_y: u32,
    bit_depth: u8,
    format: DXGI_FORMAT,
) -> OutputPlanes {
    let w = visible_w as usize;
    let h = visible_h as usize;
    let coded_h = coded_h as usize;
    let cx = crop_x as usize;
    let cy = crop_y as usize;
    let half_w = w / 2;
    let half_h = h / 2;
    let chroma_cx = cx / 2;
    let chroma_cy = cy / 2;

    let mut y_plane = vec![0u16; w * h];
    let mut cb_plane = vec![0u16; half_w * half_h];
    let mut cr_plane = vec![0u16; half_w * half_h];

    let is_p010 = format == DXGI_FORMAT_P010 || bit_depth >= 10;

    if !is_p010 {
        // 8-bit NV12. Y rows at byte offset (cy + y)*stride + cx.
        for y in 0..h {
            // SAFETY: row (cy + y) within coded_h per caller guarantee.
            let row =
                unsafe { core::slice::from_raw_parts(base.add((cy + y) * row_stride), row_stride) };
            for x in 0..w {
                y_plane[y * w + x] = u16::from(row[cx + x]);
            }
        }
        for y in 0..half_h {
            // SAFETY: UV plane at (coded_h + chroma_cy + y) rows.
            let row = unsafe {
                core::slice::from_raw_parts(
                    base.add((coded_h + chroma_cy + y) * row_stride),
                    row_stride,
                )
            };
            for x in 0..half_w {
                let off = (chroma_cx + x) * 2;
                cb_plane[y * half_w + x] = u16::from(row[off]);
                cr_plane[y * half_w + x] = u16::from(row[off + 1]);
            }
        }
    } else {
        // P010: u16 LE per pixel, MSB-aligned (10-bit value in the
        // upper 10 bits; low 6 bits zero). Shift right by 6.
        for y in 0..h {
            // SAFETY: row (cy + y) inside coded plane; 2 bytes per pixel.
            let row =
                unsafe { core::slice::from_raw_parts(base.add((cy + y) * row_stride), row_stride) };
            for x in 0..w {
                let off = (cx + x) * 2;
                let v = (u16::from(row[off + 1]) << 8) | u16::from(row[off]);
                y_plane[y * w + x] = v >> 6;
            }
        }
        for y in 0..half_h {
            // SAFETY: UV row at (coded_h + chroma_cy + y), 4 bytes per UV pair.
            let row = unsafe {
                core::slice::from_raw_parts(
                    base.add((coded_h + chroma_cy + y) * row_stride),
                    row_stride,
                )
            };
            for x in 0..half_w {
                let off = (chroma_cx + x) * 4;
                let cb = (u16::from(row[off + 1]) << 8) | u16::from(row[off]);
                let cr = (u16::from(row[off + 3]) << 8) | u16::from(row[off + 2]);
                cb_plane[y * half_w + x] = cb >> 6;
                cr_plane[y * half_w + x] = cr >> 6;
            }
        }
    }
    OutputPlanes {
        y: y_plane,
        cb: cb_plane,
        cr: cr_plane,
    }
}
