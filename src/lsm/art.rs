//! Copy-on-write Adaptive Radix Tree.
//!
//! Used as the MemTable index. Cloning is O(1): only the root `Arc` is copied and
//! every node below stays shared until a write touches it. The write path then
//! copies exactly the nodes on the descent path (and only the first time each is
//! touched), which gives snapshot isolation without per-node version bookkeeping.

use std::sync::Arc;

/// Number of compressed-path bytes stored inline in a node header.
///
/// Paths longer than this are *optimistic*: the tail is not verified during the
/// descent and correctness relies on the full-key comparison at the leaf.
const MAX_PREFIX: usize = 16;

/// Bytes reserved at the start of a leaf allocation for the key length.
const KEY_LEN_BYTES: usize = 4;

/// Compile-time proof that snapshots can be shipped across threads.
const fn assert_send_sync<T: Send + Sync>() {}
const _: () = assert_send_sync::<Art>();

// ── fixed-size helpers ────────────────────────────────────────────────────────
//
// These operate on `[u8; 16]`, so the compiler sees a constant trip count and
// lowers them to a single vector compare instead of a byte loop.

/// Copies up to 16 bytes of `src` into a zero-padded block.
#[inline]
fn load16(src: &[u8]) -> [u8; 16] {
    let mut buf = [0u8; MAX_PREFIX];
    let n = src.len().min(MAX_PREFIX);
    buf[..n].copy_from_slice(&src[..n]);
    buf
}

/// Index of the first differing byte of two 16-byte blocks, or 16 when equal.
#[inline]
fn mismatch16(a: [u8; MAX_PREFIX], b: [u8; MAX_PREFIX]) -> usize {
    // Little-endian load makes bit 0 the first byte, so `trailing_zeros` locates it.
    let x = u128::from_le_bytes(a) ^ u128::from_le_bytes(b);
    if x == 0 {
        MAX_PREFIX
    } else {
        (x.trailing_zeros() / 8) as usize
    }
}

/// Length of the longest common prefix of `a` and `b`, compared 16 bytes at a time.
#[inline]
fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut i = 0;
    while i + MAX_PREFIX <= n {
        let d = mismatch16(load16(&a[i..]), load16(&b[i..]));
        if d < MAX_PREFIX {
            return i + d;
        }
        i += MAX_PREFIX;
    }
    (i + mismatch16(load16(&a[i..n]), load16(&b[i..n]))).min(n)
}

/// Bitmask of the `count` occupied slots of a 16-way node.
#[inline]
fn valid_mask(count: usize) -> u16 {
    if count >= 16 {
        u16::MAX
    } else {
        (1u16 << count) - 1
    }
}

/// Bitmask of the slots whose key equals `byte`.
#[inline]
fn eq_mask16(keys: &[u8; 16], byte: u8) -> u16 {
    let mut mask = 0u16;
    for (i, &k) in keys.iter().enumerate() {
        mask |= ((k == byte) as u16) << i;
    }
    mask
}

/// Bitmask of the slots whose key is below `byte`.
#[inline]
fn lt_mask16(keys: &[u8; 16], byte: u8) -> u16 {
    let mut mask = 0u16;
    for (i, &k) in keys.iter().enumerate() {
        mask |= ((k < byte) as u16) << i;
    }
    mask
}

// ── leaf ──────────────────────────────────────────────────────────────────────

/// Key and value in a single allocation: `[key_len: u32 LE][key][value]`.
///
/// Storing the full key here means `get` ends in one `memcmp`, iteration hands out
/// borrowed keys without a reconstruction buffer, and inner-node prefixes may be
/// optimistic.
#[derive(Clone)]
struct Leaf(Arc<[u8]>);

impl Leaf {
    /// Allocates a leaf once: the chained iterator is exact-size, so `from_iter`
    /// reserves the final capacity up front.
    fn new(key: &[u8], value: &[u8]) -> Self {
        let len = (key.len() as u32).to_le_bytes();
        Leaf(Arc::from_iter(
            len.into_iter()
                .chain(key.iter().copied())
                .chain(value.iter().copied()),
        ))
    }

    /// Length of the stored key.
    #[inline]
    fn key_len(&self) -> usize {
        let mut raw = [0u8; KEY_LEN_BYTES];
        if let Some(head) = self.0.get(..KEY_LEN_BYTES) {
            raw.copy_from_slice(head);
        }
        u32::from_le_bytes(raw) as usize
    }

    /// The stored key.
    #[inline]
    fn key(&self) -> &[u8] {
        self.0
            .get(KEY_LEN_BYTES..KEY_LEN_BYTES + self.key_len())
            .unwrap_or(&[])
    }

    /// The stored value.
    #[inline]
    fn value(&self) -> &[u8] {
        self.0.get(KEY_LEN_BYTES + self.key_len()..).unwrap_or(&[])
    }

    /// Replaces the value. Rewrites the bytes in place when this leaf is uniquely
    /// owned and the length is unchanged, which is the common overwrite case.
    fn set_value(&mut self, key: &[u8], value: &[u8]) {
        let start = KEY_LEN_BYTES + key.len();
        if let Some(buf) = Arc::get_mut(&mut self.0)
            && let Some(dst) = buf.get_mut(start..)
            && dst.len() == value.len()
        {
            dst.copy_from_slice(value);
            return;
        }
        *self = Leaf::new(key, value);
    }
}

// ── nodes ─────────────────────────────────────────────────────────────────────

/// A subtree: either a leaf or one of the four inner node sizes.
#[derive(Clone)]
enum Node {
    Leaf(Leaf),
    Inner(Inner),
}

impl Node {
    /// Any leaf below this node whose key is the smallest; used to recover
    /// compressed-path bytes that were not stored inline.
    fn min_leaf(&self) -> Option<&Leaf> {
        match self {
            Node::Leaf(leaf) => Some(leaf),
            Node::Inner(inner) => inner.as_dyn().min_leaf(),
        }
    }
}

/// An inner node of one of the four capacities.
#[derive(Clone)]
enum Inner {
    N4(Arc<Node4>),
    N16(Arc<Node16>),
    N48(Arc<Node48>),
    N256(Arc<Node256>),
}

