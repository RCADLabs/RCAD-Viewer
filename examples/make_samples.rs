//! Writes a few small test drawings into `samples/`.
//!
//! cargo run --example make_samples

use acadrust::entities::{Arc, Circle, EntityType, Line, Text};
use acadrust::tables::Layer;
use acadrust::types::{Color, Vector3};
use acadrust::{CadDocument, DwgWriter, DxfWriter};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    std::fs::create_dir_all("samples")?;
    let mut doc = CadDocument::new();
    for (name, color) in [
        ("OUTLINE", Color::WHITE),
        ("HOLES", Color::RED),
        ("CENTER", Color::CYAN),
        ("NOTES", Color::YELLOW),
        ("图层-中文", Color::GREEN),
    ] {
        doc.layers.add(Layer::with_color(name, color)).ok();
    }
    let add = |doc: &mut CadDocument, layer: &str, mut entity: EntityType| {
        entity.common_mut().layer = layer.to_string();
        doc.add_entity(entity).expect("add entity");
    };

    // A 200 x 120 plate with rounded reference marks.
    let corners = [(0.0, 0.0), (200.0, 0.0), (200.0, 120.0), (0.0, 120.0)];
    for i in 0..4 {
        let (a, b) = (corners[i], corners[(i + 1) % 4]);
        add(
            &mut doc,
            "OUTLINE",
            EntityType::Line(Line::from_coords(a.0, a.1, 0.0, b.0, b.1, 0.0)),
        );
    }
    for (x, y) in [(25.0, 25.0), (175.0, 25.0), (175.0, 95.0), (25.0, 95.0)] {
        add(
            &mut doc,
            "HOLES",
            EntityType::Circle(Circle::from_coords(x, y, 0.0, 8.0)),
        );
        add(
            &mut doc,
            "CENTER",
            EntityType::Line(Line::from_coords(x - 12.0, y, 0.0, x + 12.0, y, 0.0)),
        );
        add(
            &mut doc,
            "CENTER",
            EntityType::Line(Line::from_coords(x, y - 12.0, 0.0, x, y + 12.0, 0.0)),
        );
    }
    add(
        &mut doc,
        "HOLES",
        EntityType::Circle(Circle::from_coords(100.0, 60.0, 0.0, 30.0)),
    );
    let mut arc = Arc::new();
    arc.center = Vector3::new(100.0, 60.0, 0.0);
    arc.radius = 42.0;
    arc.start_angle = 0.0;
    arc.end_angle = std::f64::consts::PI;
    add(&mut doc, "图层-中文", EntityType::Arc(arc));

    let mut title = Text::new();
    title.value = "MOUNTING PLATE 200 x 120".to_string();
    title.insertion_point = Vector3::new(0.0, -20.0, 0.0);
    title.height = 8.0;
    add(&mut doc, "NOTES", EntityType::Text(title));
    let mut note = Text::new();
    note.value = "4x %%C16 THRU".to_string();
    note.insertion_point = Vector3::new(120.0, 135.0, 0.0);
    note.height = 5.0;
    add(&mut doc, "NOTES", EntityType::Text(note));

    DxfWriter::new(&doc).write_to_file("samples/plate.dxf")?;
    DwgWriter::write_to_file("samples/plate.dwg", &doc)?;
    println!("wrote samples/plate.dxf and samples/plate.dwg");

    write_step_samples()?;
    if std::env::args().any(|a| a == "stress") {
        write_stress()?;
    }
    Ok(())
}

/// A 200,000-entity drawing on 400 layers, for checking speed on big files.
fn write_stress() -> Result<(), Box<dyn std::error::Error>> {
    let mut doc = CadDocument::new();
    for i in 0..400 {
        doc.layers
            .add(Layer::with_color(
                format!("L{i:03}"),
                Color::from_index(1 + (i % 6) as i16),
            ))
            .ok();
    }
    let mut n = 0usize;
    for row in 0..250 {
        for col in 0..200 {
            let (x, y) = (col as f64 * 10.0, row as f64 * 10.0);
            let layer = format!("L{:03}", (row * 7 + col) % 400);
            let mut entities = vec![
                EntityType::Line(Line::from_coords(x, y, 0.0, x + 8.0, y + 8.0, 0.0)),
                EntityType::Line(Line::from_coords(x, y + 8.0, 0.0, x + 8.0, y, 0.0)),
                EntityType::Circle(Circle::from_coords(x + 4.0, y + 4.0, 0.0, 3.5)),
            ];
            if (row + col) % 4 == 0 {
                let mut label = Text::new();
                label.value = format!("{row}-{col}");
                label.insertion_point = Vector3::new(x, y + 8.5, 0.0);
                label.height = 1.2;
                entities.push(EntityType::Text(label));
            }
            for mut entity in entities {
                entity.common_mut().layer = layer.clone();
                doc.add_entity(entity)?;
                n += 1;
            }
        }
    }
    DwgWriter::write_to_file("samples/stress.dwg", &doc)?;
    println!("wrote samples/stress.dwg ({n} entities)");
    Ok(())
}

/// A box (flat faces) and a cylinder (curved faces) as STEP solids.
fn write_step_samples() -> Result<(), Box<dyn std::error::Error>> {
    use truck_modeling::{Point3, Rad, Solid, Vector3 as V3, builder};
    use truck_stepio::out;

    let save = |solid: &Solid, path: &str| -> std::io::Result<()> {
        let text = out::CompleteStepDisplay::new(
            out::StepModel::from(&solid.compress()),
            out::StepHeaderDescriptor {
                organization_system: "rcadview samples".to_owned(),
                ..Default::default()
            },
        )
        .to_string();
        std::fs::write(path, text)
    };

    let corner = builder::vertex(Point3::new(0.0, 0.0, 0.0));
    let edge = builder::tsweep(&corner, V3::new(60.0, 0.0, 0.0));
    let face = builder::tsweep(&edge, V3::new(0.0, 40.0, 0.0));
    let block: Solid = builder::tsweep(&face, V3::new(0.0, 0.0, 20.0));
    save(&block, "samples/block.step")?;

    let rim = builder::vertex(Point3::new(15.0, 0.0, 0.0));
    let circle = builder::rsweep(
        &rim,
        Point3::new(0.0, 0.0, 0.0),
        V3::new(0.0, 0.0, 1.0),
        Rad(7.0),
    );
    let disk = builder::try_attach_plane(&[circle])?;
    let cylinder: Solid = builder::tsweep(&disk, V3::new(0.0, 0.0, 40.0));
    save(&cylinder, "samples/cylinder.step")?;
    println!("wrote samples/block.step and samples/cylinder.step");
    Ok(())
}
