#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use engine::{DeviceInfo, Engine, OutputInfo, TrackInfo, TrackStatus};
use std::sync::{Arc, Mutex};
use tauri::State;

#[derive(Default)]
struct App(Mutex<Option<Arc<Engine>>>);

/// Clone the running engine out of the lock so long operations never block other commands.
fn get(app: &State<App>) -> Result<Arc<Engine>, String> {
    app.0
        .lock()
        .map_err(|e| e.to_string())?
        .clone()
        .ok_or_else(|| "Engine is not running. Start audio first.".to_string())
}

#[tauri::command]
fn list_devices() -> Vec<DeviceInfo> {
    engine::list_devices()
}

#[tauri::command]
fn start_engine(app: State<App>, device: Option<String>) -> Result<OutputInfo, String> {
    let mut guard = app.0.lock().map_err(|e| e.to_string())?;
    *guard = None; // drop any running engine first so the device is free
    let eng = Engine::start(device)?;
    let info = eng.info.clone();
    *guard = Some(Arc::new(eng));
    Ok(info)
}

#[tauri::command]
fn stop_engine(app: State<App>) -> Result<(), String> {
    *app.0.lock().map_err(|e| e.to_string())? = None;
    Ok(())
}

#[tauri::command]
fn test_channel(app: State<App>, channel: u32) -> Result<(), String> {
    get(&app)?.test_channel(channel);
    Ok(())
}

#[tauri::command]
fn pan_test(app: State<App>, azimuth: f32) -> Result<(), String> {
    get(&app)?.pan_test(azimuth);
    Ok(())
}

#[tauri::command]
fn silence(app: State<App>) -> Result<(), String> {
    get(&app)?.silence();
    Ok(())
}

#[tauri::command]
fn set_monitor(app: State<App>, binaural: bool) -> Result<(), String> {
    get(&app)?.set_monitor(binaural);
    Ok(())
}

#[tauri::command]
async fn add_track(app: State<'_, App>, path: String) -> Result<TrackInfo, String> {
    let eng = get(&app)?;
    tauri::async_runtime::spawn_blocking(move || eng.add_track(&path))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
fn remove_track(app: State<App>, id: usize) -> Result<(), String> {
    get(&app)?.remove_track(id)
}

#[tauri::command]
fn play(app: State<App>) -> Result<(), String> {
    get(&app)?.play();
    Ok(())
}

#[tauri::command]
fn pause(app: State<App>) -> Result<(), String> {
    get(&app)?.pause();
    Ok(())
}

#[tauri::command]
fn seek(app: State<App>, seconds: f64) -> Result<(), String> {
    get(&app)?.seek(seconds);
    Ok(())
}

#[tauri::command]
fn set_track(
    app: State<App>, id: usize, gain_db: f32, center: f32, width: f32, mute: bool, solo: bool,
) -> Result<(), String> {
    get(&app)?.set_track(id, gain_db, center, width, mute, solo);
    Ok(())
}

#[tauri::command]
fn track_status(app: State<App>) -> Result<TrackStatus, String> {
    Ok(get(&app)?.status())
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(App::default())
        .invoke_handler(tauri::generate_handler![
            list_devices, start_engine, stop_engine, test_channel, pan_test, silence,
            set_monitor, add_track, remove_track, play, pause, seek, set_track, track_status
        ])
        .run(tauri::generate_context!())
        .expect("error while running Surround Mixer");
}
