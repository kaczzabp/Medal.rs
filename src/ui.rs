use crate::audio::{self, AudioDevice};
use crate::config::AppConfig;
use crate::install::{self, Layout};
use crate::editor::{self, Cuts, SECOND};
use crate::uploader::hidden_command;
use crate::thumbnail::{extract_thumbnail, frames_at, mp4_duration_secs};
use crate::uploader::{ClipUploader, MedalUploader, WebhookUploader};
use chrono::{DateTime, Local, TimeZone};
use slint::{
    ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer,
    TimerMode, VecModel,
};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;

slint::include_modules!();

pub struct SharedState {
    pub save_requested: AtomicBool,
    pub clips_saved: AtomicUsize,
    /// Saved settings waiting for the recorder to pick them up.
    pub new_config: Mutex<Option<AppConfig>>,
}

impl Default for SharedState {
    fn default() -> Self {
        Self {
            save_requested: AtomicBool::new(false),
            clips_saved: AtomicUsize::new(0),
            new_config: Mutex::new(None),
        }
    }
}

/// Upload state per clip, keyed by path so it survives library rescans.
/// Value is (status, link); worker threads write it.
static UPLOADS: Mutex<BTreeMap<PathBuf, (&str, String)>> = Mutex::new(BTreeMap::new());

const MEDAL_PREFIX: &str = "Uploaded to Medal.tv: ";

fn set_upload(path: &Path, status: &'static str, link: String) {
    if let Ok(mut uploads) = UPLOADS.lock() {
        uploads.insert(path.to_path_buf(), (status, link));
    }
}

/// Where finished uploads are remembered, beside the clips themselves.
const UPLOADS_FILE: &str = "uploads.json";

/// An uploaded clip's size and link. The size tells a changed file (say, one
/// replaced by the editor) apart from the one that was uploaded.
type Remembered = BTreeMap<String, (u64, String)>;

fn read_remembered(dir: &Path) -> Remembered {
    std::fs::read(dir.join(UPLOADS_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Records that `path` is now on the server.
fn remember_upload(path: &Path, link: &str) -> std::io::Result<()> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Ok(());
    };
    let size = std::fs::metadata(path)?.len();
    let mut all = read_remembered(dir);
    all.insert(name.to_string_lossy().into_owned(), (size, link.to_string()));
    std::fs::write(dir.join(UPLOADS_FILE), serde_json::to_vec_pretty(&all)?)
}

/// Uploads from earlier runs whose file is still the one that was sent.
fn remembered_uploads(dir: &Path) -> Vec<(PathBuf, String)> {
    read_remembered(dir)
        .into_iter()
        .filter_map(|(name, (size, link))| {
            let path = dir.join(name);
            let unchanged = std::fs::metadata(&path).is_ok_and(|m| m.len() == size);
            unchanged.then_some((path, link))
        })
        .collect()
}

/// Share link from an uploader's success message. Only Medal's response body
/// carries one: the webhook message echoes the (secret) webhook URL itself.
fn share_link(message: &str) -> Option<String> {
    let body = message.strip_prefix(MEDAL_PREFIX)?.replace("\\/", "/");
    let url = &body[body.find("https://")?..];
    let end = url
        .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '}'))
        .unwrap_or(url.len());
    Some(url[..end].to_string())
}

fn copy_to_clipboard(text: &str) -> std::io::Result<()> {
    let mut child = hidden_command("clip.exe")
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes())?;
    }
    child.wait()?;
    Ok(())
}

struct ClipEntry {
    path: PathBuf,
    size_mb: f64,
    created: i64,
    card: ClipCardData,
}

/// Capture time in unix seconds: from `clip_<secs>`, else the file's mtime.
fn clip_timestamp(path: &Path, name: &str) -> i64 {
    name.strip_prefix("clip_")
        .and_then(|rest| rest.split('_').next()?.parse::<i64>().ok())
        .or_else(|| {
            let modified = std::fs::metadata(path).ok()?.modified().ok()?;
            let since = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
            Some(since.as_secs() as i64)
        })
        .unwrap_or(0)
}

fn local_time(created: i64) -> Option<DateTime<Local>> {
    Local.timestamp_opt(created, 0).single().filter(|_| created > 0)
}

fn format_size(mb: f64) -> String {
    if mb >= 1024.0 {
        format!("{:.2} GB", mb / 1024.0)
    } else {
        format!("{mb:.1} MB")
    }
}

/// Keyboard label for the capture hotkey's virtual-key code.
fn hotkey_label(vk: u32) -> String {
    match vk {
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        0x30..=0x39 | 0x41..=0x5A => (vk as u8 as char).to_string(),
        _ => format!("KEY {vk}"),
    }
}

/// Thumbnail and length of a file already looked at, so a rescan only decodes
/// what is new or changed.
type Preview = (std::time::SystemTime, u64, Image, Option<f64>);

thread_local! {
    static PREVIEWS: RefCell<BTreeMap<PathBuf, Preview>> = const { RefCell::new(BTreeMap::new()) };
}

fn preview(path: &Path) -> (Image, Option<f64>) {
    let (modified, size) = std::fs::metadata(path)
        .map(|m| (m.modified().unwrap_or(std::time::UNIX_EPOCH), m.len()))
        .unwrap_or((std::time::UNIX_EPOCH, 0));
    PREVIEWS.with_borrow_mut(|cache| match cache.get(path) {
        Some((m, s, image, length)) if (*m, *s) == (modified, size) => (image.clone(), *length),
        _ => {
            let (image, length) = (extract_thumbnail(path), mp4_duration_secs(path));
            cache.insert(path.to_path_buf(), (modified, size, image.clone(), length));
            (image, length)
        }
    })
}

fn scan_clips(cfg: &AppConfig) -> Vec<ClipEntry> {
    let Ok(entries) = std::fs::read_dir(&cfg.output_dir) else {
        return Vec::new();
    };

    let mut paths: Vec<(String, PathBuf, f64)> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if path.extension().and_then(|s| s.to_str()) == Some("mp4") {
                let name = path.file_stem()?.to_string_lossy().to_string();
                let size_mb = e.metadata().ok()?.len() as f64 / 1_048_576.0;
                Some((name, path, size_mb))
            } else {
                None
            }
        })
        .collect();

    paths.sort_by(|a, b| b.0.cmp(&a.0));

    paths
        .into_iter()
        .enumerate()
        .map(|(idx, (name, path, size_mb))| {
            let (thumb, length) = preview(&path);
            let duration_secs = length
                .map(|s| s.round() as u32)
                .unwrap_or(cfg.clip_duration_secs);
            let created = clip_timestamp(&path, &name);
            let time = local_time(created);
            let title = match &time {
                Some(t) if name.contains("_edit") => format!("Edit of {}", t.format("%H:%M")),
                Some(t) => format!("Clip at {}", t.format("%H:%M")),
                None => name.clone(),
            };
            let date = time.map(|t| t.format("%b %-d").to_string()).unwrap_or_default();
            let card = ClipCardData {
                index: idx as i32,
                title: SharedString::from(title),
                size: SharedString::from(format_size(size_mb)),
                date: SharedString::from(date),
                duration: SharedString::from(format!(
                    "{}:{:02}",
                    duration_secs / 60,
                    duration_secs % 60
                )),
                thumbnail: thumb,
                ..Default::default()
            };
            ClipEntry {
                path,
                size_mb,
                created,
                card,
            }
        })
        .collect()
}

