//! Agent tools shared by the stdio MCP server (headless) and the desktop
//! control channel (`--control`), so an agent gets the same tools either way.
use crate::Background;
use crate::doc::{self, Doc};
use crate::mesh::MeshStyle;
use acadrust::render::View;
use acadrust::types::{Handle, Vector3};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

/// Canvas size a headless session frames its camera for; previews keep its proportions.
pub const FRAME: (u32, u32) = (1600, 1000);
const NO_DOC: &str = "no document is open; call doc_open first";

/// One headless document session.
pub struct Session {
    pub doc: Option<Doc>,
    pub view: View,
    pub background: Background,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            doc: None,
            view: View::default(),
            background: Background::Dark,
        }
    }
}

impl Session {
    pub fn target(&mut self) -> Target<'_> {
        Target {
            doc: &mut self.doc,
            view: &mut self.view,
            background: &mut self.background,
            size: FRAME,
        }
    }
}

/// What the tools act on: a headless session, or the open window's own fields.
pub struct Target<'a> {
    pub doc: &'a mut Option<Doc>,
    pub view: &'a mut View,
    pub background: &'a mut Background,
    /// Canvas size the camera is framed for.
    pub size: (u32, u32),
}

impl Target<'_> {
    fn fit(&mut self) {
        if let Some(d) = self.doc.as_ref() {
            self.view.frame(d.scene(), self.size.0, self.size.1);
        }
    }
}

// ------------------------------------------------------------------ roots

/// Folders an agent may read from and write to. No root means no access.
#[derive(Clone, Default)]
pub struct Roots {
    read: Vec<PathBuf>,
    write: Option<PathBuf>,
}

impl Roots {
    pub fn new(read: &[PathBuf], write: Option<&Path>) -> Result<Self> {
        let grant = |p: &Path| -> Result<PathBuf> {
            let real = std::fs::canonicalize(p)
                .with_context(|| format!("automation root does not exist: {}", p.display()))?;
            ensure!(
                real.is_dir(),
                "automation root is not a folder: {}",
                p.display()
            );
            Ok(real)
        };
        Ok(Self {
            read: read.iter().map(|p| grant(p)).collect::<Result<_>>()?,
            write: write.map(grant).transpose()?,
        })
    }

    pub fn describe(&self) -> Value {
        json!({
            "read": self.read.iter().map(|p| shown(p)).collect::<Vec<_>>(),
            "write": self.write.as_deref().map(shown),
        })
    }

    /// A file below a read root. Relative requests try the roots in launch order.
    pub fn read(&self, request: &str) -> Result<PathBuf> {
        ensure!(
            !self.read.is_empty(),
            "no read root was granted; start the server with --automation-read-root <folder>"
        );
        let asked = Path::new(request);
        if asked.is_absolute() {
            let real =
                std::fs::canonicalize(asked).with_context(|| format!("not found: {request}"))?;
            ensure!(
                self.read.iter().any(|r| real.starts_with(r)),
                "{request} is outside the read roots"
            );
            ensure!(real.is_file(), "not a file: {request}");
            return Ok(real);
        }
        plain(asked)?;
        for root in &self.read {
            let candidate = root.join(asked);
            if !candidate.exists() {
                continue;
            }
            let real = std::fs::canonicalize(&candidate)?;
            ensure!(
                real.starts_with(root),
                "{request} leads outside its read root"
            );
            ensure!(real.is_file(), "not a file: {request}");
            return Ok(real);
        }
        bail!("{request} was not found under the read roots")
    }

    /// A file path below the write root, with the extension `ext`. An existing
    /// file is allowed only with `overwrite`, and only if it has that extension.
    pub fn write(&self, request: &str, ext: &str, overwrite: bool) -> Result<PathBuf> {
        let root = self.write.as_ref().context(
            "no write root was granted; start the server with --automation-write-root <folder>",
        )?;
        let asked = Path::new(request);
        ensure!(
            asked
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case(ext)),
            "path must end in .{ext}"
        );
        let name = asked.file_name().context("path needs a file name")?;
        let folder = if asked.is_absolute() {
            asked.parent().context("path needs a folder")?.to_path_buf()
        } else {
            plain(asked)?;
            root.join(asked.parent().unwrap_or(Path::new("")))
        };
        let folder = std::fs::canonicalize(&folder)
            .with_context(|| format!("folder does not exist: {}", folder.display()))?;
        ensure!(
            folder.starts_with(root),
            "{request} is outside the write root"
        );
        let target = folder.join(name);
        if target.exists() {
            ensure!(
                overwrite,
                "{} already exists. Pass overwrite=true to replace it.",
                shown(&target)
            );
            ensure!(target.is_file(), "{} is not a file", shown(&target));
        }
        Ok(target)
    }
}

