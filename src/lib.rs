//! A Rust port of the [Earcut](https://github.com/mapbox/earcut) polygon triangulation library.

#![no_std]
extern crate alloc;

use alloc::vec::Vec;
use core::{cmp::Ordering, num::NonZeroU32, ptr};

use num_traits::float::Float;

macro_rules! node {
    ($self:ident.$nodes:ident, $offset:expr) => {
        // SAFETY: all `NodeOffset`s used by this crate follow the invariant
        // documented on `node_at`.
        unsafe { $crate::node_at(&$self.$nodes, $offset) }
    };
    ($nodes:ident, $offset:expr) => {
        // SAFETY: all `NodeOffset`s used by this crate follow the invariant
        // documented on `node_at`.
        unsafe { $crate::node_at($nodes, $offset) }
    };
}

macro_rules! node_mut {
    ($self:ident.$nodes:ident, $offset:expr) => {
        // SAFETY: all `NodeOffset`s used by this crate follow the invariant
        // documented on `node_at`.
        unsafe { $crate::node_at_mut(&mut $self.$nodes, $offset) }
    };
    ($nodes:ident, $offset:expr) => {
        // SAFETY: all `NodeOffset`s used by this crate follow the invariant
        // documented on `node_at`.
        unsafe { $crate::node_at_mut($nodes, $offset) }
    };
}

pub mod int;
#[cfg(kani)]
mod node_proofs;
pub mod utils3d;

/// Index of a vertex
pub trait Index: Copy {
    fn into_usize(self) -> usize;
    fn from_usize(v: usize) -> Self;
}
impl Index for u32 {
    fn into_usize(self) -> usize {
        self as usize
    }
    fn from_usize(v: usize) -> Self {
        v as Self
    }
}
impl Index for u16 {
    fn into_usize(self) -> usize {
        self as usize
    }
    fn from_usize(v: usize) -> Self {
        v as Self
    }
}
impl Index for usize {
    fn into_usize(self) -> usize {
        self
    }
    fn from_usize(v: usize) -> Self {
        v as Self
    }
}

