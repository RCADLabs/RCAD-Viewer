//! Display list for triangle models: smooth shading plus real feature edges.
//!
//! Imported models arrive as triangle soups. Drawing every triangle edge looks like a
//! mesh editor, not a CAD viewer, so this welds vertices, smooths normals across shallow
//! angles, and outlines only creases and open boundaries.

use std::collections::HashMap;

use acadrust::CadDocument;
use acadrust::entities::{EntityType, Mesh};
use acadrust::render::{DrawPath, EntityRef, Fill, LightingModel, Scene, Stroke, Style};
use acadrust::types::{Color, Vector3};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MeshStyle {
    ShadedEdges,
    Shaded,
    HiddenLines,
    Wireframe,
    XRay,
    Facets,
}

impl MeshStyle {
    pub const ALL: [MeshStyle; 6] = [
        MeshStyle::ShadedEdges,
        MeshStyle::Shaded,
        MeshStyle::HiddenLines,
        MeshStyle::Wireframe,
        MeshStyle::XRay,
        MeshStyle::Facets,
    ];

    pub fn label(self) -> &'static str {
        match self {
            MeshStyle::ShadedEdges => "Shaded with edges",
            MeshStyle::Shaded => "Shaded",
            MeshStyle::HiddenLines => "Hidden lines removed",
            MeshStyle::Wireframe => "Wireframe",
            MeshStyle::XRay => "X-ray",
            MeshStyle::Facets => "Shaded with triangles",
        }
    }
}

/// Faces meeting at more than this angle get a visible edge and a hard shading break.
const CREASE_COS: f64 = 0.866_025_403_784; // cos 30°
/// Neutral body color for models that carry none.
const BODY: [u8; 3] = [150, 165, 185];
const EDGE: [u8; 3] = [22, 25, 30];

pub fn has_meshes(cad: &CadDocument) -> bool {
    cad.entities()
        .any(|entity| matches!(entity, EntityType::Mesh(_)))
}

/// Build the scene for every mesh in `cad`. `scene` supplies the non-geometry defaults.
pub fn build(cad: &CadDocument, style: MeshStyle, mut scene: Scene) -> Scene {
    scene.strokes.clear();
    scene.fills.clear();
    scene.glyphs.clear();
    scene.pictures.clear();
    for entity in cad.entities() {
        if let EntityType::Mesh(mesh) = entity {
            add_mesh(&mut scene, cad, mesh, style);
        }
    }
    scene
}

fn body_color(cad: &CadDocument, mesh: &Mesh) -> [u8; 3] {
    let color = match mesh.common.color {
        Color::ByLayer | Color::ByBlock => cad.layers.get(&mesh.common.layer).map(|l| l.color),
        other => Some(other),
    };
    match color.and_then(|c| c.rgb()) {
        // Pure white and pure black are "no color chosen" defaults; shading needs a mid tone.
        Some((r, g, b)) if !(r >= 250 && g >= 250 && b >= 250) && (r, g, b) != (0, 0, 0) => {
            [r, g, b]
        }
        _ => BODY,
    }
}

fn add_mesh(scene: &mut Scene, cad: &CadDocument, mesh: &Mesh, style: MeshStyle) {
    let Some(geometry) = Geometry::new(mesh) else {
        return;
    };
    let source = EntityRef {
        handle: mesh.common.handle,
        insert_path: Vec::new(),
    };
    let layer = mesh.common.layer.clone();
    let rgb = body_color(cad, mesh);
    let look = |rgb: [u8; 3], aci7: bool, opacity: f32| Style {
        layer: layer.clone(),
        aci7,
        rgb,
        opacity,
        lineweight_mm: 0.0,
        cosmetic: true,
        sheet: false,
    };

    let faces = match style {
        MeshStyle::Wireframe => None,
        MeshStyle::HiddenLines => Some((look(rgb, false, 1.0), true)),
        MeshStyle::XRay => Some((look(rgb, false, 0.35), false)),
        _ => Some((look(rgb, false, 1.0), false)),
    };
    if let Some((face_style, background)) = faces {
        let (triangles, normals) = geometry.shaded();
        scene.fills.push(Fill {
            triangles,
            style: face_style,
            source: source.clone(),
            path: DrawPath::Dedicated,
            background,
            vertex_rgb: Vec::new(),
            // A background fill is a depth mask only; it must stay unlit.
            normals: if background { Vec::new() } else { normals },
            lighting: if background {
                LightingModel::None
            } else {
                LightingModel::Phong
            },
            analytic: None,
        });
    }

    let edge_style = match style {
        MeshStyle::Shaded => None,
        MeshStyle::Wireframe | MeshStyle::HiddenLines => Some(look(rgb, true, 1.0)),
        MeshStyle::XRay => Some(look(EDGE, false, 0.8)),
        MeshStyle::ShadedEdges | MeshStyle::Facets => Some(look(EDGE, false, 1.0)),
    };
    if let Some(edge_style) = edge_style {
        for points in geometry.edge_paths(style == MeshStyle::Facets) {
            scene.strokes.push(Stroke {
                points,
                closed: false,
                dot: false,
                style: edge_style.clone(),
                source: source.clone(),
                path: DrawPath::Dedicated,
                curves: Vec::new(),
            });
        }
    }
}

