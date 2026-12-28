//! Walks a directory tree, visiting every directory before and after its contents.
//!
//! It never changes the current directory, which belongs to the whole process. Each directory is read whole and closed
//! before its contents are visited: depth uses no descriptors, and what was visited can be deleted along the way.
//! A path longer than `PATH_MAX` comes out as [`Kind::StatFailed`].

use super::{At, Stat, stat};
use crate::heap::vec::Vec;
use crate::{Errno, Result, check, errno};
use core::ffi::CStr;
use core::mem::offset_of;
use midland_uapi::consts::{
    AT_FDCWD, ENOENT, ENOMEM, ENOTDIR, O_CLOEXEC, O_DIRECTORY, O_NOFOLLOW, O_RDONLY, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG,
};
use midland_uapi::types::linux_dirent64;
use midland_uapi::{owned, raw};

#[derive(Clone, Copy, Default)]
pub struct Options {
    /// Resolve every symbolic link.
    pub follow: bool,
    /// Resolve the starting path if it is a symbolic link.
    pub follow_root: bool,
    /// Do not enter directories of another file system.
    pub same_fs: bool,
    /// Skip `statx` for what the directory already says is neither a directory nor a link.
    pub no_stat: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(i32)]
pub enum Kind {
    /// A directory, before its contents.
    Dir = 1,
    /// A directory that is also one of its own parents. It is not entered.
    DirCycle = 2,
    Other = 3,
    /// A directory that could not be read, with `error`. It is not visited again.
    DirUnreadable = 4,
    /// A directory, after its contents.
    DirEnd = 6,
    /// Like `DirEnd`, when only part of the contents could be read.
    DirPartial = 7,
    File = 8,
    StatFailed = 10,
    /// Not a directory nor a link; `statx` was skipped.
    NoStat = 11,
    Symlink = 12,
    /// A link to nothing, when following links.
    SymlinkBroken = 13,
}

pub struct Entry<'a> {
    pub path: &'a CStr,
    pub name: &'a CStr,
    /// 0 for the starting path.
    pub depth: usize,
    pub kind: Kind,
    pub error: Option<Errno>,
    pub ino: u64,
    pub stat: Option<&'a Stat>,
}

#[derive(Clone, Copy)]
struct Node {
    kind: Kind,
    error: Option<Errno>,
    ino: u64,
    stat: Option<Stat>,
    name: usize,
}

impl Node {
    fn id(&self) -> Option<(u32, u32, u64)> {
        self.stat.map(|s| (s.stx_dev_major, s.stx_dev_minor, s.stx_ino))
    }
}

/// A directory being visited: its raw `getdents64` records.
struct Level {
    records: Vec<u8>,
    pos: usize,
    error: Option<Errno>,
    path_len: usize,
    node: Node,
}

pub struct Walk {
    options: Options,
    /// Ends in NUL.
    path: Vec<u8>,
    levels: Vec<Level>,
    node: Option<Node>,
    skip: bool,
    root_dev: (u32, u32),
}

fn grow<T>(v: &mut Vec<T>, n: usize) -> Result<()> {
    v.try_reserve(n).map_err(|_| errno(ENOMEM))
}

impl Walk {
    /// Does not touch the file system: an unreadable `root` comes out of the first [`Walk::advance`].
    pub fn new(root: &CStr, options: Options) -> Result<Walk> {
        let mut path = Vec::new();
        grow(&mut path, root.count_bytes() + 1)?;
        path.extend_from_slice(root.to_bytes_with_nul());
        Ok(Walk {
            options,
            path,
            levels: Vec::new(),
            node: None,
            skip: false,
            root_dev: (0, 0),
        })
    }

    /// Do not enter the [`Kind::Dir`] just returned. Its [`Kind::DirEnd`] still comes.
    pub fn skip(&mut self) {
        self.skip = true;
    }

