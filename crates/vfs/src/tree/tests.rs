use super::*;

fn setup() -> (Rc<MemStore>, Vfs) {
    let st = Rc::new(MemStore::default());
    let base = put_layer(
        &*st,
        vec![
            dir_entry("bin", false),
            file_entry(&*st, "bin/sh", b"#!shell", 0o755),
            dir_entry("etc", false),
            file_entry(&*st, "etc/motd", b"hello", 0o644),
            dir_entry("etc/conf.d", false),
            file_entry(&*st, "etc/conf.d/a", b"A", 0o644),
        ],
        None,
    );
    let v = Vfs::mount(st.clone(), &base, &[], Quota::default(), Limits::default()).unwrap();
    (st, v)
}

fn walk(v: &Vfs, path: &str) -> R<u64> {
    path.split('/').filter(|c| !c.is_empty()).try_fold(ROOT, |d, c| v.lookup(d, c.as_bytes()))
}

fn cat(v: &Vfs, path: &str) -> String {
    let ino = walk(v, path).unwrap();
    let size = v.getattr(ino).unwrap().size;
    String::from_utf8(v.read(ino, 0, size as usize).unwrap()).unwrap()
}

#[test]
fn mounts_and_reads() {
    let (_, v) = setup();
    assert_eq!(cat(&v, "etc/motd"), "hello");
    assert_eq!(v.getattr(walk(&v, "bin/sh").unwrap()).unwrap().mode, S_IFREG | 0o755);
    assert_eq!(v.lookup(walk(&v, "etc").unwrap(), b".."), Ok(ROOT));
    assert_eq!(walk(&v, "nope"), Err(ENOENT));
    assert_eq!(v.lookup(walk(&v, "etc/motd").unwrap(), b"x"), Err(ENOTDIR));
    // partial and out-of-range reads
    let m = walk(&v, "etc/motd").unwrap();
    assert_eq!(v.read(m, 1, 3).unwrap(), b"ell");
    assert_eq!(v.read(m, 99, 3).unwrap(), b"");
}

#[test]
fn layers_stack_with_whiteouts_and_opaque_dirs() {
    let (st, v) = setup();
    let base = *v.layers().0;
    let l1 = put_layer(
        &*st,
        vec![
            file_entry(&*st, "etc/motd", b"patched", 0o644),
            whiteout_entry("bin/sh"),
            dir_entry("opt", false),
            file_entry(&*st, "opt/x", b"x", 0o644),
        ],
        None,
    );
    let l2 = put_layer(&*st, vec![dir_entry("etc/conf.d", true), file_entry(&*st, "etc/conf.d/b", b"B", 0o644)], None);
    let v = Vfs::mount(st.clone(), &base, &[l1, l2], Quota::default(), Limits::default()).unwrap();
    assert_eq!(cat(&v, "etc/motd"), "patched");
    assert_eq!(walk(&v, "bin/sh"), Err(ENOENT), "whiteout hides the base file");
    assert!(walk(&v, "bin").is_ok());
    assert_eq!(cat(&v, "opt/x"), "x");
    assert_eq!(walk(&v, "etc/conf.d/a"), Err(ENOENT), "opaque dir hides lower contents");
    assert_eq!(cat(&v, "etc/conf.d/b"), "B");
    // order is identity
    assert_ne!(v.stack_id(), Vfs::mount(st.clone(), &base, &[l2, l1], Quota::default(), Limits::default()).map(|v| v.stack_id()).unwrap_or([0; 32]));
}

#[test]
fn layer_without_parent_is_rejected() {
    let (st, v) = setup();
    let base = *v.layers().0;
    let bad = put_layer(&*st, vec![file_entry(&*st, "nodir/file", b"x", 0o644)], None);
    let e = Vfs::mount(st.clone(), &base, &[bad], Quota::default(), Limits::default()).err().unwrap();
    assert!(e.contains("no parent"), "{e}");
}

#[test]
fn tampered_and_missing_blobs_fail_the_mount() {
    let (st, v) = setup();
    let base = *v.layers().0;
    st.put_raw(base, b"subimago-layer 1\nbuilt_on -\nsealed 0\n".to_vec());
    assert!(Vfs::mount(st.clone(), &base, &[], Quota::default(), Limits::default()).err().unwrap().contains("verification"));
    assert!(Vfs::mount(st.clone(), &crate::sha256::sha256(b"nothing"), &[], Quota::default(), Limits::default()).is_err());
}

