use acadrust::{
    render::{DrawPath, Scene, Stroke},
    types::{Handle, Vector3 as V},
};
use std::collections::HashMap;

#[derive(Default)]
pub struct Review {
    pub cut: bool,
    pub axis: usize,
    pub flip: bool,
    pub offset: f64,
    pub explode: f64,
    pub moves: HashMap<Handle, V>,
    /// Cut along a picked face: a point on the plane and its normal.
    pub plane: Option<(V, V)>,
    /// Leave the cut open instead of filling the section.
    pub no_caps: bool,
    pub transparent: std::collections::HashSet<Handle>,
}

impl Review {
    pub fn active(&self) -> bool {
        self.cut || !self.moves.is_empty() || self.explode > 0. || !self.transparent.is_empty()
    }
    pub fn apply(&self, scene: &mut Scene, bounds: (V, V), centers: &HashMap<Handle, V>) {
        let (lo, hi) = bounds;
        let center = (lo + hi) * 0.5;
        let shift = |h: &Handle| {
            (centers.get(h).copied().unwrap_or(center) - center) * self.explode
                + self.moves.get(h).copied().unwrap_or(V::ZERO)
        };
        let (base, axis_n) = self
            .plane
            .map(|(p, n)| (p, n))
            .unwrap_or((center, [V::UNIT_X, V::UNIT_Y, V::UNIT_Z][self.axis]));
        let n = axis_n * if self.flip { -1. } else { 1. };
        let reach = (hi - lo).length() * 0.5;
        let origin = if self.plane.is_some() {
            base + axis_n * (self.offset * reach)
        } else {
            center + (hi - lo) * (self.offset * 0.5)
        };
        let distance = |p: V| (p - origin).dot(&n);
        let intersection = |a: V, b: V| a + (b - a) * (distance(a) / (distance(a) - distance(b)));
        let mut edges = Vec::new();
        let mut section: Vec<(V, V)> = Vec::new();
        let mut template = None;
        for mut s in scene.strokes.drain(..) {
            let delta = shift(&s.source.handle);
            for p in &mut s.points {
                *p = *p + delta;
            }
            if !self.cut {
                edges.push(s);
                continue;
            }
            for pair in s.points.windows(2) {
                let (mut a, mut b) = (pair[0], pair[1]);
                match (distance(a) <= 0., distance(b) <= 0.) {
                    (false, false) => continue,
                    (true, false) => b = intersection(a, b),
                    (false, true) => a = intersection(a, b),
                    _ => {}
                }
                edges.push(Stroke {
                    points: vec![a, b],
                    style: s.style.clone(),
                    source: s.source.clone(),
                    path: DrawPath::Dedicated,
                    closed: false,
                    dot: false,
                    curves: vec![],
                });
            }
        }
        for f in &mut scene.fills {
            let delta = shift(&f.source.handle);
            if self.transparent.contains(&f.source.handle) {
                f.style.opacity = 0.28;
            }
            for p in &mut f.triangles {
                *p = *p + delta;
            }
            if !self.cut {
                continue;
            }
            let mut points = vec![];
            let mut normals = vec![];
            for (i, t) in f.triangles.chunks_exact(3).enumerate() {
                let mut poly = [(V::ZERO, V::ZERO); 4];
                let mut count = 0;
                let mut cut = [V::ZERO; 2];
                let mut hits = 0;
                let (mut enter, mut exit) = (V::ZERO, V::ZERO);
                let normal = |j| f.normals.get(i * 3 + j).copied().unwrap_or(V::ZERO);
                for j in 0..3 {
                    let k = (j + 1) % 3;
                    let (a, b) = (t[j], t[k]);
                    if distance(a) <= 0. {
                        poly[count] = (a, normal(j));
                        count += 1;
                    }
                    if (distance(a) <= 0.) != (distance(b) <= 0.) {
                        let p = intersection(a, b);
                        let ratio = distance(a) / (distance(a) - distance(b));
                        poly[count] = (p, normal(j) + (normal(k) - normal(j)) * ratio);
                        count += 1;
                        if distance(a) <= 0. {
                            exit = p;
                        } else {
                            enter = p;
                        }
                        cut[hits] = p;
                        hits += 1;
                    }
                }
                if hits == 2 && cut[0] != cut[1] {
                    section.push((enter, exit));
                    template.get_or_insert_with(|| f.clone());
                    let mut style = f.style.clone();
                    style.rgb = [255, 133, 40];
                    style.aci7 = false;
                    style.opacity = 1.;
                    edges.push(Stroke {
                        points: cut.to_vec(),
                        style,
                        source: f.source.clone(),
                        path: DrawPath::Dedicated,
                        closed: false,
                        dot: false,
                        curves: vec![],
                    });
                }
                for j in 2..count {
                    for k in [0, j - 1, j] {
                        points.push(poly[k].0);
                        if !f.normals.is_empty() {
                            normals.push(poly[k].1);
                        }
                    }
                }
            }
            f.triangles = points;
            f.normals = normals;
        }
        scene.strokes = edges;
        if self.cut
            && !self.no_caps
            && let Some(t) = template
            && let Some(cap) = cap(&section, n, t)
        {
            scene.fills.push(cap);
        }
    }
}

