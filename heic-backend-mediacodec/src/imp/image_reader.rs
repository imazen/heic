//! Read an emulator software tile from its YUV surface.

use core::ffi::c_int;
use core::ptr::{self, NonNull};
use std::time::Duration;

use super::{BackendError, DecodedFrame, OutputPlanes, ndk, widen_plane};

const FORMAT: i32 = ndk::AIMAGE_FORMATS::AIMAGE_FORMAT_YUV_420_888.0 as i32;

pub(super) struct ImageReader {
    reader: NonNull<ndk::AImageReader>,
    size: (i32, i32),
}

impl ImageReader {
    pub(super) fn new(width: u32, height: u32) -> Option<Self> {
        let width = i32::try_from(width).ok()?;
        let height = i32::try_from(height).ok()?;
        let mut reader = ptr::null_mut();
        // SAFETY: the output pointer is writable and the format is a valid
        // CPU-readable YUV format. A successful call transfers ownership.
        let status = unsafe { ndk::AImageReader_new(width, height, FORMAT, 2, &mut reader) };
        if status != ndk::media_status_t::AMEDIA_OK {
            return None;
        }
        Some(Self {
            reader: NonNull::new(reader)?,
            size: (width, height),
        })
    }

    pub(super) fn matches_size(&self, width: u32, height: u32) -> bool {
        Ok(self.size.0) == i32::try_from(width) && Ok(self.size.1) == i32::try_from(height)
    }

    pub(super) fn window(&self) -> Option<NonNull<ndk::ANativeWindow>> {
        let mut window = ptr::null_mut();
        // SAFETY: the reader and the output pointer are both live. The
        // window remains owned by the reader.
        let status = unsafe { ndk::AImageReader_getWindow(self.reader.as_ptr(), &mut window) };
        if status != ndk::media_status_t::AMEDIA_OK {
            return None;
        }
        NonNull::new(window)
    }

    pub(super) fn read(
        &self,
        size: (u32, u32),
        stop: &dyn enough::Stop,
        recycled: Option<DecodedFrame>,
    ) -> Result<OutputPlanes, BackendError> {
        // The codec renders one image and the caller acquires it before
        // rendering the next. Most images are available on the first try.
        for attempt in 0..150 {
            if stop.should_stop() {
                return Err(BackendError::Cancelled);
            }
            let mut image = ptr::null_mut();
            // SAFETY: the reader is live and image is a writable out-pointer.
            let status =
                unsafe { ndk::AImageReader_acquireNextImage(self.reader.as_ptr(), &mut image) };
            if status == ndk::media_status_t::AMEDIA_IMGREADER_NO_BUFFER_AVAILABLE {
                if attempt < 3 {
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(Duration::from_micros(150));
                }
                continue;
            }
            check_status(status, "acquire image")?;
            let image = Image(NonNull::new(image).ok_or_else(|| {
                BackendError::Decode("MediaCodec image reader acquired a null image".into())
            })?);
            return image.unpack(size, recycled);
        }
        Err(BackendError::Decode(
            "MediaCodec image reader timed out receiving a frame".into(),
        ))
    }
}

impl Drop for ImageReader {
    fn drop(&mut self) {
        // SAFETY: the caller releases the codec before dropping its reader.
        unsafe { ndk::AImageReader_delete(self.reader.as_ptr()) };
    }
}

struct Image(NonNull<ndk::AImage>);

impl Drop for Image {
    fn drop(&mut self) {
        // SAFETY: the reader is live and this guard owns the acquired image.
        unsafe { ndk::AImage_delete(self.0.as_ptr()) };
    }
}

impl Image {
    fn unpack(
        &self,
        (width, height): (u32, u32),
        recycled: Option<DecodedFrame>,
    ) -> Result<OutputPlanes, BackendError> {
        let mut format = 0;
        let mut crop = ndk::AImageCropRect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: both out-pointers refer to writable local storage and the
        // acquired image remains live.
        unsafe {
            check_status(
                ndk::AImage_getFormat(self.0.as_ptr(), &mut format),
                "read image format",
            )?;
            check_status(
                ndk::AImage_getCropRect(self.0.as_ptr(), &mut crop),
                "read image crop",
            )?;
        }
        if format != FORMAT
            || crop.left != 0
            || crop.top != 0
            || u32::try_from(crop.right) != Ok(width)
            || u32::try_from(crop.bottom) != Ok(height)
        {
            return Err(BackendError::Decode(
                "MediaCodec image reader returned a different format or visible rectangle".into(),
            ));
        }
        let mut planes = match recycled {
            Some(frame) => OutputPlanes {
                y: frame.y_plane,
                cb: frame.cb_plane,
                cr: frame.cr_plane,
            },
            None => OutputPlanes {
                y: Vec::new(),
                cb: Vec::new(),
                cr: Vec::new(),
            },
        };
        let (width, height) = (width as usize, height as usize);
        let chroma = (width.div_ceil(2), height.div_ceil(2));
        self.copy_plane(0, (width, height), &mut planes.y)?;
        self.copy_plane(1, chroma, &mut planes.cb)?;
        self.copy_plane(2, chroma, &mut planes.cr)?;
        Ok(planes)
    }