#[test]
fn corrupt_chunk_is_an_io_error_not_wrong_data() {
    let (st, v) = setup();
    let ino = walk(&v, "etc/motd").unwrap();
    let Kind::File { chunks, .. } = &v.lower[b"etc/motd".as_slice()].kind else { panic!() };
    st.put_raw(chunks[0].0, b"HELLO".to_vec());
    assert_eq!(v.read(ino, 0, 5), Err(EIO));
}

#[test]
fn too_many_layers_rejected() {
    let (st, v) = setup();
    let base = *v.layers().0;
    let l = put_layer(&*st, vec![], None);
    assert!(Vfs::mount(st.clone(), &base, &[l; MAX_LAYERS + 1], Quota::default(), Limits::default()).is_err());
}

#[test]
fn write_copies_up_and_leaves_the_store_alone() {
    let (st, mut v) = setup();
    let m = walk(&v, "etc/motd").unwrap();
    let before = st.len();
    assert_eq!(v.write(m, 1, b"EY").unwrap(), 2);
    assert_eq!(cat(&v, "etc/motd"), "hEYlo");
    assert_eq!(v.upper_bytes(), 5);
    assert_eq!(st.len(), before, "writes stay in memory until commit");
    // extend with a hole
    v.write(m, 8, b"!").unwrap();
    assert_eq!(v.read(m, 0, 20).unwrap(), b"hEYlo\0\0\0!");
    v.setattr(m, &SetAttr { size: Some(2), ..Default::default() }).unwrap();
    assert_eq!(cat(&v, "etc/motd"), "hE");
    assert_eq!(v.upper_bytes(), 2);
}

#[test]
fn namespace_operations() {
    let (_, mut v) = setup();
    let etc = walk(&v, "etc").unwrap();
    let d = v.mkdir(etc, b"new", 0o700, 0, 0).unwrap();
    assert_eq!(v.mkdir(etc, b"new", 0o700, 0, 0), Err(EEXIST));
    let f = v.create(d, b"f", 0o644, 0, 0).unwrap();
    v.write(f, 0, b"data").unwrap();
    assert_eq!(v.remove(etc, b"new", true), Err(ENOTEMPTY));
    assert_eq!(v.remove(etc, b"new", false), Err(EISDIR));
    assert_eq!(v.remove(d, b"f", true), Err(ENOTDIR));
    v.symlink(d, b"ln", b"f", 0, 0).unwrap();
    assert_eq!(v.readlink(walk(&v, "etc/new/ln").unwrap()).unwrap(), b"f");
    v.link(d, b"hard", f).unwrap();
    assert_eq!(v.getattr(f).unwrap().nlink, 2);
    v.rename(d, b"hard", ROOT, b"moved").unwrap();
    assert_eq!(cat(&v, "moved"), "data");
    // rename over an existing file replaces it
    v.rename(ROOT, b"moved", etc, b"motd").unwrap();
    assert_eq!(cat(&v, "etc/motd"), "data");
    // a directory cannot move into itself
    assert_eq!(v.rename(ROOT, b"etc", d, b"loop"), Err(EINVAL));
    // dir moves update ".."
    v.rename(etc, b"new", ROOT, b"top").unwrap();
    assert_eq!(v.lookup(walk(&v, "top").unwrap(), b".."), Ok(ROOT));
    for bad in [&b""[..], b"a/b", b"a\0b"] {
        assert_eq!(v.create(ROOT, bad, 0o644, 0, 0), Err(EINVAL));
    }
    assert_eq!(v.create(ROOT, &[b'x'; 256], 0o644, 0, 0), Err(ENAMETOOLONG));
}

#[test]
fn unlinked_open_files_live_until_released() {
    let (_, mut v) = setup();
    let f = v.create(ROOT, b"tmp", 0o600, 0, 0).unwrap();
    v.retain(f);
    v.write(f, 0, b"abc").unwrap();
    v.remove(ROOT, b"tmp", false).unwrap();
    assert_eq!(walk(&v, "tmp"), Err(ENOENT));
    assert_eq!(v.read(f, 0, 3).unwrap(), b"abc", "still readable through the open handle");
    assert_eq!(v.upper_bytes(), 3);
    v.release(f);
    assert_eq!(v.getattr(f).err(), Some(ENOENT));
    assert_eq!(v.upper_bytes(), 0);
    let again = v.create(ROOT, b"tmp2", 0o600, 0, 0).unwrap();
    assert_eq!(again, f, "slot is reused");
}

