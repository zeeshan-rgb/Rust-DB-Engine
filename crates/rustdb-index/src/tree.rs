//! The B+Tree: a sorted set of byte entries stored on Index pages
//! (docs/phase5/INDEX_DESIGN.md §6).
//!
//! The tree knows nothing about tables or values. Its caller (the catalog, Phase 5
//! step 2) makes every entry unique by putting the row id after the key (decision
//! D4), so "set of byte strings" is all the tree needs to be.
//!
//! Rules kept by every operation:
//! - each node fits one page; entries are 1 to [`MAX_ENTRY_SIZE`] bytes;
//! - in an internal node, child *i* holds entries at or above separator *i* and below
//!   separator *i+1*; the leftmost child holds those below the first separator;
//! - all leaves are at level 0 and linked left to right through `next`;
//! - **the root page never moves**: when it splits, its halves move to two new pages
//!   and the root becomes their parent, so the caller stores the root once;
//! - deleting only removes the entry; nodes are never merged (decision D7). An empty
//!   leaf stays in the tree and takes later entries in its range.
//!
//! Every page change goes through the BufferPool. A split writes several pages; they
//! are part of the caller's transaction (Phase 6), so a crash keeps all or none.

use std::cmp::Ordering;
use std::collections::{HashSet, VecDeque};

use rustdb_common::{Error, Result};
use rustdb_storage::{BufferPool, PageId, PageType, PAGE_CONTENT_SIZE};

use crate::node::{Node, MAX_ENTRY_SIZE, MAX_LEVEL};

/// How full [`BTree::build`] makes each page, in bytes: 90%, leaving room for later
/// inserts before the first splits.
const BUILD_FILL: usize = PAGE_CONTENT_SIZE * 9 / 10;

/// One end of a range for [`BTree::range`]. A bound is compared with the *start* of
/// each entry: `Included(k)` takes every entry that begins with `k`, so a key bound
/// works on entries that carry a row id after the key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyBound {
    Unbounded,
    Included(Vec<u8>),
    Excluded(Vec<u8>),
}

/// Counts from [`BTree::check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TreeStats {
    /// Levels including the leaves (1 for a tree that is a single leaf).
    pub levels: u16,
    pub pages: u32,
    pub leaves: u32,
    pub entries: u64,
}

/// A B+Tree identified by its owner (the index id written in each of its pages) and
/// its root page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BTree {
    owner: u32,
    root: PageId,
}

/// One step down from a node: (page, node, index of the child taken: 0 is the
/// leftmost child, i is the child of separator i-1).
type Path = Vec<(PageId, Node, usize)>;

impl BTree {
    /// Creates an empty tree (one empty leaf, which is the root).
    pub fn create(pool: &mut BufferPool, owner: u32) -> Result<BTree> {
        let root = pool.allocate(PageType::Index)?;
        let tree = BTree { owner, root };
        tree.write_node(pool, root, &Node::empty_leaf())?;
        Ok(tree)
    }

    /// A tree created earlier, from its owner and root page.
    pub fn open(owner: u32, root: PageId) -> BTree {
        BTree { owner, root }
    }

    pub fn owner(&self) -> u32 {
        self.owner
    }

    pub fn root(&self) -> PageId {
        self.root
    }

    /// Whether `entry` is in the tree.
    pub fn contains(&self, pool: &mut BufferPool, entry: &[u8]) -> Result<bool> {
        let (_, leaf) = self.descend(pool, |s| s <= entry, None)?;
        Ok(leaf_entries(&leaf)
            .binary_search_by(|e| e.as_slice().cmp(entry))
            .is_ok())
    }

    /// Adds `entry`. Returns `false` (and changes nothing) if it is already there.
    pub fn insert(&self, pool: &mut BufferPool, entry: &[u8]) -> Result<bool> {
        check_entry(entry)?;
        let mut path = Path::new();
        let (page, mut leaf) = self.descend(pool, |s| s <= entry, Some(&mut path))?;
        let Node::Leaf { entries, .. } = &mut leaf else {
            unreachable!("descend ends at a leaf")
        };
        match entries.binary_search_by(|e| e.as_slice().cmp(entry)) {
            Ok(_) => return Ok(false),
            Err(pos) => entries.insert(pos, entry.to_vec()),
        }
        self.store(pool, path, page, leaf)?;
        Ok(true)
    }

