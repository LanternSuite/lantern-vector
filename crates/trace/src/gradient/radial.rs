//! Fit an elliptical radius from the direction in which nearby pixels change color.

use kurbo::{Point, Rect, Vec2};

use super::{MIN_LENGTH, TracedGradient, TracedGradientKind, fit_stops, sample_curve, validate};
use crate::Raster;

/// Fit the gradient on the interior of one smooth area, then check it against the source.
pub(super) fn fit(img: &Raster, core: &[usize], area: &[usize], depth: &[u16], rim: usize) -> Option<(TracedGradient, Vec<usize>)> {
    let (w, h) = (img.width as usize, img.height as usize);
    let at = |i: usize| Point::new((i % w) as f64 + 0.5, (i / w) as f64 + 0.5);
    let rgb = |i: usize| img.rgba.get(i * 4..i * 4 + 3).map_or([0.0; 3], |p| [f64::from(p[0]), f64::from(p[1]), f64::from(p[2])]);
    let first = at(*core.first()?);
    let bounds = core.iter().fold(Rect::from_points(first, first), |b, &i| b.union_pt(at(i)));
    let origin = bounds.center();
    let scale = bounds.width().max(bounds.height());
    if scale < MIN_LENGTH {
        return None;
    }
    // For a radial ramp the color derivative is parallel to Q(p - center), where Q is a
    // symmetric positive-definite matrix. Normalize its trace to 2. The normal to the measured
    // derivative then gives one linear equation in Q's two free entries and -Q * center.
    let mut equations = [[0.0; 5]; 4];
    let delta = rim.saturating_sub(2).clamp(2, 16);
    let sample_step = core.len().div_ceil(8192).max(1);
    let mut samples = 0;
    for &i in core.iter().step_by(sample_step) {
        let (x, y) = (i % w, i / w);
        if x < delta || x + delta >= w || y < delta || y + delta >= h {
            continue;
        }
        let neighbors = [i - delta, i + delta, i - delta * w, i + delta * w];
        if neighbors.iter().any(|&j| depth.get(j).copied().unwrap_or(0) == 0) {
            continue;
        }
        let [left, right, up, down] = neighbors.map(rgb);
        let normals = [0, 1, 2].map(|k| Vec2::new(up[k] - down[k], right[k] - left[k]));
        let normal = normals.into_iter().max_by(|a, b| a.hypot2().total_cmp(&b.hypot2()))?;
        if normal.hypot2() < 9.0 {
            continue;
        }
        let p = (at(i) - origin) / scale;
        let (nx, ny) = (normal.x, normal.y);
        let row = [nx * p.x - ny * p.y, nx * p.y + ny * p.x, nx, ny, -normal.dot(p)];
        for (j, equation) in equations.iter_mut().enumerate() {
            for (coefficient, &value) in equation.iter_mut().zip(&row) {
                *coefficient += row[j] * value;
            }
        }
        samples += 1;
    }
    if samples < 32 {
        return None;
    }
    let [a, b, bx, by] = solve(equations)?;
    let spread = a.hypot(b);
    if !spread.is_finite() || spread >= 0.94 {
        return None;
    }
    let det = 1.0 - spread * spread;
    let offset = Vec2::new(b * by - (1.0 - a) * bx, b * bx - (1.0 + a) * by) / det;
    let center = origin + offset * scale;
    if !bounds.contains(center) {
        return None;
    }
    // The larger radius is along the eigenvector of Q with the smaller eigenvalue.
    let angle = 0.5 * b.atan2(a);
    let (sin, cos) = angle.sin_cos();
    let major = Vec2::new(-sin, cos);
    let minor = Vec2::new(cos, sin);
    let aspect = ((1.0 - spread) / (1.0 + spread)).sqrt();
    let distance = |i: usize| {
        let d = at(i) - center;
        d.dot(major).hypot(d.dot(minor) / aspect)
    };
    let extent = core.iter().map(|&i| distance(i)).fold(0.0, f64::max) + 0.5;
    if !(MIN_LENGTH..1e6).contains(&extent) {
        return None;
    }
    let curve = sample_curve(core, extent, distance, rgb);
    let mut stops = fit_stops(&curve)?;
    let &[first, next, ..] = stops.as_slice() else { return None };
    let &[.., previous, last] = stops.as_slice() else { return None };
    // A small patch far from the fitted center gives little evidence of a radial ramp.
    if first.0 > 0.2 {
        return None;
    }
    let outer = area.iter().map(|&i| distance(i) / extent).fold(last.0, f64::max);
    let outer = outer.min(last.0 + rim as f64 * 1.5 / extent);
    let ramp = |(ta, a): (f64, [f64; 3]), (tb, b): (f64, [f64; 3]), t: f64| [0, 1, 2].map(|k| a[k] + (b[k] - a[k]) * (t - ta) / (tb - ta));
    *stops.first_mut()? = (0.0, ramp(first, next, 0.0));
    *stops.last_mut()? = (outer, ramp(previous, last, outer));
    let gradient = TracedGradient {
        kind: TracedGradientKind::Radial { aspect },
        start: center,
        end: center + major * (outer * extent),
        stops: stops.into_iter().map(|(t, c)| (t / outer, c.map(|v| v.round().clamp(0.0, 255.0) as u8))).collect(),
    };
    validate(gradient, core, area, at, rgb, 17)
}

