//! Typed instructions in read-only storage. An image's key immediates are
//! string-table indices or immediate property indices. Each runtime binds
//! its own atom table. Child IDs and IC offsets already live in CodeUnit.

use alloc::{boxed::Box, rc::Rc, vec::Vec};
use core::ops::{Deref, DerefMut};

use super::{Insn, ValidateError, ValidateErrorKind};
use crate::{KeyKind, PropertyKey, StringId};

/// Storage for a unit's instructions when `static-code` is enabled. A slice
/// borrow sees the stored bits, including image-local keys. For operands in
/// the runtime's namespace, use [`super::CodeUnit::instructions`].
///
/// A mutable borrow on a cloned, unpublished unit materializes the resolved
/// instructions in RAM. Publication and execution request only shared borrows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instructions(Storage);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Storage {
    Owned(Box<[Insn]>),
    /// Between format validation and installation, internal to the loader.
    Unlinked(&'static [Insn], usize),
    Borrowed(&'static [Insn], Rc<Vec<StringId>>),
}

impl Instructions {
    /// Borrow an immutable instruction slice. Every atom key in the code
    /// indexes `atoms`; immediate numeric keys retain their encoding.
    /// Like keys passed to the code builder, atoms must be live and belong
    /// to the publishing runtime. The caller keeps them alive until publish.
    /// Share a single table among all units of one image.
    pub fn from_static(
        code: &'static [Insn],
        atoms: Rc<Vec<StringId>>,
    ) -> Result<Self, ValidateError> {
        let mut instructions = Self::unlinked(code, atoms.len())?;
        instructions.link(&atoms);
        Ok(instructions)
    }

    /// Verify every key before installation can allocate in a runtime.
    pub(crate) fn unlinked(code: &'static [Insn], strings: usize) -> Result<Self, ValidateError> {
        for (pc, insn) in code.iter().enumerate() {
            if !insn.has_key() {
                continue;
            }
            match insn.key().kind() {
                KeyKind::Index(_) => {}
                KeyKind::String(id) if (id.index() as usize) < strings => {}
                KeyKind::String(_) | KeyKind::Symbol(_) => {
                    return Err(ValidateError {
                        at: Some(pc as u32),
                        kind: ValidateErrorKind::ImageKey(insn.imm),
                    });
                }
            }
        }
        Ok(Self(Storage::Unlinked(code, strings)))
    }

    /// Bind exactly the table that was checked, without allocating again.
    pub(crate) fn link(&mut self, atoms: &Rc<Vec<StringId>>) {
        let Storage::Unlinked(code, strings) = self.0 else {
            unreachable!("only a verified, unlinked instruction slice can be bound");
        };
        assert_eq!(strings, atoms.len(), "one atom per image string");
        self.0 = Storage::Borrowed(code, Rc::clone(atoms));
    }

    /// The original, unmodified static slice, or `None` for owned code.
    pub fn borrowed(&self) -> Option<&'static [Insn]> {
        match self.0 {
            Storage::Owned(_) => None,
            Storage::Unlinked(code, _) | Storage::Borrowed(code, _) => Some(code),
        }
    }

    /// Resolve a copied operand on a key-consuming path. Keeping this out
    /// of dispatch avoids adding a relocation check to every opcode.
    #[inline(never)]
    pub(super) fn resolve(&self, mut insn: Insn) -> Insn {
        if let Storage::Borrowed(_, atoms) = &self.0
            && insn.has_key()
            && let KeyKind::String(id) = insn.key().kind()
        {
            insn.imm = PropertyKey::atom(atoms[id.index() as usize]).raw();
        }
        insn
    }
}

impl From<Vec<Insn>> for Instructions {
    fn from(code: Vec<Insn>) -> Self {
        Self(Storage::Owned(code.into_boxed_slice()))
    }
}

impl From<Box<[Insn]>> for Instructions {
    fn from(code: Box<[Insn]>) -> Self {
        Self(Storage::Owned(code))
    }
}

impl Deref for Instructions {
    type Target = [Insn];

    #[inline]
    fn deref(&self) -> &[Insn] {
        match &self.0 {
            Storage::Owned(code) => code,
            Storage::Unlinked(code, _) | Storage::Borrowed(code, _) => code,
        }
    }
}

impl Instructions {
    pub(crate) fn make_owned(&mut self) -> &mut [Insn] {
        if let Storage::Borrowed(code, _) = self.0 {
            self.0 = Storage::Owned(code.iter().map(|&insn| self.resolve(insn)).collect());
        }
        let Storage::Owned(code) = &mut self.0 else {
            unreachable!("a mutable slice owns its instructions");
        };
        code
    }
}

impl DerefMut for Instructions {
    fn deref_mut(&mut self) -> &mut [Insn] {
        self.make_owned()
    }
}

impl<'a> IntoIterator for &'a Instructions {
    type Item = &'a Insn;
    type IntoIter = core::slice::Iter<'a, Insn>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a> IntoIterator for &'a mut Instructions {
    type Item = &'a mut Insn;
    type IntoIter = core::slice::IterMut<'a, Insn>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}
