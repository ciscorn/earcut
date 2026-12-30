use alloc::vec::Vec;
use num_traits::float::Float;

use crate::Index;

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
fn refiner_discards_stale_edges_when_generation_wraps() {
    let mut refiner = Refiner::default();
    refiner.prepare(12);
    refiner.hash_stamp.fill(1);
    refiner.generation = u32::MAX;
    refiner.prepare(6);
    assert_eq!(refiner.generation, 1);
    assert!(refiner.hash_stamp.iter().all(|&stamp| stamp == 0));
}