/// A root-relative request may only hold plain names: no `..`, `.`, root or drive.
fn plain(p: &Path) -> Result<()> {
    ensure!(
        p.components().next().is_some()
            && p.components().all(|c| matches!(c, Component::Normal(_))),
        "relative paths may only name folders and files below a root: {}",
        p.display()
    );
    Ok(())
}

/// A path without the `\\?\` prefix canonical Windows paths carry.
pub fn shown(p: &Path) -> String {
    let s = p.display().to_string();
    s.strip_prefix(r"\\?\").map(str::to_owned).unwrap_or(s)
}

// ------------------------------------------------------------------ tools

fn tool(
    name: &str,
    title: &str,
    description: &str,
    properties: Value,
    required: &[&str],
    (read_only, destructive, idempotent): (bool, bool, bool),
) -> Value {
    json!({
        "name": name,
        "title": title,
        "description": description,
        "inputSchema": {"type": "object", "properties": properties, "required": required, "additionalProperties": false},
        "annotations": {
            "title": title,
            "readOnlyHint": read_only,
            "destructiveHint": destructive,
            "idempotentHint": idempotent,
            "openWorldHint": false
        }
    })
}

/// Tool list. `bridge` adds the tools that need a running window.
pub fn tools(bridge: bool) -> Vec<Value> {
    const READ: (bool, bool, bool) = (true, false, true);
    const SET: (bool, bool, bool) = (false, false, true);
    let names = json!({"type": "array", "items": {"type": "string"}, "description": "Names, or #id values from doc_inspect"});
    let side = json!({"type": "integer", "minimum": 64, "maximum": 2048, "description": "Longest edge of the PNG in pixels. Default 1024."});
    let mut list = vec![
        tool(
            "list_formats",
            "List supported formats",
            "File extensions RCAD Viewer can open.",
            json!({}),
            &[],
            READ,
        ),
        tool(
            "doc_open",
            "Open a CAD file",
            "Open a file below a read root and make it the session's document, replacing any open one. Relative paths are looked up in the read roots in launch order.",
            json!({"path": {"type": "string", "description": "Relative to a read root, or absolute beneath one"}}),
            &["path"],
            SET,
        ),
        tool(
            "doc_close",
            "Close the document",
            "Close the session's document.",
            json!({}),
            &[],
            SET,
        ),
        tool(
            "doc_inspect",
            "Inspect the document",
            "Format, sheets, layers, components with hidden and ghost state, bill of materials (volume in mm³), bounding box (model units, read as mm), display settings, camera and import notes. A note starting with 'Incomplete' means geometry is missing. With nothing open, returns {\"document\": null}.",
            json!({}),
            &[],
            READ,
        ),
        tool(
            "doc_reset",
            "Reset the view",
            "Restore the original sheet, display style, layers and camera, clear the section and explode, and show every component.",
            json!({}),
            &[],
            SET,
        ),
        tool(
            "view_set",
            "Set the camera and display",
            "Point the camera with a preset or a direction, zoom, pick a sheet, and set the 3D display style and background. A new direction or sheet refits the view unless fit is false.",
            json!({
                "preset": {"type": "string", "enum": ["top", "bottom", "front", "back", "left", "right", "iso"]},
                "direction": {"type": "array", "items": {"type": "number"}, "minItems": 3, "maxItems": 3, "description": "From the target toward the camera"},
                "zoom": {"type": "number", "exclusiveMinimum": 0, "description": "Magnify by this factor; 2 shows half as much"},
                "fit": {"type": "boolean", "description": "Frame the visible scene"},
                "sheet": {"type": "integer", "minimum": 0, "description": "Sheet or layout index from doc_inspect"},
                "style": {"type": "string", "enum": ["ShadedEdges", "Shaded", "HiddenLines", "Wireframe", "XRay", "Facets"]},
                "background": {"type": "string", "enum": ["dark", "black", "gray", "white"]}
            }),
            &[],
            SET,
        ),
        tool(
            "section_set",
            "Cut a section",
            "Cut a 3D model with a plane across x, y or z. offset runs from -1 to 1 across the model; caps fill the cut faces.",
            json!({
                "enabled": {"type": "boolean"},
                "axis": {"type": "string", "enum": ["x", "y", "z"]},
                "offset": {"type": "number", "minimum": -1, "maximum": 1},
                "flip": {"type": "boolean", "description": "Keep the other side"},
                "caps": {"type": "boolean", "description": "Fill the cut. Default true."}
            }),
            &[],
            SET,
        ),
        tool(
            "components_set",
            "Show, hide, isolate or ghost components",
            "Change component visibility. Applied in this order: show_all, isolate, hide, show, ghost, unghost. An unknown name fails before anything changes.",
            json!({
                "show_all": {"type": "boolean", "description": "Show every component and clear ghosting"},
                "isolate": names.clone(), "hide": names.clone(), "show": names.clone(),
                "ghost": names.clone(), "unghost": names.clone()
            }),
            &[],
            SET,
        ),
        tool(
            "explode_set",
            "Explode an assembly",
            "Move components away from the assembly centre. 0 is assembled; 1 doubles each part's distance from the centre.",
            json!({"amount": {"type": "number", "minimum": 0, "maximum": 2}}),
            &["amount"],
            SET,
        ),
        tool(
            "layers_set",
            "Show or hide layers",
            "Change layer visibility by name. Applied in this order: show_all, only, hide, show.",
            json!({"show_all": {"type": "boolean"}, "only": names.clone(), "hide": names.clone(), "show": names}),
            &[],
            SET,
        ),
        tool(
            "render_preview",
            "Render a preview",
            "Render the document as currently set up (camera, sheet, style, section, visibility) and return a PNG.",
            json!({"max_side": side.clone()}),
            &[],
            READ,
        ),
        tool(
            "doc_export",
            "Export the document",
            "Write a PNG, a binary STL of the displayed triangles, a self-contained WebGL page or a bill of materials CSV below the write root. An existing file of the same type is replaced only with overwrite=true.",
            json!({
                "format": {"type": "string", "enum": ["png", "stl", "html", "bom_csv"]},
                "path": {"type": "string", "description": "Relative to the write root, or absolute beneath it, ending in .png, .stl, .html or .csv"},
                "overwrite": {"type": "boolean"},
                "max_side": side.clone()
            }),
            &["format", "path"],
            (false, true, false),
        ),
    ];
    if bridge {
        list.push(tool(
            "ui_inspect",
            "Inspect the window",
            "Open documents, the active one, the status line, open panels, canvas size, selection, granted roots and the active document as doc_inspect reports it.",
            json!({}),
            &[],
            READ,
        ));
        list.push(tool(
            "ui_screenshot",
            "Screenshot the window's document",
            "Render the active document with the window's camera, section and visibility at the canvas proportions. Panels and markup are not drawn.",
            json!({"max_side": side}),
            &[],
            READ,
        ));
    }
    list
}

/// Reject unknown tools, unknown arguments and missing required ones (JSON-RPC -32602).
pub fn validate(name: &str, args: &Value, bridge: bool) -> std::result::Result<(), String> {
    let list = tools(bridge);
    let spec = list
        .iter()
        .find(|t| t["name"] == name)
        .ok_or_else(|| format!("unknown tool: {name}"))?;
    let empty = Map::new();
    let given = match args {
        Value::Null => &empty,
        Value::Object(m) => m,
        _ => return Err(format!("arguments for {name} must be an object")),
    };
    let props = spec["inputSchema"]["properties"]
        .as_object()
        .unwrap_or(&empty);
    if let Some(key) = given.keys().find(|k| !props.contains_key(*k)) {
        return Err(format!("unknown argument \"{key}\" for {name}"));
    }
    for key in spec["inputSchema"]["required"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let key = key.as_str().unwrap_or_default();
        if given.get(key).is_none_or(Value::is_null) {
            return Err(format!("{name} needs \"{key}\""));
        }
    }
    Ok(())
}

fn get<'a>(a: &'a Value, k: &str) -> Option<&'a Value> {
    a.get(k).filter(|v| !v.is_null())
}
fn text_arg<'a>(a: &'a Value, k: &str) -> Result<Option<&'a str>> {
    get(a, k)
        .map(|v| {
            v.as_str()
                .with_context(|| format!("\"{k}\" must be a string"))
        })
        .transpose()
}
fn flag(a: &Value, k: &str) -> Result<Option<bool>> {
    get(a, k)
        .map(|v| {
            v.as_bool()
                .with_context(|| format!("\"{k}\" must be true or false"))
        })
        .transpose()
}
fn number(a: &Value, k: &str) -> Result<Option<f64>> {
    get(a, k)
        .map(|v| {
            v.as_f64()
                .filter(|x| x.is_finite())
                .with_context(|| format!("\"{k}\" must be a number"))
        })
        .transpose()
}
fn index(a: &Value, k: &str) -> Result<Option<u64>> {
    get(a, k)
        .map(|v| {
            v.as_u64()
                .with_context(|| format!("\"{k}\" must be a whole number"))
        })
        .transpose()
}
fn list(a: &Value, k: &str) -> Result<Vec<String>> {
    let Some(v) = get(a, k) else {
        return Ok(vec![]);
    };
    v.as_array()
        .and_then(|items| {
            items
                .iter()
                .map(|i| i.as_str().map(str::to_owned))
                .collect()
        })
        .with_context(|| format!("\"{k}\" must be a list of names"))
}
pub fn max_side(a: &Value) -> Result<u32> {
    let side = index(a, "max_side")?.unwrap_or(1024);
    ensure!((64..=2048).contains(&side), "max_side must be 64 to 2048");
    Ok(side as u32)
}

