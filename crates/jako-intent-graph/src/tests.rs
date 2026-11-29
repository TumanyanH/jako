// SPDX-License-Identifier: GPL-2.0-only
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

extern crate std;

use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;

use super::*;

fn sample() -> IntentGraph {
    let mut g = IntentGraph::new(AppId::from_name("jdocs"));
    for (op, path) in [
        (OpKind::Open, "/home/<user>/.config/jdocs/config.toml"),
        (OpKind::ReadDir, "/home/<user>/notes"),
        (OpKind::Open, "/home/<user>/notes/<date>.md"),
        (OpKind::Write, "/home/<user>/notes/<date>.md"),
    ] {
        g.nodes.push(Node {
            op,
            class: op.default_class(),
            path: path.to_string(),
            weight: 3,
        });
    }
    g.roots = vec![
        Root {
            trigger: Trigger::AppStart,
            node: NodeId(0),
            weight: 30,
        },
        Root {
            trigger: Trigger::Input(7),
            node: NodeId(2),
            weight: 5,
        },
    ];
    g.edges = vec![
        Edge {
            from: NodeId(0),
            to: NodeId(1),
            weight: 28,
        },
        Edge {
            from: NodeId(1),
            to: NodeId(2),
            weight: 20,
        },
        Edge {
            from: NodeId(1),
            to: NodeId(3),
            weight: 2,
        },
    ];
    g.edges2 = vec![Edge2 {
        prev: NodeId(0),
        cur: NodeId(1),
        next: NodeId(2),
        weight: 19,
    }];
    g
}

fn encode(g: &IntentGraph) -> Vec<u8> {
    let mut out = Vec::new();
    g.encode(&Limits::default(), &mut out).unwrap();
    out
}

