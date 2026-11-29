<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->
# Jako Intent / Hint API — Draft 0

Status: **first draft, not implemented.** These types will live in `jako-intent-api` (the app SDK) and `jako-abi` (the wire types). Both are licensed `MIT OR Apache-2.0` (ADR-0003), so apps under any license can use them.

## Principles

1. **Optional.** Apps that never call this API still benefit from analysis plus runtime learning. Inferred intent graphs are the default.
2. **Hints only lower risk.** An app may:
   - *restrict* speculation (`NeverSpeculate`);
   - *raise confidence* for a node, within its domain quota;
   - declare `Volatile` tolerances.

   An app may **not** upgrade an operation the kernel classifies as `Effectful` to `Pure` or `ReadOnly`. A hint like `mark_pure` on a code region is accepted only if the analyzer independently agrees. Otherwise it is ignored and reported back.
3. **Never a correctness dependency.** A wrong hint can waste the app's own speculative budget. It can never change the results the app sees, because read-set validation still guards every commit.
4. **Scoped to the caller's trust domain.** Queries return predictions only for the caller's domain.

## Core types (sketch)

```rust
// SPDX-License-Identifier: MIT OR Apache-2.0
#![no_std]

/// Stable identifier of a node in an app's intent graph.
/// The high bits hold the module hash prefix, the low bits the node index.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct IntentId(pub u64);

/// What an operation does to the world. Ordered from cheapest to riskiest.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EffectClass {
    /// Deterministic computation, no kernel state touched.
    Pure,
    /// Idempotent read of versioned kernel objects (stat, readdir, read).
    ReadOnly,
    /// Non-repeatable input (time, randomness). Speculable only within `tolerance`.
    Volatile { tolerance: Tolerance },
    /// Changes or exposes state. Never executed speculatively.
    Effectful { policy: EffectPolicy },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tolerance {
    /// Any value is acceptable (e.g. a seed for a UI animation).
    Any,
    /// The clock may be stale by at most this many microseconds.
    ClockSkewMicros(u32),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EffectPolicy {
    /// Capture inside the branch's COW view; replay for real only at commit (level C).
    Buffer,
    /// Stop the branch before this operation.
    Skip,
}

/// A kernel object the operation reads or writes, at a specific version.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ObjectRef {
    pub kind: ObjectKind,
    pub id: u64,
    pub version: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ObjectKind { Inode, DirEntry, PageRange, Handle, Endpoint, Config }

/// Bounded sets. Fixed capacity keeps them allocation-free on speculative paths.
pub struct ReadSet<const N: usize = 64>  { entries: [ObjectRef; N], len: u16 }
pub struct WriteSet<const N: usize = 16> { entries: [ObjectRef; N], len: u16 }

/// An operation template with holes filled at prediction time.
/// Example: PathOpen { dir: Handle(3), path: "notes/<date>.md", flags: READ }
pub enum OpTemplate {
    PathOpen { dir: u32, path: PathTemplate, flags: u32 },
    Read { fd: Slot, len: u32 },
    Stat { dir: u32, path: PathTemplate },
    ReadDir { dir: Slot },
    /// Run a slice exported by the module (by function index) with the given inputs.
    Slice { func: u32, inputs: SliceInputs },
}

/// One node of an intent graph as the app declares or sees it.
pub struct IntentNode {
    pub id: IntentId,
    pub op: OpTemplate,
    pub effect: EffectClass,
    pub reads: ReadSet,
    pub writes: WriteSet,
    /// App-supplied prior in [0, 1], fixed-point (0..=65535). The kernel blends
    /// it with observed hit rate and may ignore it.
    pub confidence_hint: Option<u16>,
}

/// What triggers a prediction.
pub enum Trigger {
    AppStart,
    Input { class: InputClass },
    AfterIntent(IntentId),
    /// An app-defined named point (e.g. "document-opened").
    Named(&'static str),
}

pub enum Hint {
    /// The code region (function index range) is safe to speculate.
    /// Accepted only if the analyzer agrees.
    SafeToSpeculate { funcs: core::ops::Range<u32> },
    /// Never speculate this region, regardless of predictions.
    NeverSpeculate { funcs: core::ops::Range<u32> },
    /// After `after`, `next` is likely, with probability `p` (fixed-point).
    LikelyNext { after: IntentId, next: IntentId, p: u16 },
    /// Pre-warm lookups matching this path template (level A).
    Prewarm { dir: u32, path: PathTemplate },
}

pub struct Prediction { pub id: IntentId, pub confidence: u16, pub state: PredictionState }
pub enum PredictionState { Proposed, Running, Parked, Committed, Aborted }
```

## Functions (SDK surface)

```rust
/// Declare an intent node. Returns its id, or an error if the declaration
/// conflicts with the analyzer's classification.
pub fn declare_intent(node: &IntentNode) -> Result<IntentId, Errno>;

/// Attach a hint. Returns `Ok(HintStatus::Accepted | Ignored(reason))`.
pub fn hint(h: &Hint) -> Result<HintStatus, Errno>;

/// Raise a named trigger, e.g. after the app has opened a document.
pub fn trigger(t: &Trigger) -> Result<(), Errno>;

/// Query current predictions for a trigger. Results are filled into `out`;
/// the call returns how many entries were written.
pub fn query_predictions(t: &Trigger, out: &mut [Prediction]) -> Result<usize, Errno>;

/// Speculation statistics for this app (hits, aborts, wasted CPU-µs).
pub fn stats() -> Result<SpecStats, Errno>;
```

## WASM import names

Imports live in the module `jako_intent`. All pointers point into the caller's linear memory, and every function returns an `errno: i32`.

| Import | Signature (wasm) |
|---|---|
| `declare_intent` | `(node_ptr: i32, node_len: i32, out_id: i32) -> i32` |
| `hint` | `(hint_ptr: i32, hint_len: i32, out_status: i32) -> i32` |
| `trigger` | `(trig_ptr: i32, trig_len: i32) -> i32` |
| `query_predictions` | `(trig_ptr: i32, trig_len: i32, out_ptr: i32, out_cap: i32, out_n: i32) -> i32` |
| `stats` | `(out_ptr: i32) -> i32` |

Structures are encoded in a fixed little-endian layout defined in `jako-abi`, versioned by a leading `u16`.

## Example

```rust
use jako_intent_api::*;

// On startup: tell Jako that the most recently opened note is usually opened next.
let open_last = declare_intent(&IntentNode {
    id: IntentId(0),
    op: OpTemplate::PathOpen { dir: NOTES_DIR, path: "<mru>.md".into(), flags: READ },
    effect: EffectClass::ReadOnly,
    reads: ReadSet::new(),
    writes: WriteSet::new(),
    confidence_hint: Some(52_000), // ~0.8
})?;
hint(&Hint::LikelyNext { after: IntentId::APP_START, next: open_last, p: 52_000 })?;

// Rendering uses the clock only for a "last opened" label; staleness is fine.
// (Declared via the node's EffectClass::Volatile { tolerance: ClockSkewMicros(1_000_000) }.)
```

## Open questions
- Should `PathTemplate` be a string grammar or structured segments? Leaning towards structured segments.
- Hint authentication: can a library inside an app set hints for the whole app? Probably yes, since it's the same domain.
- ~~Should apps be able to observe *why* a branch aborted?~~ Decided in ADR-0026: apps can read per-app counters by coarse class (`Stale`, `Mismatch`, `Budget`, `Policy`). Per-branch detail needs a debug capability.
