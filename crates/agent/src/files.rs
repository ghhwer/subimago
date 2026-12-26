//! File operations. Paths are absolute; everything is done as root.

use crate::server::{check, invalid, Input};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use subimago_agent::*;

fn path(bytes: &[u8]) -> io::Result<&Path> {
    if !bytes.starts_with(b"/") || bytes.contains(&0) {
        return Err(invalid("the path must be absolute"));
    }
    Ok(Path::new(OsStr::from_bytes(bytes)))
}

pub fn read(conn: &mut File, p: &[u8]) -> io::Result<()> {
    // Not blocking: opening a pipe would wait for its other end.
    let mut f = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path(p)?)?;
    let m = f.metadata()?;
    if m.is_dir() {
        return Err(io::Error::from_raw_os_error(libc::EISDIR));
    }
    if !m.is_file() {
        return Err(invalid("not a file"));
    }
    let mut buf = vec![0; CHUNK];
    let mut out = Vec::new();
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        out.clear();
        record(&mut out, STDOUT, &buf[..n]);
        conn.write_all(&out)?;
    }
}

pub fn list(conn: &mut File, p: &[u8]) -> io::Result<()> {
    let mut out = Vec::new();
    for e in fs::read_dir(path(p)?)? {
        let e = e?;
        // It may be gone by now.
        let Ok(m) = e.metadata() else { continue };
        let t = m.file_type();
        let mut item = vec![if t.is_file() { b'f' } else if t.is_dir() { b'd' } else if t.is_symlink() { b'l' } else { b'?' }];
        item.extend(m.permissions().mode().to_be_bytes());
        item.extend(m.len().to_be_bytes());
        item.extend(m.mtime().to_be_bytes());
        item.extend(e.file_name().as_bytes());
        item.push(0);
        if t.is_symlink() {
            item.extend(fs::read_link(e.path()).unwrap_or_default().as_os_str().as_bytes());
        }
        record(&mut out, ENTRY, &item);
        if out.len() > CHUNK {
            conn.write_all(&out)?;
            out.clear();
        }
    }
    conn.write_all(&out)
}

pub fn remove(p: &[u8]) -> io::Result<()> {
    let p = path(p)?;
    if fs::symlink_metadata(p)?.is_dir() { fs::remove_dir_all(p) } else { fs::remove_file(p) }
}

pub fn mkdir(p: &[u8]) -> io::Result<()> {
    fs::create_dir_all(path(p)?)
}

/// A new file next to the one it is to replace. Gone again unless it is kept.
struct Temp(Option<PathBuf>);
impl Drop for Temp {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            let _ = fs::remove_file(p);
        }
    }
}

pub fn write(conn: &mut File, input: &mut Input, payload: &[u8]) -> io::Result<()> {
    let (mode, p) = payload.split_at_checked(4).ok_or_else(|| invalid("no path"))?;
    let mode = u32::from_be_bytes(mode.try_into().unwrap());
    let given = path(p)?;
    // Through a link, the file it leads to is written.
    let target = fs::canonicalize(given).unwrap_or_else(|_| given.to_path_buf());
    let old = fs::metadata(&target).ok();
    if old.as_ref().is_some_and(|m| m.is_dir()) {
        return Err(io::Error::from_raw_os_error(libc::EISDIR));
    }
    let special = old.as_ref().is_some_and(|m| !m.is_file());
    let mut temp = Temp(None);
    let mut f = if special {
        OpenOptions::new().write(true).open(&target)?
    } else {
        static N: AtomicU32 = AtomicU32::new(0);
        let name = format!(".subimago-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
        let at = target.parent().ok_or_else(|| invalid("not a file"))?.join(name);
        let f = OpenOptions::new().write(true).create_new(true).open(&at)?;
        temp.0 = Some(at);
        f
    };
    loop {
        match input.next(conn)? {
            Some((STDIN, data)) => {
                f.write_all(&data)?;
                let mut out = Vec::new();
                record(&mut out, TAKEN, &(data.len() as u32).to_be_bytes());
                conn.write_all(&out)?;
            }
            Some((END, _)) => break,
            Some(_) => return Err(invalid("unexpected record")),
            None => return Err(io::ErrorKind::UnexpectedEof.into()),
        }
    }
    if let Some(at) = &temp.0 {
        let mode = if mode != 0 { mode } else { old.as_ref().map_or(0o644, |m| m.mode()) };
        if let Some(m) = &old {
            use std::os::fd::AsRawFd;
            check(unsafe { libc::fchown(f.as_raw_fd(), m.uid(), m.gid()) })?;
        }
        f.set_permissions(fs::Permissions::from_mode(mode & 0o7777))?;
        drop(f);
        fs::rename(at, &target)?;
        temp.0 = None;
    }
    Ok(())
}
