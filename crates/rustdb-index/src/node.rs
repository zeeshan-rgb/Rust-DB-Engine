//! One B+Tree node: the layout of an Index page (docs/phase5/INDEX_DESIGN.md §5).
//!
//! Content of an Index page (offsets from the start of the content, little-endian):
//!
//! | offset | size | field                                                       |
//! |--------|------|-------------------------------------------------------------|
//! | 0      | 1    | kind: 1 leaf, 2 internal                                    |
//! | 1      | 1    | reserved, zero                                              |
//! | 2      | 2    | entry count n                                               |
//! | 4      | 4    | owner: the index id                                         |
//! | 8      | 4    | leaf: next leaf (0 = last); internal: leftmost child         |
//! | 12     | 2    | data start: lowest offset used by entry data                |
//! | 14     | 2    | level: 0 for leaves, parent = child + 1                     |
//! | 16     | 2×n  | offsets of the entries, in key order                        |
//!
//! Entry data fills the space from `data start` to the end of the content exactly
//! (a node is always written whole and compact):
//! - leaf entry: `u16 length ‖ bytes`
//! - internal entry: `u16 length ‖ separator ‖ child u32`; the child holds the entries
//!   at or above the separator and below the next one.
//!
//! The space between the offsets and `data start` is zero.

use rustdb_common::{Error, Result};
use rustdb_storage::{PageId, PAGE_CONTENT_SIZE};

/// Longest entry (decision D6: a 990-byte key plus a 10-byte row id). With it, four
/// entries always fit on one page, which splitting needs.
pub const MAX_ENTRY_SIZE: usize = 1000;

/// Deepest tree accepted: far more than any file can need (each level at least
/// doubles the entries), and a bound on recursion when a damaged page claims more.
pub const MAX_LEVEL: u16 = 32;

const HEADER_SIZE: usize = 16;
const KIND_LEAF: u8 = 1;
const KIND_INTERNAL: u8 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Node {
    Leaf {
        next: Option<PageId>,
        entries: Vec<Vec<u8>>,
    },
    Internal {
        level: u16,
        first: PageId,
        entries: Vec<(Vec<u8>, PageId)>,
    },
}

impl Node {
    pub(crate) fn empty_leaf() -> Node {
        Node::Leaf {
            next: None,
            entries: Vec::new(),
        }
    }

