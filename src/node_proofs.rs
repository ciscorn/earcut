//! Run with `cargo kani --harness node_proofs`.
use super::*;

// No allocation or unwinding bound here: cover the entire encodable
// index range, including the last node for which the byte offset fits.
fn offset_round_trip<T: Float>() {
    let stride = core::mem::size_of::<Node<T>>();
    let index: usize = kani::any();
    let limit = u32::MAX as usize / stride;
    kani::assume(index > 0 && index <= limit);
    let off = node_offset::<Node<T>>(index).get() as usize;
    assert_eq!(off % stride, 0);
    assert_eq!(off / stride, index);
    kani::cover!(index == limit);
}

#[kani::proof]
fn offsets() {
    offset_round_trip::<f32>();
    offset_round_trip::<f64>();
}

fn access<T: Float>() {
    let mut buf: [Node<T>; 5] = core::array::from_fn(|i| Node::new(i as u32, [T::zero(); 2]));
    let len: usize = kani::any();
    let i: usize = kani::any();
    kani::assume(2 <= len && len <= buf.len() && i > 0 && i < len);
    let nodes = &mut buf[..len];
    let off = node_offset::<Node<T>>(i);
    assert!(ptr::eq(node!(nodes, off), &nodes[i]));
    node_mut!(nodes, off).set_steiner();
    for (j, node) in nodes.iter().enumerate() {
        assert_eq!(node.is_steiner(), i == j);
    }
    kani::cover!(i == 4);
}

#[kani::proof]
#[kani::unwind(6)]
fn access_f32() {
    access::<f32>();
}

#[kani::proof]
#[kani::unwind(6)]
fn access_f64() {
    access::<f64>();
}

// Check the links with ordinary slice indexing, independently of node!.
fn at<T: Float>(nodes: &[Node<T>], off: NodeOffset) -> &Node<T> {
    let bytes = off.get() as usize;
    let stride = core::mem::size_of::<Node<T>>();
    assert_eq!(bytes % stride, 0);
    &nodes[bytes / stride]
}

fn check_links<T: Float>(nodes: &[Node<T>], i: usize) {
    let off = node_offset::<Node<T>>(i);
    assert_eq!(at(nodes, nodes[i].prev_i).next_i, off);
    assert_eq!(at(nodes, nodes[i].next_i).prev_i, off);
}

fn ring<T: Float>(count: usize) -> Vec<Node<T>> {
    let mut nodes = Vec::with_capacity(count + 1);
    nodes.push(Node::new(0, [T::zero(); 2]));
    let mut last = None;
    for i in 1..=count {
        last = Some(insert_node(&mut nodes, i as u32, [T::zero(); 2], last));
    }
    nodes
}

fn insert_remove<T: Float>() {
    let mut nodes = ring::<T>(3);
    let after: usize = kani::any();
    kani::assume((1..=3).contains(&after));
    let saved = node_offset::<Node<T>>(after);
    let cap = nodes.capacity();
    let new = insert_node(&mut nodes, 4, [T::zero(); 2], Some(saved));
    assert!(nodes.capacity() > cap);
    assert_eq!(at(&nodes, saved).next_i, new);
    assert_eq!(at(&nodes, new).index(), 4);

    // Use insertion order for the Z list. Its neighbors can coincide
    // with the ring neighbors or differ from them.
    for i in 1..=4 {
        check_links(&nodes, i);
        assert_eq!(nodes[i].index(), i as u32);
        nodes[i].prev_z_i = (i > 1).then(|| node_offset::<Node<T>>(i - 1));
        nodes[i].next_z_i = (i < 4).then(|| node_offset::<Node<T>>(i + 1));
    }
    let removed: usize = kani::any();
    kani::assume((1..=4).contains(&removed));
    let links = nodes[removed].link_info();
    kani::cover!(links.prev_z_i == Some(links.prev_i) && links.next_z_i == Some(links.next_i));
    let (prev, next) = remove_node(&mut nodes, links);
    assert_eq!(at(&nodes, prev).next_i, next);
    assert_eq!(at(&nodes, next).prev_i, prev);
    for i in 1..=4 {
        if i != removed {
            check_links(&nodes, i);
            let p = if i == removed + 1 { i - 2 } else { i - 1 };
            let n = if i + 1 == removed { i + 2 } else { i + 1 };
            assert_eq!(
                nodes[i].prev_z_i,
                (p > 0).then(|| node_offset::<Node<T>>(p))
            );
            assert_eq!(
                nodes[i].next_z_i,
                (n <= 4).then(|| node_offset::<Node<T>>(n))
            );
        }
    }
}

fn split<T: Float>() {
    let mut nodes = ring::<T>(4);
    let a: usize = kani::any();
    kani::assume((1..=4).contains(&a));
    let b = (a + 1) % 4 + 1;
    let cap = nodes.capacity();
    let duplicate = split_polygon(
        &mut nodes,
        node_offset::<Node<T>>(a),
        node_offset::<Node<T>>(b),
    );
    assert!(nodes.capacity() > cap);
    assert_eq!(nodes.len(), 7);
    assert_eq!(duplicate, node_offset::<Node<T>>(6));
    assert_eq!(nodes[5].index(), a as u32);
    assert_eq!(nodes[6].index(), b as u32);
    for i in 1..=6 {
        check_links(&nodes, i);
    }
}

#[kani::proof]
#[kani::unwind(8)]
fn edits_f32() {
    insert_remove::<f32>();
    split::<f32>();
}

#[kani::proof]
#[kani::unwind(8)]
fn edits_f64() {
    insert_remove::<f64>();
    split::<f64>();
}