impl Inner {
    /// Shared view; never copies.
    #[inline]
    fn as_dyn(&self) -> &dyn InnerNode {
        match self {
            Inner::N4(n) => n.as_ref(),
            Inner::N16(n) => n.as_ref(),
            Inner::N48(n) => n.as_ref(),
            Inner::N256(n) => n.as_ref(),
        }
    }

    /// Unique view. Copies the node exactly once per transaction: afterwards the
    /// fork is the sole owner and `Arc::make_mut` hands back the same allocation.
    #[inline]
    fn as_dyn_mut(&mut self) -> &mut dyn InnerNode {
        match self {
            Inner::N4(n) => {
                let n: &mut Node4 = Arc::make_mut(n);
                n
            }
            Inner::N16(n) => {
                let n: &mut Node16 = Arc::make_mut(n);
                n
            }
            Inner::N48(n) => {
                let n: &mut Node48 = Arc::make_mut(n);
                n
            }
            Inner::N256(n) => {
                let n: &mut Node256 = Arc::make_mut(n);
                n
            }
        }
    }

    /// The full compressed path. Falls back to a descendant leaf when the path is
    /// longer than the inline prefix.
    fn path(&self, depth: usize) -> &[u8] {
        let hdr = self.as_dyn().header();
        let plen = hdr.prefix_len as usize;
        if plen <= MAX_PREFIX {
            return &hdr.prefix[..plen];
        }
        // Every key below shares the path, so any leaf carries the missing bytes.
        match self.as_dyn().min_leaf() {
            Some(leaf) => leaf.key().get(depth..depth + plen).unwrap_or(&hdr.prefix),
            None => &hdr.prefix,
        }
    }

    /// Replaces this node with the next larger kind.
    ///
    /// Children move out when this node is uniquely owned and are cloned straight
    /// into the larger node otherwise: one allocation either way.
    fn grow(&mut self) {
        match self {
            Inner::N4(node) => {
                let (hdr, keys, children) = match Arc::get_mut(node) {
                    Some(n) => (
                        std::mem::take(&mut n.hdr),
                        n.keys,
                        std::mem::take(&mut n.children),
                    ),
                    None => (node.hdr.clone(), node.keys, node.children.clone()),
                };
                let mut grown = Node16 {
                    hdr,
                    keys: [0; 16],
                    children: [const { None }; 16],
                };
                grown.keys[..4].copy_from_slice(&keys);
                for (dst, src) in grown.children.iter_mut().zip(children) {
                    *dst = src;
                }
                *self = Inner::N16(Arc::new(grown));
            }
            Inner::N16(node) => {
                let (hdr, keys, children) = match Arc::get_mut(node) {
                    Some(n) => (
                        std::mem::take(&mut n.hdr),
                        n.keys,
                        std::mem::take(&mut n.children),
                    ),
                    None => (node.hdr.clone(), node.keys, node.children.clone()),
                };
                let mut grown = Node48::new(hdr);
                for (slot, child) in children.into_iter().enumerate() {
                    if let Some(child) = child {
                        grown.index[keys[slot] as usize] = (slot + 1) as u8;
                        grown.children[slot] = Some(child);
                    }
                }
                *self = Inner::N48(Arc::new(grown));
            }
            Inner::N48(node) => {
                let (hdr, index, mut children) = match Arc::get_mut(node) {
                    Some(n) => (
                        std::mem::take(&mut n.hdr),
                        n.index,
                        std::mem::replace(&mut n.children, [const { None }; 48]),
                    ),
                    None => (node.hdr.clone(), node.index, node.children.clone()),
                };
                let mut grown = Node256::new(hdr);
                for (byte, &slot) in index.iter().enumerate() {
                    if slot != 0
                        && let Some(child) = children.get_mut(slot as usize - 1)
                    {
                        grown.children[byte] = child.take();
                    }
                }
                *self = Inner::N256(Arc::new(grown));
            }
            // Widest kind; a 256-way node never overflows.
            Inner::N256(_) => {}
        }
    }
}

/// State shared by every inner node kind.
#[derive(Clone, Default)]
struct Header {
    /// Full length of the compressed path, which may exceed [`MAX_PREFIX`].
    prefix_len: u32,
    /// Number of occupied child slots.
    count: u16,
    /// First [`MAX_PREFIX`] bytes of the compressed path.
    prefix: [u8; MAX_PREFIX],
    /// Value of the key that ends exactly at this node. Sorts before all children.
    terminal: Option<Leaf>,
}

impl Header {
    /// Header for a node whose compressed path is `prefix`.
    fn with_prefix(prefix: &[u8]) -> Self {
        Header {
            prefix_len: prefix.len() as u32,
            count: 0,
            prefix: load16(prefix),
            terminal: None,
        }
    }

    /// Whether the inline prefix bytes agree with `tail`. Bytes beyond
    /// [`MAX_PREFIX`] are not checked; the leaf comparison catches a mismatch.
    #[inline]
    fn optimistic_match(&self, tail: &[u8]) -> bool {
        let n = (self.prefix_len as usize).min(MAX_PREFIX).min(tail.len());
        mismatch16(load16(&self.prefix[..n]), load16(&tail[..n])) >= n
    }
}

/// Operations every inner node kind provides.
trait InnerNode {
    /// Shared header.
    fn header(&self) -> &Header;
    /// Mutable header.
    fn header_mut(&mut self) -> &mut Header;
    /// Child stored under `byte`.
    fn child(&self, byte: u8) -> Option<&Node>;
    /// Mutable slot of the child stored under `byte`.
    fn child_slot_mut(&mut self, byte: u8) -> Option<&mut Option<Node>>;
    /// Whether every slot is taken and the node must grow before another insert.
    fn is_full(&self) -> bool;
    /// Stores `child` under `byte`. The caller guarantees the node is not full.
    fn add_child(&mut self, byte: u8, child: Node);
    /// First occupied child at or after `cursor`, with the cursor to resume from.
    /// The cursor is a slot index for N4/N16 and a key byte for N48/N256.
    fn child_at(&self, cursor: u16) -> Option<(u16, &Node)>;