    pub(crate) fn level(&self) -> u16 {
        match self {
            Node::Leaf { .. } => 0,
            Node::Internal { level, .. } => *level,
        }
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Node::Leaf { entries, .. } => entries.len(),
            Node::Internal { entries, .. } => entries.len(),
        }
    }

    /// Bytes one leaf entry takes: its offset, length and bytes.
    pub(crate) fn leaf_entry_size(entry: &[u8]) -> usize {
        2 + 2 + entry.len()
    }

    /// Bytes one internal entry takes: offset, length, separator and child.
    pub(crate) fn internal_entry_size(separator: &[u8]) -> usize {
        2 + 2 + separator.len() + 4
    }

    pub(crate) fn size(&self) -> usize {
        HEADER_SIZE
            + match self {
                Node::Leaf { entries, .. } => {
                    entries.iter().map(|e| Node::leaf_entry_size(e)).sum()
                }
                Node::Internal { entries, .. } => entries
                    .iter()
                    .map(|(s, _)| Node::internal_entry_size(s))
                    .sum::<usize>(),
            }
    }

    pub(crate) fn fits(&self) -> bool {
        self.size() <= PAGE_CONTENT_SIZE
    }

    /// Splits a node that no longer fits into a left node, the separator for the
    /// parent and a right node, near the middle by bytes. A leaf keeps its separator
    /// (the right node's first entry); an internal node hands its middle entry up,
    /// and that entry's child becomes the right node's leftmost child.
    ///
    /// The left leaf's `next` is left as it was; the caller links it to the right node.
    pub(crate) fn split(self) -> (Node, Vec<u8>, Node) {
        match self {
            Node::Leaf { next, mut entries } => {
                let sizes: Vec<usize> = entries.iter().map(|e| Node::leaf_entry_size(e)).collect();
                let m = middle(&sizes, 1, entries.len() - 1);
                let right = entries.split_off(m);
                let separator = right[0].clone();
                (
                    Node::Leaf { next, entries },
                    separator,
                    Node::Leaf {
                        next,
                        entries: right,
                    },
                )
            }
            Node::Internal {
                level,
                first,
                mut entries,
            } => {
                let sizes: Vec<usize> = entries
                    .iter()
                    .map(|(s, _)| Node::internal_entry_size(s))
                    .collect();
                let m = middle(&sizes, 1, entries.len() - 2);
                let mut right = entries.split_off(m);
                let (separator, right_first) = right.remove(0);
                (
                    Node::Internal {
                        level,
                        first,
                        entries,
                    },
                    separator,
                    Node::Internal {
                        level,
                        first: right_first,
                        entries: right,
                    },
                )
            }
        }
    }

    /// Writes the node into a page's content. The node must fit.
    pub(crate) fn encode(&self, owner: u32, content: &mut [u8]) {
        assert!(self.fits(), "node of {} bytes does not fit", self.size());
        content.fill(0);
        let (kind, link) = match self {
            Node::Leaf { next, .. } => (KIND_LEAF, next.map_or(0, |p| p.0)),
            Node::Internal { first, .. } => (KIND_INTERNAL, first.0),
        };
        content[0] = kind;
        put_u16(content, 2, self.len() as u16);
        put_u32(content, 4, owner);
        put_u32(content, 8, link);
        put_u16(content, 14, self.level());
        let mut end = PAGE_CONTENT_SIZE;
        let mut put = |i: usize, bytes: &[u8], child: Option<PageId>| {
            let size = 2 + bytes.len() + if child.is_some() { 4 } else { 0 };
            let at = end - size;
            put_u16(content, at, bytes.len() as u16);
            content[at + 2..at + 2 + bytes.len()].copy_from_slice(bytes);
            if let Some(c) = child {
                put_u32(content, at + 2 + bytes.len(), c.0);
            }
            put_u16(content, HEADER_SIZE + 2 * i, at as u16);
            end = at;
        };
        match self {
            Node::Leaf { entries, .. } => {
                for (i, e) in entries.iter().enumerate() {
                    put(i, e, None);
                }
            }
            Node::Internal { entries, .. } => {
                for (i, (s, c)) in entries.iter().enumerate() {
                    put(i, s, Some(*c));
                }
            }
        }
        put_u16(content, 12, end as u16);
    }

    /// Reads a node from a page's content, checking all of it. Any fault is `Corrupt`.
    pub(crate) fn decode(content: &[u8], owner: u32, page: PageId) -> Result<Node> {
        let bad = |why: String| Error::Corrupt(format!("index {owner}, page {page}: {why}"));
        let kind = content[0];
        if kind != KIND_LEAF && kind != KIND_INTERNAL {
            return Err(bad(format!("unknown node kind {kind}")));
        }
        if content[1] != 0 {
            return Err(bad("reserved byte is not zero".into()));
        }
        let stored_owner = get_u32(content, 4);
        if stored_owner != owner {
            return Err(bad(format!("page belongs to index {stored_owner}")));
        }
        let count = get_u16(content, 2) as usize;
        let link = get_u32(content, 8);
        let data_start = get_u16(content, 12) as usize;
        let level = get_u16(content, 14);
        let offsets_end = HEADER_SIZE + 2 * count;
        if offsets_end > data_start || data_start > PAGE_CONTENT_SIZE {
            return Err(bad(format!(
                "{count} entries and data start {data_start} do not fit the page"
            )));
        }
        if content[offsets_end..data_start].iter().any(|&b| b != 0) {
            return Err(bad("free space is not zero".into()));
        }
        let leaf = kind == KIND_LEAF;
        if leaf && level != 0 {
            return Err(bad(format!("leaf at level {level}")));
        }
        if !leaf && (level == 0 || level > MAX_LEVEL) {
            return Err(bad(format!("internal node at level {level}")));
        }
        if !leaf && link == 0 {
            return Err(bad("internal node has no leftmost child".into()));
        }
        let child_size = if leaf { 0 } else { 4 };
        let mut spans = Vec::with_capacity(count);
        let mut raw = Vec::with_capacity(count);
        for i in 0..count {
            let at = get_u16(content, HEADER_SIZE + 2 * i) as usize;
            if at < data_start || at + 2 > PAGE_CONTENT_SIZE {
                return Err(bad(format!("entry {i} starts outside the entry area")));
            }
            let len = get_u16(content, at) as usize;
            if len == 0 || len > MAX_ENTRY_SIZE {
                return Err(bad(format!("entry {i} has length {len}")));
            }
            let end = at + 2 + len + child_size;
            if end > PAGE_CONTENT_SIZE {
                return Err(bad(format!("entry {i} runs past the end of the page")));
            }
            spans.push((at, end));
            let child = (!leaf).then(|| get_u32(content, at + 2 + len));
            raw.push((&content[at + 2..at + 2 + len], child));
        }
        spans.sort_unstable();
        let mut expected = data_start;
        for (at, end) in spans {
            if at != expected {
                return Err(bad("entries overlap or leave gaps".into()));
            }
            expected = end;
        }
        if expected != PAGE_CONTENT_SIZE {
            return Err(bad("entries overlap or leave gaps".into()));
        }
        for i in 1..raw.len() {
            if raw[i - 1].0 >= raw[i].0 {
                return Err(bad(format!("entries {} and {i} are out of order", i - 1)));
            }
        }
        if leaf {
            Ok(Node::Leaf {
                next: (link != 0).then_some(PageId(link)),
                entries: raw.into_iter().map(|(e, _)| e.to_vec()).collect(),
            })
        } else {
            let mut entries = Vec::with_capacity(count);
            for (i, (s, c)) in raw.into_iter().enumerate() {
                let c = c.expect("internal entries have a child");
                if c == 0 {
                    return Err(bad(format!("entry {i} has child page 0")));
                }
                entries.push((s.to_vec(), PageId(c)));
            }
            Ok(Node::Internal {
                level,
                first: PageId(link),
                entries,
            })
        }
    }
}

