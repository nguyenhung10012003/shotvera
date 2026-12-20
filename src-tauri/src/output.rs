//! Everything that leaves the editor: clipboard, files, pinned windows and the local history.

use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::RgbaImage;
use serde::{Deserialize, Serialize};
use tauri::ipc::{InvokeBody, Request, Response};
use tauri::{AppHandle, Manager, State, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;

use crate::{capture, platform, settings, AppState};

pub const PIN_PREFIX: &str = "pin-";
const HISTORY_LIMIT: usize = 60;
const THUMB_MAX_EDGE: u32 = 480;
static PIN_COUNTER: AtomicU64 = AtomicU64::new(1);

pub struct PinImage {
    image: RgbaImage,
    css_width: f64,
    css_height: f64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PinMeta {
    width: u32,
    height: u32,
    css_width: f64,
    css_height: f64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryItem {
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    thumb: Option<String>,
    created_ms: u64,
    /// For screen recordings: the video file this thumbnail stands for.
    #[serde(skip_serializing_if = "Option::is_none")]
    video: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_ms: Option<u64>,
}

/// Sidecar (`<thumbnail>.json`) that turns a history thumbnail into a recording entry.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordingInfo {
    video: String,
    duration_ms: u64,
}

fn recording_info(thumbnail: &Path) -> Option<RecordingInfo> {
    serde_json::from_slice(&fs::read(thumbnail.with_extension("json")).ok()?).ok()
}

pub fn notify(app: &AppHandle, title: &str, body: &str) {
    let _ = app.notification().builder().title(title).body(body).show();
}

fn header<T: std::str::FromStr>(request: &Request<'_>, name: &str) -> Result<T, String> {
    request
        .headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| format!("missing or invalid header {name}"))
}

/// Reads an RGBA image sent from the webview as a raw IPC body with x-width / x-height headers.
fn read_image(request: &Request<'_>) -> Result<RgbaImage, String> {
    let InvokeBody::Raw(bytes) = request.body() else {
        return Err("expected raw image bytes".into());
    };
    let width: u32 = header(request, "x-width")?;
    let height: u32 = header(request, "x-height")?;
    if bytes.len() != width as usize * height as usize * 4 {
        return Err(format!(
            "image is {} bytes, expected {}x{}x4",
            bytes.len(),
            width,
            height
        ));
    }
    RgbaImage::from_raw(width, height, bytes.clone()).ok_or_else(|| "invalid image buffer".into())
}

fn copy_to_clipboard(app: &AppHandle, image: &RgbaImage) -> Result<(), String> {
    let state = app.state::<AppState>();
    let mut guard = state.clipboard.lock().map_err(|e| e.to_string())?;
    if guard.is_none() {
        *guard = Some(arboard::Clipboard::new().map_err(|e| e.to_string())?);
    }
    let clipboard = guard.as_mut().ok_or("clipboard unavailable")?;
    // arboard hands an autoreleased NSImage to the pasteboard. Without a pool it is never freed
    // here, because the callers are async commands on long-lived tokio threads.
    platform::autoreleasepool(|| {
        clipboard.set_image(arboard::ImageData {
            width: image.width() as usize,
            height: image.height() as usize,
            bytes: std::borrow::Cow::Borrowed(image.as_raw()),
        })
    })
    .map_err(|e| e.to_string())
}

fn encode(path: &Path, image: &RgbaImage) -> Result<(), String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("png")
        .to_ascii_lowercase();
    let file = BufWriter::new(File::create(path).map_err(|e| e.to_string())?);
    match ext.as_str() {
        "jpg" | "jpeg" => {
            let rgb = image::DynamicImage::ImageRgba8(image.clone()).to_rgb8();
            JpegEncoder::new_with_quality(file, 92)
                .encode_image(&rgb)
                .map_err(|e| e.to_string())
        }
        _ => image
            .write_with_encoder(PngEncoder::new_with_quality(
                file,
                CompressionType::Fast,
                FilterType::Adaptive,
            ))
            .map_err(|e| e.to_string()),
    }
}

fn timestamp_name(ext: &str) -> String {
    format!(
        "Shotvera {}.{ext}",
        chrono::Local::now().format("%Y-%m-%d at %H.%M.%S")
    )
}

pub fn recording_name(ext: &str) -> String {
    format!(
        "Shotvera Recording {}.{ext}",
        chrono::Local::now().format("%Y-%m-%d at %H.%M.%S")
    )
}

pub fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let (stem, ext) = name.rsplit_once('.').unwrap_or((name, "png"));
    (2..)
        .map(|n| dir.join(format!("{stem} ({n}).{ext}")))
        .find(|p| !p.exists())
        .unwrap_or(candidate)
}

fn history_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("history");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