/// Welded triangle mesh with per-face normals.
struct Geometry {
    points: Vec<Vector3>,
    triangles: Vec<[u32; 3]>,
    /// Area-weighted face normals (twice the triangle area long).
    raw: Vec<Vector3>,
    unit: Vec<Vector3>,
}

impl Geometry {
    fn new(mesh: &Mesh) -> Option<Self> {
        let vertices = &mesh.vertices;
        if vertices.is_empty() {
            return None;
        }
        let mut min = vertices[0];
        let mut max = vertices[0];
        for v in vertices {
            min = Vector3::new(min.x.min(v.x), min.y.min(v.y), min.z.min(v.z));
            max = Vector3::new(max.x.max(v.x), max.y.max(v.y), max.z.max(v.z));
        }
        // Weld vertices that coincide: separately tessellated faces repeat their border points.
        let cell = ((max - min).length() * 1e-7).max(1e-12);
        let mut ids: HashMap<[i64; 3], u32> = HashMap::with_capacity(vertices.len());
        let mut points = Vec::new();
        let welded: Vec<u32> = vertices
            .iter()
            .map(|v| {
                let key = [
                    ((v.x - min.x) / cell).round() as i64,
                    ((v.y - min.y) / cell).round() as i64,
                    ((v.z - min.z) / cell).round() as i64,
                ];
                *ids.entry(key).or_insert_with(|| {
                    points.push(*v);
                    (points.len() - 1) as u32
                })
            })
            .collect();

        let mut triangles = Vec::new();
        let mut raw = Vec::new();
        let mut unit = Vec::new();
        for face in &mesh.faces {
            let indices = face.indices();
            if indices.len() < 3 || indices.iter().any(|&i| i >= welded.len()) {
                continue;
            }
            for i in 1..indices.len() - 1 {
                let t = [
                    welded[indices[0]],
                    welded[indices[i]],
                    welded[indices[i + 1]],
                ];
                if t[0] == t[1] || t[1] == t[2] || t[0] == t[2] {
                    continue;
                }
                let (a, b, c) = (
                    points[t[0] as usize],
                    points[t[1] as usize],
                    points[t[2] as usize],
                );
                let normal = (b - a).cross(&(c - a));
                let length = normal.length();
                if !(length > 0.0) || !length.is_finite() {
                    continue;
                }
                triangles.push(t);
                raw.push(normal);
                unit.push(normal / length);
            }
        }
        (!triangles.is_empty()).then_some(Self {
            points,
            triangles,
            raw,
            unit,
        })
    }

    /// Triangle list with one normal per corner, smoothed across shallow angles.
    fn shaded(&self) -> (Vec<Vector3>, Vec<Vector3>) {
        // Faces around each vertex, in compressed rows.
        let mut start = vec![0u32; self.points.len() + 1];
        for t in &self.triangles {
            for &v in t {
                start[v as usize + 1] += 1;
            }
        }
        for i in 0..self.points.len() {
            start[i + 1] += start[i];
        }
        let mut cursor = start.clone();
        let mut around = vec![0u32; self.triangles.len() * 3];
        for (f, t) in self.triangles.iter().enumerate() {
            for &v in t {
                around[cursor[v as usize] as usize] = f as u32;
                cursor[v as usize] += 1;
            }
        }

        let mut triangles = Vec::with_capacity(self.triangles.len() * 3);
        let mut normals = Vec::with_capacity(self.triangles.len() * 3);
        for (f, t) in self.triangles.iter().enumerate() {
            for &v in t {
                let faces = &around[start[v as usize] as usize..start[v as usize + 1] as usize];
                // Fan centres and cone tips touch hundreds of faces; their own normal is right
                // for a flat fan and avoids a quadratic pass.
                let normal = if faces.len() > 96 {
                    self.unit[f]
                } else {
                    let mut sum = Vector3::new(0.0, 0.0, 0.0);
                    for &g in faces {
                        if self.unit[g as usize].dot(&self.unit[f]) >= CREASE_COS {
                            sum = sum + self.raw[g as usize];
                        }
                    }
                    let length = sum.length();
                    if length > 0.0 {
                        sum / length
                    } else {
                        self.unit[f]
                    }
                };
                triangles.push(self.points[v as usize]);
                normals.push(normal);
            }
        }
        (triangles, normals)
    }

