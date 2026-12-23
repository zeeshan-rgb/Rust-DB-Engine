//! B+Tree tests: basic operations, a model test against `BTreeSet`, bulk build,
//! freeing, restarts and damage.

use std::collections::BTreeSet;

use rustdb_common::Error;
use rustdb_storage::{BufferPool, PageId, PageType};

use crate::node::{Node, MAX_ENTRY_SIZE};
use crate::testutil::{Rng, TempDir};
use crate::tree::{BTree, KeyBound, RangeCursor};

fn pool(dir: &TempDir, capacity: usize) -> BufferPool {
    BufferPool::create(dir.file("t.rdb"), capacity).unwrap()
}

fn all(tree: &BTree, pool: &mut BufferPool) -> Vec<Vec<u8>> {
    range(tree, pool, KeyBound::Unbounded, KeyBound::Unbounded)
}

/// More entries than any test inserts: a cursor returning this many is looping.
const CURSOR_LIMIT: usize = 20_000;

fn range(tree: &BTree, pool: &mut BufferPool, lo: KeyBound, hi: KeyBound) -> Vec<Vec<u8>> {
    let forwards = read_all(tree.range(lo.clone(), hi.clone()), pool);
    let mut backwards = read_all(tree.range(lo, hi).backwards(), pool);
    backwards.reverse();
    assert_eq!(forwards, backwards, "the two directions differ");
    forwards
}

fn read_all(mut c: RangeCursor, pool: &mut BufferPool) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(e) = c.next(pool).unwrap() {
        out.push(e);
        assert!(out.len() <= CURSOR_LIMIT, "the cursor does not end");
    }
    out
}

/// An entry `n` bytes long whose first bytes are the big-endian `k`.
fn entry(k: u32, n: usize) -> Vec<u8> {
    let mut e = k.to_be_bytes().to_vec();
    e.resize(n.max(4), b'.');
    e
}

fn node(pool: &mut BufferPool, tree: &BTree, page: PageId) -> Node {
    pool.read(page, |p| Node::decode(p.content(), tree.owner(), page))
        .unwrap()
        .unwrap()
}

fn rewrite(pool: &mut BufferPool, page: PageId, owner: u32, node: &Node) {
    pool.write(page, |p| node.encode(owner, p.content_mut()))
        .unwrap();
}

/// Pages from the root down the leftmost children, root first.
fn leftmost_path(pool: &mut BufferPool, tree: &BTree) -> Vec<PageId> {
    let mut pages = vec![tree.root()];
    while let Node::Internal { first, .. } = node(pool, tree, *pages.last().unwrap()) {
        pages.push(first);
    }
    pages
}

#[test]
fn empty_tree() {
    let dir = TempDir::new();
    let mut pool = pool(&dir, 16);
    let tree = BTree::create(&mut pool, 1).unwrap();
    assert!(!tree.contains(&mut pool, b"a").unwrap());
    assert!(!tree.delete(&mut pool, b"a").unwrap());
    assert!(all(&tree, &mut pool).is_empty());
    let stats = tree.check(&mut pool).unwrap();
    assert_eq!(
        (stats.levels, stats.pages, stats.leaves, stats.entries),
        (1, 1, 1, 0)
    );
}

#[test]
fn insert_contains_delete() {
    let dir = TempDir::new();
    let mut pool = pool(&dir, 16);
    let tree = BTree::create(&mut pool, 1).unwrap();
    for e in [b"m".as_slice(), b"a", b"z", b"ab"] {
        assert!(tree.insert(&mut pool, e).unwrap());
    }
    assert!(!tree.insert(&mut pool, b"a").unwrap(), "already there");
    assert!(tree.contains(&mut pool, b"ab").unwrap());
    assert!(!tree.contains(&mut pool, b"b").unwrap());
    assert_eq!(
        all(&tree, &mut pool),
        [b"a".to_vec(), b"ab".to_vec(), b"m".to_vec(), b"z".to_vec()]
    );
    assert!(tree.delete(&mut pool, b"m").unwrap());
    assert!(!tree.delete(&mut pool, b"m").unwrap());
    assert_eq!(tree.check(&mut pool).unwrap().entries, 3);
}

#[test]
fn entry_sizes_are_checked() {
    let dir = TempDir::new();
    let mut pool = pool(&dir, 16);
    let tree = BTree::create(&mut pool, 1).unwrap();
    assert!(tree.insert(&mut pool, &vec![7; MAX_ENTRY_SIZE]).unwrap());
    for bad in [vec![], vec![7; MAX_ENTRY_SIZE + 1]] {
        let err = tree.insert(&mut pool, &bad).unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{err}");
    }
    let err = BTree::build(&mut pool, 2, vec![vec![]]).unwrap_err();
    assert!(err.to_string().contains("1 to 1000 bytes"), "{err}");
}