fn thumb_path(item_path: &Path) -> Option<PathBuf> {
    let parent = item_path.parent()?;
    let stem = item_path.file_stem()?;
    let mut name = stem.to_os_string();
    name.push(".jpg");
    Some(parent.join("thumbs").join(name))
}

/// Writes a small JPEG preview thumbnail next to a full-resolution history screenshot so the tray
/// popover does not have to decode multiple 2K/4K PNGs into WebView2 memory.
fn write_thumbnail(item_path: &Path, image: &RgbaImage) -> Option<PathBuf> {
    let out = thumb_path(item_path)?;
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent).ok()?;
    }
    let (w, h) = image.dimensions();
    let resized = if w > THUMB_MAX_EDGE || h > THUMB_MAX_EDGE {
        let scale = THUMB_MAX_EDGE as f64 / w.max(h) as f64;
        let tw = ((w as f64 * scale).round() as u32).max(1);
        let th = ((h as f64 * scale).round() as u32).max(1);
        image::imageops::thumbnail(image, tw, th)
    } else {
        image.clone()
    };
    let rgb = image::DynamicImage::ImageRgba8(resized).to_rgb8();
    let file = BufWriter::new(File::create(&out).ok()?);
    JpegEncoder::new_with_quality(file, 82)
        .encode_image(&rgb)
        .ok()?;
    Some(out)
}

/// Stores a copy in the history folder on a background thread and trims old entries.
fn remember(app: &AppHandle, image: RgbaImage) {
    let Ok(dir) = history_dir(app) else { return };
    std::thread::spawn(move || {
        let path = unique_path(&dir, &timestamp_name("png"));
        if let Err(err) = encode(&path, &image) {
            log::warn!("history save failed: {err}");
            return;
        }
        let _ = write_thumbnail(&path, &image);
        trim_history(&dir);
    });
}

fn trim_history(dir: &Path) {
    let mut items = list_dir(dir);
    if items.len() > HISTORY_LIMIT {
        for old in items.drain(HISTORY_LIMIT..) {
            let path = PathBuf::from(old.path);
            let _ = fs::remove_file(path.with_extension("json"));
            if let Some(thumb) = thumb_path(&path) {
                let _ = fs::remove_file(thumb);
            }
            let _ = fs::remove_file(path);
        }
    }
}

/// Adds a finished recording to the history: a thumbnail plus a sidecar pointing at the video.
/// The video itself stays in the save folder.
pub fn remember_recording(
    app: &AppHandle,
    thumbnail: Option<RgbaImage>,
    video: &Path,
    duration: std::time::Duration,
) {
    let Ok(dir) = history_dir(app) else { return };
    let thumbnail = thumbnail
        .unwrap_or_else(|| RgbaImage::from_pixel(320, 200, image::Rgba([30, 30, 34, 255])));
    let path = unique_path(&dir, &timestamp_name("png"));
    let info = RecordingInfo {
        video: video.to_string_lossy().into_owned(),
        duration_ms: duration.as_millis() as u64,
    };
    let saved = encode(&path, &thumbnail).and_then(|()| {
        let json = serde_json::to_vec(&info).map_err(|e| e.to_string())?;
        fs::write(path.with_extension("json"), json).map_err(|e| e.to_string())
    });
    match saved {
        Ok(()) => trim_history(&dir),
        Err(err) => log::warn!("could not add the recording to the history: {err}"),
    }
}

fn list_dir(dir: &Path) -> Vec<HistoryItem> {
    let mut items: Vec<HistoryItem> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "png"))
        .map(|e| {
            let path = e.path();
            let info = recording_info(&path);
            let thumb = thumb_path(&path)
                .filter(|t| t.exists())
                .map(|t| t.to_string_lossy().into_owned());
            HistoryItem {
                created_ms: e
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_millis() as u64),
                path: path.to_string_lossy().into_owned(),
                thumb,
                duration_ms: info.as_ref().map(|i| i.duration_ms),
                video: info.map(|i| i.video),
            }
        })
        .collect();
    items.sort_by_key(|item| std::cmp::Reverse(item.created_ms));
    items
}

/// Resolves `path` and checks it lives inside the history folder (the webview must not reach elsewhere).
fn history_file(app: &AppHandle, path: &str) -> Result<PathBuf, String> {
    let dir = history_dir(app)?
        .canonicalize()
        .map_err(|e| e.to_string())?;
    let file = Path::new(path).canonicalize().map_err(|e| e.to_string())?;
    if file.starts_with(&dir) {
        Ok(file)
    } else {
        Err("path is outside the history folder".into())
    }
}

#[tauri::command]
pub async fn copy_image(app: AppHandle, request: Request<'_>) -> Result<(), String> {
    let image = read_image(&request)?;
    copy_to_clipboard(&app, &image)?;
    remember(&app, image);
    Ok(())
}