    /// Removes `entry`. Returns `false` if it was not there.
    pub fn delete(&self, pool: &mut BufferPool, entry: &[u8]) -> Result<bool> {
        let (page, mut leaf) = self.descend(pool, |s| s <= entry, None)?;
        let Node::Leaf { entries, .. } = &mut leaf else {
            unreachable!("descend ends at a leaf")
        };
        match entries.binary_search_by(|e| e.as_slice().cmp(entry)) {
            Ok(pos) => {
                entries.remove(pos);
                self.write_node(pool, page, &leaf)?;
                Ok(true)
            }
            Err(_) => Ok(false),
        }
    }

    /// A cursor over the entries between `lower` and `upper`, in order.
    pub fn range(&self, lower: KeyBound, upper: KeyBound) -> RangeCursor {
        RangeCursor {
            tree: *self,
            lower,
            upper,
            last: None,
            buffer: VecDeque::new(),
            done: false,
            backwards: false,
        }
    }

    /// Builds a new tree from entries that are already sorted and unique, filling
    /// pages to about 90% from left to right. Faster than inserting one by one, and
    /// the result is compact. If it fails part way, the pages it took are freed.
    pub fn build(pool: &mut BufferPool, owner: u32, entries: Vec<Vec<u8>>) -> Result<BTree> {
        for e in &entries {
            check_entry(e)?;
        }
        if let Some(i) = (1..entries.len()).find(|&i| entries[i - 1] >= entries[i]) {
            return Err(Error::InvalidInput(format!(
                "entries for an index build must be sorted and unique; entries {} and {i} are not",
                i - 1
            )));
        }
        let mut taken = Vec::new();
        let result = build_into(pool, owner, entries, &mut taken);
        if result.is_err() {
            for page in taken {
                let _ = pool.free(page);
            }
        }
        result
    }

    /// Checks the whole tree (§6 "Check"): every node, the order of all entries
    /// against their parents' separators, levels, the leaf chain, and that no page is
    /// used twice. Any fault is `Corrupt`.
    pub fn check(&self, pool: &mut BufferPool) -> Result<TreeStats> {
        let mut walk = Walk::default();
        let root = self.read_node(pool, self.root)?;
        let levels = root.level() + 1;
        self.walk(pool, self.root, root, None, None, &mut walk)?;
        for (i, (page, next)) in walk.leaves.iter().enumerate() {
            let expected = walk.leaves.get(i + 1).map(|(p, _)| *p);
            if *next != expected {
                return Err(self.corrupt(format!(
                    "leaf {page} links to {}, but the next leaf in key order is {}",
                    next.map_or(0, |p| p.0),
                    expected.map_or(0, |p| p.0)
                )));
            }
        }
        Ok(TreeStats {
            levels,
            pages: walk.pages.len() as u32,
            leaves: walk.leaves.len() as u32,
            entries: walk.entries,
        })
    }

    /// Frees every page of the tree, the root included. The tree must not be used
    /// afterwards.
    pub fn free_all(&self, pool: &mut BufferPool) -> Result<()> {
        for page in self.pages(pool)? {
            pool.free(page)?;
        }
        Ok(())
    }

    /// Every page of the tree, the root first. `Corrupt` if a page appears twice.
    pub fn pages(&self, pool: &mut BufferPool) -> Result<Vec<PageId>> {
        let mut pages = vec![self.root];
        let mut i = 0;
        while i < pages.len() {
            if pages.len() > pool.page_count() as usize {
                return Err(self.corrupt("the tree has more pages than the file".into()));
            }
            if let Node::Internal { first, entries, .. } = self.read_node(pool, pages[i])? {
                pages.push(first);
                pages.extend(entries.iter().map(|(_, c)| *c));
            }
            i += 1;
        }
        let unique: HashSet<PageId> = pages.iter().copied().collect();
        if unique.len() != pages.len() {
            return Err(self.corrupt("a page appears twice in the tree".into()));
        }
        Ok(pages)
    }

