#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod files;
mod identity;
mod net;
mod proto;
mod session;
mod transfer;
mod trust;

use std::{os::windows::ffi::OsStrExt, path::Path, sync::Arc, time::Duration};

use serde::Serialize;
use tauri::{DragDropEvent, Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_dialog::DialogExt;
use windows_sys::Win32::{
    Foundation::{GetLastError, ERROR_ALREADY_EXISTS},
    System::Threading::{
        CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE, INFINITE,
    },
    UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
};

use crate::{
    app::{Core, Snapshot, Status},
    session::Cmd,
};

type Shared<'a> = State<'a, Arc<Core>>;

#[tauri::command]
fn snapshot(core: Shared) -> Snapshot {
    core.snapshot()
}

#[tauri::command]
fn set_visible(core: Shared, visible: bool) {
    core.set_visible(visible);
}

#[tauri::command]
fn set_name(core: Shared, name: String) {
    core.set_name(&name);
}

/// Which friend dropped files should go to.
#[tauri::command]
fn set_active(core: Shared, id: Option<String>) {
    core.lock().active = id;
}

#[tauri::command]
async fn connect(core: Shared<'_>, id: String) -> Result<(), String> {
    core.connect(&id);
    Ok(())
}

#[tauri::command]
fn pair_answer(core: Shared, id: String, yes: bool) {
    core.command(&id, Cmd::PairAnswer(yes));
}

#[tauri::command]
fn disconnect(core: Shared, id: String) {
    core.disconnect(&id);
}

#[tauri::command]
fn forget(core: Shared, id: String) {
    core.forget(&id);
}

#[tauri::command]
fn block(core: Shared, id: String) {
    core.block(&id);
}

#[tauri::command]
fn unblock(core: Shared, id: String) {
    core.unblock(&id);
}

/// The only way files are chosen: the screen never hands us a path.
#[tauri::command]
async fn pick_and_send(app: tauri::AppHandle, core: Shared<'_>, id: String, kind: String) -> Result<(), String> {
    let core = core.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut dialog = app.dialog().file();
        if let Some(window) = app.get_webview_window("main") {
            dialog = dialog.set_parent(&window);
        }
        let picked = match kind.as_str() {
            "folder" => dialog.blocking_pick_folder().map(|f| vec![f]),
            "photos" => dialog
                .add_filter("Photos", &["jpg", "jpeg", "png", "gif", "webp", "bmp", "heic", "tif", "tiff", "raw", "dng"])
                .blocking_pick_files(),
            _ => dialog.blocking_pick_files(),
        };
        let Some(picked) = picked else { return Ok(()) };
        let paths: Vec<_> = picked.into_iter().filter_map(|f| f.into_path().ok()).collect();
        core.send_paths(&id, &paths)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn answer_offer(core: Shared, id: String, accept: bool) {
    core.answer_offer(&id, accept);
}

#[tauri::command]
fn cancel_transfer(core: Shared, id: String) {
    core.cancel_transfer(&id);
}

#[tauri::command]
fn clear_transfer(core: Shared, id: String) {
    core.clear_transfer(&id);
}

#[derive(Serialize)]
struct FileRow {
    path: String,
    size: u64,
    risky: bool,
}

#[tauri::command]
fn transfer_files(core: Shared, id: String) -> Vec<FileRow> {
    let files = core.lock().transfer(&id).map(|t| t.files.clone()).unwrap_or_default();
    files.iter().map(|f| FileRow { path: f.path.clone(), size: f.size, risky: files::is_risky(&f.path) }).collect()
}

/// Opens the folder a transfer was saved in. Only ever a folder, never a file.
#[tauri::command]
fn open_folder(core: Shared, id: String) {
    let folder = core.lock().transfer(&id).map(|t| t.folder.clone()).filter(|f| f.is_dir());
    explore(&folder.unwrap_or_else(|| core.downloads.clone()));
}

fn explore(folder: &Path) {
    if !folder.is_dir() {
        return;
    }
    let path: Vec<u16> = folder.as_os_str().encode_wide().chain([0]).collect();
    let verb: Vec<u16> = "explore\0".encode_utf16().collect();
    unsafe {
        ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), path.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL);
    }
}