    /// Smallest leaf below this node, in iteration order.
    fn min_leaf(&self) -> Option<&Leaf> {
        if let Some(terminal) = self.header().terminal.as_ref() {
            return Some(terminal);
        }
        self.child_at(0).and_then(|(_, child)| child.min_leaf())
    }
}

/// Up to 4 children, keys kept sorted.
#[derive(Clone, Default)]
struct Node4 {
    hdr: Header,
    keys: [u8; 4],
    children: [Option<Node>; 4],
}

impl Node4 {
    /// Empty node with the given compressed path.
    fn with_prefix(prefix: &[u8]) -> Self {
        Node4 {
            hdr: Header::with_prefix(prefix),
            keys: [0; 4],
            children: Default::default(),
        }
    }
}

impl InnerNode for Node4 {
    fn header(&self) -> &Header {
        &self.hdr
    }

    fn header_mut(&mut self) -> &mut Header {
        &mut self.hdr
    }

    fn child(&self, byte: u8) -> Option<&Node> {
        let count = self.hdr.count as usize;
        self.keys
            .iter()
            .take(count)
            .position(|&k| k == byte)
            .and_then(|i| self.children.get(i))
            .and_then(|c| c.as_ref())
    }

    fn child_slot_mut(&mut self, byte: u8) -> Option<&mut Option<Node>> {
        let count = self.hdr.count as usize;
        let pos = self.keys.iter().take(count).position(|&k| k == byte)?;
        self.children.get_mut(pos).filter(|c| c.is_some())
    }

    fn is_full(&self) -> bool {
        self.hdr.count as usize >= 4
    }

    fn add_child(&mut self, byte: u8, child: Node) {
        let count = self.hdr.count as usize;
        if count >= 4 {
            return;
        }
        let mut pos = count;
        for i in 0..count {
            if self.keys[i] > byte {
                pos = i;
                break;
            }
        }
        for i in (pos..count).rev() {
            self.keys[i + 1] = self.keys[i];
            self.children[i + 1] = self.children[i].take();
        }
        self.keys[pos] = byte;
        self.children[pos] = Some(child);
        self.hdr.count += 1;
    }

    fn child_at(&self, cursor: u16) -> Option<(u16, &Node)> {
        let count = self.hdr.count as usize;
        self.children
            .iter()
            .enumerate()
            .take(count)
            .skip(cursor as usize)
            .find_map(|(i, c)| c.as_ref().map(|c| ((i + 1) as u16, c)))
    }
}

/// Up to 16 children, keys kept sorted.
#[derive(Clone, Default)]
struct Node16 {
    hdr: Header,
    keys: [u8; 16],
    children: [Option<Node>; 16],
}

impl InnerNode for Node16 {
    fn header(&self) -> &Header {
        &self.hdr
    }

    fn header_mut(&mut self) -> &mut Header {
        &mut self.hdr
    }

    fn child(&self, byte: u8) -> Option<&Node> {
        let mask = eq_mask16(&self.keys, byte) & valid_mask(self.hdr.count as usize);
        if mask == 0 {
            return None;
        }
        self.children
            .get(mask.trailing_zeros() as usize)
            .and_then(|c| c.as_ref())
    }

    fn child_slot_mut(&mut self, byte: u8) -> Option<&mut Option<Node>> {
        let mask = eq_mask16(&self.keys, byte) & valid_mask(self.hdr.count as usize);
        if mask == 0 {
            return None;
        }
        self.children
            .get_mut(mask.trailing_zeros() as usize)
            .filter(|c| c.is_some())
    }

    fn is_full(&self) -> bool {
        self.hdr.count as usize >= 16
    }

    fn add_child(&mut self, byte: u8, child: Node) {
        let count = self.hdr.count as usize;
        if count >= 16 {
            return;
        }
        // Keys are sorted, so the smaller-than set is a prefix and its size is the
        // insertion position.
        let pos = (lt_mask16(&self.keys, byte) & valid_mask(count)).count_ones() as usize;
        for i in (pos..count).rev() {
            self.keys[i + 1] = self.keys[i];
            self.children[i + 1] = self.children[i].take();
        }
        self.keys[pos] = byte;
        self.children[pos] = Some(child);
        self.hdr.count += 1;
    }

    fn child_at(&self, cursor: u16) -> Option<(u16, &Node)> {
        let count = self.hdr.count as usize;
        self.children
            .iter()
            .enumerate()
            .take(count)
            .skip(cursor as usize)
            .find_map(|(i, c)| c.as_ref().map(|c| ((i + 1) as u16, c)))
    }
}

/// Up to 48 children behind a 256-entry byte index; `index[b] == 0` means empty.
#[derive(Clone)]
struct Node48 {
    hdr: Header,
    index: [u8; 256],
    children: [Option<Node>; 48],
}

impl Node48 {
    /// Empty node with the given header.
    fn new(hdr: Header) -> Self {
        Node48 {
            hdr,
            index: [0; 256],
            children: [const { None }; 48],
        }
    }
}

impl InnerNode for Node48 {
    fn header(&self) -> &Header {
        &self.hdr
    }

    fn header_mut(&mut self) -> &mut Header {
        &mut self.hdr
    }

    fn child(&self, byte: u8) -> Option<&Node> {
        let slot = self.index[byte as usize] as usize;
        if slot == 0 {
            return None;
        }
        self.children.get(slot - 1).and_then(|c| c.as_ref())
    }

    fn child_slot_mut(&mut self, byte: u8) -> Option<&mut Option<Node>> {
        let slot = self.index[byte as usize] as usize;
        if slot == 0 {
            return None;
        }
        self.children.get_mut(slot - 1).filter(|c| c.is_some())
    }

    fn is_full(&self) -> bool {
        self.hdr.count as usize >= 48
    }

    fn add_child(&mut self, byte: u8, child: Node) {
        // Entries are never removed, so slots fill up densely from the front.
        let slot = self.hdr.count as usize;
        if slot >= 48 {
            return;
        }
        self.children[slot] = Some(child);
        self.index[byte as usize] = (slot + 1) as u8;
        self.hdr.count += 1;
    }