    // ----- internals -----

    /// Goes from the root to a leaf. In each internal node it takes the child of the
    /// last separator for which `go_right` is true (the leftmost child if none).
    /// `go_right` must be true for a prefix of the sorted separators.
    fn descend(
        &self,
        pool: &mut BufferPool,
        go_right: impl Fn(&[u8]) -> bool,
        mut path: Option<&mut Path>,
    ) -> Result<(PageId, Node)> {
        let mut page = self.root;
        let mut node = self.read_node(pool, page)?;
        loop {
            let (child, index) = match &node {
                Node::Leaf { .. } => return Ok((page, node)),
                Node::Internal { first, entries, .. } => {
                    let i = entries.partition_point(|(s, _)| go_right(s));
                    (if i == 0 { *first } else { entries[i - 1].1 }, i)
                }
            };
            let child_node = self.read_node(pool, child)?;
            if child_node.level() + 1 != node.level() {
                return Err(self.corrupt(format!(
                    "page {child} is at level {}, but its parent {page} is at level {}",
                    child_node.level(),
                    node.level()
                )));
            }
            if let Some(path) = path.as_deref_mut() {
                path.push((page, node, index));
            }
            page = child;
            node = child_node;
        }
    }

    /// Writes a changed node; splits it, and its parents as needed, if it no longer fits.
    fn store(&self, pool: &mut BufferPool, mut path: Path, page: PageId, node: Node) -> Result<()> {
        if node.fits() {
            return self.write_node(pool, page, &node);
        }
        let (mut left, separator, right) = node.split();
        if page == self.root {
            // The root stays where it is: both halves move to new pages.
            let level = left.level() + 1;
            if level > MAX_LEVEL {
                return Err(Error::InvalidInput("the index is too deep".into()));
            }
            let l = pool.allocate(PageType::Index)?;
            let r = pool.allocate(PageType::Index)?;
            link(&mut left, r);
            self.write_node(pool, l, &left)?;
            self.write_node(pool, r, &right)?;
            let root = Node::Internal {
                level,
                first: l,
                entries: vec![(separator, r)],
            };
            return self.write_node(pool, page, &root);
        }
        let r = pool.allocate(PageType::Index)?;
        link(&mut left, r);
        self.write_node(pool, page, &left)?;
        self.write_node(pool, r, &right)?;
        let (parent_page, mut parent, index) =
            path.pop().expect("a page below the root has a parent");
        let Node::Internal { entries, .. } = &mut parent else {
            unreachable!("parents are internal nodes")
        };
        entries.insert(index, (separator, r));
        self.store(pool, path, parent_page, parent)
    }

    fn walk(
        &self,
        pool: &mut BufferPool,
        page: PageId,
        node: Node,
        lo: Option<&[u8]>,
        hi: Option<&[u8]>,
        walk: &mut Walk,
    ) -> Result<()> {
        if !walk.pages.insert(page) {
            return Err(self.corrupt(format!("page {page} appears twice in the tree")));
        }
        let keys: Vec<&[u8]> = match &node {
            Node::Leaf { entries, .. } => entries.iter().map(|e| e.as_slice()).collect(),
            Node::Internal { entries, .. } => entries.iter().map(|(s, _)| s.as_slice()).collect(),
        };
        for k in &keys {
            if lo.is_some_and(|lo| *k < lo) || hi.is_some_and(|hi| *k >= hi) {
                return Err(self.corrupt(format!(
                    "page {page} holds an entry outside the range its parent gives it"
                )));
            }
        }
        match node {
            Node::Leaf { next, entries } => {
                walk.leaves.push((page, next));
                walk.entries += entries.len() as u64;
            }
            Node::Internal {
                level,
                first,
                entries,
            } => {
                let mut children = vec![(lo, first)];
                children.extend(entries.iter().map(|(s, c)| (Some(s.as_slice()), *c)));
                for (i, (child_lo, child)) in children.iter().enumerate() {
                    let child_hi = entries.get(i).map(|(s, _)| s.as_slice()).or(hi);
                    let child_node = self.read_node(pool, *child)?;
                    if child_node.level() + 1 != level {
                        return Err(self.corrupt(format!(
                            "page {child} is at level {}, but its parent {page} is at level {level}",
                            child_node.level()
                        )));
                    }
                    self.walk(pool, *child, child_node, *child_lo, child_hi, walk)?;
                }
            }
        }
        Ok(())
    }

