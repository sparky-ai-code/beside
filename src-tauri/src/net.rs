//! Finding each other. Beside only ever binds to private local addresses: one UDP
//! socket (discovery) and one TCP listener per local adapter.

use std::{
    collections::{HashMap, VecDeque},
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::{
    net::{TcpListener, UdpSocket},
    task::JoinHandle,
};
#[cfg(windows)]
use windows_sys::Win32::{
    NetworkManagement::{
        IpHelper::{
            GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
            IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
        },
        Ndis::IfOperStatusUp,
    },
    Networking::WinSock::{AF_INET, SOCKADDR_IN},
};

use crate::{app::Core, files::clean_label, session};

pub const DISCOVERY_PORT: u16 = 48765;
pub const NAME_MAX: usize = 32;
const EVERY: Duration = Duration::from_secs(3);
pub const PEER_TTL: Duration = Duration::from_secs(10);

pub fn is_local(ip: IpAddr) -> bool {
    // Debug builds on Linux and Android also accept loopback, so the emulator tests can
    // reach a desktop peer through the emulator's host address. Release builds never do.
    matches!(ip, IpAddr::V4(v4) if v4.is_private() || v4.is_link_local() || (cfg!(all(debug_assertions, not(windows))) && v4.is_loopback()))
}

/// Private IPv4 addresses of adapters that are up, each with its broadcast address.
#[cfg(not(windows))]
pub fn local_adapters() -> Vec<(Ipv4Addr, Ipv4Addr)> {
    let mut found = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `list` with a linked list that freeifaddrs releases below.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return found;
    }
    let mut cursor = list;
    while !cursor.is_null() {
        // SAFETY: every node of the list stays valid until freeifaddrs.
        let entry = unsafe { &*cursor };
        let up = entry.ifa_flags & libc::IFF_UP as u32 != 0;
        let loopback = entry.ifa_flags & libc::IFF_LOOPBACK as u32 != 0;
        if up && !loopback && !entry.ifa_addr.is_null() && !entry.ifa_netmask.is_null() {
            // SAFETY: the family check makes these the IPv4 structures they claim to be.
            unsafe {
                if (*entry.ifa_addr).sa_family as i32 == libc::AF_INET {
                    let address = &*(entry.ifa_addr as *const libc::sockaddr_in);
                    let mask = &*(entry.ifa_netmask as *const libc::sockaddr_in);
                    let ip = u32::from_be(address.sin_addr.s_addr);
                    let netmask = u32::from_be(mask.sin_addr.s_addr);
                    let ip = Ipv4Addr::from(ip);
                    if is_local(ip.into()) {
                        found.push((ip, Ipv4Addr::from(u32::from(ip) | !netmask)));
                    }
                }
            }
        }
        cursor = entry.ifa_next;
    }
    #[cfg(all(debug_assertions, not(windows)))]
    {
        // Debug builds also listen on loopback (see `is_local`).
        found.push((Ipv4Addr::LOCALHOST, Ipv4Addr::new(127, 255, 255, 255)));
    }
    // SAFETY: `list` came from getifaddrs and is not used after this.
    unsafe { libc::freeifaddrs(list) };
    found
}