#[test]
fn quotas_and_limits() {
    let st = Rc::new(MemStore::default());
    let mut v = Vfs::empty(st);
    v.quota = Quota { max_upper_bytes: 100, max_file: 60, max_inodes: 6 };
    let a = v.create(ROOT, b"a", 0o644, 0, 0).unwrap();
    assert_eq!(v.write(a, 0, &[0; 61]), Err(EFBIG));
    assert_eq!(v.write(a, 1 << 40, b"x"), Err(EFBIG), "sparse huge offset does not allocate");
    v.write(a, 0, &[1; 60]).unwrap();
    let b = v.create(ROOT, b"b", 0o644, 0, 0).unwrap();
    assert_eq!(v.write(b, 0, &[1; 60]), Err(ENOSPC));
    v.write(b, 0, &[1; 40]).unwrap();
    assert_eq!(v.write(b, 40, &[1; 1]), Err(ENOSPC));
    let mut made = 0;
    while v.create(ROOT, format!("f{made}").as_bytes(), 0o644, 0, 0).is_ok() {
        made += 1;
    }
    assert_eq!(made, 3, "inode quota (root + a + b + 3)");
    assert_eq!(v.create(ROOT, b"zzz", 0o644, 0, 0), Err(ENOSPC));
    // depth limit matches what a manifest would accept
    let mut v = Vfs::empty(Rc::new(MemStore::default()));
    let mut d = ROOT;
    for i in 0..64 {
        d = v.mkdir(d, format!("d{i}").as_bytes(), 0o755, 0, 0).unwrap();
    }
    assert_eq!(v.mkdir(d, b"too-deep", 0o755, 0, 0), Err(ENAMETOOLONG));
}

#[test]
fn readonly_subtrees_return_erofs() {
    let (_, mut v) = setup();
    v.mark_readonly("etc").unwrap();
    let (etc, motd) = (walk(&v, "etc").unwrap(), walk(&v, "etc/motd").unwrap());
    assert_eq!(v.write(motd, 0, b"x"), Err(EROFS));
    assert_eq!(v.create(etc, b"n", 0o644, 0, 0), Err(EROFS));
    assert_eq!(v.remove(etc, b"motd", false), Err(EROFS));
    assert_eq!(v.rename(etc, b"motd", ROOT, b"m"), Err(EROFS));
    assert_eq!(v.setattr(motd, &SetAttr { mode: Some(0o777), ..Default::default() }), Err(EROFS));
    assert_eq!(v.link(ROOT, b"hl", motd), Err(EROFS));
    // elsewhere is still writable
    v.create(ROOT, b"ok", 0o644, 0, 0).unwrap();
}

#[test]
fn setuid_is_stripped() {
    let (_, mut v) = setup();
    let f = v.create(ROOT, b"x", 0o6755, 0, 0).unwrap();
    assert_eq!(v.getattr(f).unwrap().mode & 0o7777, 0o755);
    v.setattr(f, &SetAttr { mode: Some(0o4755), ..Default::default() }).unwrap();
    assert_eq!(v.getattr(f).unwrap().mode & 0o7777, 0o755);
}

#[test]
fn readdir_pages_with_cookies() {
    let (_, mut v) = setup();
    for i in 0..5 {
        v.create(ROOT, format!("f{i}").as_bytes(), 0o644, 0, 0).unwrap();
    }
    let mut seen = Vec::new();
    let mut cookie = 0;
    loop {
        let page = v.readdir(ROOT, cookie, 3).unwrap();
        if page.is_empty() {
            break;
        }
        cookie = page.last().unwrap().cookie;
        seen.extend(page.into_iter().map(|e| String::from_utf8(e.name).unwrap()));
    }
    assert_eq!(seen, [".", "..", "bin", "etc", "f0", "f1", "f2", "f3", "f4"]);
}