#[tauri::command]
pub async fn quick_save(app: AppHandle, request: Request<'_>) -> Result<String, String> {
    let image = read_image(&request)?;
    let dir = settings::save_dir(&app);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = unique_path(&dir, &timestamp_name(&settings::save_format(&app)));
    encode(&path, &image)?;
    capture::hide_overlays_async(&app)?;
    notify(
        &app,
        crate::i18n::tr(&app, crate::i18n::Text::ImageSaved),
        &path.to_string_lossy(),
    );
    remember(&app, image);
    Ok(path.to_string_lossy().into_owned())
}

fn save_with_dialog(app: &AppHandle, image: &RgbaImage) -> Result<Option<String>, String> {
    let dir = settings::save_dir(app);
    let picked = app
        .dialog()
        .file()
        .set_title(crate::i18n::tr(app, crate::i18n::Text::SaveDialogTitle))
        .set_directory(&dir)
        .set_file_name(timestamp_name(&settings::save_format(app)))
        .add_filter("PNG", &["png"])
        .add_filter("JPEG", &["jpg", "jpeg"])
        .blocking_save_file();
    let Some(picked) = picked else {
        return Ok(None);
    };
    let mut path = picked.into_path().map_err(|e| e.to_string())?;
    if path.extension().is_none() {
        path.set_extension("png");
    }
    encode(&path, image)?;
    Ok(Some(path.to_string_lossy().into_owned()))
}

#[tauri::command]
pub async fn save_as(app: AppHandle, request: Request<'_>) -> Result<Option<String>, String> {
    let image = read_image(&request)?;
    // The overlay sits above everything, so get it out of the way before the native dialog opens.
    capture::hide_overlays_async(&app)?;
    let saved = save_with_dialog(&app, &image)?;
    if saved.is_some() {
        remember(&app, image);
    }
    Ok(saved)
}

