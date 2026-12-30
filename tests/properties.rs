use earcut::{
    Earcut, Refiner, deviation,
    int::{EarcutI32, deviation as int_deviation},
};
use proptest::prelude::*;

// Sum triangle areas independently of earcut's deviation calculations.
fn doubled_area(points: &[[i32; 2]], indices: &[u32]) -> i64 {
    let (triangles, remainder) = indices.as_chunks::<3>();
    assert!(remainder.is_empty());
    triangles
        .iter()
        .map(|t| {
            let [a, b, c] = t.map(|i| points[i as usize].map(i64::from));
            let cross = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
            assert!(cross > 0, "expected a counterclockwise triangle: {t:?}");
            cross
        })
        .sum()
}

proptest! {
    #[test]
    fn monotone_polygon_preserves_area(
        heights in prop::collection::vec((2i32..1024, 2i32..1024), 2..=100),
        with_hole in any::<bool>(),
        reverse in any::<bool>(),
        dx in -500_000i32..500_000,
        dy in -500_000i32..500_000,
    ) {
        // Positive heights keep the two chains apart even during shrinking.
        // The gap around y=0 always has room for the rectangular hole.
        let mut points: Vec<_> = heights.iter().enumerate()
            .map(|(i, &(lo, _))| [2 * i as i32, -lo]).collect();
        points.extend(heights.iter().enumerate().rev()
            .map(|(i, &(_, hi))| [2 * i as i32, hi]));
        if reverse {
            points.reverse();
        }
        // Each strip is a trapezoid of width two.
        let mut area: i64 = heights.windows(2)
            .map(|w| i64::from(w[0].0 + w[0].1 + w[1].0 + w[1].1)).sum();
        let mut holes = Vec::new();
        if with_hole && heights.len() >= 3 {
            let right = 2 * heights.len() as i32 - 3;
            holes.push(points.len() as u32);
            points.extend([[1, -1], [1, 1], [right, 1], [right, -1]]);
            area -= 2 * i64::from(right - 1);
        }
        for [x, y] in &mut points {
            *x += dx;
            *y += dy;
        }
        let floats: Vec<_> = points.iter().map(|p| p.map(f64::from)).collect();
        let mut indices = Vec::new();
        let mut int = EarcutI32::new();
        int.earcut_slice(&points, &holes, &mut indices);
        prop_assert_eq!(doubled_area(&points, &indices), 2 * area);
        prop_assert_eq!(int.last_deviation(), 0);
        prop_assert_eq!(int_deviation(points.iter().copied(), &holes, &indices), 0);

        let mut float = Earcut::new();
        float.earcut_slice(&floats, &holes, &mut indices);
        prop_assert_eq!(doubled_area(&points, &indices), 2 * area);
        prop_assert_eq!(float.last_deviation(), 0.0);
        prop_assert_eq!(deviation(floats.iter().copied(), &holes, &indices), 0.0);
        let count = indices.len();
        Refiner::new().refine(&mut indices, &floats);
        prop_assert_eq!(indices.len(), count);
        prop_assert_eq!(doubled_area(&points, &indices), 2 * area);
        prop_assert_eq!(deviation(floats, &holes, &indices), 0.0);
    }

    #[test]
    fn strictly_convex_ring_has_n_minus_two_triangles(
        n in 3usize..=256,
        start in any::<usize>(),
        reverse in any::<bool>(),
    ) {
        // Distinct points on a parabola ensure no three are collinear.
        let mut points: Vec<_> = (0..n as i32).map(|x| [x, x * x]).collect();
        points.rotate_left(start % n);
        if reverse {
            points.reverse();
        }
        let mut indices = Vec::<u32>::new();
        EarcutI32::new().earcut_slice(&points, &[], &mut indices);
        prop_assert_eq!(indices.len(), 3 * (n - 2));
        let floats: Vec<_> = points.iter().map(|p| p.map(f64::from)).collect();
        Earcut::new().earcut_slice(&floats, &[], &mut indices);
        prop_assert_eq!(indices.len(), 3 * (n - 2));
    }
}
