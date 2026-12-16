//! Loading CAD / mesh files and turning them into a drawable scene.

use std::path::{Path, PathBuf};

use acadrust::objects::ObjectType;
use acadrust::render::{
    CompileOptions, DisplaySpace, Scene, StandardVisualStyle, VisualStyleRequest, compile,
};
use acadrust::{
    CadDocument, DwgReadOptions, DwgReader, DxfReader, DxfReaderConfiguration, ImportConfig,
    import_file,
};
use anyhow::{Context, Result, bail};

pub const CAD_EXT: &[&str] = &["dwg", "dxf", "slddrw", "edrw"];
pub const MESH_EXT: &[&str] = &[
    "step", "stp", "stl", "obj", "gltf", "glb", "fbx", "dae", "sldprt", "sldasm", "eprt", "easm",
    "iges", "igs", "prt", "rcadm", "rcada",
];

pub fn supported(path: &Path) -> bool {
    let ext = ext_of(path);
    CAD_EXT.contains(&ext.as_str()) || MESH_EXT.contains(&ext.as_str())
}

fn ext_of(path: &Path) -> String {
    if path
        .extension()
        .is_some_and(|x| x.to_string_lossy().parse::<u32>().is_ok())
        && path.file_stem().is_some_and(|p| {
            Path::new(p)
                .extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("prt"))
        })
    {
        return "prt".into();
    }
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default()
}

pub struct LayerRow {
    pub name: String,
    pub rgb: [u8; 3],
    pub visible: bool,
    /// At least one primitive in the current space sits on this layer.
    pub used: bool,
}

pub struct Doc {
    pub references: Vec<PathBuf>,
    pub steps: Vec<crate::steps::Step>,
    pub step_name: String,
    pub play: Option<(usize, f64)>,
    pub review: crate::review::Review,
    pub names: std::collections::HashMap<acadrust::types::Handle, String>,
    pub part_names: Vec<String>,
    pub centers: std::collections::HashMap<acadrust::types::Handle, acadrust::types::Vector3>,
    pub initial_space: usize,
    pub initial_layers: Vec<bool>,
    pub path: PathBuf,
    pub cad: CadDocument,
    /// "Model" first, then paper-space layouts in tab order.
    pub sheets: Vec<(String, acadrust::render::Picture)>,
    pub spaces: Vec<String>,
    pub space: usize,
    /// `None` follows the style stored in the drawing.
    pub style: Option<StandardVisualStyle>,
    /// Display style for triangle models.
    pub mesh_style: crate::mesh::MeshStyle,
    /// The file is a triangle model drawn by `mesh::build` rather than the drawing compiler.
    pub mesh_scene: bool,
    pub layers: Vec<LayerRow>,
    full: Scene,
    filtered: Option<Scene>,
    glyph_layers: Vec<String>,
    picture_layers: Vec<String>,
    pub is_mesh: bool,
    pub notes: Vec<String>,
    /// Objects hidden one by one (by their selection handle).
    pub hidden: std::collections::HashSet<acadrust::types::Handle>,
    /// Vertices in the displayed scene; used to decide whether live snapping is affordable.
    pub vertices: usize,
    /// Extents of the displayed scene, cached because computing them walks every vertex.
    pub bounds: Option<(acadrust::types::Vector3, acadrust::types::Vector3)>,
}