    fn child_at(&self, cursor: u16) -> Option<(u16, &Node)> {
        self.index
            .iter()
            .enumerate()
            .skip(cursor as usize)
            .find_map(|(byte, &slot)| {
                if slot == 0 {
                    return None;
                }
                self.children
                    .get(slot as usize - 1)
                    .and_then(|c| c.as_ref())
                    .map(|c| ((byte + 1) as u16, c))
            })
    }
}

/// One slot per key byte.
#[derive(Clone)]
struct Node256 {
    hdr: Header,
    children: [Option<Node>; 256],
}

impl Node256 {
    /// Empty node with the given header.
    fn new(hdr: Header) -> Self {
        Node256 {
            hdr,
            children: [const { None }; 256],
        }
    }
}

impl InnerNode for Node256 {
    fn header(&self) -> &Header {
        &self.hdr
    }

    fn header_mut(&mut self) -> &mut Header {
        &mut self.hdr
    }

    fn child(&self, byte: u8) -> Option<&Node> {
        self.children[byte as usize].as_ref()
    }

    fn child_slot_mut(&mut self, byte: u8) -> Option<&mut Option<Node>> {
        self.children.get_mut(byte as usize).filter(|c| c.is_some())
    }

    fn is_full(&self) -> bool {
        false
    }

    fn add_child(&mut self, byte: u8, child: Node) {
        if self.children[byte as usize].is_none() {
            self.hdr.count += 1;
        }
        self.children[byte as usize] = Some(child);
    }

    fn child_at(&self, cursor: u16) -> Option<(u16, &Node)> {
        self.children
            .iter()
            .enumerate()
            .skip(cursor as usize)
            .find_map(|(byte, c)| c.as_ref().map(|c| ((byte + 1) as u16, c)))
    }
}

// ── tree ──────────────────────────────────────────────────────────────────────

/// An ordered byte-string map with O(1) snapshots.
///
/// Iteration order is byte-wise lexicographic, identical to
/// `BTreeMap<Vec<u8>, Vec<u8>>`. A key may be a prefix of another key. There is no
/// removal: a tombstone is an insert of an empty value.
#[derive(Clone, Default)]
pub struct Art {
    root: Option<Node>,
    /// Number of distinct keys.
    len: usize,
    /// Bytes of keys plus values.
    size: usize,
}

impl Art {
    /// Creates an empty tree. Allocates nothing.
    pub fn new() -> Self {
        Art {
            root: None,
            len: 0,
            size: 0,
        }
    }

    /// Number of distinct keys.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the tree holds no keys.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Bytes of all keys plus all values. Drives the MemTable flush threshold.
    pub fn estimated_size(&self) -> usize {
        self.size
    }

    /// Looks up a single key.
    pub fn get(&self, key: &[u8]) -> Option<&[u8]> {
        let mut node = self.root.as_ref()?;
        let mut depth = 0usize;
        loop {
            match node {
                Node::Leaf(leaf) => {
                    return if leaf.key() == key {
                        Some(leaf.value())
                    } else {
                        None
                    };
                }
                Node::Inner(inner) => {
                    let hdr = inner.as_dyn().header();
                    let plen = hdr.prefix_len as usize;
                    // Every key below shares the whole path, so a shorter key misses.
                    if depth + plen > key.len() || !hdr.optimistic_match(&key[depth..]) {
                        return None;
                    }
                    depth += plen;
                    if depth == key.len() {
                        return match hdr.terminal {
                            // Full compare: the path may have been matched optimistically.
                            Some(ref t) if t.key() == key => Some(t.value()),
                            Some(_) | None => None,
                        };
                    }
                    node = inner.as_dyn().child(key[depth])?;
                    depth += 1;
                }
            }
        }
    }

