//! One task per connection. It walks through: TLS with both keys → trust (a
//! remembered friend, or pairing) → files. Nothing about files is even looked at
//! until the second step has succeeded.

use std::{
    collections::VecDeque,
    net::{IpAddr, SocketAddr},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use rustls::pki_types::ServerName;
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    sync::mpsc,
    task::JoinHandle,
    time::{interval, timeout, timeout_at},
};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::{
    app::{Core, Pairing, Session, State, Status, Transfer},
    files::{self, check_offer, clean_label},
    identity::fingerprint,
    net::{is_local, NAME_MAX},
    proto::{read_frame, write_frame, FileSpec, Frame, Msg},
    transfer::{self, Inbound, Outgoing},
    trust::{self, Friend, Trust},
};

const STEP: Duration = Duration::from_secs(10);
/// How long a connection request waits for a person.
const ASK: Duration = Duration::from_secs(60);
const SILENCE: Duration = Duration::from_secs(35);
const PING: Duration = Duration::from_secs(10);
const MAX_UNTRUSTED: usize = 16;
const MAX_ASKING: usize = 3;
const PREVIEWS: usize = 12;
pub const PREVIEW_MAX: u64 = 25 * 1024 * 1024;

pub enum Cmd {
    /// Accept/Decline for the asked person; "codes match"/cancel for the asker.
    PairAnswer(bool),
    Send(Outgoing),
    AnswerOffer(u64, bool),
    CancelTransfer(u64),
    SendFailed(u64, String),
    Disconnect,
    /// A newer connection with the same device took over.
    Replace,
}

enum Event {
    Msg(Msg),
    Data(u64, Vec<u8>),
    Command(Cmd),
    Lost,
}

struct Conn {
    control: mpsc::UnboundedSender<Frame>,
    /// Bounded, so a fast disk never piles up memory in front of a slow network.
    data: mpsc::Sender<Frame>,
    frames: mpsc::Receiver<Frame>,
    commands: mpsc::UnboundedReceiver<Cmd>,
    /// Until this is set, only small messages are read from the other side.
    trusted: Arc<AtomicBool>,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
}

impl Conn {
    fn start<S>(stream: S, commands: mpsc::UnboundedReceiver<Cmd>) -> Conn
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        let (mut read, mut write) = tokio::io::split(stream);
        let (control, mut control_rx) = mpsc::unbounded_channel::<Frame>();
        let (data, mut data_rx) = mpsc::channel::<Frame>(8);
        let (frames_tx, frames) = mpsc::channel::<Frame>(8);
        let trusted = Arc::new(AtomicBool::new(false));

        let writer = tokio::spawn(async move {
            loop {
                let frame = tokio::select! {
                    biased;
                    frame = control_rx.recv() => match frame { Some(f) => f, None => break },
                    Some(frame) = data_rx.recv() => frame,
                    _ = tokio::time::sleep(PING) => Frame::Msg(Msg::Ping),
                };
                if write_frame(&mut write, &frame).await.is_err() {
                    break;
                }
            }
            let _ = write.shutdown().await;
        });
        let flag = trusted.clone();
        let reader = tokio::spawn(async move {
            while let Ok(Ok(frame)) = timeout(SILENCE, read_frame(&mut read, &flag)).await {
                if matches!(frame, Frame::Msg(Msg::Ping)) {
                    continue;
                }
                if frames_tx.send(frame).await.is_err() {
                    break;
                }
            }
        });
        Conn { control, data, frames, commands, trusted, reader, writer }
    }

    fn send(&self, msg: Msg) {
        let _ = self.control.send(Frame::Msg(msg));
    }

    fn trust(&self, yes: bool) {
        self.trusted.store(yes, Ordering::SeqCst);
    }

    async fn next(&mut self) -> Event {
        tokio::select! {
            frame = self.frames.recv() => match frame {
                Some(Frame::Msg(msg)) => Event::Msg(msg),
                Some(Frame::Data { id, bytes }) => Event::Data(id, bytes),
                None => Event::Lost,
            },
            command = self.commands.recv() => Event::Command(command.unwrap_or(Cmd::Disconnect)),
        }
    }

    /// Lets queued goodbyes go out, then hangs up.
    async fn close(self) {
        let Conn { control, data, frames, reader, writer, .. } = self;
        drop((control, data, frames));
        let abort = writer.abort_handle();
        if timeout(Duration::from_secs(3), writer).await.is_err() {
            abort.abort();
        }
        reader.abort();
    }
}