/// Run one tool. `doc_open` and `doc_close` are handled by the window itself in bridge mode.
pub fn call(t: &mut Target, roots: &Roots, name: &str, a: &Value) -> Result<Vec<Value>> {
    match name {
        "list_formats" => json_content(&formats()),
        "doc_open" => {
            let path = roots.read(text_arg(a, "path")?.context("\"path\" is required")?)?;
            open(t, Doc::load(&path)?);
            json_content(&summary(t.doc.as_ref().context(NO_DOC)?))
        }
        "doc_close" => {
            *t.doc = None;
            Ok(vec![text("Closed the document.")])
        }
        "doc_inspect" => json_content(&inspect(t.doc.as_ref(), t.view, *t.background)),
        "doc_reset" => {
            reset(t)?;
            Ok(vec![text("Restored the original view.")])
        }
        "view_set" => view_set(t, a),
        "section_set" => section_set(t, a),
        "components_set" => components_set(t, a),
        "explode_set" => {
            let d = t.doc.as_mut().context(NO_DOC)?;
            ensure!(d.centers.len() > 1, "explode needs two or more components");
            let amount = number(a, "amount")?.context("\"amount\" is required")?;
            ensure!((0.0..=2.0).contains(&amount), "amount must be 0 to 2");
            d.review.explode = amount;
            d.refilter();
            Ok(vec![text(format!("Explode set to {amount}."))])
        }
        "layers_set" => layers_set(t, a),
        "render_preview" => Ok(vec![image_content(&preview(t, max_side(a)?)?)]),
        "doc_export" => export(t, roots, a),
        other => bail!("{other} is not available here"),
    }
}