/// Where to split entries of the given sizes: the first index at which the left part
/// holds at least half the bytes, kept within `lo..=hi`.
fn middle(sizes: &[usize], lo: usize, hi: usize) -> usize {
    let half = sizes.iter().sum::<usize>() / 2;
    let mut acc = 0;
    let mut m = sizes.len();
    for (i, s) in sizes.iter().enumerate() {
        if acc >= half {
            m = i;
            break;
        }
        acc += s;
    }
    m.clamp(lo, hi)
}

fn get_u16(buf: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([buf[at], buf[at + 1]])
}

fn put_u16(buf: &mut [u8], at: usize, v: u16) {
    buf[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

fn get_u32(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
}

fn put_u32(buf: &mut [u8], at: usize, v: u32) {
    buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(node: &Node) -> Node {
        let mut content = vec![0u8; PAGE_CONTENT_SIZE];
        node.encode(7, &mut content);
        Node::decode(&content, 7, PageId(3)).unwrap()
    }

    fn leaf(entries: &[&[u8]]) -> Node {
        Node::Leaf {
            next: Some(PageId(9)),
            entries: entries.iter().map(|e| e.to_vec()).collect(),
        }
    }

    #[test]
    fn nodes_round_trip() {
        assert_eq!(round_trip(&Node::empty_leaf()), Node::empty_leaf());
        let l = leaf(&[b"a", b"b\0", b"c"]);
        assert_eq!(round_trip(&l), l);
        let i = Node::Internal {
            level: 2,
            first: PageId(4),
            entries: vec![(b"m".to_vec(), PageId(5)), (b"t".to_vec(), PageId(6))],
        };
        assert_eq!(round_trip(&i), i);
    }

    #[test]
    fn documented_layout() {
        let mut c = vec![0u8; PAGE_CONTENT_SIZE];
        leaf(&[b"ab", b"c"]).encode(0x0102_0304, &mut c);
        assert_eq!(c[0], 1);
        assert_eq!(get_u16(&c, 2), 2);
        assert_eq!(get_u32(&c, 4), 0x0102_0304);
        assert_eq!(get_u32(&c, 8), 9);
        // Entry 0 ("ab") is written last in the content, entry 1 before it.
        assert_eq!(get_u16(&c, 16) as usize, PAGE_CONTENT_SIZE - 4);
        assert_eq!(&c[PAGE_CONTENT_SIZE - 4..], &[2, 0, b'a', b'b']);
        assert_eq!(get_u16(&c, 18) as usize, PAGE_CONTENT_SIZE - 7);
        assert_eq!(get_u16(&c, 12) as usize, PAGE_CONTENT_SIZE - 7);
    }

    #[test]
    fn four_largest_entries_fit_and_splits_keep_both_sides_filled() {
        let big = |c: u8| vec![c; MAX_ENTRY_SIZE];
        let four = Node::Leaf {
            next: None,
            entries: (0..4).map(big).collect(),
        };
        assert!(four.fits());
        let internal = Node::Internal {
            level: 1,
            first: PageId(1),
            entries: (0..4).map(|c| (big(c), PageId(2))).collect(),
        };
        assert!(internal.fits());
        let mut five = internal.clone();
        if let Node::Internal { entries, .. } = &mut five {
            entries.push((big(9), PageId(3)));
        }
        assert!(!five.fits());
        let (l, sep, r) = five.split();
        assert!(l.fits() && r.fits() && l.len() >= 1 && r.len() >= 1);
        assert_eq!(l.len() + r.len(), 4);
        assert!(sep.iter().all(|&b| b == sep[0]));
    }

    #[test]
    fn split_is_near_the_middle_by_bytes() {
        let mut entries: Vec<Vec<u8>> = (0..10u8).map(|i| vec![i; 10]).collect();
        entries.push(vec![200; 900]);
        let (l, sep, r) = Node::Leaf {
            next: None,
            entries,
        }
        .split();
        // The last entry is as big as all others together.
        assert_eq!((l.len(), r.len()), (10, 1));
        assert_eq!(sep, vec![200; 900]);
    }

    fn damaged(f: impl FnOnce(&mut [u8])) -> String {
        let mut c = vec![0u8; PAGE_CONTENT_SIZE];
        leaf(&[b"a", b"b", b"c"]).encode(7, &mut c);
        f(&mut c);
        let err = Node::decode(&c, 7, PageId(3)).unwrap_err();
        assert!(matches!(err, Error::Corrupt(_)), "{err}");
        err.to_string()
    }

    #[test]
    fn damage_is_corrupt() {
        assert!(damaged(|c| c[0] = 3).contains("unknown node kind 3"));
        assert!(damaged(|c| c[1] = 1).contains("reserved byte"));
        assert!(damaged(|c| put_u32(c, 4, 8)).contains("belongs to index 8"));
        assert!(damaged(|c| put_u16(c, 14, 1)).contains("leaf at level 1"));
        assert!(damaged(|c| put_u16(c, 2, 2040)).contains("do not fit"));
        assert!(damaged(|c| c[30] = 1).contains("free space"));
        // Swap the offsets of entries 0 and 1: keys out of order.
        let msg = damaged(|c| {
            let (a, b) = (get_u16(c, 16), get_u16(c, 18));
            put_u16(c, 16, b);
            put_u16(c, 18, a);
        });
        assert!(msg.contains("out of order"), "{msg}");
        // Point entry 1 at entry 0: overlap.
        let msg = damaged(|c| {
            let a = get_u16(c, 16);
            put_u16(c, 18, a);
        });
        assert!(msg.contains("overlap"), "{msg}");
        let msg = damaged(|c| {
            let at = get_u16(c, 16) as usize;
            put_u16(c, at, 0);
        });
        assert!(msg.contains("length 0"), "{msg}");
        let msg = damaged(|c| put_u16(c, 16, PAGE_CONTENT_SIZE as u16 - 1));
        assert!(msg.contains("outside the entry area"), "{msg}");
    }

    #[test]
    fn internal_damage_is_corrupt() {
        let mut c = vec![0u8; PAGE_CONTENT_SIZE];
        Node::Internal {
            level: 1,
            first: PageId(4),
            entries: vec![(b"m".to_vec(), PageId(5))],
        }
        .encode(7, &mut c);
        let mut no_first = c.clone();
        put_u32(&mut no_first, 8, 0);
        assert!(Node::decode(&no_first, 7, PageId(3)).is_err());
        let mut too_deep = c.clone();
        put_u16(&mut too_deep, 14, MAX_LEVEL + 1);
        assert!(Node::decode(&too_deep, 7, PageId(3)).is_err());
        let mut child_zero = c;
        let at = get_u16(&child_zero, 16) as usize;
        put_u32(&mut child_zero, at + 3, 0);
        let err = Node::decode(&child_zero, 7, PageId(3)).unwrap_err();
        assert!(err.to_string().contains("child page 0"), "{err}");
    }
}