/// Who is on the other end of a connection, and which registration it holds.
struct Who {
    peer: String,
    no: u64,
    name: String,
    computer: String,
}

/// Claims the one connection slot for a device. `None` means refuse.
fn register(
    core: &Core,
    state: &mut State,
    peer: &str,
    dialled: bool,
    ip: Option<IpAddr>,
    commands: mpsc::UnboundedSender<Cmd>,
) -> Option<u64> {
    if let Some(old) = state.sessions.get(peer) {
        let take_over = if old.connected {
            !dialled
        } else {
            // Both asked each other at once: the smaller key's request wins.
            !dialled && old.dialled && core.identity.id.as_str() > peer
        };
        if !take_over {
            return None;
        }
        let _ = old.commands.send(Cmd::Replace);
    }
    state.next_session += 1;
    let no = state.next_session;
    let session =
        Session { no, commands, dialled, connected: false, pairing: None, ip, name: String::new(), computer: String::new() };
    state.sessions.insert(peer.to_string(), session);
    state.notes.remove(peer);
    Some(no)
}

fn update(core: &Core, who: &Who, change: impl FnOnce(&mut Session)) {
    let mut state = core.lock();
    if let Some(session) = state.sessions.get_mut(&who.peer).filter(|s| s.no == who.no) {
        change(session);
        core.changed.notify_one();
    }
}

fn unregister(core: &Core, who: &Who, note: Option<String>) {
    let mut state = core.lock();
    if state.sessions.get(&who.peer).is_some_and(|s| s.no == who.no) {
        state.sessions.remove(&who.peer);
        if let Some(note) = note {
            state.notes.insert(who.peer.clone(), note);
        }
        core.changed.notify_one();
    }
}

fn remember(core: &Core, who: &Who) {
    let mut state = core.lock();
    state.store.remember(Friend { id: who.peer.clone(), name: who.name.clone(), computer: who.computer.clone() });
    core.save(&state);
}

fn show(core: &Core, who: &Who, pairing: Pairing) {
    let (name, computer) = (who.name.clone(), who.computer.clone());
    update(core, who, |s| {
        s.pairing = Some(pairing);
        s.name = name;
        s.computer = computer;
    });
}

// ---------------------------------------------------------------- we ask

pub fn dial(core: Arc<Core>, peer: String) {
    let (commands, receiver) = mpsc::unbounded_channel();
    let who = {
        let mut state = core.lock();
        let seen = state.peers.get(&peer).map(|p| (p.name.clone(), p.computer.clone()));
        let friend = state.store.friends.iter().find(|f| f.id == peer).map(|f| (f.name.clone(), f.computer.clone()));
        let Some((name, computer)) = seen.or(friend) else { return };
        let Some(no) = register(&core, &mut state, &peer, true, None, commands) else { return };
        let session = state.sessions.get_mut(&peer).expect("just registered");
        session.pairing =
            Some(Pairing { incoming: false, stage: "connecting", code: String::new(), confirmed: false, key_changed: false });
        session.name = name.clone();
        session.computer = computer.clone();
        core.changed.notify_one();
        Who { peer, no, name, computer }
    };
    tokio::spawn(async move {
        let note = ask(&core, &who, receiver).await;
        unregister(&core, &who, note);
    });
}

