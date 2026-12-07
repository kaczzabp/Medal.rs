use anyhow::{Context, Result};
use nnnoiseless::DenoiseState;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoTaskMemFree, STGM_READ};
use windows::core::HSTRING;
use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE,
    EDataFlow, PlaySoundW, SND_ASYNC, SND_FILENAME, SND_MEMORY, SND_SYNC,
    IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX,
    eCapture, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};

/// Everything is captured as 48kHz stereo 32-bit float.
pub const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: usize = 2;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;

/// One WASAPI endpoint. Windows converts whatever the device uses to our format.
struct Endpoint {
    capture_client: IAudioCaptureClient,
    _audio_client: IAudioClient,
}

impl Endpoint {
    fn open(flow: EDataFlow, flags: u32, id: Option<&str>) -> Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .context("Failed to create MMDeviceEnumerator")?;
            // A chosen device that has been unplugged falls back to the default.
            let chosen = id.and_then(|id| enumerator.GetDevice(&HSTRING::from(id)).ok());
            let device = match chosen {
                Some(device) => device,
                None => enumerator
                    .GetDefaultAudioEndpoint(flow, eConsole)
                    .context("Failed to get default audio endpoint")?,
            };
            let audio_client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .context("Failed to activate IAudioClient")?;
            let block = (CHANNELS * 4) as u16;
            let format = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
                nChannels: CHANNELS as u16,
                nSamplesPerSec: SAMPLE_RATE,
                nAvgBytesPerSec: SAMPLE_RATE * block as u32,
                nBlockAlign: block,
                wBitsPerSample: 32,
                cbSize: 0,
            };
            // 500ms buffer so a busy moment does not drop audio.
            audio_client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    5_000_000,
                    0,
                    &format,
                    None,
                )
                .context("Failed to initialize WASAPI capture")?;
            let capture_client: IAudioCaptureClient = audio_client
                .GetService()
                .context("Failed to get IAudioCaptureClient")?;
            audio_client
                .Start()
                .context("Failed to start audio client")?;
            Ok(Self {
                capture_client,
                _audio_client: audio_client,
            })
        }
    }

    fn read(&self, out: &mut Vec<f32>) -> Result<()> {
        unsafe {
            while self.capture_client.GetNextPacketSize()? != 0 {
                let mut data_ptr = std::ptr::null_mut();
                let mut num_frames = 0u32;
                let mut flags = 0u32;
                self.capture_client.GetBuffer(
                    &mut data_ptr,
                    &mut num_frames,
                    &mut flags,
                    None,
                    None,
                )?;
                let count = num_frames as usize * CHANNELS;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data_ptr.is_null() {
                    out.resize(out.len() + count, 0.0);
                } else {
                    out.extend_from_slice(std::slice::from_raw_parts(
                        data_ptr as *const f32,
                        count,
                    ));
                }
                self.capture_client.ReleaseBuffer(num_frames)?;
            }
        }
        Ok(())
    }
}

/// Captures what an output device plays, via WASAPI loopback.
pub struct WasapiLoopback(Endpoint);

impl WasapiLoopback {
    /// `None` is the Windows default device.
    pub fn new(id: Option<&str>) -> Result<Self> {
        Endpoint::open(eRender, AUDCLNT_STREAMFLAGS_LOOPBACK, id).map(Self)
    }

    pub fn read_packets(&self, out: &mut Vec<f32>) -> Result<()> {
        self.0.read(out)
    }
}

/// Captures microphone input via WASAPI (`eCapture`).
pub struct WasapiMic(Endpoint);

impl WasapiMic {
    pub fn new(id: Option<&str>) -> Result<Self> {
        Endpoint::open(eCapture, 0, id).map(Self)
    }

    pub fn read_packets(&self, out: &mut Vec<f32>) -> Result<()> {
        self.0.read(out)
    }
}

#[derive(Debug, Clone)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
}

pub fn output_devices() -> Vec<AudioDevice> {
    list_devices(eRender).unwrap_or_default()
}