    fn copy_plane(
        &self,
        index: c_int,
        size: (usize, usize),
        dest: &mut Vec<u16>,
    ) -> Result<(), BackendError> {
        let image = self.0.as_ptr();
        let mut data = ptr::null_mut();
        let mut len = 0;
        let mut row_stride = 0;
        let mut pixel_stride = 0;
        // SAFETY: the acquired image remains live through the copies and
        // each out-pointer refers to local storage.
        unsafe {
            check_status(
                ndk::AImage_getPlaneData(image, index, &mut data, &mut len),
                "read plane data",
            )?;
            check_status(
                ndk::AImage_getPlaneRowStride(image, index, &mut row_stride),
                "read row stride",
            )?;
            check_status(
                ndk::AImage_getPlanePixelStride(image, index, &mut pixel_stride),
                "read pixel stride",
            )?;
        }
        if data.is_null() || len <= 0 || row_stride <= 0 || !matches!(pixel_stride, 1 | 2) {
            return Err(invalid_plane());
        }
        // SAFETY: the NDK exposes len initialized bytes in this plane until
        // the AImage is released. Chroma planes can overlap, so only immutable
        // slices are borrowed.
        let source = unsafe { core::slice::from_raw_parts(data, len as usize) };
        copy_samples(
            source,
            row_stride as usize,
            pixel_stride as usize,
            size,
            dest,
        )
    }
}

fn check_status(code: ndk::media_status_t, operation: &str) -> Result<(), BackendError> {
    if code == ndk::media_status_t::AMEDIA_OK {
        Ok(())
    } else {
        Err(BackendError::Decode(format!(
            "MediaCodec image reader could not {operation}: {code:?}"
        )))
    }
}

fn invalid_plane() -> BackendError {
    BackendError::Decode("invalid MediaCodec image reader plane".into())
}

fn copy_samples(
    source: &[u8],
    row_stride: usize,
    pixel_stride: usize,
    (width, height): (usize, usize),
    dest: &mut Vec<u16>,
) -> Result<(), BackendError> {
    let row_len = width
        .checked_sub(1)
        .and_then(|last| last.checked_mul(pixel_stride))
        .and_then(|last| last.checked_add(1))
        .ok_or_else(invalid_plane)?;
    let end = height
        .checked_sub(1)
        .and_then(|last| last.checked_mul(row_stride))
        .and_then(|last| last.checked_add(row_len))
        .ok_or_else(invalid_plane)?;
    if row_len > row_stride || end > source.len() {
        return Err(invalid_plane());
    }

    let pixels = width.checked_mul(height).ok_or_else(invalid_plane)?;
    dest.try_reserve_exact(pixels.saturating_sub(dest.len()))
        .map_err(|_| BackendError::Decode("could not allocate MediaCodec plane".into()))?;
    dest.resize(pixels, 0);
    if pixel_stride == 1 {
        widen_plane(source, 0, row_stride, dest, width);
    } else {
        for (row, dest) in dest.chunks_exact_mut(width).enumerate() {
            let start = row * row_stride;
            let source = &source[start..start + row_len];
            for (out, &sample) in dest.iter_mut().zip(source.iter().step_by(pixel_stride)) {
                *out = u16::from(sample);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn image_plane_copy_respects_pixel_pitch_and_last_row_extent() {
    let mut dest = vec![0; 12];
    copy_samples(&[1, 2, 3, 0, 4, 5, 6], 4, 1, (3, 2), &mut dest).unwrap();
    assert_eq!(dest, [1, 2, 3, 4, 5, 6]);
    let semiplanar = [31, 255, 33, 255, 35, 0, 0, 41, 255, 43, 255, 45];
    copy_samples(&semiplanar, 7, 2, (3, 2), &mut dest).unwrap();
    assert_eq!(dest, [31, 33, 35, 41, 43, 45]);
    assert!(copy_samples(&semiplanar[..11], 7, 2, (3, 2), &mut dest).is_err());
    assert!(copy_samples(&semiplanar, 4, 2, (3, 2), &mut dest).is_err());
    assert_eq!(dest, [31, 33, 35, 41, 43, 45]);
}