/// The bytes of one received picture, for its thumbnail.
#[tauri::command]
fn thumbnail(core: Shared, id: String, index: usize) -> Result<tauri::ipc::Response, String> {
    let path = core
        .lock()
        .transfer(&id)
        .filter(|t| t.incoming && t.status == Status::Done && t.photos.contains(&index))
        .and_then(|t| t.saved.get(index).cloned())
        .ok_or("No picture there.")?;
    let meta = std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > session::PREVIEW_MAX {
        return Err("No picture there.".into());
    }
    std::fs::read(path).map(tauri::ipc::Response::new).map_err(|e| e.to_string())
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// One copy per profile. A second launch asks the first to come forward and quits.
/// Returns the event the first copy listens on, or `None` to quit.
fn single_instance(profile: &str) -> Option<usize> {
    let mutex = wide(&format!("Local\\Beside-{profile}"));
    let event = wide(&format!("Local\\Beside-show-{profile}"));
    unsafe {
        // The handles are deliberately kept open for the life of the process.
        CreateMutexW(std::ptr::null(), 0, mutex.as_ptr());
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let show = OpenEventW(EVENT_MODIFY_STATE, 0, event.as_ptr());
            if !show.is_null() {
                SetEvent(show);
            }
            return None;
        }
        Some(CreateEventW(std::ptr::null(), 0, 0, event.as_ptr()) as usize)
    }
}

/// `--profile b` runs a second, separate copy on the same PC.
fn profile_argument() -> String {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--profile" {
            let name: String = args
                .next()
                .unwrap_or_default()
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .take(16)
                .collect();
            if !name.is_empty() {
                return name.to_lowercase();
            }
        }
    }
    "default".into()
}

fn preferred_port(profile: &str) -> u16 {
    match profile {
        "default" => 48766,
        name => 48767 + name.bytes().fold(0u16, |n, b| n.wrapping_mul(31).wrapping_add(b.into())) % 100,
    }
}

fn dropped(app: &tauri::AppHandle, core: &Arc<Core>, event: &DragDropEvent) {
    match event {
        DragDropEvent::Enter { .. } | DragDropEvent::Leave => {
            core.lock().dragging = matches!(event, DragDropEvent::Enter { .. });
            core.changed.notify_one();
        }
        DragDropEvent::Drop { paths, .. } => {
            let target = {
                let mut state = core.lock();
                state.dragging = false;
                let connected = |id: &String| state.sessions.get(id).is_some_and(|s| s.connected);
                state.active.clone().filter(connected)
            };
            core.changed.notify_one();
            let (app, core, paths) = (app.clone(), core.clone(), paths.clone());
            tauri::async_runtime::spawn_blocking(move || {
                let result = match target {
                    Some(id) => core.send_paths(&id, &paths),
                    None => Err("Choose a connected friend, then drop the files again.".into()),
                };
                if let Err(problem) = result {
                    let _ = app.emit("notice", problem);
                }
            });
        }
        _ => {}
    }
}

fn main() {
    let profile = profile_argument();
    let Some(show_event) = single_instance(&profile) else { return };

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            snapshot,
            set_visible,
            set_name,
            set_active,
            connect,
            pair_answer,
            disconnect,
            forget,
            block,
            unblock,
            pick_and_send,
            answer_offer,
            cancel_transfer,
            clear_transfer,
            transfer_files,
            open_folder,
            thumbnail
        ])
        .setup(move |app| {
            let dir = app.path().app_local_data_dir()?.join("profiles").join(&profile);
            let downloads = app.path().download_dir()?.join("Beside");
            let core = Core::new(dir.clone(), downloads, preferred_port(&profile))?;
            app.manage(core.clone());

            let title = if profile == "default" { "Beside".to_string() } else { format!("Beside ({profile})") };
            let window = WebviewWindowBuilder::new(app, "main", WebviewUrl::default())
                .title(title)
                .inner_size(1000.0, 700.0)
                .min_inner_size(760.0, 560.0)
                .data_directory(dir.join("webview"))
                // The window shows our own screen and nothing else.
                .on_navigation(|url| url.host_str() == Some("tauri.localhost") || url.scheme() == "tauri")
                .build()?;

            let (handle, events) = (app.handle().clone(), core.clone());
            let shown = window.clone();
            window.on_window_event(move |event| match event {
                WindowEvent::DragDrop(drag) => dropped(&handle, &events, drag),
                WindowEvent::CloseRequested { api, .. } => {
                    // Say goodbye first, so friends see us leave at once.
                    api.prevent_close();
                    let _ = shown.hide();
                    {
                        let mut state = events.lock();
                        state.store.visible = false;
                        for session in state.sessions.values() {
                            let _ = session.commands.send(Cmd::Disconnect);
                        }
                    }
                    events.announce_now.notify_one();
                    let handle = handle.clone();
                    tauri::async_runtime::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        handle.exit(0);
                    });
                }
                _ => {}
            });

            tauri::async_runtime::spawn(net::run(core.clone()));

            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    core.changed.notified().await;
                    let _ = handle.emit("state", core.snapshot());
                    // At most a few redraws a second.
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
            });

            std::thread::spawn(move || loop {
                // SAFETY: the event handle stays open for the life of the process.
                if unsafe { WaitForSingleObject(show_event as *mut _, INFINITE) } != 0 {
                    break;
                }
                let _ = window.show();
                let _ = window.unminimize();
                let _ = window.set_focus();
            });
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("Beside could not start");
}