pub fn open(t: &mut Target, d: Doc) {
    *t.view = View::default();
    if d.is_mesh {
        t.view.look_along(Vector3::new(-1.0, -1.0, 1.0));
    }
    *t.doc = Some(d);
    t.fit();
}

fn reset(t: &mut Target) -> Result<()> {
    let d = t.doc.as_mut().context(NO_DOC)?;
    d.play = None;
    d.space = d.initial_space;
    d.style = None;
    d.mesh_style = MeshStyle::ShadedEdges;
    d.review = Default::default();
    d.hidden.clear();
    for (row, on) in d.layers.iter_mut().zip(&d.initial_layers) {
        row.visible = *on;
    }
    d.recompile();
    let mesh = d.is_mesh;
    *t.view = View::default();
    if mesh {
        t.view.look_along(Vector3::new(-1.0, -1.0, 1.0));
    }
    t.fit();
    Ok(())
}

fn view_set(t: &mut Target, a: &Value) -> Result<Vec<Value>> {
    let d = t.doc.as_mut().context(NO_DOC)?;
    let mut refit = false;
    if let Some(i) = index(a, "sheet")? {
        let i = usize::try_from(i)?;
        ensure!(
            i < d.spaces.len(),
            "sheet {i} does not exist; this file has {}",
            d.spaces.len()
        );
        if d.space != i {
            d.space = i;
            d.recompile();
            refit = true;
        }
    }
    if let Some(name) = text_arg(a, "style")? {
        ensure!(d.mesh_scene, "style applies to 3D models");
        let style = MeshStyle::ALL
            .iter()
            .find(|s| format!("{s:?}").eq_ignore_ascii_case(name))
            .with_context(|| format!("unknown style {name}"))?;
        d.mesh_style = *style;
        d.recompile();
    }
    if let Some(bg) = text_arg(a, "background")? {
        *t.background = match bg.to_ascii_lowercase().as_str() {
            "dark" => Background::Dark,
            "black" => Background::Black,
            "gray" | "grey" => Background::Gray,
            "white" => Background::White,
            _ => bail!("unknown background {bg}"),
        };
    }
    let mut direction = None;
    if let Some(p) = text_arg(a, "preset")? {
        let (_, v) = crate::STANDARD_VIEWS
            .iter()
            .find(|(label, _)| {
                label
                    .split(' ')
                    .next()
                    .is_some_and(|w| w.eq_ignore_ascii_case(p))
            })
            .with_context(|| format!("unknown preset {p}"))?;
        direction = Some(Vector3::new(v[0], v[1], v[2]));
    }
    if let Some(v) = get(a, "direction") {
        ensure!(direction.is_none(), "give preset or direction, not both");
        let n: Vec<f64> = v
            .as_array()
            .and_then(|items| {
                items
                    .iter()
                    .map(|x| x.as_f64().filter(|x| x.is_finite()))
                    .collect()
            })
            .context("direction must be [x, y, z]")?;
        ensure!(
            n.len() == 3 && n.iter().any(|x| x.abs() > 1e-12),
            "direction must be three numbers, not all zero"
        );
        direction = Some(Vector3::new(n[0], n[1], n[2]));
    }
    if let Some(dir) = direction {
        t.view.look_along(dir);
        refit = true;
    }
    if flag(a, "fit")?.unwrap_or(refit) {
        t.fit();
    }
    if let Some(z) = number(a, "zoom")? {
        ensure!(z > 0.0, "zoom must be above 0");
        t.view.height /= z;
    }
    json_content(&camera(t.view))
}