/// Returns what to tell the person once the connection is over.
async fn ask(core: &Arc<Core>, who: &Who, mut commands: mpsc::UnboundedReceiver<Cmd>) -> Option<String> {
    let (addresses, friend, visible_name) = {
        let state = core.lock();
        let addresses: Vec<_> =
            state.peers.get(&who.peer).map(|p| p.addresses.keys().copied().collect()).unwrap_or_default();
        (addresses, state.store.friends.iter().any(|f| f.id == who.peer), state.store.name.clone())
    };
    if addresses.is_empty() {
        return Some(format!("{} isn't nearby right now.", who.name));
    }
    let config = core.identity.client_config(&who.peer).ok()?;
    let connecting = async {
        let server = ServerName::try_from("beside.invalid").expect("a fixed valid name");
        let mut problem = format!("Couldn't reach {}. Their firewall may be blocking Beside.", who.name);
        for address in addresses {
            if !is_local(SocketAddr::V4(address).ip()) {
                continue;
            }
            let Ok(Ok(tcp)) = timeout(Duration::from_secs(4), TcpStream::connect(address)).await else { continue };
            let _ = tcp.set_nodelay(true);
            match timeout(STEP, TlsConnector::from(config.clone()).connect(server.clone(), tcp)).await {
                Ok(Ok(stream)) => return Ok(stream),
                Ok(Err(e)) => {
                    let wrong_key = e.get_ref().and_then(|e| e.downcast_ref::<rustls::Error>()).is_some_and(|e| {
                        matches!(e, rustls::Error::InvalidCertificate(_))
                    });
                    if wrong_key {
                        problem = format!(
                            "Warning: the device answering for {} has a different key. Nothing was sent.",
                            who.name
                        );
                    }
                }
                Err(_) => {}
            }
        }
        Err(problem)
    };
    let stream = tokio::select! {
        result = connecting => match result { Ok(s) => s, Err(problem) => return Some(problem) },
        _ = commands.recv() => return None,
    };
    let mut conn = Conn::start(stream, commands);
    let hello = (visible_name, core.computer.clone());

    if friend {
        // Their key is pinned and the handshake matched it.
        conn.trust(true);
        conn.send(Msg::Resume { name: hello.0.clone(), computer: hello.1.clone() });
        match timeout(STEP, conn.next()).await {
            Ok(Event::Msg(Msg::Welcome { name, computer })) => {
                let who = Who {
                    peer: who.peer.clone(),
                    no: who.no,
                    name: clean_label(&name, NAME_MAX),
                    computer: clean_label(&computer, NAME_MAX),
                };
                remember(core, &who);
                return live(core, conn, &who).await;
            }
            // They no longer remember us, so compare codes again.
            Ok(Event::Msg(Msg::NeedPair)) => conn.trust(false),
            Ok(Event::Command(_)) => return None,
            _ => return Some(format!("{} didn't answer.", who.name)),
        }
    }
    let (result, conn) = ask_to_pair(core, who, conn, hello).await;
    match result {
        Ok(()) => {
            remember(core, who);
            live(core, conn, who).await
        }
        Err(note) => {
            conn.close().await;
            note
        }
    }
}

async fn ask_to_pair(
    core: &Core,
    who: &Who,
    mut conn: Conn,
    (name, computer): (String, String),
) -> (Result<(), Option<String>>, Conn) {
    let result = async {
        let lost = || Some(format!("The connection to {} was lost.", who.name));
        let mine = trust::random::<32>();
        conn.send(Msg::Pair { name, computer, commit: trust::commitment(&mine) });
        let theirs = match timeout(STEP, conn.next()).await {
            Ok(Event::Msg(Msg::PairNonce { nonce, .. })) => trust::nonce_from_hex(&nonce).ok_or_else(lost)?,
            Ok(Event::Msg(Msg::Refused)) => {
                return Err(Some(format!("{} isn't taking requests right now. Try again in a minute.", who.name)))
            }
            Ok(Event::Command(_)) => return Err(None),
            _ => return Err(lost()),
        };
        conn.send(Msg::PairReveal { nonce: crate::identity::hex(&mine) });
        let mut view = Pairing {
            incoming: false,
            stage: "waiting",
            code: trust::short_code(&core.identity.id, &who.peer, &mine, &theirs),
            confirmed: false,
            key_changed: false,
        };
        show(core, who, view.clone());

        let mut accepted = false;
        let mut deadline = tokio::time::Instant::now() + ASK;
        // Both people have to agree: they accept, and we confirm the codes match.
        // Otherwise an impostor could simply accept by themselves.
        while !(accepted && view.confirmed) {
            match timeout_at(deadline, conn.next()).await {
                Err(_) if accepted => return Err(Some("The code wasn't confirmed in time.".into())),
                Err(_) => return Err(Some(format!("No answer from {}.", who.name))),
                Ok(Event::Msg(Msg::PairAnswer { accept: true })) => {
                    accepted = true;
                    deadline = tokio::time::Instant::now() + ASK;
                    view.stage = "accepted";
                }
                Ok(Event::Msg(Msg::PairAnswer { accept: false })) => {
                    return Err(Some(format!("{} declined.", who.name)))
                }
                Ok(Event::Command(Cmd::PairAnswer(true))) => view.confirmed = true,
                Ok(Event::Command(Cmd::PairAnswer(false) | Cmd::Disconnect)) => {
                    conn.send(Msg::PairConfirm { ok: false });
                    return Err(None);
                }
                Ok(Event::Command(Cmd::Replace)) => return Err(None),
                Ok(Event::Command(_)) => {}
                Ok(_) => return Err(lost()),
            }
            show(core, who, view.clone());
        }
        conn.trust(true);
        conn.send(Msg::PairConfirm { ok: true });
        Ok(())
    }
    .await;
    (result, conn)
}