#[test]
fn many_large_entries_grow_the_tree_and_the_root_stays() {
    let dir = TempDir::new();
    let mut pool = pool(&dir, 8);
    let tree = BTree::create(&mut pool, 3).unwrap();
    let root = tree.root();
    // About four entries per page: 400 entries need 4 levels.
    let mut expected = Vec::new();
    for k in 0..400u32 {
        let k = (k * 7919) % 400; // not in order
        let e = entry(k, MAX_ENTRY_SIZE);
        assert!(tree.insert(&mut pool, &e).unwrap());
        expected.push(e);
    }
    expected.sort();
    assert_eq!(tree.root(), root);
    let stats = tree.check(&mut pool).unwrap();
    assert_eq!(stats.entries, 400);
    assert!(stats.levels >= 4, "{stats:?}");
    assert_eq!(all(&tree, &mut pool), expected);
}

#[test]
fn ranges_compare_with_the_start_of_each_entry() {
    let dir = TempDir::new();
    let mut pool = pool(&dir, 16);
    let tree = BTree::create(&mut pool, 1).unwrap();
    // Keys 1..=5, each with three "row ids" after it.
    for k in 1..=5u8 {
        for r in 0..3u8 {
            tree.insert(&mut pool, &[k, 0xEE, r]).unwrap();
        }
    }
    let keys = |v: Vec<Vec<u8>>| v.iter().map(|e| e[0]).collect::<Vec<u8>>();
    let r = |lo, hi, pool: &mut BufferPool| keys(range(&tree, pool, lo, hi));
    use KeyBound::*;
    // = 3
    assert_eq!(
        r(Included(vec![3]), Included(vec![3]), &mut pool),
        [3, 3, 3]
    );
    // > 3, >= 3, < 3, <= 3
    assert_eq!(
        r(Excluded(vec![3]), Unbounded, &mut pool),
        [4, 4, 4, 5, 5, 5]
    );
    assert_eq!(r(Included(vec![3]), Unbounded, &mut pool).len(), 9);
    assert_eq!(
        r(Unbounded, Excluded(vec![3]), &mut pool),
        [1, 1, 1, 2, 2, 2]
    );
    assert_eq!(r(Unbounded, Included(vec![3]), &mut pool).len(), 9);
    // Empty ranges.
    assert!(r(Excluded(vec![5]), Unbounded, &mut pool).is_empty());
    assert!(r(Included(vec![4]), Excluded(vec![4]), &mut pool).is_empty());
    assert!(r(Included(vec![9]), Unbounded, &mut pool).is_empty());
    // A bound longer than the key: [3, 0xEE, 1] includes exactly that entry.
    assert_eq!(
        range(
            &tree,
            &mut pool,
            Included(vec![3, 0xEE, 1]),
            Included(vec![3, 0xEE, 1])
        ),
        [vec![3, 0xEE, 1]]
    );
}

#[test]
fn cursor_continues_after_the_tree_changes() {
    let dir = TempDir::new();
    let mut pool = pool(&dir, 8);
    let tree = BTree::create(&mut pool, 1).unwrap();
    for k in 0..100u32 {
        tree.insert(&mut pool, &entry(k * 2, 500)).unwrap();
    }
    let mut c = tree.range(KeyBound::Unbounded, KeyBound::Unbounded);
    let mut seen = Vec::new();
    for _ in 0..10 {
        seen.push(c.next(&mut pool).unwrap().unwrap());
    }
    // Split every page by adding entries in between, and delete some ahead.
    for k in 0..100u32 {
        tree.insert(&mut pool, &entry(k * 2 + 1, 500)).unwrap();
    }
    for k in 50..60u32 {
        tree.delete(&mut pool, &entry(k * 2, 500)).unwrap();
    }
    while let Some(e) = c.next(&mut pool).unwrap() {
        seen.push(e);
        assert!(seen.len() <= CURSOR_LIMIT, "the cursor does not end");
    }
    // Strictly increasing, nothing lost that was there all along.
    assert!(seen.windows(2).all(|w| w[0] < w[1]));
    for k in (0..100u32).filter(|k| !(50..60).contains(k)) {
        assert!(seen.contains(&entry(k * 2, 500)), "{k}");
    }
}

