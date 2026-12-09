//! Reconstruction of the legacy Apple auxiliary gain image.

use how_far::Pulse;
use linear_srgb::default::srgb_to_linear;
use whereat::{ResultAtExt, at};
use zenpixels::{DiffuseWhite, GainMapMetadata, PixelBuf, PixelFormat, SampleLayout, Transfer};
use zenpixels_convert::gainmap::{display_boost_to_headroom_stops, signed_weight};
use zenpixels_convert::{ConvertPolicy, RowPlan};

use crate::HdrGainMap;
use crate::error::{HeicError, Result, check_stop};

/// Maximum precomputed Shepard's IDW table entries (`scale_x * scale_y`).
const MAX_SHEPARDS_TABLE_ENTRIES: u32 = 4096;

/// Bounds guarding `f32` gain-map arithmetic against `±inf` / `NaN`.
const MAX_HEADROOM_MAGNITUDE: f64 = 30.0;
const MAX_LOG_GAIN_MAGNITUDE: f64 = 30.0;
const MAX_OFFSET_MAGNITUDE: f64 = 16.0;
const MIN_GAMMA: f64 = 0.01;
const MAX_GAMMA: f64 = 100.0;

fn validate_gainmap_magnitude(metadata: &GainMapMetadata) -> Result<()> {
    let base_h = metadata.base_hdr_headroom().to_f64();
    let alt_h = metadata.alternate_hdr_headroom().to_f64();
    if !base_h.is_finite()
        || !alt_h.is_finite()
        || base_h.abs() > MAX_HEADROOM_MAGNITUDE
        || alt_h.abs() > MAX_HEADROOM_MAGNITUDE
    {
        return Err(at!(HeicError::InvalidData("invalid Apple HDR headroom")));
    }
    for i in 0..3 {
        let ch = metadata.channel(i);
        let min = ch.min_gain_stops().to_f64();
        let max = ch.max_gain_stops().to_f64();
        let gamma = ch.gamma().to_f64();
        let base_off = ch.base_offset().to_f64();
        let alt_off = ch.alternate_offset().to_f64();
        if !min.is_finite()
            || !max.is_finite()
            || !gamma.is_finite()
            || !base_off.is_finite()
            || !alt_off.is_finite()
            || min.abs() > MAX_LOG_GAIN_MAGNITUDE
            || max.abs() > MAX_LOG_GAIN_MAGNITUDE
            || base_off.abs() > MAX_OFFSET_MAGNITUDE
            || alt_off.abs() > MAX_OFFSET_MAGNITUDE
            || !(MIN_GAMMA..=MAX_GAMMA).contains(&gamma)
        {
            return Err(at!(HeicError::InvalidData("invalid Apple HDR headroom")));
        }
    }
    Ok(())
}

