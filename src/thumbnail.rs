use anyhow::{Context, Result};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use windows::Win32::Media::MediaFoundation::{
    IMFMediaBuffer, IMFSample, IMFSourceReader, MFCreateAttributes, MFCreateMediaType,
    MFCreateSourceReaderFromURL, MFMediaType_Video, MFShutdown, MFStartup, MFVideoFormat_RGB32,
    MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_VERSION, MFSTARTUP_FULL,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::core::HSTRING;

/// Reads the duration of an MP4 file in seconds from its `moov/mvhd` box.
/// Returns `None` if the file cannot be read or does not contain a valid `mvhd` box.
pub fn mp4_duration_secs(path: &Path) -> Option<f64> {
    let mut file = std::fs::File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    mp4_duration_from_reader(&mut file, file_len)
}

fn mp4_duration_from_reader<R: Read + Seek>(reader: &mut R, file_len: u64) -> Option<f64> {
    let (moov_start, moov_end) = find_box(reader, 0, file_len, b"moov")?;
    let (mvhd_start, mvhd_end) = find_box(reader, moov_start, moov_end, b"mvhd")?;
    let len = mvhd_end.saturating_sub(mvhd_start) as usize;
    if len < 20 || len > 4096 {
        return None;
    }
    reader.seek(SeekFrom::Start(mvhd_start)).ok()?;
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).ok()?;

    let version = buf[0];
    let (timescale, duration) = match version {
        0 if buf.len() >= 20 => {
            let ts = u32::from_be_bytes(buf[12..16].try_into().ok()?);
            let dur = u32::from_be_bytes(buf[16..20].try_into().ok()?) as u64;
            (ts, dur)
        }
        1 if buf.len() >= 32 => {
            let ts = u32::from_be_bytes(buf[20..24].try_into().ok()?);
            let dur = u64::from_be_bytes(buf[24..32].try_into().ok()?);
            (ts, dur)
        }
        _ => return None,
    };

    if timescale == 0 {
        return None;
    }
    Some(duration as f64 / timescale as f64)
}

fn find_box<R: Read + Seek>(
    reader: &mut R,
    start: u64,
    end: u64,
    target: &[u8; 4],
) -> Option<(u64, u64)> {
    let mut pos = start;
    let mut header = [0u8; 8];
    let mut ext = [0u8; 8];

    while pos + 8 <= end {
        reader.seek(SeekFrom::Start(pos)).ok()?;
        reader.read_exact(&mut header).ok()?;
        let size32 = u32::from_be_bytes(header[0..4].try_into().ok()?) as u64;
        let kind = &header[4..8];

        let (payload_start, box_end) = if size32 == 1 {
            if pos + 16 > end {
                return None;
            }
            reader.read_exact(&mut ext).ok()?;
            let size64 = u64::from_be_bytes(ext);
            if size64 < 16 {
                return None;
            }
            (pos + 16, pos.saturating_add(size64).min(end))
        } else if size32 == 0 {
            (pos + 8, end)
        } else {
            if size32 < 8 {
                return None;
            }
            (pos + 8, pos.saturating_add(size32).min(end))
        };

        if kind == target {
            return Some((payload_start, box_end));
        }
        if box_end <= pos {
            return None;
        }
        pos = box_end;
    }
    None
}

/// Extracts the first video frame from an MP4 file as a Slint `Image` (downscaled to max 320px wide).
/// Returns a dark placeholder image if extraction fails.
pub fn extract_thumbnail(path: &Path) -> Image {
    try_extract_thumbnail(path).unwrap_or_else(|_| placeholder_thumbnail())
}

fn placeholder_thumbnail() -> Image {
    let w = 320u32;
    let h = 180u32;
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    let pixels = buf.make_mut_slice();
    for (idx, p) in pixels.iter_mut().enumerate() {
        let y = (idx as u32) / w;
        let grad = 22 + ((y * 16) / h) as u8;
        *p = Rgba8Pixel {
            r: grad,
            g: grad + 2,
            b: grad + 10,
            a: 255,
        };
    }
    Image::from_rgba8(buf)
}

fn try_extract_thumbnail(path: &Path) -> Result<Image> {
    let frames = frames_at(path, &[0], 320)?;
    let frame = frames.into_iter().next().context("No video frame")?;
    Ok(Image::from_rgba8(frame))
}

