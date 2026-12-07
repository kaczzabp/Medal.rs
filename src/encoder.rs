//! Replay buffer that compresses video while recording.
//!
//! Frames go straight into the H.264 encoder and out to short MP4 segments in a
//! temp folder, so memory use does not grow with clip length. Saving joins the
//! newest segments without re-encoding and encodes the audio alongside.

use crate::audio::{AudioTrack, SAMPLE_RATE, mix_tracks};
use crate::capture::CapturedFrame;
use anyhow::{Context, Result, bail};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::{GUID, HSTRING};

const SEGMENT_LEN: Duration = Duration::from_secs(5);
/// A still screen produces no frames, so the last one is repeated this often.
const REPEAT_AFTER: Duration = Duration::from_millis(500);
pub(crate) const VIDEO_STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// Initializes COM and Media Foundation on the calling thread until dropped.
pub(crate) struct MediaFoundation;

impl MediaFoundation {
    pub(crate) fn start() -> Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup failed")?;
        }
        Ok(Self)
    }
}

impl Drop for MediaFoundation {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

/// How the video is encoded.
#[derive(Debug, Clone)]
pub struct VideoSettings {
    /// Recorded height; 0 keeps the screen's. Never scales up.
    pub height: u32,
    pub codec: String,
    pub hardware: bool,
}

impl Default for VideoSettings {
    fn default() -> Self {
        Self {
            height: 0,
            codec: "h264".to_string(),
            hardware: true,
        }
    }
}

fn codec_guid(codec: &str) -> GUID {
    match codec {
        "hevc" => MFVideoFormat_HEVC,
        "av1" => MFVideoFormat_AV1,
        _ => MFVideoFormat_H264,
    }
}

/// Size to encode a `width`x`height` screen at, keeping its shape. Even numbers.
pub(crate) fn output_size(width: u32, height: u32, wanted: u32) -> (u32, u32) {
    if wanted == 0 || wanted >= height {
        return (width, height);
    }
    let scaled = (width as u64 * wanted as u64 / height as u64) as u32;
    (scaled & !1, wanted & !1)
}

/// A finished piece of video. Its file is removed once nothing refers to it.
struct Segment {
    path: PathBuf,
    start: Instant,
    end: Instant,
}

impl Drop for Segment {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

struct OpenSegment {
    writer: IMFSinkWriter,
    stream: u32,
    path: PathBuf,
    start: Instant,
}

pub struct Recorder {
    window: Duration,
    video: VideoSettings,
    fps: u32,
    bitrate_bps: u32,
    dir: PathBuf,
    next_id: u64,
    size: (u32, u32),
    nv12: bool,
    open: Option<OpenSegment>,
    /// Newest frame, written once the next one tells us how long it lasted.
    pending: Option<(Instant, CapturedFrame)>,
    closed: VecDeque<Arc<Segment>>,
    /// One per recorded output device.
    outputs: Vec<AudioTrack>,
    mic_audio: AudioTrack,
    // Last field: everything above must be released before MFShutdown.
    _mf: MediaFoundation,
}

impl Recorder {
    pub fn new(clip_duration_secs: u32, fps: u32, bitrate_bps: u32) -> Result<Self> {
        let mf = MediaFoundation::start()?;
        let window = Duration::from_secs(clip_duration_secs.max(1) as u64);
        let root = std::env::temp_dir().join("rust_medal_buffer");
        std::fs::create_dir_all(&root)?;
        remove_stale_segments(&root);
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = root.join(format!("{}_{unique}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        Ok(Self {
            window,
            fps: fps.max(1),
            bitrate_bps,
            dir,
            next_id: 0,
            size: (0, 0),
            nv12: false,
            open: None,
            pending: None,
            closed: VecDeque::new(),
            video: VideoSettings::default(),
            outputs: Vec::new(),
            mic_audio: AudioTrack::new(window + SEGMENT_LEN),
            _mf: mf,
        })
    }

    pub fn with_video(mut self, video: VideoSettings) -> Self {
        self.video = video;
        self
    }

    pub fn push_frame(&mut self, frame: CapturedFrame, at: Instant) -> Result<()> {
        // H.264 needs even dimensions.
        let size = (frame.width & !1, frame.height & !1);
        if size != self.size || frame.nv12 != self.nv12 {
            // Segments of different sizes cannot be joined.
            self.open = None;
            self.pending = None;
            self.closed.clear();
            self.size = size;
            self.nv12 = frame.nv12;
        }
        self.write_pending(at)?;
        if self
            .open
            .as_ref()
            .is_some_and(|s| at.saturating_duration_since(s.start) >= SEGMENT_LEN)
        {
            self.close_segment(at)?;
        }
        if self.open.is_none() {
            self.open = Some(self.open_segment(at)?);
        }
        self.pending = Some((at, frame));
        Ok(())
    }