pub(super) fn reconstruct(
    base: &PixelBuf,
    gain: &HdrGainMap,
    params: &GainMapMetadata,
    display_boost: Option<f32>,
    wants_f16: bool,
    pulse: &dyn Pulse,
) -> Result<PixelBuf> {
    validate_gainmap_magnitude(params)?;
    if gain.channels != 1
        || gain.width == 0
        || gain.height == 0
        || (gain.width as usize).checked_mul(gain.height as usize) != Some(gain.data.len())
        || base.format().layout() != SampleLayout::RGBA8
    {
        return Err(at!(HeicError::InvalidData("invalid Apple gain-map layers")));
    }

    let (width, height) = (base.width(), base.height());
    let color = base
        .format()
        .color()
        .clone()
        .with_transfer(Transfer::Linear);
    let format = |layout| {
        PixelFormat::new(layout, color.clone())
            .map(|spec| spec.with_diffuse_white(DiffuseWhite::BT2408))
            .map_err_at(|_| HeicError::InvalidData("invalid Apple HDR pixel format"))
    };
    let linear = format(SampleLayout::RGBAF32)?;
    let (destination, narrow) = if wants_f16 {
        let destination = format(SampleLayout::RGBAF16)?;
        let plan = RowPlan::build(
            &linear,
            &destination,
            &ConvertPolicy::working_linear(),
            None,
        )
        .map_err_at(|_| HeicError::InvalidData("invalid Apple HDR output conversion"))?;
        (destination, Some(plan))
    } else {
        (linear, None)
    };
    let mut output = PixelBuf::new_raw_zeroed(width, height, destination)
        .map_err_at(|_| HeicError::OutOfMemory)?;
    let mut row = try_vec![[0.0f32; 4]; width as usize].map_err(|_| at!(HeicError::OutOfMemory))?;

    let eotf: [f32; 256] = core::array::from_fn(|code| srgb_to_linear(code as f32 / 255.0));
    let headroom = params.alternate_hdr_headroom().to_f64().max(0.0).exp2();
    let weight = if headroom > 1.0 {
        display_boost.map_or(1.0, |boost| {
            signed_weight(params, display_boost_to_headroom_stops(boost))
                .unwrap_or(1.0)
                .clamp(0.0, 1.0)
        })
    } else {
        0.0
    };
    // The legacy map encodes a fraction of the linear gain above unity in
    // sRGB. Interpolate display headroom in stops, and blend the resulting
    // linear multipliers across gain-map samples.
    let lookup = core::array::from_fn(|code| {
        let encoded = code as f64 / 255.0;
        let sample = if encoded <= 0.04045 {
            encoded / 12.92
        } else {
            ((encoded + 0.055) / 1.055).powf(2.4)
        };
        (1.0 + (headroom - 1.0) * sample).powf(f64::from(weight)) as f32
    });
    let sampler = (weight != 0.0)
        .then(|| GainSampler::new(gain, width, height))
        .transpose()?;

    for y in 0..height {
        check_stop(pulse)?;
        let source = base.row(y).as_chunks::<4>().0;
        for (x, (&[r, g, b, a], out)) in source.iter().zip(&mut row).enumerate() {
            let scale = sampler
                .as_ref()
                .map_or(1.0, |s| s.sample(x as u32, y, &lookup));
            *out = [
                eotf[usize::from(r)] * scale,
                eotf[usize::from(g)] * scale,
                eotf[usize::from(b)] * scale,
                f32::from(a) / 255.0,
            ];
        }
        let src = bytemuck::cast_slice(&row);
        let dst = output.row_mut(y);
        if let Some(plan) = &narrow {
            plan.convert_row(src, dst, width)
                .map_err_at(|_| HeicError::InvalidData("Apple HDR output conversion failed"))?;
        } else {
            dst.copy_from_slice(src);
        }
    }
    Ok(output)
}

/// Four-corner inverse-distance sampling in the stored gain-map grid.
struct GainSampler<'a> {
    gain: &'a HdrGainMap,
    inverse_base_width: f32,
    inverse_base_height: f32,
    phases: Option<IntegerPhases>,
}

struct IntegerPhases {
    scale_x: u32,
    scale_y: u32,
    // Four sets of weights for each phase, depending on whether the right
    // or bottom neighbor has reached the map boundary.
    weights: alloc::vec::Vec<[[f32; 4]; 4]>,
}

impl<'a> GainSampler<'a> {
    fn new(gain: &'a HdrGainMap, width: u32, height: u32) -> Result<Self> {
        let (sx, sy) = (width / gain.width, height / gain.height);
        let phases = if width.is_multiple_of(gain.width)
            && height.is_multiple_of(gain.height)
            && let Some(count) = sx.checked_mul(sy)
            && (1..=MAX_SHEPARDS_TABLE_ENTRIES).contains(&count)
        {
            let mut weights =
                try_vec![[[0.0; 4]; 4]; count as usize].map_err(|_| at!(HeicError::OutOfMemory))?;
            for (phase, weight) in weights.iter_mut().enumerate() {
                let fx = (phase as u32 % sx) as f32 / sx as f32;
                let fy = (phase as u32 / sx) as f32 / sy as f32;
                *weight = core::array::from_fn(|edge| {
                    blend_weights(fx, fy, edge & 1 == 0, edge & 2 == 0)
                });
            }
            Some(IntegerPhases {
                scale_x: sx,
                scale_y: sy,
                weights,
            })
        } else {
            None
        };
        Ok(Self {
            gain,
            inverse_base_width: 1.0 / width as f32,
            inverse_base_height: 1.0 / height as f32,
            phases,
        })
    }

