// The release build is a tray app: no console window to close by accident.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

pub mod audio;
pub mod capture;
pub mod config;
pub mod editor;
pub mod install;
pub mod startup;
pub mod update;
pub mod encoder;
pub mod thumbnail;
pub mod ui;
pub mod uploader;

use anyhow::Result;
use audio::{Denoiser, WasapiLoopback, WasapiMic};
use capture::{CapturedFrame, DxgiCapturer};
use config::AppConfig;
use encoder::{Recorder, VideoSettings};
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::Ordering,
    mpsc::{Receiver, TrySendError, sync_channel},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::{error, info, warn};
use ui::SharedState;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

fn is_hotkey_pressed(vk: u32) -> bool {
    unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 }
}

fn run_capture_loop(cfg: AppConfig, shared: Arc<SharedState>) -> Result<()> {
    let mut capturer = DxgiCapturer::new()?;
    capturer.scale_to(cfg.resolution_height);
    info!("Initialized DXGI capture");

    // `None` stands for the Windows default device.
    let wanted: Vec<Option<&str>> = if !cfg.pc_audio_enabled {
        Vec::new()
    } else if cfg.output_devices.is_empty() {
        vec![None]
    } else {
        cfg.output_devices.iter().map(|d| Some(d.as_str())).collect()
    };
    let outputs: Vec<WasapiLoopback> = wanted
        .into_iter()
        .filter_map(|id| match WasapiLoopback::new(id) {
            Ok(a) => Some(a),
            Err(e) => {
                warn!("PC audio unavailable: {e}");
                None
            }
        })
        .collect();
    let mic = if cfg.mic_enabled {
        match WasapiMic::new(cfg.mic_device.as_deref()) {
            Ok(m) => Some(m),
            Err(e) => {
                warn!("WASAPI microphone unavailable: {e}");
                None
            }
        }
    } else {
        None
    };
    let mut denoiser = cfg.noise_suppression.then(Denoiser::default);

    // Encoding has its own thread so it never delays capture or audio.
    let (tx, rx) = sync_channel(8);
    let encoder = {
        let (cfg, shared) = (cfg.clone(), Arc::clone(&shared));
        std::thread::spawn(move || {
            if let Err(e) = run_encoder(cfg, shared, rx) {
                error!("Recorder stopped: {e:#}");
            }
        })
    };

    let frame_interval = Duration::from_secs_f64(1.0 / cfg.target_fps.max(1) as f64);
    let mut was_pressed = false;
    // Ticks are scheduled from each other, so late wake-ups do not add up.
    let mut next_tick = Instant::now();

    while !encoder.is_finished() {

        match capturer.capture_frame(4) {
            // A full queue means the encoder is behind: drop this frame.
            Ok(Some(frame)) => match tx.try_send(Message::Frame(frame, Instant::now())) {
                Ok(()) | Err(TrySendError::Full(_)) => {}
                Err(TrySendError::Disconnected(_)) => break,
            },
            Ok(None) => {}
            Err(e) => {
                warn!("Capture error (reconnecting): {e}");
                std::thread::sleep(Duration::from_millis(500));
                // Resolution changes, UAC and fullscreen switches need a new duplication.
                // The old one must be released before the output can be duplicated again.
                drop(capturer);
                capturer = loop {
                    match DxgiCapturer::new() {
                        Ok(mut new) => {
                            new.scale_to(cfg.resolution_height);
                            break new;
                        }
                        Err(e) => warn!("Capture not available yet: {e}"),
                    }
                    std::thread::sleep(Duration::from_secs(1));
                };
            }
        }

        for (device, loopback) in outputs.iter().enumerate() {
            let mut samples = Vec::new();
            if let Err(e) = loopback.read_packets(&mut samples) {
                warn!("Audio read error: {e}");
            }
            if !samples.is_empty() {
                apply_gain(&mut samples, cfg.pc_audio_gain);
                let _ = tx.send(Message::OutputAudio(device, samples, Instant::now()));
            }
        }
        if let Some(ref mic_dev) = mic {
            let mut samples = Vec::new();
            if let Err(e) = mic_dev.read_packets(&mut samples) {
                warn!("Mic read error: {e}");
            }
            if let Some(d) = denoiser.as_mut() {
                samples = d.process(&samples);
            }
            if !samples.is_empty() {
                apply_gain(&mut samples, cfg.mic_gain);
                let _ = tx.send(Message::MicAudio(samples, Instant::now()));
            }
        }

        // New settings were saved: stop, so recording restarts with them.
        if shared.new_config.lock().is_ok_and(|c| c.is_some()) {
            break;
        }

        let pressed = is_hotkey_pressed(cfg.hotkey_vk);
        let ui_requested = shared.save_requested.swap(false, Ordering::Relaxed);
        let message = if (pressed && !was_pressed) || ui_requested {
            Message::Save(Instant::now())
        } else {
            Message::Tick(Instant::now())
        };
        was_pressed = pressed;
        if tx.send(message).is_err() {
            break;
        }

        next_tick += frame_interval;
        let now = Instant::now();
        match next_tick.checked_duration_since(now) {
            Some(wait) => std::thread::sleep(wait),
            // Fell a whole tick behind: carry on from here rather than catch up.
            None if now - next_tick > frame_interval => next_tick = now,
            None => {}
        }
    }
    drop(tx);
    let _ = encoder.join();
    Ok(())
}