fn section_set(t: &mut Target, a: &Value) -> Result<Vec<Value>> {
    let d = t.doc.as_mut().context(NO_DOC)?;
    ensure!(d.mesh_scene, "sections apply to 3D models");
    let r = &mut d.review;
    if let Some(on) = flag(a, "enabled")? {
        r.cut = on;
    }
    if let Some(x) = text_arg(a, "axis")? {
        r.axis = ["x", "y", "z"]
            .iter()
            .position(|n| n.eq_ignore_ascii_case(x))
            .with_context(|| format!("unknown axis {x}"))?;
        r.plane = None;
    }
    if let Some(o) = number(a, "offset")? {
        ensure!((-1.0..=1.0).contains(&o), "offset must be -1 to 1");
        r.offset = o;
    }
    if let Some(f) = flag(a, "flip")? {
        r.flip = f;
    }
    if let Some(c) = flag(a, "caps")? {
        r.no_caps = !c;
    }
    d.refilter();
    json_content(&section(&d.review))
}

fn components_set(t: &mut Target, a: &Value) -> Result<Vec<Value>> {
    let d = t.doc.as_mut().context(NO_DOC)?;
    ensure!(
        !d.centers.is_empty(),
        "this file has no separate components"
    );
    let resolve = |key: &str| -> Result<HashSet<Handle>> {
        let mut found = HashSet::new();
        for name in list(a, key)? {
            let id = name.strip_prefix('#').and_then(|s| s.parse::<u64>().ok());
            let hits: Vec<Handle> = d
                .centers
                .keys()
                .copied()
                .filter(|h| {
                    id == Some(h.value())
                        || d.names
                            .get(h)
                            .is_some_and(|n| n.eq_ignore_ascii_case(&name))
                })
                .collect();
            ensure!(!hits.is_empty(), "no component named \"{name}\"");
            found.extend(hits);
        }
        Ok(found)
    };
    let (isolate, hide, show, ghost, unghost) = (
        resolve("isolate")?,
        resolve("hide")?,
        resolve("show")?,
        resolve("ghost")?,
        resolve("unghost")?,
    );
    if flag(a, "show_all")? == Some(true) {
        d.hidden.clear();
        d.review.transparent.clear();
    }
    if !isolate.is_empty() {
        d.hidden = d
            .centers
            .keys()
            .copied()
            .filter(|h| !isolate.contains(h))
            .collect();
    }
    d.hidden.extend(&hide);
    for h in &show {
        d.hidden.remove(h);
    }
    d.review.transparent.extend(&ghost);
    for h in &unghost {
        d.review.transparent.remove(h);
    }
    d.refilter();
    let hidden = d.centers.keys().filter(|h| d.hidden.contains(h)).count();
    Ok(vec![text(format!(
        "{} of {} components visible, {} ghosted.",
        d.centers.len() - hidden,
        d.centers.len(),
        d.review.transparent.len()
    ))])
}

fn layers_set(t: &mut Target, a: &Value) -> Result<Vec<Value>> {
    let d = t.doc.as_mut().context(NO_DOC)?;
    let (only, hide, show) = (list(a, "only")?, list(a, "hide")?, list(a, "show")?);
    for name in only.iter().chain(&hide).chain(&show) {
        ensure!(
            d.layers.iter().any(|l| l.name.eq_ignore_ascii_case(name)),
            "no layer named \"{name}\""
        );
    }
    let named = |names: &[String], layer: &str| names.iter().any(|n| n.eq_ignore_ascii_case(layer));
    for row in &mut d.layers {
        if flag(a, "show_all")? == Some(true) {
            row.visible = true;
        }
        if !only.is_empty() {
            row.visible = named(&only, &row.name);
        }
        if named(&hide, &row.name) {
            row.visible = false;
        }
        if named(&show, &row.name) {
            row.visible = true;
        }
    }
    d.refilter();
    let on = d.layers.iter().filter(|l| l.visible).count();
    Ok(vec![text(format!(
        "{on} of {} layers visible.",
        d.layers.len()
    ))])
}

/// Width and height with the longest side `side`, keeping the proportions of `size`.
pub fn fit_side((w, h): (u32, u32), side: u32) -> (u32, u32) {
    let (w, h, s) = (w.max(1) as u64, h.max(1) as u64, side as u64);
    if w >= h {
        (s as u32, ((s * h + w / 2) / w).max(1) as u32)
    } else {
        (((s * w + h / 2) / h).max(1) as u32, s as u32)
    }
}

