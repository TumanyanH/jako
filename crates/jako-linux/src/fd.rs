// SPDX-License-Identifier: GPL-2.0-only
//! The file-descriptor table.
//!
//! As in POSIX, a descriptor names an *open file description* (`D`: the
//! object, its offset and status flags). `dup` makes a second descriptor
//! for the same description, so the two share an offset. Descriptions live
//! in the table itself and descriptors refer to them by index, so the table
//! is plain data: cloning it (an undo checkpoint) keeps the sharing between
//! descriptors and shares nothing with the original.

use alloc::vec::Vec;

/// Why a descriptor operation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdError {
    /// No such descriptor (`EBADF`).
    BadFd,
    /// Every descriptor up to the limit is in use (`EMFILE`).
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Slot {
    desc: usize,
    cloexec: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Desc<D> {
    value: D,
    refs: u32,
}

/// Descriptors `0..limit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FdTable<D> {
    fds: Vec<Option<Slot>>,
    descs: Vec<Option<Desc<D>>>,
    limit: usize,
}

impl<D> FdTable<D> {
    /// An empty table allowing descriptors `0..limit`.
    pub fn new(limit: usize) -> Self {
        Self {
            fds: Vec::new(),
            descs: Vec::new(),
            limit,
        }
    }

    /// The highest descriptor number plus one.
    pub fn limit(&self) -> usize {
        self.limit
    }

    fn slot(&self, fd: i32) -> Result<Slot, FdError> {
        usize::try_from(fd)
            .ok()
            .and_then(|i| self.fds.get(i).copied().flatten())
            .ok_or(FdError::BadFd)
    }

    fn lowest_free(&self, min: usize) -> Result<usize, FdError> {
        let found = (min..self.fds.len()).find(|&i| self.fds.get(i).is_some_and(Option::is_none));
        let fd = found.unwrap_or(self.fds.len().max(min));
        if fd >= self.limit {
            return Err(FdError::Full);
        }
        Ok(fd)
    }

    fn put(&mut self, fd: usize, slot: Slot) {
        if self.fds.len() <= fd {
            self.fds.resize(fd + 1, None);
        }
        if let Some(s) = self.fds.get_mut(fd) {
            *s = Some(slot);
        }
    }

    fn new_desc(&mut self, value: D) -> usize {
        let desc = Desc { value, refs: 1 };
        match self.descs.iter().position(Option::is_none) {
            Some(i) => {
                if let Some(d) = self.descs.get_mut(i) {
                    *d = Some(desc);
                }
                i
            }
            None => {
                self.descs.push(Some(desc));
                self.descs.len() - 1
            }
        }
    }

    /// Drop one reference to description `i`; returns its value if that was
    /// the last.
    fn unref(&mut self, i: usize) -> Option<D> {
        let d = self.descs.get_mut(i)?;
        let last = d.as_ref().is_some_and(|d| d.refs <= 1);
        if last {
            return d.take().map(|d| d.value);
        }
        if let Some(d) = d.as_mut() {
            d.refs -= 1;
        }
        None
    }

    /// Open a new description at the lowest free descriptor.
    pub fn open(&mut self, value: D, cloexec: bool) -> Result<i32, FdError> {
        self.open_at_least(0, value, cloexec)
    }

    /// Open a new description at the lowest free descriptor ≥ `min`.
    pub fn open_at_least(&mut self, min: usize, value: D, cloexec: bool) -> Result<i32, FdError> {
        let fd = self.lowest_free(min)?;
        let desc = self.new_desc(value);
        self.put(fd, Slot { desc, cloexec });
        Ok(fd as i32)
    }

    /// The description behind `fd`.
    pub fn get(&self, fd: i32) -> Result<&D, FdError> {
        let s = self.slot(fd)?;
        self.descs
            .get(s.desc)
            .and_then(Option::as_ref)
            .map(|d| &d.value)
            .ok_or(FdError::BadFd)
    }

    /// The description behind `fd`, mutably (changes are seen through every
    /// descriptor that shares it).
    pub fn get_mut(&mut self, fd: i32) -> Result<&mut D, FdError> {
        let s = self.slot(fd)?;
        self.descs
            .get_mut(s.desc)
            .and_then(Option::as_mut)
            .map(|d| &mut d.value)
            .ok_or(FdError::BadFd)
    }

    /// Whether `fd` is close-on-exec.
    pub fn cloexec(&self, fd: i32) -> Result<bool, FdError> {
        self.slot(fd).map(|s| s.cloexec)
    }

    /// Set the close-on-exec flag of `fd`.
    pub fn set_cloexec(&mut self, fd: i32, on: bool) -> Result<(), FdError> {
        let s = self.slot(fd)?;
        self.put(fd as usize, Slot { cloexec: on, ..s });
        Ok(())
    }