#[test]
fn backwards_cursor_continues_after_the_tree_changes() {
    let dir = TempDir::new();
    let mut pool = pool(&dir, 8);
    let tree = BTree::create(&mut pool, 1).unwrap();
    for k in 0..100u32 {
        tree.insert(&mut pool, &entry(k * 2, 500)).unwrap();
    }
    let unbounded = || tree.range(KeyBound::Unbounded, KeyBound::Unbounded);
    let mut c = unbounded().backwards();
    let mut seen: Vec<_> = (0..10)
        .map(|_| c.next(&mut pool).unwrap().unwrap())
        .collect();
    for k in 0..100u32 {
        tree.insert(&mut pool, &entry(k * 2 + 1, 500)).unwrap();
    }
    for k in 30..50u32 {
        tree.delete(&mut pool, &entry(k * 2, 500)).unwrap();
        tree.delete(&mut pool, &entry(k * 2 + 1, 500)).unwrap(); // leaves empty leaves
    }
    while let Some(e) = c.next(&mut pool).unwrap() {
        seen.push(e);
        assert!(seen.len() <= CURSOR_LIMIT, "the cursor does not end");
    }
    assert!(seen.windows(2).all(|w| w[0] > w[1]));
    for k in (0..100u32).filter(|k| !(30..50).contains(k)) {
        assert!(seen.contains(&entry(k * 2, 500)), "{k}");
    }
}

/// The model's view of a range, written independently of the tree's code.
fn in_model_range(e: &[u8], lo: &KeyBound, hi: &KeyBound) -> bool {
    let lo_ok = match lo {
        KeyBound::Unbounded => true,
        KeyBound::Included(b) => e >= b.as_slice(),
        KeyBound::Excluded(b) => e > b.as_slice() && !e.starts_with(b),
    };
    let hi_ok = match hi {
        KeyBound::Unbounded => true,
        KeyBound::Included(b) => e <= b.as_slice() || e.starts_with(b),
        KeyBound::Excluded(b) => e < b.as_slice(),
    };
    lo_ok && hi_ok
}

fn random_entry(rng: &mut Rng) -> Vec<u8> {
    // Few distinct first bytes, so prefixes repeat; lengths from 1 to the maximum.
    let len = match rng.below(4) {
        0 => 1 + rng.below(4) as usize,
        1 | 2 => 1 + rng.below(MAX_ENTRY_SIZE as u64) as usize,
        _ => 1 + rng.below(40) as usize,
    };
    (0..len)
        .map(|_| b"abc\0\xFF"[rng.below(5) as usize])
        .collect()
}

fn random_bound(rng: &mut Rng) -> KeyBound {
    let b: Vec<u8> = (0..1 + rng.below(3))
        .map(|_| b"abc\0\xFF"[rng.below(5) as usize])
        .collect();
    match rng.below(3) {
        0 => KeyBound::Unbounded,
        1 => KeyBound::Included(b),
        _ => KeyBound::Excluded(b),
    }
}

#[test]
fn random_operations_match_a_btreeset() {
    for seed in 1..=4u64 {
        let dir = TempDir::new();
        let path = dir.file("t.rdb");
        let mut pool = BufferPool::create(&path, 6).unwrap();
        let tree = BTree::create(&mut pool, 9).unwrap();
        let mut model: BTreeSet<Vec<u8>> = BTreeSet::new();
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut levels_seen = 0;
        for step in 0..3000 {
            match rng.below(10) {
                0..=4 => {
                    let e = random_entry(&mut rng);
                    assert_eq!(
                        tree.insert(&mut pool, &e).unwrap(),
                        model.insert(e),
                        "seed {seed} step {step}"
                    );
                }
                5..=6 => {
                    // Delete an existing entry most of the time.
                    let e = if !model.is_empty() && rng.below(4) > 0 {
                        let i = rng.below(model.len() as u64) as usize;
                        model.iter().nth(i).unwrap().clone()
                    } else {
                        random_entry(&mut rng)
                    };
                    assert_eq!(tree.delete(&mut pool, &e).unwrap(), model.remove(&e));
                }
                7 => {
                    let e = random_entry(&mut rng);
                    assert_eq!(tree.contains(&mut pool, &e).unwrap(), model.contains(&e));
                }
                _ => {
                    let (lo, hi) = (random_bound(&mut rng), random_bound(&mut rng));
                    let expected: Vec<Vec<u8>> = model
                        .iter()
                        .filter(|e| in_model_range(e, &lo, &hi))
                        .cloned()
                        .collect();
                    assert_eq!(
                        range(&tree, &mut pool, lo.clone(), hi.clone()),
                        expected,
                        "seed {seed} step {step}: {lo:?} {hi:?}"
                    );
                }
            }
            if step % 250 == 249 {
                let stats = tree.check(&mut pool).unwrap();
                assert_eq!(stats.entries, model.len() as u64);
                levels_seen = levels_seen.max(stats.levels);
            }
            if step == 1500 {
                pool.close().unwrap();
                pool = BufferPool::open(&path, 6).unwrap();
            }
        }
        assert_eq!(
            all(&tree, &mut pool),
            model.iter().cloned().collect::<Vec<_>>()
        );
        assert!(levels_seen >= 3, "seed {seed}: only {levels_seen} levels");
    }
}