#[test]
fn commit_emits_only_the_diff_and_roundtrips() {
    let (st, mut v) = setup();
    assert_eq!(v.commit().unwrap(), None, "nothing changed, nothing to commit");
    let base = *v.layers().0;
    let stack0 = v.stack_id();

    let motd = walk(&v, "etc/motd").unwrap();
    v.write(motd, 0, b"HELLO").unwrap(); // modify
    let opt = v.mkdir(ROOT, b"opt", 0o755, 0, 0).unwrap(); // create
    let n = v.create(opt, b"new", 0o644, 0, 5).unwrap();
    v.write(n, 0, &vec![7u8; 150_000]).unwrap(); // multi-chunk
    v.symlink(opt, b"ln", b"new", 0, 0).unwrap();
    let etc = walk(&v, "etc").unwrap();
    let conf = walk(&v, "etc/conf.d").unwrap();
    v.remove(conf, b"a", false).unwrap(); // delete a file
    v.remove(etc, b"conf.d", true).unwrap(); // and its dir
    let bin = walk(&v, "bin").unwrap();
    v.remove(bin, b"sh", false).unwrap();

    let l = v.commit().unwrap().expect("changes");
    assert_eq!(v.upper_bytes(), 0, "data moved to the store");
    assert_eq!(v.layers().1, &[l]);
    assert_ne!(v.stack_id(), stack0);
    assert_eq!(cat(&v, "opt/new").len(), 150_000, "still readable after commit");
    assert_eq!(v.commit().unwrap(), None);

    let m = Manifest::decode(&fetch(&*st, &l).unwrap(), &Limits::default()).unwrap();
    assert_eq!(m.built_on, Some(stack0));
    let paths: Vec<_> = m.entries.iter().map(|e| String::from_utf8_lossy(&e.path).into_owned()).collect();
    assert_eq!(paths, ["bin/sh", "etc/conf.d", "etc/motd", "opt", "opt/ln", "opt/new"], "dir whiteout covers its child; unchanged files absent");
    assert!(matches!(m.entries[0].kind, Kind::Whiteout) && matches!(m.entries[1].kind, Kind::Whiteout));

    // Restore from the hash list alone and compare.
    let r = Vfs::mount(st.clone(), &base, &[l], Quota::default(), Limits::default()).unwrap();
    assert_eq!(r.stack_id(), v.stack_id());
    assert_eq!(cat(&r, "etc/motd"), "HELLO");
    assert_eq!(cat(&r, "opt/new"), String::from_utf8(vec![7; 150_000]).unwrap());
    assert_eq!(r.getattr(walk(&r, "opt/new").unwrap()).unwrap().gid, 5);
    assert_eq!(walk(&r, "etc/conf.d"), Err(ENOENT));
    assert_eq!(walk(&r, "bin/sh"), Err(ENOENT));
    assert_eq!(cat(&r, "bin/../etc/motd"), "HELLO".to_string());
}

#[test]
fn commit_handles_type_changes() {
    let (st, mut v) = setup();
    let base = *v.layers().0;
    let etc = walk(&v, "etc").unwrap();
    // dir -> file
    let conf = walk(&v, "etc/conf.d").unwrap();
    v.remove(conf, b"a", false).unwrap();
    v.remove(etc, b"conf.d", true).unwrap();
    let f = v.create(etc, b"conf.d", 0o644, 0, 0).unwrap();
    v.write(f, 0, b"now a file").unwrap();
    // file -> dir
    v.remove(etc, b"motd", false).unwrap();
    let md = v.mkdir(etc, b"motd", 0o755, 0, 0).unwrap();
    v.create(md, b"inner", 0o644, 0, 0).unwrap();
    let l = v.commit().unwrap().unwrap();
    let r = Vfs::mount(st.clone(), &base, &[l], Quota::default(), Limits::default()).unwrap();
    assert_eq!(cat(&r, "etc/conf.d"), "now a file");
    assert!(walk(&r, "etc/motd/inner").is_ok());
}

#[test]
fn touched_metadata_commits() {
    let (st, mut v) = setup();
    let base = *v.layers().0;
    let m = walk(&v, "etc/motd").unwrap();
    v.setattr(m, &SetAttr { mode: Some(0o600), uid: Some(7), ..Default::default() }).unwrap();
    let l = v.commit().unwrap().unwrap();
    let r = Vfs::mount(st, &base, &[l], Quota::default(), Limits::default()).unwrap();
    let a = r.getattr(walk(&r, "etc/motd").unwrap()).unwrap();
    assert_eq!((a.mode & 0o7777, a.uid), (0o600, 7));
}

// ---- lazy stores ----

fn lazy_setup() -> (Rc<MemStore>, Vfs, Vec<(Digest, Vec<u8>)>) {
    // A 5-chunk file whose chunks are not in the store yet.
    let full = Rc::new(MemStore::default());
    let data: Vec<u8> = (0..5 * CHUNK_SIZE).map(|i| (i % 251) as u8).collect();
    let base = put_layer(&*full, vec![file_entry(&*full, "big", &data, 0o644), file_entry(&*full, "small", b"tiny", 0o644)], None);
    let lazy = Rc::new(MemStore::default());
    lazy.put(&full.get(&base).unwrap());
    lazy.set_lazy(true);
    let blobs = full.digests().into_iter().filter(|d| *d != base).map(|d| (d, full.get(&d).unwrap())).collect();
    let v = Vfs::mount(lazy.clone(), &base, &[], Quota::default(), Limits::default()).unwrap();
    (lazy, v, blobs)
}