    /// Call regularly so that a still screen keeps producing video.
    pub fn tick(&mut self, now: Instant) -> Result<()> {
        match &self.pending {
            Some((at, frame)) if now.saturating_duration_since(*at) >= REPEAT_AFTER => {
                let copy = duplicate(frame);
                self.push_frame(copy, now)
            }
            _ => Ok(()),
        }
    }

    pub fn push_output_audio(&mut self, device: usize, samples: &[f32], at: Instant) {
        let keep = self.window + SEGMENT_LEN;
        while self.outputs.len() <= device {
            self.outputs.push(AudioTrack::new(keep));
        }
        self.outputs[device].push(samples, at);
    }

    pub fn push_mic_audio(&mut self, samples: &[f32], at: Instant) {
        self.mic_audio.push(samples, at);
    }

    /// Freezes the last `clip_duration_secs` ending at `now`. The returned job
    /// writes the file and can run on another thread while recording goes on.
    pub fn snapshot(&mut self, now: Instant) -> Result<ClipJob> {
        let last = self.pending.as_ref().map(|(_, f)| duplicate(f));
        self.write_pending(now)?;
        self.close_segment(now)?;
        // A still screen must carry on into the next segment.
        if let Some(frame) = last {
            self.push_frame(frame, now)?;
        }
        let first = self.closed.front().context("Nothing recorded yet")?;
        let from = now
            .checked_sub(self.window)
            .map_or(first.start, |t| t.max(first.start));
        let segments: Vec<_> = self
            .closed
            .iter()
            .filter(|s| s.end > from)
            .cloned()
            .collect();
        Ok(ClipJob {
            segments,
            from,
            audio: mix_tracks(
                self.outputs.iter().chain([&self.mic_audio]),
                from,
                now,
            ),
        })
    }

    fn write_pending(&mut self, until: Instant) -> Result<()> {
        let Some((at, frame)) = self.pending.take() else {
            return Ok(());
        };
        let Some(open) = self.open.as_ref() else {
            return Ok(());
        };
        let (width, height) = self.size;
        let (row, src_row, rows) = if frame.nv12 {
            (width as usize, frame.width as usize, height as usize * 3 / 2)
        } else {
            (width as usize * 4, frame.width as usize * 4, height as usize)
        };
        let len = row * rows;
        unsafe {
            let buffer = MFCreateMemoryBuffer(len as u32)?;
            let mut dst = std::ptr::null_mut();
            buffer.Lock(&mut dst, None, None)?;
            let dst_slice = std::slice::from_raw_parts_mut(dst, len);
            for (d, s) in dst_slice
                .chunks_exact_mut(row)
                .zip(frame.data.chunks_exact(src_row))
            {
                d.copy_from_slice(&s[..row]);
            }
            buffer.Unlock()?;
            buffer.SetCurrentLength(len as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(ticks(at.saturating_duration_since(open.start)))?;
            sample.SetSampleDuration(ticks(until.saturating_duration_since(at)).max(1))?;
            open.writer.WriteSample(open.stream, &sample)?;
        }
        Ok(())
    }

    fn open_segment(&mut self, start: Instant) -> Result<OpenSegment> {
        match self.try_open_segment(start) {
            Err(e) if self.video.codec != "h264" || !self.video.hardware => {
                // This PC cannot encode that choice; record rather than fail.
                tracing::warn!("{} unavailable ({e:#}); using H.264", self.video.codec);
                self.video.codec = "h264".to_string();
                self.video.hardware = true;
                self.try_open_segment(start)
            }
            other => other,
        }
    }

    fn try_open_segment(&mut self, start: Instant) -> Result<OpenSegment> {
        let path = self.dir.join(format!("{}.mp4", self.next_id));
        self.next_id += 1;
        let (width, height) = self.size;
        let (out_w, out_h) = output_size(width, height, self.video.height);
        unsafe {
            let writer = create_writer_with(&path, self.video.hardware)?;
            let out = video_type(&codec_guid(&self.video.codec), out_w, out_h, self.fps)?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, self.bitrate_bps)?;
            // A keyframe every second lets a saved clip start close to the window.
            out.SetUINT32(&MF_MT_MAX_KEYFRAME_SPACING, self.fps)?;
            let input = if self.nv12 {
                let t = video_type(&MFVideoFormat_NV12, width, height, self.fps)?;
                t.SetUINT32(&MF_MT_DEFAULT_STRIDE, width)?;
                // How the GPU converted it, so players show the same colours.
                for t in [&t, &out] {
                    t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
                    t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
                }
                t
            } else {
                let t = video_type(&MFVideoFormat_RGB32, width, height, self.fps)?;
                // Positive stride = top-down rows. RGB defaults to bottom-up.
                t.SetUINT32(&MF_MT_DEFAULT_STRIDE, width * 4)?;
                t
            };
            let stream = writer.AddStream(&out)?;
            // Some encoders only honour the keyframe interval when it is given here.
            let mut settings = None;
            MFCreateAttributes(&mut settings, 1)?;
            let settings = settings.context("MFCreateAttributes returned null")?;
            settings.SetUINT32(&CODECAPI_AVEncMPVGOPSize, self.fps)?;
            writer.SetInputMediaType(stream, &input, &settings)?;
            writer.BeginWriting()?;
            Ok(OpenSegment {
                writer,
                stream,
                path,
                start,
            })
        }
    }

