// SPDX-License-Identifier: GPL-2.0-only
//! Capability handle tables (ARCHITECTURE §8).
//!
//! A process reaches kernel objects only through handles in its table. Each
//! handle carries rights that can be reduced but never increased. Removing a
//! handle bumps the table's generation. Speculative branches record the
//! generation, so a revocation invalidates any parked branch.

use alloc::vec::Vec;
use jako_abi::{Handle, Rights};

/// Errors from handle operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapError {
    /// No such handle.
    BadHandle,
    /// The handle lacks a required right.
    Perm,
    /// The table is full (or memory for it could not be reserved).
    Full,
    /// Tried to grant rights the source handle does not have.
    Escalation,
}

/// A reference to an object together with the rights held on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capability<O> {
    /// The referenced object.
    pub object: O,
    /// Rights held through this handle.
    pub rights: Rights,
}

/// A process's handle table.
#[derive(Debug, Clone)]
pub struct HandleTable<O> {
    slots: Vec<Option<Capability<O>>>,
    max: usize,
    generation: u64,
}

impl<O> HandleTable<O> {
    /// An empty table holding at most `max` handles.
    pub const fn new(max: usize) -> Self {
        Self {
            slots: Vec::new(),
            max,
            generation: 0,
        }
    }

    /// Changes whenever a handle is removed or its rights reduced.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Every live handle with its capability, in handle order.
    pub fn iter(&self) -> impl Iterator<Item = (Handle, &Capability<O>)> {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(i, c)| Some((Handle(u32::try_from(i).ok()?), c.as_ref()?)))
    }

    /// Number of live handles.
    pub fn len(&self) -> usize {
        self.slots.iter().flatten().count()
    }

    /// Whether the table has no live handles.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Add a capability. Fails with `Full` rather than panicking when memory is short.
    pub fn insert(&mut self, object: O, rights: Rights) -> Result<Handle, CapError> {
        let cap = Some(Capability { object, rights });
        if let Some(i) = self.slots.iter().position(Option::is_none) {
            if let Some(slot) = self.slots.get_mut(i) {
                *slot = cap;
            }
            return Ok(Handle(i as u32));
        }
        if self.slots.len() >= self.max {
            return Err(CapError::Full);
        }
        self.slots.try_reserve(1).map_err(|_| CapError::Full)?;
        self.slots.push(cap);
        Ok(Handle((self.slots.len() - 1) as u32))
    }

    fn cap(&self, h: Handle) -> Result<&Capability<O>, CapError> {
        self.slots
            .get(h.0 as usize)
            .and_then(Option::as_ref)
            .ok_or(CapError::BadHandle)
    }

    /// Look up `h`, requiring all rights in `required`.
    pub fn get(&self, h: Handle, required: Rights) -> Result<&O, CapError> {
        let cap = self.cap(h)?;
        if cap.rights.contains(required) {
            Ok(&cap.object)
        } else {
            Err(CapError::Perm)
        }
    }

    /// Mutable access to the object behind `h`, requiring `required` rights.
    pub fn get_mut(&mut self, h: Handle, required: Rights) -> Result<&mut O, CapError> {
        let cap = self
            .slots
            .get_mut(h.0 as usize)
            .and_then(Option::as_mut)
            .ok_or(CapError::BadHandle)?;
        if cap.rights.contains(required) {
            Ok(&mut cap.object)
        } else {
            Err(CapError::Perm)
        }
    }

    /// Rights held through `h`.
    pub fn rights(&self, h: Handle) -> Result<Rights, CapError> {
        self.cap(h).map(|c| c.rights)
    }

    /// Remove `h`, revoking it. Bumps the generation.
    pub fn remove(&mut self, h: Handle) -> Result<Capability<O>, CapError> {
        let cap = self
            .slots
            .get_mut(h.0 as usize)
            .and_then(Option::take)
            .ok_or(CapError::BadHandle)?;
        self.generation += 1;
        Ok(cap)
    }

    /// Drop rights from `h` in place. Bumps the generation.
    pub fn restrict(&mut self, h: Handle, remove: Rights) -> Result<(), CapError> {
        let cap = self
            .slots
            .get_mut(h.0 as usize)
            .and_then(Option::as_mut)
            .ok_or(CapError::BadHandle)?;
        cap.rights = cap.rights.without(remove);
        self.generation += 1;
        Ok(())
    }
}