    /// Inserts or replaces `key`. Returns `true` when an existing key was replaced.
    pub fn insert(&mut self, key: &[u8], value: &[u8]) -> bool {
        let mut slot = &mut self.root;
        let mut depth = 0usize;
        loop {
            // Decide with a shared borrow first: the mutation below needs the slot
            // back, and only the descent may keep borrowing it.
            let step = match *slot {
                None => Step::Store,
                Some(Node::Leaf(ref leaf)) => {
                    let existing = leaf.key();
                    if existing == key {
                        Step::Replace
                    } else {
                        let m = common_prefix_len(&existing[depth..], &key[depth..]);
                        Step::LeafSplit {
                            m,
                            old_byte: existing.get(depth + m).copied(),
                            new_byte: key.get(depth + m).copied(),
                        }
                    }
                }
                Some(Node::Inner(ref inner)) => {
                    let plen = inner.as_dyn().header().prefix_len as usize;
                    let path = inner.path(depth);
                    let m = common_prefix_len(path, &key[depth..]);
                    if m < plen {
                        let rest_len = plen - m - 1;
                        let kept = rest_len.min(MAX_PREFIX);
                        let mut rest = [0u8; MAX_PREFIX];
                        if let Some(src) = path.get(m + 1..m + 1 + kept) {
                            rest[..kept].copy_from_slice(src);
                        }
                        Step::PathSplit {
                            m,
                            pivot: path.get(m).copied().unwrap_or(0),
                            rest,
                            rest_len,
                            new_byte: key.get(depth + m).copied(),
                        }
                    } else if depth + plen == key.len() {
                        Step::Terminal
                    } else {
                        let byte = key[depth + plen];
                        if inner.as_dyn().child(byte).is_some() {
                            Step::Descend { plen, byte }
                        } else {
                            Step::Attach {
                                byte,
                                full: inner.as_dyn().is_full(),
                            }
                        }
                    }
                }
            };

            match step {
                Step::Store => {
                    *slot = Some(Node::Leaf(Leaf::new(key, value)));
                    self.len += 1;
                    self.size += key.len() + value.len();
                    return false;
                }
                Step::Replace => {
                    if let Some(Node::Leaf(leaf)) = slot.as_mut() {
                        let old = leaf.value().len();
                        leaf.set_value(key, value);
                        self.size = self.size + value.len() - old;
                    }
                    return true;
                }
                Step::LeafSplit {
                    m,
                    old_byte,
                    new_byte,
                } => {
                    // Two distinct keys below this slot: introduce a branch node.
                    let mut branch = Node4::with_prefix(&key[depth..depth + m]);
                    let fresh = Leaf::new(key, value);
                    if let Some(old) = slot.take() {
                        match (old_byte, new_byte) {
                            (Some(ob), Some(nb)) => {
                                branch.add_child(ob, old);
                                branch.add_child(nb, Node::Leaf(fresh));
                            }
                            (Some(ob), None) => {
                                branch.hdr.terminal = Some(fresh);
                                branch.add_child(ob, old);
                            }
                            (None, Some(nb)) => {
                                if let Node::Leaf(old) = old {
                                    branch.hdr.terminal = Some(old);
                                }
                                branch.add_child(nb, Node::Leaf(fresh));
                            }
                            // Both keys end here, so they are equal — handled above.
                            (None, None) => branch.hdr.terminal = Some(fresh),
                        }
                    }
                    *slot = Some(Node::Inner(Inner::N4(Arc::new(branch))));
                    self.len += 1;
                    self.size += key.len() + value.len();
                    return false;
                }
                Step::PathSplit {
                    m,
                    pivot,
                    rest,
                    rest_len,
                    new_byte,
                } => {
                    // The key leaves the compressed path after `m` bytes.
                    let mut branch = Node4::with_prefix(&key[depth..depth + m]);
                    let fresh = Leaf::new(key, value);
                    if let Some(mut old) = slot.take() {
                        if let Node::Inner(ref mut old_inner) = old {
                            let hdr = old_inner.as_dyn_mut().header_mut();
                            hdr.prefix_len = rest_len as u32;
                            hdr.prefix = rest;
                        }
                        branch.add_child(pivot, old);
                    }
                    match new_byte {
                        Some(nb) => branch.add_child(nb, Node::Leaf(fresh)),
                        None => branch.hdr.terminal = Some(fresh),
                    }
                    *slot = Some(Node::Inner(Inner::N4(Arc::new(branch))));
                    self.len += 1;
                    self.size += key.len() + value.len();
                    return false;
                }
                Step::Terminal => {
                    let mut replaced = false;
                    if let Some(Node::Inner(inner)) = slot.as_mut() {
                        let hdr = inner.as_dyn_mut().header_mut();
                        match hdr.terminal {
                            Some(ref mut old) => {
                                let previous = old.value().len();
                                old.set_value(key, value);
                                self.size = self.size + value.len() - previous;
                                replaced = true;
                            }
                            None => {
                                hdr.terminal = Some(Leaf::new(key, value));
                                self.len += 1;
                                self.size += key.len() + value.len();
                            }
                        }
                    }
                    return replaced;
                }
                Step::Attach { byte, full } => {
                    if let Some(Node::Inner(inner)) = slot.as_mut() {
                        // Grow before copying, so a shared node is cloned only once.
                        if full {
                            inner.grow();
                        }
                        inner
                            .as_dyn_mut()
                            .add_child(byte, Node::Leaf(Leaf::new(key, value)));
                        self.len += 1;
                        self.size += key.len() + value.len();
                    }
                    return false;
                }
                Step::Descend { plen, byte } => {
                    depth += plen + 1;
                    // Path-copies this node when it is still shared with a snapshot.
                    let next = match slot.as_mut() {
                        Some(Node::Inner(inner)) => inner.as_dyn_mut().child_slot_mut(byte),
                        Some(Node::Leaf(_)) | None => None,
                    };
                    match next {
                        Some(next) => slot = next,
                        // Unreachable: the child was just observed.
                        None => return false,
                    }
                }
            }
        }
    }

    /// Iterates over every entry whose key starts with `prefix`, in key order.
    pub fn scan<'a>(&'a self, prefix: &'a [u8]) -> Iter<'a> {
        let mut node = match self.root {
            Some(ref node) => node,
            None => return Iter::empty(),
        };
        let mut depth = 0usize;
        // Set once the descent skipped compressed-path bytes it could not verify.
        let mut optimistic = false;
        loop {
            match node {
                Node::Leaf(leaf) => {
                    return if leaf.key().starts_with(prefix) {
                        Iter::rooted(node, None)
                    } else {
                        Iter::empty()
                    };
                }
                Node::Inner(inner) => {
                    let hdr = inner.as_dyn().header();
                    let plen = hdr.prefix_len as usize;
                    let tail = &prefix[depth..];
                    let compared = plen.min(tail.len());
                    if !hdr.optimistic_match(tail) {
                        return Iter::empty();
                    }
                    if compared > MAX_PREFIX {
                        optimistic = true;
                    }
                    if tail.len() <= plen {
                        // The whole subtree shares the path, so one leaf settles it.
                        let check = if optimistic { Some(prefix) } else { None };
                        return Iter::rooted(node, check);
                    }
                    depth += plen;
                    match inner.as_dyn().child(prefix[depth]) {
                        Some(child) => {
                            node = child;
                            depth += 1;
                        }
                        None => return Iter::empty(),
                    }
                }
            }
        }
    }

    /// Iterates over all entries in key order.
    pub fn iter(&self) -> Iter<'_> {
        self.scan(&[])
    }
}

/// What [`Art::insert`] has to do at the current slot, decided under a shared
/// borrow so that the mutation afterwards can take the slot back.
enum Step {
    /// The slot is empty: store a new leaf.
    Store,
    /// A leaf with the same key is already here.
    Replace,
    /// A leaf with a different key is here; branch after `m` shared bytes.
    LeafSplit {
        m: usize,
        /// First unshared byte of the existing key, `None` when it ends there.
        old_byte: Option<u8>,
        /// First unshared byte of the new key, `None` when it ends there.
        new_byte: Option<u8>,
    },
    /// The key leaves the node's compressed path after `m` bytes.
    PathSplit {
        m: usize,
        /// Path byte that becomes the old node's slot in the new branch.
        pivot: u8,
        /// Inline prefix the old node keeps after the split.
        rest: [u8; MAX_PREFIX],
        /// Full length of the old node's remaining path.
        rest_len: usize,
        /// First byte of the new key past the split, `None` when it ends there.
        new_byte: Option<u8>,
    },
    /// The key ends exactly at this node.
    Terminal,
    /// No child under `byte` yet; grow the node first when `full`.
    Attach { byte: u8, full: bool },
    /// Continue into the existing child under `byte`.
    Descend { plen: usize, byte: u8 },
}

