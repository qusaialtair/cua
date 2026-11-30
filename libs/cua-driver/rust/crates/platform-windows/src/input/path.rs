// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Polyline sampling for pointer drag paths.

/// Return the move samples for a drag polyline, excluding the start point and
/// including the final endpoint. `steps` is the approximate movement budget;
/// interior vertices are preserved even when that adds a few extra samples.
pub fn sample_polyline(points: &[(i32, i32)], steps: usize) -> Vec<(i32, i32)> {
    if points.is_empty() {
        return Vec::new();
    }
    if points.len() == 1 {
        return vec![points[0]];
    }

    let mut cumulative = Vec::with_capacity(points.len());
    cumulative.push(0.0f64);
    let mut total = 0.0f64;
    for pair in points.windows(2) {
        let (x0, y0) = pair[0];
        let (x1, y1) = pair[1];
        let dx = f64::from(x1 - x0);
        let dy = f64::from(y1 - y0);
        total += (dx * dx + dy * dy).sqrt();
        cumulative.push(total);
    }
    if total <= f64::EPSILON {
        return vec![points[0]];
    }

    let point_at = |distance: f64| -> (f64, (i32, i32)) {
        let distance = distance.clamp(0.0, total);
        let mut segment = points.len() - 2;
        for index in 0..points.len() - 1 {
            if distance <= cumulative[index + 1] {
                segment = index;
                break;
            }
        }
        let (x0, y0) = points[segment];
        let (x1, y1) = points[segment + 1];
        let segment_len = cumulative[segment + 1] - cumulative[segment];
        if segment_len <= f64::EPSILON {
            return (cumulative[segment + 1], (x1, y1));
        }
        let t = (distance - cumulative[segment]) / segment_len;
        (
            distance,
            (
                x0 + ((x1 - x0) as f64 * t).round() as i32,
                y0 + ((y1 - y0) as f64 * t).round() as i32,
            ),
        )
    };

    let steps = steps.max(1);
    let mut ordered: Vec<(f64, (i32, i32), bool)> = (1..=steps)
        .map(|i| {
            let distance = total * i as f64 / steps as f64;
            let (distance, point) = point_at(distance);
            (distance, point, false)
        })
        .collect();
    for (index, point) in points.iter().enumerate().take(points.len() - 1).skip(1) {
        ordered.push((cumulative[index], *point, true));
    }
    ordered.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut out: Vec<(i32, i32)> = Vec::with_capacity(ordered.len());
    let mut previous_distance: Option<f64> = None;
    for (distance, point, vertex) in ordered {
        if vertex && previous_distance.is_some_and(|sampled| (sampled - distance).abs() < 0.001) {
            // A sampled point can land a rounding pixel away from a corner.
            // Replace that nearby same-distance sample rather than emitting a
            // tiny artificial segment around the true vertex.
            if let Some(last) = out.last_mut() {
                *last = point;
                previous_distance = Some(distance);
                continue;
            }
        }
        if out.last() != Some(&point) {
            out.push(point);
        }
        previous_distance = Some(distance);
    }
    if out.last() != points.last() {
        out.push(*points.last().expect("non-empty polyline"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::sample_polyline;

    #[test]
    fn two_point_polyline_matches_legacy_linear_interpolation() {
        assert_eq!(
            sample_polyline(&[(10, 20), (110, 220)], 4),
            vec![(35, 70), (60, 120), (85, 170), (110, 220)]
        );
    }

    #[test]
    fn interior_vertices_are_preserved_exactly() {
        let samples = sample_polyline(&[(0, 0), (100, 0), (100, 100)], 4);
        assert!(samples.contains(&(100, 0)), "missing vertex: {samples:?}");
        assert_eq!(samples.last(), Some(&(100, 100)));
    }

    #[test]
    fn sharp_v_path_does_not_collapse_to_a_chord() {
        let samples = sample_polyline(&[(0, 0), (50, 100), (100, 0)], 8);
        assert!(
            samples.contains(&(50, 100)),
            "missing bottom vertex: {samples:?}"
        );
        assert!(
            samples.iter().any(|(_, y)| *y >= 90),
            "samples never approach the bottom of the V: {samples:?}"
        );
    }

    #[test]
    fn samples_are_ordered_along_the_path_without_consecutive_duplicates() {
        let samples = sample_polyline(&[(0, 0), (100, 0), (100, 100), (200, 100)], 12);
        assert_eq!(samples.first(), Some(&(25, 0)));
        assert_eq!(samples.last(), Some(&(200, 100)));
        assert!(
            samples.windows(2).all(|pair| pair[0] != pair[1]),
            "consecutive duplicate samples: {samples:?}"
        );
    }

    #[test]
    fn degenerate_inputs_are_safe() {
        assert!(sample_polyline(&[], 4).is_empty());
        assert_eq!(sample_polyline(&[(3, 4)], 4), vec![(3, 4)]);
    }
}
