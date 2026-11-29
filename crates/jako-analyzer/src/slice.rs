// SPDX-License-Identifier: GPL-2.0-only
//! Program slices: the backward slice of one argument, as a small postfix
//! expression (ADR-0019).
//!
//! A slice's inputs are constants, the **entry values** of the parameters and
//! globals of the function it is rooted at, and loads from linear memory.
//! [`Slice::eval`] computes the value against an [`Env`] that supplies
//! those inputs. Typical envs are the module's initial state, or a snapshot
//! of a live instance taken when the root function is entered.
//!
//! An i32 value is kept zero-extended in a `u64`. Every operator wraps
//! exactly as the WebAssembly instruction it models.

use alloc::vec::Vec;

/// Most tokens in one slice.
pub const MAX_TOKS: usize = 64;

/// An integer operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
#[allow(missing_docs)]
pub enum Op {
    Add32 = 0,
    Sub32,
    Mul32,
    And32,
    Or32,
    Xor32,
    Shl32,
    ShrU32,
    ShrS32,
    Add64,
    Sub64,
    Mul64,
    And64,
    Or64,
    Xor64,
    Shl64,
    ShrU64,
    ShrS64,
    Eqz32,
    Eqz64,
    /// `i32.wrap_i64`
    Wrap,
    /// `i64.extend_i32_u`
    ExtendU,
    /// `i64.extend_i32_s`
    ExtendS,
}

impl Op {
    const ALL: [Op; 23] = [
        Op::Add32,
        Op::Sub32,
        Op::Mul32,
        Op::And32,
        Op::Or32,
        Op::Xor32,
        Op::Shl32,
        Op::ShrU32,
        Op::ShrS32,
        Op::Add64,
        Op::Sub64,
        Op::Mul64,
        Op::And64,
        Op::Or64,
        Op::Xor64,
        Op::Shl64,
        Op::ShrU64,
        Op::ShrS64,
        Op::Eqz32,
        Op::Eqz64,
        Op::Wrap,
        Op::ExtendU,
        Op::ExtendS,
    ];

    /// Decodes the numeric value.
    pub fn from_u8(v: u8) -> Option<Self> {
        Self::ALL.get(usize::from(v)).copied()
    }

    /// True for the five one-operand operators.
    pub const fn unary(self) -> bool {
        matches!(
            self,
            Op::Eqz32 | Op::Eqz64 | Op::Wrap | Op::ExtendU | Op::ExtendS
        )
    }

    /// `a op b` (`b` is ignored for unary operators).
    pub fn apply(self, a: u64, b: u64) -> u64 {
        let (a32, b32) = (a as u32, b as u32);
        let w = |v: u32| u64::from(v);
        match self {
            Op::Add32 => w(a32.wrapping_add(b32)),
            Op::Sub32 => w(a32.wrapping_sub(b32)),
            Op::Mul32 => w(a32.wrapping_mul(b32)),
            Op::And32 => w(a32 & b32),
            Op::Or32 => w(a32 | b32),
            Op::Xor32 => w(a32 ^ b32),
            Op::Shl32 => w(a32.wrapping_shl(b32)),
            Op::ShrU32 => w(a32.wrapping_shr(b32)),
            Op::ShrS32 => w((a32 as i32).wrapping_shr(b32) as u32),
            Op::Add64 => a.wrapping_add(b),
            Op::Sub64 => a.wrapping_sub(b),
            Op::Mul64 => a.wrapping_mul(b),
            Op::And64 => a & b,
            Op::Or64 => a | b,
            Op::Xor64 => a ^ b,
            Op::Shl64 => a.wrapping_shl(b as u32),
            Op::ShrU64 => a.wrapping_shr(b as u32),
            Op::ShrS64 => (a as i64).wrapping_shr(b as u32) as u64,
            Op::Eqz32 => u64::from(a32 == 0),
            Op::Eqz64 => u64::from(a == 0),
            Op::Wrap => w(a32),
            Op::ExtendU => w(a32),
            Op::ExtendS => i64::from(a32 as i32) as u64,
        }
    }
}

/// One slice token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tok {
    /// A constant.
    Const(u64),
    /// Entry value of a parameter of the root function.
    Param(u32),
    /// Entry value of a global.
    Global(u32),
    /// Pops an i32 address and pushes the value at `address + offset`
    /// in memory 0.
    Load {
        /// Bytes read: 1, 2, 4 or 8.
        width: u8,
        /// Sign-extends a narrow value.
        signed: bool,
        /// The result is an i64 (otherwise an i32).
        wide: bool,
        /// The static `memarg` offset.
        offset: u64,
    },
    /// An operator.
    Op(Op),
}

impl Tok {
    /// `(pops, pushes)` on the evaluation stack.
    const fn arity(self) -> (usize, usize) {
        match self {
            Tok::Const(_) | Tok::Param(_) | Tok::Global(_) => (0, 1),
            Tok::Load { .. } => (1, 1),
            Tok::Op(op) if op.unary() => (1, 1),
            Tok::Op(_) => (2, 1),
        }
    }
}

