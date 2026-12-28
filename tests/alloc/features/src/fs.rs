use crate::{check, join, say, write_all};
use alloc::collections::BTreeMap;
use alloc::ffi::CString;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::ffi::{CStr, c_char, c_void};
use core::ptr::{null, null_mut};
use midland_uapi::arch;
use midland_uapi::consts::*;
use midland_uapi::owned;
use midlanx_core::c_abi::*;
use midlanx_core::errno;
use midlanx_core::fs::walk::{Kind, Options, Walk};
use midlanx_core::fs::{At, Timespec, set_times, stat, temp_name, xattr};

// Calls that only the tests need, so midland-uapi does not have them.
const MKDIRAT: usize = 258;
const UNLINKAT: usize = 263;
const SYMLINKAT: usize = 266;
const AT_REMOVEDIR: usize = 0x200;

fn call(n: usize, a: usize, b: usize, c: usize) {
    let r = unsafe { arch::syscall3(n, a, b, c) };
    assert_eq!(r as isize, 0, "syscall {n}");
}
fn mkdir(p: &CStr) {
    call(MKDIRAT, AT_FDCWD as usize, p.as_ptr() as usize, 0o755);
}
fn unlink(p: &CStr, dir: bool) {
    call(
        UNLINKAT,
        AT_FDCWD as usize,
        p.as_ptr() as usize,
        if dir { AT_REMOVEDIR } else { 0 },
    );
}
fn symlink(to: &CStr, p: &CStr) {
    call(SYMLINKAT, to.as_ptr() as usize, AT_FDCWD as usize, p.as_ptr() as usize);
}
fn create(p: &CStr) -> midlanx_core::OwnedFd {
    owned::openat(AT_FDCWD, p, (O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC) as i32, 0o644).unwrap()
}
fn path(path: &CStr, follow: bool) -> At<'_> {
    At::Path { path, follow }
}

pub fn print(dir: &CStr) -> i32 {
    let mut w = Walk::new(dir, Options::default()).unwrap();
    while let Some(e) = w.advance().unwrap() {
        if !matches!(e.kind, Kind::DirEnd | Kind::DirPartial) {
            write_all(e.path.to_bytes());
            write_all(b"\n");
        }
    }
    0
}

fn count(dir: &CStr, options: Options, mut each: impl FnMut(&str, Kind)) -> BTreeMap<i32, usize> {
    let mut n = BTreeMap::new();
    let mut w = Walk::new(dir, options).unwrap();
    while let Some(e) = w.advance().unwrap() {
        *n.entry(e.kind as i32).or_insert(0) += 1;
        each(e.path.to_str().unwrap(), e.kind);
    }
    assert!(w.advance().unwrap().is_none(), "the end is not the end");
    n
}
fn is(n: &BTreeMap<i32, usize>, expected: &[(Kind, usize)]) -> bool {
    n.len() == expected.len() && expected.iter().all(|(k, v)| n.get(&(*k as i32)) == Some(v))
}

/// Deletes the tree while walking it, like `rm -r`.
fn remove(dir: &CStr) -> usize {
    let mut w = Walk::new(
        dir,
        Options {
            no_stat: true,
            ..Options::default()
        },
    )
    .unwrap();
    let mut n = 0;
    while let Some(e) = w.advance().unwrap() {
        match e.kind {
            Kind::Dir => continue,
            Kind::DirEnd => unlink(e.path, true),
            _ => unlink(e.path, false),
        }
        n += 1;
    }
    n
}

pub fn all(base: &CStr) {
    say!("== fs");
    let mut name = join(base, "features-XXXXXX").into_bytes_with_nul();
    temp_name(&mut name).unwrap();
    let dir = CString::from_vec_with_nul(name).unwrap();
    mkdir(&dir);
    metadata(&dir);
    attributes(&dir);
    trees(&dir);
    remove(&dir);
    check(
        stat(path(&dir, false)).err() == Some(errno(ENOENT)),
        "the whole test directory was deleted with walk",
    );
}

