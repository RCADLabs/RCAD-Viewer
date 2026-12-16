//! STEP (ISO 10303-21) import: B-rep shells are triangulated into mesh entities.

use std::path::Path;

use acadrust::CadDocument;
use acadrust::entities::{EntityType, Mesh};
use acadrust::tables::Layer;
use acadrust::types::{Color, Vector3};
use anyhow::{Context, Result, bail};
use truck_meshalgo::prelude::*;
use truck_stepio::r#in::{Table, ruststep};

pub fn load(path: &Path, notes: &mut Vec<String>, names: &mut Vec<String>) -> Result<CadDocument> {
    let bytes =
        std::fs::read(path).with_context(|| format!("could not open {}", path.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let exchange = ruststep::parser::parse(&text)
        .map_err(|error| anyhow::anyhow!("not a readable STEP file: {error}"))?;

    let mut doc = CadDocument::new();
    let part_names = solid_names(&text);
    doc.layers
        .add(Layer::with_color("STEP", Color::from_rgb(170, 180, 195)))
        .ok();
    let (mut shells, mut failed) = (0usize, 0usize);
    for section in &exchange.data {
        let table = Table::from_data_section(section);
        let mut ids: Vec<&u64> = table.shell.keys().collect();
        ids.sort();
        for id in ids {
            // One malformed face must not take the whole model down.
            let mesh = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                shell_mesh(&table, &table.shell[id])
            }));
            match mesh {
                Ok(Some(mut mesh)) => {
                    mesh.common.layer = "STEP".to_string();
                    doc.add_entity(EntityType::Mesh(mesh))?;
                    names.push(part_names.get(id).cloned().unwrap_or_default());
                    shells += 1;
                }
                _ => failed += 1,
            }
        }
    }
    if shells == 0 {
        bail!("no solid or surface geometry could be read from this STEP file");
    }
    if failed > 0 {
        notes.push(format!(
            "{failed} of {} STEP shells could not be converted",
            shells + failed
        ));
    }
    Ok(doc)
}

fn shell_mesh(table: &Table, shell: &truck_stepio::r#in::ShellHolder) -> Option<Mesh> {
    let shell = table.to_compressed_shell(shell).ok()?;
    // Chord tolerance relative to the shell size, so small and large parts get similar facet counts.
    let mut bounds = BoundingBox::<Point3>::new();
    shell.vertices.iter().for_each(|p| bounds.push(*p));
    let diameter = bounds.diameter();
    let tolerance = if diameter.is_finite() && diameter > 0.0 {
        diameter * 0.002
    } else {
        0.01
    };
    let polygon = shell.robust_triangulation(tolerance).to_polygon();

    let vertices: Vec<Vector3> = polygon
        .positions()
        .iter()
        .map(|p| Vector3::new(p.x, p.y, p.z))
        .collect();
    let triangles: Vec<(usize, usize, usize)> = polygon
        .faces()
        .triangle_iter()
        .map(|t| (t[0].pos, t[1].pos, t[2].pos))
        .collect();
    (!triangles.is_empty()).then(|| Mesh::from_triangles(vertices, &triangles))
}

/// Shell id -> part name, from `MANIFOLD_SOLID_BREP('name', #shell)` records.
fn solid_names(text: &str) -> std::collections::HashMap<u64, String> {
    let mut found = std::collections::HashMap::new();
    for line in text.lines() {
        let Some(at) = line.find("MANIFOLD_SOLID_BREP(") else {
            continue;
        };
        let rest = &line[at + 20..];
        let (Some(open), Some(hash)) = (rest.find('\''), rest.find('#')) else {
            continue;
        };
        let Some(close) = rest[open + 1..].find('\'') else {
            continue;
        };
        let name = rest[open + 1..open + 1 + close].trim().to_string();
        let id: String = rest[hash + 1..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if let (false, Ok(id)) = (name.is_empty(), id.parse()) {
            found.insert(id, name);
        }
    }
    found
}