/// Inputs a slice is evaluated against.
pub trait Env {
    /// Entry value of parameter `index`, if known.
    fn param(&self, _index: u32) -> Option<u64> {
        None
    }
    /// Value of global `index`, if known.
    fn global(&self, index: u32) -> Option<u64>;
    /// `width` bytes of memory 0 at `addr`, little-endian, if readable.
    fn load(&self, addr: u64, width: u8) -> Option<u64>;
}

/// An environment with no inputs: only constant slices evaluate.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoEnv;

impl Env for NoEnv {
    fn global(&self, _: u32) -> Option<u64> {
        None
    }
    fn load(&self, _: u64, _: u8) -> Option<u64> {
        None
    }
}

/// A backward slice of one value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slice {
    /// Postfix tokens.
    pub toks: Vec<Tok>,
    /// False if a load may observe memory written before it ran, in which
    /// case the value is only a hint and must be checked against the real
    /// call.
    pub exact: bool,
}

/// Sign- or zero-extends a `width`-byte value to a `wide` (i64) or i32 result.
pub fn extend(v: u64, width: u8, signed: bool, wide: bool) -> u64 {
    let bits = u32::from(width) * 8;
    let v = if bits >= 64 {
        v
    } else {
        let masked = v & ((1u64 << bits) - 1);
        if signed && masked >> (bits - 1) & 1 == 1 {
            masked | !((1u64 << bits) - 1)
        } else {
            masked
        }
    };
    if wide { v } else { v & 0xFFFF_FFFF }
}

impl Slice {
    /// True if the tokens form one well-typed expression of at most
    /// [`MAX_TOKS`] tokens.
    pub fn well_formed(toks: &[Tok]) -> bool {
        if toks.is_empty() || toks.len() > MAX_TOKS {
            return false;
        }
        let mut depth = 0usize;
        for t in toks {
            if let Tok::Load { width, .. } = t
                && !matches!(width, 1 | 2 | 4 | 8)
            {
                return false;
            }
            let (pops, pushes) = t.arity();
            let Some(d) = depth.checked_sub(pops) else {
                return false;
            };
            depth = d + pushes;
        }
        depth == 1
    }

    /// True if the value depends only on constants.
    pub fn is_const(&self) -> bool {
        self.toks
            .iter()
            .all(|t| matches!(t, Tok::Const(_) | Tok::Op(_)))
    }

    /// True if the value needs a parameter of its root function.
    pub fn has_param(&self) -> bool {
        self.toks.iter().any(|t| matches!(t, Tok::Param(_)))
    }

    /// The constant value, if [`Self::is_const`].
    pub fn const_value(&self) -> Option<u64> {
        if self.is_const() {
            self.eval(&NoEnv)
        } else {
            None
        }
    }

    /// Evaluates the slice. `None` if an input is unavailable, an address
    /// overflows, or the tokens are malformed.
    pub fn eval(&self, env: &impl Env) -> Option<u64> {
        let mut stack = [0u64; MAX_TOKS];
        let mut sp = 0usize;
        for t in &self.toks {
            let v = match *t {
                Tok::Const(c) => c,
                Tok::Param(i) => env.param(i)?,
                Tok::Global(i) => env.global(i)?,
                Tok::Load {
                    width,
                    signed,
                    wide,
                    offset,
                } => {
                    sp = sp.checked_sub(1)?;
                    let addr = u64::from(*stack.get(sp)? as u32).checked_add(offset)?;
                    extend(env.load(addr, width)?, width, signed, wide)
                }
                Tok::Op(op) if op.unary() => {
                    sp = sp.checked_sub(1)?;
                    op.apply(*stack.get(sp)?, 0)
                }
                Tok::Op(op) => {
                    sp = sp.checked_sub(2)?;
                    op.apply(*stack.get(sp)?, *stack.get(sp + 1)?)
                }
            };
            *stack.get_mut(sp)? = v;
            sp += 1;
        }
        (sp == 1).then_some(stack[0])
    }