#[test]
fn lazy_read_parks_then_completes_after_fetch() {
    let (st, v, blobs) = lazy_setup();
    let big = walk(&v, "big").unwrap();
    assert_eq!(v.getattr(big).unwrap().size, 5 * CHUNK_SIZE as u64, "metadata needs no chunk data");
    assert_eq!(v.read(big, 0, 10), Err(EAGAIN));
    let wanted = v.take_wanted();
    assert_eq!(wanted.len(), 4, "chunk 0 plus 3 readahead");
    assert!(v.take_wanted().is_empty(), "drained");
    for d in &wanted {
        let b = &blobs.iter().find(|(x, _)| x == d).unwrap().1;
        st.put(b);
    }
    assert_eq!(v.read(big, 0, 10).unwrap(), (0..10).map(|i| i as u8).collect::<Vec<_>>());
    // Reading across into the unfetched 5th chunk parks again, asking only for what is missing.
    assert_eq!(v.read(big, 4 * CHUNK_SIZE as u64 - 5, 10), Err(EAGAIN));
    assert_eq!(v.take_wanted().len(), 1);
}

#[test]
fn lazy_read_only_wants_the_chunks_in_range() {
    let (_, v, _) = lazy_setup();
    let big = walk(&v, "big").unwrap();
    assert_eq!(v.read(big, 2 * CHUNK_SIZE as u64, 1), Err(EAGAIN));
    let w = v.take_wanted();
    assert_eq!(w.len(), 3, "chunk 2 + readahead 3,4 (nothing before it)");
}

#[test]
fn lazy_write_parks_without_changing_anything() {
    let (st, mut v, blobs) = lazy_setup();
    let big = walk(&v, "big").unwrap();
    assert_eq!(v.write(big, 0, b"x"), Err(EAGAIN), "copy-up needs the whole file");
    assert_eq!(v.upper_bytes(), 0, "nothing was half-applied");
    assert_eq!(v.take_wanted().len(), 5);
    for (_, b) in &blobs {
        st.put(b);
    }
    assert_eq!(v.write(big, 0, b"x").unwrap(), 1);
    assert_eq!(v.read(big, 0, 3).unwrap(), [b'x', 1, 2]);
    // truncating to zero never needs the old data
    let (_, mut v, _) = lazy_setup();
    let big = walk(&v, "big").unwrap();
    v.setattr(big, &SetAttr { size: Some(0), ..Default::default() }).unwrap();
    assert!(v.take_wanted().is_empty());
}

#[test]
fn failed_chunks_become_io_errors_and_commit_needs_no_data() {
    let (_, mut v, _) = lazy_setup();
    let big = walk(&v, "big").unwrap();
    assert_eq!(v.read(big, 0, 1), Err(EAGAIN));
    for d in v.take_wanted() {
        v.fail_chunk(d);
    }
    assert_eq!(v.read(big, 0, 1), Err(EIO));
    // Untouched lazy files do not block a commit of other changes.
    v.create(ROOT, b"new", 0o644, 0, 0).unwrap();
    assert!(v.commit().unwrap().is_some());
}

#[test]
fn eager_stores_never_park() {
    let (st, v) = setup();
    let Kind::File { chunks, .. } = &v.lower[b"etc/motd".as_slice()].kind else { panic!() };
    let d = chunks[0].0;
    let _ = st;
    // Not lazy: a missing chunk is a plain I/O error.
    let st2 = Rc::new(MemStore::default());
    let base = put_layer(&*st2, vec![Entry { path: b"f".to_vec(), kind: Kind::File { size: 3, chunks: vec![(d, 3)] }, mode: 0o644, uid: 0, gid: 0, mtime: 0 }], None);
    let v2 = Vfs::mount(st2, &base, &[], Quota::default(), Limits::default()).unwrap();
    assert_eq!(v2.read(walk(&v2, "f").unwrap(), 0, 3), Err(EIO));
    assert!(v2.take_wanted().is_empty());
}