    fn close_segment(&mut self, end: Instant) -> Result<()> {
        let Some(open) = self.open.take() else {
            return Ok(());
        };
        let segment = Segment {
            path: open.path,
            start: open.start,
            end,
        };
        unsafe {
            open.writer
                .Finalize()
                .context("Failed to finalize segment")?
        };
        self.closed.push_back(Arc::new(segment));
        while self
            .closed
            .front()
            .is_some_and(|s| end.saturating_duration_since(s.end) >= self.window)
        {
            self.closed.pop_front();
        }
        Ok(())
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if let Some(open) = self.open.take() {
            let path = open.path.clone();
            drop(open);
            let _ = std::fs::remove_file(path);
        }
        self.closed.clear();
        let _ = std::fs::remove_dir(&self.dir);
    }
}

/// Everything needed to write one clip.
pub struct ClipJob {
    segments: Vec<Arc<Segment>>,
    from: Instant,
    audio: Vec<f32>,
}

impl ClipJob {
    pub fn write(self, output: &Path) -> Result<()> {
        let _mf = MediaFoundation::start()?;
        if let Some(parent) = output.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // The library lists *.mp4, so only give the file that name once complete.
        let partial = output.with_extension("part");
        let result = self
            .mux(&partial)
            .and_then(|()| std::fs::rename(&partial, output).context("Failed to rename clip"));
        if result.is_err() {
            let _ = std::fs::remove_file(&partial);
        }
        result
    }

