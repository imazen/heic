//! Compare our decoder output against display-ordered ffmpeg reference
//!
//! Run: cargo test --release --test display_order_compare -- --nocapture --ignored

use std::path::Path;

#[test]
#[ignore]
fn compare_display_order() {
    let bitstream = Path::new("libde265-src/testdata/girlshy.h265");
    if !bitstream.exists() {
        eprintln!("SKIP: girlshy.h265 not found");
        return;
    }

    let ref_path = Path::new("/tmp/girlshy_ref_display.yuv");
    if !ref_path.exists() {
        eprintln!("SKIP: generate reference first with ffmpeg");
        return;
    }

    let data = std::fs::read(bitstream).unwrap();
    let mut decoder = heic::VideoDecoder::new(16);
    let frames = decoder.decode_annex_b(&data).unwrap();

    let ref_data = std::fs::read(ref_path).unwrap();
    let w = 316u32;
    let h = 240u32;
    let luma_size = (w * h) as usize;
    let frame_size = luma_size + 2 * ((w / 2) * (h / 2)) as usize;

    eprintln!(
        "=== Display-order comparison (girlshy, cropped {}x{}) ===",
        w, h
    );
    let compare_count = frames.len().min(ref_data.len() / frame_size).min(15);
    for fi in 0..compare_count {
        let ref_y: Vec<u16> = ref_data[fi * frame_size..fi * frame_size + luma_size]
            .iter()
            .map(|&b| b as u16)
            .collect();

        // Extract cropped Y plane from our frame
        let f = &frames[fi];
        let stride = f.width as usize;
        let cw = f.cropped_width() as usize;
        let ch = f.cropped_height() as usize;
        let mut our_y = Vec::with_capacity(cw * ch);
        for y in f.crop_top..(f.height - f.crop_bottom) {
            let row_start = y as usize * stride + f.crop_left as usize;
            our_y.extend_from_slice(&f.y_plane[row_start..row_start + cw]);
        }

        let mut exact = 0u32;
        let mut max_diff = 0u16;
        let mut sse = 0u64;
        let len = our_y.len().min(ref_y.len());
        for i in 0..len {
            let d = (our_y[i] as i32 - ref_y[i] as i32).unsigned_abs() as u16;
            if d == 0 {
                exact += 1;
            } else {
                max_diff = max_diff.max(d);
                sse += d as u64 * d as u64;
            }
        }
        let mse = sse as f64 / len as f64;
        let psnr = if mse > 0.0 {
            10.0 * (255.0 * 255.0 / mse).log10()
        } else {
            f64::INFINITY
        };

        // Per-CTU-row breakdown
        let mut row_info = String::new();
        for row in 0..4u32 {
            let y_start = row * 64;
            if y_start >= h {
                break;
            }
            let y_end = ((row + 1) * 64).min(h);
            let mut row_exact = 0u32;
            let mut row_total = 0u32;
            for y in y_start..y_end {
                for x in 0..w {
                    let idx = (y * w + x) as usize;
                    if idx < len {
                        row_total += 1;
                        if our_y[idx] == ref_y[idx] {
                            row_exact += 1;
                        }
                    }
                }
            }
            let pct = if row_total > 0 {
                100.0 * row_exact as f64 / row_total as f64
            } else {
                0.0
            };
            row_info.push_str(&format!(" R{row}:{pct:.0}%"));
        }

        eprintln!(
            "  Frame {fi:2}: PSNR={psnr:6.1}dB exact={exact}/{len} ({:4.1}%) max={max_diff:3}{row_info}",
            100.0 * exact as f64 / len as f64
        );
    }
}