/// Recompute the visible cards and their grid slots from filter, search and
/// sort. Date sorts are grouped under month headings.
fn refresh_view(ui: &AppWindow, entries: &[ClipEntry]) {
    let uploads = UPLOADS.lock().map(|u| u.clone()).unwrap_or_default();
    let now = Local::now();
    let is_today = |e: &ClipEntry| {
        local_time(e.created).is_some_and(|t| t.date_naive() == now.date_naive())
    };
    let is_week = |e: &ClipEntry| now.timestamp() - e.created < 7 * 86_400;
    let is_uploaded = |e: &ClipEntry| uploads.get(&e.path).is_some_and(|u| u.0 == "uploaded");

    let filter = ui.get_filter_mode();
    let sort = ui.get_sort_mode();
    let query = ui.get_search_query().trim().to_lowercase();

    let mut shown: Vec<&ClipEntry> = entries
        .iter()
        .filter(|e| match filter {
            1 => is_today(e),
            2 => is_week(e),
            3 => is_uploaded(e),
            _ => true,
        })
        .filter(|e| {
            query.is_empty()
                || e.card.title.to_lowercase().contains(&query)
                || e.card.date.to_lowercase().contains(&query)
                || e.path.to_string_lossy().to_lowercase().contains(&query)
        })
        .collect();
    match sort {
        1 => shown.sort_by_key(|e| e.created),
        2 => shown.sort_by(|a, b| b.size_mb.total_cmp(&a.size_mb)),
        _ => shown.sort_by_key(|e| std::cmp::Reverse(e.created)),
    }

    let months: Vec<String> = shown
        .iter()
        .map(|e| match local_time(e.created) {
            _ if sort == 2 => String::new(),
            Some(t) => t.format("%B %Y").to_string(),
            None => "Undated".to_string(),
        })
        .collect();
    let columns = ui.get_columns().max(1) as usize;
    let (slots, headers, rows) = layout_grid(&months, columns);

    let cards: Vec<ClipCardData> = shown
        .iter()
        .zip(slots)
        .map(|(e, (row, col, group))| {
            let mut card = e.card.clone();
            (card.row, card.col, card.group) = (row, col, group);
            if let Some((status, link)) = uploads.get(&e.path) {
                card.status = SharedString::from(*status);
                card.link = SharedString::from(link.as_str());
            }
            card
        })
        .collect();

    ui.set_total_clips(entries.len() as i32);
    ui.set_today_clips(entries.iter().filter(|e| is_today(e)).count() as i32);
    ui.set_week_clips(entries.iter().filter(|e| is_week(e)).count() as i32);
    ui.set_uploaded_clips(entries.iter().filter(|e| is_uploaded(e)).count() as i32);
    ui.set_storage_used(SharedString::from(format_size(
        entries.iter().fold(0.0, |total, e| total + e.size_mb),
    )));
    ui.set_grid_rows(rows);
    ui.set_headers(ModelRc::new(VecModel::from(headers)));

    // Same clips in the same order: update rows in place so cards animate
    // instead of being rebuilt.
    let model = ui.get_clips();
    let same_rows = model.row_count() == cards.len()
        && model.iter().zip(&cards).all(|(a, b)| a.index == b.index);
    if same_rows {
        for (row, card) in cards.into_iter().enumerate() {
            if model.row_data(row).as_ref() != Some(&card) {
                model.set_row_data(row, card);
            }
        }
    } else {
        ui.set_clips(ModelRc::new(VecModel::from(cards)));
    }
}

/// Grid slot `(row, column, group)` for each card, where consecutive cards with
/// the same heading share a group that starts on a fresh row. An empty heading
/// means ungrouped. Returns the slots, the headings and the total row count.
fn layout_grid(months: &[String], columns: usize) -> (Vec<(i32, i32, i32)>, Vec<HeaderData>, i32) {
    let mut slots = Vec::with_capacity(months.len());
    let mut headers: Vec<HeaderData> = Vec::new();
    let (mut row, mut col) = (0, 0);

    for (i, month) in months.iter().enumerate() {
        if i == 0 || *month != months[i - 1] {
            if col > 0 {
                row += 1;
                col = 0;
            }
            if !month.is_empty() {
                headers.push(HeaderData {
                    title: SharedString::from(month.as_str()),
                    row,
                    group: headers.len() as i32,
                });
            }
        }
        slots.push((row, col, (headers.len() as i32 - 1).max(0)));
        col += 1;
        if col as usize == columns {
            row += 1;
            col = 0;
        }
    }

    let rows = if col > 0 { row + 1 } else { row };
    (slots, headers, rows)
}

/// Transient toasts: at most three on screen, each gone after ~4 s.
fn install_toasts(ui: &AppWindow) {
    let toasts = Rc::new(VecModel::<ToastData>::default());
    ui.set_toasts(ModelRc::from(Rc::clone(&toasts)));

    let next_id = Cell::new(0);
    ui.on_notify(move |text, error| {
        let id = next_id.get();
        next_id.set(id + 1);
        if toasts.row_count() >= 3 {
            toasts.remove(0);
        }
        toasts.push(ToastData {
            id,
            text,
            error,
            leaving: false,
        });

        let toasts = Rc::clone(&toasts);
        Timer::single_shot(Duration::from_millis(4000), move || {
            let Some(row) = toasts.iter().position(|t| t.id == id) else {
                return;
            };
            if let Some(mut toast) = toasts.row_data(row) {
                toast.leaving = true;
                toasts.set_row_data(row, toast);
            }
            let toasts = Rc::clone(&toasts);
            Timer::single_shot(Duration::from_millis(220), move || {
                if let Some(row) = toasts.iter().position(|t| t.id == id) {
                    toasts.remove(row);
                }
            });
        });
    });
}

