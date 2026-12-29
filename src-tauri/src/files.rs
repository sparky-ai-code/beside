//! Everything that touches names and the disk. Names from the network are cleaned
//! here before they are shown or used, and the size limit is enforced here for
//! both the sender and the receiver.

use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
};

use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, MoveFileExW};

use crate::proto::{FileSpec, MAX_FILE, MAX_FILES};

const MAX_DEPTH: usize = 16;
const MAX_COMPONENT: usize = 120;
/// Never fill a disk to the last byte.
pub const SPARE_SPACE: u64 = 100 * 1024 * 1024;

/// Characters that can hide or reorder what a name looks like.
pub fn is_invisible(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}' | '\u{061C}')
}

/// A person or computer name: plain text, one line, short.
pub fn clean_label(raw: &str, max: usize) -> String {
    let text: String = raw.chars().filter(|c| !is_invisible(*c)).take(max * 4).collect();
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(max).collect()
}

fn is_reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end().to_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$") {
        return true;
    }
    let mut chars = stem.chars();
    let prefix: String = chars.by_ref().take(3).collect();
    let digit = chars.next();
    (prefix == "COM" || prefix == "LPT")
        && chars.next().is_none()
        && digit.is_some_and(|d| d.is_ascii_digit() || matches!(d, '¹' | '²' | '³'))
}

fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, ""),
    }
}

/// One folder or file name, or `None` if nothing safe is left.
pub fn clean_component(raw: &str) -> Option<String> {
    let replaced: String = raw
        .chars()
        .filter(|c| !is_invisible(*c))
        // ':' covers drive letters and alternate data streams.
        .map(|c| if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') { '_' } else { c })
        .collect();
    // Windows silently drops trailing dots and spaces, so drop them first.
    let mut name = replaced.trim_start_matches(' ').trim_end_matches([' ', '.']).to_string();
    if name.is_empty() {
        return None;
    }
    if name.chars().count() > MAX_COMPONENT {
        let (stem, ext) = split_extension(&name);
        let ext: String = ext.chars().take(20).collect();
        let stem: String = stem.chars().take(MAX_COMPONENT - ext.chars().count()).collect();
        name = format!("{stem}{ext}").trim_end_matches([' ', '.']).to_string();
    }
    if is_reserved(&name) {
        name.insert(0, '_');
    }
    Some(name)
}

/// A relative path that cannot leave the folder it is joined to.
pub fn clean_path(raw: &str) -> Option<String> {
    let parts: Vec<String> = raw.split(['/', '\\']).filter_map(clean_component).collect();
    if parts.is_empty() || parts.len() > MAX_DEPTH {
        return None;
    }
    Some(parts.join("/"))
}

/// Programs, scripts and documents that can run code.
pub fn is_risky(path: &str) -> bool {
    const RISKY: &[&str] = &[
        "appinstaller", "application", "appref-ms", "appx", "appxbundle", "bat", "chm", "cmd", "com", "cpl",
        "diagcab", "dll", "docm", "exe", "gadget", "hta", "img", "inf", "iso", "jar", "js", "jse", "library-ms",
        "lnk", "msc", "msi", "msix", "msixbundle", "msp", "mst", "pif", "pptm", "ps1", "ps1xml", "psc1", "psd1",
        "psm1", "py", "pyw", "rdp", "reg", "scf", "scr", "search-ms", "settingcontent-ms", "sys", "url", "vb",
        "vbe", "vbs", "vhd", "vhdx", "ws", "wsc", "wsf", "wsh", "xlam", "xll", "xlsm",
    ];
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').is_some_and(|(_, ext)| RISKY.contains(&ext.to_lowercase().as_str()))
}

/// Checks an incoming file list and returns it with safe names.
pub fn check_offer(files: &[FileSpec]) -> Result<Vec<FileSpec>, &'static str> {
    if files.is_empty() {
        return Err("Nothing to receive.");
    }
    if files.len() > MAX_FILES {
        return Err("Too many files in one go.");
    }
    let mut total: u64 = 0;
    files
        .iter()
        .map(|f| {
            if f.size > MAX_FILE {
                return Err("A file is larger than 10 GB.");
            }
            total = total.checked_add(f.size).ok_or("The total size is not believable.")?;
            let path = clean_path(&f.path).ok_or("A file name could not be used.")?;
            Ok(FileSpec { path, size: f.size })
        })
        .collect()
}

/// Turns picked or dropped paths into the list to send. Links and junctions are
/// never followed.
pub fn collect(paths: &[PathBuf]) -> Result<Vec<(PathBuf, FileSpec)>, String> {
    fn walk(path: &Path, rel: &str, depth: usize, out: &mut Vec<(PathBuf, FileSpec)>) -> Result<(), String> {
        let meta = fs::symlink_metadata(path).map_err(|e| format!("Can't read {rel}: {e}"))?;
        if meta.file_type().is_symlink() {
            return Ok(());
        }
        if meta.is_dir() {
            if depth >= MAX_DEPTH - 1 {
                return Err(format!("The folder {rel} is nested too deeply."));
            }
            for entry in fs::read_dir(path).map_err(|e| format!("Can't open {rel}: {e}"))? {
                let entry = entry.map_err(|e| format!("Can't open {rel}: {e}"))?;
                let name = entry.file_name().to_string_lossy().into_owned();
                walk(&entry.path(), &format!("{rel}/{name}"), depth + 1, out)?;
            }
        } else if meta.is_file() {
            if meta.len() > MAX_FILE {
                return Err(format!("{rel} is larger than 10 GB, the most Beside can send."));
            }
            if out.len() >= MAX_FILES {
                return Err(format!("That is more than {MAX_FILES} files. Send them in smaller groups."));
            }
            out.push((path.to_path_buf(), FileSpec { path: rel.to_string(), size: meta.len() }));
        }
        Ok(())
    }

    let mut out = Vec::new();
    for path in paths {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
        let name = name.ok_or("Pick files or folders, not a whole drive.")?;
        walk(path, &name, 0, &mut out)?;
    }
    if out.is_empty() {
        return Err("There are no files in there.".into());
    }
    Ok(out)
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain([0]).collect()
}