#[test]
fn changes_previews_a_commit_without_committing() {
    let (_, mut v) = setup();
    assert!(v.changes().is_empty());
    let motd = walk(&v, "etc/motd").unwrap();
    v.write(motd, 0, b"HELLO").unwrap();
    let opt = v.mkdir(ROOT, b"opt", 0o755, 0, 0).unwrap();
    v.create(opt, b"new", 0o644, 0, 0).unwrap();
    let bin = walk(&v, "bin").unwrap();
    v.remove(bin, b"sh", false).unwrap();
    // rewriting identical bytes still bumps mtime, which a commit records too
    let a = walk(&v, "etc/conf.d/a").unwrap();
    v.write(a, 0, b"A").unwrap();
    let c: Vec<_> = v.changes().into_iter().map(|(t, p, s)| (t, String::from_utf8(p).unwrap(), s)).collect();
    assert_eq!(c, [('D', "bin/sh".into(), 0), ('M', "etc/conf.d/a".into(), 1), ('M', "etc/motd".into(), 5), ('A', "opt".into(), 0), ('A', "opt/new".into(), 0)]);
    assert!(v.upper_bytes() > 0, "preview left the data in memory");
    assert_eq!(v.layers().1.len(), 0, "and committed nothing");
    assert!(v.commit().unwrap().is_some());
}

#[test]
fn a_draft_is_part_of_the_next_commit() {
    let (st, v) = setup();
    let base = *v.layers().0;
    let draft = put_layer(&*st, vec![dir_entry("opt", false), file_entry(&*st, "opt/a", b"a", 0o644), file_entry(&*st, "opt/b", b"b", 0o644), whiteout_entry("etc/motd")], None);
    let mount = || Vfs::mount_draft(st.clone(), &base, &[], &draft, Params::default(), Quota::default(), Limits::default()).unwrap();
    let mut v = mount();
    assert_eq!((cat(&v, "opt/a"), v.stack_id()), ("a".into(), stack_id(&base, &[])));
    let opt = walk(&v, "opt").unwrap();
    v.remove(opt, b"b", false).unwrap();
    v.create(opt, b"c", 0o644, 0, 0).unwrap();
    let l = v.commit().unwrap().unwrap();
    let m = Manifest::decode(&fetch(&*st, &l).unwrap(), &Limits::default()).unwrap();
    assert_eq!(m.built_on, Some(stack_id(&base, &[])));
    let paths: Vec<_> = m.entries.iter().map(|e| String::from_utf8_lossy(&e.path).into_owned()).collect();
    assert_eq!(paths, ["etc/motd", "opt", "opt/a", "opt/c"], "one layer, without what came and went");
    assert!(mount().commit().unwrap().is_some(), "the draft alone is a change");
}

#[test]
fn saving_a_draft_changes_nothing_and_going_on_from_it_gives_the_same_layer() {
    let (st, mut v) = setup();
    let base = *v.layers().0;
    assert_eq!(v.save_draft().unwrap(), None, "no changes yet");
    let etc = walk(&v, "etc").unwrap();
    let f = v.create(etc, b"one", 0o644, 0, 0).unwrap();
    v.write(f, 0, b"first").unwrap();
    let draft = v.save_draft().unwrap().unwrap();
    assert_eq!((v.layers().1.len(), v.changes().len()), (0, 1), "still uncommitted");
    let mut resumed = Vfs::mount_draft(st.clone(), &base, &[], &draft, Params::default(), Quota::default(), Limits::default()).unwrap();
    for v in [&mut v, &mut resumed] {
        let etc = walk(v, "etc").unwrap();
        let one = walk(v, "etc/one").unwrap();
        v.write(one, 5, b" and more").unwrap();
        let two = v.create(etc, b"two", 0o644, 0, 0).unwrap();
        v.write(two, 0, b"second").unwrap();
    }
    let (a, b) = (v.commit().unwrap().unwrap(), resumed.commit().unwrap().unwrap());
    assert_eq!(a, b);
    assert_ne!(a, draft);
}

// ---- templates ----

const KEY: &[u8] = b"sk-very-secret-value";

fn template_layer(st: &MemStore) -> Digest {
    let text = b"key={{subimago:API_KEY}}\n";
    let entry = Entry { path: b"etc/app.conf".to_vec(), kind: Kind::Template { size: text.len() as u64, chunks: chunk_into(st, text) }, mode: 0o600, uid: 0, gid: 0, mtime: 0 };
    st.put(&Manifest { params: vec!["API_KEY".into()], entries: vec![entry], ..Default::default() }.encode())
}

fn key(value: &[u8]) -> Params {
    let mut p = Params::default();
    p.insert("API_KEY", value.to_vec()).unwrap();
    p
}