// ---------------------------------------------------------------- we are asked

static UNTRUSTED: AtomicUsize = AtomicUsize::new(0);

struct Slot;

impl Slot {
    fn take() -> Option<Slot> {
        UNTRUSTED
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| (n < MAX_UNTRUSTED).then_some(n + 1))
            .ok()
            .map(|_| Slot)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        UNTRUSTED.fetch_sub(1, Ordering::SeqCst);
    }
}

pub async fn answer(core: Arc<Core>, tcp: TcpStream, ip: IpAddr) {
    let Some(slot) = Slot::take() else { return };
    let _ = tcp.set_nodelay(true);
    let Ok(config) = core.identity.server_config() else { return };
    let Ok(Ok(stream)) = timeout(STEP, TlsAcceptor::from(config).accept(tcp)).await else { return };
    let Some(peer) = stream.get_ref().1.peer_certificates().and_then(|c| c.first()).map(|c| fingerprint(c)) else {
        return;
    };
    if peer == core.identity.id || core.lock().store.blocked.iter().any(|f| f.id == peer) {
        return;
    }
    let (commands, receiver) = mpsc::unbounded_channel();
    let mut conn = Conn::start(stream, receiver);
    let mut who = Who { peer, no: 0, name: String::new(), computer: String::new() };

    let mut first = timeout(STEP, conn.next()).await;
    if let Ok(Event::Msg(Msg::Resume { name, computer })) = &first {
        let registered = {
            let mut state = core.lock();
            if state.store.friends.iter().any(|f| f.id == who.peer) {
                register(&core, &mut state, &who.peer, false, Some(ip), commands.clone())
            } else {
                None
            }
        };
        match registered {
            Some(no) => {
                who.no = no;
                who.name = clean_label(name, NAME_MAX);
                who.computer = clean_label(computer, NAME_MAX);
                drop(slot);
                conn.trust(true);
                let hello = (core.my_name(), core.computer.clone());
                conn.send(Msg::Welcome { name: hello.0, computer: hello.1 });
                remember(&core, &who);
                let note = live(&core, conn, &who).await;
                unregister(&core, &who, note);
                return;
            }
            None => {
                conn.send(Msg::NeedPair);
                first = timeout(STEP, conn.next()).await;
            }
        }
    }

    let Ok(Event::Msg(Msg::Pair { name, computer, commit })) = first else {
        return conn.close().await;
    };
    who.name = clean_label(&name, NAME_MAX);
    who.computer = clean_label(&computer, NAME_MAX);
    let registered = {
        let mut state = core.lock();
        let asking = |s: &&Session| !s.connected && !s.dialled;
        let too_many = state.sessions.values().filter(asking).count() >= MAX_ASKING
            || state.sessions.values().filter(asking).any(|s| s.ip == Some(ip))
            || state.declined.get(&who.peer).or_else(|| state.declined.get(&ip.to_string())).is_some();
        if who.name.is_empty() || too_many {
            None
        } else {
            register(&core, &mut state, &who.peer, false, Some(ip), commands)
        }
    };
    let Some(no) = registered else {
        conn.send(Msg::Refused);
        return conn.close().await;
    };
    who.no = no;
    let (result, conn) = be_asked(&core, &who, ip, conn, &commit).await;
    match result {
        Ok(()) => {
            drop(slot);
            remember(&core, &who);
            let note = live(&core, conn, &who).await;
            unregister(&core, &who, note);
        }
        Err(note) => {
            conn.close().await;
            unregister(&core, &who, note);
        }
    }
}