/// Fill the cut outline. Loops are chained from the cut segments; loops running against the
/// outer direction are holes.
fn cap(
    segments: &[(V, V)],
    n: V,
    mut template: acadrust::render::Fill,
) -> Option<acadrust::render::Fill> {
    let key = |p: V| {
        [
            (p.x * 1e5).round() as i64,
            (p.y * 1e5).round() as i64,
            (p.z * 1e5).round() as i64,
        ]
    };
    let mut starts: HashMap<[i64; 3], Vec<usize>> = HashMap::new();
    for (i, s) in segments.iter().enumerate() {
        starts.entry(key(s.0)).or_default().push(i);
    }
    let mut used = vec![false; segments.len()];
    let mut loops: Vec<Vec<V>> = Vec::new();
    for first in 0..segments.len() {
        if used[first] {
            continue;
        }
        used[first] = true;
        let mut points = vec![segments[first].0];
        let mut end = segments[first].1;
        let mut closed = false;
        while points.len() <= segments.len() {
            if key(end) == key(points[0]) {
                closed = true;
                break;
            }
            let Some(next) = starts
                .get(&key(end))
                .and_then(|c| c.iter().copied().find(|i| !used[*i]))
            else {
                break;
            };
            used[next] = true;
            points.push(segments[next].0);
            end = segments[next].1;
        }
        if closed && points.len() >= 3 {
            loops.push(points);
        }
    }
    let u = if n.x.abs() < 0.9 {
        V::UNIT_X.cross(&n)
    } else {
        V::UNIT_Y.cross(&n)
    };
    let u = u * (1. / u.length());
    let w = n.cross(&u);
    let flat = |p: &V| (p.dot(&u), p.dot(&w));
    let area = |l: &Vec<V>| {
        let q: Vec<_> = l.iter().map(flat).collect();
        (0..q.len())
            .map(|i| q[i].0 * q[(i + 1) % q.len()].1 - q[(i + 1) % q.len()].0 * q[i].1)
            .sum::<f64>()
            * 0.5
    };
    let areas: Vec<f64> = loops.iter().map(area).collect();
    let outer_sign = areas
        .iter()
        .copied()
        .fold(
            0.,
            |best: f64, a| if a.abs() > best.abs() { a } else { best },
        )
        .signum();
    if outer_sign == 0. {
        return None;
    }
    let inside = |l: &Vec<V>, p: (f64, f64)| {
        let q: Vec<_> = l.iter().map(flat).collect();
        let mut hit = false;
        for i in 0..q.len() {
            let (a, b) = (q[i], q[(i + 1) % q.len()]);
            if (a.1 > p.1) != (b.1 > p.1) && p.0 < (b.0 - a.0) * (p.1 - a.1) / (b.1 - a.1) + a.0 {
                hit = !hit;
            }
        }
        hit
    };
    let mut groups: Vec<(usize, Vec<usize>)> = (0..loops.len())
        .filter(|i| areas[*i].signum() == outer_sign)
        .map(|i| (i, vec![]))
        .collect();
    for h in (0..loops.len()).filter(|i| areas[*i].signum() != outer_sign) {
        let probe = flat(&loops[h][0]);
        if let Some(g) = groups
            .iter_mut()
            .filter(|g| inside(&loops[g.0], probe))
            .min_by(|a, b| areas[a.0].abs().total_cmp(&areas[b.0].abs()))
        {
            g.1.push(h);
        }
    }
    let (mut triangles, mut normals) = (vec![], vec![]);
    for (outer, holes) in groups {
        let mut points: Vec<V> = loops[outer].clone();
        let mut starts_at = vec![];
        for h in holes {
            starts_at.push(points.len());
            points.extend(loops[h].iter().copied());
        }
        let coords: Vec<f64> = points.iter().flat_map(|p| [p.dot(&u), p.dot(&w)]).collect();
        let Ok(indices) = earcutr::earcut(&coords, &starts_at, 2) else {
            continue;
        };
        for tri in indices.chunks_exact(3) {
            let (a, b, c) = (points[tri[0]], points[tri[1]], points[tri[2]]);
            let order = if (b - a).cross(&(c - a)).dot(&n) >= 0. {
                [a, b, c]
            } else {
                [a, c, b]
            };
            triangles.extend(order);
            normals.extend([n, n, n]);
        }
    }
    if triangles.is_empty() {
        return None;
    }
    template.triangles = triangles;
    template.normals = normals;
    template.vertex_rgb.clear();
    template.style.rgb = [255, 160, 70];
    template.style.aci7 = false;
    template.style.opacity = 1.;
    Some(template)
}