    /// Creases and open borders (or every edge when `all`), joined into polylines.
    fn edge_paths(&self, all: bool) -> Vec<Vec<Vector3>> {
        // (first face, faces sharing the edge, sharp)
        let mut edges: HashMap<(u32, u32), (u32, u32, bool)> =
            HashMap::with_capacity(self.triangles.len() * 3 / 2);
        for (f, t) in self.triangles.iter().enumerate() {
            for k in 0..3 {
                let (a, b) = (t[k], t[(k + 1) % 3]);
                let key = (a.min(b), a.max(b));
                edges
                    .entry(key)
                    .and_modify(|(first, count, sharp)| {
                        *count += 1;
                        *sharp |= self.unit[*first as usize].dot(&self.unit[f]) < CREASE_COS;
                    })
                    .or_insert((f as u32, 1, false));
            }
        }
        let mut kept: Vec<(u32, u32)> = edges
            .into_iter()
            .filter(|(_, (_, count, sharp))| all || *count != 2 || *sharp)
            .map(|(key, _)| key)
            .collect();
        kept.sort_unstable();

        // Join edges end to end so a long crease is one stroke, not thousands.
        let mut at: HashMap<u32, Vec<u32>> = HashMap::new();
        for (index, (a, b)) in kept.iter().enumerate() {
            at.entry(*a).or_default().push(index as u32);
            at.entry(*b).or_default().push(index as u32);
        }
        let mut used = vec![false; kept.len()];
        let mut paths = Vec::new();
        for first in 0..kept.len() {
            if used[first] {
                continue;
            }
            used[first] = true;
            let mut chain = vec![kept[first].0, kept[first].1];
            for _ in 0..2 {
                loop {
                    let tail = *chain.last().unwrap();
                    let next = at[&tail].iter().copied().find(|&e| !used[e as usize]);
                    let Some(next) = next else { break };
                    used[next as usize] = true;
                    let (a, b) = kept[next as usize];
                    chain.push(if a == tail { b } else { a });
                }
                chain.reverse();
            }
            paths.push(chain.into_iter().map(|v| self.points[v as usize]).collect());
        }
        paths
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cube() -> Mesh {
        let v = Vector3::new;
        let vertices = vec![
            v(0.0, 0.0, 0.0),
            v(1.0, 0.0, 0.0),
            v(1.0, 1.0, 0.0),
            v(0.0, 1.0, 0.0),
            v(0.0, 0.0, 1.0),
            v(1.0, 0.0, 1.0),
            v(1.0, 1.0, 1.0),
            v(0.0, 1.0, 1.0),
        ];
        let triangles = [
            (0, 2, 1),
            (0, 3, 2),
            (4, 5, 6),
            (4, 6, 7),
            (0, 1, 5),
            (0, 5, 4),
            (1, 2, 6),
            (1, 6, 5),
            (2, 3, 7),
            (2, 7, 6),
            (3, 0, 4),
            (3, 4, 7),
        ];
        Mesh::from_triangles(vertices, &triangles)
    }

    #[test]
    fn cube_outlines_its_twelve_edges_and_stays_flat() {
        let geometry = Geometry::new(&cube()).expect("cube has triangles");
        let segments = |all| {
            geometry
                .edge_paths(all)
                .iter()
                .map(|path| path.len() - 1)
                .sum::<usize>()
        };
        // Feature edges skip the diagonal that splits each square face.
        assert_eq!(segments(false), 12);
        assert_eq!(segments(true), 18);

        let (triangles, normals) = geometry.shaded();
        assert_eq!(triangles.len(), 36);
        assert_eq!(normals.len(), 36);
        // Faces meet at 90°, so no corner normal is blended across an edge.
        assert!(
            normals
                .iter()
                .all(|n| (n.x.abs() + n.y.abs() + n.z.abs() - 1.0).abs() < 1e-9)
        );
    }
}