async fn be_asked(
    core: &Core,
    who: &Who,
    ip: IpAddr,
    mut conn: Conn,
    commit: &str,
) -> (Result<(), Option<String>>, Conn) {
    let result = async {
        let mine = trust::random::<32>();
        conn.send(Msg::PairNonce {
            nonce: crate::identity::hex(&mine),
            name: core.my_name(),
            computer: core.computer.clone(),
        });
        let theirs = match timeout(STEP, conn.next()).await {
            Ok(Event::Msg(Msg::PairReveal { nonce })) => trust::nonce_from_hex(&nonce).ok_or(None)?,
            _ => return Err(None),
        };
        if trust::commitment(&theirs) != commit {
            return Err(Some("A request was dropped because its code check failed.".into()));
        }
        let key_changed = core.lock().store.assess(&who.peer, &who.name, &who.computer) == Trust::KeyChanged;
        let mut view = Pairing {
            incoming: true,
            stage: "asking",
            code: trust::short_code(&who.peer, &core.identity.id, &theirs, &mine),
            confirmed: false,
            key_changed,
        };
        show(core, who, view.clone());

        let mut accepted = false;
        // Slightly longer than the asker waits, so their timer is the one that ends it.
        let patience = ASK + Duration::from_secs(2);
        let mut deadline = tokio::time::Instant::now() + patience;
        let gone = || Some(format!("{} cancelled the request.", who.name));
        loop {
            match timeout_at(deadline, conn.next()).await {
                Err(_) => return Err(Some(format!("The request from {} timed out.", who.name))),
                Ok(Event::Command(Cmd::PairAnswer(accept))) if !accepted => {
                    conn.send(Msg::PairAnswer { accept });
                    if !accept {
                        let mut state = core.lock();
                        state.declined.insert(who.peer.clone(), Instant::now());
                        state.declined.insert(ip.to_string(), Instant::now());
                        return Err(None);
                    }
                    accepted = true;
                    deadline = tokio::time::Instant::now() + patience;
                    view.stage = "confirming";
                    show(core, who, view.clone());
                }
                Ok(Event::Msg(Msg::PairConfirm { ok: true })) if accepted => break,
                Ok(Event::Command(Cmd::Disconnect)) => {
                    conn.send(Msg::PairAnswer { accept: false });
                    return Err(None);
                }
                Ok(Event::Command(Cmd::Replace)) => return Err(None),
                Ok(Event::Command(_)) => {}
                Ok(_) => return Err(gone()),
            }
        }
        conn.trust(true);
        Ok(())
    }
    .await;
    (result, conn)
}

// ---------------------------------------------------------------- connected

struct Sending {
    key: u64,
    job: Outgoing,
    stop: Arc<AtomicBool>,
    sent: Arc<AtomicU64>,
    /// Bytes the other side already had when a transfer was resumed.
    already: u64,
    running: bool,
}

enum Receiving {
    Asked { key: u64, files: Arc<Vec<FileSpec>> },
    Running(Box<Inbound>),
}

impl Receiving {
    fn key(&self) -> u64 {
        match self {
            Receiving::Asked { key, .. } => *key,
            Receiving::Running(inbound) => inbound.key,
        }
    }
}

enum Over {
    /// Someone chose to disconnect: nothing is kept.
    Closed(Option<String>),
    /// The connection broke: keep half-finished transfers for next time.
    Broken(Option<String>),
}

fn set(core: &Core, key: u64, change: impl FnOnce(&mut Transfer)) {
    if let Some(t) = core.lock().transfer(&format!("{key:016x}")) {
        change(t);
        core.changed.notify_one();
    }
}

fn finish(core: &Core, key: u64, status: Status, error: Option<String>) {
    set(core, key, |t| t.finish(status, error));
}

struct Link<'a> {
    core: &'a Arc<Core>,
    who: &'a Who,
    sending: Option<Sending>,
    receiving: Option<Receiving>,
    offers: VecDeque<Instant>,
}

