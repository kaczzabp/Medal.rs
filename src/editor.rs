//! Cutting saved clips. Video is copied without re-encoding, so cuts fall on
//! keyframes. Times are in 100ns units, as Media Foundation uses them.

use crate::audio::SAMPLE_RATE;
use crate::encoder::{
    MediaFoundation, VIDEO_STREAM, add_audio_stream, create_writer, next_sample, open_reader,
    write_audio,
};
use anyhow::{Context, Result, bail};
use std::path::Path;
use windows::Win32::Media::MediaFoundation::*;

pub const SECOND: i64 = 10_000_000;
const AUDIO_STREAM: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;

/// Which parts of a clip are kept.
#[derive(Debug, Clone)]
pub struct Cuts {
    /// Piece boundaries: first is 0, last is the clip's length.
    marks: Vec<i64>,
    removed: Vec<bool>,
}

impl Cuts {
    pub fn new(duration: i64) -> Self {
        Self {
            marks: vec![0, duration],
            removed: vec![false],
        }
    }

    pub fn duration(&self) -> i64 {
        *self.marks.last().unwrap_or(&0)
    }

    /// Index of the piece containing `at`.
    pub fn piece_at(&self, at: i64) -> usize {
        self.marks[1..]
            .iter()
            .position(|&end| at < end)
            .unwrap_or(self.removed.len() - 1)
    }

    pub fn split(&mut self, at: i64) {
        if at <= 0 || at >= self.duration() || self.marks.contains(&at) {
            return;
        }
        let piece = self.piece_at(at);
        self.marks.insert(piece + 1, at);
        self.removed.insert(piece + 1, self.removed[piece]);
    }

    pub fn toggle(&mut self, at: i64) {
        let piece = self.piece_at(at);
        self.removed[piece] = !self.removed[piece];
    }

    /// `(start, end, removed)` of every piece.
    pub fn pieces(&self) -> impl Iterator<Item = (i64, i64, bool)> + '_ {
        self.marks
            .windows(2)
            .zip(&self.removed)
            .map(|(w, &removed)| (w[0], w[1], removed))
    }

    /// Kept ranges, with neighbouring pieces joined.
    pub fn kept(&self) -> Vec<(i64, i64)> {
        let mut out: Vec<(i64, i64)> = Vec::new();
        for (start, end, removed) in self.pieces() {
            match out.last_mut() {
                _ if removed => {}
                Some(last) if last.1 == start => last.1 = end,
                _ => out.push((start, end)),
            }
        }
        out
    }
}

/// Keyframe times and total length of a clip: the places it can be cut.
pub fn keyframes(path: &Path) -> Result<(Vec<i64>, i64)> {
    let _mf = MediaFoundation::start()?;
    let (mut frames, mut length) = (Vec::new(), 0);
    unsafe {
        let reader = open_reader(path)?;
        while let Some((time, sample)) = next_sample(&reader)? {
            if sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0 {
                frames.push(time);
            }
            length = length.max(time + sample.GetSampleDuration().unwrap_or(0));
        }
    }
    if frames.is_empty() {
        bail!("No video found in this clip");
    }
    frames.sort_unstable();
    Ok((frames, length))
}

/// Writes the `keep` ranges of `input`, joined, to `output`. Ranges must be in
/// order and start on keyframes. `output` may be `input` to replace it.
pub fn export(input: &Path, keep: &[(i64, i64)], output: &Path) -> Result<()> {
    if keep.is_empty() {
        bail!("Everything has been removed");
    }
    let _mf = MediaFoundation::start()?;
    let partial = output.with_extension("part");
    let result = write_cut(input, keep, &partial)
        .and_then(|()| std::fs::rename(&partial, output).context("Is the clip open elsewhere?"));
    if result.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    result
}

fn write_cut(input: &Path, keep: &[(i64, i64)], output: &Path) -> Result<()> {
    let audio = cut_audio(&read_audio(input)?, keep);
    unsafe {
        let video = open_reader(input)?.GetNativeMediaType(VIDEO_STREAM, 0)?;
        let writer = create_writer(output)?;
        let v = writer.AddStream(&video)?;
        writer.SetInputMediaType(v, &video, None)?;
        let a = if audio.is_empty() {
            None
        } else {
            Some(add_audio_stream(&writer)?)
        };
        writer.BeginWriting()?;

        let reader = open_reader(input)?;
        let mut audio_pos = 0;
        while let Some((time, sample)) = next_sample(&reader)? {
            // How much kept video comes before the piece holding this frame.
            let mut before = 0;
            let Some(&(start, _)) = keep.iter().find(|&&(start, end)| {
                let inside = time >= start && time < end;
                if !inside && time >= end {
                    before += end - start;
                }
                inside
            }) else {
                continue;
            };
            let shift = before - start;
            if let Some(a) = a {
                write_audio(&writer, a, &audio, &mut audio_pos, 0, time + shift)?;
            }
            sample.SetSampleTime(time + shift)?;
            if let Ok(dts) = sample.GetUINT64(&MFSampleExtension_DecodeTimestamp) {
                sample.SetUINT64(&MFSampleExtension_DecodeTimestamp, (dts as i64 + shift) as u64)?;
            }
            writer.WriteSample(v, &sample)?;
        }
        if let Some(a) = a {
            write_audio(&writer, a, &audio, &mut audio_pos, 0, i64::MAX)?;
        }
        writer.Finalize().context("Failed to finalize the edited clip")?;
    }
    Ok(())
}