impl<O: Clone> HandleTable<O> {
    /// Copy `h` into a new handle with `rights` (a subset). Requires `DUP`.
    pub fn duplicate(&mut self, h: Handle, rights: Rights) -> Result<Handle, CapError> {
        let cap = self.cap(h)?;
        if !cap.rights.contains(Rights::DUP) {
            return Err(CapError::Perm);
        }
        if !cap.rights.contains(rights) {
            return Err(CapError::Escalation);
        }
        let object = cap.object.clone();
        self.insert(object, rights)
    }

    /// A copy of the table with `remove` stripped from every handle. This is
    /// what a speculative branch receives (`Rights::EFFECTFUL` removed).
    /// Handle numbers are preserved. The generation is copied so commit
    /// validation can compare it.
    pub fn attenuated(&self, remove: Rights) -> Result<Self, CapError> {
        let mut slots = Vec::new();
        slots
            .try_reserve(self.slots.len())
            .map_err(|_| CapError::Full)?;
        slots.extend(self.slots.iter().map(|s| {
            s.as_ref().map(|c| Capability {
                object: c.object.clone(),
                rights: c.rights.without(remove),
            })
        }));
        Ok(Self {
            slots,
            max: self.max,
            generation: self.generation,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const RW: Rights = Rights(Rights::READ.0 | Rights::WRITE.0);

    #[test]
    fn insert_get_and_rights() {
        let mut t = HandleTable::new(4);
        let h = t.insert("file", RW).unwrap();
        assert_eq!(t.get(h, Rights::READ), Ok(&"file"));
        assert_eq!(t.get(h, Rights::EXEC), Err(CapError::Perm));
        assert_eq!(t.get(Handle(9), Rights::NONE), Err(CapError::BadHandle));
    }

    #[test]
    fn remove_revokes_and_bumps_generation() {
        let mut t = HandleTable::new(4);
        let h = t.insert(1, RW).unwrap();
        let g = t.generation();
        t.remove(h).unwrap();
        assert!(t.generation() > g);
        assert_eq!(t.get(h, Rights::NONE), Err(CapError::BadHandle));
        // Slot is reused.
        assert_eq!(t.insert(2, RW).unwrap(), h);
    }

    #[test]
    fn duplicate_cannot_escalate() {
        let mut t = HandleTable::new(4);
        let h = t.insert(1, RW.with(Rights::DUP)).unwrap();
        let d = t.duplicate(h, Rights::READ).unwrap();
        assert_eq!(t.rights(d), Ok(Rights::READ));
        assert_eq!(t.duplicate(d, Rights::READ), Err(CapError::Perm)); // no DUP on d
        assert_eq!(t.duplicate(h, Rights::EXEC), Err(CapError::Escalation));
    }

    #[test]
    fn attenuated_copy_has_no_effectful_rights() {
        let mut t = HandleTable::new(4);
        let h = t.insert(1, RW.with(Rights::SEND)).unwrap();
        let spec = t.attenuated(Rights::EFFECTFUL).unwrap();
        assert_eq!(spec.rights(h), Ok(Rights::READ));
        assert_eq!(spec.generation(), t.generation());
        assert_eq!(t.rights(h).unwrap(), RW.with(Rights::SEND)); // original untouched
    }

    #[test]
    fn full_table_is_an_error() {
        let mut t = HandleTable::new(1);
        t.insert(1, RW).unwrap();
        assert_eq!(t.insert(2, RW), Err(CapError::Full));
    }
}