    /// Close `fd`. Returns the description if no other descriptor shares it.
    pub fn close(&mut self, fd: i32) -> Result<Option<D>, FdError> {
        let s = self.slot(fd)?;
        if let Some(slot) = self.fds.get_mut(fd as usize) {
            *slot = None;
        }
        Ok(self.unref(s.desc))
    }

    /// `dup` / `F_DUPFD`: a new descriptor ≥ `min` sharing `fd`'s description.
    pub fn dup(&mut self, fd: i32, min: usize, cloexec: bool) -> Result<i32, FdError> {
        let s = self.slot(fd)?;
        let new = self.lowest_free(min)?;
        if let Some(Some(d)) = self.descs.get_mut(s.desc) {
            d.refs += 1;
        }
        self.put(
            new,
            Slot {
                desc: s.desc,
                cloexec,
            },
        );
        Ok(new as i32)
    }

    /// `dup2` / `dup3`: make `new` share `old`'s description, closing what
    /// `new` named first. Returns the description that closing freed, if any.
    pub fn dup_to(&mut self, old: i32, new: i32, cloexec: bool) -> Result<Option<D>, FdError> {
        let s = self.slot(old)?;
        let n = usize::try_from(new)
            .ok()
            .filter(|&n| n < self.limit)
            .ok_or(FdError::BadFd)?;
        if old == new {
            return Ok(None);
        }
        let freed = match self.slot(new) {
            Ok(prev) => self.unref(prev.desc),
            Err(_) => None,
        };
        if let Some(Some(d)) = self.descs.get_mut(s.desc) {
            d.refs += 1;
        }
        self.put(
            n,
            Slot {
                desc: s.desc,
                cloexec,
            },
        );
        Ok(freed)
    }

    /// Open descriptors, ascending.
    pub fn fds(&self) -> impl Iterator<Item = i32> + '_ {
        self.fds
            .iter()
            .enumerate()
            .filter(|(_, s)| s.is_some())
            .map(|(i, _)| i as i32)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn lowest_free_is_reused() {
        let mut t = FdTable::new(8);
        assert_eq!(t.open("a", false), Ok(0));
        assert_eq!(t.open("b", false), Ok(1));
        assert_eq!(t.open("c", false), Ok(2));
        assert_eq!(t.close(1), Ok(Some("b")));
        assert_eq!(t.open("d", false), Ok(1));
        assert_eq!(t.get(1), Ok(&"d"));
        assert_eq!(t.close(1), Ok(Some("d")));
        assert_eq!(t.close(1), Err(FdError::BadFd));
        assert_eq!(t.get(-1), Err(FdError::BadFd));
    }

    #[test]
    fn dup_shares_the_description() {
        let mut t = FdTable::new(8);
        t.open(0u64, false).unwrap();
        let d = t.dup(0, 0, true).unwrap();
        assert_eq!(d, 1);
        *t.get_mut(0).unwrap() = 42;
        assert_eq!(t.get(1), Ok(&42));
        assert_eq!(t.cloexec(1), Ok(true));
        assert_eq!(t.cloexec(0), Ok(false));
        assert_eq!(t.close(0), Ok(None)); // still shared by 1
        assert_eq!(t.close(1), Ok(Some(42)));
    }

    #[test]
    fn dup_to_replaces_and_frees() {
        let mut t = FdTable::new(8);
        t.open("out", false).unwrap();
        t.open("file", false).unwrap();
        assert_eq!(t.dup_to(1, 0, false), Ok(Some("out")));
        assert_eq!(t.get(0), Ok(&"file"));
        assert_eq!(t.dup_to(1, 1, false), Ok(None));
        assert_eq!(t.dup_to(1, 5, false), Ok(None));
        assert_eq!(t.fds().collect::<Vec<_>>(), [0, 1, 5]);
        assert_eq!(t.dup_to(1, 8, false), Err(FdError::BadFd));
        assert_eq!(t.close(0), Ok(None));
        assert_eq!(t.close(1), Ok(None));
        assert_eq!(t.close(5), Ok(Some("file")));
    }

    #[test]
    fn limit_and_min() {
        let mut t = FdTable::new(3);
        t.open((), false).unwrap();
        assert_eq!(t.open_at_least(2, (), false), Ok(2));
        assert_eq!(t.open((), false), Ok(1));
        assert_eq!(t.open((), false), Err(FdError::Full));
        assert_eq!(t.dup(0, 0, false), Err(FdError::Full));
    }

    #[test]
    fn clone_is_independent() {
        let mut t = FdTable::new(4);
        t.open(1, false).unwrap();
        t.dup(0, 0, false).unwrap();
        let mut c = t.clone();
        *c.get_mut(0).unwrap() = 9;
        assert_eq!(c.get(1), Ok(&9));
        assert_eq!(t.get(1), Ok(&1));
    }
}