impl Doc {
    pub fn load(path: &Path) -> Result<Doc> {
        let ext = ext_of(path);
        let mut references = vec![];
        let mut notes = Vec::new();
        let mut sheets = vec![];
        let mut is_mesh = MESH_EXT.contains(&ext.as_str());
        let mut part_names = Vec::new();
        let mut cad = match ext.as_str() {
            "slddrw" | "edrw" => {
                sheets = crate::native::sheets(path, &ext)?;
                CadDocument::new()
            }
            "sldprt" | "sldasm" | "eprt" | "easm" | "igs" | "iges" | "prt" => {
                match crate::native::load(path, &ext, &mut notes, &mut part_names, &mut references)
                {
                    Ok(cad) => cad,
                    Err(e) if !matches!(ext.as_str(), "igs" | "iges" | "prt") => {
                        sheets = crate::native::sheets(path, &ext)
                            .with_context(|| format!("3D import failed: {e}"))?;
                        notes.push(format!("3D import failed: {e}"));
                        is_mesh = false;
                        CadDocument::new()
                    }
                    Err(e) => return Err(e),
                }
            }
            "rcadm" | "rcada" => {
                let exe = crate::companion().context("RCAD Modeler is required for this file.")?;
                let dir = tempfile::tempdir()?;
                let mesh = dir.path().join("model.stl");
                let result = std::process::Command::new(exe)
                    .arg("--export")
                    .arg(std::path::absolute(path)?)
                    .arg(&mesh)
                    .output()?;
                if !result.status.success() {
                    bail!(
                        "Modeler could not recover geometry. Try opening the file in Modeler for a preview. {}",
                        String::from_utf8_lossy(&result.stderr)
                    )
                }
                notes.push(
                    "Reference mesh from RCAD Modeler; verify configuration and dimensions.".into(),
                );
                import_file(&mesh, &ImportConfig::default())?
            }
            "dwg" => read_dwg(path, &mut notes)?,
            "dxf" => read_dxf(path, &mut notes)?,
            "step" | "stp" => crate::step::load(path, &mut notes, &mut part_names)?,
            _ if is_mesh => import_file(path, &ImportConfig::default())
                .with_context(|| format!("could not import {}", path.display()))?,
            other => bail!("unsupported file type: .{other}"),
        };

        if !is_mesh {
            translate_text_codes(&mut cad);
        }

        let mut layouts: Vec<(i16, String)> = cad
            .objects
            .values()
            .filter_map(|object| match object {
                ObjectType::Layout(layout) if !layout.name.eq_ignore_ascii_case("Model") => {
                    Some((layout.tab_order, layout.name.clone()))
                }
                _ => None,
            })
            .collect();
        layouts.sort();
        layouts.dedup_by(|a, b| a.1 == b.1);
        let mut spaces = vec!["Model".to_string()];
        if !is_mesh {
            spaces.extend(layouts.into_iter().map(|(_, name)| name));
        }

        let mut layers: Vec<LayerRow> = cad
            .layers
            .iter()
            .map(|layer| LayerRow {
                name: layer.name.clone(),
                rgb: layer
                    .color
                    .rgb()
                    .map(|(r, g, b)| [r, g, b])
                    .unwrap_or([255, 255, 255]),
                visible: layer.is_visible(),
                used: false,
            })
            .collect();
        layers.sort_by_key(|row| row.name.to_lowercase());

        if !sheets.is_empty() {
            spaces = sheets.iter().map(|s| s.0.clone()).collect();
            notes.push("Embedded image only. Dimensions cannot be measured.".into());
        }
        let mesh_scene = is_mesh && crate::mesh::has_meshes(&cad);
        let mut doc = Doc {
            references,
            steps: vec![],
            step_name: String::new(),
            play: None,
            review: Default::default(),
            names: Default::default(),
            part_names,
            centers: Default::default(),
            initial_space: 0,
            initial_layers: layers.iter().map(|l| l.visible).collect(),
            path: path.to_path_buf(),
            cad,
            sheets,
            spaces,
            space: 0,
            style: is_mesh.then_some(StandardVisualStyle::ShadedWithEdges),
            mesh_style: crate::mesh::MeshStyle::ShadedEdges,
            mesh_scene,
            layers,
            full: empty_scene(),
            filtered: None,
            glyph_layers: Vec::new(),
            picture_layers: Vec::new(),
            is_mesh,
            notes,
            hidden: Default::default(),
            vertices: 0,
            bounds: None,
        };
        doc.recompile();
        // Drawings that only use paper space would otherwise open blank.
        if doc.bounds.is_none() && doc.spaces.len() > 1 {
            for index in 1..doc.spaces.len() {
                doc.space = index;
                doc.recompile();
                if doc.bounds.is_some() {
                    break;
                }
            }
            if doc.bounds.is_none() {
                doc.space = 0;
                doc.recompile();
            }
        }
        doc.initial_space = doc.space;
        Ok(doc)
    }

