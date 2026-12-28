use crate::{check, say};
use alloc::ffi::CString;
use alloc::vec;
use alloc::vec::Vec;
use core::ffi::CStr;
use core::mem::MaybeUninit;
use core::ptr::null;
use midland_uapi::consts::*;
use midland_uapi::{owned, raw};
use midlanx_core::c_abi::*;
use midlanx_core::errno;
use midlanx_core::users::{Key, group_in, user, user_in};

const PASSWD: &[u8] = b"root:x:0:0:Super User:/root:/bin/sh\n\
    short:x:5\n\
    toomany:x:6:6:a:b:c:d\n\
    negative:x:-7:7::/:\n\
    huge:x:4294967296:8::/:\n\
    huger:x:42949672960:8::/:\n\
    max:x:4294967295:9::/:\n\
    ana::1000:100::/home/ana:\n\
    again:x:1000:100::/:/bin/no";
const GROUP: &[u8] = b"root:x:0:\nwheel:x:10:ana,bob,,carl\nbad:x:ten:ana\nlast:x:11:zoe";

pub fn all() {
    say!("== users");
    let mut b = [0xffu8; 256];
    let ok = {
        let u = user_in(PASSWD, Key::Id(1000), &mut b).unwrap().unwrap();
        (u.name, u.password, u.uid, u.gid, u.gecos, u.home, u.shell) == (c"ana", c"", 1000, 100, c"", c"/home/ana", c"")
    };
    check(ok, "a user by number: the first one, with its empty fields");
    let ok = user_in(PASSWD, Key::Name(b"root"), &mut b)
        .unwrap()
        .is_some_and(|u| u.uid == 0 && u.gecos == c"Super User" && u.shell == c"/bin/sh")
        && user_in(PASSWD, Key::Name(b"again"), &mut b)
            .unwrap()
            .is_some_and(|u| u.shell == c"/bin/no");
    check(ok, "a user by name, also in a last line without a line feed");
    let none = |k, b: &mut [u8]| user_in(PASSWD, k, b).unwrap().is_none();
    check(
        [&b"short"[..], b"toomany", b"negative", b"huge", b"huger", b"roo", b""]
            .iter()
            .all(|n| none(Key::Name(n), &mut b))
            && none(Key::Id(8), &mut b)
            && !none(Key::Id(u32::MAX), &mut b),
        "malformed lines are skipped, and so are the names that do not exist",
    );
    let need = b"root:x:0:0:Super User:/root:/bin/sh\0".len();
    check(
        (0..need).all(|n| user_in(PASSWD, Key::Id(0), &mut b[..n]).err() == Some(errno(ERANGE)))
            && user_in(PASSWD, Key::Id(0), &mut b[..need]).is_ok(),
        "ERANGE with every buffer that is too small, and not with the exact one",
    );

    let members = |k, b: &mut [u8]| {
        group_in(GROUP, k, b).unwrap().map(|g| {
            let mut m = g.members();
            ([m.next(), m.next(), m.next(), m.next()], g.gid)
        } == ([Some(c"ana"), Some(c"bob"), Some(c"carl"), None], 10))
    };
    let need = b"wheel:x:10:ana,bob,,carl\0".len();
    let last = group_in(GROUP, Key::Id(11), &mut b)
        .unwrap()
        .unwrap()
        .members()
        .eq([c"zoe"]);
    let empty = group_in(GROUP, Key::Name(b"root"), &mut b)
        .unwrap()
        .unwrap()
        .members()
        .count()
        == 0;
    check(
        members(Key::Name(b"wheel"), &mut b) == Some(true) && last && empty,
        "a group and its members, without the empty one",
    );
    check(
        (0..need).all(|n| group_in(GROUP, Key::Id(10), &mut b[..n]).err() == Some(errno(ERANGE)))
            && members(Key::Id(10), &mut b[..need]) == Some(true),
        "a group: ERANGE until it fits",
    );
    let real = user(Key::Name(b"root"), &mut b)
        .unwrap()
        .is_some_and(|u| u.uid == 0 && u.home == c"/root");
    check(real, "root, from the /etc/passwd of this machine");
    from_c();
}

/// Every group of this machine from C, with the array of members at any alignment and with buffers that grow.
fn from_c() {
    let mut text = Vec::new();
    let fd = owned::openat(AT_FDCWD, c"/etc/group", (O_RDONLY | O_CLOEXEC) as i32, 0).unwrap();
    loop {
        let mut b = [0u8; 4096];
        let n = unsafe { raw::read(fd.as_raw() as u32, b.as_mut_ptr(), b.len() as u64) };
        assert!(n >= 0, "/etc/group: {n}");
        if n == 0 {
            break;
        }
        text.extend_from_slice(&b[..n as usize]);
    }
    let (mut groups, mut members, mut bad) = (0, 0, 0);
    let mut buf = vec![0u8; 4096];
    for line in text.split(|&c| c == b'\n').filter(|l| !l.is_empty()) {
        let mut f = line.split(|&c| c == b':');
        let (name, _, _, list) = (f.next().unwrap(), f.next(), f.next(), f.next().unwrap());
        let c_name = CString::new(name).unwrap();
        groups += 1;
        for shift in 0..8 {
            let mut len = 0;
            let g = loop {
                if buf.len() <= shift + len {
                    buf.resize(2 * buf.len(), 0);
                }
                let (mut g, mut found) = (MaybeUninit::<RawGroup>::uninit(), false);
                let r = unsafe {
                    let p = buf.as_mut_ptr().add(shift);
                    p.add(len).write(0xa5);
                    let r = midlanx_group(c_name.as_ptr(), 0, g.as_mut_ptr(), p.cast(), len, &mut found);
                    bad += (*p.add(len) != 0xa5) as usize; // wrote past the end
                    r
                };
                match r {
                    0 if found => break unsafe { g.assume_init() },
                    34 => len += 1, // ERANGE
                    _ => panic!("midlanx_group: {r}, found {found}"),
                }
            };
            let mut p = g.members;
            for m in list.split(|&c| c == b',').filter(|m| !m.is_empty()) {
                unsafe {
                    bad += ((*p).is_null() || CStr::from_ptr(*p).to_bytes() != m) as usize;
                    p = p.add(1);
                }
                members += 1;
            }
            bad += unsafe { !(*p).is_null() || CStr::from_ptr(g.name).to_bytes() != name } as usize;
        }
    }
    say!("      {groups} groups, {members} members");
    check(
        groups > 0 && bad == 0,
        "midlanx_group: the groups of this machine, with the exact buffer",
    );
    let (mut u, mut found) = (MaybeUninit::<RawUser>::uninit(), true);
    let r = unsafe {
        let p = buf.as_mut_ptr().cast();
        let root = midlanx_user(null(), 0, u.as_mut_ptr(), p, buf.len(), &mut found);
        let ok = root == 0 && found && CStr::from_ptr(u.assume_init_ref().name) == c"root";
        let none = midlanx_user(c"no such user".as_ptr(), 0, u.as_mut_ptr(), p, buf.len(), &mut found);
        ok && none == 0 && !found
    };
    check(
        r,
        "midlanx_user: root by number, and one that does not exist is not an error",
    );
}