/// Private IPv4 addresses of adapters that are up, each with its broadcast address.
#[cfg(windows)]
pub fn local_adapters() -> Vec<(Ipv4Addr, Ipv4Addr)> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size: u32 = 32 * 1024;
    let mut found = Vec::new();
    for _ in 0..3 {
        // u64 elements keep the buffer aligned for the structures written into it.
        let mut buffer = vec![0u64; size as usize / 8 + 1];
        let first = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        let result = unsafe { GetAdaptersAddresses(AF_INET as u32, flags, std::ptr::null(), first, &mut size) };
        if result == 111 {
            continue; // ERROR_BUFFER_OVERFLOW, `size` now says how much is needed
        }
        if result != 0 {
            break;
        }
        let mut adapter = first;
        // SAFETY: the API filled a linked list inside `buffer`, which outlives this walk.
        unsafe {
            while !adapter.is_null() {
                let a = &*adapter;
                if a.OperStatus == IfOperStatusUp && a.IfType != IF_TYPE_SOFTWARE_LOOPBACK {
                    let mut unicast = a.FirstUnicastAddress;
                    while !unicast.is_null() {
                        let u = &*unicast;
                        let sockaddr = u.Address.lpSockaddr;
                        if !sockaddr.is_null() && (*sockaddr).sa_family == AF_INET {
                            let raw = (*sockaddr.cast::<SOCKADDR_IN>()).sin_addr.S_un.S_addr;
                            let ip = Ipv4Addr::from(raw.to_ne_bytes());
                            let prefix = u.OnLinkPrefixLength.min(32) as u32;
                            if is_local(ip.into()) {
                                let host = u32::MAX.checked_shr(prefix).unwrap_or(0);
                                found.push((ip, Ipv4Addr::from(u32::from(ip) | host)));
                            }
                        }
                        unicast = u.Next;
                    }
                }
                adapter = a.Next;
            }
        }
        break;
    }
    found
}

#[derive(Serialize, Deserialize)]
struct Beacon {
    beside: u8,
    id: String,
    name: String,
    computer: String,
    port: u16,
    #[serde(default)]
    bye: bool,
}

struct Adapter {
    broadcast: Ipv4Addr,
    udp: Arc<UdpSocket>,
    port: u16,
    tasks: [JoinHandle<()>; 2],
}

impl Drop for Adapter {
    fn drop(&mut self) {
        self.tasks.iter().for_each(JoinHandle::abort);
    }
}

/// Recent connection times per address, to stop one device hammering us.
#[derive(Default)]
struct Limiter(Mutex<HashMap<IpAddr, VecDeque<Instant>>>);

impl Limiter {
    fn allow(&self, ip: IpAddr) -> bool {
        let mut map = self.0.lock().expect("limiter lock");
        let now = Instant::now();
        map.retain(|_, times| times.back().is_some_and(|t| now.duration_since(*t) < Duration::from_secs(10)));
        if map.len() >= 256 && !map.contains_key(&ip) {
            return false;
        }
        let times = map.entry(ip).or_default();
        times.retain(|t| now.duration_since(*t) < Duration::from_secs(10));
        times.push_back(now);
        while times.len() > 24 {
            times.pop_front();
        }
        times.len() <= 12
    }
}

fn discovery_socket(ip: Ipv4Addr) -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    // Lets two profiles on one PC share the discovery port.
    socket.set_reuse_address(true)?;
    socket.set_broadcast(true)?;
    socket.set_nonblocking(true)?;
    // Windows delivers broadcasts to an adapter's own address. Linux and Android only
    // deliver them to a socket bound to the wildcard address, so they listen there.
    #[cfg(windows)]
    let bind = SocketAddr::from((ip, DISCOVERY_PORT));
    #[cfg(not(windows))]
    let bind = SocketAddr::from((Ipv4Addr::UNSPECIFIED, DISCOVERY_PORT));
    let _ = ip;
    socket.bind(&bind.into())?;
    UdpSocket::from_std(socket.into())
}