fn preview(t: &Target, side: u32) -> Result<Vec<u8>> {
    let d = t.doc.as_ref().context(NO_DOC)?;
    let (w, h) = fit_side(t.size, side);
    png(&crate::render_doc(d, &*t.view, w, h, t.background.rgba())?)
}

pub fn png(img: &image::RgbaImage) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    img.write_to(
        &mut std::io::Cursor::new(&mut bytes),
        image::ImageFormat::Png,
    )?;
    Ok(bytes)
}

fn incomplete(d: &Doc) -> bool {
    d.notes.iter().any(|n| n.starts_with("Incomplete:"))
}

fn export(t: &mut Target, roots: &Roots, a: &Value) -> Result<Vec<Value>> {
    let format = text_arg(a, "format")?.context("\"format\" is required")?;
    let ext = match format {
        "png" => "png",
        "stl" => "stl",
        "html" => "html",
        "bom_csv" => "csv",
        other => bail!("unknown format {other}"),
    };
    let overwrite = flag(a, "overwrite")? == Some(true);
    let path = roots.write(
        text_arg(a, "path")?.context("\"path\" is required")?,
        ext,
        overwrite,
    )?;
    let d = t.doc.as_ref().context(NO_DOC)?;
    let bytes = match format {
        "png" => preview(t, max_side(a)?)?,
        "stl" => {
            ensure!(d.mesh_scene, "STL export needs a 3D model, not a drawing");
            ensure!(
                !incomplete(d),
                "the model has missing geometry; resolve it before exporting"
            );
            let (bytes, count) = crate::stl_bytes(d.scene());
            ensure!(count > 0, "nothing visible to export");
            bytes
        }
        "html" => {
            ensure!(
                !incomplete(d),
                "the model has missing geometry; resolve it before exporting"
            );
            crate::App::html_page(d)
                .map_err(anyhow::Error::msg)?
                .into_bytes()
        }
        _ => {
            let rows = crate::compute_bom(d);
            ensure!(
                !rows.is_empty(),
                "this file has no components for a bill of materials"
            );
            let mut csv = String::from("Qty,Part,Volume (mm3)\n");
            for (name, qty, volume) in rows {
                csv += &format!("{qty},\"{}\",{volume:.3}\n", name.replace('"', "\"\""));
            }
            csv.into_bytes()
        }
    };
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().context("no folder")?)?;
    std::io::Write::write_all(&mut temp, &bytes)?;
    if overwrite {
        temp.persist(&path)?;
    } else {
        temp.persist_noclobber(&path)?;
    }
    Ok(vec![text(format!(
        "Wrote {} ({} bytes).",
        shown(&path),
        bytes.len()
    ))])
}

// ------------------------------------------------------------------ reports

fn formats() -> Value {
    json!({"drawings": doc::CAD_EXT, "models": doc::MESH_EXT})
}

fn kind(d: &Doc) -> &'static str {
    if !d.sheets.is_empty() {
        "drawing image"
    } else if d.is_mesh {
        "3D model"
    } else {
        "drawing"
    }
}

pub fn summary(d: &Doc) -> Value {
    json!({
        "file": d.file_name(),
        "path": shown(&d.path),
        "format": d.format_label(),
        "kind": kind(d),
        "sheets": d.spaces,
        "components": d.centers.len(),
        "notes": d.notes,
    })
}

fn camera(v: &View) -> Value {
    json!({
        "target": [v.target.x, v.target.y, v.target.z],
        "direction": [v.direction.x, v.direction.y, v.direction.z],
        "height": v.height,
        "twist": v.twist,
    })
}

const AXES: [&str; 3] = ["x", "y", "z"];

fn section(r: &crate::review::Review) -> Value {
    json!({
        "enabled": r.cut,
        "axis": AXES[r.axis.min(2)],
        "offset": r.offset,
        "flip": r.flip,
        "caps": !r.no_caps,
        "face_plane": r.plane.is_some(),
    })
}

fn background_name(b: Background) -> &'static str {
    match b {
        Background::Dark => "dark",
        Background::Black => "black",
        Background::Gray => "gray",
        Background::White => "white",
    }
}