impl Link<'_> {
    fn offer(&mut self, conn: &Conn, key: u64, job: Outgoing) {
        let files: Vec<FileSpec> = job.iter().map(|(_, spec)| spec.clone()).collect();
        let transfer =
            Transfer::new(key, Arc::new(files.clone()), &self.who.peer, &self.who.name, &self.who.computer, false);
        self.core.lock().add_transfer(transfer);
        self.core.changed.notify_one();
        conn.send(Msg::Offer { id: key, files });
        self.sending = Some(Sending {
            key,
            job,
            stop: Arc::default(),
            sent: Arc::default(),
            already: 0,
            running: false,
        });
    }

    fn refuse(&self, conn: &Conn, id: u64, reason: &str) {
        conn.send(Msg::Answer { id, accept: false, file: 0, offset: 0, reason: Some(reason.into()) });
    }

    fn offered(&mut self, conn: &Conn, id: u64, files: Vec<FileSpec>) {
        self.offers.retain(|t| t.elapsed() < Duration::from_secs(60));
        if self.receiving.is_some() || self.offers.len() >= 10 {
            return self.refuse(conn, id, "They are busy right now.");
        }
        self.offers.push_back(Instant::now());
        let cleaned = match check_offer(&files) {
            Ok(cleaned) => Arc::new(cleaned),
            Err(reason) => return self.refuse(conn, id, reason),
        };
        let mut state = self.core.lock();
        if let Some(mut inbound) = state.resume_in.remove(&self.who.peer) {
            // Carrying on is allowed only for the very transfer that was accepted before.
            if inbound.key == id && inbound.files == cleaned {
                if let Ok((file, offset)) = inbound.resume_point() {
                    if let Some(t) = state.transfer(&format!("{id:016x}")) {
                        t.status = Status::Active;
                        t.error = None;
                    }
                    conn.send(Msg::Answer { id, accept: true, file, offset, reason: None });
                    self.receiving = Some(Receiving::Running(Box::new(inbound)));
                    self.core.changed.notify_one();
                    return;
                }
            }
            if let Some(t) = state.transfer(&format!("{:016x}", inbound.key)) {
                t.finish(Status::Cancelled, None);
            }
            inbound.discard();
        }
        let mut transfer =
            Transfer::new(id, cleaned.clone(), &self.who.peer, &self.who.name, &self.who.computer, true);
        // The download folder may not exist yet; its parent is on the same drive.
        let downloads = &self.core.downloads;
        transfer.free = files::free_space(if downloads.exists() {
            downloads
        } else {
            downloads.parent().unwrap_or(downloads)
        });
        transfer.fits = transfer.total.saturating_add(files::SPARE_SPACE) <= transfer.free;
        state.add_transfer(transfer);
        self.core.changed.notify_one();
        self.receiving = Some(Receiving::Asked { key: id, files: cleaned });
    }

    fn answer_offer(&mut self, conn: &Conn, id: u64, accept: bool) {
        let Some(Receiving::Asked { key, files }) = &self.receiving else { return };
        if *key != id {
            return;
        }
        let (files, root) = (files.clone(), self.core.downloads.clone());
        self.receiving = None;
        if !accept {
            conn.send(Msg::Answer { id, accept: false, file: 0, offset: 0, reason: None });
            return finish(self.core, id, Status::Declined, None);
        }
        let total: u64 = files.iter().map(|f| f.size).sum();
        let prepared = files::prepare_root(&root)
            .map_err(|e| format!("Couldn't make the Beside folder: {e}"))
            .and_then(|()| {
                if total.saturating_add(files::SPARE_SPACE) > files::free_space(&root) {
                    #[cfg(target_os = "android")]
                    let where_ = "phone";
                    #[cfg(not(target_os = "android"))]
                    let where_ = "PC";
                    return Err(format!("There isn't enough free space on this {where_}."));
                }
                Inbound::new(id, files, root).map_err(|e| format!("Couldn't save there: {e}"))
            });
        match prepared {
            Ok(inbound) => {
                set(self.core, id, |t| {
                    t.status = Status::Active;
                    t.folder = inbound.folder();
                });
                conn.send(Msg::Answer { id, accept: true, file: 0, offset: 0, reason: None });
                self.receiving = Some(Receiving::Running(Box::new(inbound)));
            }
            Err(problem) => {
                self.refuse(conn, id, "They couldn't save the files.");
                finish(self.core, id, Status::Failed, Some(problem));
            }
        }
    }

    /// Ends the incoming transfer with a failure both sides see.
    fn receive_failed(&mut self, conn: &Conn, problem: String) {
        if let Some(Receiving::Running(inbound)) = self.receiving.take() {
            let key = inbound.key;
            inbound.discard();
            conn.send(Msg::Done { id: key, ok: false, error: Some(problem.clone()) });
            finish(self.core, key, Status::Failed, Some(problem));
        }
    }

    /// Returns `false` if the other side broke the rules and must be cut off.
    fn data(&mut self, conn: &Conn, id: u64, bytes: &[u8]) -> bool {
        match &mut self.receiving {
            Some(Receiving::Running(inbound)) if inbound.key == id => {
                if let Err(problem) = inbound.write(bytes) {
                    self.receive_failed(conn, problem);
                    return false;
                }
                true
            }
            // Bytes for something nobody accepted.
            Some(Receiving::Asked { key, .. }) if *key == id => false,
            // Left over from a cancelled transfer.
            _ => true,
        }
    }

    fn file_end(&mut self, conn: &Conn, id: u64, hash: &str) {
        let Some(Receiving::Running(inbound)) = &mut self.receiving else { return };
        if inbound.key != id {
            return;
        }
        match inbound.finish_file(hash) {
            Ok(false) => {}
            Ok(true) => {
                let saved = std::mem::take(&mut inbound.saved);
                let folder = inbound.folder();
                self.receiving = None;
                conn.send(Msg::Done { id, ok: true, error: None });
                set(self.core, id, |t| {
                    t.photos = saved
                        .iter()
                        .enumerate()
                        .filter(|(i, path)| {
                            let picture = path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                                ["jpg", "jpeg", "png", "gif", "webp", "bmp"].contains(&e.to_lowercase().as_str())
                            });
                            picture && t.files[*i].size <= PREVIEW_MAX
                        })
                        .map(|(i, _)| i)
                        .take(PREVIEWS)
                        .collect();
                    t.saved = saved;
                    t.folder = folder;
                    t.finish(Status::Done, None);
                });
            }
            Err(problem) => self.receive_failed(conn, problem),
        }
    }

    fn answered(&mut self, conn: &Conn, id: u64, accept: bool, file: u32, offset: u64, reason: Option<String>) {
        let Some(sending) = self.sending.as_mut().filter(|s| s.key == id && !s.running) else { return };
        let start = file as usize;
        if !accept {
            self.sending = None;
            let reason = reason.map(|r| clean_label(&r, 160));
            let status = if reason.is_some() { Status::Failed } else { Status::Declined };
            return finish(self.core, id, status, reason);
        }
        let valid = sending.job.get(start).is_some_and(|(_, spec)| offset <= spec.size);
        if !valid {
            self.sending = None;
            conn.send(Msg::Cancel { id });
            return finish(self.core, id, Status::Failed, Some("They asked for something impossible.".into()));
        }
        sending.running = true;
        sending.already = sending.job[..start].iter().map(|(_, s)| s.size).sum::<u64>() + offset;
        let (job, data, stop, sent) =
            (sending.job.clone(), conn.data.clone(), sending.stop.clone(), sending.sent.clone());
        let commands = self.core.lock().sessions.get(&self.who.peer).map(|s| s.commands.clone());
        std::thread::spawn(move || {
            if let Err(problem) = transfer::send(job, id, start, offset, data, stop.clone(), sent) {
                if !stop.load(Ordering::Relaxed) {
                    if let Some(commands) = commands {
                        let _ = commands.send(Cmd::SendFailed(id, problem));
                    }
                }
            }
        });
        set(self.core, id, |t| {
            t.status = Status::Active;
            t.error = None;
        });
    }

    /// Stops the outgoing and/or incoming transfer with this id.
    fn stop(&mut self, id: u64, why: Option<String>) {
        if self.sending.as_ref().is_some_and(|s| s.key == id) {
            if let Some(s) = self.sending.take() {
                s.stop.store(true, Ordering::Relaxed);
            }
            finish(self.core, id, Status::Cancelled, why);
        } else if self.receiving.as_ref().is_some_and(|r| r.key() == id) {
            if let Some(Receiving::Running(inbound)) = self.receiving.take() {
                inbound.discard();
            }
            finish(self.core, id, Status::Cancelled, why);
        }
    }

    fn tick(&mut self) {
        if let Some(s) = self.sending.as_ref().filter(|s| s.running) {
            let done = s.already + s.sent.load(Ordering::Relaxed);
            set(self.core, s.key, |t| {
                t.progress(done);
                if done >= t.total {
                    t.status = Status::Finishing;
                }
            });
        }
        if let Some(Receiving::Running(inbound)) = &self.receiving {
            let (done, current) = (inbound.done, inbound.current_name().to_string());
            set(self.core, inbound.key, |t| {
                t.progress(done);
                t.current = current;
            });
        }
        #[cfg(target_os = "android")]
        {
            self.notify();
            // The notification's Cancel button asks for the transfer it was started for.
            if let Some(id) = crate::android::take_cancel() {
                self.core.cancel_transfer(&id);
            }
        }
    }

    /// Keeps the Android foreground notification in step with the transfer running now.
    #[cfg(target_os = "android")]
    fn notify(&self) {
        let key = match (&self.sending, &self.receiving) {
            (Some(s), _) if s.running => Some(format!("{:016x}", s.key)),
            (_, Some(Receiving::Running(inbound))) => Some(format!("{:016x}", inbound.key)),
            _ => None,
        };
        let progress = key.and_then(|id| {
            let state = self.core.lock();
            let t = state.transfers.iter().find(|t| t.id == id)?;
            let percent = if t.total == 0 { -1 } else { (t.done * 100 / t.total).min(100) as i32 };
            let way = if t.incoming { "From" } else { "To" };
            Some(crate::android::Progress {
                id: t.id.clone(),
                title: t.title.clone(),
                text: format!("{way} {} · {} of {}", self.who.name, crate::android::size_words(t.done), crate::android::size_words(t.total)),
                percent,
            })
        });
        crate::android::show_progress(progress);
    }

    fn end(mut self, over: &Over) {
        #[cfg(target_os = "android")]
        crate::android::show_progress(None);
        let broken = matches!(over, Over::Broken(_));
        if let Some(s) = self.sending.take() {
            s.stop.store(true, Ordering::Relaxed);
            if broken && s.running {
                self.core.lock().resume_out.insert(self.who.peer.clone(), (s.key, s.job));
                finish(self.core, s.key, Status::Interrupted, None);
            } else {
                finish(self.core, s.key, Status::Cancelled, None);
            }
        }
        match self.receiving.take() {
            Some(Receiving::Running(inbound)) if broken => {
                let key = inbound.key;
                self.core.lock().resume_in.insert(self.who.peer.clone(), *inbound);
                finish(self.core, key, Status::Interrupted, None);
            }
            Some(receiving) => {
                let key = receiving.key();
                if let Receiving::Running(inbound) = receiving {
                    inbound.discard();
                }
                finish(self.core, key, Status::Cancelled, None);
            }
            None => {}
        }
        if !broken {
            self.core.lock().drop_resumable(&self.who.peer);
        }
    }
}

