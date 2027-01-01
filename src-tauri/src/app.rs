//! The one shared state of the app, and the picture of it that the screen draws.

use std::{
    collections::HashMap,
    io,
    net::{IpAddr, SocketAddrV4},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use serde::Serialize;
use tokio::sync::{mpsc, Notify};

use crate::{
    files::{self, clean_label},
    identity::Identity,
    net::{NAME_MAX, PEER_TTL},
    proto::FileSpec,
    session::{self, Cmd},
    transfer::{Inbound, Outgoing},
    trust::{Store, Trust},
};

const KEPT_TRANSFERS: usize = 30;
const MAX_PEERS: usize = 64;

/// What this device is called to friends: the computer name on Windows, the phone's model on Android.
fn this_device_name() -> String {
    #[cfg(target_os = "android")]
    {
        crate::android::device_name().unwrap_or_else(|| "Android phone".into())
    }
    #[cfg(not(target_os = "android"))]
    {
        std::env::var("COMPUTERNAME").unwrap_or_else(|_| "This PC".into())
    }
}

/// The name shown until the person changes it.
fn default_name() -> String {
    #[cfg(target_os = "android")]
    {
        this_device_name()
    }
    #[cfg(not(target_os = "android"))]
    {
        std::env::var("USERNAME").unwrap_or_else(|_| "Someone".into())
    }
}

pub struct Peer {
    pub name: String,
    pub computer: String,
    pub addresses: HashMap<SocketAddrV4, Instant>,
}

/// Where a pairing stands, as shown to the person.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Pairing {
    pub incoming: bool,
    /// connecting, waiting, asking, accepted or confirming.
    pub stage: &'static str,
    pub code: String,
    /// The asker has said the codes match.
    pub confirmed: bool,
    pub key_changed: bool,
}

/// The handle to one connection's task.
pub struct Session {
    pub no: u64,
    pub commands: mpsc::UnboundedSender<Cmd>,
    pub dialled: bool,
    pub connected: bool,
    pub pairing: Option<Pairing>,
    pub ip: Option<IpAddr>,
    pub name: String,
    pub computer: String,
}

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Waiting for this person to accept or decline.
    Asking,
    /// Waiting for the other person.
    Offered,
    Active,
    Finishing,
    Done,
    Declined,
    Cancelled,
    Failed,
    Interrupted,
}

impl Status {
    pub fn open(self) -> bool {
        matches!(self, Status::Asking | Status::Offered | Status::Active | Status::Finishing | Status::Interrupted)
    }
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Transfer {
    pub id: String,
    pub peer: String,
    pub peer_name: String,
    pub peer_computer: String,
    pub incoming: bool,
    pub title: String,
    pub count: usize,
    pub total: u64,
    pub risky: usize,
    pub status: Status,
    pub done: u64,
    pub speed: u64,
    pub eta: Option<u64>,
    pub current: String,
    pub error: Option<String>,
    /// Free space on this PC when the request arrived.
    pub free: u64,
    pub fits: bool,
    /// Indexes of received pictures that can be shown.
    pub photos: Vec<usize>,
    #[serde(skip)]
    pub files: Arc<Vec<FileSpec>>,
    #[serde(skip)]
    pub saved: Vec<PathBuf>,
    #[serde(skip)]
    pub folder: PathBuf,
    #[serde(skip)]
    last_tick: Option<(Instant, u64)>,
}

impl Transfer {
    pub fn new(key: u64, files: Arc<Vec<FileSpec>>, peer: &str, name: &str, computer: &str, incoming: bool) -> Transfer {
        let first = files.first().map_or("", |f| &f.path);
        let title = if files.len() == 1 {
            first.to_string()
        } else {
            match first.split_once('/') {
                Some((top, _)) if files.iter().all(|f| f.path.split('/').next() == Some(top)) => {
                    format!("{top} ({} files)", files.len())
                }
                _ => format!("{} files", files.len()),
            }
        };
        Transfer {
            id: format!("{key:016x}"),
            peer: peer.into(),
            peer_name: name.into(),
            peer_computer: computer.into(),
            incoming,
            title,
            count: files.len(),
            total: files.iter().map(|f| f.size).sum(),
            risky: files.iter().filter(|f| files::is_risky(&f.path)).count(),
            status: if incoming { Status::Asking } else { Status::Offered },
            done: 0,
            speed: 0,
            eta: None,
            current: String::new(),
            error: None,
            free: 0,
            fits: true,
            photos: Vec::new(),
            files,
            saved: Vec::new(),
            folder: PathBuf::new(),
            last_tick: None,
        }
    }