/// Re-stamps the CRC so a mutation reaches the structural checks.
fn fix_crc(bytes: &mut [u8]) {
    let crc = crc32(&bytes[HEADER_LEN..]);
    bytes[12..16].copy_from_slice(&crc.to_le_bytes());
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

#[test]
fn crc_check_value() {
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    assert_eq!(crc32(b""), 0);
}

#[test]
fn round_trip() {
    let g = sample();
    let bytes = encode(&g);
    assert_eq!(bytes.len(), g.encoded_len().unwrap());
    assert_eq!(&bytes[..4], b"JKIG");
    let back = IntentGraph::decode(&bytes, &Limits::default()).unwrap();
    assert_eq!(back, g);
}

#[test]
fn empty_round_trip() {
    let g = IntentGraph::new(AppId(42));
    let back = IntentGraph::decode(&encode(&g), &Limits::default()).unwrap();
    assert_eq!(back, g);
}

#[test]
fn lookups() {
    let g = sample();
    assert_eq!(g.successors(NodeId(1)).len(), 2);
    assert_eq!(g.successors(NodeId(2)).len(), 0);
    assert_eq!(g.successors2(NodeId(0), NodeId(1))[0].next, NodeId(2));
    assert_eq!(g.roots_of(Trigger::AppStart)[0].node, NodeId(0));
    assert!(g.roots_of(Trigger::IdleResume).is_empty());
}

#[test]
fn every_truncation_is_rejected() {
    let bytes = encode(&sample());
    for len in 0..bytes.len() {
        assert!(IntentGraph::decode(&bytes[..len], &Limits::default()).is_err());
    }
}

#[test]
fn every_bit_flip_is_rejected() {
    let bytes = encode(&sample());
    for i in 0..bytes.len() {
        for bit in 0..8 {
            let mut b = bytes.clone();
            b[i] ^= 1 << bit;
            assert!(
                IntentGraph::decode(&b, &Limits::default()).is_err(),
                "flip at {i}.{bit} accepted"
            );
        }
    }
}

#[test]
fn random_mutations_never_panic() {
    // With the CRC re-stamped, the structural checks must hold alone.
    let bytes = encode(&sample());
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..20_000 {
        let mut b = bytes.clone();
        for _ in 0..1 + rng.next() % 4 {
            let i = HEADER_LEN + (rng.next() as usize) % (b.len() - HEADER_LEN);
            b[i] = rng.next() as u8;
        }
        fix_crc(&mut b);
        if let Ok(g) = IntentGraph::decode(&b, &Limits::default()) {
            g.validate(&Limits::default()).unwrap();
        }
    }
}

#[test]
fn huge_counts_fail_before_allocating() {
    let mut b = encode(&IntentGraph::new(AppId(1)));
    // n_edges = u32::MAX - 1, below no limit but far beyond the input.
    let limits = Limits {
        max_edges: u32::MAX,
        ..Limits::default()
    };
    b[HEADER_LEN + 16..HEADER_LEN + 20].copy_from_slice(&(u32::MAX - 1).to_le_bytes());
    fix_crc(&mut b);
    assert_eq!(
        IntentGraph::decode(&b, &limits),
        Err(DecodeError::Truncated)
    );
    assert_eq!(
        IntentGraph::decode(&b, &Limits::default()),
        Err(DecodeError::TooLarge)
    );
}

#[test]
fn class_cannot_be_cheaper_than_kind() {
    let mut g = sample();
    g.nodes[3].class = OpClass::ReadOnly; // a Write
    assert_eq!(
        g.validate(&Limits::default()),
        Err(GraphError::ClassTooCheap)
    );
    let mut out = Vec::new();
    assert_eq!(
        g.encode(&Limits::default(), &mut out),
        Err(EncodeError::Invalid(GraphError::ClassTooCheap))
    );
    // And a crafted encoding of it does not decode.
    let mut b = encode(&sample());
    let class_at = b.len() - 16 - 3 * 12 - 2 * 12 - (8 + g.nodes[3].path.len()) + 1;
    assert_eq!(b[class_at], OpClass::EffectfulSkip as u8);
    b[class_at] = OpClass::ReadOnly as u8;
    fix_crc(&mut b);
    assert_eq!(
        IntentGraph::decode(&b, &Limits::default()),
        Err(DecodeError::Invalid(GraphError::ClassTooCheap))
    );
}

#[test]
fn non_canonical_and_dangling_are_rejected() {
    let mut g = sample();
    g.edges.swap(0, 1);
    assert_eq!(
        g.validate(&Limits::default()),
        Err(GraphError::NotCanonical)
    );
    g.canonicalize();
    g.validate(&Limits::default()).unwrap();

    let mut g = sample();
    g.edges[0].to = NodeId(99);
    assert_eq!(g.validate(&Limits::default()), Err(GraphError::BadNode));

    let mut g = sample();
    g.edges.push(g.edges[2]);
    assert_eq!(
        g.validate(&Limits::default()),
        Err(GraphError::NotCanonical)
    );

    let mut g = sample();
    g.roots[0].weight = 0;
    assert_eq!(g.validate(&Limits::default()), Err(GraphError::ZeroWeight));
}

#[test]
fn limits_are_enforced() {
    let g = sample();
    let bytes = encode(&g);
    let tight = Limits {
        max_nodes: 3,
        ..Limits::default()
    };
    assert_eq!(
        IntentGraph::decode(&bytes, &tight),
        Err(DecodeError::TooLarge)
    );
    let tiny = Limits {
        max_bytes: bytes.len() as u32 - 1,
        ..Limits::default()
    };
    assert_eq!(
        IntentGraph::decode(&bytes, &tiny),
        Err(DecodeError::TooLarge)
    );
    let mut out = Vec::new();
    assert_eq!(g.encode(&tiny, &mut out), Err(EncodeError::TooLarge));
}

#[test]
fn enums_round_trip() {
    for k in OpKind::ALL {
        assert_eq!(OpKind::from_u8(k as u8), Some(k));
        assert_eq!(OpKind::from_name(k.name()), Some(k));
    }
    assert_eq!(OpKind::from_u8(0), None);
    for t in [Trigger::AppStart, Trigger::IdleResume, Trigger::Input(513)] {
        let (k, c) = t.to_parts();
        assert_eq!(Trigger::from_parts(k, c), Some(t));
    }
    assert_eq!(Trigger::from_parts(0, 1), None);
    assert!(Trigger::AppStart.key() < Trigger::Input(0).key());
}