fn templated() -> (Rc<MemStore>, Digest, Digest, Vfs) {
    let (st, v) = setup();
    let base = *v.layers().0;
    let l = template_layer(&st);
    let v = Vfs::mount_with(st.clone(), &base, &[l], key(KEY), Quota::default(), Limits::default()).unwrap();
    (st, base, l, v)
}

/// The store must never hold the key, whatever happened.
fn assert_clean(st: &MemStore) {
    for d in st.digests() {
        assert!(!key(KEY).found_in(&st.get(&d).unwrap()), "the key is in the store");
    }
}

#[test]
fn templates_are_filled_in_at_mount() {
    let (st, base, l, v) = templated();
    assert_eq!(cat(&v, "etc/app.conf"), "key=sk-very-secret-value\n");
    assert_eq!(v.getattr(walk(&v, "etc/app.conf").unwrap()).unwrap().mode & 0o7777, 0o600);
    assert!(v.changes().is_empty());
    assert_clean(&st);

    let e = Vfs::mount(st.clone(), &base, &[l], Quota::default(), Limits::default()).err().unwrap();
    assert!(e.contains("needs a value for: API_KEY"), "{e}");
    let mut extra = key(KEY);
    extra.insert("API_KYE", b"x".to_vec()).unwrap();
    assert!(Vfs::mount_with(st.clone(), &base, &[l], extra, Quota::default(), Limits::default()).err().unwrap().contains("API_KYE"));
    assert!(crate::check::check_stack(&*st, &base, &[l], &Limits::default()).ok());
}

#[test]
fn other_changes_commit_and_the_new_layer_works_with_another_key() {
    let (st, base, l, mut v) = templated();
    let etc = walk(&v, "etc").unwrap();
    let f = v.create(etc, b"other", 0o644, 0, 0).unwrap();
    v.write(f, 0, b"fine").unwrap();
    // A file that is deleted while open is not committed, so it may hold the key, and it must not reach the store.
    let t = v.create(etc, b"tmp", 0o600, 0, 0).unwrap();
    v.write(t, 0, KEY).unwrap();
    v.retain(t);
    v.remove(etc, b"tmp", false).unwrap();
    let l2 = v.commit().unwrap().unwrap();
    assert_clean(&st);
    assert_eq!(v.commit().unwrap(), None);
    let r = Vfs::mount_with(st, &base, &[l, l2], key(b"rotated"), Quota::default(), Limits::default()).unwrap();
    assert_eq!((cat(&r, "etc/app.conf"), cat(&r, "etc/other")), ("key=rotated\n".into(), "fine".into()));
}

#[test]
fn a_commit_that_would_store_a_value_is_refused() {
    type Change = fn(&mut Vfs, u64, u64);
    let cases: [(&str, &str, Change); 9] = [
        ("overwrite", "etc/app.conf", |v, _, f| { v.write(f, 0, b"KEY").unwrap(); }),
        ("truncate and rewrite", "etc/app.conf", |v, _, f| {
            v.setattr(f, &SetAttr { size: Some(0), ..Default::default() }).unwrap();
            v.write(f, 0, b"new").unwrap();
        }),
        ("chmod", "etc/app.conf", |v, _, f| v.setattr(f, &SetAttr { mode: Some(0o644), ..Default::default() }).unwrap()),
        ("rename", "etc/moved", |v, etc, _| v.rename(etc, b"app.conf", etc, b"moved").unwrap()),
        ("hard link", "etc/linked", |v, etc, f| v.link(etc, b"linked", f).unwrap()),
        ("replace", "etc/app.conf", |v, etc, _| {
            let n = v.create(etc, b"new", 0o600, 0, 0).unwrap();
            v.write(n, 0, b"token=refreshed").unwrap();
            v.rename(etc, b"new", etc, b"app.conf").unwrap();
        }),
        ("copy", "etc/copy", |v, etc, _| {
            let n = v.create(etc, b"copy", 0o600, 0, 0).unwrap();
            v.write(n, 0, &[b"x: ", KEY, b"!"].concat()).unwrap();
        }),
        ("symlink", "etc/s", |v, etc, _| { v.symlink(etc, b"s", KEY, 0, 0).unwrap(); }),
        ("name", "etc/sk-very-secret-value", |v, etc, _| { v.create(etc, KEY, 0o600, 0, 0).unwrap(); }),
    ];
    for (what, path, change) in cases {
        let (st, _, _, mut v) = templated();
        let (etc, f) = (walk(&v, "etc").unwrap(), walk(&v, "etc/app.conf").unwrap());
        let before = st.len();
        change(&mut v, etc, f);
        assert_eq!(v.commit(), Err(EPERM), "{what}");
        assert_eq!(v.commit_blockers(), [path.as_bytes()], "{what}");
        assert_eq!(st.len(), before, "{what}: nothing may be written");
        assert!(!key(KEY).found_in(v.commit_error(EPERM).as_bytes()), "{what}: the message shows the key");
    }
}