    /// The next entry, or `None` at the end. The only error is `ENOMEM`, and it ends the walk; the rest come in the
    /// entries.
    pub fn advance(&mut self) -> Result<Option<Entry<'_>>> {
        let step = self.step();
        let Ok(Some(node)) = step else {
            self.path.clear();
            self.levels.clear();
            self.node = None;
            return step.map(|_| None);
        };
        let node = self.node.insert(node);
        // SAFETY: `path` ends in its only NUL, and `name` is inside it.
        let (path, name) = unsafe {
            (
                CStr::from_bytes_with_nul_unchecked(&self.path),
                CStr::from_bytes_with_nul_unchecked(&self.path[node.name..]),
            )
        };
        Ok(Some(Entry {
            path,
            name,
            depth: self.levels.len(),
            kind: node.kind,
            error: node.error,
            ino: node.ino,
            stat: node.stat.as_ref(),
        }))
    }

    fn step(&mut self) -> Result<Option<Node>> {
        let skip = core::mem::take(&mut self.skip);
        match self.node {
            None if self.path.is_empty() => Ok(None),
            None => {
                let node = self.classify(root_name(&self.path), self.options.follow || self.options.follow_root);
                if let Some(s) = node.stat {
                    self.root_dev = (s.stx_dev_major, s.stx_dev_minor);
                }
                Ok(Some(node))
            }
            Some(dir) if dir.kind == Kind::Dir => match self.enter(dir, skip)? {
                Some(node) => Ok(Some(node)),
                None => self.sibling(),
            },
            Some(_) => self.sibling(),
        }
    }

    /// Reads `dir`. Returns it again if there is nothing to enter.
    fn enter(&mut self, dir: Node, skip: bool) -> Result<Option<Node>> {
        let other_fs = self.options.same_fs && dir.id().map(|(a, b, _)| (a, b)) != Some(self.root_dev);
        if skip || other_fs {
            return Ok(Some(Node {
                kind: Kind::DirEnd,
                ..dir
            }));
        }
        grow(&mut self.levels, 1)?;
        let follow = self.options.follow || (self.levels.is_empty() && self.options.follow_root);
        let mut records = Vec::new();
        let error = read_dir(&self.path, follow, &mut records)?.err();
        if records.is_empty() && error.is_some() {
            return Ok(Some(Node {
                kind: Kind::DirUnreadable,
                error,
                ..dir
            }));
        }
        records.shrink_to_fit();
        self.levels.push(Level {
            records,
            pos: 0,
            error,
            path_len: self.path.len() - 1,
            node: dir,
        });
        Ok(None)
    }

    /// The next record of the directory being visited or, after the last one, the directory itself.
    fn sibling(&mut self) -> Result<Option<Node>> {
        let Some(level) = self.levels.last_mut() else {
            return Ok(None);
        };
        self.path.truncate(level.path_len);
        let Some(rec) = next_record(&level.records, &mut level.pos) else {
            let Level { error, node, .. } = *level;
            self.levels.pop();
            self.path.push(0); // Never allocates: the path was longer.
            return Ok(Some(Node {
                kind: if error.is_some() {
                    Kind::DirPartial
                } else {
                    Kind::DirEnd
                },
                error,
                ..node
            }));
        };
        grow(&mut self.path, rec.name.len() + 2)?;
        if self.path.last() != Some(&b'/') {
            self.path.push(b'/');
        }
        let name = self.path.len();
        self.path.extend_from_slice(rec.name);
        self.path.push(0);
        // DT_* are the file type bits of the mode, shifted.
        let known = ![0, S_IFDIR >> 12, S_IFLNK >> 12].contains(&(rec.kind as u32));
        if self.options.no_stat && known {
            return Ok(Some(Node {
                kind: Kind::NoStat,
                error: None,
                ino: rec.ino,
                stat: None,
                name,
            }));
        }
        Ok(Some(self.classify(name, self.options.follow)))
    }

    fn classify(&self, name: usize, follow: bool) -> Node {
        // SAFETY: `path` always ends in its only NUL.
        let path = unsafe { CStr::from_bytes_with_nul_unchecked(&self.path) };
        let mut node = Node {
            kind: Kind::StatFailed,
            error: None,
            ino: 0,
            stat: None,
            name,
        };
        let st = match stat(At::Path { path, follow }) {
            Ok(st) => st,
            Err(e) => {
                let nothing_there = e == errno(ENOENT) || e == errno(ENOTDIR);
                match stat(At::Path { path, follow: false }) {
                    Ok(st) if follow && nothing_there && st.stx_mode as u32 & S_IFMT == S_IFLNK => {
                        node.kind = Kind::SymlinkBroken;
                        node.ino = st.stx_ino;
                        node.stat = Some(st);
                    }
                    _ => node.error = Some(e),
                }
                return node;
            }
        };
        node.ino = st.stx_ino;
        node.stat = Some(st);
        node.kind = match st.stx_mode as u32 & S_IFMT {
            S_IFDIR if self.levels.iter().any(|l| l.node.id() == node.id()) => Kind::DirCycle,
            S_IFDIR => Kind::Dir,
            S_IFLNK => Kind::Symlink,
            S_IFREG => Kind::File,
            _ => Kind::Other,
        };
        node
    }
}