/// The clip open in the editor.
struct Session {
    id: u64,
    path: PathBuf,
    cuts: Cuts,
    /// Times the clip can be cut at, and a preview picture of each.
    keyframes: Vec<i64>,
    frames: Vec<SharedPixelBuffer<Rgba8Pixel>>,
    position: usize,
}

static EDITOR: Mutex<Option<Session>> = Mutex::new(None);

fn clock(time: i64) -> String {
    let tenths = time.max(0) / (SECOND / 10);
    format!("{}:{:02}.{}", tenths / 600, tenths / 10 % 60, tenths % 10)
}

fn show_editor(ui: &AppWindow, session: &Session) {
    let total = session.cuts.duration().max(1);
    let at = session.keyframes[session.position];
    let here = session.cuts.piece_at(at);
    let pieces: Vec<PieceData> = session
        .cuts
        .pieces()
        .enumerate()
        .map(|(i, (start, end, removed))| PieceData {
            start: start as f32 / total as f32,
            length: (end - start) as f32 / total as f32,
            removed,
            current: i == here,
        })
        .collect();
    let kept: i64 = session.cuts.kept().iter().map(|(a, b)| b - a).sum();
    let changed = session.cuts.kept() != [(0, session.cuts.duration())];

    ui.set_editor_pieces(ModelRc::new(VecModel::from(pieces)));
    ui.set_editor_position(at as f32 / total as f32);
    ui.set_editor_time(SharedString::from(format!("{} / {}", clock(at), clock(total))));
    ui.set_editor_result(SharedString::from(format!("New length {}", clock(kept))));
    ui.set_editor_piece_removed(session.cuts.pieces().nth(here).is_some_and(|p| p.2));
    ui.set_editor_can_save(changed && kept > 0);
    ui.set_editor_confirm_replace(false);
    if let Some(frame) = session.frames.get(session.position) {
        ui.set_editor_preview(Image::from_rgba8(frame.clone()));
    }
}

/// Runs `change` on the open clip and redraws the editor.
fn edit(ui: &AppWindow, change: impl FnOnce(&mut Session)) {
    if ui.get_editor_busy() {
        return;
    }
    if let Ok(mut editor) = EDITOR.lock()
        && let Some(session) = editor.as_mut()
    {
        change(session);
        show_editor(ui, session);
    }
}

/// First unused `<name>_edit.mp4`, `<name>_edit2.mp4`, ... next to `path`.
fn edited_copy_path(path: &Path) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let stem = stem.split("_edit").next().unwrap_or_default();
    (1..)
        .map(|n| {
            let number = if n == 1 { String::new() } else { n.to_string() };
            path.with_file_name(format!("{stem}_edit{number}.mp4"))
        })
        .find(|p| !p.exists())
        .expect("unbounded range")
}

