//! Portable review steps. Match both entity id and name before changing a document.
use crate::doc::Doc;
use acadrust::{
    render::View,
    types::{Handle, Vector3 as V},
};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub struct Step {
    pub name: String,
    target: [f64; 3],
    direction: [f64; 3],
    height: f64,
    twist: f64,
    explode: f64,
    parts: Vec<Position>,
    layers: Vec<(String, bool)>,
    cut: bool,
    axis: usize,
    offset: f64,
    flip: bool,
    no_caps: bool,
    plane: Option<([f64; 3], [f64; 3])>,
}
#[derive(Serialize, Deserialize)]
struct Position {
    id: u64,
    name: String,
    hidden: bool,
    ghost: bool,
    shift: [f64; 3],
}
fn xyz(v: V) -> [f64; 3] {
    [v.x, v.y, v.z]
}
fn v([x, y, z]: [f64; 3]) -> V {
    V::new(x, y, z)
}
impl Step {
    pub fn capture(doc: &Doc, view: &View, name: String) -> Self {
        let r = &doc.review;
        let mut parts = doc
            .names
            .iter()
            .map(|(id, name)| Position {
                id: id.value(),
                name: name.clone(),
                hidden: doc.hidden.contains(id),
                ghost: r.transparent.contains(id),
                shift: xyz(r.moves.get(id).copied().unwrap_or(V::ZERO)),
            })
            .collect::<Vec<_>>();
        parts.sort_by_key(|p| p.id);
        Self {
            name,
            parts,
            target: xyz(view.target),
            direction: xyz(view.direction),
            height: view.height,
            twist: view.twist,
            layers: doc
                .layers
                .iter()
                .map(|l| (l.name.clone(), l.visible))
                .collect(),
            explode: r.explode,
            cut: r.cut,
            axis: r.axis,
            offset: r.offset,
            flip: r.flip,
            no_caps: r.no_caps,
            plane: r.plane.map(|(a, b)| (xyz(a), xyz(b))),
        }
    }
    fn matches(&self, doc: &Doc) -> bool {
        self.height > 0.
            && v(self.direction).length() > 1e-9
            && self.axis < 3
            && (0.0..=2.).contains(&self.explode)
            && self.plane.is_none_or(|(_, n)| v(n).length() > 1e-9)
            && self.parts.len() == doc.names.len()
            && self.parts.windows(2).all(|a| a[0].id < a[1].id)
            && self
                .parts
                .iter()
                .all(|p| doc.names.get(&Handle::new(p.id)) == Some(&p.name))
            && self.layers.len() == doc.layers.len()
            && self
                .layers
                .iter()
                .zip(&doc.layers)
                .all(|((name, _), layer)| name == &layer.name)
    }
}
pub fn load(doc: &mut Doc, path: &std::path::Path) -> anyhow::Result<()> {
    anyhow::ensure!(path.metadata()?.len() <= 32 << 20, "Review file too large");
    let steps: Vec<Step> = serde_json::from_reader(std::fs::File::open(path)?)?;
    anyhow::ensure!(
        steps.iter().all(|s| s.matches(doc)),
        "Review does not match this model"
    );
    doc.steps = steps;
    doc.play = None;
    Ok(())
}
pub fn recall(doc: &mut Doc, view: &mut View, index: usize) {
    let Some(step) = doc.steps.get(index) else {
        return;
    };
    let r = &mut doc.review;
    view.target = v(step.target);
    view.direction = v(step.direction);
    view.height = step.height;
    view.twist = step.twist;
    r.cut = step.cut;
    r.axis = step.axis;
    r.offset = step.offset;
    r.flip = step.flip;
    r.no_caps = step.no_caps;
    r.plane = step.plane.map(|(a, b)| (v(a), v(b)));
    r.explode = step.explode;
    doc.hidden.clear();
    r.moves.clear();
    r.transparent.clear();
    for p in &step.parts {
        let id = Handle::new(p.id);
        if p.hidden {
            doc.hidden.insert(id);
        }
        if p.ghost {
            r.transparent.insert(id);
        }
        if p.shift != [0.; 3] {
            r.moves.insert(id, v(p.shift));
        }
    }
    for (layer, (_, visible)) in doc.layers.iter_mut().zip(&step.layers) {
        layer.visible = *visible
    }
}
#[cfg(test)]
#[test]
fn restores_component_review() {
    let mut doc = Doc::load(std::path::Path::new("samples/pair.step")).unwrap();
    let id = *doc.names.keys().next().unwrap();
    doc.review.moves.insert(id, V::UNIT_X);
    doc.review.explode = 0.7;
    doc.review.transparent.insert(id);
    let mut view = View::default();
    let s = Step::capture(&doc, &view, "Exploded".into());
    doc.steps = serde_json::from_str(&serde_json::to_string(&[s]).unwrap()).unwrap();
    assert!(doc.steps[0].matches(&doc));
    doc.review = Default::default();
    recall(&mut doc, &mut view, 0);
    assert_eq!(doc.review.moves[&id], V::UNIT_X);
    assert!(doc.review.transparent.contains(&id));
    assert_eq!(doc.review.explode, 0.7);
    doc.names.clear();
    assert!(!doc.steps[0].matches(&doc));
}