    /// Rebuild the display list for the current space and visual style.
    pub fn recompile(&mut self) {
        if let Some((_, picture)) = self.sheets.get(self.space) {
            self.full = empty_scene();
            self.full.pictures.push(picture.clone());
            self.index_layers();
            return;
        }
        // A malformed sheet must not close the viewer: fall back to an empty scene and say so.
        let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if self.mesh_scene {
                crate::mesh::build(&self.cad, self.mesh_style, empty_scene())
            } else {
                compile(&self.cad, &self.options())
            }
        }));
        const FAILED: &str = "This view could not be displayed (the drawing data is damaged).";
        self.notes.retain(|note| note != FAILED);
        self.full = built.unwrap_or_else(|_| {
            self.notes.push(FAILED.to_string());
            empty_scene()
        });
        if self.mesh_scene && self.centers.is_empty() {
            let count = self
                .cad
                .entities()
                .filter(|e| matches!(e, acadrust::EntityType::Mesh(_)))
                .count();
            let named = self.part_names.len() == count;
            let mut index = 0;
            for entity in self.cad.entities() {
                if let acadrust::EntityType::Mesh(mesh) = entity {
                    index += 1;
                    self.names.insert(
                        mesh.common.handle,
                        if named && !self.part_names[index - 1].is_empty() {
                            self.part_names[index - 1].clone()
                        } else {
                            format!("Part {index}")
                        },
                    );
                    if let Some(&first) = mesh.vertices.first() {
                        let (mut a, mut b) = (first, first);
                        for v in &mesh.vertices {
                            a.x = a.x.min(v.x);
                            a.y = a.y.min(v.y);
                            a.z = a.z.min(v.z);
                            b.x = b.x.max(v.x);
                            b.y = b.y.max(v.y);
                            b.z = b.z.max(v.z);
                        }
                        self.centers.insert(mesh.common.handle, (a + b) * 0.5);
                    }
                }
            }
        }
        self.index_layers();
    }

    /// Compile settings for the current space and visual style.
    pub fn options(&self) -> CompileOptions {
        let mut options = CompileOptions::default();
        options.font_dirs = font_dirs();
        if let Some(parent) = self.path.parent() {
            options.resource_dirs.push(parent.to_path_buf());
            options.font_dirs.push(parent.to_path_buf());
        }
        options.space = if self.space == 0 {
            DisplaySpace::Model
        } else {
            DisplaySpace::Layout(self.spaces[self.space].clone())
        };
        if let Some(style) = self.style {
            options.visual_style = VisualStyleRequest::Standard(style);
        }
        options
    }

    fn index_layers(&mut self) {
        let layer_of = |handle| {
            self.cad
                .get_entity(handle)
                .map(|entity| entity.common().layer.clone())
                .unwrap_or_default()
        };
        self.glyph_layers = self
            .full
            .glyphs
            .iter()
            .map(|g| layer_of(g.source.handle))
            .collect();
        self.picture_layers = self
            .full
            .pictures
            .iter()
            .map(|p| layer_of(p.source.handle))
            .collect();

        let mut used = std::collections::HashSet::new();
        for stroke in &self.full.strokes {
            used.insert(stroke.style.layer.as_str());
        }
        for fill in &self.full.fills {
            used.insert(fill.style.layer.as_str());
        }
        for name in self.glyph_layers.iter().chain(&self.picture_layers) {
            used.insert(name.as_str());
        }
        for row in &mut self.layers {
            row.used = used.contains(row.name.as_str());
        }
        self.refilter();
    }

    /// Apply the layer check boxes to the compiled scene.
    pub fn refilter(&mut self) {
        if !self.mesh_scene {
            let mut rebuild = false;
            for row in &self.layers {
                if let Some(l) = self.cad.layers.get_mut(&row.name)
                    && row.visible
                    && !l.is_visible()
                {
                    l.thaw();
                    l.turn_on();
                    rebuild = true;
                }
            }
            if rebuild {
                self.recompile();
                return;
            }
        }
        self.filtered = self.build_filtered();
        let scene = self.scene();
        let vertices = scene.strokes.iter().map(|s| s.points.len()).sum::<usize>()
            + scene.fills.iter().map(|f| f.triangles.len()).sum::<usize>();
        let bounds = scene.bounds_min_max();
        self.vertices = vertices;
        self.bounds = bounds;
    }

    fn build_filtered(&self) -> Option<Scene> {
        let off: std::collections::HashSet<&str> = self
            .layers
            .iter()
            .filter(|row| !row.visible)
            .map(|row| row.name.as_str())
            .collect();
        if off.is_empty() && self.hidden.is_empty() && !self.review.active() {
            return None;
        }
        let objects = &self.hidden;
        let hidden = Hidden { off: &off, objects };
        let full = &self.full;
        let mut scene = empty_scene();
        scene.visual_style = full.visual_style.clone();
        scene.model_lineweight_px_per_mm = full.model_lineweight_px_per_mm;
        scene.sheet_units_per_mm = full.sheet_units_per_mm;
        scene.strokes = full
            .strokes
            .iter()
            .filter(|s| hidden.shows(&s.style.layer, &s.source))
            .cloned()
            .collect();
        scene.fills = full
            .fills
            .iter()
            .filter(|f| hidden.shows(&f.style.layer, &f.source))
            .cloned()
            .collect();
        scene.glyphs = full
            .glyphs
            .iter()
            .zip(&self.glyph_layers)
            .filter(|(glyph, layer)| hidden.shows(layer, &glyph.source))
            .map(|(glyph, _)| glyph.clone())
            .collect();
        scene.pictures = full
            .pictures
            .iter()
            .zip(&self.picture_layers)
            .filter(|(picture, layer)| hidden.shows(layer, &picture.source))
            .map(|(picture, _)| picture.clone())
            .collect();
        if self.mesh_scene
            && self.review.active()
            && let Some(bounds) = full.bounds_min_max()
        {
            self.review.apply(&mut scene, bounds, &self.centers);
        }
        Some(scene)
    }

    /// The scene to draw: the compiled one with hidden layers removed.
    pub fn scene(&self) -> &Scene {
        self.filtered.as_ref().unwrap_or(&self.full)
    }

    /// Human-readable file type, e.g. "DWG (AutoCAD 2018)" or "STEP model".
    pub fn format_label(&self) -> String {
        let ext = ext_of(&self.path);
        if !self.sheets.is_empty() {
            return format!("{} · embedded preview", ext.to_uppercase());
        }
        if self.is_mesh {
            let name = match ext.as_str() {
                "step" | "stp" => "STEP",
                "gltf" | "glb" => "glTF",
                "dae" => "COLLADA",
                other => return format!("{} model", other.to_uppercase()),
            };
            return format!("{name} model");
        }
        let code = format!("{:?}", self.cad.version);
        let release = match code.as_str() {
            "AC1006" => "R10",
            "AC1009" => "R11/R12",
            "AC1012" => "R13",
            "AC1014" => "R14",
            "AC1015" => "2000",
            "AC1018" => "2004",
            "AC1021" => "2007",
            "AC1024" => "2010",
            "AC1027" => "2013",
            "AC1032" => "2018",
            _ => return format!("{} ({code})", ext.to_uppercase()),
        };
        format!("{} (AutoCAD {release})", ext.to_uppercase())
    }

    pub fn file_name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