pub fn inspect(doc: Option<&Doc>, view: &View, background: Background) -> Value {
    let Some(d) = doc else {
        return json!({"document": null});
    };
    let mut ids: Vec<Handle> = d.centers.keys().copied().collect();
    ids.sort_by_key(|h| h.value());
    let components: Vec<Value> = ids
        .iter()
        .map(|h| {
            json!({
                "id": format!("#{}", h.value()),
                "name": d.names.get(h).cloned().unwrap_or_default(),
                "hidden": d.hidden.contains(h),
                "ghost": d.review.transparent.contains(h),
            })
        })
        .collect();
    let bom: Vec<Value> = crate::compute_bom(d)
        .into_iter()
        .map(|(name, quantity, volume)| json!({"name": name, "quantity": quantity, "volume_mm3": volume}))
        .collect();
    let layers: Vec<Value> = d
        .layers
        .iter()
        .map(|l| json!({"name": l.name, "visible": l.visible, "used": l.used}))
        .collect();
    let bounds = d.bounds.map(|(lo, hi)| {
        json!({"min": [lo.x, lo.y, lo.z], "max": [hi.x, hi.y, hi.z], "size": [hi.x - lo.x, hi.y - lo.y, hi.z - lo.z]})
    });
    json!({"document": {
        "file": d.file_name(),
        "path": shown(&d.path),
        "format": d.format_label(),
        "kind": kind(d),
        "sheets": d.spaces,
        "sheet": d.space,
        "components": components,
        "bill_of_materials": bom,
        "layers": layers,
        "bounds": bounds,
        "vertices": d.vertices,
        "notes": d.notes,
        "display": {
            "style": format!("{:?}", d.mesh_style),
            "background": background_name(background),
            "section": section(&d.review),
            "explode": d.review.explode,
        },
        "camera": camera(view),
    }})
}

pub fn resources() -> Value {
    json!([
        {"uri": "rcad://document", "name": "document", "title": "Open document", "description": "The session's document, as doc_inspect reports it", "mimeType": "application/json"},
        {"uri": "rcad://formats", "name": "formats", "title": "Supported formats", "description": "File extensions RCAD Viewer can open", "mimeType": "application/json"}
    ])
}

pub fn read_resource(
    doc: Option<&Doc>,
    view: &View,
    background: Background,
    uri: &str,
) -> Result<Value> {
    let body = match uri {
        "rcad://document" => inspect(doc, view, background),
        "rcad://formats" => formats(),
        _ => bail!("unknown resource {uri}"),
    };
    Ok(
        json!({"contents": [{"uri": uri, "mimeType": "application/json", "text": serde_json::to_string_pretty(&body)?}]}),
    )
}

// ------------------------------------------------------------------ content

pub fn text(s: impl Into<String>) -> Value {
    json!({"type": "text", "text": s.into()})
}

pub fn json_content(v: &Value) -> Result<Vec<Value>> {
    Ok(vec![text(serde_json::to_string_pretty(v)?)])
}

pub fn image_content(png: &[u8]) -> Value {
    json!({"type": "image", "data": base64(png), "mimeType": "image/png"})
}