fn metadata(dir: &CStr) {
    let (f, l) = (join(dir, "file"), join(dir, "link"));
    let fd = create(&f);
    symlink(c"file", &l);
    let kind = |at| stat(at).unwrap().stx_mode as u32 & S_IFMT;
    check(
        kind(path(&l, true)) == S_IFREG && kind(path(&l, false)) == S_IFLNK && kind(At::Fd(fd.borrow())) == S_IFREG,
        "stat: by fd, by path, and a link followed or not",
    );

    let t = |s, n| Timespec { tv_sec: s, tv_nsec: n };
    let times = |at| {
        let s = stat(at).unwrap();
        (s.stx_atime.tv_sec, s.stx_mtime.tv_sec, s.stx_mtime.tv_nsec)
    };
    set_times(At::Fd(fd.borrow()), Some(&[t(1000, 0), t(2000, 5000)])).unwrap();
    let by_fd = times(path(&f, true));
    set_times(path(&l, false), Some(&[t(3000, 0), t(4000, 0)])).unwrap();
    let (file, link) = (times(path(&f, true)), times(path(&l, false)));
    set_times(path(&l, true), None).unwrap();
    check(
        by_fd == (1000, 2000, 5000)
            && file == by_fd
            && link == (3000, 4000, 0)
            && times(path(&f, true)).1 > 1_700_000_000,
        "set_times: by fd, on the link itself, and now through the link",
    );
    let two = [t(7, 0), t(8, 0)];
    let r = unsafe { midlanx_set_times(fd.as_raw(), null(), true, &two) };
    check(
        r == 0 && times(path(&f, true)).1 == 8,
        "midlanx_set_times with a null path uses the fd",
    );

    let mut seen = alloc::collections::BTreeSet::new();
    for _ in 0..1000 {
        let mut n = join(dir, "t-XXXXXX").into_bytes_with_nul();
        temp_name(&mut n).unwrap();
        seen.insert(n);
    }
    let mut bad = *b"short-XXXXX\0";
    let mut nowhere = *b"/nowhere/XXXXXX\0";
    let gone = temp_name(&mut nowhere);
    check(
        seen.len() == 1000 && temp_name(&mut bad) == Err(errno(EINVAL)),
        "temp_name: 1000 different names, and EINVAL without the six X",
    );
    // ENOENT is also "nobody has that name", so a missing directory shows up when creating the file, as in C.
    check(gone.is_ok(), "temp_name does not look at the directory");
}

fn attributes(dir: &CStr) {
    let (f, l) = (join(dir, "file"), join(dir, "link"));
    let fd = owned::openat(AT_FDCWD, &f, (O_RDONLY | O_CLOEXEC) as i32, 0).unwrap();
    xattr::set(path(&l, true), c"user.one", b"first", 0).unwrap();
    xattr::set(At::Fd(fd.borrow()), c"user.two", b"", XATTR_CREATE).unwrap();
    let mut b = [0u8; 64];
    let n = xattr::get(At::Fd(fd.borrow()), c"user.one", &mut b).unwrap();
    let first = b[..n] == *b"first";
    check(
        first
            && xattr::get(path(&f, true), c"user.one", &mut []) == Ok(5)
            && xattr::get(path(&f, true), c"user.two", &mut b) == Ok(0),
        "xattr: written by path and read by fd, and the size alone",
    );
    let n = xattr::list(path(&f, false), &mut b).unwrap();
    let names: Vec<_> = b[..n].split(|&c| c == 0).filter(|s| s.starts_with(b"user.")).collect();
    check(
        names.len() == 2 && names.contains(&&b"user.one"[..]) && xattr::list(At::Fd(fd.borrow()), &mut []) == Ok(n),
        "xattr: the list has both names",
    );
    check(
        xattr::get(path(&f, true), c"user.none", &mut b) == Err(errno(ENODATA))
            && xattr::get(path(&f, true), c"user.one", &mut b[..2]) == Err(errno(ERANGE))
            && xattr::set(path(&f, true), c"user.one", b"x", XATTR_CREATE) == Err(errno(EEXIST))
            && xattr::set(path(&l, false), c"user.one", b"x", 0) == Err(errno(EPERM)),
        "xattr: ENODATA, ERANGE, EEXIST, and EPERM on the link itself",
    );
    let r = unsafe {
        let v = c"abc".as_ptr() as *const c_void;
        let s = midlanx_xattr_set(fd.as_raw(), null(), true, c"user.c".as_ptr(), v, 3, 0);
        let g = midlanx_xattr_get(-1, f.as_ptr(), true, c"user.c".as_ptr(), b.as_mut_ptr().cast(), 64);
        let e = midlanx_xattr_get(-1, f.as_ptr(), true, c"user.none".as_ptr(), null_mut(), 0);
        let l = midlanx_xattr_list(fd.as_raw(), null(), true, null_mut(), 0);
        s == 0 && g == 3 && b[..3] == *b"abc" && e == -(ENODATA as isize) && l == n as isize + 7
    };
    check(
        r,
        "midlanx_xattr_*: the same from C, with null buffers and negative errors",
    );
}