/// Opens an always-on-top window showing `image` at `css_width`×`css_height` CSS pixels.
/// `position` is the window's top-left in global units; `None` centers it.
fn open_pin(
    app: &AppHandle,
    image: RgbaImage,
    css_width: f64,
    css_height: f64,
    position: Option<(f64, f64)>,
) -> Result<(), String> {
    let id = PIN_COUNTER.fetch_add(1, Ordering::SeqCst).to_string();
    app.state::<AppState>()
        .pins
        .lock()
        .map_err(|e| e.to_string())?
        .insert(
            id.clone(),
            PinImage {
                image,
                css_width,
                css_height,
            },
        );
    let window = WebviewWindowBuilder::new(
        app,
        format!("{PIN_PREFIX}{id}"),
        WebviewUrl::App(format!("index.html#pin?id={id}").into()),
    )
    .title("Shotvera Pin")
    .decorations(false)
    .resizable(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .shadow(true)
    .inner_size(css_width, css_height)
    .focused(true)
    .build()
    .map_err(|e| e.to_string())?;
    match position {
        Some((x, y)) => {
            let position: tauri::Position = if cfg!(target_os = "macos") {
                tauri::LogicalPosition::new(x, y).into()
            } else {
                tauri::PhysicalPosition::new(x.round() as i32, y.round() as i32).into()
            };
            let _ = window.set_position(position);
        }
        None => {
            let _ = window.center();
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn pin_image(app: AppHandle, request: Request<'_>) -> Result<(), String> {
    let image = read_image(&request)?;
    // Top-left of the selection in global units (points on macOS, physical pixels elsewhere).
    let x: f64 = header(&request, "x-x")?;
    let y: f64 = header(&request, "x-y")?;
    let css_width: f64 = header(&request, "x-css-w")?;
    let css_height: f64 = header(&request, "x-css-h")?;
    open_pin(&app, image.clone(), css_width, css_height, Some((x, y)))?;
    remember(&app, image);
    Ok(())
}

/// Pins a screenshot from the history, centered, at the primary monitor's pixel density and at
/// most 80% of that monitor's size.
#[tauri::command]
pub async fn pin_history_item(app: AppHandle, path: String) -> Result<(), String> {
    let file = history_file(&app, &path)?;
    let image = image::open(file).map_err(|e| e.to_string())?.to_rgba8();
    // xcap reads NSScreen, and this runs on a tokio worker thread (see platform::autoreleasepool).
    let (scale, max_w, max_h) = platform::autoreleasepool(|| {
        let primary = xcap::Monitor::all()
            .ok()
            .and_then(|all| all.into_iter().find(|m| m.is_primary().unwrap_or(false)));
        primary
            .map(|m| {
                let scale = m.scale_factor().unwrap_or(1.0) as f64;
                let (w, h) = (
                    m.width().unwrap_or(1440) as f64,
                    m.height().unwrap_or(900) as f64,
                );
                // Monitor sizes are points on macOS and physical pixels elsewhere.
                let css = if cfg!(target_os = "macos") {
                    1.0
                } else {
                    1.0 / scale
                };
                (scale, w * css * 0.8, h * css * 0.8)
            })
            .unwrap_or((1.0, 1200.0, 800.0))
    });
    let mut css_w = image.width() as f64 / scale;
    let mut css_h = image.height() as f64 / scale;
    let fit = (max_w / css_w).min(max_h / css_h).min(1.0);
    css_w *= fit;
    css_h *= fit;
    open_pin(&app, image, css_w.round(), css_h.round(), None)
}

pub fn forget_pin(app: &AppHandle, label: &str) {
    if let Some(id) = label.strip_prefix(PIN_PREFIX) {
        if let Ok(mut pins) = app.state::<AppState>().pins.lock() {
            pins.remove(id);
        }
    }
}

#[tauri::command]
pub fn pin_meta(state: State<'_, AppState>, id: String) -> Result<PinMeta, String> {
    let pins = state.pins.lock().map_err(|e| e.to_string())?;
    let pin = pins.get(&id).ok_or("unknown pin")?;
    Ok(PinMeta {
        width: pin.image.width(),
        height: pin.image.height(),
        css_width: pin.css_width,
        css_height: pin.css_height,
    })
}

#[tauri::command]
pub async fn pin_frame(state: State<'_, AppState>, id: String) -> Result<Response, String> {
    let pins = state.pins.lock().map_err(|e| e.to_string())?;
    let pin = pins.get(&id).ok_or("unknown pin")?;
    Ok(Response::new(pin.image.as_raw().clone()))
}

#[tauri::command]
pub async fn copy_pin(app: AppHandle, id: String) -> Result<(), String> {
    let image = {
        let state = app.state::<AppState>();
        let pins = state.pins.lock().map_err(|e| e.to_string())?;
        pins.get(&id).ok_or("unknown pin")?.image.clone()
    };
    copy_to_clipboard(&app, &image)
}

#[tauri::command]
pub async fn save_pin_as(app: AppHandle, id: String) -> Result<Option<String>, String> {
    let image = {
        let state = app.state::<AppState>();
        let pins = state.pins.lock().map_err(|e| e.to_string())?;
        pins.get(&id).ok_or("unknown pin")?.image.clone()
    };
    save_with_dialog(&app, &image)
}

#[tauri::command]
pub fn list_history(app: AppHandle) -> Result<Vec<HistoryItem>, String> {
    let mut items = list_dir(&history_dir(&app)?);
    // Backfill small thumbnails for recent existing screenshots so older history also stays light.
    for item in items.iter_mut().take(12) {
        if item.thumb.is_none() && item.video.is_none() {
            let path = Path::new(&item.path);
            if let Ok(img) = image::open(path) {
                if let Some(thumb) = write_thumbnail(path, &img.to_rgba8()) {
                    item.thumb = Some(thumb.to_string_lossy().into_owned());
                }
            }
        }
    }
    Ok(items)
}

#[tauri::command]
pub fn delete_history(app: AppHandle, path: String) -> Result<(), String> {
    // For a recording this removes the entry only; the video stays in the save folder.
    let file = history_file(&app, &path)?;
    let _ = fs::remove_file(file.with_extension("json"));
    if let Some(thumb) = thumb_path(&file) {
        let _ = fs::remove_file(thumb);
    }
    fs::remove_file(file).map_err(|e| e.to_string())
}

/// The video behind a history entry. Only paths written by Shotvera itself are accepted.
fn recording_video(app: &AppHandle, path: &str) -> Result<PathBuf, String> {
    let info = recording_info(&history_file(app, path)?).ok_or("this item is not a recording")?;
    let video = PathBuf::from(info.video);
    if video.exists() {
        Ok(video)
    } else {
        Err("the recording was moved or deleted".into())
    }
}

#[tauri::command]
pub fn open_recording(app: AppHandle, path: String) -> Result<(), String> {
    let video = recording_video(&app, &path)?;
    app.opener()
        .open_path(video.to_string_lossy(), None::<&str>)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn reveal_recording(app: AppHandle, path: String) -> Result<(), String> {
    let video = recording_video(&app, &path)?;
    app.opener()
        .reveal_item_in_dir(video)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn copy_history_item(app: AppHandle, path: String) -> Result<(), String> {
    let file = history_file(&app, &path)?;
    let image = image::open(file).map_err(|e| e.to_string())?.to_rgba8();
    copy_to_clipboard(&app, &image)
}

#[tauri::command]
pub fn open_save_folder(app: AppHandle) -> Result<(), String> {
    let dir = settings::save_dir(&app);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    app.opener()
        .open_path(dir.to_string_lossy(), None::<&str>)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn resolved_save_dir(app: AppHandle) -> String {
    settings::save_dir(&app).to_string_lossy().into_owned()
}