fn apply_gain(samples: &mut [f32], gain: f32) {
    samples.iter_mut().for_each(|s| *s *= gain.max(0.0));
}

/// Records until the app closes, starting over whenever settings are saved.
fn record(mut cfg: AppConfig, shared: Arc<SharedState>) {
    loop {
        if let Err(e) = run_capture_loop(cfg.clone(), Arc::clone(&shared)) {
            error!("Capture stopped: {e:#}");
        }
        // Wait here after a failure until there is something new to try.
        cfg = loop {
            if let Some(new) = shared.new_config.lock().ok().and_then(|mut c| c.take()) {
                break new;
            }
            std::thread::sleep(Duration::from_millis(500));
        };
        info!("Restarting capture with new settings");
    }
}

enum Message {
    Frame(CapturedFrame, Instant),
    OutputAudio(usize, Vec<f32>, Instant),
    MicAudio(Vec<f32>, Instant),
    Tick(Instant),
    Save(Instant),
}

fn run_encoder(
    cfg: AppConfig,
    shared: Arc<SharedState>,
    messages: Receiver<Message>,
) -> Result<()> {
    let mut recorder = Recorder::new(cfg.clip_duration_secs, cfg.target_fps, cfg.bitrate_bps)?
        .with_video(VideoSettings {
            height: cfg.resolution_height,
            codec: cfg.codec.clone(),
            hardware: cfg.gpu_encoder,
        });
    for message in messages {
        let result = match message {
            Message::Frame(frame, at) => recorder.push_frame(frame, at),
            Message::OutputAudio(device, samples, at) => {
                recorder.push_output_audio(device, &samples, at);
                Ok(())
            }
            Message::MicAudio(samples, at) => {
                recorder.push_mic_audio(&samples, at);
                Ok(())
            }
            Message::Tick(now) => recorder.tick(now),
            Message::Save(now) => recorder.snapshot(now).map(|job| {
                // After the snapshot, so the sound is not in this clip.
                audio::play_clip_sound(cfg.clip_sound_volume);
                let ts = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let out_path = cfg.output_dir.join(format!("clip_{ts}.mp4"));
                let shared = Arc::clone(&shared);
                // Written aside so recording never pauses. Nothing is uploaded here:
                // that only happens from Create Link.
                std::thread::spawn(move || {
                    info!("Saving clip to {out_path:?}");
                    if let Err(e) = job.write(&out_path) {
                        error!("Failed to save clip: {e:#}");
                        return;
                    }
                    shared.clips_saved.fetch_add(1, Ordering::Relaxed);
                    info!("Clip ready: {}", out_path.display());
                });
            }),
        };
        if let Err(e) = result {
            warn!("Recording error: {e:#}");
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let background = args.iter().any(|a| a == startup::BACKGROUND);
    let exe = std::env::current_exe()?;
    let layout = install::Layout::for_user()?;
    if install::is_setup(&exe) {
        return ui::run_setup(layout, ui::Setup::Install);
    }
    if args.iter().any(|a| a == install::UNINSTALL) {
        return ui::run_setup(layout, ui::Setup::Uninstall);
    }
    // The installed copy keeps its files in AppData; a built one, where it is run.
    if let Some(folder) = startup::folder_argument(&args) {
        std::env::set_current_dir(folder)?;
    } else if layout.is_installed_exe(&exe) {
        std::fs::create_dir_all(&layout.data)?;
        std::env::set_current_dir(&layout.data)?;
    }
    if args.iter().any(|a| a == update::UPDATED) {
        // Give the version being replaced time to close.
        for _ in 0..100 {
            if !ui::single_instance::is_running() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    if !ui::single_instance::claim() {
        return Ok(());
    }
    // Without a console, a release build logs to a file instead.
    match std::fs::File::create("rust_medal.log") {
        Ok(file) if !cfg!(debug_assertions) => tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file))
            .init(),
        _ => tracing_subscriber::fmt::init(),
    }

    let config_path = PathBuf::from("config.json");
    let cfg = AppConfig::load_or_create(&config_path)?;
    info!(
        "Starting rust_medal ({}s @ {}fps, output: {:?})",
        cfg.clip_duration_secs, cfg.target_fps, cfg.output_dir
    );

    let shared = Arc::new(SharedState::default());

    let bg_cfg = cfg.clone();
    let bg_shared = Arc::clone(&shared);
    std::thread::spawn(move || record(bg_cfg, bg_shared));

    ui::run_ui(cfg, config_path, shared, background)
        .map_err(|e| anyhow::anyhow!("UI error: {e}"))?;

    Ok(())
}
