//! `subimago layer build DIR --store STORE [--exclude PATH]...`: turn a host directory
//! into a layer in a dev store and print its digest. Deterministic: ownership is
//! forced to root and mtimes to 0, so the same tree always gives the same digest.
//! Device nodes, sockets and fifos are skipped; setuid/setgid bits are dropped.

use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use subimago_machine::vfs::layer::{chunk_into, hex, Entry, Kind, Manifest};
use subimago_machine::vfs::Store;

fn walk(store: &dyn Store, dir: &Path, rel: &[u8], exclude: &[Vec<u8>], out: &mut Vec<Entry>) -> std::io::Result<()> {
    let mut names: Vec<_> = std::fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    names.sort_by_key(|e| e.file_name());
    for e in names {
        let mut path = rel.to_vec();
        if !path.is_empty() {
            path.push(b'/');
        }
        path.extend(e.file_name().as_bytes());
        if exclude.contains(&path) {
            continue;
        }
        let md = std::fs::symlink_metadata(e.path())?;
        let mode = md.permissions().mode() & 0o1777;
        let ft = md.file_type();
        let kind = if ft.is_dir() {
            walk(store, &e.path(), &path, exclude, out)?;
            Kind::Dir { opaque: false }
        } else if ft.is_symlink() {
            Kind::Symlink(std::fs::read_link(e.path())?.as_os_str().as_bytes().to_vec())
        } else if ft.is_file() {
            let data = std::fs::read(e.path())?;
            Kind::File { size: md.size(), chunks: chunk_into(store, &data) }
        } else {
            continue;
        };
        out.push(Entry { path, kind, mode, uid: 0, gid: 0, mtime: 0 });
    }
    Ok(())
}

pub fn build(store: &dyn Store, dir: &Path, exclude: &[String]) -> std::io::Result<String> {
    let mut entries = Vec::new();
    let exclude: Vec<Vec<u8>> = exclude.iter().map(|s| s.as_bytes().to_vec()).collect();
    walk(store, dir, &[], &exclude, &mut entries)?;
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    let n = entries.len();
    let d = store.put(&Manifest { built_on: None, sealed: false, entries }.encode());
    eprintln!("subimago: layer of {n} entries");
    Ok(hex(&d))
}