// ── iteration ─────────────────────────────────────────────────────────────────

/// One level of the iterator's descent.
enum Frame<'a> {
    /// A leaf that still has to be emitted.
    Leaf(&'a Leaf),
    /// An inner node being walked.
    Inner {
        node: &'a Inner,
        /// Resume position for [`InnerNode::child_at`].
        cursor: u16,
        /// Whether the node's terminal value was already emitted.
        terminal_done: bool,
    },
}

/// Iterator over `(key, value)` pairs in byte-wise ascending key order.
///
/// Keys and values are borrowed straight from the leaves, so no buffer is
/// reconstructed while walking.
pub struct Iter<'a> {
    stack: Vec<Frame<'a>>,
    /// Prefix still to verify on the first emitted leaf. See [`Art::scan`].
    check: Option<&'a [u8]>,
}

impl<'a> Iter<'a> {
    /// An iterator that yields nothing.
    fn empty() -> Self {
        Iter {
            stack: Vec::new(),
            check: None,
        }
    }

    /// Walks the subtree rooted at `node`.
    fn rooted(node: &'a Node, check: Option<&'a [u8]>) -> Self {
        let frame = match node {
            Node::Leaf(leaf) => Frame::Leaf(leaf),
            Node::Inner(inner) => Frame::Inner {
                node: inner,
                cursor: 0,
                terminal_done: false,
            },
        };
        Iter {
            stack: vec![frame],
            check,
        }
    }
}