/// A tool result that reports a failure to the agent.
pub fn failure(message: String) -> Value {
    json!({"content": [text(message)], "isError": true})
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        s.push(T[(n >> 18 & 63) as usize] as char);
        s.push(T[(n >> 12 & 63) as usize] as char);
        s.push(if c.len() > 1 {
            T[(n >> 6 & 63) as usize] as char
        } else {
            '='
        });
        s.push(if c.len() > 2 {
            T[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(s: &mut Session, roots: &Roots, name: &str, args: Value) -> Result<String> {
        validate(name, &args, false).map_err(anyhow::Error::msg)?;
        let content = call(&mut s.target(), roots, name, &args)?;
        Ok(content[0]["text"].as_str().unwrap_or_default().to_owned())
    }

    #[test]
    fn base64_matches_the_standard_examples() {
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(base64(b"M"), "TQ==");
        assert_eq!(base64(b""), "");
    }

    #[test]
    fn roots_keep_requests_inside() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.step"), "x").unwrap();
        let roots = Roots::new(&[dir.path().into()], Some(dir.path())).unwrap();
        assert!(roots.read("a.step").is_ok());
        assert!(roots.read("../a.step").is_err());
        assert!(roots.read("./a.step").is_err());
        assert!(roots.read("missing.step").is_err());
        let outside = std::fs::canonicalize("Cargo.toml").unwrap();
        assert!(roots.read(outside.to_str().unwrap()).is_err());
        assert!(roots.write("out.png", "png", false).is_ok());
        assert!(roots.write("out.stl", "png", false).is_err());
        assert!(roots.write("no/such/out.png", "png", false).is_err());
        assert!(roots.write("../out.png", "png", false).is_err());
        std::fs::write(dir.path().join("out.png"), "x").unwrap();
        assert!(roots.write("out.png", "png", false).is_err());
        assert!(roots.write("out.png", "png", true).is_ok());
        assert!(Roots::default().read("a.step").is_err());
        assert!(Roots::default().write("x.png", "png", false).is_err());
        assert!(Roots::new(&["no-such-folder".into()], None).is_err());
    }

    #[test]
    fn arguments_are_strict_and_every_tool_has_four_hints() {
        assert!(validate("doc_open", &json!({"path": "a"}), false).is_ok());
        assert!(
            validate("doc_open", &json!({"path": "a", "bogus": 1}), false)
                .unwrap_err()
                .contains("bogus")
        );
        assert!(validate("doc_open", &json!({}), false).is_err());
        assert!(validate("ui_inspect", &json!({}), false).is_err());
        assert!(validate("ui_inspect", &json!({}), true).is_ok());
        for t in tools(true) {
            for hint in [
                "readOnlyHint",
                "destructiveHint",
                "idempotentHint",
                "openWorldHint",
            ] {
                assert!(
                    t["annotations"][hint].is_boolean(),
                    "{} lacks {hint}",
                    t["name"]
                );
            }
        }
    }

    #[test]
    fn a_session_reviews_and_exports_an_assembly() {
        let samples = std::fs::canonicalize("samples").unwrap();
        let out = tempfile::tempdir().unwrap();
        let roots = Roots::new(&[samples], Some(out.path())).unwrap();
        let mut s = Session::default();
        assert!(
            run(&mut s, &roots, "doc_inspect", json!({}))
                .unwrap()
                .contains("null")
        );
        assert!(run(&mut s, &roots, "doc_open", json!({"path": "../Cargo.toml"})).is_err());
        run(&mut s, &roots, "doc_open", json!({"path": "pair.step"})).unwrap();

        let info: Value =
            serde_json::from_str(&run(&mut s, &roots, "doc_inspect", json!({})).unwrap()).unwrap();
        let first = info["document"]["components"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let count = info["document"]["components"].as_array().unwrap().len();
        assert!(count >= 2);

        run(
            &mut s,
            &roots,
            "components_set",
            json!({"isolate": [first]}),
        )
        .unwrap();
        assert_eq!(s.doc.as_ref().unwrap().hidden.len(), count - 1);
        assert!(
            run(
                &mut s,
                &roots,
                "components_set",
                json!({"hide": ["no such part"]})
            )
            .is_err()
        );
        assert_eq!(
            s.doc.as_ref().unwrap().hidden.len(),
            count - 1,
            "a failed call changes nothing"
        );
        run(
            &mut s,
            &roots,
            "components_set",
            json!({"show_all": true, "ghost": [first]}),
        )
        .unwrap();
        run(&mut s, &roots, "explode_set", json!({"amount": 0.5})).unwrap();
        run(
            &mut s,
            &roots,
            "section_set",
            json!({"enabled": true, "axis": "y", "offset": 0.25}),
        )
        .unwrap();
        run(
            &mut s,
            &roots,
            "view_set",
            json!({"preset": "front", "zoom": 2}),
        )
        .unwrap();

        let info: Value =
            serde_json::from_str(&run(&mut s, &roots, "doc_inspect", json!({})).unwrap()).unwrap();
        let d = &info["document"];
        assert_eq!(d["display"]["section"]["axis"], "y");
        assert_eq!(d["display"]["explode"], 0.5);
        assert_eq!(d["components"][0]["ghost"], true);
        assert_eq!(d["camera"]["direction"][1], -1.0);

        run(
            &mut s,
            &roots,
            "doc_export",
            json!({"format": "stl", "path": "pair.stl"}),
        )
        .unwrap();
        let size = std::fs::metadata(out.path().join("pair.stl"))
            .unwrap()
            .len();
        assert!(size > 84 && (size - 84) % 50 == 0);
        assert!(
            run(
                &mut s,
                &roots,
                "doc_export",
                json!({"format": "stl", "path": "pair.stl"})
            )
            .is_err()
        );
        run(
            &mut s,
            &roots,
            "doc_export",
            json!({"format": "stl", "path": "pair.stl", "overwrite": true}),
        )
        .unwrap();
        run(
            &mut s,
            &roots,
            "doc_export",
            json!({"format": "bom_csv", "path": "bom.csv"}),
        )
        .unwrap();
        assert!(
            std::fs::read_to_string(out.path().join("bom.csv"))
                .unwrap()
                .starts_with("Qty,Part")
        );
        run(
            &mut s,
            &roots,
            "doc_export",
            json!({"format": "html", "path": "pair.html"}),
        )
        .unwrap();
        assert!(
            run(
                &mut s,
                &roots,
                "doc_export",
                json!({"format": "html", "path": "pair.png"})
            )
            .is_err()
        );

        run(&mut s, &roots, "doc_reset", json!({})).unwrap();
        let d = s.doc.as_ref().unwrap();
        assert!(d.hidden.is_empty() && d.review.explode == 0.0 && !d.review.cut);
        run(&mut s, &roots, "doc_close", json!({})).unwrap();
        assert!(s.doc.is_none());
    }
}