/// Solve the four normal equations with partial pivoting. Reject underdetermined fits.
fn solve(mut equations: [[f64; 5]; 4]) -> Option<[f64; 4]> {
    let scale = equations.iter().enumerate().map(|(i, row)| row[i].abs()).fold(0.0, f64::max);
    for i in 0..4 {
        let pivot = (i..4).max_by(|&a, &b| equations[a][i].abs().total_cmp(&equations[b][i].abs()))?;
        equations.swap(i, pivot);
        let diagonal = equations[i][i];
        if diagonal.abs() <= scale * 1e-10 {
            return None;
        }
        for value in &mut equations[i][i..] {
            *value /= diagonal;
        }
        let normalized = equations[i];
        for (j, row) in equations.iter_mut().enumerate() {
            if j != i {
                let factor = row[i];
                for (value, &known) in row.iter_mut().zip(&normalized).skip(i) {
                    *value -= factor * known;
                }
            }
        }
    }
    Some(equations.map(|row| row[4]))
}

#[cfg(test)]
mod tests {
    use super::super::detect;
    use super::*;

    #[test]
    fn detects_radial_ramps_with_offset_centers_and_rotated_axes() {
        let center = Point::new(70.0, 54.0);
        let radius = 48.0;
        for (aspect, angle) in [(1.0, 0.0_f64), (0.6, 0.43_f64)] {
            let major = Vec2::new(angle.cos(), angle.sin());
            let minor = Vec2::new(-major.y, major.x);
            let expected = |t: f64| [25.0 + 200.0 * t, 50.0 + 120.0 * t, 210.0 - 150.0 * t];
            let img = Raster::from_fn(160, 120, |x, y| {
                let p = Point::new(f64::from(x) + 0.5, f64::from(y) + 0.5);
                let d = p - center;
                let t = d.dot(major).hypot(d.dot(minor) / aspect) / radius;
                if t >= 1.0 {
                    return [0; 4];
                }
                let [r, g, b] = expected(t).map(|v| v.round() as u8);
                [r, g, b, 255]
            });
            let (labels, gradients) = detect(&img);
            let [g] = gradients.as_slice() else { panic!("{gradients:?}") };
            let TracedGradientKind::Radial { aspect: actual } = g.kind else { panic!("{g:?}") };
            assert!(g.start.distance(center) < 1.5, "{g:?}");
            let axis = g.end - g.start;
            assert!((axis.hypot() - radius).abs() < 2.5, "{g:?}");
            assert!((actual - aspect).abs() < 0.04, "{g:?}");
            if aspect < 1.0 {
                assert!((axis.dot(major).abs() / axis.hypot()) > 0.99, "{g:?}");
            }
            for t in [0.0, 0.5, 0.9, 1.0] {
                let got = g.color_at(center + major * (radius * t));
                assert!(got.into_iter().zip(expected(t)).all(|(a, b)| (a - b).abs() < 8.0), "{g:?} at {t}: {got:?}");
            }
            let covered = labels.iter().filter(|&&label| label == 0).count();
            let opaque = img.rgba.chunks_exact(4).filter(|p| p[3] == 255).count();
            assert!(covered * 20 >= opaque * 19, "{covered} of {opaque} pixels");
        }
    }
}