    /// Rewrites a slice rooted at a callee into its caller's terms, across
    /// one call edge:
    /// - `Param(i)` becomes the caller's slice of argument `i`;
    /// - `Global(g)` of a tracked global becomes the caller's value of `g`
    ///   at the call.
    ///
    /// `globals` maps global index to the caller's slice. `clean` says the
    /// caller wrote no memory before the call. Without that, loads in the
    /// callee no longer read the caller's entry memory, so the result is
    /// inexact. `None` if a needed input is unknown in the caller, or the
    /// result is too long.
    pub fn substitute(
        &self,
        params: &[Option<Slice>],
        globals: &[(u32, Option<Slice>)],
        clean: bool,
    ) -> Option<Slice> {
        let mut toks = Vec::new();
        let mut exact = self.exact;
        for t in &self.toks {
            let replacement = match *t {
                Tok::Param(i) => Some(params.get(i as usize)?.as_ref()?),
                Tok::Global(g) => match globals.iter().find(|(idx, _)| *idx == g) {
                    Some((_, s)) => Some(s.as_ref()?),
                    None => None,
                },
                Tok::Load { .. } => {
                    exact &= clean;
                    None
                }
                _ => None,
            };
            match replacement {
                Some(r) => {
                    exact &= r.exact;
                    if toks.len() + r.toks.len() > MAX_TOKS {
                        return None;
                    }
                    toks.try_reserve(r.toks.len()).ok()?;
                    toks.extend_from_slice(&r.toks);
                }
                None => {
                    if toks.len() >= MAX_TOKS {
                        return None;
                    }
                    toks.try_reserve(1).ok()?;
                    toks.push(*t);
                }
            }
        }
        Some(Slice { toks, exact })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use alloc::vec;

    struct Mem(&'static [u8]);
    impl Env for Mem {
        fn param(&self, i: u32) -> Option<u64> {
            Some(u64::from(i) * 100)
        }
        fn global(&self, i: u32) -> Option<u64> {
            Some(u64::from(i) + 1000)
        }
        fn load(&self, addr: u64, width: u8) -> Option<u64> {
            let a = usize::try_from(addr).ok()?;
            let b = self.0.get(a..a + usize::from(width))?;
            Some(
                b.iter()
                    .rev()
                    .fold(0u64, |acc, &x| (acc << 8) | u64::from(x)),
            )
        }
    }

    fn sl(toks: Vec<Tok>) -> Slice {
        Slice { toks, exact: true }
    }

    #[test]
    fn evaluates_and_wraps() {
        let s = sl(vec![
            Tok::Const(0xFFFF_FFFF),
            Tok::Const(2),
            Tok::Op(Op::Add32),
        ]);
        assert!(Slice::well_formed(&s.toks));
        assert_eq!(s.const_value(), Some(1));
        let s = sl(vec![Tok::Const(5), Tok::Op(Op::ExtendS)]);
        assert_eq!(s.const_value(), Some(5));
        let s = sl(vec![Tok::Const(0x8000_0000), Tok::Op(Op::ExtendS)]);
        assert_eq!(s.const_value(), Some(0xFFFF_FFFF_8000_0000));
        let s = sl(vec![
            Tok::Const(0x8000_0000),
            Tok::Const(31),
            Tok::Op(Op::ShrS32),
        ]);
        assert_eq!(s.const_value(), Some(0xFFFF_FFFF));
    }

    #[test]
    fn loads_and_inputs() {
        let env = Mem(b"\x01\x02\x03\x04\xff");
        let s = sl(vec![
            Tok::Const(1),
            Tok::Load {
                width: 2,
                signed: false,
                wide: false,
                offset: 1,
            },
        ]);
        assert_eq!(s.eval(&env), Some(0x0403));
        assert_eq!(s.const_value(), None);
        let s = sl(vec![
            Tok::Const(0),
            Tok::Load {
                width: 1,
                signed: true,
                wide: true,
                offset: 4,
            },
        ]);
        assert_eq!(s.eval(&env), Some(u64::MAX));
        let s = sl(vec![Tok::Param(2), Tok::Global(1), Tok::Op(Op::Sub64)]);
        assert_eq!(s.eval(&env), Some(200u64.wrapping_sub(1001)));
    }

    #[test]
    fn rejects_malformed() {
        assert!(!Slice::well_formed(&[]));
        assert!(!Slice::well_formed(&[Tok::Op(Op::Add32)]));
        assert!(!Slice::well_formed(&[Tok::Const(1), Tok::Const(2)]));
        assert!(!Slice::well_formed(&[
            Tok::Const(1),
            Tok::Load {
                width: 3,
                signed: false,
                wide: false,
                offset: 0
            }
        ]));
        let long = vec![Tok::Const(1); MAX_TOKS + 1];
        assert!(!Slice::well_formed(&long));
        assert_eq!(sl(vec![Tok::Op(Op::Add32)]).eval(&NoEnv), None);
    }

    #[test]
    fn substitutes_across_an_edge() {
        let callee = sl(vec![
            Tok::Param(0),
            Tok::Global(0),
            Tok::Op(Op::Add32),
            Tok::Load {
                width: 4,
                signed: false,
                wide: false,
                offset: 0,
            },
        ]);
        let caller_arg = sl(vec![Tok::Const(8)]);
        let sp = sl(vec![Tok::Global(0), Tok::Const(16), Tok::Op(Op::Sub32)]);
        let s = callee
            .substitute(&[Some(caller_arg.clone())], &[(0, Some(sp.clone()))], true)
            .unwrap();
        assert_eq!(
            s.toks,
            [
                Tok::Const(8),
                Tok::Global(0),
                Tok::Const(16),
                Tok::Op(Op::Sub32),
                Tok::Op(Op::Add32),
                Tok::Load {
                    width: 4,
                    signed: false,
                    wide: false,
                    offset: 0
                }
            ]
        );
        assert!(s.exact);
        let dirty = callee
            .substitute(&[Some(caller_arg)], &[(0, Some(sp))], false)
            .unwrap();
        assert!(!dirty.exact);
        assert_eq!(callee.substitute(&[None], &[], true), None);
    }
}