fn trees(dir: &CStr) {
    // t/{a, sub/{b, empty/}, up -> .., to_sub -> sub, broken -> nothing}
    let t = join(dir, "t");
    let sub = join(&t, "sub");
    mkdir(&t);
    mkdir(&sub);
    mkdir(&join(&sub, "empty"));
    create(&join(&t, "a"));
    create(&join(&sub, "b"));
    symlink(c"..", &join(&sub, "up"));
    symlink(c"sub", &join(&t, "to_sub"));
    symlink(c"nothing", &join(&t, "broken"));

    use Kind::*;
    let mut order: Vec<String> = Vec::new();
    let n = count(&t, Options::default(), |p, k| order.push(format!("{k:?} {p}")));
    check(
        is(&n, &[(Dir, 3), (DirEnd, 3), (File, 2), (Symlink, 3)]),
        "walk: every entry once, and the directories before and after",
    );
    let at = |k: &str, p: &CStr| order.iter().position(|o| *o == format!("{k} {}", p.to_str().unwrap()));
    let b = at("File", &join(&sub, "b"));
    check(
        at("Dir", &sub) < b && b < at("DirEnd", &sub) && at("DirEnd", &t) == Some(order.len() - 1),
        "walk: a directory comes before its contents and after them",
    );
    let n = count(
        &t,
        Options {
            no_stat: true,
            ..Default::default()
        },
        |_, _| {},
    );
    check(
        is(&n, &[(Dir, 3), (DirEnd, 3), (NoStat, 2), (Symlink, 3)]),
        "walk, no_stat: the files come without statx",
    );
    let n = count(
        &t,
        Options {
            follow: true,
            ..Default::default()
        },
        |_, _| {},
    );
    check(
        is(
            &n,
            &[(Dir, 5), (DirEnd, 5), (File, 3), (DirCycle, 2), (SymlinkBroken, 1)],
        ),
        "walk, follow: enters through the links, stops at cycles, and sees the broken one",
    );
    let itself = join(dir, "itself");
    symlink(c"itself", &itself);
    let mut w = Walk::new(
        &itself,
        Options {
            follow: true,
            ..Default::default()
        },
    )
    .unwrap();
    let e = w.advance().unwrap().unwrap();
    check(
        e.kind == StatFailed && e.error == Some(errno(ELOOP)),
        "walk, follow: a link to itself is not a broken one, and says why",
    );
    let to_sub = join(&t, "to_sub");
    let n = count(
        &to_sub,
        Options {
            follow_root: true,
            ..Default::default()
        },
        |_, _| {},
    );
    let m = count(&to_sub, Options::default(), |_, _| {});
    check(
        is(&n, &[(Dir, 2), (DirEnd, 2), (File, 1), (Symlink, 1)]) && is(&m, &[(Symlink, 1)]),
        "walk, follow_root: only the starting link is followed",
    );

    let mut w = Walk::new(&t, Options::default()).unwrap();
    let mut seen = Vec::new();
    while let Some(e) = w.advance().unwrap() {
        let (name, kind) = (e.name.to_bytes().to_vec(), e.kind);
        if name == b"sub" && kind == Dir {
            w.skip();
        }
        seen.push((name, kind));
    }
    let subs: Vec<_> = seen.iter().filter(|s| s.0 == b"sub").map(|s| s.1).collect();
    check(
        subs == [Dir, DirEnd] && !seen.iter().any(|s| s.0 == b"b"),
        "walk, skip: the directory is not entered, and its end comes",
    );

    let gone = join(dir, "gone");
    mkdir(&gone);
    let mut w = Walk::new(&gone, Options::default()).unwrap();
    let first = w.advance().unwrap().unwrap().kind;
    unlink(&gone, true);
    let e = w.advance().unwrap().unwrap();
    let second = (e.kind, e.error);
    check(
        first == Dir && second == (DirUnreadable, Some(errno(ENOENT))) && w.advance().unwrap().is_none(),
        "walk: a directory that cannot be read says why",
    );
    mkdir(&gone);
    let mut w = Walk::new(&gone, Options::default()).unwrap();
    w.advance().unwrap();
    unlink(&gone, true);
    symlink(c"t", &gone);
    let kind = w.advance().unwrap().unwrap().kind;
    check(
        kind == DirUnreadable,
        "walk: a directory swapped for a link after its statx is not entered",
    );
    unlink(&gone, false);
    let mut w = Walk::new(&gone, Options::default()).unwrap();
    let e = w.advance().unwrap().unwrap();
    check(
        e.kind == StatFailed && e.error == Some(errno(ENOENT)) && w.advance().unwrap().is_none(),
        "walk: a start that does not exist is an entry with its error",
    );

    let names: Vec<_> = [c"/", c"a/b/", c"a/b", c"b", c"//", c"b c "]
        .iter()
        .map(|p| {
            let mut w = Walk::new(p, Options::default()).unwrap();
            w.advance().unwrap().unwrap().name.to_bytes().to_vec()
        })
        .collect();
    check(
        names == [&b"/"[..], b"b/", b"b", b"b", b"//", b"b c "],
        "walk: the name of the start is its last component",
    );

    let other = |same_fs| {
        let mut n = 0;
        count(
            c"/dev",
            Options {
                same_fs,
                ..Default::default()
            },
            |p, _| n += p.starts_with("/dev/pts/") as usize,
        );
        n
    };
    check(
        other(true) == 0 && other(false) > 0,
        "walk, same_fs: /dev/pts is not entered (and it is without it)",
    );

    // Deep: the depth must not cost descriptors. Many: more than one getdents64.
    let mut p = join(dir, "deep");
    mkdir(&p);
    for _ in 0..500 {
        p = join(&p, "d");
        mkdir(&p);
    }
    let probe = || {
        owned::openat(AT_FDCWD, c"/", (O_RDONLY | O_CLOEXEC) as i32, 0)
            .unwrap()
            .as_raw()
    };
    let before = probe();
    let mut most = 0;
    let deep = join(dir, "deep");
    let n = count(&deep, Options::default(), |_, _| most = most.max(probe()));
    check(
        is(&n, &[(Dir, 501), (DirEnd, 501)]) && most == before,
        "walk: 500 levels deep without keeping a descriptor open",
    );
    let many = join(dir, "many");
    mkdir(&many);
    for i in 0..5000 {
        create(&join(&many, &format!("a-rather-long-file-name-{i}")));
    }
    check(
        remove(&many) == 5001 && stat(path(&many, false)).is_err(),
        "walk: 5000 files deleted while visiting them",
    );
    from_c(&t);
}