    fn mux(&self, output: &Path) -> Result<()> {
        let Some(first) = self.segments.first() else {
            bail!("Nothing recorded yet");
        };
        let wanted = ticks(self.from.saturating_duration_since(first.start));
        unsafe {
            // Start on the last keyframe at or before the window opens.
            let reader = open_reader(&first.path)?;
            let mut cut = 0i64;
            while let Some((time, sample)) = next_sample(&reader)? {
                if time > wanted {
                    break;
                }
                if sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0 {
                    cut = time;
                }
            }

            let video = open_reader(&first.path)?.GetNativeMediaType(VIDEO_STREAM, 0)?;
            let writer = create_writer(output)?;
            let v = writer.AddStream(&video)?;
            writer.SetInputMediaType(v, &video, None)?;
            let audio_stream = if self.audio.is_empty() {
                None
            } else {
                Some(add_audio_stream(&writer)?)
            };
            writer.BeginWriting()?;

            // The video may start up to a second early; audio is delayed to match.
            let audio_delay = (wanted - cut).max(0);
            let mut audio_pos = 0usize;
            for segment in &self.segments {
                let offset = ticks(segment.start.saturating_duration_since(first.start)) - cut;
                let reader = open_reader(&segment.path)?;
                while let Some((time, sample)) = next_sample(&reader)? {
                    let out_time = time + offset;
                    if out_time < 0 {
                        continue;
                    }
                    if let Some(a) = audio_stream {
                        write_audio(&writer, a, &self.audio, &mut audio_pos, audio_delay, out_time)?;
                    }
                    sample.SetSampleTime(out_time)?;
                    if let Ok(dts) = sample.GetUINT64(&MFSampleExtension_DecodeTimestamp) {
                        let moved = (dts as i64 + offset) as u64;
                        sample.SetUINT64(&MFSampleExtension_DecodeTimestamp, moved)?;
                    }
                    writer.WriteSample(v, &sample)?;
                }
            }
            if let Some(a) = audio_stream {
                write_audio(&writer, a, &self.audio, &mut audio_pos, audio_delay, i64::MAX)?;
            }
            writer.Finalize().context("Failed to finalize clip")?;
        }
        Ok(())
    }
}

/// Writes audio in 100ms pieces up to `until`, keeping the streams interleaved.
pub(crate) fn write_audio(
    writer: &IMFSinkWriter,
    stream: u32,
    audio: &[f32],
    pos: &mut usize,
    delay: i64,
    until: i64,
) -> Result<()> {
    let rate = SAMPLE_RATE as i64;
    let chunk = SAMPLE_RATE as usize / 10 * 2;
    while *pos < audio.len() {
        let time = delay + (*pos as i64 / 2) * 10_000_000 / rate;
        if time > until {
            break;
        }
        let piece = &audio[*pos..(*pos + chunk).min(audio.len())];
        let len = std::mem::size_of_val(piece);
        unsafe {
            let buffer = MFCreateMemoryBuffer(len as u32)?;
            let mut dst = std::ptr::null_mut();
            buffer.Lock(&mut dst, None, None)?;
            std::ptr::copy_nonoverlapping(piece.as_ptr() as *const u8, dst, len);
            buffer.Unlock()?;
            buffer.SetCurrentLength(len as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration((piece.len() as i64 / 2) * 10_000_000 / rate)?;
            writer.WriteSample(stream, &sample)?;
        }
        *pos += piece.len();
    }
    Ok(())
}

fn duplicate(frame: &CapturedFrame) -> CapturedFrame {
    CapturedFrame {
        width: frame.width,
        height: frame.height,
        nv12: frame.nv12,
        data: frame.data.clone(),
    }
}

fn ticks(d: Duration) -> i64 {
    (d.as_nanos() / 100) as i64
}

/// Removes segments left behind by a run that was closed or crashed.
fn remove_stale_segments(root: &Path) {
    let Ok(dirs) = std::fs::read_dir(root) else {
        return;
    };
    for dir in dirs.flatten() {
        let newest = std::fs::read_dir(dir.path())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|f| f.metadata().ok()?.modified().ok())
            .max()
            .or_else(|| dir.metadata().ok()?.modified().ok());
        // A running instance writes every few seconds.
        if newest.is_some_and(|t| t.elapsed().is_ok_and(|age| age > Duration::from_secs(900))) {
            let _ = std::fs::remove_dir_all(dir.path());
        }
    }
}

pub(crate) unsafe fn create_writer(path: &Path) -> Result<IMFSinkWriter> {
    unsafe { create_writer_with(path, true) }
}

unsafe fn create_writer_with(path: &Path, hardware: bool) -> Result<IMFSinkWriter> {
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 2)?;
        let attrs = attrs.context("MFCreateAttributes returned null")?;
        attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, hardware as u32)?;
        // A clip being written does not end in .mp4, so name the container.
        attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
        let url = HSTRING::from(path.to_string_lossy().as_ref());
        MFCreateSinkWriterFromURL(&url, None, Some(&attrs)).context("Failed to create MF SinkWriter")
    }
}

unsafe fn video_type(subtype: &GUID, width: u32, height: u32, fps: u32) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, ((width as u64) << 32) | height as u64)?;
        t.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1)?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        Ok(t)
    }
}

/// AAC output fed with 48kHz stereo float.
pub(crate) unsafe fn add_audio_stream(writer: &IMFSinkWriter) -> Result<u32> {
    unsafe {
        let audio_type = |subtype: &GUID, bits: u32| -> Result<IMFMediaType> {
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
            t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, SAMPLE_RATE)?;
            t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, bits)?;
            Ok(t)
        };
        let aac = audio_type(&MFAudioFormat_AAC, 16)?;
        aac.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000)?; // 192 kbps
        let stream = writer.AddStream(&aac)?;
        let pcm = audio_type(&MFAudioFormat_Float, 32)?;
        pcm.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 8)?;
        pcm.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, SAMPLE_RATE * 8)?;
        writer.SetInputMediaType(stream, &pcm, None)?;
        Ok(stream)
    }
}

