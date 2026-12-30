#![no_main]

use earcut::{Earcut, int::EarcutI32};
use libfuzzer_sys::fuzz_target;

// Keep even densely self-intersecting inputs bounded, while reaching the
// z-order index above 160 vertices. The compact encoding also favors ties.
const MAX_VERTICES: usize = 256;

fn decode<const N: usize, T>(bytes: &[u8], coord: impl Fn([u8; N]) -> T) -> Vec<[T; 2]> {
    let (coords, _) = bytes.as_chunks::<N>();
    let (points, _) = coords.as_chunks::<2>();
    points
        .iter()
        .take(MAX_VERTICES)
        .map(|p| p.map(&coord))
        .collect()
}

fn check<T>(
    mut earcut: impl FnMut(&[[T; 2]], &[u32], &mut Vec<u32>),
    points: &[[T; 2]],
    offsets: &[u8],
) {
    let mut holes: Vec<_> = offsets
        .iter()
        .map(|&n| u32::from(n) % (points.len() as u32 + 1))
        .collect();
    holes.sort_unstable();

    // Degenerate inputs need not preserve area. Check index integrity and
    // repeatability after reusing the same buffers for a different ring.
    let mut out = Vec::new();
    earcut(points, &holes, &mut out);
    assert_eq!(out.len() % 3, 0);
    assert!(out.iter().all(|&i| (i as usize) < points.len()));
    let expected = out.clone();
    earcut(&points[..points.len() / 2], &[], &mut out);
    earcut(points, &holes, &mut out);
    assert_eq!(out, expected);
}

fuzz_target!(|data: &[u8]| {
    let Some((&header, rest)) = data.split_first() else {
        return;
    };
    let (offsets, bytes) = rest.split_at(usize::from(header >> 4).min(rest.len()));
    match header & 3 {
        0 | 1 => {
            let scale = if header & 1 == 0 { 1 } else { 4096 };
            let points = decode(bytes, |[b]| i32::from(b as i8) * scale);
            let mut int = EarcutI32::new();
            check(|v, h, out| int.earcut_slice(v, h, out), &points, offsets);
            let floats: Vec<_> = points.iter().map(|p| p.map(f64::from)).collect();
            let mut float = Earcut::new();
            check(|v, h, out| float.earcut_slice(v, h, out), &floats, offsets);
        }
        2 => {
            let points = decode(bytes, f32::from_le_bytes);
            let mut float = Earcut::new();
            check(|v, h, out| float.earcut_slice(v, h, out), &points, offsets);
        }
        _ => {
            let points = decode(bytes, f64::from_le_bytes);
            let mut float = Earcut::new();
            check(|v, h, out| float.earcut_slice(v, h, out), &points, offsets);
        }
    }
});
