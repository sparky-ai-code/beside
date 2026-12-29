//! Moving bytes: streaming from disk on one side, into a partial file on the
//! other, with a SHA-256 check before the file gets its real name.

use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Read, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
};

use ring::digest;
use tokio::sync::mpsc;

use crate::{
    files::{self, create_new_dir, ensure_dirs},
    identity::hex,
    proto::{FileSpec, Frame, Msg, CHUNK},
};

pub type Outgoing = Arc<Vec<(PathBuf, FileSpec)>>;

fn hasher() -> digest::Context {
    digest::Context::new(&digest::SHA256)
}

/// Reads `length` bytes, hashing them and handing each chunk to `each`.
fn stream(
    file: &mut File,
    mut length: u64,
    hash: &mut digest::Context,
    mut each: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut buffer = vec![0u8; CHUNK];
    while length > 0 {
        let want = length.min(CHUNK as u64) as usize;
        let got = file.read(&mut buffer[..want])?;
        if got == 0 {
            return Err(io::Error::other("it got shorter while being read"));
        }
        hash.update(&buffer[..got]);
        each(&buffer[..got])?;
        length -= got as u64;
    }
    Ok(())
}

/// Sends the files from `start`/`offset` on. Runs on its own thread; the bounded
/// channel keeps memory flat however big the files are.
pub fn send(
    job: Outgoing,
    key: u64,
    start: usize,
    offset: u64,
    wire: mpsc::Sender<Frame>,
    cancel: Arc<AtomicBool>,
    sent: Arc<AtomicU64>,
) -> Result<(), String> {
    let stopped = || io::Error::other("stopped");
    for (index, (path, spec)) in job.iter().enumerate().skip(start) {
        let one = || -> io::Result<()> {
            if fs::symlink_metadata(path)?.file_type().is_symlink() {
                return Err(io::Error::other("it turned into a link"));
            }
            let mut file = File::open(path)?;
            let mut hash = hasher();
            let skip = if index == start { offset.min(spec.size) } else { 0 };
            stream(&mut file, skip, &mut hash, |_| Ok(()))?;
            stream(&mut file, spec.size - skip, &mut hash, |bytes| {
                if cancel.load(Ordering::Relaxed) {
                    return Err(stopped());
                }
                wire.blocking_send(Frame::Data { id: key, bytes: bytes.to_vec() }).map_err(|_| stopped())?;
                sent.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                Ok(())
            })?;
            let hash = hex(hash.finish().as_ref());
            wire.blocking_send(Frame::Msg(Msg::FileEnd { id: key, hash })).map_err(|_| stopped())
        };
        one().map_err(|e| format!("Couldn't send {}: {e}", spec.path))?;
    }
    Ok(())
}

struct Part {
    file: File,
    path: PathBuf,
    dir: PathBuf,
    name: String,
    written: u64,
    hash: digest::Context,
}

/// An accepted transfer being received. Names in `files` are already cleaned.
pub struct Inbound {
    pub key: u64,
    pub files: Arc<Vec<FileSpec>>,
    root: PathBuf,
    /// Incoming top folder name → the new folder it is saved in.
    tops: HashMap<String, PathBuf>,
    index: usize,
    part: Option<Part>,
    pub done: u64,
    pub saved: Vec<PathBuf>,
}

impl Inbound {
    /// Creates the destination folders. Existing ones are never reused.
    pub fn new(key: u64, files: Arc<Vec<FileSpec>>, root: PathBuf) -> io::Result<Inbound> {
        fs::create_dir_all(&root)?;
        let mut tops = HashMap::new();
        for spec in files.iter() {
            if let Some((top, _)) = spec.path.split_once('/') {
                if !tops.contains_key(top) {
                    tops.insert(top.to_string(), create_new_dir(&root, top)?);
                }
            }
        }
        Ok(Inbound { key, files, root, tops, index: 0, part: None, done: 0, saved: Vec::new() })
    }

    /// Where the person should look for what arrived.
    pub fn folder(&self) -> PathBuf {
        match self.tops.values().next() {
            Some(top) if self.tops.len() == 1 && self.files.iter().all(|f| f.path.contains('/')) => top.clone(),
            _ => self.root.clone(),
        }
    }

    pub fn current_name(&self) -> &str {
        self.files.get(self.index).map_or("", |f| &f.path)
    }

    fn open_part(&mut self) -> io::Result<&mut Part> {
        if self.part.is_none() {
            let spec = self.files.get(self.index).ok_or_else(|| io::Error::other("more files than announced"))?;
            let mut parts: Vec<&str> = spec.path.split('/').collect();
            let name = parts.pop().unwrap_or_default().to_string();
            let dir = match parts.split_first() {
                Some((top, rest)) => ensure_dirs(&self.tops[*top], rest)?,
                None => self.root.clone(),
            };
            let path = dir.join(format!("beside-{:016x}-{}.part", self.key, self.index));
            let file = files::create_part(&path)?;
            self.part = Some(Part { file, path, dir, name, written: 0, hash: hasher() });
        }
        Ok(self.part.as_mut().expect("just set"))
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        let size = self.files.get(self.index).map_or(0, |f| f.size);
        let part = self.open_part().map_err(|e| format!("Couldn't save: {e}"))?;
        if part.written + bytes.len() as u64 > size {
            return Err("More data arrived than was announced.".into());
        }
        part.file.write_all(bytes).map_err(|e| format!("Couldn't save: {e}"))?;
        part.hash.update(bytes);
        part.written += bytes.len() as u64;
        self.done += bytes.len() as u64;
        Ok(())
    }

    /// Checks size and hash, then renames. Returns `true` after the last file.
    pub fn finish_file(&mut self, expected: &str) -> Result<bool, String> {
        self.open_part().map_err(|e| format!("Couldn't save: {e}"))?;
        let size = self.files[self.index].size;
        let part = self.part.take().expect("just opened");
        let good = part.written == size && hex(part.hash.finish().as_ref()) == expected;
        drop(part.file);
        if !good {
            let _ = fs::remove_file(&part.path);
            return Err(format!("{} arrived damaged, so it was thrown away.", self.files[self.index].path));
        }
        // Fails on drives that can't store the tag (not NTFS); the file is still fine.
        let _ = files::mark_from_internet(&part.path);
        let saved = files::finish_part(&part.path, &part.dir, &part.name).map_err(|e| format!("Couldn't save: {e}"))?;
        self.saved.push(saved);
        self.index += 1;
        Ok(self.index == self.files.len())
    }

    /// Where the sender should continue after a dropped connection.
    pub fn resume_point(&mut self) -> io::Result<(u32, u64)> {
        let mut offset = 0;
        if let Some(part) = self.part.as_mut() {
            part.file.flush()?;
            offset = part.written;
        }
        Ok((self.index as u32, offset))
    }

    /// Throws away the unfinished file and any folders left empty.
    pub fn discard(mut self) {
        if let Some(part) = self.part.take() {
            drop(part.file);
            let _ = fs::remove_file(part.path);
        }
        for top in self.tops.values() {
            // `remove_dir` only removes empty folders, so finished files stay.
            fn prune(dir: &std::path::Path) {
                for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                    if entry.file_type().is_ok_and(|t| t.is_dir()) {
                        prune(&entry.path());
                    }
                }
                let _ = fs::remove_dir(dir);
            }
            prune(top);
        }
    }
}
