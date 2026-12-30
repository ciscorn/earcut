//! Block and chunk storage for indexed hole bridging.

use crate::node::{Node, NodeOffset};
use alloc::vec::Vec;

/// Each triangulator supplies its own empty box and min/max semantics.
pub(super) trait Bounds<T> {
    fn empty(&self) -> [T; 4];
    fn union(&self, bbox: &mut [T; 4], other: [T; 4]);
}

const HOLE_BLOCK_SIZE: usize = 16;
// For a few short rings, index construction costs more than direct traversal.
// Limit both dimensions: even short inputs can have many holes to bridge.
pub(super) const DIRECT_BRIDGE_MAX_VERTICES: usize = 4 * HOLE_BLOCK_SIZE;
pub(super) const DIRECT_BRIDGE_MAX_HOLES: usize = 4;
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
pub(super) struct HoleBlockIndex<T, B> {
    bounds: B,
    /// per block: bbox of its edges, first node, and the chunk holding it
    pub(super) bboxes: Vec<[T; 4]>,
    pub(super) heads: Vec<NodeOffset>,
    block_chunks: Vec<u32>,
    /// per chunk: combined bbox, member count, and `CHUNK_CAPACITY` member slots;
    /// the slots are kept across triangulations and only read up to the member count
    pub(super) chunk_bboxes: Vec<[T; 4]>,
    chunk_lens: Vec<u32>,
    pub(super) chunk_members: Vec<u32>,
    /// chunks in ring order
    pub(super) chunk_order: Vec<u32>,
    /// blocks waiting to be placed by `insert_after`
    pending: Vec<u32>,
}

impl<T: Copy, B: Bounds<T>> HoleBlockIndex<T, B> {
    pub(super) fn new(bounds: B) -> Self {
        Self {
            bounds,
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

    pub(super) fn reset(&mut self, max_nodes: usize, num_holes: usize) {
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
    // Keep the segment walk out of the hole merge loop for both coordinate types.
    #[inline(never)]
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
            let mut bbox = [x0, y0, x0, y0];
            let mut count = 0;

            loop {
                let p = node_mut!(nodes, p_i);
                let next_i = p.next_i;
                p.z = block_z;

                let [next_x, next_y] = node!(nodes, next_i).xy;
                self.bounds
                    .union(&mut bbox, [next_x, next_y, next_x, next_y]);

                p_i = next_i;
                count += 1;
                if count == HOLE_BLOCK_SIZE || p_i == stop_i {
                    break;
                }
            }

            self.bboxes.push(bbox);
            if p_i == stop_i {
                return block;
            }
        }
    }

    pub(super) fn index_outer(&mut self, nodes: &mut [Node<T>], outer_i: NodeOffset) {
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
    pub(super) fn index_merged_hole(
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
        self.chunk_bboxes.push(self.bounds.empty());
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
        self.bounds
            .union(&mut self.chunk_bboxes[chunk], self.bboxes[block as usize]);
    }

    pub(super) fn chunk_range(&self, chunk: usize) -> core::ops::Range<usize> {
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
                self.bounds
                    .union(&mut self.chunk_bboxes[chunk], self.bboxes[b as usize]);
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
        self.chunk_bboxes[chunk] = self.bounds.empty();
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

    pub(super) fn grow(&mut self, block: usize, [x, y]: [T; 2]) {
        let point = [x, y, x, y];
        self.bounds.union(&mut self.bboxes[block], point);
        self.bounds.union(
            &mut self.chunk_bboxes[self.block_chunks[block] as usize],
            point,
        );
    }

    /// First live node of the block, or `None` once none of its nodes are left.
    ///
    /// Removed nodes keep their links, so skipping forward from a removed head
    /// reaches either the block's next survivor or a node owned elsewhere. Takes
    /// only `heads`, so a scan can keep iterating a chunk's members meanwhile.
    pub(super) fn live_head(
        heads: &mut [NodeOffset],
        nodes: &[Node<T>],
        block: usize,
    ) -> Option<NodeOffset> {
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