fn install_editor(
    ui: &AppWindow,
    state_cfg: &Rc<RefCell<AppConfig>>,
    clip_entries: &Rc<RefCell<Vec<ClipEntry>>>,
) {
    {
        let ui_weak = ui.as_weak();
        let clip_entries = Rc::clone(clip_entries);
        let next_id = Cell::new(0u64);
        ui.on_edit_clip(move |idx| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let Some((path, title)) = clip_entries
                .borrow()
                .get(idx as usize)
                .map(|e| (e.path.clone(), e.card.title.clone()))
            else {
                return;
            };
            let id = next_id.get() + 1;
            next_id.set(id);
            if let Ok(mut editor) = EDITOR.lock() {
                *editor = None;
            }
            ui.set_editor_title(title);
            ui.set_editor_preview(Image::default());
            ui.set_editor_pieces(ModelRc::default());
            ui.set_editor_time(SharedString::from("Loading…"));
            ui.set_editor_result(SharedString::default());
            ui.set_editor_can_save(false);
            ui.set_editor_confirm_replace(false);
            ui.set_editor_busy(true);
            ui.set_editor_open(true);

            let weak = ui.as_weak();
            std::thread::spawn(move || {
                let loaded = editor::keyframes(&path).and_then(|(keyframes, duration)| {
                    let frames = frames_at(&path, &keyframes, 640)?;
                    Ok(Session {
                        id,
                        path,
                        cuts: Cuts::new(duration),
                        keyframes,
                        frames,
                        position: 0,
                    })
                });
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak.upgrade() else { return };
                    // Closed, or another clip opened, while loading.
                    if !ui.get_editor_open() || ui.get_editor_session() != id as i32 {
                        return;
                    }
                    ui.set_editor_busy(false);
                    match loaded {
                        Ok(session) => {
                            show_editor(&ui, &session);
                            if let Ok(mut editor) = EDITOR.lock() {
                                *editor = Some(session);
                            }
                        }
                        Err(e) => {
                            ui.set_editor_open(false);
                            ui.set_status_text(SharedString::from(format!("Can't edit: {e:#}")));
                            ui.invoke_notify(SharedString::from("Couldn't open that clip"), true);
                        }
                    }
                });
            });
            ui.set_editor_session(id as i32);
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_editor_seek(move |fraction| {
            let Some(ui) = ui_weak.upgrade() else { return };
            edit(&ui, |s| {
                let target = (fraction as f64 * s.cuts.duration() as f64) as i64;
                s.position = (0..s.keyframes.len())
                    .min_by_key(|&i| (s.keyframes[i] - target).abs())
                    .unwrap_or(0);
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_editor_step(move |by| {
            let Some(ui) = ui_weak.upgrade() else { return };
            edit(&ui, |s| {
                let last = s.keyframes.len() as i64 - 1;
                s.position = (s.position as i64 + by as i64).clamp(0, last) as usize;
            });
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_editor_split(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            edit(&ui, |s| s.cuts.split(s.keyframes[s.position]));
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_editor_toggle(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            edit(&ui, |s| s.cuts.toggle(s.keyframes[s.position]));
        });
    }
    {
        ui.on_editor_play(move || {
            let path = EDITOR.lock().ok().and_then(|e| e.as_ref().map(|s| s.path.clone()));
            if let Some(path) = path {
                let _ = hidden_command("cmd")
                    .args(["/C", "start", ""])
                    .arg(path)
                    .spawn();
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state_cfg = Rc::clone(state_cfg);
        ui.on_editor_save(move |replace| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let Some((id, path, keep)) = EDITOR.lock().ok().and_then(|e| {
                e.as_ref().map(|s| (s.id, s.path.clone(), s.cuts.kept()))
            }) else {
                return;
            };
            let output = if replace { path.clone() } else { edited_copy_path(&path) };
            ui.set_editor_busy(true);
            ui.set_editor_result(SharedString::from("Saving…"));

            let weak = ui.as_weak();
            let output_dir = state_cfg.borrow().output_dir.clone();
            std::thread::spawn(move || {
                let result = editor::export(&path, &keep, &output);
                // A replaced clip no longer matches what was uploaded.
                if result.is_ok()
                    && replace
                    && let Ok(mut uploads) = UPLOADS.lock()
                {
                    uploads.remove(&output);
                }
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak.upgrade() else { return };
                    let current = ui.get_editor_session() == id as i32;
                    if current {
                        ui.set_editor_busy(false);
                    }
                    match result {
                        Ok(()) => {
                            if current {
                                ui.set_editor_open(false);
                            }
                            ui.invoke_refresh_clips();
                            let message = if replace { "Clip replaced" } else { "Edited copy saved" };
                            ui.set_status_text(SharedString::from(format!(
                                "{message} in {}",
                                output_dir.display()
                            )));
                            ui.invoke_notify(SharedString::from(message), false);
                        }
                        Err(e) => {
                            ui.set_status_text(SharedString::from(format!("Edit failed: {e:#}")));
                            ui.set_editor_result(SharedString::from("Not saved"));
                            ui.invoke_notify(SharedString::from("Couldn't save the edit"), true);
                        }
                    }
                });
            });
        });
    }
}

/// Fills the device pickers from what is plugged in right now.
fn show_devices(ui: &AppWindow, cfg: &AppConfig) {
    let outputs: Vec<DeviceData> = std::iter::once(DeviceData {
        id: SharedString::default(),
        name: SharedString::from("Windows default"),
        selected: cfg.output_devices.is_empty(),
    })
    .chain(audio::output_devices().into_iter().map(|d| DeviceData {
        selected: cfg.output_devices.contains(&d.id),
        id: d.id.into(),
        name: d.name.into(),
    }))
    .collect();
    ui.set_output_devices(ModelRc::new(VecModel::from(outputs)));

    let mics: Vec<AudioDevice> = std::iter::once(AudioDevice {
        id: String::new(),
        name: "Windows default".to_string(),
    })
    .chain(audio::input_devices())
    .collect();
    let chosen = mics
        .iter()
        .position(|d| Some(&d.id) == cfg.mic_device.as_ref())
        .unwrap_or(0);
    let names: Vec<SharedString> = mics.iter().map(|d| d.name.as_str().into()).collect();
    let ids: Vec<SharedString> = mics.iter().map(|d| d.id.as_str().into()).collect();
    ui.set_mic_names(ModelRc::new(VecModel::from(names)));
    ui.set_mic_ids(ModelRc::new(VecModel::from(ids)));
    ui.set_cfg_mic_index(chosen as i32);
    ui.set_saved_mic_index(chosen as i32);
    ui.set_outputs_changed(false);
}

/// Id of the microphone picked in the settings, `None` for the default.
fn picked_mic(ui: &AppWindow) -> Option<String> {
    ui.get_mic_ids()
        .row_data(ui.get_cfg_mic_index().max(0) as usize)
        .filter(|id| !id.is_empty())
        .map(|id| id.to_string())
}

/// Checking a device unchecks "Windows default" and the other way round.
/// With nothing left checked the default is used again.
fn toggle_output(selected: &mut [bool], row: usize) {
    if row == 0 {
        selected.fill(false);
    } else if let Some(s) = selected.get_mut(row) {
        *s = !*s;
    }
    if let Some((default, devices)) = selected.split_first_mut() {
        *default = !devices.contains(&true);
    }
}

fn install_audio_settings(ui: &AppWindow) {
    {
        let ui_weak = ui.as_weak();
        ui.on_test_clip_sound(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let volume = ui.get_cfg_sound_volume();
            // Decoding the first time uses its own COM setup, so off the UI thread.
            std::thread::spawn(move || audio::play_clip_sound(volume));
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_toggle_output(move |row| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let model = ui.get_output_devices();
            let mut selected: Vec<bool> = model.iter().map(|d| d.selected).collect();
            toggle_output(&mut selected, row as usize);
            for (i, on) in selected.into_iter().enumerate() {
                if let Some(mut device) = model.row_data(i) {
                    device.selected = on;
                    model.set_row_data(i, device);
                }
            }
            ui.set_outputs_changed(true);
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_test_mic(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            if !ui.get_mic_test_status().is_empty() {
                return;
            }
            ui.set_mic_test_status(SharedString::from("Speak now…"));
            let (id, gain, noise) = (picked_mic(&ui), ui.get_cfg_mic_gain(), ui.get_cfg_noise());
            let weak = ui.as_weak();
            std::thread::spawn(move || {
                let meter = weak.clone();
                let length = Duration::from_secs(5);
                let mut finished = false;
                let result = audio::mic_test(id.as_deref(), gain, noise, length, |level| {
                    finished = level == 0.0;
                    let _ = meter.upgrade_in_event_loop(move |ui| {
                        ui.set_mic_level(level);
                    });
                    if finished {
                        let _ = meter.upgrade_in_event_loop(|ui| {
                            ui.set_mic_test_status(SharedString::from("Playing back…"));
                        });
                    }
                });
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    ui.set_mic_test_status(SharedString::default());
                    ui.set_mic_level(0.0);
                    if let Err(e) = result {
                        ui.set_status_text(SharedString::from(format!("Mic test failed: {e:#}")));
                        ui.invoke_notify(SharedString::from("Mic test failed"), true);
                    }
                });
            });
        });
    }
}

fn bring_up(ui: &AppWindow) {
    if let Err(e) = ui.show() {
        tracing::warn!("Could not show the window: {e}");
    }
    ui.window().set_minimized(false);
}

/// One recorder at a time: starting the app again opens the running one.
pub mod single_instance {
    use super::{AppWindow, bring_up};
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{
        CreateEventW, INFINITE, SetEvent, WaitForSingleObject,
    };
    use windows::core::w;

    const SHOW_EVENT: windows::core::PCWSTR = w!("Local\\RustMedalShow");

    /// The named event, kept open for the life of the process.
    static SHOW: std::sync::OnceLock<usize> = std::sync::OnceLock::new();

    /// Whether the app is running, without disturbing it.
    pub fn is_running() -> bool {
        use windows::Win32::System::Threading::{OpenEventW, SYNCHRONIZATION_SYNCHRONIZE};
        unsafe {
            match OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, SHOW_EVENT) {
                Ok(handle) => {
                    let _ = windows::Win32::Foundation::CloseHandle(handle);
                    true
                }
                Err(_) => false,
            }
        }
    }

    /// False if the app is already running; that one is asked to show itself.
    pub fn claim() -> bool {
        unsafe {
            let Ok(event) = CreateEventW(None, false, false, SHOW_EVENT) else {
                return true;
            };
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = SetEvent(event);
                return false;
            }
            let _ = SHOW.set(event.0 as usize);
        }
        true
    }

    pub(super) fn on_second_launch(ui: slint::Weak<AppWindow>) {
        let Some(&event) = SHOW.get() else { return };
        std::thread::spawn(move || {
            let event = HANDLE(event as *mut _);
            while unsafe { WaitForSingleObject(event, INFINITE) } == WAIT_OBJECT_0 {
                let _ = ui.upgrade_in_event_loop(|ui| bring_up(&ui));
            }
        });
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Setup {
    Install,
    Uninstall,
}

/// The installer / uninstaller window.
pub fn run_setup(layout: Layout, mode: Setup) -> anyhow::Result<()> {
    let window = SetupWindow::new()?;
    window.set_uninstalling(mode == Setup::Uninstall);
    window.set_target(SharedString::from(layout.program.display().to_string()));
    window.set_clips(SharedString::from(layout.clips.display().to_string()));
    {
        let weak = window.as_weak();
        window.on_dismiss(move || {
            if let Some(window) = weak.upgrade() {
                let _ = window.hide();
            }
        });
    }
    let weak = window.as_weak();
    window.on_proceed(move || {
        let Some(window) = weak.upgrade() else { return };
        let result = (|| -> anyhow::Result<()> {
            anyhow::ensure!(
                !single_instance::is_running(),
                "Rust Medal is running. Right-click its tray icon, choose Quit, then try again."
            );
            let exe = std::env::current_exe()?;
            if mode == Setup::Uninstall {
                crate::startup::disable_for(&layout.exe())?;
                return install::uninstall(&layout, layout.is_installed_exe(&exe));
            }
            install::install(&layout, &exe, window.get_desktop_shortcut())?;
            if window.get_autostart() {
                install::enable_startup(&layout)?;
            }
            std::process::Command::new(layout.exe())
                .current_dir(&layout.data)
                .spawn()?;
            Ok(())
        })();
        match result {
            Ok(()) if mode == Setup::Install => {
                let _ = window.hide();
            }
            Ok(()) => window.set_finished(true),
            Err(e) => window.set_error(SharedString::from(format!("{e:#}"))),
        }
    });
    window.run()?;
    Ok(())
}

/// Asks for a folder with the Windows picker. `None` if cancelled.
fn pick_folder(start: &str) -> Option<PathBuf> {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoTaskMemFree,
    };
    use windows::Win32::UI::Shell::{
        FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, IShellItem,
        SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
    };
    use windows::core::HSTRING;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let options = dialog.GetOptions().ok()?;
        dialog
            .SetOptions(options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)
            .ok()?;
        let start: Result<IShellItem, _> = SHCreateItemFromParsingName(&HSTRING::from(start), None);
        if let Ok(folder) = start {
            let _ = dialog.SetFolder(&folder);
        }
        dialog.Show(None).ok()?;
        let name = dialog.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = name.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(name.0 as *const _));
        path
    }
}

/// The welcome screen's answers: a usable clips folder and an optional token.
fn check_welcome(folder: &str, token: &str) -> anyhow::Result<(PathBuf, Option<String>)> {
    let folder = folder.trim().trim_matches('"');
    anyhow::ensure!(!folder.is_empty(), "Choose a folder for your clips.");
    let token = token.trim();
    if !token.is_empty() {
        crate::uploader::parse_medal_auth(token).map_err(|_| {
            anyhow::anyhow!("That doesn't look like a Medal token. Fix it or leave it empty.")
        })?;
    }
    let folder = PathBuf::from(folder);
    std::fs::create_dir_all(&folder)
        .map_err(|e| anyhow::anyhow!("That folder can't be used: {e}"))?;
    Ok((folder, (!token.is_empty()).then(|| token.to_string())))
}

fn install_welcome(
    ui: &AppWindow,
    state_cfg: &Rc<RefCell<AppConfig>>,
    config_path: &Path,
    shared: &Arc<SharedState>,
) {
    let cfg = state_cfg.borrow();
    let folder = std::path::absolute(&cfg.output_dir).unwrap_or_else(|_| cfg.output_dir.clone());
    ui.set_welcome_folder(SharedString::from(folder.display().to_string()));
    ui.set_welcome_open(cfg.first_run);
    drop(cfg);

    {
        let ui_weak = ui.as_weak();
        ui.on_welcome_browse(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let start = ui.get_welcome_folder().to_string();
            let weak = ui.as_weak();
            // Its own thread: the picker runs a message loop of its own.
            std::thread::spawn(move || {
                if let Some(folder) = pick_folder(&start) {
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        ui.set_welcome_folder(SharedString::from(folder.display().to_string()));
                    });
                }
            });
        });
    }

    let ui_weak = ui.as_weak();
    let state_cfg = Rc::clone(state_cfg);
    let config_path = config_path.to_path_buf();
    let shared = Arc::clone(shared);
    ui.on_welcome_done(move || {
        let Some(ui) = ui_weak.upgrade() else { return };
        let saved = check_welcome(&ui.get_welcome_folder(), &ui.get_welcome_token()).and_then(
            |(folder, token)| {
                let mut cfg = state_cfg.borrow().clone();
                cfg.output_dir = folder;
                cfg.medal_auth_token = token.or(cfg.medal_auth_token);
                cfg.first_run = false;
                std::fs::write(&config_path, serde_json::to_string_pretty(&cfg)?)?;
                Ok(cfg)
            },
        );
        match saved {
            Ok(cfg) => {
                for (path, link) in remembered_uploads(&cfg.output_dir) {
                    set_upload(&path, "uploaded", link);
                }
                ui.set_output_path(SharedString::from(cfg.output_dir.display().to_string()));
                show_config(&ui, &cfg);
                if let Ok(mut pending) = shared.new_config.lock() {
                    *pending = Some(cfg.clone());
                }
                *state_cfg.borrow_mut() = cfg;
                ui.set_welcome_open(false);
                ui.invoke_refresh_clips();
            }
            Err(e) => ui.set_welcome_error(SharedString::from(e.to_string())),
        }
    });
}