    /// Updates the byte count, and with it speed and time left.
    pub fn progress(&mut self, done: u64) {
        let now = Instant::now();
        if let Some((then, before)) = self.last_tick {
            let seconds = now.duration_since(then).as_secs_f64();
            if seconds < 0.2 {
                return;
            }
            let latest = done.saturating_sub(before) as f64 / seconds;
            let smooth = if self.speed == 0 { latest } else { self.speed as f64 * 0.7 + latest * 0.3 };
            self.speed = smooth as u64;
        }
        self.last_tick = Some((now, done));
        self.done = done;
        self.eta = (self.speed > 0).then(|| self.total.saturating_sub(done) / self.speed);
    }

    pub fn finish(&mut self, status: Status, error: Option<String>) {
        self.status = status;
        self.error = error;
        self.speed = 0;
        self.eta = None;
        self.last_tick = None;
        self.current.clear();
        if status == Status::Done {
            self.done = self.total;
        }
    }
}

pub struct State {
    pub store: Store,
    pub peers: HashMap<String, Peer>,
    pub sessions: HashMap<String, Session>,
    /// The last thing that happened with a device, such as "Declined".
    pub notes: HashMap<String, String>,
    pub transfers: Vec<Transfer>,
    /// Half-finished transfers waiting for the same friend to reconnect.
    pub resume_out: HashMap<String, (u64, Outgoing)>,
    pub resume_in: HashMap<String, Inbound>,
    /// When we last said no to a device, to stop it asking again at once.
    pub declined: HashMap<String, Instant>,
    pub active: Option<String>,
    pub dragging: bool,
    pub online: bool,
    pub next_session: u64,
}

impl State {
    pub fn transfer(&mut self, id: &str) -> Option<&mut Transfer> {
        self.transfers.iter_mut().find(|t| t.id == id)
    }

    pub fn add_transfer(&mut self, transfer: Transfer) {
        self.transfers.retain(|t| t.id != transfer.id);
        self.transfers.push(transfer);
        while self.transfers.len() > KEPT_TRANSFERS {
            match self.transfers.iter().position(|t| !t.status.open()) {
                Some(old) => self.transfers.remove(old),
                None => break,
            };
        }
    }

    /// Ends whatever was half-finished with this device and deletes partial files.
    pub fn drop_resumable(&mut self, peer: &str) {
        self.resume_out.remove(peer);
        if let Some(inbound) = self.resume_in.remove(peer) {
            inbound.discard();
        }
        for t in self.transfers.iter_mut().filter(|t| t.peer == peer && t.status == Status::Interrupted) {
            t.finish(Status::Cancelled, None);
        }
    }
}

pub struct Core {
    dir: PathBuf,
    pub downloads: PathBuf,
    pub computer: String,
    pub identity: Identity,
    pub preferred_port: u16,
    pub state: Mutex<State>,
    pub changed: Notify,
    pub announce_now: Notify,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct PeerView {
    id: String,
    name: String,
    computer: String,
    online: bool,
    friend: bool,
    connected: bool,
    key_changed: bool,
    pairing: Option<Pairing>,
    note: Option<String>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    name: String,
    computer: String,
    visible: bool,
    online: bool,
    dragging: bool,
    peers: Vec<PeerView>,
    blocked: Vec<crate::trust::Friend>,
    transfers: Vec<Transfer>,
}

impl Core {
    pub fn new(dir: PathBuf, downloads: PathBuf, preferred_port: u16) -> io::Result<Arc<Core>> {
        let identity = Identity::load_or_create(&dir)?;
        let mut store = Store::load(&dir);
        let computer = clean_label(&this_device_name(), NAME_MAX);
        if store.name.is_empty() {
            store.name = clean_label(&default_name(), NAME_MAX);
        }
        Ok(Arc::new(Core {
            dir,
            downloads,
            computer,
            identity,
            preferred_port,
            state: Mutex::new(State {
                store,
                peers: HashMap::new(),
                sessions: HashMap::new(),
                notes: HashMap::new(),
                transfers: Vec::new(),
                resume_out: HashMap::new(),
                resume_in: HashMap::new(),
                declined: HashMap::new(),
                active: None,
                dragging: false,
                online: false,
                next_session: 0,
            }),
            changed: Notify::new(),
            announce_now: Notify::new(),
        }))
    }

    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("state lock")
    }