/// Layers switched off plus objects hidden one by one.
struct Hidden<'a> {
    off: &'a std::collections::HashSet<&'a str>,
    objects: &'a std::collections::HashSet<acadrust::types::Handle>,
}

impl Hidden<'_> {
    fn shows(&self, layer: &str, source: &acadrust::render::EntityRef) -> bool {
        !self.off.contains(layer) && !self.objects.contains(&source.selection_handle())
    }
}

/// Replace AutoCAD's `%%` control codes in every text value with the characters they stand for.
fn translate_text_codes(cad: &mut CadDocument) {
    use acadrust::entities::EntityType;
    let fix = |text: &mut String| {
        if let Some(decoded) = decode_codes(text) {
            *text = decoded;
        }
    };
    for entity in cad.entities_mut() {
        match entity {
            EntityType::Text(text) => fix(&mut text.value),
            EntityType::MText(text) => fix(&mut text.value),
            EntityType::AttributeDefinition(attribute) => fix(&mut attribute.default_value),
            EntityType::AttributeEntity(attribute) => fix(&mut attribute.value),
            EntityType::Insert(insert) => {
                insert
                    .attributes
                    .iter_mut()
                    .for_each(|attribute| fix(&mut attribute.value));
            }
            EntityType::Dimension(dimension) => {
                let base = dimension.base_mut();
                fix(&mut base.text);
                if let Some(user) = &mut base.user_text {
                    fix(user);
                }
            }
            EntityType::Tolerance(tolerance) => fix(&mut tolerance.text),
            _ => {}
        }
    }
}