/// How often a running app looks for a new version.
const UPDATE_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

/// Only the installed copy updates itself; a built one is left alone.
fn updatable_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Layout::for_user()
        .ok()?
        .is_installed_exe(&exe)
        .then_some(exe)
}

/// Looks for a newer version and downloads it, off the UI thread.
fn check_for_update(ui: slint::Weak<AppWindow>, exe: PathBuf) {
    static BUSY: AtomicBool = AtomicBool::new(false);
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        let result = crate::update::check().and_then(|found| match found {
            Some(release) => {
                crate::update::download(&release, &exe)?;
                Ok(Some(release.version))
            }
            None => Ok(None),
        });
        BUSY.store(false, Ordering::SeqCst);
        let _ = ui.upgrade_in_event_loop(move |ui| match result {
            Ok(Some(version)) => {
                ui.set_update_status(SharedString::from(format!("Version {version} is ready")));
                ui.set_update_ready(SharedString::from(version));
            }
            Ok(None) => ui.set_update_status(SharedString::from("You have the latest version")),
            Err(e) => {
                tracing::warn!("Update check failed: {e:#}");
                ui.set_update_status(SharedString::from("Couldn't check for updates"));
            }
        });
    });
}

/// Returns the timer that repeats the check; dropping it stops them.
fn install_updater(ui: &AppWindow) -> Timer {
    ui.set_app_version(SharedString::from(crate::update::VERSION));
    let timer = Timer::default();
    let Some(exe) = updatable_exe() else {
        ui.set_update_status(SharedString::from("Updates apply to the installed app"));
        return timer;
    };
    crate::update::clean_up(&exe);
    check_for_update(ui.as_weak(), exe.clone());
    {
        let (weak, exe) = (ui.as_weak(), exe.clone());
        timer.start(TimerMode::Repeated, UPDATE_EVERY, move || {
            check_for_update(weak.clone(), exe.clone());
        });
    }
    {
        let (weak, exe) = (ui.as_weak(), exe.clone());
        ui.on_check_updates(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_update_status(SharedString::from("Checking…"));
                check_for_update(ui.as_weak(), exe.clone());
            }
        });
    }
    let weak = ui.as_weak();
    ui.on_restart_to_update(move || {
        let Some(ui) = weak.upgrade() else { return };
        match crate::update::apply(&exe).and_then(|()| crate::update::restart(&exe)) {
            Ok(()) => {
                let _ = slint::quit_event_loop();
            }
            Err(e) => {
                tracing::warn!("Update failed: {e:#}");
                ui.invoke_notify(SharedString::from("Couldn't update"), true);
            }
        }
    });
    timer
}