/// Decodes the frame at each time (100ns units, ideally keyframes), downscaled
/// to at most `max_width`.
pub fn frames_at(
    path: &Path,
    times: &[i64],
    max_width: u32,
) -> Result<Vec<SharedPixelBuffer<Rgba8Pixel>>> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup failed")?;

        let res = (|| -> Result<Vec<SharedPixelBuffer<Rgba8Pixel>>> {
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 1)?;
            let attrs = attrs.context("MFCreateAttributes null")?;
            attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;

            let url = HSTRING::from(path.to_string_lossy().as_ref());
            let reader: IMFSourceReader =
                MFCreateSourceReaderFromURL(&url, Some(&attrs))
                    .context("Failed to open MP4 for thumbnail")?;

            let rgb_type = MFCreateMediaType()?;
            rgb_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            rgb_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            reader.SetCurrentMediaType(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                None,
                &rgb_type,
            )?;

            let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            let size_of = |t: windows::Win32::Media::MediaFoundation::IMFMediaType| -> Result<(u32, u32)> {
                let size = t.GetUINT64(&MF_MT_FRAME_SIZE)?;
                Ok(((size >> 32) as u32, size as u32))
            };
            // The picture's true size. Codecs may pad the frame (H.265 does), and
            // then the file records the area to show alongside it.
            let native = reader.GetNativeMediaType(stream, 0)?;
            let mut area = [0u8; 16];
            let (file_w, file_h) =
                match native.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area, None) {
                    Ok(()) => (
                        u32::from_le_bytes(area[8..12].try_into()?),
                        u32::from_le_bytes(area[12..16].try_into()?),
                    ),
                    Err(_) => size_of(native)?,
                };

            let mut frames = Vec::with_capacity(times.len());
            for &time in times {
            let position = windows::core::PROPVARIANT::from(time);
            reader.SetCurrentPosition(&windows::core::GUID::zeroed(), &position)?;
            let mut sample: Option<IMFSample> = None;
            for _ in 0..8 {
                let mut flags = 0u32;
                let mut s = None;
                reader.ReadSample(
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                    0,
                    None,
                    Some(&mut flags),
                    None,
                    Some(&mut s),
                )?;
                if s.is_some() {
                    sample = s;
                    break;
                }
            }

            let sample = sample.context("No video sample decoded")?;
            let buffer: IMFMediaBuffer = sample.ConvertToContiguousBuffer()?;
            let mut ptr = std::ptr::null_mut();
            let mut cur_len = 0u32;
            buffer.Lock(&mut ptr, None, Some(&mut cur_len))?;

            let slice = std::slice::from_raw_parts(ptr as *const u8, cur_len as usize);

            // Read after decoding: the decoder settles its buffer size then.
            let (src_w, src_h) = size_of(reader.GetCurrentMediaType(stream)?)?;
            if src_w == 0 || src_h == 0 {
                anyhow::bail!("Invalid video dimensions");
            }
            let (view_w, view_h) = (file_w.clamp(1, src_w), file_h.clamp(1, src_h));
            let expected = (src_w * src_h * 4) as usize;

            // Downscale to 320px wide for fast UI rendering
            let dst_w = max_width.min(view_w);
            let dst_h = ((view_h as f32 * dst_w as f32) / view_w as f32).round().max(1.0) as u32;
            let mut out = SharedPixelBuffer::<Rgba8Pixel>::new(dst_w, dst_h);
            let dst_pixels = out.make_mut_slice();

            if slice.len() >= expected {
                for dy in 0..dst_h {
                    let sy = (dy * view_h) / dst_h;
                    for dx in 0..dst_w {
                        let sx = (dx * view_w) / dst_w;
                        let off = ((sy * src_w + sx) * 4) as usize;
                        // RGB32 in MF is BGRA in memory
                        dst_pixels[(dy * dst_w + dx) as usize] = Rgba8Pixel {
                            r: slice[off + 2],
                            g: slice[off + 1],
                            b: slice[off],
                            a: 255,
                        };
                    }
                }
            }

            buffer.Unlock()?;
            frames.push(out);
            }
            Ok(frames)
        })();

        let _ = MFShutdown();
        res
    }
}

#[cfg(test)]
mod tests {
    use super::mp4_duration_from_reader;
    use std::io::Cursor;

    fn make_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn parses_mvhd_v0_after_mdat() {
        let mut mvhd_payload = vec![0u8; 20];
        mvhd_payload[0] = 0; // version 0
        mvhd_payload[12..16].copy_from_slice(&1000u32.to_be_bytes()); // timescale = 1000
        mvhd_payload[16..20].copy_from_slice(&23450u32.to_be_bytes()); // duration = 23.45s
        let mvhd = make_box(b"mvhd", &mvhd_payload);
        let moov = make_box(b"moov", &mvhd);
        let mdat = make_box(b"mdat", &[1, 2, 3, 4]);

        let mut file = Vec::new();
        file.extend_from_slice(&mdat);
        file.extend_from_slice(&moov);
        let len = file.len() as u64;
        let dur = mp4_duration_from_reader(&mut Cursor::new(file), len).unwrap();
        assert!((dur - 23.45).abs() < 1e-6);
    }

    #[test]
    fn parses_mvhd_v1() {
        let mut mvhd_payload = vec![0u8; 32];
        mvhd_payload[0] = 1; // version 1
        mvhd_payload[20..24].copy_from_slice(&600u32.to_be_bytes()); // timescale = 600
        mvhd_payload[24..32].copy_from_slice(&3600u64.to_be_bytes()); // duration = 6.0s
        let mvhd = make_box(b"mvhd", &mvhd_payload);
        let moov = make_box(b"moov", &mvhd);
        let len = moov.len() as u64;
        let dur = mp4_duration_from_reader(&mut Cursor::new(moov), len).unwrap();
        assert!((dur - 6.0).abs() < 1e-6);
    }
}