async fn open(core: &Arc<Core>, ip: Ipv4Addr, broadcast: Ipv4Addr, limiter: &Arc<Limiter>) -> io::Result<Adapter> {
    let udp = Arc::new(discovery_socket(ip)?);
    let listener = match TcpListener::bind((ip, core.preferred_port)).await {
        Ok(listener) => listener,
        Err(_) => TcpListener::bind((ip, 0)).await?,
    };
    let port = listener.local_addr()?.port();

    let accept = {
        let (core, limiter) = (core.clone(), limiter.clone());
        tokio::spawn(async move {
            loop {
                let Ok((tcp, from)) = listener.accept().await else {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    continue;
                };
                if is_local(from.ip()) && core.visible() && limiter.allow(from.ip()) {
                    tokio::spawn(session::answer(core.clone(), tcp, from.ip()));
                }
            }
        })
    };

    let listen = {
        let (core, udp) = (core.clone(), udp.clone());
        tokio::spawn(async move {
            let mut buffer = [0u8; 1024];
            loop {
                let Ok((len, SocketAddr::V4(from))) = udp.recv_from(&mut buffer).await else {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                };
                if !is_local((*from.ip()).into()) {
                    continue;
                }
                let Ok(beacon) = serde_json::from_slice::<Beacon>(&buffer[..len]) else { continue };
                if beacon.beside != 1 || beacon.port == 0 || beacon.id == core.identity.id {
                    continue;
                }
                if beacon.id.len() != 64 || !beacon.id.bytes().all(|b| b.is_ascii_hexdigit()) {
                    continue;
                }
                let address = SocketAddrV4::new(*from.ip(), beacon.port);
                if beacon.bye {
                    core.peer_left(&beacon.id, *from.ip());
                    continue;
                }
                let name = clean_label(&beacon.name, NAME_MAX);
                let computer = clean_label(&beacon.computer, NAME_MAX);
                if name.is_empty() {
                    continue;
                }
                // Answer a newcomer directly, so they see us even if our broadcasts don't reach them.
                if core.peer_seen(beacon.id, name, computer, address) && core.visible() {
                    let _ = udp.send_to(&hello(&core, port, false), from).await;
                }
            }
        })
    };

    Ok(Adapter { broadcast, udp, port, tasks: [accept, listen] })
}

fn hello(core: &Core, port: u16, bye: bool) -> Vec<u8> {
    let beacon = Beacon {
        beside: 1,
        id: core.identity.id.clone(),
        name: core.my_name(),
        computer: core.computer.clone(),
        port,
        bye,
    };
    serde_json::to_vec(&beacon).unwrap_or_default()
}

async fn announce(core: &Core, adapter: &Adapter, bye: bool) {
    let packet = hello(core, adapter.port, bye);
    for target in [adapter.broadcast, Ipv4Addr::BROADCAST] {
        let _ = adapter.udp.send_to(&packet, (target, DISCOVERY_PORT)).await;
    }
}

/// Follows adapters coming and going, and says hello every few seconds.
pub async fn run(core: Arc<Core>) {
    let limiter = Arc::new(Limiter::default());
    let mut adapters: HashMap<Ipv4Addr, Adapter> = HashMap::new();
    let mut was_visible = false;
    loop {
        #[cfg(target_os = "android")]
        {
            // Debug builds only (the Android side checks): lets an emulator, which blocks
            // broadcasts, be pointed at a desktop peer. Release builds never reach this.
            if let Some((id, address, name)) = crate::android::debug_peer() {
                core.peer_seen(id, name, "Debug peer".into(), address);
            }
        }
        let present = local_adapters();
        adapters.retain(|ip, a| present.iter().any(|(p, b)| p == ip && *b == a.broadcast));
        for (ip, broadcast) in &present {
            if !adapters.contains_key(ip) {
                if let Ok(adapter) = open(&core, *ip, *broadcast, &limiter).await {
                    adapters.insert(*ip, adapter);
                }
            }
        }
        let visible = core.visible();
        #[cfg(target_os = "android")]
        {
            if visible != was_visible {
                crate::android::set_multicast(visible);
            }
        }
        for adapter in adapters.values() {
            if visible {
                announce(&core, adapter, false).await;
            } else if was_visible {
                announce(&core, adapter, true).await;
            }
        }
        was_visible = visible;
        core.tick(!adapters.is_empty());
        tokio::select! {
            _ = tokio::time::sleep(EVERY) => {}
            _ = core.announce_now.notified() => {}
        }
    }
}