/// Show the config in the settings fields and mark them as saved.
fn show_config(ui: &AppWindow, cfg: &AppConfig) {
    let duration = cfg.clip_duration_secs as i32;
    let fps = cfg.target_fps as i32;
    let bitrate = (cfg.bitrate_bps / 1_000_000) as i32;
    let token = SharedString::from(cfg.medal_auth_token.clone().unwrap_or_default());
    let webhook = SharedString::from(cfg.webhook_url.clone().unwrap_or_default());

    ui.set_cfg_duration(duration);
    ui.set_cfg_fps(fps);
    ui.set_cfg_bitrate_mbps(bitrate);
    ui.set_cfg_mic_enabled(cfg.mic_enabled);
    ui.set_cfg_mic_gain(cfg.mic_gain);
    ui.set_cfg_medal_token(token.clone());
    ui.set_cfg_webhook_url(webhook.clone());

    let height = cfg.resolution_height as i32;
    let codec = SharedString::from(cfg.codec.as_str());
    let pc_gain = cfg.pc_audio_gain;
    ui.set_cfg_height(height);
    ui.set_cfg_codec(codec.clone());
    ui.set_cfg_gpu(cfg.gpu_encoder);
    ui.set_cfg_pc_enabled(cfg.pc_audio_enabled);
    ui.set_cfg_pc_gain(pc_gain);
    ui.set_cfg_noise(cfg.noise_suppression);
    ui.set_saved_height(height);
    ui.set_saved_codec(codec);
    ui.set_saved_gpu(cfg.gpu_encoder);
    ui.set_saved_pc_enabled(cfg.pc_audio_enabled);
    ui.set_saved_pc_gain(pc_gain);
    ui.set_saved_noise(cfg.noise_suppression);
    ui.set_cfg_sound_volume(cfg.clip_sound_volume);
    ui.set_saved_sound_volume(cfg.clip_sound_volume);
    show_devices(ui, cfg);

    ui.set_saved_duration(duration);
    ui.set_saved_fps(fps);
    ui.set_saved_bitrate_mbps(bitrate);
    ui.set_saved_mic_enabled(cfg.mic_enabled);
    ui.set_saved_mic_gain(cfg.mic_gain);
    ui.set_saved_medal_token(token);
    ui.set_saved_webhook_url(webhook);
}