/// `std` adds the long-path prefix for its own calls; raw Win32 calls need it too.
fn wide_path(path: &Path) -> Vec<u16> {
    let text = path.as_os_str().to_string_lossy();
    if text.len() > 240 && !text.starts_with(r"\\") {
        return wide(OsStr::new(&format!(r"\\?\{}", text.replace('/', r"\"))));
    }
    wide(path.as_os_str())
}

pub fn free_space(dir: &Path) -> u64 {
    let mut free = 0u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(wide_path(dir).as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut())
    };
    if ok == 0 {
        0
    } else {
        free
    }
}

fn numbered(name: &str, n: u32, is_dir: bool) -> String {
    if n == 1 {
        return name.to_string();
    }
    let (stem, ext) = if is_dir { (name, "") } else { split_extension(name) };
    format!("{stem} ({n}){ext}")
}

/// Creates a new folder, adding a number instead of reusing one that exists.
pub fn create_new_dir(parent: &Path, name: &str) -> io::Result<PathBuf> {
    for n in 1..10_000 {
        let path = parent.join(numbered(name, n, true));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("too many folders with the same name"))
}

/// Walks (and makes) sub-folders below `base`, refusing to pass through a link.
pub fn ensure_dirs(base: &Path, parts: &[&str]) -> io::Result<PathBuf> {
    let mut path = base.to_path_buf();
    for part in parts {
        path.push(part);
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let meta = fs::symlink_metadata(&path)?;
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(io::Error::other("something else is in the way of a folder"));
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(path)
}

pub fn create_part(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

/// Windows' "this came from the internet" tag, so SmartScreen still checks the file.
/// Only NTFS can hold it.
pub fn mark_from_internet(path: &Path) -> io::Result<()> {
    let mut stream = path.as_os_str().to_os_string();
    stream.push(":Zone.Identifier");
    fs::write(PathBuf::from(stream), "[ZoneTransfer]\r\nZoneId=3\r\n")
}

/// Gives a finished partial file its real name without ever overwriting.
pub fn finish_part(part: &Path, dir: &Path, name: &str) -> io::Result<PathBuf> {
    for n in 1..10_000 {
        let target = dir.join(numbered(name, n, false));
        // No REPLACE_EXISTING flag: the move fails if the name is taken.
        if unsafe { MoveFileExW(wide_path(part).as_ptr(), wide_path(&target).as_ptr(), 0) } != 0 {
            return Ok(target);
        }
        let err = io::Error::last_os_error();
        if fs::symlink_metadata(&target).is_err() {
            return Err(err);
        }
    }
    Err(io::Error::other("too many files with the same name"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_cannot_escape_or_hide() {
        let cases = [
            (r"..\..\Windows\System32\evil.dll", "Windows/System32/evil.dll"),
            ("/etc/passwd", "etc/passwd"),
            (r"C:\Users\me\a.txt", "C_/Users/me/a.txt"),
            (r"\\server\share\a.txt", "server/share/a.txt"),
            ("notes.txt:hidden", "notes.txt_hidden"),
            ("a/./../b", "a/b"),
            ("run.exe. . .", "run.exe"),
            ("CON", "_CON"),
            ("com1.txt", "_com1.txt"),
            ("LPT¹", "_LPT¹"),
            ("nul .tar.gz", "_nul .tar.gz"),
            ("photo\u{202E}gpj.exe", "photogpj.exe"),
            ("a<b>|c?.jpg", "a_b__c_.jpg"),
            ("console.log", "console.log"),
        ];
        for (raw, clean) in cases {
            assert_eq!(clean_path(raw).as_deref(), Some(clean), "{raw:?}");
        }
        for nothing in ["", "..", "../..", "///", "   ", "\u{0}"] {
            assert_eq!(clean_path(nothing), None, "{nothing:?}");
        }
        assert!(clean_component(&"x".repeat(500)).unwrap().chars().count() <= MAX_COMPONENT);
        assert!(is_risky("folder/Setup.EXE") && is_risky("a.lnk") && is_risky("a.ps1"));
        assert!(!is_risky("holiday.jpg") && !is_risky("exe"));
    }

    #[test]
    fn size_limits_hold() {
        let file = |size| FileSpec { path: "a.bin".into(), size };
        assert!(check_offer(&[file(MAX_FILE)]).is_ok());
        assert!(check_offer(&[file(MAX_FILE + 1)]).is_err());
        assert!(check_offer(&[file(1), file(u64::MAX)]).is_err());
        assert!(check_offer(&[]).is_err());
        assert!(check_offer(&vec![file(1); MAX_FILES + 1]).is_err());

        // The sender refuses too. A sparse file needs no disk space.
        let dir = std::env::temp_dir().join(format!("beside-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let big = dir.join("big.bin");
        File::create(&big).unwrap().set_len(MAX_FILE + 1).unwrap();
        let refused = collect(std::slice::from_ref(&big));
        fs::remove_dir_all(&dir).unwrap();
        assert!(refused.unwrap_err().contains("10 GB"));
    }
}