/// The part that only trusted friends reach.
async fn live(core: &Arc<Core>, mut conn: Conn, who: &Who) -> Option<String> {
    let (name, computer) = (who.name.clone(), who.computer.clone());
    update(core, who, |s| {
        s.connected = true;
        s.pairing = None;
        s.name = name;
        s.computer = computer;
    });
    let mut link = Link { core, who, sending: None, receiving: None, offers: VecDeque::new() };
    let interrupted = core.lock().resume_out.remove(&who.peer);
    if let Some((key, job)) = interrupted {
        link.offer(&conn, key, job);
    }
    let mut ticker = interval(Duration::from_millis(250));

    let over = loop {
        let event = tokio::select! {
            event = conn.next() => event,
            _ = ticker.tick() => {
                link.tick();
                continue;
            }
        };
        match event {
            Event::Data(id, bytes) => {
                if !link.data(&conn, id, &bytes) {
                    break Over::Closed(Some(format!("Disconnected {}: it sent something it shouldn't.", who.name)));
                }
            }
            Event::Msg(Msg::Offer { id, files }) => link.offered(&conn, id, files),
            Event::Msg(Msg::Answer { id, accept, file, offset, reason }) => {
                link.answered(&conn, id, accept, file, offset, reason)
            }
            Event::Msg(Msg::FileEnd { id, hash }) => link.file_end(&conn, id, &hash),
            Event::Msg(Msg::Done { id, ok, error }) => {
                if link.sending.as_ref().is_some_and(|s| s.key == id) {
                    if let Some(s) = link.sending.take() {
                        s.stop.store(true, Ordering::Relaxed);
                    }
                    let status = if ok { Status::Done } else { Status::Failed };
                    finish(core, id, status, error.map(|e| clean_label(&e, 160)));
                }
            }
            Event::Msg(Msg::Cancel { id }) => link.stop(id, Some(format!("{} cancelled.", who.name))),
            Event::Msg(Msg::Bye) => break Over::Closed(Some(format!("{} disconnected.", who.name))),
            Event::Msg(_) => {}
            Event::Command(Cmd::Send(job)) => {
                if link.sending.is_none() {
                    link.offer(&conn, u64::from_le_bytes(trust::random::<8>()), job);
                }
            }
            Event::Command(Cmd::AnswerOffer(id, accept)) => link.answer_offer(&conn, id, accept),
            Event::Command(Cmd::CancelTransfer(id)) => {
                conn.send(Msg::Cancel { id });
                link.stop(id, None);
            }
            Event::Command(Cmd::SendFailed(id, problem)) => {
                if link.sending.as_ref().is_some_and(|s| s.key == id) {
                    link.sending = None;
                    conn.send(Msg::Cancel { id });
                    finish(core, id, Status::Failed, Some(problem));
                }
            }
            Event::Command(Cmd::Disconnect) => {
                conn.send(Msg::Bye);
                break Over::Closed(None);
            }
            Event::Command(Cmd::Replace) => break Over::Broken(None),
            Event::Command(Cmd::PairAnswer(_)) => {}
            Event::Lost => break Over::Broken(Some(format!("The connection to {} was lost.", who.name))),
        }
    };
    link.end(&over);
    conn.close().await;
    match over {
        Over::Closed(note) | Over::Broken(note) => note,
    }
}