impl<'a> Iterator for Iter<'a> {
    type Item = (&'a [u8], &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let top = self.stack.len().checked_sub(1)?;
            let mut emitted: Option<&'a Leaf> = None;
            let mut pushed: Option<Frame<'a>> = None;
            let mut pop = false;
            match &mut self.stack[top] {
                Frame::Leaf(leaf) => {
                    emitted = Some(leaf);
                    pop = true;
                }
                Frame::Inner {
                    node,
                    cursor,
                    terminal_done,
                } => {
                    let node: &'a Inner = node;
                    // A key ending at this node sorts before all of its children.
                    if !*terminal_done {
                        *terminal_done = true;
                        emitted = node.as_dyn().header().terminal.as_ref();
                    }
                    if emitted.is_none() {
                        match node.as_dyn().child_at(*cursor) {
                            None => pop = true,
                            Some((next, child)) => {
                                *cursor = next;
                                match child {
                                    Node::Leaf(leaf) => emitted = Some(leaf),
                                    Node::Inner(inner) => {
                                        pushed = Some(Frame::Inner {
                                            node: inner,
                                            cursor: 0,
                                            terminal_done: false,
                                        })
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if pop {
                self.stack.pop();
            }
            if let Some(frame) = pushed {
                self.stack.push(frame);
            }
            if let Some(leaf) = emitted {
                if let Some(prefix) = self.check.take()
                    && !leaf.key().starts_with(prefix)
                {
                    // All leaves below share the unverified bytes, so none match.
                    self.stack.clear();
                    return None;
                }
                return Some((leaf.key(), leaf.value()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    impl Inner {
        /// Allocation identity, for copy-on-write tests.
        fn ptr(&self) -> usize {
            match self {
                Inner::N4(n) => Arc::as_ptr(n) as usize,
                Inner::N16(n) => Arc::as_ptr(n) as usize,
                Inner::N48(n) => Arc::as_ptr(n) as usize,
                Inner::N256(n) => Arc::as_ptr(n) as usize,
            }
        }
    }

    impl Art {
        /// Allocation identities of the nodes on the descent towards `key`.
        fn node_ptrs(&self, key: &[u8]) -> Vec<usize> {
            let mut out = Vec::new();
            let mut node = match self.root {
                Some(ref node) => node,
                None => return out,
            };
            let mut depth = 0usize;
            loop {
                match node {
                    Node::Leaf(leaf) => {
                        out.push(Arc::as_ptr(&leaf.0) as *const u8 as usize);
                        return out;
                    }
                    Node::Inner(inner) => {
                        out.push(inner.ptr());
                        depth += inner.as_dyn().header().prefix_len as usize;
                        if depth >= key.len() {
                            return out;
                        }
                        match inner.as_dyn().child(key[depth]) {
                            Some(child) => {
                                node = child;
                                depth += 1;
                            }
                            None => return out,
                        }
                    }
                }
            }
        }
    }

    /// Reference map the tree is compared against.
    type Oracle = BTreeMap<Vec<u8>, Vec<u8>>;

    fn collect(art: &Art, prefix: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
        art.scan(prefix)
            .map(|(k, v)| (k.to_vec(), v.to_vec()))
            .collect()
    }

    #[test]
    fn insert_and_get() {
        let mut art = Art::new();
        assert!(art.get(b"a").is_none());
        assert!(!art.insert(b"a", b"v1"));
        assert_eq!(art.get(b"a"), Some(b"v1".as_slice()));
        assert_eq!(art.len(), 1);
    }

    #[test]
    fn insert_overwrites_previous_value() {
        let mut art = Art::new();
        art.insert(b"a", b"v1");
        assert!(art.insert(b"a", b"v2"));
        assert_eq!(art.get(b"a"), Some(b"v2".as_slice()));
        assert_eq!(art.len(), 1);
        assert_eq!(art.estimated_size(), 3);
    }

    #[test]
    fn scan_prefix() {
        let mut art = Art::new();
        art.insert(b"abc/1", b"v1");
        art.insert(b"abc/2", b"v2");
        art.insert(b"abd/1", b"v3");
        art.insert(b"xyz", b"v4");

        let got = collect(&art, b"abc/");
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0, b"abc/1");
        assert_eq!(got[1].0, b"abc/2");
    }

    #[test]
    fn iter_sorted() {
        let mut art = Art::new();
        for key in [b"c".as_slice(), b"a", b"b"] {
            art.insert(key, b"x");
        }
        let keys: Vec<Vec<u8>> = art.iter().map(|(k, _)| k.to_vec()).collect();
        assert_eq!(keys, vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()]);
    }

    #[test]
    fn estimated_size_tracks_bytes() {
        let mut art = Art::new();
        assert_eq!(art.estimated_size(), 0);
        art.insert(b"key", b"val");
        assert_eq!(art.estimated_size(), 6);
        art.insert(b"key", b"longer");
        assert_eq!(art.estimated_size(), 9);
        // Same-length overwrite rewrites in place; accounting must not drift.
        art.insert(b"key", b"longe2");
        assert_eq!(art.estimated_size(), 9);
        assert_eq!(art.get(b"key"), Some(b"longe2".as_slice()));
    }

    #[test]
    fn growth_chain() {
        for count in [5usize, 17, 49, 257] {
            let mut art = Art::new();
            let mut oracle = BTreeMap::new();
            for i in 0..count {
                // Distinct second byte forces `count` children under one node.
                let key = [b'p', (i % 256) as u8, (i / 256) as u8];
                art.insert(&key, b"v");
                oracle.insert(key.to_vec(), b"v".to_vec());
            }
            assert_eq!(art.len(), oracle.len());
            let got: Vec<Vec<u8>> = art.iter().map(|(k, _)| k.to_vec()).collect();
            let want: Vec<Vec<u8>> = oracle.keys().cloned().collect();
            assert_eq!(got, want);
            for key in &want {
                assert_eq!(art.get(key), Some(b"v".as_slice()));
            }
        }
    }

    #[test]
    fn key_is_prefix_of_key() {
        for order in [0, 1] {
            let mut art = Art::new();
            if order == 0 {
                art.insert(b"a/b/c", b"1");
                art.insert(b"a/b", b"2");
            } else {
                art.insert(b"a/b", b"2");
                art.insert(b"a/b/c", b"1");
            }
            assert_eq!(art.get(b"a/b"), Some(b"2".as_slice()));
            assert_eq!(art.get(b"a/b/c"), Some(b"1".as_slice()));
            let keys: Vec<Vec<u8>> = art.iter().map(|(k, _)| k.to_vec()).collect();
            assert_eq!(keys, vec![b"a/b".to_vec(), b"a/b/c".to_vec()]);
        }
    }

    #[test]
    fn edge_case_keys() {
        let mut art = Art::new();
        let keys: Vec<Vec<u8>> = vec![
            vec![],
            vec![0x00],
            vec![0x00, 0x00],
            vec![0xFF],
            vec![0xFF, 0xFF, 0xFF],
            vec![0xFF, 0x00],
            b"mid".to_vec(),
        ];
        for (i, key) in keys.iter().enumerate() {
            art.insert(key, &[i as u8]);
        }
        for (i, key) in keys.iter().enumerate() {
            assert_eq!(art.get(key), Some([i as u8].as_slice()));
        }
        let mut want = keys.clone();
        want.sort();
        let got: Vec<Vec<u8>> = art.iter().map(|(k, _)| k.to_vec()).collect();
        assert_eq!(got, want);

        // An all-0xFF prefix has no lexicographic successor.
        let ff: Vec<Vec<u8>> = art.scan(&[0xFF]).map(|(k, _)| k.to_vec()).collect();
        assert_eq!(
            ff,
            vec![vec![0xFF], vec![0xFF, 0x00], vec![0xFF, 0xFF, 0xFF]]
        );
        assert_eq!(art.get(&[]), Some([0u8].as_slice()));
    }

    #[test]
    fn long_compressed_path_split() {
        // Split before and after the 16th byte of a shared path.
        for at in [5usize, 16, 17, 30] {
            let base: Vec<u8> = (0..40u8).collect();
            let mut art = Art::new();
            art.insert(&base, b"base");
            let mut other = base.clone();
            other[at] = 0xEE;
            art.insert(&other, b"other");
            // Key that ends inside the compressed path.
            let short = base[..at].to_vec();
            art.insert(&short, b"short");

            assert_eq!(art.get(&base), Some(b"base".as_slice()));
            assert_eq!(art.get(&other), Some(b"other".as_slice()));
            assert_eq!(art.get(&short), Some(b"short".as_slice()));
            assert_eq!(art.len(), 3);

            let mut want = vec![base.clone(), other.clone(), short.clone()];
            want.sort();
            let got: Vec<Vec<u8>> = art.iter().map(|(k, _)| k.to_vec()).collect();
            assert_eq!(got, want);
        }
    }

    /// The descent may cross unverified path bytes; the leaf check must catch it.
    #[test]
    fn optimistic_path_beyond_stored_prefix() {
        let shared: Vec<u8> = (0..20u8).collect();
        let mut art = Art::new();
        let keys: Vec<Vec<u8>> = [[0u8, b'a'], [0, b'b'], [1, b'c']]
            .iter()
            .map(|tail| [shared.as_slice(), tail].concat())
            .collect();
        for key in &keys {
            art.insert(key, b"v");
        }

        // Byte 18 lies past the inline prefix, so it is only checked at the leaf.
        let mut wrong = shared.clone();
        wrong[18] = 0x99;
        let mut missing = wrong.clone();
        missing.extend_from_slice(&[0, b'a']);
        assert_eq!(art.get(&missing), None);
        assert_eq!(art.get(&keys[0]), Some(b"v".as_slice()));

        // Scan whose prefix runs past the compressed path into a child node.
        let mut bad_scan = wrong.clone();
        bad_scan.push(0);
        assert!(collect(&art, &bad_scan).is_empty());
        let mut good_scan = shared.clone();
        good_scan.push(0);
        assert_eq!(collect(&art, &good_scan).len(), 2);
    }

    #[test]
    fn scan_inside_compressed_path() {
        let base: Vec<u8> = (0..40u8).collect();
        let mut art = Art::new();
        art.insert(&base, b"v");
        let mut sibling = base.clone();
        sibling[35] = 0xEE;
        art.insert(&sibling, b"w");

        // Matching prefixes, short and beyond MAX_PREFIX.
        assert_eq!(collect(&art, &base[..5]).len(), 2);
        assert_eq!(collect(&art, &base[..25]).len(), 2);
        assert_eq!(collect(&art, &base[..36]).len(), 1);

        // Non-matching prefixes, before and after MAX_PREFIX.
        let mut bad_early = base[..10].to_vec();
        bad_early[3] = 0x99;
        assert!(collect(&art, &bad_early).is_empty());
        let mut bad_late = base[..30].to_vec();
        bad_late[25] = 0x99;
        assert!(collect(&art, &bad_late).is_empty());
    }

    #[test]
    fn fork_leaves_base_untouched() {
        let mut base = Art::new();
        for i in 0..100u8 {
            base.insert(&[b'k', i], b"v");
        }
        let base_size = base.estimated_size();
        let base_len = base.len();

        let mut fork = base.clone();
        for i in 0..100u8 {
            fork.insert(&[b'f', i], b"vv");
        }
        assert_eq!(base.len(), base_len);
        assert_eq!(base.estimated_size(), base_size);
        assert!(base.get(&[b'f', 0]).is_none());
        assert_eq!(collect(&base, b"f").len(), 0);
        assert_eq!(collect(&fork, b"f").len(), 100);
        assert_eq!(fork.len(), base_len + 100);
    }

    #[test]
    fn forks_diverge_independently() {
        let mut base = Art::new();
        base.insert(b"shared", b"0");
        let mut left = base.clone();
        let mut right = base.clone();
        left.insert(b"left", b"l");
        right.insert(b"right", b"r");
        assert!(left.get(b"right").is_none());
        assert!(right.get(b"left").is_none());
        assert_eq!(left.get(b"shared"), Some(b"0".as_slice()));
        assert_eq!(right.get(b"shared"), Some(b"0".as_slice()));
        assert_eq!(base.len(), 1);
    }

    #[test]
    fn dirty_nodes_are_reused() {
        let mut base = Art::new();
        for i in 0..64u8 {
            base.insert(&[b'x', b'y', i], b"v");
        }
        let base_ptrs = base.node_ptrs(&[b'x', b'y', 0]);

        let mut fork = base.clone();
        fork.insert(&[b'x', b'y', 200], b"v");
        let dirty = fork.node_ptrs(&[b'x', b'y', 200]);
        // The first write copies the path.
        assert_ne!(dirty[0], base_ptrs[0]);

        // The second write into the same subtree must not reallocate nodes.
        fork.insert(&[b'x', b'y', 201], b"v");
        let again = fork.node_ptrs(&[b'x', b'y', 201]);
        assert_eq!(dirty.len(), again.len());
        assert_eq!(&dirty[..dirty.len() - 1], &again[..again.len() - 1]);

        // The base's own nodes never move.
        assert_eq!(base.node_ptrs(&[b'x', b'y', 0]), base_ptrs);
    }

    #[test]
    fn fork_outlives_base() {
        let mut base = Art::new();
        for i in 0..50u8 {
            base.insert(&[i], b"v");
        }
        let mut fork = base.clone();
        drop(base);
        fork.insert(b"extra", b"e");
        for i in 0..50u8 {
            assert_eq!(fork.get(&[i]), Some(b"v".as_slice()));
        }
        assert_eq!(fork.get(b"extra"), Some(b"e".as_slice()));
    }

    /// Cross-checks the tree against a `BTreeMap` over a random operation mix.
    #[test]
    fn randomized_against_btreemap() {
        for seed in [1u64, 7, 42, 1234, 99991] {
            let mut rng = fastrand::Rng::with_seed(seed);
            let mut art = Art::new();
            let mut oracle = Oracle::new();
            let mut forks: Vec<(Art, Oracle)> = Vec::new();

            let random_key = |rng: &mut fastrand::Rng| {
                let len = rng.usize(0..24);
                // Small alphabet plus the extremes, to force deep shared paths.
                (0..len)
                    .map(|_| match rng.u8(0..10) {
                        0 => 0x00,
                        1 => 0xFF,
                        n => b'a' + n,
                    })
                    .collect::<Vec<u8>>()
            };

            for step in 0..3000 {
                let key = random_key(&mut rng);
                let value: Vec<u8> = (0..rng.usize(0..8)).map(|_| rng.u8(..)).collect();
                let replaced = art.insert(&key, &value);
                assert_eq!(replaced, oracle.insert(key.clone(), value).is_some());

                if step % 500 == 499 {
                    forks.push((art.clone(), oracle.clone()));
                }
                if !forks.is_empty() && rng.bool() {
                    let idx = rng.usize(0..forks.len());
                    let fkey = random_key(&mut rng);
                    let fval: Vec<u8> = (0..rng.usize(0..8)).map(|_| rng.u8(..)).collect();
                    let (fart, foracle) = &mut forks[idx];
                    let replaced = fart.insert(&fkey, &fval);
                    assert_eq!(replaced, foracle.insert(fkey, fval).is_some());
                }
            }

            let branches: Vec<(&Art, &Oracle)> = std::iter::once((&art, &oracle))
                .chain(forks.iter().map(|(a, o)| (a, o)))
                .collect();

            for (art, oracle) in branches {
                assert_eq!(art.len(), oracle.len(), "seed {seed}");
                let size: usize = oracle.iter().map(|(k, v)| k.len() + v.len()).sum();
                assert_eq!(art.estimated_size(), size, "seed {seed}");

                for (key, want) in oracle.iter() {
                    assert_eq!(art.get(key), Some(want.as_slice()), "seed {seed}");
                }
                let got: Vec<(Vec<u8>, Vec<u8>)> =
                    art.iter().map(|(k, v)| (k.to_vec(), v.to_vec())).collect();
                let want: Vec<(Vec<u8>, Vec<u8>)> =
                    oracle.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                assert_eq!(got, want, "seed {seed}");

                for _ in 0..50 {
                    let prefix = random_key(&mut rng);
                    let got = collect(art, &prefix);
                    let want: Vec<(Vec<u8>, Vec<u8>)> = oracle
                        .iter()
                        .filter(|(k, _)| k.starts_with(&prefix))
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    assert_eq!(got, want, "seed {seed} prefix {prefix:?}");
                }
            }
        }
    }
}
