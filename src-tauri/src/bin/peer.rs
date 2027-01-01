//! A desktop peer without a window, for the automated tests. It runs the same code as
//! the app (discovery, pairing, transfers). Commands arrive on stdin, one per line.
//! Events are printed as lines that start with an upper-case word.
//!
//! Usage: beside-peer <profile-dir> <tcp-port> <name> <downloads-dir>

use std::{collections::HashMap, io::BufRead, path::PathBuf, sync::Arc, time::Duration};

use beside_lib::{
    app::{Core, Status},
    net,
    session::Cmd,
};

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 5 {
        eprintln!("usage: beside-peer <profile-dir> <tcp-port> <name> <downloads-dir>");
        std::process::exit(2);
    }
    let port: u16 = args[2].parse().expect("the port must be a number");
    let core = Core::new(PathBuf::from(&args[1]), PathBuf::from(&args[4]), port).expect("the peer could not start");
    core.set_name(&args[3]);
    println!("ID {}", core.identity.id);
    tokio::spawn(net::run(core.clone()));

    let (lines_tx, mut lines) = tokio::sync::mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if lines_tx.send(line).is_err() {
                break;
            }
        }
    });

    let mut seen: HashMap<String, String> = HashMap::new();
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    loop {
        tokio::select! {
            line = lines.recv() => match line {
                Some(line) => {
                    if !command(&core, line.trim()) {
                        break;
                    }
                }
                None => break,
            },
            _ = tick.tick() => report(&core, &mut seen),
        }
    }
    std::process::exit(0);
}

fn first_connected(core: &Arc<Core>) -> Option<String> {
    core.lock().sessions.iter().find(|(_, s)| s.connected).map(|(id, _)| id.clone())
}

/// Runs one command. Returns `false` to stop.
fn command(core: &Arc<Core>, line: &str) -> bool {
    let mut words = line.split_whitespace();
    let Some(verb) = words.next() else { return true };
    let rest: Vec<&str> = words.collect();
    match verb {
        "quit" => return false,
        "visible" => core.set_visible(rest.first() == Some(&"on")),
        "connect" => {
            if let Some(id) = rest.first() {
                core.connect(id);
            }
        }
        // `pair yes` accepts a request or confirms the codes match; `pair no` declines or cancels.
        "pair" => {
            let yes = rest.first() == Some(&"yes");
            let waiting = core
                .lock()
                .sessions
                .iter()
                .find(|(_, s)| s.pairing.is_some())
                .map(|(id, _)| id.clone());
            if let Some(id) = waiting {
                core.command(&id, Cmd::PairAnswer(yes));
            }
        }
        "send" => {
            let paths: Vec<PathBuf> = rest.iter().map(|p| PathBuf::from(*p)).collect();
            match first_connected(core) {
                Some(id) => {
                    if let Err(problem) = core.send_paths(&id, &paths) {
                        println!("ERROR {problem}");
                    }
                }
                None => println!("ERROR not connected"),
            }
        }
        "answer" => {
            if let Some(id) = rest.first() {
                core.answer_offer(id, rest.get(1) == Some(&"yes"));
            }
        }
        "cancel" => {
            if let Some(id) = rest.first() {
                core.cancel_transfer(id);
            }
        }
        "disconnect" => {
            if let Some(id) = first_connected(core) {
                core.disconnect(&id);
            }
        }
        // Drops the connection without saying goodbye, as a lost Wi-Fi link would.
        "drop" => {
            if let Some(id) = first_connected(core) {
                core.command(&id, Cmd::Replace);
            }
        }
        "forget" => {
            if let Some(id) = rest.first() {
                core.forget(id);
            }
        }
        other => println!("ERROR unknown command {other}"),
    }
    true
}

/// Prints what changed since the last look.
fn report(core: &Arc<Core>, seen: &mut HashMap<String, String>) {
    let mut lines: Vec<(String, String)> = Vec::new();
    {
        let state = core.lock();
        for (id, peer) in &state.peers {
            lines.push((format!("peer:{id}"), format!("PEER {id} {} nearby", peer.name)));
        }
        for (id, session) in &state.sessions {
            let pairing = session
                .pairing
                .as_ref()
                .map(|p| format!(" pairing code={} stage={} incoming={} confirmed={}", p.code, p.stage, p.incoming, p.confirmed))
                .unwrap_or_default();
            lines.push((format!("session:{id}"), format!("SESSION {id} connected={}{pairing}", session.connected)));
        }
        for t in &state.transfers {
            lines.push((
                format!("xfer:{}", t.id),
                format!("XFER {} {:?} incoming={} {}/{} {}", t.id, t.status, t.incoming, t.done, t.total, t.title),
            ));
            if t.incoming && t.status == Status::Done {
                let saved: Vec<String> = t.saved.iter().map(|p| p.display().to_string()).collect();
                lines.push((format!("recv:{}", t.id), format!("RECEIVED {} {}", t.id, saved.join("|"))));
            }
        }
    }
    for (key, line) in lines {
        if seen.get(&key) != Some(&line) {
            println!("{line}");
            seen.insert(key, line);
        }
    }
}