pub fn run_ui(
    config: AppConfig,
    config_path: PathBuf,
    shared: Arc<SharedState>,
    background: bool,
) -> anyhow::Result<()> {
    let ui = AppWindow::new()?;

    let state_cfg = Rc::new(RefCell::new(config.clone()));
    let clip_entries = Rc::new(RefCell::new(scan_clips(&config)));

    install_toasts(&ui);

    for (path, link) in remembered_uploads(&config.output_dir) {
        set_upload(&path, "uploaded", link);
    }

    refresh_view(&ui, &clip_entries.borrow());
    ui.set_output_path(SharedString::from(config.output_dir.display().to_string()));
    ui.set_hotkey_label(SharedString::from(hotkey_label(config.hotkey_vk)));
    ui.set_status_text(SharedString::from("Replay buffer armed"));
    show_config(&ui, &config);
    let autostart = crate::startup::is_enabled();
    ui.set_cfg_autostart(autostart);
    ui.set_saved_autostart(autostart);

    install_editor(&ui, &state_cfg, &clip_entries);
    install_audio_settings(&ui);
    install_welcome(&ui, &state_cfg, &config_path, &shared);

    // Save Clip Now
    {
        let ui_weak = ui.as_weak();
        let shared = Arc::clone(&shared);
        ui.on_save_clip_now(move || {
            shared.save_requested.store(true, Ordering::Relaxed);
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_status_text(SharedString::from("Capturing the last few seconds…"));
            }
        });
    }

    // Refresh Clips
    {
        let ui_weak = ui.as_weak();
        let state_cfg = Rc::clone(&state_cfg);
        let clip_entries = Rc::clone(&clip_entries);
        ui.on_refresh_clips(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let fresh = scan_clips(&state_cfg.borrow());
                *clip_entries.borrow_mut() = fresh;

                refresh_view(&ui, &clip_entries.borrow());
                ui.set_status_text(SharedString::from("Library refreshed"));
            }
        });
    }

    // Search text, filter, sort, column count or upload state changed
    {
        let ui_weak = ui.as_weak();
        let clip_entries = Rc::clone(&clip_entries);
        ui.on_view_changed(move || {
            if let Some(ui) = ui_weak.upgrade() {
                refresh_view(&ui, &clip_entries.borrow());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_search_changed(move |_| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.invoke_view_changed();
            }
        });
    }

    // Open clips folder
    {
        let state_cfg = Rc::clone(&state_cfg);
        ui.on_open_folder(move || {
            let dir = &state_cfg.borrow().output_dir;
            let _ = std::fs::create_dir_all(dir);
            let _ = std::process::Command::new("explorer").arg(dir).spawn();
        });
    }

    // Play clip
    {
        let clip_entries = Rc::clone(&clip_entries);
        ui.on_play_clip(move |idx| {
            if let Some(entry) = clip_entries.borrow().get(idx as usize) {
                let _ = hidden_command("cmd")
                    .args(["/C", "start", ""])
                    .arg(&entry.path)
                    .spawn();
            }
        });
    }

    // Reveal clip in Explorer
    {
        let clip_entries = Rc::clone(&clip_entries);
        ui.on_reveal_clip(move |idx| {
            if let Some(entry) = clip_entries.borrow().get(idx as usize) {
                let _ = std::process::Command::new("explorer")
                    .arg(format!("/select,{}", entry.path.display()))
                    .spawn();
            }
        });
    }

    // Upload clip (Medal first, webhook fallback)
    {
        let ui_weak = ui.as_weak();
        let state_cfg = Rc::clone(&state_cfg);
        let clip_entries = Rc::clone(&clip_entries);
        ui.on_upload_clip(move |idx| {
            let Some(ui) = ui_weak.upgrade() else { return };

            let path = {
                let entries = clip_entries.borrow();
                let Some(entry) = entries.get(idx as usize) else {
                    return;
                };
                entry.path.clone()
            };

            // Never send the same clip twice.
            let sent = UPLOADS.lock().is_ok_and(|u| {
                u.get(&path)
                    .is_some_and(|(status, _)| matches!(*status, "uploading" | "uploaded"))
            });
            if sent {
                ui.invoke_notify(SharedString::from("This clip is already uploaded"), false);
                return;
            }

            let uploader: Option<Box<dyn ClipUploader>> = {
                let cfg = state_cfg.borrow();
                if let Some(ref token) = cfg.medal_auth_token {
                    Some(Box::new(MedalUploader::new(token.clone())))
                } else if let Some(ref url) = cfg.webhook_url {
                    Some(Box::new(WebhookUploader { url: url.clone() }))
                } else {
                    None
                }
            };

            let Some(uploader) = uploader else {
                let message = "Add a Medal token or webhook in Settings";
                ui.set_status_text(SharedString::from(message));
                ui.invoke_notify(SharedString::from(message), true);
                return;
            };

            set_upload(&path, "uploading", String::new());
            ui.invoke_view_changed();
            ui.set_status_text(SharedString::from("Uploading clip…"));

            let weak = ui.as_weak();
            std::thread::spawn(move || {
                let result = uploader.upload(&path);
                match &result {
                    Ok(msg) => {
                        let link = share_link(msg).unwrap_or_default();
                        if let Err(e) = remember_upload(&path, &link) {
                            tracing::warn!("Could not remember this upload: {e}");
                        }
                        set_upload(&path, "uploaded", link)
                    }
                    Err(_) => set_upload(&path, "error", String::new()),
                }
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak.upgrade() else { return };
                    ui.invoke_view_changed();
                    match result {
                        Ok(_) => {
                            ui.set_status_text(SharedString::from("Clip uploaded"));
                            ui.invoke_notify(SharedString::from("Clip uploaded"), false);
                        }
                        Err(e) => {
                            // `:#` keeps the reason, not just the outermost context.
                            ui.set_status_text(SharedString::from(format!("Upload failed: {e:#}")));
                            ui.invoke_notify(SharedString::from("Upload failed"), true);
                        }
                    }
                });
            });
        });
    }

    // Copy a finished upload's share link
    {
        let ui_weak = ui.as_weak();
        let clip_entries = Rc::clone(&clip_entries);
        ui.on_copy_link(move |idx| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let link = clip_entries.borrow().get(idx as usize).and_then(|e| {
                let uploads = UPLOADS.lock().ok()?;
                uploads.get(&e.path).map(|(_, link)| link.clone())
            });
            let Some(link) = link else { return };
            match copy_to_clipboard(&link) {
                Ok(()) => ui.invoke_notify(SharedString::from("Link copied"), false),
                Err(_) => ui.invoke_notify(SharedString::from("Couldn't copy the link"), true),
            }
        });
    }

    // Save settings
    {
        let ui_weak = ui.as_weak();
        let state_cfg = Rc::clone(&state_cfg);
        let shared = Arc::clone(&shared);
        ui.on_save_settings(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let mut cfg = state_cfg.borrow_mut();
            cfg.clip_duration_secs = ui.get_cfg_duration().max(5) as u32;
            cfg.target_fps = ui.get_cfg_fps().max(15) as u32;
            cfg.resolution_height = ui.get_cfg_height().max(0) as u32;
            cfg.codec = ui.get_cfg_codec().to_string();
            cfg.gpu_encoder = ui.get_cfg_gpu();
            cfg.pc_audio_enabled = ui.get_cfg_pc_enabled();
            cfg.pc_audio_gain = ui.get_cfg_pc_gain();
            cfg.noise_suppression = ui.get_cfg_noise();
            cfg.clip_sound_volume = ui.get_cfg_sound_volume();
            cfg.mic_device = picked_mic(&ui);
            cfg.output_devices = ui
                .get_output_devices()
                .iter()
                .filter(|d| d.selected && !d.id.is_empty())
                .map(|d| d.id.to_string())
                .collect();
            cfg.bitrate_bps = (ui.get_cfg_bitrate_mbps().max(2) as u32) * 1_000_000;
            cfg.mic_enabled = ui.get_cfg_mic_enabled();
            cfg.mic_gain = ui.get_cfg_mic_gain();

            let tok = ui.get_cfg_medal_token().to_string();
            cfg.medal_auth_token = if tok.trim().is_empty() {
                None
            } else {
                Some(tok.trim().to_string())
            };

            let wh = ui.get_cfg_webhook_url().to_string();
            cfg.webhook_url = if wh.trim().is_empty() {
                None
            } else {
                Some(wh.trim().to_string())
            };

            // Kept in the registry rather than config.json.
            let autostart = ui.get_cfg_autostart();
            if autostart != ui.get_saved_autostart() {
                match crate::startup::set_enabled(autostart) {
                    Ok(()) => ui.set_saved_autostart(autostart),
                    Err(e) => {
                        tracing::warn!("Start with Windows: {e:#}");
                        ui.invoke_notify(SharedString::from("Couldn't change startup"), true);
                    }
                }
            }

            match serde_json::to_string_pretty(&*cfg)
                .map_err(anyhow::Error::from)
                .and_then(|j| std::fs::write(&config_path, j).map_err(anyhow::Error::from))
            {
                Ok(()) => {
                    show_config(&ui, &cfg);
                    if let Ok(mut pending) = shared.new_config.lock() {
                        *pending = Some(cfg.clone());
                    }
                    ui.set_hotkey_label(SharedString::from(hotkey_label(cfg.hotkey_vk)));
                    ui.set_status_text(SharedString::from(
                        "Settings saved · replay buffer restarted",
                    ));
                    ui.invoke_notify(SharedString::from("Settings saved"), false);
                }
                Err(e) => {
                    ui.set_status_text(SharedString::from(format!("Save failed: {e}")));
                    ui.invoke_notify(SharedString::from("Couldn't save settings"), true);
                }
            }
        });
    }

    // Poll the shared clip counter so hotkey captures auto-refresh the grid.
    let last_saved = Rc::new(RefCell::new(0usize));
    let timer = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let shared = Arc::clone(&shared);
        let state_cfg = Rc::clone(&state_cfg);
        let clip_entries = Rc::clone(&clip_entries);
        let last_saved = Rc::clone(&last_saved);
        timer.start(TimerMode::Repeated, Duration::from_millis(500), move || {
            let count = shared.clips_saved.load(Ordering::Relaxed);
            if let Some(ui) = ui_weak.upgrade() {
                if count != *last_saved.borrow() {
                    *last_saved.borrow_mut() = count;

                    let fresh = scan_clips(&state_cfg.borrow());
                    *clip_entries.borrow_mut() = fresh;

                    refresh_view(&ui, &clip_entries.borrow());
                    ui.set_status_text(SharedString::from("Clip saved to your library"));
                    ui.invoke_notify(SharedString::from("Clip saved"), false);
                }
            }
        });
    }

    let _update_timer = install_updater(&ui);

    // Closing the window only hides it; recording carries on until Quit.
    let tray = AppTray::new()?;
    tray.set_hotkey(SharedString::from(hotkey_label(config.hotkey_vk)));
    {
        let ui_weak = ui.as_weak();
        tray.on_open(move || {
            if let Some(ui) = ui_weak.upgrade() {
                bring_up(&ui);
            }
        });
        let ui_weak = ui.as_weak();
        tray.on_save_clip(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.invoke_save_clip_now();
            }
        });
        tray.on_quit(|| {
            let _ = slint::quit_event_loop();
        });
        single_instance::on_second_launch(ui.as_weak());
    }

    if !background || config.first_run {
        ui.show()?;
    }
    tray.show()?;
    slint::run_event_loop_until_quit()?;
    // A downloaded update that was not restarted into takes effect next time.
    if !ui.get_update_ready().is_empty()
        && let Some(exe) = updatable_exe()
    {
        let _ = crate::update::apply(&exe);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::toggle_output;

    #[test]
    fn welcome_answers_need_a_folder_and_a_plausible_token() {
        let dir = std::env::temp_dir().join(format!("rm_welcome_{}", std::process::id()));
        let path = dir.display().to_string();
        assert!(super::check_welcome("  ", "").is_err());
        assert!(super::check_welcome(&path, "hello").is_err());
        assert_eq!(super::check_welcome(&path, " ").unwrap(), (dir.clone(), None));
        let (_, token) = super::check_welcome(&path, " 12,mdl_abc ").unwrap();
        assert_eq!(token.as_deref(), Some("12,mdl_abc"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn uploads_are_remembered_until_the_file_changes() {
        let dir = std::env::temp_dir().join(format!("rm_uploads_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("clip_1.mp4");
        std::fs::write(&clip, b"video").unwrap();
        super::remember_upload(&clip, "https://medal.tv/x").unwrap();
        assert_eq!(
            super::remembered_uploads(&dir),
            vec![(clip.clone(), "https://medal.tv/x".to_string())]
        );
        std::fs::write(&clip, b"edited video").unwrap();
        assert!(super::remembered_uploads(&dir).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn output_picker_falls_back_to_the_default() {
        let mut picked = [true, false, false];
        toggle_output(&mut picked, 2);
        assert_eq!(picked, [false, false, true]);
        toggle_output(&mut picked, 1);
        assert_eq!(picked, [false, true, true]);
        toggle_output(&mut picked, 0);
        assert_eq!(picked, [true, false, false]);
        toggle_output(&mut picked, 1);
        toggle_output(&mut picked, 1);
        assert_eq!(picked, [true, false, false]);
    }

    use super::{clock, edited_copy_path, hotkey_label, layout_grid, share_link};
    use crate::editor::SECOND;
    use std::path::Path;

    #[test]
    fn edited_copies_keep_the_original_capture_time_in_their_name() {
        let copy = edited_copy_path(Path::new("nowhere/clip_100_edit3.mp4"));
        assert_eq!(copy, Path::new("nowhere/clip_100_edit.mp4"));
        assert_eq!(super::clip_timestamp(&copy, "clip_100_edit"), 100);
        assert_eq!(clock(65 * SECOND + SECOND / 2), "1:05.5");
    }

    #[test]
    fn grid_starts_each_month_on_a_new_row() {
        let months: Vec<String> = ["Nov", "Oct", "Oct", "Oct"].map(String::from).to_vec();
        let (slots, headers, rows) = layout_grid(&months, 2);
        assert_eq!(slots, [(0, 0, 0), (1, 0, 1), (1, 1, 1), (2, 0, 1)]);
        assert_eq!((headers.len(), headers[1].row, rows), (2, 1, 3));
    }

    #[test]
    fn ungrouped_grid_has_no_headers() {
        let (slots, headers, rows) = layout_grid(&vec![String::new(); 3], 3);
        assert_eq!((slots.len(), headers.len(), rows), (3, 0, 1));
    }

    #[test]
    fn hotkey_label_names_function_keys() {
        assert_eq!(hotkey_label(0x77), "F8");
    }

    #[test]
    fn share_link_reads_medal_json_body() {
        let msg = r#"Uploaded to Medal.tv: {"url":"https:\/\/medal.tv\/clips\/abc","id":1}"#;
        assert_eq!(share_link(msg).as_deref(), Some("https://medal.tv/clips/abc"));
    }

    #[test]
    fn share_link_never_returns_the_webhook_url() {
        assert_eq!(share_link("Uploaded to https://discord.com/api/webhooks/1/secret"), None);
        assert_eq!(share_link("Uploaded to Medal.tv: ok"), None);
    }
}