    fn read_node(&self, pool: &mut BufferPool, page: PageId) -> Result<Node> {
        self.check_page_number(pool, page)?;
        let owner = self.owner;
        let result = pool.read(page, |p| {
            if p.page_type() != PageType::Index {
                return Err(Error::Corrupt(format!(
                    "index {owner}: page {page} is a {:?} page, not an Index page",
                    p.page_type()
                )));
            }
            Node::decode(p.content(), owner, page)
        });
        self.flatten(result)
    }

    fn write_node(&self, pool: &mut BufferPool, page: PageId, node: &Node) -> Result<()> {
        self.check_page_number(pool, page)?;
        let owner = self.owner;
        let result = pool.write(page, |p| {
            if p.page_type() != PageType::Index {
                return Err(Error::Corrupt(format!(
                    "index {owner}: page {page} is a {:?} page, not an Index page",
                    p.page_type()
                )));
            }
            node.encode(owner, p.content_mut());
            Ok(())
        });
        self.flatten(result)
    }

    fn check_page_number(&self, pool: &BufferPool, page: PageId) -> Result<()> {
        if page.0 == 0 || page.0 >= pool.page_count() {
            return Err(self.corrupt(format!(
                "page {page} is not a data page of this file ({} pages)",
                pool.page_count()
            )));
        }
        Ok(())
    }

    /// A page the pool refuses while following the tree (a free page) means the tree
    /// is damaged.
    fn flatten<R>(&self, result: Result<Result<R>>) -> Result<R> {
        match result {
            Ok(inner) => inner,
            Err(Error::InvalidInput(msg)) => Err(self.corrupt(msg)),
            Err(e) => Err(e),
        }
    }

    fn corrupt(&self, msg: String) -> Error {
        Error::Corrupt(format!("index {}: {msg}", self.owner))
    }
}

#[derive(Default)]
struct Walk {
    pages: HashSet<PageId>,
    /// Leaves in key order, with the `next` each one stores.
    leaves: Vec<(PageId, Option<PageId>)>,
    entries: u64,
}

/// After a split at `r` (the right half's new page): a left leaf links to the right
/// one. The right leaf already has the left's old `next` ([`Node::split`]).
fn link(left: &mut Node, r: PageId) {
    if let Node::Leaf { next, .. } = left {
        *next = Some(r);
    }
}

fn leaf_entries(node: &Node) -> &[Vec<u8>] {
    match node {
        Node::Leaf { entries, .. } => entries,
        Node::Internal { .. } => unreachable!("descend ends at a leaf"),
    }
}

fn check_entry(entry: &[u8]) -> Result<()> {
    if entry.is_empty() || entry.len() > MAX_ENTRY_SIZE {
        return Err(Error::InvalidInput(format!(
            "an index entry must be 1 to {MAX_ENTRY_SIZE} bytes, this one is {}",
            entry.len()
        )));
    }
    Ok(())
}

/// Compares the start of `entry` with `bound`: Equal when `entry` begins with `bound`.
fn prefix_cmp(entry: &[u8], bound: &[u8]) -> Ordering {
    let n = entry.len().min(bound.len());
    match entry[..n].cmp(&bound[..n]) {
        Ordering::Equal if entry.len() < bound.len() => Ordering::Less,
        o => o,
    }
}

/// Whether `entry` comes before the lower bound.
fn before_lower(lower: &KeyBound, entry: &[u8]) -> bool {
    match lower {
        KeyBound::Unbounded => false,
        KeyBound::Included(b) => prefix_cmp(entry, b) == Ordering::Less,
        KeyBound::Excluded(b) => prefix_cmp(entry, b) != Ordering::Greater,
    }
}