#[test]
fn deleting_everything_leaves_a_valid_tree_that_fills_again() {
    let dir = TempDir::new();
    let mut pool = pool(&dir, 8);
    let tree = BTree::create(&mut pool, 1).unwrap();
    for k in 0..300u32 {
        tree.insert(&mut pool, &entry(k, 300)).unwrap();
    }
    let before = tree.check(&mut pool).unwrap();
    for k in 0..300u32 {
        assert!(tree.delete(&mut pool, &entry(k, 300)).unwrap());
    }
    let empty = tree.check(&mut pool).unwrap();
    // No merging (decision D7): the pages stay, empty.
    assert_eq!((empty.entries, empty.pages), (0, before.pages));
    assert!(all(&tree, &mut pool).is_empty());
    for k in (0..300u32).rev() {
        tree.insert(&mut pool, &entry(k, 300)).unwrap();
    }
    assert_eq!(tree.check(&mut pool).unwrap().entries, 300);
}

#[test]
fn bulk_build_equals_inserting_one_by_one() {
    for (count, len) in [
        (0, 10),
        (1, 10),
        (300, 10),
        (3000, 30),
        (500, MAX_ENTRY_SIZE),
    ] {
        let dir = TempDir::new();
        let mut pool = pool(&dir, 16);
        let entries: Vec<Vec<u8>> = (0..count).map(|k| entry(k, len)).collect();
        let built = BTree::build(&mut pool, 4, entries.clone()).unwrap();
        let stats = built.check(&mut pool).unwrap();
        assert_eq!(stats.entries, count as u64);
        assert_eq!(all(&built, &mut pool), entries, "{count} x {len}");
        let one_by_one = BTree::create(&mut pool, 5).unwrap();
        for e in &entries {
            one_by_one.insert(&mut pool, e).unwrap();
        }
        let slow = one_by_one.check(&mut pool).unwrap();
        assert!(
            stats.pages <= slow.pages,
            "{count} x {len}: built {stats:?}, inserted {slow:?}"
        );
        // The built tree takes changes like any other.
        built.insert(&mut pool, &entry(count / 2, len - 1)).unwrap();
        built.delete(&mut pool, &entry(0, len)).unwrap();
        assert_eq!(
            built.check(&mut pool).unwrap().entries,
            (count as u64).max(1)
        );
    }
}

#[test]
fn bulk_build_refuses_unsorted_or_repeated_entries() {
    let dir = TempDir::new();
    let mut pool = pool(&dir, 16);
    let pages = pool.page_count();
    for bad in [
        vec![b"b".to_vec(), b"a".to_vec()],
        vec![b"a".to_vec(), b"a".to_vec()],
    ] {
        let err = BTree::build(&mut pool, 1, bad).unwrap_err();
        assert!(err.to_string().contains("sorted and unique"), "{err}");
    }
    assert_eq!(pool.page_count(), pages, "nothing allocated");
}

#[test]
fn free_all_returns_every_page() {
    let dir = TempDir::new();
    let mut pool = pool(&dir, 8);
    let tree = BTree::create(&mut pool, 1).unwrap();
    for k in 0..200u32 {
        tree.insert(&mut pool, &entry(k, 600)).unwrap();
    }
    let pages = tree.check(&mut pool).unwrap().pages;
    tree.free_all(&mut pool).unwrap();
    let report = pool.verify().unwrap();
    assert_eq!(report.free_list_length, pages);
    assert_eq!(report.pages_by_type.get(&PageType::Index), None);
}

#[test]
fn trees_survive_a_restart() {
    let dir = TempDir::new();
    let path = dir.file("t.rdb");
    let mut pool = BufferPool::create(&path, 8).unwrap();
    let tree = BTree::create(&mut pool, 6).unwrap();
    for k in 0..200u32 {
        tree.insert(&mut pool, &entry(k, 200)).unwrap();
    }
    let (owner, root) = (tree.owner(), tree.root());
    pool.close().unwrap();
    let mut pool = BufferPool::open(&path, 8).unwrap();
    let tree = BTree::open(owner, root);
    assert_eq!(tree.check(&mut pool).unwrap().entries, 200);
    assert!(tree.contains(&mut pool, &entry(123, 200)).unwrap());
}