    fn sample(&self, x: u32, y: u32, lookup: &[f32; 256]) -> f32 {
        let (last_x, last_y) = (self.gain.width - 1, self.gain.height - 1);
        let (x0, y0, weights) = if let Some(phases) = &self.phases {
            let (sx, sy) = (phases.scale_x, phases.scale_y);
            let (x0, y0) = (x / sx, y / sy);
            let phase = ((y % sy) * sx + x % sx) as usize;
            let edge = usize::from(x0 == last_x) | (usize::from(y0 == last_y) << 1);
            (x0, y0, phases.weights[phase][edge])
        } else {
            let gx = (x as f32 * self.inverse_base_width) * self.gain.width as f32;
            let gy = (y as f32 * self.inverse_base_height) * self.gain.height as f32;
            let (x0, y0) = ((gx as u32).min(last_x), (gy as u32).min(last_y));
            (
                x0,
                y0,
                blend_weights(gx.fract(), gy.fract(), x0 < last_x, y0 < last_y),
            )
        };
        let x1 = (x0 + 1).min(last_x);
        let y1 = (y0 + 1).min(last_y);
        let at = |x: u32, y: u32| {
            lookup[usize::from(self.gain.data[y as usize * self.gain.width as usize + x as usize])]
        };
        at(x0, y0) * weights[0]
            + at(x0, y1) * weights[1]
            + at(x1, y0) * weights[2]
            + at(x1, y1) * weights[3]
    }
}

fn blend_weights(fx: f32, fy: f32, has_right: bool, has_bottom: bool) -> [f32; 4] {
    if fx == 0.0 && fy == 0.0 {
        return [1.0, 0.0, 0.0, 0.0];
    }
    let (left, top) = (fx * fx, fy * fy);
    let right = (f32::from(has_right) - fx).powi(2);
    let bottom = (f32::from(has_bottom) - fy).powi(2);
    let w =
        [left + top, left + bottom, right + top, right + bottom].map(|square| 1.0 / square.sqrt());
    let total = w[0] + w[1] + w[2] + w[3];
    w.map(|weight| weight / total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampling_blends_linear_gain_and_clamps_the_edges() {
        let gain = HdrGainMap {
            width: 2,
            height: 2,
            channels: 1,
            data: vec![0, 1, 2, 3],
            bit_depth: 8,
            xmp: None,
            iso21496: None,
            origin: crate::GainMapOrigin::AppleAuxItem,
        };
        let lookup = core::array::from_fn(|code| code as f32);
        let integer = GainSampler::new(&gain, 4, 4).unwrap();
        assert_eq!(integer.sample(0, 0, &lookup), 0.0);
        assert_eq!(integer.sample(1, 1, &lookup), 1.5);
        assert_eq!(integer.sample(3, 3, &lookup), 3.0);

        let fractional = GainSampler::new(&gain, 3, 3).unwrap();
        let actual = fractional.sample(1, 1, &lookup);
        // Both coordinates are 2/3 into the gain cell.
        let a = 1.0 / 8.0f32.sqrt();
        let b = 1.0 / 5.0f32.sqrt();
        let c = 1.0 / 2.0f32.sqrt();
        let expected = (3.0 * b + 3.0 * c) / (a + 2.0 * b + c);
        assert!((actual - expected).abs() < 1e-6);
    }
}