    /// A failed write is not reported: the next change writes everything again.
    pub fn save(&self, state: &State) {
        let _ = state.store.save(&self.dir);
    }

    pub fn visible(&self) -> bool {
        self.lock().store.visible
    }

    pub fn my_name(&self) -> String {
        self.lock().store.name.clone()
    }

    /// Returns `true` the first time a device is seen.
    pub fn peer_seen(&self, id: String, name: String, computer: String, address: SocketAddrV4) -> bool {
        let mut state = self.lock();
        let new = !state.peers.contains_key(&id);
        if new {
            let same_ip =
                state.peers.values().filter(|p| p.addresses.keys().any(|a| a.ip() == address.ip())).count();
            if state.peers.len() >= MAX_PEERS || same_ip >= 4 {
                return false;
            }
        }
        let peer = state.peers.entry(id).or_insert_with(|| Peer {
            name: String::new(),
            computer: String::new(),
            addresses: HashMap::new(),
        });
        let changed = new || peer.name != name || peer.computer != computer;
        peer.name = name;
        peer.computer = computer;
        // One entry per adapter: a new port on the same address replaces the old one.
        peer.addresses.retain(|a, _| a.ip() != address.ip());
        peer.addresses.insert(address, Instant::now());
        if changed {
            self.changed.notify_one();
        }
        new
    }

    pub fn peer_left(&self, id: &str, ip: std::net::Ipv4Addr) {
        let mut state = self.lock();
        if let Some(peer) = state.peers.get_mut(id) {
            peer.addresses.retain(|a, _| *a.ip() != ip);
            if peer.addresses.is_empty() {
                state.peers.remove(id);
                self.changed.notify_one();
            }
        }
    }