// ----- damage -----

/// A tree of at least three levels, with its leftmost path.
fn deep_tree(pool: &mut BufferPool) -> (BTree, Vec<PageId>) {
    let tree = BTree::create(pool, 7).unwrap();
    for k in 0..120u32 {
        tree.insert(pool, &entry(k, MAX_ENTRY_SIZE)).unwrap();
    }
    let path = leftmost_path(pool, &tree);
    assert!(path.len() >= 3);
    (tree, path)
}

fn assert_corrupt(result: rustdb_common::Result<impl std::fmt::Debug>, text: &str) {
    let err = result.unwrap_err();
    assert!(matches!(err, Error::Corrupt(_)), "{err}");
    assert!(
        err.to_string().contains(text),
        "expected '{text}' in: {err}"
    );
}

#[test]
fn a_child_at_the_wrong_level_is_corrupt() {
    let dir = TempDir::new();
    let mut pool = pool(&dir, 16);
    let (tree, path) = deep_tree(&mut pool);
    // Root's leftmost child now skips a level: points at a leaf.
    let mut root = node(&mut pool, &tree, path[0]);
    if let Node::Internal { first, .. } = &mut root {
        *first = *path.last().unwrap();
    }
    rewrite(&mut pool, path[0], 7, &root);
    assert_corrupt(tree.check(&mut pool), "is at level 0, but its parent");
    assert_corrupt(
        tree.contains(&mut pool, &entry(0, MAX_ENTRY_SIZE)),
        "is at level 0",
    );
}

#[test]
fn a_loop_or_wrong_link_in_the_leaf_chain_is_corrupt() {
    let dir = TempDir::new();
    let mut pool = pool(&dir, 16);
    let (tree, path) = deep_tree(&mut pool);
    let first_leaf = *path.last().unwrap();
    let mut leaf = node(&mut pool, &tree, first_leaf);
    if let Node::Leaf { next, .. } = &mut leaf {
        *next = Some(first_leaf);
    }
    rewrite(&mut pool, first_leaf, 7, &leaf);
    assert_corrupt(tree.check(&mut pool), "links to");
}

#[test]
fn an_entry_outside_its_parents_range_is_corrupt() {
    let dir = TempDir::new();
    let mut pool = pool(&dir, 16);
    let (tree, path) = deep_tree(&mut pool);
    let first_leaf = *path.last().unwrap();
    let mut leaf = node(&mut pool, &tree, first_leaf);
    if let Node::Leaf { entries, .. } = &mut leaf {
        *entries.last_mut().unwrap() = vec![0xFF; 10];
    }
    rewrite(&mut pool, first_leaf, 7, &leaf);
    assert_corrupt(tree.check(&mut pool), "outside the range");
}

#[test]
fn pages_of_another_kind_or_owner_are_corrupt() {
    let dir = TempDir::new();
    let mut pool = pool(&dir, 16);
    let (tree, path) = deep_tree(&mut pool);
    let other = BTree::create(&mut pool, 8).unwrap();
    let table_page = pool.allocate(PageType::Table).unwrap();
    let free_page = pool.allocate(PageType::Index).unwrap();
    pool.free(free_page).unwrap();
    let original = node(&mut pool, &tree, path[0]);
    for (child, text) in [
        (other.root(), "belongs to index 8"),
        (table_page, "not an Index page"),
        (free_page, "is free"),
        (PageId(pool.page_count() + 5), "not a data page"),
    ] {
        let mut root = original.clone();
        if let Node::Internal { first, .. } = &mut root {
            *first = child;
        }
        rewrite(&mut pool, path[0], 7, &root);
        assert_corrupt(tree.check(&mut pool), text);
        assert_corrupt(tree.contains(&mut pool, b"\0"), text);
    }
}

#[test]
fn a_flipped_byte_in_a_node_is_found() {
    let dir = TempDir::new();
    let mut pool = pool(&dir, 16);
    let (tree, path) = deep_tree(&mut pool);
    // Change the level field of the middle node directly.
    pool.write(path[1], |p| p.content_mut()[14] ^= 0x01)
        .unwrap();
    assert!(matches!(
        tree.check(&mut pool).unwrap_err(),
        Error::Corrupt(_)
    ));
}