/// Whether `entry` comes after the upper bound.
fn past_upper(upper: &KeyBound, entry: &[u8]) -> bool {
    match upper {
        KeyBound::Unbounded => false,
        KeyBound::Included(b) => prefix_cmp(entry, b) == Ordering::Greater,
        KeyBound::Excluded(b) => prefix_cmp(entry, b) != Ordering::Less,
    }
}

fn build_into(
    pool: &mut BufferPool,
    owner: u32,
    entries: Vec<Vec<u8>>,
    taken: &mut Vec<PageId>,
) -> Result<BTree> {
    let root = pool.allocate(PageType::Index)?;
    taken.push(root);
    let tree = BTree { owner, root };

    // Leaves.
    let sizes: Vec<usize> = entries.iter().map(|e| Node::leaf_entry_size(e)).collect();
    let groups = pack(&sizes, 1, false);
    if groups.len() <= 1 {
        let node = Node::Leaf {
            next: None,
            entries,
        };
        tree.write_node(pool, root, &node)?;
        return Ok(tree);
    }
    let mut pages = Vec::with_capacity(groups.len());
    for _ in 0..groups.len() {
        let p = pool.allocate(PageType::Index)?;
        taken.push(p);
        pages.push(p);
    }
    // (smallest entry below the node, its page) for the level above.
    let mut children: Vec<(Vec<u8>, PageId)> = Vec::with_capacity(groups.len());
    let mut entries = entries.into_iter();
    for (i, &count) in groups.iter().enumerate() {
        let group: Vec<Vec<u8>> = entries.by_ref().take(count).collect();
        children.push((group[0].clone(), pages[i]));
        let node = Node::Leaf {
            next: pages.get(i + 1).copied(),
            entries: group,
        };
        tree.write_node(pool, pages[i], &node)?;
    }

    // Internal levels, until one node is left; it goes into the root page.
    let mut level = 1;
    loop {
        if level > MAX_LEVEL {
            return Err(Error::InvalidInput("the index is too deep".into()));
        }
        let sizes: Vec<usize> = children
            .iter()
            .map(|(s, _)| Node::internal_entry_size(s))
            .collect();
        let groups = pack(&sizes, 2, true);
        let mut nodes = Vec::with_capacity(groups.len());
        let mut rest = children.into_iter();
        for count in groups {
            let mut group: Vec<(Vec<u8>, PageId)> = rest.by_ref().take(count).collect();
            let (min, first) = group.remove(0);
            nodes.push((
                min,
                Node::Internal {
                    level,
                    first,
                    entries: group,
                },
            ));
        }
        if nodes.len() == 1 {
            let (_, node) = nodes.pop().expect("one node");
            tree.write_node(pool, root, &node)?;
            return Ok(tree);
        }
        children = Vec::with_capacity(nodes.len());
        for (min, node) in nodes {
            let p = pool.allocate(PageType::Index)?;
            taken.push(p);
            tree.write_node(pool, p, &node)?;
            children.push((min, p));
        }
        level += 1;
    }
}

/// Splits items of the given sizes into consecutive groups of at most `BUILD_FILL`
/// bytes (each with at least one item), returning the group lengths. Every group has
/// at least `min` items when there are that many in all: a short last group takes
/// items from the one before it.
///
/// With `first_is_free` (internal nodes), the first item of each group becomes the
/// node's leftmost child, which is stored in the header and takes no entry space.
fn pack(sizes: &[usize], min: usize, first_is_free: bool) -> Vec<usize> {
    let mut groups = Vec::new();
    let (mut count, mut bytes) = (0, 16);
    for &s in sizes {
        if count > 0 && bytes + s > BUILD_FILL {
            groups.push(count);
            (count, bytes) = (0, 16);
        }
        if !(count == 0 && first_is_free) {
            bytes += s;
        }
        count += 1;
    }
    if count > 0 {
        groups.push(count);
    }
    let n = groups.len();
    if n >= 2 && groups[n - 1] < min {
        let need = min - groups[n - 1];
        groups[n - 2] -= need;
        groups[n - 1] += need;
    }
    groups
}

