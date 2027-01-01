//! The Android side. Files live in MediaStore and in the Android pickers, which only
//! the Kotlin plugin (`BesidePlugin.kt`) can reach. Rust asks it for file descriptors,
//! picked or shared items, and tells it about the foreground notification and the
//! Wi-Fi lock. Every call is one small JSON round trip.

use std::{
    fs::File,
    io,
    net::SocketAddrV4,
    os::fd::FromRawFd,
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use tauri::plugin::{PluginApi, PluginHandle};

use crate::{
    app::Core,
    files::clean_path,
    proto::{FileSpec, MAX_FILE, MAX_FILES},
};

/// Where received files go, as the person sees it in Files and Gallery.
pub const DOWNLOADS: &str = "Download/Beside";

static PLUGIN: OnceLock<PluginHandle<tauri::Wry>> = OnceLock::new();

/// Called by the plugin's setup: connects Rust to `BesidePlugin` in the app.
pub fn register(api: PluginApi<tauri::Wry, ()>) -> Result<(), Box<dyn std::error::Error>> {
    let handle = api.register_android_plugin("local.beside.desktop", "BesidePlugin")?;
    let _ = PLUGIN.set(handle);
    Ok(())
}

fn call<T: DeserializeOwned>(command: &str, payload: Value) -> io::Result<T> {
    let handle = PLUGIN.get().ok_or_else(|| io::Error::other("Android is not ready yet"))?;
    handle.run_mobile_plugin::<T>(command, payload).map_err(|e| io::Error::other(format!("{e:?}")))
}

/// A file the pickers or Share handed over: a content address, its path inside the
/// picked folder, and its size in bytes (-1 when Android does not say).
#[derive(Deserialize)]
pub struct Listed {
    pub uri: String,
    pub path: String,
    pub size: i64,
}

#[derive(Deserialize)]
struct Listing {
    files: Vec<Listed>,
}

#[derive(Deserialize)]
struct Fd {
    fd: i32,
}

#[derive(Deserialize)]
struct Opened {
    fd: i32,
    uri: String,
}

#[derive(Deserialize)]
struct Uri {
    uri: String,
}

#[derive(Deserialize)]
struct Count {
    count: usize,
}

#[derive(Deserialize)]
struct Cancel {
    id: Option<String>,
}

#[derive(Deserialize)]
struct PeerExtra {
    peer: Option<String>,
}

#[derive(Deserialize)]
struct Device {
    name: Option<String>,
}

#[derive(Deserialize)]
struct Granted {
    granted: bool,
}

/// Turns a descriptor Android handed over into a file. Android transfers ownership.
fn own(fd: i32) -> io::Result<File> {
    if fd < 0 {
        return Err(io::Error::other("Android could not open the file"));
    }
    // SAFETY: the plugin detached this descriptor from its owner and never reuses it.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Runs the system picker for "files", "photos" or "folder" and lists what was chosen.
pub fn pick(kind: &str) -> io::Result<Vec<Listed>> {
    Ok(call::<Listing>("pick", json!({ "kind": kind }))?.files)
}

/// What the Share menu handed over, waiting for a friend to be chosen.
pub fn take_shared() -> io::Result<Vec<Listed>> {
    Ok(call::<Listing>("takeShared", json!({}))?.files)
}

/// How many files are waiting from the Share menu, without taking them.
pub fn shared_count() -> usize {
    call::<Count>("sharedCount", json!({})).map(|c| c.count).unwrap_or(0)
}

/// Opens a picked or shared file for reading.
pub fn open_uri(uri: &str) -> io::Result<File> {
    own(call::<Fd>("openUri", json!({ "uri": uri }))?.fd)
}

/// Opens a new file in Download/Beside for writing. It stays hidden until `publish`.
pub fn create_download(folder: &str, name: &str) -> io::Result<(File, String)> {
    let opened: Opened = call("createDownload", json!({ "folder": folder, "name": name }))?;
    Ok((own(opened.fd)?, opened.uri))
}

/// Gives a finished download its real name (never one already taken) and shows it.
pub fn publish(uri: &str, folder: &str, name: &str) -> io::Result<String> {
    Ok(call::<Uri>("publish", json!({ "uri": uri, "folder": folder, "name": name }))?.uri)
}

/// Removes a download that did not finish.
pub fn discard_download(uri: &str) {
    let _ = call::<Value>("discard", json!({ "uri": uri }));
}

/// Opens Files at Download/Beside.
pub fn open_downloads() {
    let _ = call::<Value>("openDownloads", json!({}));
}

/// Holds Wi-Fi multicast open while Beside is visible.
pub fn set_multicast(on: bool) {
    let _ = call::<Value>("multicast", json!({ "on": on }));
}

/// Removes stale downloads an earlier run left behind. Runs once at start.
pub fn startup() {
    std::thread::spawn(|| {
        let _ = call::<Value>("cleanupPending", json!({}));
    });
}

/// The phone's model, which friends see as this device's name.
pub fn device_name() -> Option<String> {
    call::<Device>("deviceName", json!({})).ok()?.name.filter(|n| !n.trim().is_empty())
}

/// Asks for the permissions Beside needs on this Android version. `true` when granted.
pub fn ask_permissions() -> io::Result<bool> {
    Ok(call::<Granted>("ensurePermissions", json!({}))?.granted)
}

/// A test-only peer address, from a debug build's launch extras. Release builds
/// have no such code, so this is always `None` there.
pub fn debug_peer() -> Option<(String, SocketAddrV4, String)> {
    let text = call::<PeerExtra>("debugPeer", json!({})).ok()?.peer?;
    let mut parts = text.split('|');
    let id = parts.next()?.to_string();
    let address: SocketAddrV4 = parts.next()?.parse().ok()?;
    let name = parts.next().unwrap_or("Debug peer").to_string();
    if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((id, address, name))
}

/// Turns the listed files into the job to send, with the same limits as the desktop.
pub fn to_job(listed: Vec<Listed>) -> Result<Vec<(PathBuf, FileSpec)>, String> {
    if listed.len() > MAX_FILES {
        return Err(format!("That is more than {MAX_FILES} files. Send them in smaller groups."));
    }
    listed
        .into_iter()
        .map(|item| {
            let size = u64::try_from(item.size).map_err(|_| "Couldn't read the size of a file.".to_string())?;
            if size > MAX_FILE {
                return Err("A file is larger than 10 GB, the most Beside can send.".to_string());
            }
            let path = clean_path(&item.path).ok_or("A file name could not be used.")?;
            Ok((PathBuf::from(item.uri), FileSpec { path, size }))
        })
        .collect()
}

/// Sends already-listed files to a connected friend.
pub fn send_listed(core: &Core, peer: &str, listed: Vec<Listed>) -> Result<(), String> {
    if listed.is_empty() {
        return Ok(());
    }
    core.send_listed(peer, to_job(listed)?)
}

/// What the foreground notification shows for one running transfer.
pub struct Progress {
    pub id: String,
    pub title: String,
    pub text: String,
    /// 0 to 100, or -1 while the size is not known.
    pub percent: i32,
}

struct Shown {
    id: String,
    text: String,
    percent: i32,
    at: Instant,
}

static SHOWN: Mutex<Option<(Shown, String)>> = Mutex::new(None);

/// Starts, updates or stops the foreground service that keeps a transfer alive
/// while the app is in the background. Updates are throttled to once a second.
pub fn show_progress(progress: Option<Progress>) {
    let mut shown = SHOWN.lock().unwrap_or_else(|p| p.into_inner());
    let Some(p) = progress else {
        if shown.take().is_some() {
            let _ = call::<Value>("foreground", json!({ "active": false }));
        }
        return;
    };
    let due = match shown.as_ref() {
        None => true,
        Some((s, _)) => s.id != p.id || s.text != p.text || (s.percent != p.percent && s.at.elapsed() >= Duration::from_secs(1)),
    };
    if due {
        let _ = call::<Value>(
            "foreground",
            json!({ "active": true, "id": p.id, "title": p.title, "text": p.text, "percent": p.percent }),
        );
        *shown = Some((Shown { id: p.id.clone(), text: p.text.clone(), percent: p.percent, at: Instant::now() }, p.title));
    }
}

/// The Cancel button on the notification, if it was pressed. Only asks while a
/// notification is up, so idle connections make no calls.
pub fn take_cancel() -> Option<String> {
    let showing = SHOWN.lock().unwrap_or_else(|p| p.into_inner()).is_some();
    if !showing {
        return None;
    }
    call::<Cancel>("takeCancel", json!({})).ok().and_then(|c| c.id)
}

/// Words for a size, as the notification shows them.
pub fn size_words(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["bytes", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} bytes")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}
