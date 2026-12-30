//! Shared ring storage and link operations.

use alloc::vec::Vec;
use core::num::NonZeroU32;

macro_rules! node {
    ($self:ident.$nodes:ident, $offset:expr) => {
        // SAFETY: all `NodeOffset`s used by this crate follow the invariant
        // documented on `node_at`.
        unsafe { $crate::node::node_at(&$self.$nodes, $offset) }
    };
    ($nodes:ident, $offset:expr) => {
        // SAFETY: all `NodeOffset`s used by this crate follow the invariant
        // documented on `node_at`.
        unsafe { $crate::node::node_at($nodes, $offset) }
    };
}

macro_rules! node_mut {
    ($self:ident.$nodes:ident, $offset:expr) => {
        // SAFETY: all `NodeOffset`s used by this crate follow the invariant
        // documented on `node_at`.
        unsafe { $crate::node::node_at_mut(&mut $self.$nodes, $offset) }
    };
    ($nodes:ident, $offset:expr) => {
        // SAFETY: all `NodeOffset`s used by this crate follow the invariant
        // documented on `node_at`.
        unsafe { $crate::node::node_at_mut($nodes, $offset) }
    };
}

/// Byte offset of a node in the nodes Vec.
///
/// Non-zero so `Option<NodeOffset>` keeps `Node` small.
pub(super) type NodeOffset = NonZeroU32;

/// # Safety
///
/// `offset` must point to a valid element in `nodes`.
///
/// In this crate, this holds because:
///
/// - each offset is created with `node_offset::<N>` and is only used after its
///   node has been appended.
/// - nodes are only appended to the Vec and are never removed or reordered, so
///   each offset keeps identifying the same node.
/// - offsets are byte offsets, not raw pointers. Each access adds the offset to
///   the current `nodes.as_ptr()`, so Vec reallocation does not make offsets
///   invalid.
/// - `node_offset` checks that the byte offset fits in `u32`.
#[inline(always)]
pub(super) unsafe fn node_at<N>(nodes: &[N], offset: NodeOffset) -> &N {
    let off = offset.get() as usize;
    let stride = core::mem::size_of::<N>();
    debug_assert!(stride > 0);
    debug_assert!(off.is_multiple_of(stride));
    debug_assert!(off / stride < nodes.len());
    // SAFETY: the caller guarantees that `offset` is valid for `nodes`;
    // see the safety contract above.
    unsafe { &*nodes.as_ptr().byte_add(off) }
}

/// # Safety
///
/// `offset` must point to a valid element in `nodes`. See `node_at` for the
/// full invariant.
#[inline(always)]
pub(super) unsafe fn node_at_mut<N>(nodes: &mut [N], offset: NodeOffset) -> &mut N {
    let off = offset.get() as usize;
    let stride = core::mem::size_of::<N>();
    debug_assert!(stride > 0);
    debug_assert!(off.is_multiple_of(stride));
    debug_assert!(off / stride < nodes.len());
    // SAFETY: the caller guarantees that `offset` is valid for `nodes`;
    // see the safety contract above.
    unsafe { &mut *nodes.as_mut_ptr().byte_add(off) }
}

/// Creates a byte offset for a real node.
///
/// Index 0 is the dummy node, so real node offsets are non-zero.
#[inline(always)]
pub(super) fn node_offset<N>(index: usize) -> NodeOffset {
    let stride = core::mem::size_of::<N>();
    assert!(index > 0 && index <= u32::MAX as usize / stride);
    let byte_offset = (index * stride) as u32;
    NodeOffset::new(byte_offset).unwrap()
}

const STEINER_BIT: u32 = 1 << 31;
pub(super) const INDEX_MASK: u32 = !STEINER_BIT;

pub(super) struct Node<T> {
    /// vertex index in coordinates array (lower 31 bits) + steiner flag (bit 31)
    i_steiner: u32,
    /// hole block id during hole elimination; reflex index slot during ear clipping
    pub(super) z: i32,
    /// vertex coordinates
    pub(super) xy: [T; 2],
    /// previous vertex nodes in a polygon ring
    pub(super) prev_i: NodeOffset,
    /// next vertex nodes in a polygon ring
    pub(super) next_i: NodeOffset,
}

impl<T> Node<T> {
    pub(super) const PLACEHOLDER_OFFSET: NodeOffset =
        NodeOffset::new(core::mem::size_of::<Self>() as u32).unwrap();

    pub(super) fn new(i: u32, xy: [T; 2]) -> Self {
        debug_assert!(i & STEINER_BIT == 0);
        Self {
            i_steiner: i,
            xy,
            prev_i: Self::PLACEHOLDER_OFFSET,
            next_i: Self::PLACEHOLDER_OFFSET,
            z: 0,
        }
    }

    #[inline(always)]
    pub(super) fn index(&self) -> u32 {
        self.i_steiner & INDEX_MASK
    }

    #[inline(always)]
    pub(super) fn is_steiner(&self) -> bool {
        self.i_steiner & STEINER_BIT != 0
    }

    #[inline(always)]
    pub(super) fn set_steiner(&mut self) {
        self.i_steiner |= STEINER_BIT;
    }
}

#[inline(always)]
pub(super) fn node_idx<N>(offset: NodeOffset) -> usize {
    offset.get() as usize / core::mem::size_of::<N>()
}

/// link two polygon vertices with a bridge; if the vertices belong to the same ring, it splits polygon into two;
/// if one belongs to the outer ring and another to a hole, it merges it into a single ring
pub(super) fn split_polygon<T: Copy>(
    nodes: &mut Vec<Node<T>>,
    a_i: NodeOffset,
    b_i: NodeOffset,
) -> NodeOffset {
    debug_assert!(!nodes.is_empty());
    let a2_i = node_offset::<Node<T>>(nodes.len());
    let b2_i = node_offset::<Node<T>>(nodes.len() + 1);

    let a = node_mut!(nodes, a_i);
    let mut a2 = Node::new(a.index(), a.xy);
    let an_i = a.next_i;
    a.next_i = b_i;
    a2.prev_i = b2_i;
    a2.next_i = an_i;

    let b = node_mut!(nodes, b_i);
    let mut b2 = Node::new(b.index(), b.xy);
    let bp_i = b.prev_i;
    b.prev_i = a_i;
    b2.next_i = a2_i;
    b2.prev_i = bp_i;

    node_mut!(nodes, an_i).prev_i = a2_i;
    node_mut!(nodes, bp_i).next_i = b2_i;

    nodes.extend([a2, b2]);

    b2_i
}

/// create a node and optionally link it with previous one (in a circular doubly linked list)
pub(super) fn insert_node<T>(
    nodes: &mut Vec<Node<T>>,
    i: u32,
    xy: [T; 2],
    last: Option<NodeOffset>,
) -> NodeOffset {
    let mut p = Node::new(i, xy);
    let p_i = node_offset::<Node<T>>(nodes.len());
    match last {
        Some(last_i) => {
            let last = node_mut!(nodes, last_i);
            let last_next_i = last.next_i;
            (p.next_i, last.next_i) = (last_next_i, p_i);
            p.prev_i = last_i;
            node_mut!(nodes, last_next_i).prev_i = p_i;
        }
        None => {
            (p.prev_i, p.next_i) = (p_i, p_i);
        }
    }
    nodes.push(p);
    p_i
}

#[inline(always)]
pub(super) fn remove_node<T>(nodes: &mut [Node<T>], prev_i: NodeOffset, next_i: NodeOffset) {
    node_mut!(nodes, prev_i).next_i = next_i;
    node_mut!(nodes, next_i).prev_i = prev_i;
}