/// Where the last component starts ("a/b/" → "b/").
fn root_name(path: &[u8]) -> usize {
    let end = path[..path.len() - 1]
        .iter()
        .rposition(|&c| c != b'/')
        .map_or(0, |i| i + 1);
    path[..end].iter().rposition(|&c| c == b'/').map_or(0, |i| i + 1)
}

struct Record<'a> {
    ino: u64,
    kind: u8,
    name: &'a [u8],
}

fn next_record<'a>(records: &'a [u8], pos: &mut usize) -> Option<Record<'a>> {
    loop {
        let r = &records[*pos..];
        if r.is_empty() {
            return None;
        }
        let len = u16::from_ne_bytes([
            r[offset_of!(linux_dirent64, d_reclen)],
            r[offset_of!(linux_dirent64, d_reclen) + 1],
        ]) as usize;
        *pos += len;
        let name = &r[offset_of!(linux_dirent64, d_name)..len];
        let name = &name[..name.iter().position(|&c| c == 0).unwrap_or(name.len())];
        if name == b"." || name == b".." {
            continue;
        }
        let mut ino = [0; 8];
        ino.copy_from_slice(&r[offset_of!(linux_dirent64, d_ino)..][..8]);
        return Some(Record {
            ino: u64::from_ne_bytes(ino),
            kind: r[offset_of!(linux_dirent64, d_type)],
            name,
        });
    }
}

/// The outer error is `ENOMEM`; the inner one, what the kernel said. What was read before it stays in `records`.
fn read_dir(path: &[u8], follow: bool, records: &mut Vec<u8>) -> Result<Result<()>> {
    const CHUNK: usize = 32 << 10;
    // Without following links, a directory swapped for a link after its statx is not entered.
    let flags = O_RDONLY | O_DIRECTORY | O_CLOEXEC | if follow { 0 } else { O_NOFOLLOW };
    // SAFETY: `path` always ends in its only NUL.
    let path = unsafe { CStr::from_bytes_with_nul_unchecked(path) };
    let fd = match owned::openat(AT_FDCWD, path, flags as i32, 0) {
        Ok(fd) => fd,
        Err(e) => return Ok(Err(e)),
    };
    loop {
        grow(records, CHUNK)?;
        let spare = records.spare_capacity_mut();
        match check(unsafe { raw::getdents64(fd.as_raw() as u32, spare.as_mut_ptr().cast(), spare.len() as u32) }) {
            Ok(0) => return Ok(Ok(())),
            // SAFETY: the kernel wrote those `n` bytes.
            Ok(n) => unsafe { records.set_len(records.len() + n) },
            Err(e) => return Ok(Err(e)),
        }
    }
}
