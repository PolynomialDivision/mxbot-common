//! Plain f64 plane geometry for the checks. Polygons are point lists, closed implicitly.

use crate::Point;

/// Cross products below this count as collinear (the editor's tolerance).
const EPS: f64 = 1e-9;

pub fn distance(a: Point, b: Point) -> f64 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

/// Shoelace area, positive for counter-clockwise in a y-up system.
pub fn signed_area(p: &[Point]) -> f64 {
    let n = p.len();
    (0..n)
        .map(|i| {
            let (a, b) = (p[i], p[(i + 1) % n]);
            a[0] * b[1] - b[0] * a[1]
        })
        .sum::<f64>()
        / 2.0
}

fn cross(a: Point, b: Point, c: Point) -> f64 {
    (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
}

fn orient(a: Point, b: Point, c: Point) -> i8 {
    let v = cross(a, b, c);
    if v.abs() < EPS {
        0
    } else if v > 0.0 {
        1
    } else {
        -1
    }
}

fn in_box(a: Point, b: Point, p: Point) -> bool {
    a[0].min(b[0]) - EPS <= p[0]
        && p[0] <= a[0].max(b[0]) + EPS
        && a[1].min(b[1]) - EPS <= p[1]
        && p[1] <= a[1].max(b[1]) + EPS
}

/// The closed segments a–b and c–d have a point in common.
pub fn segments_touch(a: Point, b: Point, c: Point, d: Point) -> bool {
    let (o1, o2, o3, o4) = (
        orient(a, b, c),
        orient(a, b, d),
        orient(c, d, a),
        orient(c, d, b),
    );
    (o1 != o2 && o3 != o4)
        || (o1 == 0 && in_box(a, b, c))
        || (o2 == 0 && in_box(a, b, d))
        || (o3 == 0 && in_box(c, d, a))
        || (o4 == 0 && in_box(c, d, b))
}

pub fn point_segment_distance(p: Point, a: Point, b: Point) -> f64 {
    project(p, a, b).1
}

/// Where `p` falls along a–b (`t`, unclamped: 0 at a, 1 at b) and its distance to the segment.
pub fn project(p: Point, a: Point, b: Point) -> (f64, f64) {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let l2 = dx * dx + dy * dy;
    let t = if l2 > 0.0 {
        ((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / l2
    } else {
        0.0
    };
    let tc = t.clamp(0.0, 1.0);
    (t, distance(p, [a[0] + dx * tc, a[1] + dy * tc]))
}

/// Even-odd rule; points on the boundary may fall either way.
pub fn point_in_polygon(pt: Point, p: &[Point]) -> bool {
    let n = p.len();
    let mut inside = false;
    for i in 0..n {
        let (a, b) = (p[i], p[(i + n - 1) % n]);
        if (a[1] > pt[1]) != (b[1] > pt[1])
            && pt[0] < (b[0] - a[0]) * (pt[1] - a[1]) / (b[1] - a[1]) + a[0]
        {
            inside = !inside;
        }
    }
    inside
}

/// Inside and more than 0.1 mm from every edge.
pub fn strictly_inside(pt: Point, p: &[Point]) -> bool {
    let n = p.len();
    point_in_polygon(pt, p)
        && (0..n).all(|i| point_segment_distance(pt, p[i], p[(i + 1) % n]) > 1e-4)
}

/// At least 3 distinct points, no touching non-adjacent edges, no spikes, non-zero area.
pub fn is_simple(p: &[Point]) -> bool {
    let n = p.len();
    if n < 3 {
        return false;
    }
    for i in 0..n {
        if (i + 1..n).any(|j| distance(p[i], p[j]) < 1e-6) {
            return false;
        }
    }
    for i in 0..n {
        let (a, b, c) = (p[i], p[(i + 1) % n], p[(i + 2) % n]);
        // Turning back on itself along a line.
        if orient(a, b, c) == 0
            && (b[0] - a[0]) * (c[0] - b[0]) + (b[1] - a[1]) * (c[1] - b[1]) < 0.0
        {
            return false;
        }
        for j in i + 2..n {
            if !(i == 0 && j == n - 1) && segments_touch(a, b, p[j], p[(j + 1) % n]) {
                return false;
            }
        }
    }
    signed_area(p).abs() > EPS
}

/// The area two simple polygons have in common.
pub fn overlap_area(p: &[Point], q: &[Point]) -> f64 {
    let (bp, bq) = (bbox(p), bbox(q));
    if bp[2] <= bq[0] || bq[2] <= bp[0] || bp[3] <= bq[1] || bq[3] <= bp[1] {
        return 0.0;
    }
    let tq = triangulate(q);
    triangulate(p)
        .iter()
        .flat_map(|a| tq.iter().map(move |b| signed_area(&clip(a, b)).abs()))
        .sum()
}

fn bbox(p: &[Point]) -> [f64; 4] {
    p.iter()
        .fold([f64::MAX, f64::MAX, f64::MIN, f64::MIN], |b, q| {
            [
                b[0].min(q[0]),
                b[1].min(q[1]),
                b[2].max(q[0]),
                b[3].max(q[1]),
            ]
        })
}

/// Ear clipping of a simple polygon into counter-clockwise triangles.
fn triangulate(p: &[Point]) -> Vec<[Point; 3]> {
    let mut idx: Vec<usize> = (0..p.len()).collect();
    if signed_area(p) < 0.0 {
        idx.reverse();
    }
    let mut triangles = Vec::new();
    while idx.len() > 3 {
        let m = idx.len();
        let ear = (0..m).find(|&i| {
            let (a, b, c) = (p[idx[(i + m - 1) % m]], p[idx[i]], p[idx[(i + 1) % m]]);
            let turn = cross(a, b, c);
            if turn.abs() < EPS {
                // A vertex on a straight wall: dropping it changes nothing.
                return (b[0] - a[0]) * (c[0] - b[0]) + (b[1] - a[1]) * (c[1] - b[1]) > 0.0;
            }
            turn > 0.0
                && idx.iter().all(|&k| {
                    let v = p[k];
                    v == a || v == b || v == c || !in_triangle(v, a, b, c)
                })
        });
        let Some(i) = ear else { break };
        let (a, b, c) = (p[idx[(i + m - 1) % m]], p[idx[i]], p[idx[(i + 1) % m]]);
        if cross(a, b, c).abs() >= EPS {
            triangles.push([a, b, c]);
        }
        idx.remove(i);
    }
    if idx.len() == 3 {
        triangles.push([p[idx[0]], p[idx[1]], p[idx[2]]]);
    }
    triangles
}

fn in_triangle(v: Point, a: Point, b: Point, c: Point) -> bool {
    cross(a, b, v) >= -EPS && cross(b, c, v) >= -EPS && cross(c, a, v) >= -EPS
}

/// Sutherland–Hodgman: the part of triangle `t` inside the counter-clockwise triangle `by`.
fn clip(t: &[Point; 3], by: &[Point; 3]) -> Vec<Point> {
    let mut out = t.to_vec();
    for i in 0..3 {
        let (a, b) = (by[i], by[(i + 1) % 3]);
        let input = std::mem::take(&mut out);
        for j in 0..input.len() {
            let (s, e) = (input[j], input[(j + 1) % input.len()]);
            let (ds, de) = (cross(a, b, s), cross(a, b, e));
            if ds >= 0.0 {
                out.push(s);
            }
            if (ds >= 0.0) != (de >= 0.0) {
                let t = ds / (ds - de);
                out.push([s[0] + (e[0] - s[0]) * t, s[1] + (e[1] - s[1]) * t]);
            }
        }
        if out.is_empty() {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> Vec<Point> {
        vec![[x0, y0], [x1, y0], [x1, y1], [x0, y1]]
    }

    #[test]
    fn overlap_of_neighbours_concave_shapes_and_crossings() {
        assert!(overlap_area(&rect(0.0, 0.0, 4.0, 3.0), &rect(4.0, 0.0, 8.0, 3.0)).abs() < 1e-9);
        assert!(
            (overlap_area(&rect(0.0, 0.0, 4.0, 3.0), &rect(3.0, 1.0, 8.0, 2.0)) - 1.0).abs() < 1e-9
        );
        // An L (with a vertex on a straight wall) and a square in its notch: no overlap.
        let l = vec![
            [0.0, 0.0],
            [2.0, 0.0],
            [4.0, 0.0],
            [4.0, 2.0],
            [2.0, 2.0],
            [2.0, 4.0],
            [0.0, 4.0],
        ];
        assert!(overlap_area(&l, &rect(2.0, 2.0, 4.0, 4.0)).abs() < 1e-9);
        assert!((overlap_area(&l, &rect(1.0, 1.0, 3.0, 3.0)) - 3.0).abs() < 1e-9);
        assert!((overlap_area(&l, &l) - 12.0).abs() < 1e-9);
    }

    #[test]
    fn simple_polygons() {
        assert!(is_simple(&rect(0.0, 0.0, 1.0, 1.0)));
        assert!(!is_simple(&[
            [0.0, 0.0],
            [1.0, 1.0],
            [1.0, 0.0],
            [0.0, 1.0]
        ]));
        assert!(!is_simple(&[[0.0, 0.0], [1.0, 0.0], [2.0, 0.0]]));
        assert!(!is_simple(&[
            [0.0, 0.0],
            [2.0, 0.0],
            [1.0, 0.0],
            [1.0, 1.0]
        ]));
        assert!((point_segment_distance([1.0, 1.0], [0.0, 0.0], [2.0, 0.0]) - 1.0).abs() < 1e-12);
        assert!(segments_touch(
            [0.0, 0.0],
            [2.0, 0.0],
            [1.0, 0.0],
            [1.0, 1.0]
        ));
    }
}
