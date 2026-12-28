//! The users and groups of `/etc/passwd` and `/etc/group` (feature `users`): the kernel only knows their numbers.
//!
//! `name:password:uid:gid:gecos:home:shell` and `name:password:gid:member,member,…`. Malformed lines are skipped.

use crate::heap::vec::Vec;
use crate::{Result, check, errno};
use core::ffi::CStr;
use midland_uapi::consts::{AT_FDCWD, EINTR, ENOENT, ENOMEM, ERANGE, O_CLOEXEC, O_RDONLY};
use midland_uapi::{owned, raw};

#[derive(Clone, Copy)]
pub enum Key<'a> {
    Id(u32),
    Name(&'a [u8]),
}

pub struct User<'a> {
    pub name: &'a CStr,
    pub password: &'a CStr,
    pub uid: u32,
    pub gid: u32,
    pub gecos: &'a CStr,
    pub home: &'a CStr,
    pub shell: &'a CStr,
}

pub struct Group<'a> {
    pub name: &'a CStr,
    pub password: &'a CStr,
    pub gid: u32,
    members: &'a [u8],
}

impl<'a> Group<'a> {
    /// Where the texts end in the buffer.
    #[cfg(feature = "c-abi")]
    pub(crate) fn end(&self) -> *const u8 {
        self.members.as_ptr_range().end
    }

    pub fn members(&self) -> impl Iterator<Item = &'a CStr> + use<'a> {
        self.members
            .split_inclusive(|&c| c == 0)
            .filter_map(|m| CStr::from_bytes_with_nul(m).ok())
            .filter(|m| !m.is_empty())
    }
}

/// The texts are copied to `buf`: `ERANGE` if they do not fit. `None` if there is no such user, or no file.
pub fn user<'a>(key: Key<'_>, buf: &'a mut [u8]) -> Result<Option<User<'a>>> {
    match read(c"/etc/passwd")? {
        Some(text) => user_in(&text, key, buf),
        None => Ok(None),
    }
}

/// See [`user`].
pub fn group<'a>(key: Key<'_>, buf: &'a mut [u8]) -> Result<Option<Group<'a>>> {
    match read(c"/etc/group")? {
        Some(text) => group_in(&text, key, buf),
        None => Ok(None),
    }
}

/// [`user`] over the text of a `passwd` file.
pub fn user_in<'a>(text: &[u8], key: Key<'_>, buf: &'a mut [u8]) -> Result<Option<User<'a>>> {
    let Some((line, [uid, gid])) = find(text, key, |f: [&[u8]; 7]| Some((f[0], [id(f[2])?, id(f[3])?]))) else {
        return Ok(None);
    };
    let [name, password, _, _, gecos, home, shell] = copy(line, buf)?;
    Ok(Some(User {
        name,
        password,
        uid,
        gid,
        gecos,
        home,
        shell,
    }))
}

/// [`group`] over the text of a `group` file.
pub fn group_in<'a>(text: &[u8], key: Key<'_>, buf: &'a mut [u8]) -> Result<Option<Group<'a>>> {
    let Some((line, [gid])) = find(text, key, |f: [&[u8]; 4]| Some((f[0], [id(f[2])?]))) else {
        return Ok(None);
    };
    let members = line.len() - line.iter().rev().position(|&c| c == b':').unwrap_or(0);
    let (texts, list) = buf.split_at_mut_checked(members).ok_or(errno(ERANGE))?;
    let list = list.get_mut(..line.len() - members + 1).ok_or(errno(ERANGE))?;
    for (to, &from) in list.iter_mut().zip(&line[members..]) {
        *to = if from == b',' { 0 } else { from };
    }
    list[line.len() - members] = 0;
    let [name, password, _] = copy(&line[..members - 1], texts)?;
    Ok(Some(Group {
        name,
        password,
        gid,
        members: list,
    }))
}

/// The first line of `N` fields that `parse` accepts (its name and its ids, the own one first) and that matches `key`.
fn find<'t, const N: usize, const I: usize>(
    text: &'t [u8],
    key: Key<'_>,
    parse: impl Fn([&'t [u8]; N]) -> Option<(&'t [u8], [u32; I])>,
) -> Option<(&'t [u8], [u32; I])> {
    text.split(|&c| c == b'\n')
        .filter(|l| !l.contains(&0))
        .find_map(|line| {
            let (name, ids) = parse(fields(line)?)?;
            let hit = match key {
                Key::Id(n) => ids[0] == n,
                Key::Name(n) => name == n,
            };
            hit.then_some((line, ids))
        })
}

/// Exactly `N` fields.
fn fields<const N: usize>(line: &[u8]) -> Option<[&[u8]; N]> {
    let mut out = [&line[..0]; N];
    let mut n = 0;
    for f in line.split(|&c| c == b':') {
        *out.get_mut(n)? = f;
        n += 1;
    }
    (n == N).then_some(out)
}

fn id(s: &[u8]) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    s.iter().try_fold(0u32, |n, c| {
        let d = c.is_ascii_digit().then(|| (c - b'0') as u32)?;
        n.checked_mul(10)?.checked_add(d)
    })
}

/// Copies a line of `N` fields to `buf`, each one ending in NUL.
fn copy<'a, const N: usize>(line: &[u8], buf: &'a mut [u8]) -> Result<[&'a CStr; N]> {
    let buf = buf.get_mut(..line.len() + 1).ok_or(errno(ERANGE))?;
    for (to, &from) in buf.iter_mut().zip(line) {
        *to = if from == b':' { 0 } else { from };
    }
    buf[line.len()] = 0;
    let mut out = [c""; N];
    for (to, f) in out.iter_mut().zip(buf.split_inclusive(|&c| c == 0)) {
        *to = CStr::from_bytes_with_nul(f).unwrap_or(c"");
    }
    Ok(out)
}

fn read(path: &CStr) -> Result<Option<Vec<u8>>> {
    let fd = match owned::openat(AT_FDCWD, path, (O_RDONLY | O_CLOEXEC) as i32, 0) {
        Ok(fd) => fd,
        Err(e) if e == errno(ENOENT) => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut text = Vec::new();
    loop {
        text.try_reserve(4096).map_err(|_| errno(ENOMEM))?;
        let spare: &mut [core::mem::MaybeUninit<u8>] = text.spare_capacity_mut();
        match check(unsafe { raw::read(fd.as_raw() as u32, spare.as_mut_ptr().cast(), spare.len() as u64) }) {
            Ok(0) => return Ok(Some(text)),
            // SAFETY: the kernel wrote those `n` bytes.
            Ok(n) => unsafe { text.set_len(text.len() + n) },
            Err(e) if e == errno(EINTR) => {}
            Err(e) => return Err(e),
        }
    }
}