#[test]
fn deleting_a_template_commits() {
    let (st, base, l, mut v) = templated();
    let etc = walk(&v, "etc").unwrap();
    v.remove(etc, b"app.conf", false).unwrap();
    let l2 = v.commit().unwrap().unwrap();
    assert_clean(&st);
    let r = Vfs::mount_with(st, &base, &[l, l2], key(KEY), Quota::default(), Limits::default()).unwrap();
    assert_eq!(walk(&r, "etc/app.conf"), Err(ENOENT));
}

fn template(path: &str, text: &str) -> TemplateFile {
    TemplateFile { path: path.into(), mode: 0o600, text: text.into() }
}

#[test]
fn a_commit_can_add_templates() {
    let (st, mut v) = setup();
    let base = *v.layers().0;
    let root = walk(&v, "").unwrap();
    // A directory of the base with something in it, deleted by the guest; and a file the template replaces.
    let old = v.mkdir(root, b"old", 0o755, 0, 0).unwrap();
    v.create(old, b"hidden", 0o644, 0, 0).unwrap();
    let l1 = v.commit().unwrap().unwrap();
    let old = walk(&v, "old").unwrap();
    v.remove(old, b"hidden", false).unwrap();
    v.remove(root, b"old", true).unwrap();
    let f = v.create(root, b"conf", 0o644, 0, 0).unwrap();
    v.write(f, 0, b"default").unwrap();

    let list = [template("conf", "k={{subimago:API_KEY}}"), template("old/sub/a", "a={{subimago:API_KEY}}"), template("old/sub/b", "b={{subimago:API_KEY}}")];
    assert_eq!(v.check_templates(&list).unwrap(), ["API_KEY"]);
    let l2 = v.commit_with(&list).unwrap().unwrap();
    assert_eq!(cat(&v, "conf"), "default", "the running guest does not see them");
    let r = Vfs::mount_with(st.clone(), &base, &[l1, l2], key(KEY), Quota::default(), Limits::default()).unwrap();
    let k = std::str::from_utf8(KEY).unwrap();
    assert_eq!([cat(&r, "conf"), cat(&r, "old/sub/a"), cat(&r, "old/sub/b")], [format!("k={k}"), format!("a={k}"), format!("b={k}")]);
    assert_eq!(walk(&r, "old/hidden"), Err(ENOENT), "what was deleted stays deleted");
    assert_eq!(r.getattr(walk(&r, "conf").unwrap()).unwrap().mode & 0o7777, 0o600);
    assert!(crate::check::check_stack(&*st, &base, &[l1, l2], &Limits::default()).ok());
    assert_clean(&st);
}

#[test]
fn a_template_alone_is_a_change() {
    let (st, mut v) = setup();
    let base = *v.layers().0;
    let l = v.commit_with(&[template("new/conf", "{{subimago:API_KEY}}")]).unwrap().unwrap();
    let r = Vfs::mount_with(st, &base, &[l], key(b"x"), Quota::default(), Limits::default()).unwrap();
    assert_eq!(cat(&r, "new/conf"), "x");
}

#[test]
fn templates_that_cannot_be_added_are_refused() {
    let ok = "{{subimago:B}}";
    let (st, _, _, mut v) = templated();
    let before = st.len();
    for (what, list) in [
        ("no placeholder", vec![template("a", "plain")]),
        ("bad placeholder", vec![template("a", "{{subimago:a b}}")]),
        ("too large", vec![template("a", &format!("{ok}{}", " ".repeat(1 << 20)))]),
        ("holds a value", vec![template("a", &format!("{ok} {}", std::str::from_utf8(KEY).unwrap()))]),
        ("is a directory", vec![template("etc", ok)]),
        ("under a file", vec![template("etc/app.conf/x", ok)]),
        ("twice", vec![template("a", ok), template("a", ok)]),
        ("under another", vec![template("a", ok), template("a/b", ok)]),
        ("bad path", vec![template("etc//x", ok)]),
        ("no path", vec![template("", ok)]),
    ] {
        let e = v.commit_with(&list).expect_err(what);
        assert!(!key(KEY).found_in(e.as_bytes()), "{what}: the message shows the key");
    }
    assert_eq!(st.len(), before, "nothing may be written");
}