#[cfg(feature = "backend-rust")]
mod hevc_video_conformance {
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .expect("HOME env var");
            let dir = home
                .join("tmp")
                .join(format!("heic-video-test-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("create ~/tmp test dir");
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct FlagStop(AtomicBool);
    impl heic::Stop for FlagStop {
        fn check(&self) -> Result<(), heic::StopReason> {
            if self.0.load(Ordering::Relaxed) {
                Err(heic::StopReason::Cancelled)
            } else {
                Ok(())
            }
        }
    }

    struct CountdownStop(AtomicUsize);
    impl heic::Stop for CountdownStop {
        fn check(&self) -> Result<(), heic::StopReason> {
            let cur = self.0.load(Ordering::Relaxed);
            if cur == 0 {
                Err(heic::StopReason::Cancelled)
            } else {
                self.0.store(cur - 1, Ordering::Relaxed);
                Ok(())
            }
        }
    }

    fn has_ffmpeg_x265() -> bool {
        Command::new("ffmpeg")
            .args(["-hide_banner", "-encoders"])
            .output()
            .is_ok_and(|o| {
                o.status.success() && String::from_utf8_lossy(&o.stdout).contains("libx265")
            })
    }

    fn gen_clip(
        dir: &Path,
        name: &str,
        size: &str,
        duration_sec: u32,
        x265_params: &str,
        pix_fmt: &str,
        vf: Option<&str>,
    ) -> (Vec<u8>, Vec<u8>) {
        let bit_path = dir.join(format!("{name}.265"));
        let yuv_path = dir.join(format!("{name}.yuv"));
        let mut src = format!("testsrc2=size={size}:rate=24:duration={duration_sec}");
        if let Some(filter) = vf {
            src.push(',');
            src.push_str(filter);
        }

        let st1 = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                &src,
                "-c:v",
                "libx265",
                "-x265-params",
                x265_params,
                "-pix_fmt",
                pix_fmt,
            ])
            .arg(&bit_path)
            .status()
            .expect("run ffmpeg encode");
        assert!(st1.success(), "ffmpeg encode failed for {name}");

        let st2 = Command::new("ffmpeg")
            .args(["-y", "-v", "error", "-i"])
            .arg(&bit_path)
            .args(["-f", "rawvideo", "-pix_fmt", pix_fmt])
            .arg(&yuv_path)
            .status()
            .expect("run ffmpeg decode");
        assert!(st2.success(), "ffmpeg decode failed for {name}");

        (
            std::fs::read(&bit_path).expect("read bitstream"),
            std::fs::read(&yuv_path).expect("read reference yuv"),
        )
    }

    fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
        let mut nals = Vec::new();
        let len = data.len();
        let find_start = |from: usize| -> Option<(usize, usize)> {
            let mut p = from;
            while p + 2 < len {
                if data[p] == 0 && data[p + 1] == 0 {
                    if data[p + 2] == 1 {
                        return Some((p, p + 3));
                    }
                    if p + 3 < len && data[p + 2] == 0 && data[p + 3] == 1 {
                        return Some((p, p + 4));
                    }
                }
                p += 1;
            }
            None
        };
        let Some((_, mut nal_start)) = find_start(0) else {
            return nals;
        };
        let mut i = nal_start;
        while let Some((next_sc, next_start)) = find_start(i) {
            let mut nal_end = next_sc;
            while nal_end > nal_start && data[nal_end - 1] == 0 {
                nal_end -= 1;
            }
            if nal_end > nal_start {
                nals.push(&data[nal_start..nal_end]);
            }
            nal_start = next_start;
            i = next_start;
        }
        let mut nal_end = len;
        while nal_end > nal_start && data[nal_end - 1] == 0 {
            nal_end -= 1;
        }
        if nal_end > nal_start {
            nals.push(&data[nal_start..nal_end]);
        }
        nals
    }

    fn assert_frames_byte_exact(
        label: &str,
        frames: &[heic::DecodedFrame],
        ref_yuv: &[u8],
        expected_frames: usize,
        w: usize,
        h: usize,
        bit_depth: u8,
    ) {
        assert_eq!(
            frames.len(),
            expected_frames,
            "{label}: frame count mismatch"
        );
        let bytes_per = if bit_depth > 8 { 2 } else { 1 };
        let cw = w.div_ceil(2);
        let ch = h.div_ceil(2);
        let y_bytes = w * h * bytes_per;
        let c_bytes = cw * ch * bytes_per;
        let frame_bytes = y_bytes + 2 * c_bytes;
        assert_eq!(
            ref_yuv.len(),
            expected_frames * frame_bytes,
            "{label}: ref YUV length mismatch"
        );

        for (fi, f) in frames.iter().enumerate() {
            assert_eq!(f.cropped_width() as usize, w, "{label} frame {fi} width");
            assert_eq!(f.cropped_height() as usize, h, "{label} frame {fi} height");
            assert_eq!(f.bit_depth, bit_depth, "{label} frame {fi} bit_depth");

            let base = fi * frame_bytes;
            let (sub_x, sub_y) = match f.chroma_format {
                1 => (2usize, 2usize),
                2 => (2, 1),
                _ => (1, 1),
            };
            struct PlaneCheck<'a> {
                name: &'a str,
                plane: &'a [u16],
                stride: usize,
                x0: usize,
                y0: usize,
                pw: usize,
                ph: usize,
                refp: &'a [u8],
            }
            let planes = [
                PlaneCheck {
                    name: "Y",
                    plane: &f.y_plane,
                    stride: f.y_stride(),
                    x0: f.crop_left as usize,
                    y0: f.crop_top as usize,
                    pw: w,
                    ph: h,
                    refp: &ref_yuv[base..base + y_bytes],
                },
                PlaneCheck {
                    name: "Cb",
                    plane: &f.cb_plane,
                    stride: f.c_stride(),
                    x0: f.crop_left as usize / sub_x,
                    y0: f.crop_top as usize / sub_y,
                    pw: cw,
                    ph: ch,
                    refp: &ref_yuv[base + y_bytes..base + y_bytes + c_bytes],
                },
                PlaneCheck {
                    name: "Cr",
                    plane: &f.cr_plane,
                    stride: f.c_stride(),
                    x0: f.crop_left as usize / sub_x,
                    y0: f.crop_top as usize / sub_y,
                    pw: cw,
                    ph: ch,
                    refp: &ref_yuv[base + y_bytes + c_bytes..base + frame_bytes],
                },
            ];
            for p in planes {
                for y in 0..p.ph {
                    for x in 0..p.pw {
                        let o = p.plane[(p.y0 + y) * p.stride + (p.x0 + x)];
                        let i = y * p.pw + x;
                        let e = if bytes_per == 2 {
                            u16::from_le_bytes([p.refp[2 * i], p.refp[2 * i + 1]])
                        } else {
                            u16::from(p.refp[i])
                        };
                        assert_eq!(
                            o, e,
                            "{label} frame {fi} {} mismatch at ({x},{y}): ours={o} ref={e}",
                            p.name
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn video_decoder_x265_byte_exact_profiles() {
        if !has_ffmpeg_x265() {
            eprintln!("SKIP: ffmpeg with libx265 not found in PATH");
            return;
        }
        let tmp = TempDir::new("profiles");
        struct ClipCase {
            name: &'static str,
            size: &'static str,
            dur: u32,
            params: &'static str,
            pix_fmt: &'static str,
            vf: Option<&'static str>,
            expected: usize,
            bd: u8,
        }
        let cases = [
            ClipCase {
                name: "all_intra",
                size: "320x180",
                dur: 1,
                params: "keyint=1:log-level=none",
                pix_fmt: "yuv420p",
                vf: None,
                expected: 24,
                bd: 8,
            },
            ClipCase {
                name: "p_ref1",
                size: "320x180",
                dur: 1,
                params: "bframes=0:ref=1:log-level=none",
                pix_fmt: "yuv420p",
                vf: None,
                expected: 24,
                bd: 8,
            },
            ClipCase {
                name: "p_ref2",
                size: "320x180",
                dur: 1,
                params: "bframes=0:ref=2:log-level=none",
                pix_fmt: "yuv420p",
                vf: None,
                expected: 24,
                bd: 8,
            },
            ClipCase {
                name: "p_ref3",
                size: "320x180",
                dur: 1,
                params: "bframes=0:ref=3:log-level=none",
                pix_fmt: "yuv420p",
                vf: None,
                expected: 24,
                bd: 8,
            },
            ClipCase {
                name: "b_default",
                size: "320x180",
                dur: 1,
                params: "log-level=none",
                pix_fmt: "yuv420p",
                vf: None,
                expected: 24,
                bd: 8,
            },
            ClipCase {
                name: "multi_idr_closed",
                size: "320x180",
                dur: 2,
                params: "keyint=16:min-keyint=16:scenecut=0:open-gop=0:log-level=none",
                pix_fmt: "yuv420p",
                vf: None,
                expected: 48,
                bd: 8,
            },
            ClipCase {
                name: "open_gop_cra",
                size: "320x180",
                dur: 2,
                params: "keyint=16:min-keyint=16:scenecut=0:log-level=none",
                pix_fmt: "yuv420p",
                vf: None,
                expected: 48,
                bd: 8,
            },
            ClipCase {
                name: "main10_b",
                size: "320x180",
                dur: 1,
                params: "log-level=none",
                pix_fmt: "yuv420p10le",
                vf: None,
                expected: 24,
                bd: 10,
            },
            ClipCase {
                name: "fade_wb8",
                size: "256x144",
                dur: 2,
                params: "bframes=4:ref=3:weightp=1:weightb=1:log-level=none",
                pix_fmt: "yuv420p",
                vf: Some("fade=t=in:st=0:d=1,fade=t=out:st=1:d=1"),
                expected: 48,
                bd: 8,
            },
            ClipCase {
                name: "fade_wb10",
                size: "256x144",
                dur: 2,
                params: "bframes=4:ref=3:weightp=1:weightb=1:log-level=none",
                pix_fmt: "yuv420p10le",
                vf: Some("fade=t=in:st=0:d=1,fade=t=out:st=1:d=1"),
                expected: 48,
                bd: 10,
            },
        ];

        let mut decoder = heic::VideoDecoder::new(16);
        for c in cases {
            let (w_str, h_str) = c.size.split_once('x').unwrap();
            let w: usize = w_str.parse().unwrap();
            let h: usize = h_str.parse().unwrap();
            let (bit, yuv) = gen_clip(&tmp.0, c.name, c.size, c.dur, c.params, c.pix_fmt, c.vf);
            let frames = decoder
                .decode_annex_b(&bit)
                .unwrap_or_else(|e| panic!("decode_annex_b failed for {}: {e}", c.name));
            assert_frames_byte_exact(c.name, &frames, &yuv, c.expected, w, h, c.bd);
        }
    }

    #[test]
    fn video_decoder_streaming_pts_flush_reset_and_cancel() {
        if !has_ffmpeg_x265() {
            eprintln!("SKIP: ffmpeg with libx265 not found in PATH");
            return;
        }
        let tmp = TempDir::new("streaming");
        let (bit, yuv) = gen_clip(
            &tmp.0,
            "stream_b",
            "320x180",
            1,
            "bframes=4:ref=3:log-level=none",
            "yuv420p",
            None,
        );
        let nals = split_annex_b(&bit);
        assert!(nals.len() > 24);

        let mut dec = heic::VideoDecoder::new(16);

        // Push partial stream, then reset() — must discard cleanly while keeping SPS/PPS.
        for nal in nals.iter().take(nals.len() / 2) {
            dec.push_nal(nal, 777, &heic::Unstoppable).unwrap();
        }
        dec.reset();
        assert!(dec.next_frame().is_none());

        // Push full stream via hvcC 4-byte length-prefixed push_access_unit with distinct tags.
        let mut emitted: Vec<heic::VideoFrame> = Vec::new();
        let mut vcl_count = 0u64;
        for nal in &nals {
            let nal_type = (nal[0] >> 1) & 0x3F;
            let is_vcl = matches!(nal_type, 0..=9 | 16..=21);
            let tag = if is_vcl {
                vcl_count += 1;
                10_000 + vcl_count
            } else {
                0
            };
            let mut hvcc = Vec::with_capacity(4 + nal.len());
            hvcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            hvcc.extend_from_slice(nal);
            dec.push_access_unit(&hvcc, Some(4), tag, &heic::Unstoppable)
                .unwrap();
            while let Some(vf) = dec.next_frame() {
                emitted.push(vf);
            }
        }
        // Before flush(), buffered tail pictures (including the last picture) must still be pending.
        assert!(
            emitted.len() < 24,
            "expected DPB reorder buffering before flush"
        );
        let tail = dec.flush().unwrap();
        assert!(!tail.is_empty(), "flush() must emit buffered tail pictures");
        emitted.extend(tail);
        assert_eq!(emitted.len(), 24);

        // Verify POCs are strictly 0..24 and every packet tag 10001..=10024 survived reordering.
        let pocs: Vec<i32> = emitted.iter().map(|v| v.poc).collect();
        assert_eq!(pocs, (0..24).collect::<Vec<_>>());
        let mut tags: Vec<u64> = emitted.iter().map(|v| v.tag).collect();
        tags.sort_unstable();
        assert_eq!(tags, (10_001..=10_024).collect::<Vec<_>>());

        let decoded: Vec<heic::DecodedFrame> =
            emitted.into_iter().map(|vf| (*vf.frame).clone()).collect();
        assert_frames_byte_exact("stream_b", &decoded, &yuv, 24, 320, 180, 8);

        // Pre-cancelled stop must fail immediately with Cancelled.
        let pre_cancel = FlagStop(AtomicBool::new(true));
        let err = dec
            .decode_annex_b_stop(&bit, &pre_cancel)
            .expect_err("pre-cancelled stop must fail");
        assert!(
            matches!(err.error(), heic::HevcError::Cancelled(_)),
            "expected Cancelled, got {err}"
        );

        // Mid-stream cancellation must stop cleanly inside decode loop.
        dec.reset();
        let mid_cancel = CountdownStop(AtomicUsize::new(5));
        let err = dec
            .decode_annex_b_stop(&bit, &mid_cancel)
            .expect_err("mid-stream stop must fail");
        assert!(
            matches!(err.error(), heic::HevcError::Cancelled(_)),
            "expected Cancelled, got {err}"
        );
    }
}