    /// Drops devices that have gone quiet.
    pub fn tick(&self, online: bool) {
        let mut state = self.lock();
        let before = state.peers.len();
        state.peers.retain(|_, p| {
            p.addresses.retain(|_, seen| seen.elapsed() < PEER_TTL);
            !p.addresses.is_empty()
        });
        state.declined.retain(|_, at| at.elapsed() < Duration::from_secs(30));
        if state.peers.len() != before || state.online != online {
            state.online = online;
            self.changed.notify_one();
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        let state = self.lock();
        let store = &state.store;
        let mut ids: Vec<&String> = store.friends.iter().map(|f| &f.id).collect();
        ids.extend(state.peers.keys());
        ids.extend(state.sessions.keys());
        ids.sort();
        ids.dedup();
        let mut peers: Vec<PeerView> = ids
            .into_iter()
            .filter(|id| !store.blocked.iter().any(|b| &b.id == *id))
            .filter_map(|id| {
                let session = state.sessions.get(id);
                let seen = state.peers.get(id);
                let friend = store.friends.iter().find(|f| &f.id == id);
                let (name, computer) = seen
                    .map(|p| (p.name.clone(), p.computer.clone()))
                    .or_else(|| session.filter(|s| !s.name.is_empty()).map(|s| (s.name.clone(), s.computer.clone())))
                    .or_else(|| friend.map(|f| (f.name.clone(), f.computer.clone())))?;
                Some(PeerView {
                    id: id.clone(),
                    online: seen.is_some() || session.is_some_and(|s| s.connected),
                    friend: friend.is_some(),
                    connected: session.is_some_and(|s| s.connected),
                    key_changed: store.assess(id, &name, &computer) == Trust::KeyChanged,
                    pairing: session.and_then(|s| s.pairing.clone()),
                    note: state.notes.get(id).cloned(),
                    name,
                    computer,
                })
            })
            .collect();
        peers.sort_by_key(|p| (!p.connected, !p.online, p.name.to_lowercase(), p.id.clone()));
        Snapshot {
            name: store.name.clone(),
            computer: self.computer.clone(),
            visible: store.visible,
            online: state.online,
            dragging: state.dragging,
            peers,
            blocked: store.blocked.clone(),
            transfers: state.transfers.clone(),
        }
    }

    pub fn set_visible(&self, visible: bool) {
        let mut state = self.lock();
        state.store.visible = visible;
        self.save(&state);
        self.changed.notify_one();
        self.announce_now.notify_one();
    }

    pub fn set_name(&self, name: &str) {
        let name = clean_label(name, NAME_MAX);
        if name.is_empty() {
            return;
        }
        let mut state = self.lock();
        state.store.name = name;
        self.save(&state);
        self.changed.notify_one();
        self.announce_now.notify_one();
    }

    /// Sends a command to the connection with this device, if there is one.
    pub fn command(&self, peer: &str, command: Cmd) -> bool {
        self.lock().sessions.get(peer).is_some_and(|s| s.commands.send(command).is_ok())
    }

    pub fn connect(self: &Arc<Core>, peer: &str) {
        session::dial(self.clone(), peer.to_string());
    }

    pub fn disconnect(&self, peer: &str) {
        let mut state = self.lock();
        state.notes.remove(peer);
        state.drop_resumable(peer);
        if let Some(s) = state.sessions.get(peer) {
            let _ = s.commands.send(Cmd::Disconnect);
        }
        self.changed.notify_one();
    }

    pub fn forget(&self, peer: &str) {
        self.disconnect(peer);
        let mut state = self.lock();
        state.store.friends.retain(|f| f.id != peer);
        self.save(&state);
        self.changed.notify_one();
    }

    pub fn block(&self, peer: &str) {
        let view = {
            let state = self.lock();
            state
                .peers
                .get(peer)
                .map(|p| (p.name.clone(), p.computer.clone()))
                .or_else(|| state.sessions.get(peer).map(|s| (s.name.clone(), s.computer.clone())))
                .or_else(|| {
                    state.store.friends.iter().find(|f| f.id == peer).map(|f| (f.name.clone(), f.computer.clone()))
                })
        };
        let Some((name, computer)) = view else { return };
        self.forget(peer);
        let mut state = self.lock();
        state.store.blocked.retain(|f| f.id != peer);
        state.store.blocked.push(crate::trust::Friend { id: peer.into(), name, computer });
        self.save(&state);
        self.changed.notify_one();
    }

    pub fn unblock(&self, peer: &str) {
        let mut state = self.lock();
        state.store.blocked.retain(|f| f.id != peer);
        self.save(&state);
        self.changed.notify_one();
    }

    /// Checks that a friend is connected and no outgoing transfer is already running.
    fn check_can_send(&self, peer: &str) -> Result<(), String> {
        let state = self.lock();
        if !state.sessions.get(peer).is_some_and(|s| s.connected) {
            return Err("Connect to your friend first.".into());
        }
        if state.transfers.iter().any(|t| t.peer == peer && !t.incoming && t.status.open()) {
            return Err("Wait for the current transfer to finish, or cancel it.".into());
        }
        Ok(())
    }

    /// Picked or dropped paths, going to a connected friend.
    pub fn send_paths(&self, peer: &str, paths: &[PathBuf]) -> Result<(), String> {
        self.check_can_send(peer)?;
        let job = files::collect(paths)?;
        self.queue(peer, job)
    }

    /// Files already listed by the platform (Android pickers and Share), as (address, spec).
    pub fn send_listed(&self, peer: &str, job: Vec<(PathBuf, FileSpec)>) -> Result<(), String> {
        self.check_can_send(peer)?;
        self.queue(peer, job)
    }

    fn queue(&self, peer: &str, job: Vec<(PathBuf, FileSpec)>) -> Result<(), String> {
        if job.is_empty() {
            return Err("There are no files in there.".into());
        }
        if !self.command(peer, Cmd::Send(Arc::new(job))) {
            return Err("The connection was lost.".into());
        }
        Ok(())
    }

    pub fn transfer_peer(&self, id: &str) -> Option<String> {
        self.lock().transfer(id).map(|t| t.peer.clone())
    }

    pub fn cancel_transfer(&self, id: &str) {
        let Ok(key) = u64::from_str_radix(id, 16) else { return };
        let Some(peer) = self.transfer_peer(id) else { return };
        let mut state = self.lock();
        if state.transfer(id).is_some_and(|t| t.status == Status::Interrupted) {
            state.drop_resumable(&peer);
        } else if let Some(s) = state.sessions.get(&peer) {
            let _ = s.commands.send(Cmd::CancelTransfer(key));
        }
        self.changed.notify_one();
    }

    pub fn answer_offer(&self, id: &str, accept: bool) {
        let Ok(key) = u64::from_str_radix(id, 16) else { return };
        if let Some(peer) = self.transfer_peer(id) {
            self.command(&peer, Cmd::AnswerOffer(key, accept));
        }
    }

    pub fn clear_transfer(&self, id: &str) {
        self.lock().transfers.retain(|t| t.id != id || t.status.open());
        self.changed.notify_one();
    }
}