/// Entries between two bounds, in order (from [`BTree::range`]).
///
/// It holds no page between calls. It reads one leaf at a time into a buffer; to go
/// on, it finds its place again from the last entry it returned, so the tree may be
/// changed between calls. There is no snapshot: an entry added ahead of
/// the cursor is returned if the cursor has not read its leaf yet, and an entry deleted
/// from a leaf already read can still be returned. Statements that write collect
/// their rows before writing.
///
/// [`RangeCursor::backwards`] gives the same entries from the last to the first. Leaves
/// link forwards only, so it finds each previous leaf from the root (Phase 8).
#[derive(Debug, Clone)]
pub struct RangeCursor {
    tree: BTree,
    lower: KeyBound,
    upper: KeyBound,
    /// Forwards: the last entry returned. Backwards: everything at or above this has
    /// been read.
    last: Option<Vec<u8>>,
    buffer: VecDeque<Vec<u8>>,
    done: bool,
    backwards: bool,
}

impl RangeCursor {
    /// The same range, from its last entry to its first. For a cursor not yet used.
    pub fn backwards(mut self) -> RangeCursor {
        self.backwards = true;
        self
    }

    /// The next entry, or `None` at the end of the range.
    pub fn next(&mut self, pool: &mut BufferPool) -> Result<Option<Vec<u8>>> {
        loop {
            if let Some(e) = self.buffer.pop_front() {
                let outside = if self.backwards {
                    before_lower(&self.lower, &e)
                } else {
                    past_upper(&self.upper, &e)
                };
                if outside {
                    self.done = true;
                    self.buffer.clear();
                    return Ok(None);
                }
                if !self.backwards {
                    self.last = Some(e.clone());
                }
                return Ok(Some(e));
            }
            if self.done {
                return Ok(None);
            }
            if self.backwards {
                self.fill_back(pool)?;
            } else {
                self.fill(pool)?;
            }
        }
    }

    /// Reads the entries before the cursor's place from the last leaf that has any.
    fn fill_back(&mut self, pool: &mut BufferPool) -> Result<()> {
        loop {
            let (limit, upper) = (self.last.take(), &self.upper);
            let still_ahead = |e: &[u8]| match &limit {
                Some(limit) => e < limit.as_slice(),
                None => !past_upper(upper, e),
            };
            let mut path = Path::new();
            let (_, node) = self.tree.descend(pool, still_ahead, Some(&mut path))?;
            // The leaf holds everything from its separator up; the next round looks
            // below it. The separator gets smaller every round, so this ends.
            self.last = path.iter().rev().find_map(|(_, node, taken)| match node {
                Node::Internal { entries, .. } if *taken > 0 => Some(entries[*taken - 1].0.clone()),
                _ => None,
            });
            self.done = self.last.is_none();
            let Node::Leaf { mut entries, .. } = node else {
                unreachable!("descend ends at a leaf")
            };
            entries.truncate(entries.partition_point(|e| still_ahead(e)));
            self.buffer.extend(entries.into_iter().rev());
            if self.done || !self.buffer.is_empty() {
                return Ok(());
            }
        }
    }

    /// Reads the entries after the cursor's place from the first leaf that has any.
    fn fill(&mut self, pool: &mut BufferPool) -> Result<()> {
        let last = self.last.clone();
        let lower = self.lower.clone();
        let before = |e: &[u8]| match &last {
            Some(l) => e <= l.as_slice(),
            None => before_lower(&lower, e),
        };
        let (_, mut node) = self.tree.descend(pool, before, None)?;
        let mut leaves = 0u32;
        loop {
            let Node::Leaf { next, mut entries } = node else {
                return Err(self
                    .tree
                    .corrupt("the leaf chain reaches an internal node".into()));
            };
            let start = entries.partition_point(|e| before(e));
            if start < entries.len() {
                self.buffer.extend(entries.drain(start..));
                return Ok(());
            }
            let Some(next) = next else {
                self.done = true;
                return Ok(());
            };
            leaves += 1;
            if leaves > pool.page_count() {
                return Err(self.tree.corrupt("the leaf chain contains a loop".into()));
            }
            node = self.tree.read_node(pool, next)?;
        }
    }
}