fn from_c(t: &CStr) {
    let options = RawWalkOptions {
        follow: false,
        follow_root: false,
        same_fs: false,
        no_stat: false,
    };
    let (mut n, mut with_stat) = (0, 0);
    let end = unsafe {
        let mut w = null_mut();
        assert_eq!(midlanx_walk_open(&mut w, t.as_ptr(), &options), 0);
        let mut e = core::mem::MaybeUninit::<RawEntry>::uninit();
        let end = loop {
            match midlanx_walk_next(w, e.as_mut_ptr()) {
                1 => {
                    let e = e.assume_init_ref();
                    let (p, name) = (CStr::from_ptr(e.path).to_bytes(), CStr::from_ptr(e.name).to_bytes());
                    assert!(p.ends_with(name) && e.error == 0);
                    n += 1;
                    with_stat += (!e.stat.is_null() && (*e.stat).stx_ino == e.ino) as usize;
                }
                r => break r,
            }
        };
        midlanx_walk_close(w);
        end
    };
    let mut name = *b"/tmp/x-XXXXXX\0";
    let r = unsafe { midlanx_temp_name(name.as_mut_ptr() as *mut c_char) };
    check(
        end == 0 && n == 11 && with_stat == 11 && r == 0 && !name.ends_with(b"XXXXXX\0"),
        "midlanx_walk_* and midlanx_temp_name: the same from C",
    );
}