/// `%%c` → Ø, `%%d` → °, `%%p` → ±, `%%%` → %, `%%nnn` → that character code.
/// Underline / overline / strike toggles (`%%u`, `%%o`, `%%k`) are dropped.
/// Returns `None` when the text holds no codes.
fn decode_codes(text: &str) -> Option<String> {
    if !text.contains("%%") {
        return None;
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '%' && i + 2 < chars.len() && chars[i + 1] == '%' {
            let replacement = match chars[i + 2].to_ascii_lowercase() {
                'c' => Some(Some('Ø')),
                'd' => Some(Some('°')),
                'p' => Some(Some('±')),
                '%' => Some(Some('%')),
                'u' | 'o' | 'k' => Some(None),
                _ => None,
            };
            if let Some(replacement) = replacement {
                out.extend(replacement);
                i += 3;
                continue;
            }
            if chars[i + 2].is_ascii_digit() {
                let mut end = i + 2;
                let mut code = 0u32;
                while end < chars.len() && end < i + 5 && chars[end].is_ascii_digit() {
                    code = code * 10 + chars[end].to_digit(10).unwrap_or(0);
                    end += 1;
                }
                out.extend(char::from_u32(code).filter(|c| !c.is_control()));
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::decode_codes;

    #[test]
    fn control_codes() {
        assert_eq!(decode_codes("plain"), None);
        assert_eq!(
            decode_codes("4x %%C16 THRU").as_deref(),
            Some("4x Ø16 THRU")
        );
        assert_eq!(decode_codes("45%%d %%p0.1").as_deref(), Some("45° ±0.1"));
        assert_eq!(
            decode_codes("%%uTITLE%%u 100%%%").as_deref(),
            Some("TITLE 100%")
        );
        assert_eq!(decode_codes("%%065B %%").as_deref(), Some("AB %%"));
        assert_eq!(decode_codes("%%x").as_deref(), Some("%%x"));
    }
}

fn empty_scene() -> Scene {
    compile(&CadDocument::new(), &CompileOptions::default())
}

fn font_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![PathBuf::from(r"C:\Windows\Fonts")];
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        dirs.push(PathBuf::from(local).join(r"Microsoft\Windows\Fonts"));
    }
    dirs.retain(|dir| dir.is_dir());
    dirs
}

fn read_dwg(path: &Path, notes: &mut Vec<String>) -> Result<CadDocument> {
    let strict = DwgReader::from_file(path).and_then(|mut reader| reader.read());
    match strict {
        Ok(doc) => Ok(doc),
        Err(first) => {
            // Damaged or unusual files: skip the records that fail and keep the rest.
            let file = std::fs::File::open(path)
                .with_context(|| format!("could not open {}", path.display()))?;
            let options = DwgReadOptions {
                failsafe: true,
                ..Default::default()
            };
            let mut reader =
                DwgReader::from_stream_with_options(std::io::BufReader::new(file), options);
            let doc = reader
                .read()
                .map_err(|_| anyhow::anyhow!("could not read DWG: {first}"))?;
            // Recovery that salvages nothing is not a drawing; report the real problem.
            if doc.entity_count() == 0 {
                bail!("could not read DWG: {first}");
            }
            notes.push(format!("Opened in recovery mode ({first})"));
            Ok(doc)
        }
    }
}

fn read_dxf(path: &Path, notes: &mut Vec<String>) -> Result<CadDocument> {
    let strict = DxfReader::from_file(path).and_then(|reader| reader.read());
    match strict {
        Ok(doc) => Ok(doc),
        Err(first) => {
            let config = DxfReaderConfiguration {
                failsafe: true,
                ..Default::default()
            };
            let doc = DxfReader::from_file(path)
                .and_then(|reader| reader.with_configuration(config).read())
                .map_err(|_| anyhow::anyhow!("could not read DXF: {first}"))?;
            if doc.entity_count() == 0 {
                bail!("could not read DXF: {first}");
            }
            notes.push(format!("Opened in recovery mode ({first})"));
            Ok(doc)
        }
    }
}