pub(crate) unsafe fn open_reader(path: &Path) -> Result<IMFSourceReader> {
    let url = HSTRING::from(path.to_string_lossy().as_ref());
    unsafe { MFCreateSourceReaderFromURL(&url, None).context("Failed to open segment") }
}

/// Next compressed video sample and its time, or `None` at the end.
pub(crate) unsafe fn next_sample(reader: &IMFSourceReader) -> Result<Option<(i64, IMFSample)>> {
    loop {
        let (mut flags, mut time, mut sample) = (0u32, 0i64, None);
        unsafe {
            reader.ReadSample(
                VIDEO_STREAM,
                0,
                None,
                Some(&mut flags),
                Some(&mut time),
                Some(&mut sample),
            )?;
        }
        if let Some(sample) = sample {
            return Ok(Some((time, sample)));
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            return Ok(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Top half red, bottom half blue (BGRA, top-down like DXGI).
    fn frame(width: u32, height: u32) -> CapturedFrame {
        let mut data = vec![0u8; (width * height * 4) as usize];
        for (i, p) in data.chunks_mut(4).enumerate() {
            let top = (i as u32 / width) < height / 2;
            p.copy_from_slice(if top {
                &[0, 0, 255, 255]
            } else {
                &[255, 0, 0, 255]
            });
        }
        CapturedFrame {
            width,
            height,
            nv12: false,
            data,
        }
    }

    fn save_and_check(rec: &mut Recorder, now: Instant, name: &str) -> f64 {
        let out = std::env::temp_dir().join(format!("rm_{name}_{}.mp4", std::process::id()));
        rec.snapshot(now).unwrap().write(&out).unwrap();
        let duration = crate::thumbnail::mp4_duration_secs(&out).unwrap();
        let img = crate::thumbnail::extract_thumbnail(&out)
            .to_rgba8()
            .unwrap();
        let _ = std::fs::remove_file(&out);
        let (iw, ih) = (img.width() as usize, img.height() as usize);
        let top = img.as_slice()[(ih / 4) * iw + iw / 2];
        assert!(top.r > 200 && top.b < 60, "top pixel was {top:?}");
        duration
    }

    #[test]
    fn saves_the_last_window_across_segments() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut rec = Recorder::new(8, 30, 4_000_000).unwrap();
        for i in 0..600u64 {
            rec.push_frame(frame(640, 360), at(i * 1000 / 30)).unwrap();
            rec.push_output_audio(0, &[0.1; 3200], at(i * 1000 / 30));
        }
        let duration = save_and_check(&mut rec, at(20_000), "window");
        assert!((7.8..=9.2).contains(&duration), "duration was {duration}");
        assert!(rec.closed.len() <= 3, "kept {} segments", rec.closed.len());

        // Recording carries on after a save.
        rec.push_frame(frame(640, 360), at(20_100)).unwrap();
        save_and_check(&mut rec, at(21_000), "again");
    }

    #[test]
    fn every_codec_records_scales_and_can_be_cut() {
        for codec in ["h264", "hevc", "av1"] {
            let t0 = Instant::now();
            let mut rec = Recorder::new(15, 30, 4_000_000)
                .unwrap()
                .with_video(VideoSettings {
                    height: 360,
                    codec: codec.to_string(),
                    hardware: true,
                });
            for i in 0..90u64 {
                rec.push_frame(frame(1280, 720), t0 + Duration::from_millis(i * 1000 / 30))
                    .unwrap();
            }
            let path = std::env::temp_dir().join(format!("rm_{codec}_{}.mp4", std::process::id()));
            rec.snapshot(t0 + Duration::from_secs(3))
                .unwrap()
                .write(&path)
                .unwrap();
            let (keys, length) = crate::editor::keyframes(&path).unwrap();
            crate::editor::export(&path, &[(keys[1], length)], &path).unwrap();
            let image = &crate::thumbnail::frames_at(&path, &[0], 4000).unwrap()[0];
            assert_eq!((image.width(), image.height()), (640, 360), "{codec}");
            std::fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn still_screen_lasts_as_long_as_it_was_shown() {
        let t0 = Instant::now();
        let mut rec = Recorder::new(15, 30, 4_000_000).unwrap();
        rec.push_frame(frame(640, 360), t0).unwrap();
        for i in 1..=30 {
            rec.tick(t0 + Duration::from_millis(i * 100)).unwrap();
        }
        let duration = save_and_check(&mut rec, t0 + Duration::from_secs(3), "still");
        assert!((duration - 3.0).abs() < 0.2, "duration was {duration}");
    }
}