pub fn input_devices() -> Vec<AudioDevice> {
    list_devices(eCapture).unwrap_or_default()
}

fn list_devices(flow: EDataFlow) -> Result<Vec<AudioDevice>> {
    unsafe {
        // Apartment threaded: this also runs on the UI thread.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let found = enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
        let mut devices = Vec::new();
        for i in 0..found.GetCount()? {
            let device = found.Item(i)?;
            let raw = device.GetId()?;
            let id = raw.to_string()?;
            CoTaskMemFree(Some(raw.0 as *const _));
            let name = device
                .OpenPropertyStore(STGM_READ)?
                .GetValue(&PKEY_Device_FriendlyName)?
                .to_string();
            devices.push(AudioDevice { id, name });
        }
        Ok(devices)
    }
}

/// RNNoise-based background noise removal for the microphone.
pub struct Denoiser {
    state: Box<DenoiseState<'static>>,
    /// Mono samples waiting for a full block.
    pending: Vec<f32>,
}

impl Default for Denoiser {
    fn default() -> Self {
        Self {
            state: DenoiseState::new(),
            pending: Vec::new(),
        }
    }
}

impl Denoiser {
    /// Takes stereo, returns the cleaned stereo that is ready (10ms blocks).
    pub fn process(&mut self, stereo: &[f32]) -> Vec<f32> {
        // RNNoise works on mono in the 16-bit range.
        self.pending.extend(
            stereo
                .chunks_exact(CHANNELS)
                .map(|s| (s[0] + s[1]) * 0.5 * 32767.0),
        );
        let mut out = Vec::new();
        let mut clean = [0.0f32; DenoiseState::FRAME_SIZE];
        let mut used = 0;
        while self.pending.len() - used >= DenoiseState::FRAME_SIZE {
            let block = &self.pending[used..used + DenoiseState::FRAME_SIZE];
            self.state.process_frame(&mut clean, block);
            for s in clean {
                let s = (s / 32767.0).clamp(-1.0, 1.0);
                out.extend([s, s]);
            }
            used += DenoiseState::FRAME_SIZE;
        }
        self.pending.drain(..used);
        out
    }
}

/// Records the microphone for `length`, reporting loudness (0..1) as it goes,
/// then plays the recording back. Blocks until playback ends.
pub fn mic_test(
    id: Option<&str>,
    gain: f32,
    suppress: bool,
    length: Duration,
    mut level: impl FnMut(f32),
) -> Result<()> {
    let mic = WasapiMic::new(id)?;
    let mut denoiser = suppress.then(Denoiser::default);
    let mut recorded: Vec<f32> = Vec::new();
    let start = Instant::now();
    while start.elapsed() < length {
        std::thread::sleep(Duration::from_millis(50));
        let mut samples = Vec::new();
        mic.read_packets(&mut samples)?;
        if let Some(d) = denoiser.as_mut() {
            samples = d.process(&samples);
        }
        samples.iter_mut().for_each(|s| *s = (*s * gain).clamp(-1.0, 1.0));
        level(samples.iter().fold(0.0f32, |max, s| max.max(s.abs())));
        recorded.extend(samples);
    }
    level(0.0);
    let path = std::env::temp_dir().join("rust_medal_mic_test.wav");
    std::fs::write(&path, wav(&recorded))?;
    unsafe {
        let name = HSTRING::from(path.to_string_lossy().as_ref());
        let played = PlaySoundW(&name, None, SND_FILENAME | SND_SYNC);
        let _ = std::fs::remove_file(&path);
        anyhow::ensure!(played.as_bool(), "Could not play the recording");
    }
    Ok(())
}

const CLIP_SOUND: &[u8] = include_bytes!("../assets/clip-sound.mp3");

/// The "clip saved" sound, decoded.
fn clip_sound() -> Result<Vec<f32>> {
    let _mf = crate::encoder::MediaFoundation::start()?;
    // Media Foundation reads from a file, not from memory.
    let path = std::env::temp_dir().join(format!("rust_medal_sound_{}.mp3", std::process::id()));
    std::fs::write(&path, CLIP_SOUND)?;
    let samples = crate::editor::read_audio(&path);
    let _ = std::fs::remove_file(&path);
    samples
}