/// Byte offset of a node in the nodes Vec.
///
/// Non-zero so `Option<NodeOffset>` keeps `Node` small.
type NodeOffset = NonZeroU32;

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
unsafe fn node_at<N>(nodes: &[N], offset: NodeOffset) -> &N {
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
unsafe fn node_at_mut<N>(nodes: &mut [N], offset: NodeOffset) -> &mut N {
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
fn node_offset<N>(index: usize) -> NodeOffset {
    let stride = core::mem::size_of::<N>();
    assert!(index > 0 && index <= u32::MAX as usize / stride);
    let byte_offset = (index * stride) as u32;
    NodeOffset::new(byte_offset).unwrap()
}

const STEINER_BIT: u32 = 1 << 31;
const INDEX_MASK: u32 = !STEINER_BIT;

struct Node<T: Float> {
    /// vertex index in coordinates array (lower 31 bits) + steiner flag (bit 31)
    i_steiner: u32,
    /// hole block id during hole elimination; reflex index slot during ear clipping
    z: i32,
    /// vertex coordinates
    xy: [T; 2],
    /// previous vertex nodes in a polygon ring
    prev_i: NodeOffset,
    /// next vertex nodes in a polygon ring
    next_i: NodeOffset,
}

// The linear scan limit counts allocated nodes, including the dummy node
// and any duplicates created by hole bridges. Z-order uses input vertices.
const LINEAR_MAX_NODES: usize = 20;
const Z_ORDER_THRESHOLD: usize = 160;
const MODE_LINEAR: u8 = 0;
const MODE_FLAT: u8 = 1;
const MODE_BLOCKED: u8 = 2;

const REFLEX_BLOCK_SHIFT: usize = 4;
const REFLEX_BLOCK_SIZE: usize = 1 << REFLEX_BLOCK_SHIFT;
const NOT_IN_REFLEX_INDEX: i32 = -1;

// Separate the fixed-width comparisons from the early exit in find_blocker
// so LLVM can vectorize them. Only the live prefix of each block is valid.
#[inline(always)]
fn bbox_mask<T: Copy + PartialOrd>(coords: &[[T; 2]], [x0, y0, x1, y1]: [T; 4], len: u32) -> u32 {
    const { assert!(REFLEX_BLOCK_SIZE < u32::BITS as usize) };
    debug_assert_eq!(coords.len(), REFLEX_BLOCK_SIZE);
    let mut mask = 0;
    for (k, &[x, y]) in coords.iter().enumerate() {
        let inside = (x >= x0) & (x <= x1) & (y >= y0) & (y <= y1);
        mask |= (inside as u32) << k;
    }
    mask & ((1 << len) - 1)
}

#[inline(always)]
fn overflow_tag(idx: usize) -> i32 {
    -(idx as i32) - 2
}

#[inline(always)]
fn overflow_idx(z: i32) -> usize {
    (-z - 2) as usize
}

#[derive(Clone, Copy)]
struct ReflexBlock<T: Float> {
    min_z: i32,
    len: u32,
    bbox: [T; 4],
}

/// Z-order sorted flat block index of reflex (and collinear) vertices used by
/// `is_ear_hashed`.
///
/// Only reflex/collinear vertices can block a convex ear. Packing them in
/// contiguous 16-vertex blocks with per-block 2D bounding boxes avoids both
/// pointer chasing through `Node` and scanning blocks whose 2D bbox does not
/// intersect the candidate ear triangle (even when the triangle straddles a
/// z-order quadtree boundary).
struct ReflexBlockIndex<T: Float> {
    /// Per-block maximum z-order value (monotonically non-decreasing for binary search).
    block_max_z: Vec<i32>,
    /// Per-block metadata (min_z, live count, conservative 2D bbox).
    blocks: Vec<ReflexBlock<T>>,
    /// Flat coordinates packed in `REFLEX_BLOCK_SIZE`-element strides per block.
    coords: Vec<[T; 2]>,
    /// Parallel node offsets (only read when a coordinate passes the triangle test).
    node_offs: Vec<NodeOffset>,
    /// Rare fallback list for convex vertices that become reflex after clipping
    /// (e.g. near bridges or self-intersections), maintained with O(1) swap-remove.
    overflow_coords: Vec<[T; 2]>,
    overflow_offs: Vec<NodeOffset>,
    overflow_bbox: [T; 4],
    /// Non-finite vertices (checked directly without bbox filtering).
    non_finite: Vec<NodeOffset>,
    /// Total live reflex vertices across blocks + overflow + non_finite.
    live_count: usize,
}

impl<T: Float> ReflexBlockIndex<T> {
    fn new() -> Self {
        Self {
            block_max_z: Vec::new(),
            blocks: Vec::new(),
            coords: Vec::new(),
            node_offs: Vec::new(),
            overflow_coords: Vec::new(),
            overflow_offs: Vec::new(),
            overflow_bbox: empty_bbox(),
            non_finite: Vec::new(),
            live_count: 0,
        }
    }

    #[inline(always)]
    fn is_empty(&self) -> bool {
        self.live_count == 0
    }

    /// Build a flat (unsorted) reflex list for small/medium unhashed rings.
    /// Returns `true` if the ring has no reflex/collinear vertices (strictly convex).
    fn build_flat(
        &mut self,
        nodes: &mut [Node<T>],
        start_i: NodeOffset,
        witnesses: &mut Vec<Option<NodeOffset>>,
    ) -> bool {
        self.coords.clear();
        self.node_offs.clear();
        self.non_finite.clear();
        self.live_count = 0;

        if witnesses.len() < nodes.len() {
            witnesses.resize(nodes.len(), None);
        }

        let mut p_i = start_i;
        loop {
            witnesses[node_idx::<Node<T>>(p_i)] = None;
            let p = node!(nodes, p_i);
            let prev = node!(nodes, p.prev_i);
            let next_i = p.next_i;
            let next = node!(nodes, next_i);
            let xy = p.xy;
            if area(prev, p, next) < T::zero() {
                node_mut!(nodes, p_i).z = NOT_IN_REFLEX_INDEX;
            } else if xy[0].is_finite() && xy[1].is_finite() {
                let slot = self.coords.len();
                self.coords.push(xy);
                self.node_offs.push(p_i);
                node_mut!(nodes, p_i).z = slot as i32;
                self.live_count += 1;
            } else {
                node_mut!(nodes, p_i).z = i32::MIN;
                self.non_finite.push(p_i);
                self.live_count += 1;
            }
            p_i = next_i;
            if p_i == start_i {
                break;
            }
        }

        self.live_count == 0
    }

    #[inline(always)]
    fn remove_flat(&mut self, nodes: &mut [Node<T>], p_i: NodeOffset) {
        let z = node!(nodes, p_i).z;
        if z >= 0 {
            let slot = z as usize;
            let last = self.coords.len() - 1;
            self.coords.swap_remove(slot);
            self.node_offs.swap_remove(slot);
            if slot != last {
                let moved = self.node_offs[slot];
                node_mut!(nodes, moved).z = slot as i32;
            }
            node_mut!(nodes, p_i).z = NOT_IN_REFLEX_INDEX;
            self.live_count -= 1;
        }
    }

    #[cold]
    #[inline(never)]
    fn push_flat(&mut self, nodes: &mut [Node<T>], p_i: NodeOffset) {
        let xy = node!(nodes, p_i).xy;
        if xy[0].is_finite() && xy[1].is_finite() {
            let slot = self.coords.len();
            self.coords.push(xy);
            self.node_offs.push(p_i);
            node_mut!(nodes, p_i).z = slot as i32;
        } else {
            node_mut!(nodes, p_i).z = i32::MIN;
            self.non_finite.push(p_i);
        }
        self.live_count += 1;
    }

    #[inline(always)]
    fn update_vertex_flat(&mut self, nodes: &mut [Node<T>], p_i: NodeOffset, p_area: T) {
        let z = node!(nodes, p_i).z;
        if p_area < T::zero() {
            if z >= 0 {
                self.remove_flat(nodes, p_i);
            }
        } else if z == NOT_IN_REFLEX_INDEX {
            self.push_flat(nodes, p_i);
        }
    }

    #[inline(always)]
    fn refresh_vertex_flat(&mut self, nodes: &mut [Node<T>], p_i: NodeOffset) {
        let p = node!(nodes, p_i);
        let p_area = area(node!(nodes, p.prev_i), p, node!(nodes, p.next_i));
        self.update_vertex_flat(nodes, p_i, p_area);
    }

    #[inline]
    fn find_blocker_flat(
        &self,
        nodes: &[Node<T>],
        a: &Node<T>,
        b: &Node<T>,
        c: &Node<T>,
    ) -> Option<NodeOffset> {
        let a_xy = a.xy;
        let b_xy = b.xy;
        let c_xy = c.xy;

        let x0 = a_xy[0].min(b_xy[0].min(c_xy[0]));
        let y0 = a_xy[1].min(b_xy[1].min(c_xy[1]));
        let x1 = a_xy[0].max(b_xy[0].max(c_xy[0]));
        let y1 = a_xy[1].max(b_xy[1].max(c_xy[1]));

        for (slot, &xy) in self.coords.iter().enumerate() {
            if ((xy[0] >= x0) & (xy[0] <= x1) & (xy[1] >= y0) & (xy[1] <= y1))
                && point_in_triangle_except_first(a_xy, b_xy, c_xy, xy)
            {
                let n_i = self.node_offs[slot];
                let n = node!(nodes, n_i);
                if !ptr::eq(n, c)
                    && area(node!(nodes, n.prev_i), n, node!(nodes, n.next_i)) >= T::zero()
                {
                    return Some(n_i);
                }
            }
        }

        if !self.non_finite.is_empty() {
            for &n_i in &self.non_finite {
                let n = node!(nodes, n_i);
                let n_prev = node!(nodes, n.prev_i);
                if n_prev.next_i == n_i
                    && !ptr::eq(n, c)
                    && point_in_triangle_except_first(a_xy, b_xy, c_xy, n.xy)
                    && area(n_prev, n, node!(nodes, n.next_i)) >= T::zero()
                {
                    return Some(n_i);
                }
            }
        }

        None
    }

    #[cold]
    #[inline(never)]
    fn push_overflow(
        &mut self,
        nodes: &mut [Node<T>],
        p_i: NodeOffset,
        min_x: T,
        min_y: T,
        inv_size: T,
    ) {
        let xy = node!(nodes, p_i).xy;
        if xy[0].is_finite() && xy[1].is_finite() {
            // Try inserting directly into the z-order block where this vertex
            // belongs if that block has a free slot. Both `block_min_z` and
            // `block_max_z` remain monotonically non-decreasing.
            if !self.blocks.is_empty() {
                let z = z_order(xy, min_x, min_y, inv_size);
                let mut blk = self.block_max_z.partition_point(|&mz| mz < z);
                if blk == self.blocks.len() {
                    blk -= 1;
                }
                let len = self.blocks[blk].len as usize;
                if len < REFLEX_BLOCK_SIZE {
                    let slot = (blk << REFLEX_BLOCK_SHIFT) | len;
                    self.coords[slot] = xy;
                    self.node_offs[slot] = p_i;
                    self.blocks[blk].len = (len + 1) as u32;
                    if z < self.blocks[blk].min_z {
                        self.blocks[blk].min_z = z;
                    }
                    if z > self.block_max_z[blk] {
                        self.block_max_z[blk] = z;
                    }
                    union_bbox(&mut self.blocks[blk].bbox, [xy[0], xy[1], xy[0], xy[1]]);
                    node_mut!(nodes, p_i).z = slot as i32;
                    self.live_count += 1;
                    return;
                }
            }
            let idx = self.overflow_offs.len();
            self.overflow_coords.push(xy);
            self.overflow_offs.push(p_i);
            union_bbox(&mut self.overflow_bbox, [xy[0], xy[1], xy[0], xy[1]]);
            node_mut!(nodes, p_i).z = overflow_tag(idx);
            self.live_count += 1;
        } else {
            node_mut!(nodes, p_i).z = i32::MIN;
            self.non_finite.push(p_i);
            self.live_count += 1;
        }
    }

    /// Build the index from the ring starting at `start_i`, clearing the
    /// witness slot of every visited node. Returns `true` if the ring has no
    /// reflex/collinear vertices (i.e. is strictly convex).
    #[allow(clippy::too_many_arguments)]
    fn build(
        &mut self,
        nodes: &mut [Node<T>],
        start_i: NodeOffset,
        min_x: T,
        min_y: T,
        inv_size: T,
        order: &mut Vec<(i32, NodeOffset)>,
        scratch: &mut Vec<(i32, NodeOffset)>,
        witnesses: &mut Vec<Option<NodeOffset>>,
    ) -> bool {
        order.clear();
        self.block_max_z.clear();
        self.blocks.clear();
        self.coords.clear();
        self.node_offs.clear();
        self.overflow_coords.clear();
        self.overflow_offs.clear();
        self.overflow_bbox = empty_bbox();
        self.non_finite.clear();
        self.live_count = 0;

        if witnesses.len() < nodes.len() {
            witnesses.resize(nodes.len(), None);
        }

        let mut p_i = start_i;
        loop {
            witnesses[node_idx::<Node<T>>(p_i)] = None;
            let p = node!(nodes, p_i);
            let prev = node!(nodes, p.prev_i);
            let next_i = p.next_i;
            let next = node!(nodes, next_i);
            let xy = p.xy;
            if area(prev, p, next) < T::zero() {
                node_mut!(nodes, p_i).z = NOT_IN_REFLEX_INDEX;
            } else if xy[0].is_finite() && xy[1].is_finite() {
                let z = z_order(xy, min_x, min_y, inv_size);
                order.push((z, p_i));
            } else {
                node_mut!(nodes, p_i).z = i32::MIN;
                self.non_finite.push(p_i);
            }
            p_i = next_i;
            if p_i == start_i {
                break;
            }
        }

        self.live_count = order.len() + self.non_finite.len();
        if self.live_count == 0 {
            return true;
        }

        if order.is_empty() {
            return false;
        }

        sort_by_z(order, scratch);

        let n_blocks = order.len().div_ceil(REFLEX_BLOCK_SIZE);
        self.block_max_z.reserve(n_blocks);
        self.blocks.reserve(n_blocks);
        let total_slots = n_blocks << REFLEX_BLOCK_SHIFT;
        self.coords.resize(total_slots, [T::zero(), T::zero()]);
        self.node_offs
            .resize(total_slots, Node::<T>::PLACEHOLDER_OFFSET);

        for (blk, chunk) in order.chunks(REFLEX_BLOCK_SIZE).enumerate() {
            let min_z = chunk[0].0;
            let max_z = chunk[chunk.len() - 1].0;
            let mut bx0 = T::infinity();
            let mut by0 = T::infinity();
            let mut bx1 = T::neg_infinity();
            let mut by1 = T::neg_infinity();
            let base = blk << REFLEX_BLOCK_SHIFT;
            for (k, &(_, n_i)) in chunk.iter().enumerate() {
                let slot = base | k;
                let n = node_mut!(nodes, n_i);
                n.z = slot as i32;
                let xy = n.xy;
                self.coords[slot] = xy;
                self.node_offs[slot] = n_i;
                bx0 = bx0.min(xy[0]);
                by0 = by0.min(xy[1]);
                bx1 = bx1.max(xy[0]);
                by1 = by1.max(xy[1]);
            }
            self.block_max_z.push(max_z);
            self.blocks.push(ReflexBlock {
                min_z,
                len: chunk.len() as u32,
                bbox: [bx0, by0, bx1, by1],
            });
        }

        false
    }

    /// Remove `p_i` from its reflex block or overflow list in O(1) via swap-remove.
    #[inline(always)]
    fn remove(&mut self, nodes: &mut [Node<T>], p_i: NodeOffset) {
        let z = node!(nodes, p_i).z;
        if z >= 0 {
            let slot = z as usize;
            let blk = slot >> REFLEX_BLOCK_SHIFT;
            let new_len = self.blocks[blk].len - 1;
            self.blocks[blk].len = new_len;
            let last_slot = (blk << REFLEX_BLOCK_SHIFT) | (new_len as usize);
            if slot != last_slot {
                self.coords[slot] = self.coords[last_slot];
                let moved = self.node_offs[last_slot];
                self.node_offs[slot] = moved;
                node_mut!(nodes, moved).z = slot as i32;
            }
            if new_len == 0 {
                self.blocks[blk].bbox = empty_bbox();
            }
            node_mut!(nodes, p_i).z = NOT_IN_REFLEX_INDEX;
            self.live_count -= 1;
        } else if z <= -2 && z != i32::MIN {
            let idx = overflow_idx(z);
            let last_idx = self.overflow_offs.len() - 1;
            self.overflow_coords.swap_remove(idx);
            self.overflow_offs.swap_remove(idx);
            if idx != last_idx {
                let moved = self.overflow_offs[idx];
                node_mut!(nodes, moved).z = overflow_tag(idx);
            }
            if self.overflow_offs.is_empty() {
                self.overflow_bbox = empty_bbox();
            }
            node_mut!(nodes, p_i).z = NOT_IN_REFLEX_INDEX;
            self.live_count -= 1;
        }
    }

    /// Update reflex status of a node whose ring neighbor just changed.
    #[inline(always)]
    fn update_vertex(
        &mut self,
        nodes: &mut [Node<T>],
        p_i: NodeOffset,
        p_area: T,
        min_x: T,
        min_y: T,
        inv_size: T,
    ) {
        let z = node!(nodes, p_i).z;
        if p_area < T::zero() {
            if z != NOT_IN_REFLEX_INDEX {
                self.remove(nodes, p_i);
            }
        } else if z == NOT_IN_REFLEX_INDEX {
            self.push_overflow(nodes, p_i, min_x, min_y, inv_size);
        }
    }

    /// Refresh a live node's reflex status from its current ring neighbors.
    #[inline(always)]
    fn refresh_vertex(
        &mut self,
        nodes: &mut [Node<T>],
        p_i: NodeOffset,
        min_x: T,
        min_y: T,
        inv_size: T,
    ) {
        let p = node!(nodes, p_i);
        let p_area = area(node!(nodes, p.prev_i), p, node!(nodes, p.next_i));
        self.update_vertex(nodes, p_i, p_area, min_x, min_y, inv_size);
    }

    /// Returns `None` if no reflex vertex blocks `(a, b, c)`, or `Some(blocker)`.
    #[allow(clippy::too_many_arguments)]
    #[inline]
    fn find_blocker(
        &self,
        nodes: &[Node<T>],
        a: &Node<T>,
        b: &Node<T>,
        c: &Node<T>,
        min_x: T,
        min_y: T,
        inv_size: T,
    ) -> Option<NodeOffset> {
        let a_xy = a.xy;
        let b_xy = b.xy;
        let c_xy = c.xy;

        let x0 = a_xy[0].min(b_xy[0].min(c_xy[0]));
        let y0 = a_xy[1].min(b_xy[1].min(c_xy[1]));
        let x1 = a_xy[0].max(b_xy[0].max(c_xy[0]));
        let y1 = a_xy[1].max(b_xy[1].max(c_xy[1]));

        let n_blocks = self.blocks.len();
        if n_blocks > 0 {
            let (start_blk, max_z) = if n_blocks == 1 {
                (0, i32::MAX)
            } else {
                let min_z = z_order([x0, y0], min_x, min_y, inv_size);
                let max_z = z_order([x1, y1], min_x, min_y, inv_size);
                (self.block_max_z.partition_point(|&mz| mz < min_z), max_z)
            };
            for (offset, block) in self.blocks[start_blk..].iter().enumerate() {
                if block.min_z > max_z {
                    break;
                }
                let [bx0, by0, bx1, by1] = block.bbox;
                if (bx1 >= x0) & (bx0 <= x1) & (by1 >= y0) & (by0 <= y1) {
                    let base = (start_blk + offset) << REFLEX_BLOCK_SHIFT;
                    let coords = &self.coords[base..base + REFLEX_BLOCK_SIZE];
                    let mut mask = bbox_mask(coords, [x0, y0, x1, y1], block.len);
                    while mask != 0 {
                        let k = mask.trailing_zeros() as usize;
                        mask &= mask - 1;
                        let xy = coords[k];
                        if point_in_triangle_except_first(a_xy, b_xy, c_xy, xy) {
                            let n_i = self.node_offs[base + k];
                            let n = node!(nodes, n_i);
                            if !ptr::eq(n, c)
                                && area(node!(nodes, n.prev_i), n, node!(nodes, n.next_i))
                                    >= T::zero()
                            {
                                return Some(n_i);
                            }
                        }
                    }
                }
            }
        }

        if !self.overflow_offs.is_empty() {
            let [bx0, by0, bx1, by1] = self.overflow_bbox;
            if (bx1 >= x0) & (bx0 <= x1) & (by1 >= y0) & (by0 <= y1) {
                for (idx, &xy) in self.overflow_coords.iter().enumerate() {
                    if ((xy[0] >= x0) & (xy[0] <= x1) & (xy[1] >= y0) & (xy[1] <= y1))
                        && point_in_triangle_except_first(a_xy, b_xy, c_xy, xy)
                    {
                        let n_i = self.overflow_offs[idx];
                        let n = node!(nodes, n_i);
                        if !ptr::eq(n, c)
                            && area(node!(nodes, n.prev_i), n, node!(nodes, n.next_i)) >= T::zero()
                        {
                            return Some(n_i);
                        }
                    }
                }
            }
        }

        if !self.non_finite.is_empty() {
            for &n_i in &self.non_finite {
                let n = node!(nodes, n_i);
                let n_prev = node!(nodes, n.prev_i);
                if n_prev.next_i == n_i
                    && !ptr::eq(n, c)
                    && point_in_triangle_except_first(a_xy, b_xy, c_xy, n.xy)
                    && area(n_prev, n, node!(nodes, n.next_i)) >= T::zero()
                {
                    return Some(n_i);
                }
            }
        }

        None
    }
}

const HOLE_BLOCK_SIZE: usize = 16;
// For a few short rings, index construction costs more than direct traversal.
// Limit both dimensions: even short inputs can have many holes to bridge.
const DIRECT_BRIDGE_MAX_VERTICES: usize = 4 * HOLE_BLOCK_SIZE;
const DIRECT_BRIDGE_MAX_HOLES: usize = 4;
/// Member slots per chunk, and how many blocks a freshly filled chunk takes, which
/// leaves room for merged holes to be inserted without splitting right away.
const CHUNK_CAPACITY: usize = 32;
const CHUNK_FILL: usize = 16;

/// Bounding-box blocks used while holes are merged into the outer ring.
///
/// Every indexed node records its owning block in `z`, and a block is the run
/// of consecutive ring nodes carrying its id, starting at its head. Walking a
/// block therefore stops as soon as the ring leaves it, so a hole spliced into
/// the middle of an older block is never re-walked through that block.
///
/// Blocks are grouped into chunks of consecutive blocks with a combined bbox, so
/// a bridge search can skip a whole chunk at once. Chunks are listed in ring
/// order (`chunk_order`) and keep their blocks in ring order, so scanning visits
/// edges in the same order as walking the merged ring from the outer ring's
/// head; this keeps tie-breaking in `find_hole_bridge` identical to an
/// unindexed scan. All storage is flat and reused across triangulations.
struct HoleBlockIndex<T: Float> {
    /// per block: bbox of its edges, first node, and the chunk holding it
    bboxes: Vec<[T; 4]>,
    heads: Vec<NodeOffset>,
    block_chunks: Vec<u32>,
    /// per chunk: combined bbox, member count, and `CHUNK_CAPACITY` member slots;
    /// the slots are kept across triangulations and only read up to the member count
    chunk_bboxes: Vec<[T; 4]>,
    chunk_lens: Vec<u32>,
    chunk_members: Vec<u32>,
    /// chunks in ring order
    chunk_order: Vec<u32>,
    /// blocks waiting to be placed by `insert_after`
    pending: Vec<u32>,
}

fn empty_bbox<T: Float>() -> [T; 4] {
    [
        T::infinity(),
        T::infinity(),
        T::neg_infinity(),
        T::neg_infinity(),
    ]
}

fn union_bbox<T: Float>(bbox: &mut [T; 4], other: [T; 4]) {
    bbox[0] = bbox[0].min(other[0]);
    bbox[1] = bbox[1].min(other[1]);
    bbox[2] = bbox[2].max(other[2]);
    bbox[3] = bbox[3].max(other[3]);
}

impl<T: Float> HoleBlockIndex<T> {
    fn new() -> Self {
        Self {
            bboxes: Vec::new(),
            heads: Vec::new(),
            block_chunks: Vec::new(),
            chunk_bboxes: Vec::new(),
            chunk_lens: Vec::new(),
            chunk_members: Vec::new(),
            chunk_order: Vec::new(),
            pending: Vec::new(),
        }
    }

    fn reset(&mut self, max_nodes: usize, num_holes: usize) {
        self.bboxes.clear();
        self.heads.clear();
        self.block_chunks.clear();
        self.chunk_bboxes.clear();
        self.chunk_lens.clear();
        self.chunk_order.clear();

        let indexed_nodes = max_nodes.saturating_add(num_holes.saturating_mul(2));
        // one partial block per indexed segment, plus one detached tail per merge
        let max_blocks = indexed_nodes
            .div_ceil(HOLE_BLOCK_SIZE)
            .saturating_add(num_holes.saturating_mul(2))
            .saturating_add(2);
        self.bboxes.reserve(max_blocks);
        self.heads.reserve(max_blocks);
        self.block_chunks.reserve(max_blocks);
    }

    /// Index the ring run `head..stop`; `head == stop` means the whole ring.
    /// Returns the last new block; the caller places the new blocks in chunks.
    fn index_segment(
        &mut self,
        nodes: &mut [Node<T>],
        head_i: NodeOffset,
        stop_i: NodeOffset,
    ) -> usize {
        let mut p_i = head_i;
        loop {
            let block = self.bboxes.len();
            let block_z = i32::try_from(block).expect("too many hole index blocks");
            self.heads.push(p_i);
            self.block_chunks.push(u32::MAX);

            let [x0, y0] = node!(nodes, p_i).xy;
            let mut min_x = x0;
            let mut min_y = y0;
            let mut max_x = x0;
            let mut max_y = y0;
            let mut count = 0;

            loop {
                let p = node_mut!(nodes, p_i);
                let next_i = p.next_i;
                p.z = block_z;

                let [next_x, next_y] = node!(nodes, next_i).xy;
                min_x = min_x.min(next_x);
                min_y = min_y.min(next_y);
                max_x = max_x.max(next_x);
                max_y = max_y.max(next_y);

                p_i = next_i;
                count += 1;
                if count == HOLE_BLOCK_SIZE || p_i == stop_i {
                    break;
                }
            }

            self.bboxes.push([min_x, min_y, max_x, max_y]);
            if p_i == stop_i {
                return block;
            }
        }
    }

    fn index_outer(&mut self, nodes: &mut [Node<T>], outer_i: NodeOffset) {
        let last = self.index_segment(nodes, outer_i, outer_i);
        for block in 0..=last {
            if block % CHUNK_FILL == 0 {
                let chunk = self.new_chunk();
                self.chunk_order.push(chunk as u32);
            }
            self.push_member(self.chunk_lens.len() - 1, block as u32);
        }
    }

    /// Index a hole just merged at `bridge` (the ring run `bridge..stop`) and place its
    /// blocks right after the block that owned `bridge`, where the hole now sits in the ring.
    fn index_merged_hole(
        &mut self,
        nodes: &mut [Node<T>],
        bridge_i: NodeOffset,
        stop_i: NodeOffset,
    ) {
        let old_block = node!(nodes, bridge_i).z;
        let first = self.bboxes.len() as u32;
        let last = self.index_segment(nodes, bridge_i, stop_i) as u32;
        let tail = self.detach_tail(nodes, old_block, stop_i).map(|b| b as u32);
        let replace = Self::live_head(&mut self.heads, nodes, old_block as usize).is_none();
        self.insert_after(old_block as usize, first..=last, tail, replace);
    }

    fn new_chunk(&mut self) -> usize {
        let chunk = self.chunk_lens.len();
        self.chunk_lens.push(0);
        self.chunk_bboxes.push(empty_bbox());
        let slots_end = (chunk + 1) * CHUNK_CAPACITY;
        if self.chunk_members.len() < slots_end {
            self.chunk_members.resize(slots_end, 0);
        }
        chunk
    }

    fn push_member(&mut self, chunk: usize, block: u32) {
        let len = self.chunk_lens[chunk] as usize;
        self.chunk_members[chunk * CHUNK_CAPACITY + len] = block;
        self.chunk_lens[chunk] += 1;
        self.block_chunks[block as usize] = chunk as u32;
        union_bbox(&mut self.chunk_bboxes[chunk], self.bboxes[block as usize]);
    }

    fn chunk_range(&self, chunk: usize) -> core::ops::Range<usize> {
        let start = chunk * CHUNK_CAPACITY;
        start..start + self.chunk_lens[chunk] as usize
    }

    /// Place the new blocks `new` followed by `tail` (in ring order) right after `block`.
    /// If its chunk overflows, the chunk keeps the blocks before the insertion point
    /// and the rest spill into new chunks that follow it in ring order.
    fn insert_after(
        &mut self,
        block: usize,
        new: core::ops::RangeInclusive<u32>,
        tail: Option<u32>,
        replace: bool,
    ) {
        let chunk = self.block_chunks[block] as usize;
        let range = self.chunk_range(chunk);
        let at = range.start
            + self.chunk_members[range.clone()]
                .iter()
                .position(|&b| b as usize == block)
                .expect("block belongs to its chunk")
            + usize::from(!replace);
        let removed = usize::from(replace);
        let n = (new.end() - new.start() + 1) as usize + usize::from(tail.is_some());

        if range.len() + n - removed <= CHUNK_CAPACITY {
            self.chunk_members
                .copy_within(at + removed..range.end, at + n);
            for (slot, b) in (at..).zip(new.chain(tail)) {
                self.chunk_members[slot] = b;
                self.block_chunks[b as usize] = chunk as u32;
                union_bbox(&mut self.chunk_bboxes[chunk], self.bboxes[b as usize]);
            }
            self.chunk_lens[chunk] += (n - removed) as u32;
            return;
        }

        self.pending.clear();
        self.pending.extend(new.chain(tail));
        self.pending
            .extend_from_slice(&self.chunk_members[at + removed..range.end]);
        let kept = at - range.start;
        self.chunk_lens[chunk] = 0;
        self.chunk_bboxes[chunk] = empty_bbox();
        for k in range.start..at {
            let b = self.chunk_members[k];
            self.push_member(chunk, b);
        }

        let first_new = self.chunk_lens.len();
        let mut target = chunk;
        let mut room = CHUNK_FILL.saturating_sub(kept);
        for k in 0..self.pending.len() {
            if room == 0 {
                target = self.new_chunk();
                room = CHUNK_FILL;
            }
            let b = self.pending[k];
            self.push_member(target, b);
            room -= 1;
        }

        let order_at = self
            .chunk_order
            .iter()
            .position(|&c| c as usize == chunk)
            .expect("chunk is listed in ring order")
            + 1;
        self.chunk_order.splice(
            order_at..order_at,
            first_new as u32..self.chunk_lens.len() as u32,
        );
    }

    fn grow(&mut self, block: usize, [x, y]: [T; 2]) {
        let point = [x, y, x, y];
        union_bbox(&mut self.bboxes[block], point);
        union_bbox(
            &mut self.chunk_bboxes[self.block_chunks[block] as usize],
            point,
        );
    }

    /// First live node of the block, or `None` once none of its nodes are left.
    ///
    /// Removed nodes keep their links, so skipping forward from a removed head
    /// reaches either the block's next survivor or a node owned elsewhere. Takes
    /// only `heads`, so a scan can keep iterating a chunk's members meanwhile.
    fn live_head(heads: &mut [NodeOffset], nodes: &[Node<T>], block: usize) -> Option<NodeOffset> {
        let mut head_i = heads[block];
        let mut prev_i = node!(nodes, head_i).prev_i;
        while node!(nodes, prev_i).next_i != head_i {
            head_i = node!(nodes, head_i).next_i;
            prev_i = node!(nodes, head_i).prev_i;
        }
        heads[block] = head_i;
        (node!(nodes, head_i).z == block as i32).then_some(head_i)
    }

    /// Merging a hole at `bridge` re-owns the bridge node, which cuts its former
    /// block in two. Give the part after the bridge (starting at `tail`) a block
    /// of its own so it stays reachable; it inherits the old bbox, which still
    /// covers all of its edges.
    fn detach_tail(
        &mut self,
        nodes: &mut [Node<T>],
        old_block: i32,
        tail_i: NodeOffset,
    ) -> Option<usize> {
        if node!(nodes, tail_i).z != old_block {
            return None;
        }
        let block = self.bboxes.len();
        let block_z = i32::try_from(block).expect("too many hole index blocks");
        self.bboxes.push(self.bboxes[old_block as usize]);
        self.heads.push(tail_i);
        self.block_chunks.push(u32::MAX);
        let mut p_i = tail_i;
        while node!(nodes, p_i).z == old_block {
            let p = node_mut!(nodes, p_i);
            p.z = block_z;
            p_i = p.next_i;
        }
        Some(block)
    }
}

impl<T: Float> Node<T> {
    const PLACEHOLDER_OFFSET: NodeOffset =
        NodeOffset::new(core::mem::size_of::<Self>() as u32).unwrap();

    fn new(i: u32, xy: [T; 2]) -> Self {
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
    fn index(&self) -> u32 {
        self.i_steiner & INDEX_MASK
    }

    #[inline(always)]
    fn is_steiner(&self) -> bool {
        self.i_steiner & STEINER_BIT != 0
    }

    #[inline(always)]
    fn set_steiner(&mut self) {
        self.i_steiner |= STEINER_BIT;
    }
}

/// Instance of the earcut algorithm.
pub struct Earcut<T: Float> {
    data: Vec<[T; 2]>,
    nodes: Vec<Node<T>>,
    queue: Vec<(NodeOffset, T)>,
    sort_queue: Vec<(i32, NodeOffset)>,
    sort_scratch: Vec<(i32, NodeOffset)>,
    /// halves of split polygons waiting to be triangulated, so deeply nested
    /// splits don't grow the call stack
    split_stack: Vec<NodeOffset>,
    /// per-node cached blocking reflex vertex from the last failed ear test
    witnesses: Vec<Option<NodeOffset>>,
    reflex_index: ReflexBlockIndex<T>,
    rings_area: T,
    triangles_area: T,
    hole_blocks: HoleBlockIndex<T>,
}

impl<T: Float> Default for Earcut<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Float> Earcut<T> {
    /// Creates a new instance of the earcut algorithm.
    ///
    /// You can reuse a single instance for multiple triangulations to reduce memory allocations.
    pub fn new() -> Self {
        Self {
            data: Vec::new(),
            nodes: Vec::new(),
            queue: Vec::new(),
            sort_queue: Vec::new(),
            sort_scratch: Vec::new(),
            split_stack: Vec::new(),
            witnesses: Vec::new(),
            reflex_index: ReflexBlockIndex::new(),
            rings_area: T::zero(),
            triangles_area: T::zero(),
            hole_blocks: HoleBlockIndex::new(),
        }
    }

    /// Returns the relative area difference from the last triangulation.
    /// The result can differ from [`deviation`] due to rounding. With no triangles,
    /// even a small nonzero ring area counts as a mismatch.
    ///
    /// Areas are accumulated during [`earcut`](Self::earcut) or
    /// [`earcut_slice`](Self::earcut_slice). Each call replaces the previous
    /// result, initially zero. If the outer ring collapses to one or two
    /// vertices, holes are ignored. For modified triangles, use [`deviation`].
    pub fn last_deviation(&self) -> T {
        if self.triangles_area == self.rings_area {
            T::zero()
        } else {
            ((self.triangles_area - self.rings_area) / self.rings_area).abs()
        }
    }

    fn reset(&mut self, capacity: usize) {
        self.nodes.clear();
        self.nodes.reserve(capacity);
        self.nodes
            .push(Node::new(0, [T::infinity(), T::infinity()])); // dummy node
    }

    /// Performs the earcut triangulation on a polygon.
    ///
    /// The API is similar to the original JavaScript implementation, except you can provide a vector for the output indices.
    ///
    /// # Compatibility
    ///
    /// The triangulation and index order are not guaranteed to match
    /// mapbox/earcut 3.3.0. Ties between candidates
    /// for a hole bridge may be resolved differently.
    ///
    /// # Panics
    ///
    /// - if `hole_indices` contains a value greater than the number of
    ///   vertices in `data`, or is not monotonically non-decreasing.
    /// - if the internal node storage exceeds the `u32` byte-offset capacity
    pub fn earcut<N: Index>(
        &mut self,
        data: impl IntoIterator<Item = [T; 2]>,
        hole_indices: &[N],
        triangles_out: &mut Vec<N>,
    ) {
        self.data.clear();
        self.data.extend(data);
        let data = core::mem::take(&mut self.data);
        self.earcut_slice(&data, hole_indices, triangles_out);
        self.data = data;
    }

    /// Same as [`earcut`](Self::earcut), but takes the vertices as a slice, which is
    /// read in place instead of being copied into an internal buffer first.
    ///
    /// # Compatibility
    ///
    /// Same as [`earcut`](Self::earcut).
    ///
    /// # Panics
    ///
    /// Same as [`earcut`](Self::earcut).
    #[inline(always)]
    pub fn earcut_slice<N: Index>(
        &mut self,
        data: &[[T; 2]],
        hole_indices: &[N],
        triangles_out: &mut Vec<N>,
    ) {
        triangles_out.clear();
        self.run(data, hole_indices, triangles_out);
    }

    #[deprecated(since = "0.4.10", note = "internal entry point; call `earcut` instead")]
    pub fn earcut_impl<N: Index>(&mut self, hole_indices: &[N], triangles_out: &mut Vec<N>) {
        let data = core::mem::take(&mut self.data);
        self.run(&data, hole_indices, triangles_out);
        self.data = data;
    }

    #[inline]
    fn run<N: Index>(&mut self, data: &[[T; 2]], hole_indices: &[N], triangles_out: &mut Vec<N>) {
        self.rings_area = T::zero();
        self.triangles_area = T::zero();
        if data.len() < 3 {
            return;
        }
        assert!(data.len() <= INDEX_MASK as usize + 1);

        triangles_out.reserve(data.len().saturating_mul(3));
        self.reset(data.len() / 2 * 3);

        let has_holes = !hole_indices.is_empty();
        let outer_len: usize = if has_holes {
            hole_indices[0].into_usize()
        } else {
            data.len()
        };

        // create nodes
        let Some(mut outer_node_i) = self.linked_list(data, 0, outer_len, true) else {
            return;
        };
        let outer_node = node!(self.nodes, outer_node_i);
        if outer_node.next_i == outer_node.prev_i {
            return;
        }
        if has_holes {
            outer_node_i = self.eliminate_holes(data, hole_indices, outer_node_i);
        }

        let mut min_x = T::zero();
        let mut min_y = T::zero();
        let mut inv_size = T::zero();

        // if the shape is large enough, we'll use z-order blocked reflex indexing later; calculate polygon bbox
        if data.len() > Z_ORDER_THRESHOLD {
            let [x0, y0] = data[0];
            let (mut mnx, mut mny, mut mxx, mut mxy) = (x0, y0, x0, y0);
            for &[x, y] in &data[1..outer_len] {
                mnx = T::min(mnx, x);
                mny = T::min(mny, y);
                mxx = T::max(mxx, x);
                mxy = T::max(mxy, y);
            }
            min_x = mnx;
            min_y = mny;
            // minX, minY and invSize are later used to transform coords into integers for z-order calculation
            inv_size = (mxx - mnx).max(mxy - mny);
            if inv_size != T::zero() {
                inv_size = T::from(32767.0).unwrap() / inv_size;
            }
        }

        self.split_stack.clear();
        let mut start_i = Some(outer_node_i);
        while let Some(ear_i) = start_i {
            let area = earcut_linked(
                &mut self.nodes,
                ear_i,
                triangles_out,
                min_x,
                min_y,
                inv_size,
                &mut self.sort_queue,
                &mut self.sort_scratch,
                &mut self.split_stack,
                &mut self.witnesses,
                &mut self.reflex_index,
            );
            self.triangles_area = self.triangles_area + area;
            start_i = self.split_stack.pop();
        }
    }

    /// create a circular doubly linked list from polygon points in the specified winding order
    fn linked_list(
        &mut self,
        data: &[[T; 2]],
        start: usize,
        end: usize,
        clockwise: bool,
    ) -> Option<NodeOffset> {
        let data = &data[start..end];
        if data.is_empty() {
            return None;
        }

        let mut last_i: Option<NodeOffset> = None;
        let iter = data.iter().enumerate();

        let sum = signed_area(data);
        // Only the outer ring is requested clockwise.
        self.rings_area = if clockwise {
            sum.abs()
        } else {
            self.rings_area - sum.abs()
        };
        if clockwise == (sum > T::zero()) {
            for (i, &xy) in iter {
                let idx = start + i;
                last_i = Some(insert_node(&mut self.nodes, idx as u32, xy, last_i));
            }
        } else {
            for (i, &xy) in iter.rev() {
                let idx = start + i;
                last_i = Some(insert_node(&mut self.nodes, idx as u32, xy, last_i));
            }
        };

        if let Some(li) = last_i {
            let last = node!(self.nodes, li);
            if equals(last, node!(self.nodes, last.next_i)) {
                let (prev_i, next_i) = (last.prev_i, last.next_i);
                remove_node(&mut self.nodes, prev_i, next_i);
                last_i = Some(next_i);
            }
        }

        last_i
    }

    /// link every hole into the outer loop, producing a single-ring polygon without holes
    #[inline(never)]
    fn eliminate_holes<N: Index>(
        &mut self,
        data: &[[T; 2]],
        hole_indices: &[N],
        mut outer_node_i: NodeOffset,
    ) -> NodeOffset {
        self.queue.clear();
        for (i, hi) in hole_indices.iter().enumerate() {
            let start = (*hi).into_usize();
            let end = if i < hole_indices.len() - 1 {
                hole_indices[i + 1].into_usize()
            } else {
                data.len()
            };
            if let Some(list_i) = self.linked_list(data, start, end, false) {
                let list = &mut node_mut!(self.nodes, list_i);
                if list_i == list.next_i {
                    list.set_steiner();
                }
                let (leftmost_i, leftmost) = get_leftmost(&self.nodes, list_i);
                self.queue.push((leftmost_i, leftmost.xy[0]));
            }
        }

        self.queue.sort_by(|(ai, ax), (bi, bx)| {
            // compareXYSlope
            match ax.partial_cmp(bx) {
                Some(Ordering::Equal) => {}
                Some(ordering) => return ordering,
                None => return Ordering::Equal,
            }
            // when the left-most point of 2 holes meet at a vertex, sort the holes counterclockwise so that when we find
            // the bridge to the outer shell is always the point that they meet at.
            let a = node!(self.nodes, *ai);
            let b = node!(self.nodes, *bi);
            match a.xy[1].partial_cmp(&b.xy[1]) {
                Some(Ordering::Equal) => {}
                Some(ordering) => return ordering,
                None => return Ordering::Equal,
            };
            let a_next = node!(self.nodes, a.next_i);
            let b_next = node!(self.nodes, b.next_i);
            let a_slope = (a_next.xy[1] - a.xy[1]) / (a_next.xy[0] - a.xy[0]);
            let b_slope = (b_next.xy[1] - b.xy[1]) / (b_next.xy[0] - b.xy[0]);
            a_slope.partial_cmp(&b_slope).unwrap_or(Ordering::Equal)
        });

        // Keep the initial ring anchor on the direct path so candidate ties
        // use the same traversal order as the indexed path.
        if data.len() <= DIRECT_BRIDGE_MAX_VERTICES && hole_indices.len() <= DIRECT_BRIDGE_MAX_HOLES
        {
            self.hole_blocks.chunk_order.clear();
            self.hole_blocks.heads.clear();
            self.hole_blocks.heads.push(outer_node_i);
        } else {
            self.hole_blocks.reset(data.len(), hole_indices.len());
            self.hole_blocks.index_outer(&mut self.nodes, outer_node_i);
        }

        // Process holes from left to right. Each merged hole extends the
        // append-only block index used by subsequent bridge searches.
        for i in 0..self.queue.len() {
            let q = self.queue[i].0;
            outer_node_i = eliminate_hole(&mut self.nodes, q, outer_node_i, &mut self.hole_blocks);
        }

        // Collapse collinear/coincident points across the whole merged ring
        // once before clipping.
        filter_points(&mut self.nodes, outer_node_i, None, None, None).0
    }
}

/// main ear slicing loop which triangulates a polygon (given as a linked list)
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn earcut_linked<T: Float, N: Index>(
    nodes: &mut Vec<Node<T>>,
    ear_i: NodeOffset,
    triangles: &mut Vec<N>,
    min_x: T,
    min_y: T,
    inv_size: T,
    sort_queue: &mut Vec<(i32, NodeOffset)>,
    sort_scratch: &mut Vec<(i32, NodeOffset)>,
    split_stack: &mut Vec<NodeOffset>,
    witnesses: &mut Vec<Option<NodeOffset>>,
    reflex_index: &mut ReflexBlockIndex<T>,
) -> T {
    if inv_size != T::zero() {
        earcut_linked_impl::<T, N, MODE_BLOCKED>(
            nodes,
            ear_i,
            triangles,
            min_x,
            min_y,
            inv_size,
            sort_queue,
            sort_scratch,
            split_stack,
            witnesses,
            reflex_index,
        )
    } else if nodes.len() > LINEAR_MAX_NODES {
        earcut_linked_impl::<T, N, MODE_FLAT>(
            nodes,
            ear_i,
            triangles,
            min_x,
            min_y,
            inv_size,
            sort_queue,
            sort_scratch,
            split_stack,
            witnesses,
            reflex_index,
        )
    } else {
        earcut_linked_impl::<T, N, MODE_LINEAR>(
            nodes,
            ear_i,
            triangles,
            min_x,
            min_y,
            inv_size,
            sort_queue,
            sort_scratch,
            split_stack,
            witnesses,
            reflex_index,
        )
    }
}

#[inline(always)]
fn node_idx<N>(offset: NodeOffset) -> usize {
    offset.get() as usize / core::mem::size_of::<N>()
}

#[inline(always)]
fn witness_still_blocks<T: Float>(
    nodes: &[Node<T>],
    a: &Node<T>,
    b: &Node<T>,
    c: &Node<T>,
    w_i: NodeOffset,
) -> bool {
    let w = node!(nodes, w_i);
    let w_prev = node!(nodes, w.prev_i);
    w_prev.next_i == w_i
        && !ptr::eq(w, c)
        && point_in_triangle_except_first(a.xy, b.xy, c.xy, w.xy)
        && area(w_prev, w, node!(nodes, w.next_i)) >= T::zero()
}

#[allow(clippy::too_many_arguments)]
fn earcut_linked_impl<T: Float, N: Index, const MODE: u8>(
    nodes: &mut Vec<Node<T>>,
    ear_i: NodeOffset,
    triangles: &mut Vec<N>,
    min_x: T,
    min_y: T,
    inv_size: T,
    sort_queue: &mut Vec<(i32, NodeOffset)>,
    sort_scratch: &mut Vec<(i32, NodeOffset)>,
    split_stack: &mut Vec<NodeOffset>,
    witnesses: &mut Vec<Option<NodeOffset>>,
    reflex_index: &mut ReflexBlockIndex<T>,
) -> T {
    let indexed = MODE != MODE_LINEAR;
    let blocked = MODE == MODE_BLOCKED;
    let mut ear_i = ear_i;

    // Build the selected reflex index; returns true if the ring is strictly convex.
    let mut convex = match MODE {
        MODE_BLOCKED => reflex_index.build(
            nodes,
            ear_i,
            min_x,
            min_y,
            inv_size,
            sort_queue,
            sort_scratch,
            witnesses,
        ),
        MODE_FLAT => reflex_index.build_flat(nodes, ear_i, witnesses),
        _ => false,
    };

    let mut sum = T::zero();
    let mut stop_i = ear_i;
    let mut cured = false;
    let mut just_clipped = false;

    // iterate through ears, slicing them one by one
    loop {
        let ear = node!(nodes, ear_i);
        if ear.prev_i == ear.next_i {
            break;
        }
        let prev_i = ear.prev_i;
        let ni = ear.next_i;

        let prev = node!(nodes, prev_i);
        let next = node!(nodes, ni);
        let ear_area = area(prev, ear, next);
        if indexed && just_clipped && !convex {
            if blocked {
                reflex_index.update_vertex(nodes, ear_i, ear_area, min_x, min_y, inv_size);
            } else {
                reflex_index.update_vertex_flat(nodes, ear_i, ear_area);
            }
            if reflex_index.is_empty() {
                convex = true;
            }
        }
        just_clipped = false;
        let ear = node!(nodes, ear_i);
        let prev = node!(nodes, prev_i);
        let next = node!(nodes, ni);

        let is_valid_ear = if ear_area < T::zero() {
            if convex {
                true
            } else if indexed {
                let w_slot = node_idx::<Node<T>>(ear_i);
                if let Some(w_i) = witnesses[w_slot]
                    && witness_still_blocks(nodes, prev, ear, next, w_i)
                {
                    false
                } else {
                    let blocker = if blocked {
                        reflex_index.find_blocker(nodes, prev, ear, next, min_x, min_y, inv_size)
                    } else {
                        reflex_index.find_blocker_flat(nodes, prev, ear, next)
                    };
                    if let Some(blocker_i) = blocker {
                        witnesses[w_slot] = Some(blocker_i);
                        false
                    } else {
                        true
                    }
                }
            } else {
                is_ear(nodes, prev, ear, next)
            }
        } else {
            false
        };
        if is_valid_ear {
            sum = sum - ear_area;
            let next_idx = next.index();

            // cut off the triangle
            triangles.extend([
                N::from_usize(prev.index() as usize),
                N::from_usize(ear.index() as usize),
                N::from_usize(next_idx as usize),
            ]);

            remove_node(nodes, prev_i, ni);
            if indexed && !convex {
                let prev = node!(nodes, prev_i);
                let prev_area = area(node!(nodes, prev.prev_i), prev, node!(nodes, ni));
                if blocked {
                    reflex_index.update_vertex(nodes, prev_i, prev_area, min_x, min_y, inv_size);
                } else {
                    reflex_index.update_vertex_flat(nodes, prev_i, prev_area);
                }
                if reflex_index.is_empty() {
                    convex = true;
                } else {
                    just_clipped = true;
                }
            }

            (ear_i, stop_i) = (ni, ni);

            continue;
        }

        if indexed && convex {
            // Only possible on self-intersecting rings where every initial vertex had negative area.
            convex = if blocked {
                reflex_index.build(
                    nodes,
                    ear_i,
                    min_x,
                    min_y,
                    inv_size,
                    sort_queue,
                    sort_scratch,
                    witnesses,
                )
            } else {
                reflex_index.build_flat(nodes, ear_i, witnesses)
            };
        } else {
            convex = false;
        }
        ear_i = ni;

        // if we looped through the whole remaining polygon and can't find any more ears
        if ear_i == stop_i {
            // Filtering a point can expose another removable point or a new
            // ear, so keep clipping while filtering makes progress.
            let reflex_opt = if indexed && !convex {
                Some((&mut *reflex_index, blocked, min_x, min_y, inv_size))
            } else {
                None
            };
            let (filtered_i, filtered_out) = filter_points(nodes, ear_i, None, None, reflex_opt);
            ear_i = filtered_i;
            if filtered_out {
                stop_i = ear_i;
                continue;
            }

            // Cure local self-intersections once before falling back to a
            // polygon split.
            if !cured {
                let reflex_opt = if indexed && !convex {
                    Some((&mut *reflex_index, blocked, min_x, min_y, inv_size))
                } else {
                    None
                };
                ear_i = cure_local_intersections(nodes, ear_i, triangles, &mut sum, reflex_opt);
                stop_i = ear_i;
                cured = true;
                continue;
            }

            split_earcut(nodes, ear_i, split_stack);
            break;
        }
    }
    sum
}

/// Returns true if no other vertex blocks this convex ear.
fn is_ear<T: Float>(nodes: &[Node<T>], a: &Node<T>, b: &Node<T>, c: &Node<T>) -> bool {
    // triangle bbox
    let x0 = a.xy[0].min(b.xy[0].min(c.xy[0]));
    let y0 = a.xy[1].min(b.xy[1].min(c.xy[1]));
    let x1 = a.xy[0].max(b.xy[0].max(c.xy[0]));
    let y1 = a.xy[1].max(b.xy[1].max(c.xy[1]));

    let mut p = node!(nodes, c.next_i);
    let mut p_prev = c;
    while !ptr::eq(p, a) {
        let p_next = node!(nodes, p.next_i);
        if (p.xy[0] >= x0 && p.xy[0] <= x1 && p.xy[1] >= y0 && p.xy[1] <= y1)
            && point_in_triangle_except_first(a.xy, b.xy, c.xy, p.xy)
            && area(p_prev, p, p_next) >= T::zero()
        {
            return false;
        }
        (p_prev, p) = (p, p_next);
    }
    true
}

/// go through all polygon nodes and cure small local self-intersections
fn cure_local_intersections<T: Float, N: Index>(
    nodes: &mut [Node<T>],
    mut start_i: NodeOffset,
    triangles: &mut Vec<N>,
    sum: &mut T,
    mut reflex: Option<(&mut ReflexBlockIndex<T>, bool, T, T, T)>,
) -> NodeOffset {
    let mut p_i = start_i;
    let mut cured = false;
    loop {
        let p = node!(nodes, p_i);
        let p_next_i = p.next_i;
        let p_next = node!(nodes, p_next_i);
        let b_i = p_next.next_i;
        let a_i = p.prev_i;
        let a = node!(nodes, a_i);
        let b = node!(nodes, b_i);

        if !equals(a, b)
            && intersects(a, p, p_next, b, false)
            && locally_inside(nodes, a, b)
            && locally_inside(nodes, b, a)
        {
            triangles.extend([
                N::from_usize(a.index() as usize),
                N::from_usize(p.index() as usize),
                N::from_usize(b.index() as usize),
            ]);

            *sum = *sum + area(a, p, b).abs();
            let b_next_i = b.next_i;
            let (p_prev_i, p_next_i2) = (p.prev_i, p.next_i);
            if let Some((reflex, hashed, ..)) = reflex.as_mut() {
                if *hashed {
                    reflex.remove(nodes, p_i);
                } else {
                    reflex.remove_flat(nodes, p_i);
                }
            }
            remove_node(nodes, p_prev_i, p_next_i2);
            let pn = node!(nodes, p_next_i);
            let (pn_prev_i, pn_next_i) = (pn.prev_i, pn.next_i);
            if let Some((reflex, hashed, ..)) = reflex.as_mut() {
                if *hashed {
                    reflex.remove(nodes, p_next_i);
                } else {
                    reflex.remove_flat(nodes, p_next_i);
                }
            }
            remove_node(nodes, pn_prev_i, pn_next_i);
            if let Some((reflex, hashed, min_x, min_y, inv_size)) = reflex.as_mut() {
                if *hashed {
                    reflex.refresh_vertex(nodes, a_i, *min_x, *min_y, *inv_size);
                    reflex.refresh_vertex(nodes, b_i, *min_x, *min_y, *inv_size);
                } else {
                    reflex.refresh_vertex_flat(nodes, a_i);
                    reflex.refresh_vertex_flat(nodes, b_i);
                }
            }

            (p_i, start_i) = (b_next_i, b_i);
            cured = true;
        } else {
            p_i = p.next_i;
        }

        if p_i == start_i {
            return if cured {
                filter_points(nodes, p_i, None, None, reflex).0
            } else {
                p_i
            };
        }
    }
}

/// try splitting polygon into two; both halves are queued on `split_stack` to be
/// triangulated independently, `a` on top so it is triangulated first
fn split_earcut<T: Float>(
    nodes: &mut Vec<Node<T>>,
    start_i: NodeOffset,
    split_stack: &mut Vec<NodeOffset>,
) {
    // look for a valid diagonal that divides the polygon into two
    let mut ai = start_i;
    let mut a = node!(nodes, ai);
    loop {
        let a_next = node!(nodes, a.next_i);
        let a_prev = node!(nodes, a.prev_i);
        let mut bi = a_next.next_i;

        while bi != a.prev_i {
            let b = node!(nodes, bi);
            if a.index() != b.index() && is_valid_diagonal(nodes, a, b, a_next, a_prev) {
                // split the polygon in two by the diagonal
                let mut ci = split_polygon(nodes, ai, bi);

                // filter colinear points around the cuts
                let end_i = Some(node!(nodes, ai).next_i);
                ai = filter_points(nodes, ai, end_i, None, None).0;
                let end_i = Some(node!(nodes, ci).next_i);
                ci = filter_points(nodes, ci, end_i, None, None).0;

                // queue both halves for earcut, a on top so it's triangulated first
                split_stack.extend([ci, ai]);
                return;
            }
            bi = b.next_i;
        }

        ai = a.next_i;
        if ai == start_i {
            return;
        }
        a = a_next;
    }
}

/// Sort a large z-order queue with four stable byte-wise radix passes.
fn sort_by_z(order: &mut [(i32, NodeOffset)], scratch: &mut Vec<(i32, NodeOffset)>) {
    const RADIX_MIN_LEN: usize = 512;
    let n = order.len();
    if n < RADIX_MIN_LEN {
        order.sort_unstable_by_key(|&(z, _)| z);
        return;
    }

    #[inline(always)]
    fn scatter(
        src: &[(i32, NodeOffset)],
        dst: &mut [(i32, NodeOffset)],
        shift: u32,
        offsets: &mut [u32; 256],
    ) {
        for &item in src {
            let bucket = (item.0 as u32 >> shift & 0xff) as usize;
            dst[offsets[bucket] as usize] = item;
            offsets[bucket] += 1;
        }
    }

    let mut counts = [[0u32; 256]; 4];
    for &(z, _) in order.iter() {
        let key = z as u32;
        counts[0][(key & 0xff) as usize] += 1;
        counts[1][(key >> 8 & 0xff) as usize] += 1;
        counts[2][(key >> 16 & 0xff) as usize] += 1;
        counts[3][(key >> 24 & 0xff) as usize] += 1;
    }

    scratch.resize(n, order[0]);
    let mut in_order = true;
    for (pass, counts) in counts.iter().enumerate() {
        if counts.iter().any(|&count| count as usize == n) {
            continue;
        }
        let mut offsets = [0u32; 256];
        let mut sum = 0;
        for (offset, &count) in offsets.iter_mut().zip(counts.iter()) {
            *offset = sum;
            sum += count;
        }
        let shift = pass as u32 * 8;
        if in_order {
            scatter(order, scratch, shift, &mut offsets);
        } else {
            scatter(scratch, order, shift, &mut offsets);
        }
        in_order = !in_order;
    }
    if !in_order {
        order.copy_from_slice(scratch);
    }
}

/// find the leftmost node of a polygon ring
fn get_leftmost<T: Float>(nodes: &[Node<T>], start_i: NodeOffset) -> (NodeOffset, &Node<T>) {
    let mut p_i = start_i;
    let mut p = node!(nodes, p_i);
    let mut leftmost_i = start_i;
    let mut leftmost = p;

    loop {
        if p.xy[0] < leftmost.xy[0] || (p.xy[0] == leftmost.xy[0] && p.xy[1] < leftmost.xy[1]) {
            (leftmost_i, leftmost) = (p_i, p);
        }
        p_i = p.next_i;
        if p_i == start_i {
            return (leftmost_i, leftmost);
        }
        p = node!(nodes, p_i);
    }
}

/// check if a diagonal between two polygon nodes is valid (lies in polygon interior)
fn is_valid_diagonal<T: Float>(
    nodes: &[Node<T>],
    a: &Node<T>,
    b: &Node<T>,
    a_next: &Node<T>,
    a_prev: &Node<T>,
) -> bool {
    if a_next.index() == b.index() || a_prev.index() == b.index() {
        return false;
    }

    let b_next = node!(nodes, b.next_i);
    let b_prev = node!(nodes, b.prev_i);

    let zero_length_valid =
        equals(a, b) && area(a_prev, a, a_next) > T::zero() && area(b_prev, b, b_next) > T::zero();

    (zero_length_valid
        || (locally_inside(nodes, a, b)
            && locally_inside(nodes, b, a)
            // does not create opposite-facing sectors
            && (area(a_prev, a, b_prev) != T::zero() || area(a, b_prev, b) != T::zero())))
        && !intersects_polygon(nodes, a, b)
        && (zero_length_valid || middle_inside(nodes, a, b))
}

/// check if two segments intersect; optionally include collinear boundary touches
fn intersects<T: Float>(
    p1: &Node<T>,
    q1: &Node<T>,
    p2: &Node<T>,
    q2: &Node<T>,
    include_boundary: bool,
) -> bool {
    let o1 = area(p1, q1, p2);
    let o2 = area(p1, q1, q2);
    let o3 = area(p2, q2, p1);
    let o4 = area(p2, q2, q1);
    let proper = ((o1 > T::zero() && o2 < T::zero()) || (o1 < T::zero() && o2 > T::zero()))
        && ((o3 > T::zero() && o4 < T::zero()) || (o3 < T::zero() && o4 > T::zero()));
    proper
        || include_boundary
            && ((o3 == T::zero() && on_segment(p2, p1, q2))
                || (o4 == T::zero() && on_segment(p2, q1, q2))
                || (o2 == T::zero() && on_segment(p1, q2, q1))
                || (o1 == T::zero() && on_segment(p1, p2, q1)))
}

/// check if a polygon diagonal intersects any polygon segments
fn intersects_polygon<T: Float>(nodes: &[Node<T>], a: &Node<T>, b: &Node<T>) -> bool {
    let ai = a.index();
    let bi = b.index();
    let x0 = a.xy[0].min(b.xy[0]);
    let y0 = a.xy[1].min(b.xy[1]);
    let x1 = a.xy[0].max(b.xy[0]);
    let y1 = a.xy[1].max(b.xy[1]);
    let mut p = a;
    loop {
        let p_next = node!(nodes, p.next_i);
        let pi = p.index();
        let pni = p_next.index();
        let px0 = p.xy[0].min(p_next.xy[0]);
        let py0 = p.xy[1].min(p_next.xy[1]);
        let px1 = p.xy[0].max(p_next.xy[0]);
        let py1 = p.xy[1].max(p_next.xy[1]);
        if (((pi != ai) && (pi != bi)) && ((pni != ai) && (pni != bi)))
            && px0 <= x1
            && px1 >= x0
            && py0 <= y1
            && py1 >= y0
            && intersects(p, p_next, a, b, true)
        {
            return true;
        }
        p = p_next;
        if ptr::eq(p, a) {
            return false;
        }
    }
}

/// check if the middle point of a polygon diagonal is inside the polygon
fn middle_inside<T: Float>(nodes: &[Node<T>], a: &Node<T>, b: &Node<T>) -> bool {
    let mut p = a;
    let mut inside = false;
    let two = T::one() + T::one();
    let (px, py) = ((a.xy[0] + b.xy[0]) / two, (a.xy[1] + b.xy[1]) / two);
    loop {
        let p_next = node!(nodes, p.next_i);
        inside ^= (p.xy[1] > py) != (p_next.xy[1] > py)
            && p_next.xy[1] != p.xy[1]
            && (px
                < (p_next.xy[0] - p.xy[0]) * (py - p.xy[1]) / (p_next.xy[1] - p.xy[1]) + p.xy[0]);
        p = p_next;
        if ptr::eq(p, a) {
            return inside;
        }
    }
}

/// find a bridge between vertices that connects hole with an outer ring and and link it
fn eliminate_hole<T: Float>(
    nodes: &mut Vec<Node<T>>,
    hole_i: NodeOffset,
    outer_node_i: NodeOffset,
    blocks: &mut HoleBlockIndex<T>,
) -> NodeOffset {
    let Some(bridge_i) = find_hole_bridge(nodes, node!(nodes, hole_i), outer_node_i, blocks) else {
        return outer_node_i;
    };
    let bridge_reverse_i = split_polygon(nodes, bridge_i, hole_i);

    // Index the merged hole and its two slit edges before filtering. Removed
    // collinear nodes leave conservative bboxes behind, so they cannot cause
    // a false skip in later searches.
    if blocks.chunk_order.is_empty() {
        return heal_bridge(nodes, bridge_i, bridge_reverse_i, hole_i, None);
    }

    let bridge2_i = node!(nodes, bridge_reverse_i).next_i;
    let stop_i = node!(nodes, bridge2_i).next_i;
    blocks.index_merged_hole(nodes, bridge_i, stop_i);

    heal_bridge(nodes, bridge_i, bridge_reverse_i, hole_i, Some(blocks))
}

/// heal collinear/coincident points around the two new slit edges of a merged hole
fn heal_bridge<T: Float>(
    nodes: &mut [Node<T>],
    bridge_i: NodeOffset,
    bridge_reverse_i: NodeOffset,
    hole_i: NodeOffset,
    mut blocks: Option<&mut HoleBlockIndex<T>>,
) -> NodeOffset {
    // leave bridge2 alone: dropping it as collinear would leave bridge lying on the
    // healed edge, where a later hole could bridge into it from outside its sector
    let start_i = node!(nodes, bridge_reverse_i).prev_i;
    filter_points(
        nodes,
        start_i,
        Some(bridge_reverse_i),
        blocks.as_deref_mut(),
        None,
    );

    // likewise, if bridge lies strictly between its prev and hole, healing would drop it
    // and leave bridge2 on the healed edge; skip the heal then (a spike at bridge, e.g.
    // a hole touching an outer edge, still needs it)
    let bridge = node!(nodes, bridge_i);
    let a = node!(nodes, bridge.prev_i);
    let hole = node!(nodes, hole_i);
    if area(a, bridge, hole) == T::zero()
        && (a.xy[0] - bridge.xy[0]) * (hole.xy[0] - bridge.xy[0])
            + (a.xy[1] - bridge.xy[1]) * (hole.xy[1] - bridge.xy[1])
            < T::zero()
    {
        return bridge_i;
    }

    let end_i = Some(bridge.next_i);
    filter_points(nodes, bridge_i, end_i, blocks, None).0
}

/// check if a polygon diagonal is locally inside the polygon
fn locally_inside<T: Float>(nodes: &[Node<T>], a: &Node<T>, b: &Node<T>) -> bool {
    let a_prev = node!(nodes, a.prev_i);
    let a_next = node!(nodes, a.next_i);
    if area(a_prev, a, a_next) < T::zero() {
        area(a, b, a_next) >= T::zero() && area(a, a_prev, b) >= T::zero()
    } else {
        area(a, b, a_prev) < T::zero() || area(a, a_next, b) < T::zero()
    }
}

/// David Eberly's algorithm for finding a bridge between hole and outer polygon
fn find_hole_bridge<T: Float>(
    nodes: &[Node<T>],
    hole: &Node<T>,
    outer_node_i: NodeOffset,
    blocks: &mut HoleBlockIndex<T>,
) -> Option<NodeOffset> {
    if blocks.chunk_order.is_empty() {
        let mut head_i = blocks.heads[0];
        loop {
            let prev_i = node!(nodes, head_i).prev_i;
            if node!(nodes, prev_i).next_i == head_i {
                break;
            }
            head_i = node!(nodes, head_i).next_i;
        }
        blocks.heads[0] = head_i;
        return find_hole_bridge_linear(nodes, hole, outer_node_i, head_i);
    }

    let mut qx = T::neg_infinity();
    let mut m_i: Option<NodeOffset> = None;
    let [hx, hy] = hole.xy;

    // find a segment intersected by a ray from the hole's leftmost point to the left;
    // segment's endpoint with lesser x will be potential connection point
    // unless they intersect at a vertex, then choose the vertex
    if equals(hole, node!(nodes, outer_node_i)) {
        return Some(outer_node_i);
    }

    let single_chunk = blocks.chunk_order.len() == 1;
    for ci in 0..blocks.chunk_order.len() {
        let chunk = blocks.chunk_order[ci] as usize;
        let [min_x, min_y, max_x, max_y] = blocks.chunk_bboxes[chunk];
        if !single_chunk && (hy < min_y || hy > max_y || min_x > hx || max_x <= qx) {
            continue;
        }
        let members = blocks.chunk_range(chunk);
        for &block in &blocks.chunk_members[members] {
            let block = block as usize;
            let [min_x, min_y, max_x, max_y] = blocks.bboxes[block];
            if hy < min_y || hy > max_y || min_x > hx || max_x <= qx {
                continue;
            }

            let Some(head_i) = HoleBlockIndex::live_head(&mut blocks.heads, nodes, block) else {
                continue;
            };
            // walking `next` from a live node only visits live nodes
            let mut p_i = head_i;
            loop {
                let p = node!(nodes, p_i);
                let next_i = p.next_i;
                let p_next = node!(nodes, next_i);
                if equals(hole, p_next) {
                    return Some(next_i);
                }
                if hy <= p.xy[1] && hy >= p_next.xy[1] && p_next.xy[1] != p.xy[1] {
                    let x = p.xy[0]
                        + (hy - p.xy[1]) * (p_next.xy[0] - p.xy[0]) / (p_next.xy[1] - p.xy[1]);
                    if x <= hx && x > qx {
                        qx = x;
                        m_i = Some(if p.xy[0] < p_next.xy[0] { p_i } else { next_i });
                        if x == hx {
                            return m_i;
                        }
                    }
                }
                p_i = next_i;
                if p_i == head_i || p_next.z != p.z {
                    break;
                }
            }
        }
    }

    let mut m_i = m_i?;

    // look for points inside the triangle of hole point, segment intersection and endpoint;
    // if there are no points found, we have a valid connection;
    // otherwise choose the point of the minimum angle with the ray as connection point

    let mut m = node!(nodes, m_i);
    let mxmy = m.xy;
    let mut tan_min = T::infinity();
    let triangle_min_y = hy.min(mxmy[1]);
    let triangle_max_y = hy.max(mxmy[1]);

    let (tri_a, tri_c) = if hy < mxmy[1] {
        ([hx, hy], [qx, hy])
    } else {
        ([qx, hy], [hx, hy])
    };

    for ci in 0..blocks.chunk_order.len() {
        let chunk = blocks.chunk_order[ci] as usize;
        let [min_x, min_y, max_x, max_y] = blocks.chunk_bboxes[chunk];
        if !single_chunk
            && (max_x < mxmy[0] || min_x > hx || max_y < triangle_min_y || min_y > triangle_max_y)
        {
            continue;
        }
        let members = blocks.chunk_range(chunk);
        for &block in &blocks.chunk_members[members] {
            let block = block as usize;
            let [min_x, min_y, max_x, max_y] = blocks.bboxes[block];
            if max_x < mxmy[0] || min_x > hx || max_y < triangle_min_y || min_y > triangle_max_y {
                continue;
            }

            let Some(head_i) = HoleBlockIndex::live_head(&mut blocks.heads, nodes, block) else {
                continue;
            };
            let mut p_i = head_i;
            loop {
                let p = node!(nodes, p_i);
                if p.z as usize != block {
                    break;
                }
                let next_i = p.next_i;
                if hx >= p.xy[0]
                    && p.xy[0] >= mxmy[0]
                    && hx != p.xy[0]
                    && point_in_triangle(tri_a, mxmy, tri_c, p.xy)
                {
                    let tan = (hy - p.xy[1]).abs() / (hx - p.xy[0]);
                    let p_next = node!(nodes, next_i);
                    if (locally_inside(nodes, p, hole)
                        || (p.xy[1] == hy && p_next.xy[1] == hy && p_next.xy[0] > hx))
                        && (tan < tan_min
                            || (tan == tan_min
                                && (p.xy[0] > m.xy[0]
                                    || (p.xy[0] == m.xy[0]
                                        && sector_contains_sector(nodes, m, p)))))
                    {
                        (m_i, m) = (p_i, p);
                        tan_min = tan;
                    }
                }
                p_i = next_i;
                if p_i == head_i {
                    break;
                }
            }
        }
    }

    Some(m_i)
}

// Direct ring traversal, derived from this module's bridge search.
fn find_hole_bridge_linear<T: Float>(
    nodes: &[Node<T>],
    hole: &Node<T>,
    outer_node_i: NodeOffset,
    head_i: NodeOffset,
) -> Option<NodeOffset> {
    let mut qx = T::neg_infinity();
    let mut m_i: Option<NodeOffset> = None;
    let [hx, hy] = hole.xy;

    // find a segment intersected by a ray from the hole's leftmost point to the left;
    // segment's endpoint with lesser x will be potential connection point
    // unless they intersect at a vertex, then choose the vertex
    if equals(hole, node!(nodes, outer_node_i)) {
        return Some(outer_node_i);
    }

    let mut p_i = head_i;
    loop {
        let p = node!(nodes, p_i);
        let next_i = p.next_i;
        let p_next = node!(nodes, next_i);
        if equals(hole, p_next) {
            return Some(next_i);
        }
        if hy <= p.xy[1] && hy >= p_next.xy[1] && p_next.xy[1] != p.xy[1] {
            let x = p.xy[0] + (hy - p.xy[1]) * (p_next.xy[0] - p.xy[0]) / (p_next.xy[1] - p.xy[1]);
            if x <= hx && x > qx {
                qx = x;
                m_i = Some(if p.xy[0] < p_next.xy[0] { p_i } else { next_i });
                if x == hx {
                    return m_i;
                }
            }
        }
        p_i = next_i;
        if p_i == head_i {
            break;
        }
    }

    let mut m_i = m_i?;

    // look for points inside the triangle of hole point, segment intersection and endpoint;
    // if there are no points found, we have a valid connection;
    // otherwise choose the point of the minimum angle with the ray as connection point

    let mut m = node!(nodes, m_i);
    let mxmy = m.xy;
    let mut tan_min = T::infinity();

    let (tri_a, tri_c) = if hy < mxmy[1] {
        ([hx, hy], [qx, hy])
    } else {
        ([qx, hy], [hx, hy])
    };

    let mut p_i = head_i;
    loop {
        let p = node!(nodes, p_i);
        let next_i = p.next_i;
        if hx >= p.xy[0]
            && p.xy[0] >= mxmy[0]
            && hx != p.xy[0]
            && point_in_triangle(tri_a, mxmy, tri_c, p.xy)
        {
            let tan = (hy - p.xy[1]).abs() / (hx - p.xy[0]);
            let p_next = node!(nodes, next_i);
            if (locally_inside(nodes, p, hole)
                || (p.xy[1] == hy && p_next.xy[1] == hy && p_next.xy[0] > hx))
                && (tan < tan_min
                    || (tan == tan_min
                        && (p.xy[0] > m.xy[0]
                            || (p.xy[0] == m.xy[0] && sector_contains_sector(nodes, m, p)))))
            {
                (m_i, m) = (p_i, p);
                tan_min = tan;
            }
        }
        p_i = next_i;
        if p_i == head_i {
            break;
        }
    }

    Some(m_i)
}

/// whether sector in vertex m contains sector in vertex p in the same coordinates
fn sector_contains_sector<T: Float>(nodes: &[Node<T>], m: &Node<T>, p: &Node<T>) -> bool {
    area(node!(nodes, m.prev_i), m, node!(nodes, p.prev_i)) < T::zero()
        && area(node!(nodes, p.next_i), m, node!(nodes, m.next_i)) < T::zero()
}

/// eliminate colinear or duplicate points
fn filter_points<T: Float>(
    nodes: &mut [Node<T>],
    start_i: NodeOffset,
    end_i: Option<NodeOffset>,
    mut blocks: Option<&mut HoleBlockIndex<T>>,
    mut reflex: Option<(&mut ReflexBlockIndex<T>, bool, T, T, T)>,
) -> (NodeOffset, bool) {
    let full = end_i.is_none();
    let mut end_i = end_i.unwrap_or(start_i);
    let mut filtered_out = false;

    let mut p_i = start_i;
    loop {
        let p = node!(nodes, p_i);
        let p_next = node!(nodes, p.next_i);
        let mut again = false;
        if p_i != p.next_i
            && !p.is_steiner()
            && (equals(p, p_next) || area(node!(nodes, p.prev_i), p, p_next) == T::zero())
        {
            if full || p_i == end_i {
                end_i = p.prev_i;
            }
            filtered_out = true;
            if let Some(blocks) = blocks.as_deref_mut() {
                let prev = node!(nodes, p.prev_i);
                blocks.grow(prev.z as usize, p_next.xy);
            }
            let (prev_i, next_i) = (p.prev_i, p.next_i);
            if let Some((reflex, hashed, ..)) = reflex.as_mut() {
                if *hashed {
                    reflex.remove(nodes, p_i);
                } else {
                    reflex.remove_flat(nodes, p_i);
                }
            }
            remove_node(nodes, prev_i, next_i);
            if let Some((reflex, hashed, min_x, min_y, inv_size)) = reflex.as_mut() {
                if *hashed {
                    reflex.refresh_vertex(nodes, prev_i, *min_x, *min_y, *inv_size);
                    reflex.refresh_vertex(nodes, next_i, *min_x, *min_y, *inv_size);
                } else {
                    reflex.refresh_vertex_flat(nodes, prev_i);
                    reflex.refresh_vertex_flat(nodes, next_i);
                }
            }
            p_i = prev_i;
            again = true;
        } else if full || p_i != end_i {
            p_i = p.next_i;
            again = !full;
        }

        if !again && p_i == end_i {
            return (end_i, filtered_out);
        }
    }
}

/// link two polygon vertices with a bridge; if the vertices belong to the same ring, it splits polygon into two;
/// if one belongs to the outer ring and another to a hole, it merges it into a single ring
fn split_polygon<T: Float>(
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
fn insert_node<T: Float>(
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
fn remove_node<T: Float>(nodes: &mut [Node<T>], prev_i: NodeOffset, next_i: NodeOffset) {
    node_mut!(nodes, prev_i).next_i = next_i;
    node_mut!(nodes, next_i).prev_i = prev_i;
}

/// Returns the relative difference between polygon and triangulation areas.
/// For the most recent unmodified output, see [`Earcut::last_deviation`].
///
/// # Panics
///
/// Panics if a hole index or triangle vertex index is out of bounds, or hole
/// indices are not monotonically non-decreasing.
pub fn deviation<T: Float, N: Index>(
    data: impl IntoIterator<Item = [T; 2]>,
    hole_indices: &[N],
    triangles: &[N],
) -> T {
    let data = data.into_iter().collect::<Vec<[T; 2]>>();
    let mut triangles_area = T::zero();
    for [a, b, c] in triangles
        .chunks_exact(3)
        .map(|idxs| [idxs[0], idxs[1], idxs[2]])
    {
        let a = a.into_usize();
        let b = b.into_usize();
        let c = c.into_usize();
        triangles_area = triangles_area
            + ((data[a][0] - data[c][0]) * (data[b][1] - data[a][1])
                - (data[a][0] - data[b][0]) * (data[c][1] - data[a][1]))
                .abs();
    }
    // For zero-area output, a triangle fan also avoids shoelace roundoff
    // on collinear points without masking missing triangles.
    let ring_area = |ring: &[[T; 2]]| {
        if triangles_area == T::zero() {
            deviation_ring_area(ring)
        } else {
            signed_area(ring)
        }
    };
    let has_holes = !hole_indices.is_empty();
    let outer_len = match has_holes {
        true => hole_indices[0].into_usize(),
        false => data.len(),
    };
    let polygon_area = if data.len() < 3 || outer_len < 3 {
        T::zero()
    } else {
        let mut polygon_area = ring_area(&data[..outer_len]).abs();
        if has_holes {
            for i in 0..hole_indices.len() {
                let start = hole_indices[i].into_usize();
                let end = if i < hole_indices.len() - 1 {
                    hole_indices[i + 1].into_usize()
                } else {
                    data.len()
                };
                if end - start >= 3 {
                    polygon_area = polygon_area - ring_area(&data[start..end]).abs();
                }
            }
        }
        polygon_area
    };

    // Missing or zero-area triangles are valid only for a zero-area polygon.
    if triangles_area == T::zero() {
        return if polygon_area == T::zero() {
            T::zero()
        } else {
            T::one()
        };
    }
    ((polygon_area - triangles_area) / polygon_area).abs()
}

/// Twice the signed ring area, using a local origin to avoid cancellation
/// caused by translating a small polygon to large coordinates.
fn deviation_ring_area<T: Float>(data: &[[T; 2]]) -> T {
    let [ox, oy] = data[0];
    let (mut bx, mut by) = (T::zero(), T::zero());
    let mut sum = T::zero();
    for &[x, y] in &data[1..] {
        let (ax, ay) = (x - ox, y - oy);
        sum = sum + (bx * ay - by * ax);
        (bx, by) = (ax, ay);
    }
    sum
}

/// signed area of a polygon ring (twice the geometric area)
fn signed_area<T: Float>(data: &[[T; 2]]) -> T {
    debug_assert!(!data.is_empty());
    // Measure Y relative to the ring to avoid cancellation far from the origin.
    let y0 = data[0][1];
    let [mut bx, last_y] = data[data.len() - 1];
    let mut by = last_y - y0;
    let mut sum = T::zero();
    for &[ax, y] in data {
        let ay = y - y0;
        sum = sum + (bx - ax) * (ay + by);
        (bx, by) = (ax, ay);
    }
    sum
}

/// z-order of a point given coords and inverse of the longer side of data bbox
#[inline(always)]
fn z_order<T: Float>(xy: [T; 2], min_x: T, min_y: T, inv_size: T) -> i32 {
    // coords are transformed into non-negative 15-bit integer range
    let x_scaled = (xy[0] - min_x) * inv_size;
    let y_scaled = (xy[1] - min_y) * inv_size;
    let mut x = (x_scaled.to_f64().unwrap() as u32).min(32767);
    let mut y = (y_scaled.to_f64().unwrap() as u32).min(32767);

    x = (x | (x << 8)) & 0x00FF00FF;
    x = (x | (x << 4)) & 0x0F0F0F0F;
    x = (x | (x << 2)) & 0x33333333;
    x = (x | (x << 1)) & 0x55555555;

    y = (y | (y << 8)) & 0x00FF00FF;
    y = (y | (y << 4)) & 0x0F0F0F0F;
    y = (y | (y << 2)) & 0x33333333;
    y = (y | (y << 1)) & 0x55555555;

    (x | (y << 1)) as i32
}

fn point_in_triangle<T: Float>(a: [T; 2], b: [T; 2], c: [T; 2], p: [T; 2]) -> bool {
    ((c[0] - p[0]) * (a[1] - p[1]) >= (a[0] - p[0]) * (c[1] - p[1]))
        && ((a[0] - p[0]) * (b[1] - p[1]) >= (b[0] - p[0]) * (a[1] - p[1]))
        && ((b[0] - p[0]) * (c[1] - p[1]) >= (c[0] - p[0]) * (b[1] - p[1]))
}

fn point_in_triangle_except_first<T: Float>(a: [T; 2], b: [T; 2], c: [T; 2], p: [T; 2]) -> bool {
    !(a[0] == p[0] && a[1] == p[1]) && point_in_triangle(a, b, c, p)
}

/// signed area of a triangle
fn area<T: Float>(p: &Node<T>, q: &Node<T>, r: &Node<T>) -> T {
    (q.xy[1] - p.xy[1]) * (r.xy[0] - q.xy[0]) - (q.xy[0] - p.xy[0]) * (r.xy[1] - q.xy[1])
}

/// check if two points are equal
fn equals<T: Float>(p1: &Node<T>, p2: &Node<T>) -> bool {
    p1.xy == p2.xy
}

/// for collinear points p, q, r, check if point q lies on segment pr
fn on_segment<T: Float>(p: &Node<T>, q: &Node<T>, r: &Node<T>) -> bool {
    ((q.xy[0] <= p.xy[0].max(r.xy[0])) & (q.xy[1] <= p.xy[1].max(r.xy[1])))
        && ((q.xy[0] >= p.xy[0].min(r.xy[0])) & (q.xy[1] >= p.xy[1].min(r.xy[1])))
}

const NO_HALF_EDGE: usize = usize::MAX;

/// Reusable scratch space for Delaunay refinement.
///
/// [`Refiner::refine`] applies Lawson edge flips to an existing triangulation.
/// It preserves the boundary and the number of triangles while improving the
/// quality of interior edges. Keeping a `Refiner` around avoids reallocating
/// the half-edge and hash-table buffers between calls.
pub struct Refiner {
    edge_stack: Vec<usize>,
    half_edges: Vec<usize>,
    hash_table: Vec<usize>,
    hash_stamp: Vec<u32>,
    edge_stamp: Vec<u8>,
    generation: u32,
    hash_mask: usize,
}

impl Refiner {
    /// Creates an empty refiner.
    pub fn new() -> Self {
        Self {
            edge_stack: Vec::new(),
            half_edges: Vec::new(),
            hash_table: Vec::new(),
            hash_stamp: Vec::new(),
            edge_stamp: Vec::new(),
            generation: 0,
            hash_mask: 0,
        }
    }

    /// Refines a triangulation in place using Lawson edge flips.
    ///
    /// `triangles` must contain consistently wound triples of valid indices into
    /// `vertices` and describe a manifold triangulation. Both clockwise and
    /// counter-clockwise winding are supported. Boundary edges are
    /// never flipped. The predicate intentionally includes a small
    /// floating-point tolerance so nearly cocircular inputs terminate instead
    /// of flipping forever. If the predicate overflows, the affected edge is
    /// conservatively left unchanged; prefer `f64` for large coordinate ranges.
    ///
    /// # Panics
    ///
    /// Panics if the index count is not a multiple of three, an index is out of
    /// bounds for `vertices`, or the triangulation is too large for the scratch
    /// buffers.
    pub fn refine<T: Float, N: Index>(&mut self, triangles: &mut [N], vertices: &[[T; 2]]) {
        assert_eq!(
            triangles.len() % 3,
            0,
            "triangle index count must be a multiple of 3"
        );

        let edge_count = triangles.len();
        if edge_count < 6 {
            return;
        }

        // the predicates below assume CCW triangles; for a CW mesh, swapping each edge's
        // endpoints mirrors them. Ignore overflowing orientations when selecting the winding
        // so they cannot affect otherwise refinable components.
        let cw = triangles
            .chunks_exact(3)
            .map(|t| {
                refine_orient(
                    vertices[t[0].into_usize()],
                    vertices[t[1].into_usize()],
                    vertices[t[2].into_usize()],
                )
            })
            .find(|&o| o.is_finite() && o != T::zero())
            .is_some_and(|o| o < T::zero());

        self.prepare(edge_count);
        let generation = self.generation;

        for edge in 0..edge_count {
            let start = triangles[edge].into_usize();
            let end = triangles[next_half_edge(edge)].into_usize();
            let (lo, hi) = if start < end {
                (start, end)
            } else {
                (end, start)
            };
            let mut slot = edge_hash(lo, hi) & self.hash_mask;

            while self.hash_stamp[slot] == generation {
                let other = self.hash_table[slot];
                if other != NO_HALF_EDGE {
                    let other_start = triangles[other].into_usize();
                    let other_end = triangles[next_half_edge(other)].into_usize();
                    if lo == other_start.min(other_end) && hi == other_start.max(other_end) {
                        self.half_edges[edge] = other;
                        self.half_edges[other] = edge;
                        self.hash_table[slot] = NO_HALF_EDGE;
                        self.edge_stamp[other] = 1;
                        self.edge_stack.push(other);
                        break;
                    }
                }
                slot = (slot + 1) & self.hash_mask;
            }

            if self.hash_stamp[slot] != generation {
                self.hash_stamp[slot] = generation;
                self.hash_table[slot] = edge;
            }
        }

        while let Some(a) = self.edge_stack.pop() {
            self.edge_stamp[a] = 0;

            let b = self.half_edges[a];
            if b == NO_HALF_EDGE {
                continue;
            }

            let a0 = a - a % 3;
            let b0 = b - b % 3;
            let ar = a0 + (a + 2) % 3;
            let al = a0 + (a + 1) % 3;
            let bl = b0 + (b + 2) % 3;
            let br = b0 + (b + 1) % 3;

            let p0 = triangles[ar].into_usize();
            let pr = triangles[if cw { al } else { a }].into_usize();
            let pl = triangles[if cw { a } else { al }].into_usize();
            let p1 = triangles[bl].into_usize();

            let v0 = vertices[p0];
            let vr = vertices[pr];
            let vl = vertices[pl];
            let v1 = vertices[p1];

            if !refine_edge_is_legal(v0, vr, vl, v1)
                && refine_orient(v0, vr, v1) > T::zero()
                && refine_orient(v0, v1, vl) > T::zero()
            {
                triangles[a] = N::from_usize(p1);
                triangles[b] = N::from_usize(p0);

                let hbl = self.half_edges[bl];
                let har = self.half_edges[ar];

                self.half_edges[a] = hbl;
                if hbl != NO_HALF_EDGE {
                    self.half_edges[hbl] = a;
                }

                self.half_edges[b] = har;
                if har != NO_HALF_EDGE {
                    self.half_edges[har] = b;
                }

                self.half_edges[ar] = bl;
                self.half_edges[bl] = ar;

                self.queue_edge(a);
                self.queue_edge(b);
                self.queue_edge(al);
                self.queue_edge(br);
            }
        }
    }

    fn prepare(&mut self, edge_count: usize) {
        self.edge_stack.clear();
        self.edge_stack.reserve(edge_count);

        self.half_edges.resize(edge_count, NO_HALF_EDGE);
        self.half_edges.fill(NO_HALF_EDGE);
        self.edge_stamp.resize(edge_count, 0);
        self.edge_stamp.fill(0);

        let required_slots = edge_count
            .checked_mul(4)
            .and_then(usize::checked_next_power_of_two)
            .expect("triangulation is too large to refine");
        if self.hash_table.len() < required_slots {
            self.hash_table.resize(required_slots, NO_HALF_EDGE);
            self.hash_stamp.resize(required_slots, 0);
        }
        self.hash_mask = required_slots - 1;

        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.hash_stamp.fill(0);
            self.generation = 1;
        }
    }

    fn queue_edge(&mut self, edge: usize) {
        if self.half_edges[edge] != NO_HALF_EDGE && self.edge_stamp[edge] == 0 {
            self.edge_stamp[edge] = 1;
            self.edge_stack.push(edge);
        }
    }
}

impl Default for Refiner {
    fn default() -> Self {
        Self::new()
    }
}

/// Refines a triangulation in place using Lawson edge flips.
///
/// `triangles` has the same input requirements as [`Refiner::refine`],
/// including consistent clockwise or counter-clockwise triangle winding.
///
/// Use [`Refiner`] instead when refining repeatedly to reuse its scratch
/// buffers.
///
/// # Panics
///
/// Panics under the conditions documented by [`Refiner::refine`].
pub fn refine<T: Float, N: Index>(triangles: &mut [N], vertices: &[[T; 2]]) {
    Refiner::new().refine(triangles, vertices);
}

fn next_half_edge(edge: usize) -> usize {
    edge - edge % 3 + (edge + 1) % 3
}

fn edge_hash(lo: usize, hi: usize) -> usize {
    lo.wrapping_mul(0x9e37_79b1) ^ hi.wrapping_mul(0x85eb_ca6b)
}

fn refine_orient<T: Float>(a: [T; 2], b: [T; 2], c: [T; 2]) -> T {
    (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
}

fn refine_edge_is_legal<T: Float>(a: [T; 2], b: [T; 2], c: [T; 2], p: [T; 2]) -> bool {
    let dx = a[0] - p[0];
    let dy = a[1] - p[1];
    let ex = b[0] - p[0];
    let ey = b[1] - p[1];
    let fx = c[0] - p[0];
    let fy = c[1] - p[1];

    let ap = dx * dx + dy * dy;
    let bp = ex * ex + ey * ey;
    let cp = fx * fx + fy * fy;
    let scale = ap + bp + cp;
    let determinant =
        dx * (ey * cp - bp * fy) - dy * (ex * cp - bp * fx) + ap * (ex * fy - ey * fx);

    let tolerance = T::from(1e-13)
        .unwrap()
        .max(T::epsilon() * T::from(450.0).unwrap());
    let limit = tolerance * scale * scale;
    if !determinant.is_finite() || !limit.is_finite() {
        return true;
    }
    determinant <= limit
}

#[test]
fn non_finite_vertex_survives_reflex_index_rebuild() {
    for hashed in [false, true] {
        let mut nodes = alloc::vec![Node::new(0, [0.0; 2])];
        let a = insert_node(&mut nodes, 0, [0., 0.], None);
        let p = insert_node(&mut nodes, 1, [f64::INFINITY, 3.], Some(a));
        let b = insert_node(&mut nodes, 2, [0., 4.], Some(p));
        let c = insert_node(&mut nodes, 3, [-2., 2.], Some(b));
        let d = insert_node(&mut nodes, 4, [-2., 1.], Some(c));
        let nodes = nodes.as_mut_slice();
        let mut index = ReflexBlockIndex::new();
        let mut witnesses = Vec::new();
        let mut build = |index: &mut ReflexBlockIndex<f64>, nodes: &mut [Node<f64>]| {
            if hashed {
                index.build(
                    nodes,
                    a,
                    -2.,
                    0.,
                    1.,
                    &mut Vec::new(),
                    &mut Vec::new(),
                    &mut witnesses,
                )
            } else {
                index.build_flat(nodes, a, &mut witnesses)
            }
        };
        assert!(build(&mut index, nodes));
        // Clipping B changes P's signed area from -infinity to NaN.
        remove_node(nodes, p, c);
        if hashed {
            index.refresh_vertex(nodes, p, -2., 0., 1.);
        } else {
            index.refresh_vertex_flat(nodes, p);
        }
        assert_eq!(index.non_finite, [p]);
        assert!(index.coords.is_empty());
        assert!(!build(&mut index, nodes));
        assert_eq!(index.non_finite, [p]);
        let (a, c, d) = (node!(nodes, a), node!(nodes, c), node!(nodes, d));
        let blocker = if hashed {
            index.find_blocker(nodes, a, c, d, -2., 0., 1.)
        } else {
            index.find_blocker_flat(nodes, a, c, d)
        };
        assert_eq!(blocker, None);
    }
}

#[test]
fn refiner_discards_stale_edges_when_generation_wraps() {
    let mut refiner = Refiner::default();
    refiner.prepare(12);
    refiner.hash_stamp.fill(1);
    refiner.generation = u32::MAX;
    refiner.prepare(6);
    assert_eq!(refiner.generation, 1);
    assert!(refiner.hash_stamp.iter().all(|&stamp| stamp == 0));
}

#[test]
fn bbox_mask_only_includes_live_points_on_or_inside_bounds() {
    let mut coords = [[0, 0]; REFLEX_BLOCK_SIZE];
    coords[..6].copy_from_slice(&[[-1, 0], [0, -1], [2, 0], [0, 2], [0, 1], [1, 0]]);
    for len in 0..=REFLEX_BLOCK_SIZE {
        let mask = bbox_mask(&coords, [0, 0, 1, 1], len as u32);
        for k in 0..REFLEX_BLOCK_SIZE {
            assert_eq!(mask & (1 << k) != 0, (4..len).contains(&k));
        }
    }
}

// Run in isolation with cargo +nightly miri test --lib -- node_link_aliasing --exact
#[test]
fn node_link_aliasing() {
    let mut nodes = Vec::with_capacity(5);
    nodes.push(Node::new(0, [0.0_f64; 2]));
    let a = insert_node(&mut nodes, 0, [0., 0.], None);
    let b = insert_node(&mut nodes, 1, [1., 0.], Some(a));
    let c = insert_node(&mut nodes, 2, [1., 1.], Some(b));
    let d = insert_node(&mut nodes, 3, [0., 1.], Some(c));

    // Splitting grows the buffer. Reuse the original offsets on triangle ABD.
    split_polygon(&mut nodes, b, d);
    let nodes = nodes.as_mut_slice();
    let mut reflex = ReflexBlockIndex::new();
    let mut witnesses = Vec::new();
    reflex.build(
        nodes,
        a,
        0.,
        0.,
        1.,
        &mut Vec::new(),
        &mut Vec::new(),
        &mut witnesses,
    );

    // Removing B writes ring links on both neighbors and updates the reflex index.
    let (prev_i, next_i) = {
        let nb = node!(nodes, b);
        (nb.prev_i, nb.next_i)
    };
    assert_eq!((prev_i, next_i), (a, d));
    reflex.remove(nodes, b);
    remove_node(nodes, prev_i, next_i);
    assert_eq!(node!(nodes, a).next_i, d);
    assert_eq!(node!(nodes, d).prev_i, a);
}