/// Position of a time in interleaved stereo samples.
fn audio_index(time: i64) -> usize {
    (time.max(0) as i128 * SAMPLE_RATE as i128 / SECOND as i128) as usize * 2
}

fn cut_audio(audio: &[f32], keep: &[(i64, i64)]) -> Vec<f32> {
    if audio.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for &(start, end) in keep {
        let want = audio_index(end) - audio_index(start);
        let from = audio_index(start).min(audio.len());
        let to = audio_index(end).min(audio.len());
        out.extend_from_slice(&audio[from..to]);
        // Keep later pieces lined up if the sound ends before the picture.
        out.resize(out.len() + want - (to - from), 0.0);
    }
    out
}

/// A file's sound as 48kHz stereo, positioned on its timeline.
pub(crate) fn read_audio(path: &Path) -> Result<Vec<f32>> {
    let mut out: Vec<f32> = Vec::new();
    unsafe {
        let reader = open_reader(path)?;
        if reader.GetNativeMediaType(AUDIO_STREAM, 0).is_err() {
            return Ok(out);
        }
        let pcm = MFCreateMediaType()?;
        pcm.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        pcm.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)?;
        pcm.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, SAMPLE_RATE)?;
        pcm.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
        pcm.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 32)?;
        reader
            .SetCurrentMediaType(AUDIO_STREAM, None, &pcm)
            .context("Cannot decode this clip's audio")?;
        loop {
            let (mut flags, mut time, mut sample) = (0u32, 0i64, None);
            reader.ReadSample(
                AUDIO_STREAM,
                0,
                None,
                Some(&mut flags),
                Some(&mut time),
                Some(&mut sample),
            )?;
            if let Some(sample) = sample {
                let buffer = sample.ConvertToContiguousBuffer()?;
                let (mut data, mut len) = (std::ptr::null_mut(), 0u32);
                buffer.Lock(&mut data, None, Some(&mut len))?;
                let samples = std::slice::from_raw_parts(data as *const f32, len as usize / 4);
                let at = audio_index(time);
                if out.len() < at {
                    out.resize(at, 0.0);
                }
                out.extend_from_slice(samples);
                buffer.Unlock()?;
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::CapturedFrame;
    use crate::encoder::Recorder;
    use std::time::{Duration, Instant};

    #[test]
    fn removing_the_middle_keeps_both_ends() {
        let mut cuts = Cuts::new(100);
        cuts.split(30);
        cuts.split(60);
        cuts.split(60); // already split
        cuts.split(100); // the very end
        cuts.toggle(45);
        assert_eq!(cuts.kept(), vec![(0, 30), (60, 100)]);
        cuts.toggle(30);
        assert_eq!(cuts.kept(), vec![(0, 100)]);
    }

    #[test]
    fn export_removes_the_middle_and_can_replace() {
        // 6s: red, then green from 2s to 4s, then blue.
        let t0 = Instant::now();
        let mut rec = Recorder::new(30, 30, 4_000_000).unwrap();
        for i in 0..180u64 {
            let bgra = match i / 60 {
                0 => [0, 0, 255, 255],
                1 => [0, 255, 0, 255],
                _ => [255, 0, 0, 255],
            };
            let frame = CapturedFrame {
                width: 640,
                height: 360,
                nv12: false,
                data: bgra.repeat(640 * 360),
            };
            rec.push_frame(frame, t0 + Duration::from_millis(i * 1000 / 30))
                .unwrap();
            rec.push_output_audio(0, &[0.2; 3200], t0 + Duration::from_millis(i * 1000 / 30));
        }
        let path = std::env::temp_dir().join(format!("rm_edit_{}.mp4", std::process::id()));
        rec.snapshot(t0 + Duration::from_secs(6))
            .unwrap()
            .write(&path)
            .unwrap();

        let (frames, length) = keyframes(&path).unwrap();
        let widest = frames.windows(2).map(|w| w[1] - w[0]).max().unwrap();
        assert!(widest <= SECOND * 11 / 10, "cut points too far apart: {frames:?}");
        let near = |s: i64| *frames.iter().min_by_key(|&&k| (k - s * SECOND).abs()).unwrap();
        assert!((near(2) - 2 * SECOND).abs() < SECOND / 2, "{frames:?}");
        let mut cuts = Cuts::new(length);
        cuts.split(near(2));
        cuts.split(near(4));
        cuts.toggle(near(2));
        let expected: i64 = cuts.kept().iter().map(|(a, b)| b - a).sum();

        export(&path, &cuts.kept(), &path).unwrap();

        let (after, new_length) = keyframes(&path).unwrap();
        assert!((new_length - expected).abs() < SECOND / 10, "{new_length} {expected}");
        let images = crate::thumbnail::frames_at(&path, &after, 320).unwrap();
        let green = images
            .iter()
            .filter(|i| {
                let p = i.as_slice()[0];
                p.g > 200 && p.r < 60
            })
            .count();
        assert_eq!(green, 0, "removed part is still there");
        let sound = read_audio(&path).unwrap();
        assert!((sound.len() as i64 - audio_index(expected) as i64).abs() < 12_000);
        std::fs::remove_file(&path).unwrap();
    }
}