/// Plays the sound that confirms a clip was taken, without waiting for it.
/// `volume` is 1.0 for the file as it is.
pub fn play_clip_sound(volume: f32) {
    static SOUND: OnceLock<Option<Vec<f32>>> = OnceLock::new();
    /// What Windows is reading while it plays.
    static PLAYING: Mutex<Vec<u8>> = Mutex::new(Vec::new());
    if volume <= 0.0 {
        return;
    }
    let loaded = SOUND.get_or_init(|| {
        clip_sound()
            .inspect_err(|e| tracing::warn!("Clip sound unavailable: {e:#}"))
            .ok()
    });
    let (Some(samples), Ok(mut playing)) = (loaded, PLAYING.lock()) else {
        return;
    };
    unsafe {
        // Stop first: the old buffer must not be freed while it is being read.
        let _ = PlaySoundW(windows::core::PCWSTR::null(), None, SND_ASYNC);
        *playing = wav(&samples.iter().map(|s| s * volume).collect::<Vec<_>>());
        let data = windows::core::PCWSTR(playing.as_ptr() as *const u16);
        let _ = PlaySoundW(data, None, SND_MEMORY | SND_ASYNC);
    }
}

/// 16-bit stereo WAV file.
fn wav(samples: &[f32]) -> Vec<u8> {
    let data = (samples.len() * 2) as u32;
    let block = (CHANNELS * 2) as u16;
    let mut out = Vec::with_capacity(44 + data as usize);
    out.extend(b"RIFF");
    out.extend((36 + data).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend((CHANNELS as u16).to_le_bytes());
    out.extend(SAMPLE_RATE.to_le_bytes());
    out.extend((SAMPLE_RATE * block as u32).to_le_bytes());
    out.extend(block.to_le_bytes());
    out.extend(16u16.to_le_bytes());
    out.extend(b"data");
    out.extend(data.to_le_bytes());
    for s in samples {
        out.extend(((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
    }
    out
}

/// Rolling audio history pinned to the wall clock. Loopback sends nothing while
/// the PC is silent, so gaps are filled to keep sound lined up with video.
pub struct AudioTrack {
    samples: VecDeque<f32>,
    /// Moment the newest sample ends.
    end: Option<Instant>,
    capacity: usize,
}

/// Packet arrival jitter that is not treated as silence.
const GAP_TOLERANCE: Duration = Duration::from_millis(100);

fn sample_count(d: Duration) -> usize {
    (d.as_secs_f64() * SAMPLE_RATE as f64).round() as usize * CHANNELS
}

fn length_of(samples: usize) -> Duration {
    Duration::from_secs_f64((samples / CHANNELS) as f64 / SAMPLE_RATE as f64)
}

impl AudioTrack {
    pub fn new(keep: Duration) -> Self {
        Self {
            samples: VecDeque::new(),
            end: None,
            capacity: sample_count(keep),
        }
    }

    /// Adds samples that finished arriving at `now`.
    pub fn push(&mut self, data: &[f32], now: Instant) {
        if data.is_empty() {
            return;
        }
        let length = length_of(data.len());
        let end = match self.end {
            Some(end) => {
                let gap = now.saturating_duration_since(end).saturating_sub(length);
                if gap > GAP_TOLERANCE {
                    let silence = sample_count(gap).min(self.capacity);
                    self.samples.extend(std::iter::repeat_n(0.0, silence));
                    now
                } else {
                    end + length
                }
            }
            None => now,
        };
        self.end = Some(end);
        self.samples.extend(data);
        let excess = self.samples.len().saturating_sub(self.capacity);
        self.samples.drain(..excess);
    }

    /// Adds this track into `out`, which starts at `from`.
    fn add_into(&self, out: &mut [f32], from: Instant) {
        let Some(end) = self.end else { return };
        // Position in `out` just past this track's newest sample.
        let end_at = if end >= from {
            sample_count(end - from) as i64
        } else {
            -(sample_count(from - end) as i64)
        };
        let start_at = end_at - self.samples.len() as i64;
        let skip = (-start_at).max(0) as usize;
        let into = start_at.max(0) as usize;
        for (o, s) in out
            .iter_mut()
            .skip(into)
            .zip(self.samples.iter().skip(skip))
        {
            *o = (*o + s).clamp(-1.0, 1.0);
        }
    }
}

/// Mixes the tracks over `from..to`. Empty if none has any audio.
pub fn mix_tracks<'a>(
    tracks: impl Iterator<Item = &'a AudioTrack>,
    from: Instant,
    to: Instant,
) -> Vec<f32> {
    let tracks: Vec<_> = tracks.filter(|t| t.end.is_some()).collect();
    if tracks.is_empty() {
        return Vec::new();
    }
    let mut out = vec![0.0; sample_count(to.saturating_duration_since(from))];
    for track in tracks {
        track.add_into(&mut out, from);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_gaps_keep_audio_on_the_clock() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut system = AudioTrack::new(Duration::from_secs(10));
        let tenth = vec![0.5f32; sample_count(Duration::from_millis(100))];
        system.push(&tenth, at(100)); // 0.0..0.1
        system.push(&tenth, at(2_100)); // 2.0..2.1 after quiet time
        let none = AudioTrack::new(Duration::from_secs(10));
        let out = mix_tracks([&system, &none].into_iter(), at(0), at(3_000));
        let second = |ms| out[sample_count(Duration::from_millis(ms))];
        assert_eq!(out.len(), sample_count(Duration::from_secs(3)));
        assert_eq!(
            (second(50), second(1_000), second(2_050), second(2_500)),
            (0.5, 0.0, 0.5, 0.0)
        );
    }

    #[test]
    fn mic_is_mixed_on_top_and_clamped() {
        let t0 = Instant::now();
        let end = t0 + Duration::from_millis(100);
        let n = sample_count(Duration::from_millis(100));
        let mut system = AudioTrack::new(Duration::from_secs(1));
        let mut mic = AudioTrack::new(Duration::from_secs(1));
        system.push(&vec![0.7; n], end);
        mic.push(&vec![0.7; n], end);
        let out = mix_tracks([&system, &mic].into_iter(), t0, end);
        assert_eq!(out.len(), n);
        assert!(out.iter().all(|&s| s == 1.0));
    }

    #[test]
    fn denoiser_quietens_steady_noise_and_keeps_timing() {
        // Fan-like rumble (low-passed pseudo-random noise), 2s of stereo.
        let (mut seed, mut low) = (1u32, 0.0f32);
        let hiss: Vec<f32> = (0..SAMPLE_RATE * 2)
            .flat_map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                low = low * 0.95 + ((seed >> 16) as f32 / 32768.0 - 1.0) * 0.02;
                [low, low]
            })
            .collect();
        let mut denoiser = Denoiser::default();
        let out: Vec<f32> = hiss.chunks(882).flat_map(|c| denoiser.process(c)).collect();
        assert!(hiss.len() - out.len() < 960);
        let power = |s: &[f32]| s.iter().map(|v| v * v).sum::<f32>() / s.len() as f32;
        let half = out.len() / 2;
        assert!(power(&out[half..]) < power(&hiss[half..]) * 0.2);
    }

    #[test]
    fn clip_sound_decodes_to_something_short_and_audible() {
        let samples = clip_sound().unwrap();
        let loudest = samples.iter().fold(0.0f32, |max, s| max.max(s.abs()));
        let seconds = samples.len() as f32 / (SAMPLE_RATE * 2) as f32;
        assert!(loudest > 0.03 && seconds < 5.0, "{loudest} {seconds}");
    }

    #[test]
    fn wav_header_matches_the_data() {
        let file = wav(&[0.0, 1.0, -1.0, 0.5]);
        assert_eq!((&file[..4], file.len()), (&b"RIFF"[..], 52));
        assert_eq!(u32::from_le_bytes(file[40..44].try_into().unwrap()), 8);
    }
}
