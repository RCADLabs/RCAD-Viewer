#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod automation;
mod canvas;
mod control;
mod doc;
mod markup;
mod mcp;
mod mesh;
mod native;
#[cfg(windows)]
mod register;
mod review;
mod step;
mod steps;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};

use acadrust::entities::EntityType;
use acadrust::render::{DrawPath, Scene, StandardVisualStyle, View};
use acadrust::types::{Handle, Vector3};
use eframe::egui::{self, Color32, Key, PointerButton, Pos2, Rect, Sense, Stroke, Vec2};
use eframe::egui_wgpu::RenderState;

use canvas::Canvas;
use doc::Doc;
use markup::{Mark, MarkKind, Marks};
use mesh::MeshStyle;

const APP_NAME: &str = "RCAD Viewer";

fn app_icon() -> egui::IconData {
    let img = image::load_from_memory(include_bytes!("../assets/icon-256.png"))
        .expect("bundled icon")
        .into_rgba8();
    let (width, height) = img.dimensions();
    egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    }
}

/// Last GPU validation error. wgpu panics on these unless a handler takes them; a drawing
/// that is too big for the graphics card must show a message, not close the program.
static GPU_ERROR: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn guard_gpu_errors(device: &wgpu::Device) {
    device.on_uncaptured_error(std::sync::Arc::new(|error: wgpu::Error| {
        if let Ok(mut slot) = GPU_ERROR.lock() {
            slot.get_or_insert_with(|| error.to_string());
        }
    }));
}

fn take_gpu_error() -> Option<String> {
    GPU_ERROR.lock().ok().and_then(|mut slot| slot.take())
}

/// Ask for the largest buffers the graphics card offers. The portable default (256 MB) is
/// too small for drawings with a few hundred thousand objects.
fn device_descriptor(adapter: &wgpu::Adapter) -> wgpu::DeviceDescriptor<'static> {
    let base = if adapter.get_info().backend == wgpu::Backend::Gl {
        wgpu::Limits::downlevel_webgl2_defaults()
    } else {
        wgpu::Limits::default()
    };
    let supported = adapter.limits();
    wgpu::DeviceDescriptor {
        label: Some("rcadview"),
        required_limits: wgpu::Limits {
            max_texture_dimension_2d: supported.max_texture_dimension_2d.min(8192),
            max_buffer_size: supported.max_buffer_size,
            max_storage_buffer_binding_size: supported.max_storage_buffer_binding_size,
            ..base
        },
        ..Default::default()
    }
}

/// `rcadview --render <file> <out.png> [sheet-index] [iso]` renders without opening a window.
fn headless(args: &[String]) -> anyhow::Result<()> {
    println!("{}", render_file(args)?);
    Ok(())
}

/// Render a file to a PNG and return the load timing and a one-line summary.
fn render_file(args: &[String]) -> anyhow::Result<String> {
    let (Some(input), Some(output)) = (args.first(), args.get(1)) else {
        anyhow::bail!("usage: rcadview --render <file> <out.png> [sheet-index] [iso]");
    };
    let started = std::time::Instant::now();
    let mut doc = Doc::load(Path::new(input))?;
    let loaded = started.elapsed();
    if let Some(index) = args.get(2).and_then(|a| a.parse::<usize>().ok()) {
        if index < doc.spaces.len() {
            doc.space = index;
            doc.recompile();
        }
    }
    let (w, h) = (1600, 1000);
    let mut view = View::zoom_extents(doc.scene(), w, h);
    if doc.is_mesh || args.iter().any(|a| a == "iso") {
        view.look_along(Vector3::new(-1.0, -1.0, 1.0));
        view.frame(doc.scene(), w, h);
    }
    if let Some(style) = args.iter().find_map(|a| a.strip_prefix("style=")) {
        if let Some(found) = MeshStyle::ALL
            .iter()
            .find(|s| format!("{s:?}").eq_ignore_ascii_case(style))
        {
            doc.mesh_style = *found;
            doc.recompile();
        }
    }
    let background = if args.iter().any(|a| a == "white") {
        Background::White
    } else {
        Background::Dark
    };
    let upload = std::time::Instant::now();
    let image = render_doc(&doc, &view, w, h, background.rgba())?;
    let timing = format!(
        "timing: load+compile {loaded:.2?}, upload+render {:.2?}, vertices {}",
        upload.elapsed(),
        doc.vertices
    );
    image.save(output)?;
    let scene = doc.scene();
    let summary = format!(
        "{}: spaces={:?} space={} entities={} layers={} strokes={} fills={} glyphs={} pictures={} fallbacks={:?} skipped={} notes={:?}",
        doc.file_name(),
        doc.spaces,
        doc.space,
        doc.cad.entity_count(),
        doc.layers.len(),
        scene.strokes.len(),
        scene.fills.len(),
        scene.glyphs.len(),
        scene.pictures.len(),
        scene.fallback_kinds(),
        scene.skipped.len(),
        doc.notes,
    );
    Ok(format!("{timing}\n{summary}"))
}

/// One GPU device for offscreen renders: the command line, MCP and the control channel.
fn offscreen_gpu() -> anyhow::Result<&'static (wgpu::Device, wgpu::Queue)> {
    static GPU: std::sync::OnceLock<Result<(wgpu::Device, wgpu::Queue), String>> =
        std::sync::OnceLock::new();
    GPU.get_or_init(|| {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
                .map_err(|e| format!("no GPU adapter: {e}"))?;
        let (device, queue) =
            pollster::block_on(adapter.request_device(&device_descriptor(&adapter)))
                .map_err(|e| format!("no GPU device: {e}"))?;
        guard_gpu_errors(&device);
        Ok((device, queue))
    })
    .as_ref()
    .map_err(|e| anyhow::anyhow!("{e}"))
}

/// Draw a document offscreen at `w`×`h` with the given camera and background.
fn render_doc(
    doc: &Doc,
    view: &View,
    w: u32,
    h: u32,
    background: [f32; 4],
) -> anyhow::Result<image::RgbaImage> {
    let (device, queue) = offscreen_gpu()?;
    let mut canvas = Canvas::new(device, queue, background);
    canvas.prepare(device, queue, doc.scene(), view, (w, h));
    let pixels = canvas.snapshot(device, queue, view, w, h)?;
    if let Some(error) = take_gpu_error() {
        anyhow::bail!("the graphics card rejected this drawing: {error}");
    }
    image::RgbaImage::from_raw(w, h, pixels).ok_or_else(|| anyhow::anyhow!("bad image size"))
}

/// Desktop launch: files to open, and the optional agent control channel.
struct Launch {
    files: std::collections::VecDeque<PathBuf>,
    control: Option<ControlLaunch>,
}

struct ControlLaunch {
    port: u16,
    token: String,
    token_file: PathBuf,
    roots: automation::Roots,
}

const GUI_USAGE: &str = "usage: rcadview [file]... [--control <port> [--control-token-file <file>] [--automation-read-root <dir>]... [--automation-write-root <dir>]]";

fn launch_args() -> Result<Launch, String> {
    let mut files = std::collections::VecDeque::new();
    let (mut port, mut token_file, mut read, mut write) = (None, None, vec![], None);
    let mut it = std::env::args_os().skip(1);
    while let Some(arg) = it.next() {
        let text = arg.to_string_lossy().into_owned();
        let (flag, inline) = match text.split_once('=') {
            Some((f, v)) if f.starts_with("--") => {
                (f.to_owned(), Some(std::ffi::OsString::from(v)))
            }
            _ => (text.clone(), None),
        };
        if !matches!(
            flag.as_str(),
            "--control"
                | "--control-token-file"
                | "--automation-read-root"
                | "--automation-write-root"
        ) {
            files.push_back(PathBuf::from(arg));
            continue;
        }
        let value = match inline {
            Some(v) => v,
            None => it.next().ok_or(format!("{flag} needs a value"))?,
        };
        if value.is_empty() {
            return Err(format!("{flag} needs a non-empty value"));
        }
        match flag.as_str() {
            "--control" => {
                port = Some(
                    value
                        .to_str()
                        .and_then(|v| v.parse::<u16>().ok())
                        .ok_or("--control takes a port number")?,
                )
            }
            "--control-token-file" => token_file = Some(PathBuf::from(value)),
            "--automation-read-root" => read.push(PathBuf::from(value)),
            _ if write.is_some() => return Err("--automation-write-root may be given once".into()),
            _ => write = Some(PathBuf::from(value)),
        }
    }
    let Some(port) = port else {
        if token_file.is_some() || !read.is_empty() || write.is_some() {
            return Err(
                "--control-token-file and the automation roots need --control <port>".into(),
            );
        }
        return Ok(Launch {
            files,
            control: None,
        });
    };
    let roots = automation::Roots::new(&read, write.as_deref()).map_err(|e| format!("{e:#}"))?;
    let token_file = token_file.unwrap_or_else(control::default_token_file);
    let token = control::load_or_create_token(&token_file).map_err(|e| format!("{e:#}"))?;
    Ok(Launch {
        files,
        control: Some(ControlLaunch {
            port,
            token,
            token_file,
            roots,
        }),
    })
}

fn companion() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let here = exe.parent()?;
    let project = if here.parent()?.ends_with("target") {
        here.parent()?.parent()?
    } else {
        here
    };
    let other = project.parent()?.join("rust-cad-modeler");
    [
        other.join("RCAD Modeler.exe"),
        here.join("RCAD Modeler.exe"),
        other.join("target/release/rcadmodel.exe"),
        here.join("rcadmodel.exe"),
    ]
    .into_iter()
    .find(|p| p.is_file())
}

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "--render") {
        if let Err(error) = headless(&args[1..]) {
            eprintln!("error: {error:#}");
            std::process::exit(1);
        }
        return Ok(());
    }
    if args.first().is_some_and(|a| a == "--mcp") {
        let options = match mcp::parse(&args[1..]) {
            Ok(o) if o.help => {
                println!("{}", mcp::USAGE);
                return Ok(());
            }
            Ok(o) => o,
            Err(usage) => {
                eprintln!("error: {usage}\n{}", mcp::USAGE);
                std::process::exit(2);
            }
        };
        if let Err(error) = mcp::run(options) {
            eprintln!("error: {error:#}");
            std::process::exit(1);
        }
        return Ok(());
    }
    match args.first().map(String::as_str) {
        #[cfg(not(windows))]
        Some("--register" | "--unregister") => {
            eprintln!("File registration is only supported on Windows.");
            std::process::exit(1);
        }
        #[cfg(windows)]
        Some("--register") => {
            let ok = register::register_current().is_ok();
            std::process::exit(if ok { 0 } else { 1 });
        }
        #[cfg(windows)]
        Some("--unregister") => {
            register::unregister();
            return Ok(());
        }
        _ => {}
    }
    let mut options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(APP_NAME)
            .with_icon(std::sync::Arc::new(app_icon()))
            .with_inner_size([1360.0, 860.0])
            .with_min_inner_size([640.0, 420.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    let mut setup = eframe::egui_wgpu::WgpuSetupCreateNew::without_display_handle();
    setup.device_descriptor = std::sync::Arc::new(device_descriptor);
    options.wgpu_options.wgpu_setup = eframe::egui_wgpu::WgpuSetup::CreateNew(setup);
    let launch = match launch_args() {
        Ok(l) => l,
        Err(usage) => {
            rfd::MessageDialog::new()
                .set_title(APP_NAME)
                .set_level(rfd::MessageLevel::Error)
                .set_description(format!("{usage}\n\n{GUI_USAGE}"))
                .show();
            std::process::exit(2);
        }
    };
    eframe::run_native(
        APP_NAME,
        options,
        Box::new(move |cc| {
            let mut app = App::new(cc, launch.files);
            app.start_control(&cc.egui_ctx, launch.control);
            Ok(Box::new(app))
        }),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tool {
    Select,
    Pan,
    Orbit,
    ZoomWindow,
    Zoom,
    Ink,
    Move,
    FacePlane,
    Measure,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Unit {
    Mm,
    Cm,
    M,
    In,
}

impl Unit {
    const ALL: [Unit; 4] = [Unit::Mm, Unit::Cm, Unit::M, Unit::In];
    fn label(self) -> &'static str {
        ["mm", "cm", "m", "in"][self as usize]
    }
    /// Model coordinates are taken to be millimetres.
    fn per_mm(self) -> f64 {
        [1.0, 0.1, 0.001, 1.0 / 25.4][self as usize]
    }
    fn len(self, v: f64) -> String {
        format!("{} {}", num(v * self.per_mm()), self.label())
    }
    fn area(self, v: f64) -> String {
        format!("{} {}²", num(v * self.per_mm().powi(2)), self.label())
    }
    fn volume(self, v: f64) -> String {
        format!("{} {}³", num(v * self.per_mm().powi(3)), self.label())
    }
}

/// Name and density in g/cm³.
const MATERIALS: &[(&str, f64)] = &[
    ("Steel", 7.85),
    ("Stainless steel", 8.0),
    ("Aluminum", 2.70),
    ("Brass", 8.5),
    ("Copper", 8.96),
    ("Titanium", 4.51),
    ("ABS plastic", 1.05),
    ("PLA plastic", 1.24),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum MeasureMode {
    Distance,
    Angle,
    Circle,
    Faces,
}

impl MeasureMode {
    const ALL: [(MeasureMode, &'static str); 4] = [
        (MeasureMode::Distance, "Distance (2 points)"),
        (MeasureMode::Angle, "Angle (3 points)"),
        (MeasureMode::Circle, "Radius (3 points on a circle)"),
        (MeasureMode::Faces, "Face to face"),
    ];
    fn needed(self) -> usize {
        match self {
            MeasureMode::Distance | MeasureMode::Faces => 2,
            _ => 3,
        }
    }
}

/// Rows describing the picked points, and a short text for the callout.
fn measurement(
    mode: MeasureMode,
    pts: &[Vector3],
    normals: &[Vector3],
    unit: Unit,
) -> Option<(Vec<(String, String)>, String)> {
    if pts.len() < mode.needed() {
        return None;
    }
    let mut rows = vec![];
    let short;
    match mode {
        MeasureMode::Distance => {
            let d = pts[1] - pts[0];
            short = unit.len(d.length());
            rows.push(("Distance".into(), short.clone()));
            for (n, v) in [("ΔX", d.x), ("ΔY", d.y), ("ΔZ", d.z)] {
                if v.abs() > 1e-9 {
                    rows.push((n.into(), unit.len(v)));
                }
            }
            rows.push((
                "Angle (XY)".into(),
                format!("{:.3}°", d.y.atan2(d.x).to_degrees()),
            ));
        }
        MeasureMode::Angle => {
            let (u, v) = (pts[0] - pts[1], pts[2] - pts[1]);
            let cos = u.dot(&v) / (u.length() * v.length()).max(1e-300);
            let degrees = cos.clamp(-1., 1.).acos().to_degrees();
            short = format!("{degrees:.3}°");
            rows.push(("Angle".into(), short.clone()));
            rows.push(("Arm 1".into(), unit.len(u.length())));
            rows.push(("Arm 2".into(), unit.len(v.length())));
        }
        MeasureMode::Circle => {
            let (a, b, c) = (pts[0], pts[1], pts[2]);
            let (ab, ac) = (b - a, c - a);
            let cross = ab.cross(&ac);
            let twice = cross.length();
            if twice < 1e-12 {
                return Some((
                    vec![("Radius".into(), "points are collinear".into())],
                    "collinear".into(),
                ));
            }
            let r = ab.length() * ac.length() * (c - b).length() / (2. * twice);
            let centre = a
                + (cross.cross(&ab) * ac.dot(&ac) + ac.cross(&cross) * ab.dot(&ab))
                    * (1. / (2. * twice * twice));
            short = format!("R {}", unit.len(r));
            rows.push(("Radius".into(), unit.len(r)));
            rows.push(("Diameter".into(), unit.len(2. * r)));
            rows.push(("Circumference".into(), unit.len(std::f64::consts::TAU * r)));
            rows.push(("Centre".into(), point(centre)));
        }
        MeasureMode::Faces => {
            let (n1, n2) = (normals.first()?, normals.get(1)?);
            let angle = n1.dot(n2).clamp(-1., 1.).acos().to_degrees();
            if n1.cross(n2).length() < 1e-3 {
                let gap = (pts[1] - pts[0]).dot(n1).abs();
                short = unit.len(gap);
                rows.push(("Parallel faces".into(), "distance".into()));
                rows.push(("Distance".into(), short.clone()));
            } else {
                let between = angle.min(180. - angle);
                short = format!("{between:.3}°");
                rows.push(("Angle between faces".into(), short.clone()));
                rows.push((
                    "Closest point gap".into(),
                    unit.len((pts[1] - pts[0]).length()),
                ));
            }
        }
    }
    Some((rows, short))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Background {
    Dark,
    Black,
    Gray,
    White,
}

impl Background {
    const ALL: [Background; 4] = [
        Background::Dark,
        Background::Black,
        Background::Gray,
        Background::White,
    ];

    fn label(self) -> &'static str {
        match self {
            Background::Dark => "Dark blue",
            Background::Black => "Black",
            Background::Gray => "Gray",
            Background::White => "White",
        }
    }

    fn rgba(self) -> [f32; 4] {
        match self {
            Background::Dark => [33.0 / 255.0, 40.0 / 255.0, 48.0 / 255.0, 1.0],
            Background::Black => [0.0, 0.0, 0.0, 1.0],
            Background::Gray => [0.5, 0.5, 0.52, 1.0],
            Background::White => [1.0, 1.0, 1.0, 1.0],
        }
    }

    /// Color for overlays (measure lines, labels) that reads on this background.
    fn overlay(self) -> Color32 {
        match self {
            Background::White | Background::Gray => Color32::from_rgb(200, 30, 30),
            _ => Color32::from_rgb(255, 210, 60),
        }
    }
}

struct App {
    queue: std::collections::VecDeque<PathBuf>,
    tabs: Vec<(Doc, View, Marks, Option<Extent>)>,
    marks: Marks,
    /// File and timestamp last loaded, so a model rewritten by RCAD Modeler is shown again.
    watched: Option<(PathBuf, std::time::SystemTime)>,
    last_watch: f64,
    reload: bool,
    named_views: Vec<(String, View)>,
    view_name: String,
    bom: Vec<(String, usize, f64)>,
    package_open: bool,
    package_password: String,
    unit: Unit,
    density: f64,
    measure_mode: MeasureMode,
    measure_normals: Vec<Vector3>,
    pinned: Vec<(Vec<Vector3>, String)>,
    animate: bool,
    anim_next: f64,
    anim_index: usize,
    mark_kind: MarkKind,
    drag_start: Option<Vector3>,
    pending_text: Option<(Vector3, String)>,
    stamps: std::collections::HashMap<PathBuf, (egui::TextureHandle, image::RgbaImage)>,
    stamp_choice: Option<PathBuf>,
    markup_open: bool,
    comment_draft: String,
    active_comment: Option<usize>,
    spinning: bool,
    components_open: bool,
    section_open: bool,
    rs: Option<RenderState>,
    canvas: Option<Canvas>,
    doc: Option<Doc>,
    view: View,
    /// The scene or selection changed and must be uploaded again.
    scene_dirty: bool,
    /// Frame the drawing once the canvas size is known.
    fit_pending: bool,
    /// View height and canvas size the text was last rasterised for.
    text_scale: (f64, (u32, u32)),
    /// Time of the last zoom step, so text is re-rasterised once zooming settles.
    last_zoom: f64,
    tool: Tool,
    background: Background,
    selection: Option<Handle>,
    /// Measurements of the selected object, computed once per selection.
    selection_extent: Option<Extent>,
    /// Whole-model measurements for 3D models.
    model_extent: Option<Extent>,
    measure: Vec<Vector3>,
    zoom_box: Option<Pos2>,
    /// Where a measure click would land right now.
    snap_preview: Option<Vector3>,
    cursor_world: Option<Vector3>,
    loading: Option<(String, Receiver<anyhow::Result<Doc>>)>,
    status: String,
    recent: Vec<PathBuf>,
    show_layers: bool,
    show_properties: bool,
    layer_filter: String,
    about_open: bool,
    /// The input method has been switched off for the canvas (done once, on the first frame).
    ime_off: bool,
    /// The graphics card refused the current drawing (usually: too large).
    gpu_error: Option<String>,
    /// Agent requests from the control channel, and the folders they may use.
    control: Option<(Receiver<control::Request>, automation::Roots)>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, initial: std::collections::VecDeque<PathBuf>) -> Self {
        install_fonts(&cc.egui_ctx);
        let rs = cc.wgpu_render_state.clone();
        if let Some(rs) = &rs {
            guard_gpu_errors(&rs.device);
        }
        let background = Background::Dark;
        let canvas = rs
            .as_ref()
            .map(|rs| Canvas::new(&rs.device, &rs.queue, background.rgba()));
        Self {
            queue: initial,
            tabs: vec![],
            marks: Default::default(),
            watched: None,
            last_watch: 0.0,
            reload: false,
            named_views: vec![],
            view_name: String::new(),
            bom: vec![],
            package_open: false,
            package_password: String::new(),
            unit: Unit::Mm,
            density: 7.85,
            measure_mode: MeasureMode::Distance,
            measure_normals: vec![],
            pinned: vec![],
            animate: false,
            anim_next: 0.0,
            anim_index: 0,
            mark_kind: MarkKind::Free,
            drag_start: None,
            pending_text: None,
            stamps: Default::default(),
            stamp_choice: None,
            markup_open: false,
            comment_draft: String::new(),
            active_comment: None,
            spinning: false,
            components_open: false,
            section_open: false,
            rs,
            canvas,
            doc: None,
            view: View::default(),
            scene_dirty: false,
            fit_pending: false,
            text_scale: (1.0, (0, 0)),
            last_zoom: 0.0,
            tool: Tool::Select,
            background,
            selection: None,
            selection_extent: None,
            model_extent: None,
            measure: Vec::new(),
            zoom_box: None,
            snap_preview: None,
            cursor_world: None,
            loading: None,
            status: "Open a file, or drop one onto the window.".to_string(),
            recent: load_recent(),
            show_layers: false,
            show_properties: false,
            layer_filter: String::new(),
            about_open: false,
            ime_off: false,
            gpu_error: None,
            control: None,
        }
    }

    /// Once a second, reload the open file if it changed on disk.
    fn watch_file(&mut self, ctx: &egui::Context) {
        ctx.request_repaint_after(std::time::Duration::from_secs(1));
        let now = ctx.input(|i| i.time);
        if now - self.last_watch < 1.0 || self.loading.is_some() {
            return;
        }
        self.last_watch = now;
        let Some(path) = self.doc.as_ref().map(|d| d.path.clone()) else {
            return;
        };
        let Ok(modified) = std::fs::metadata(&path).and_then(|m| m.modified()) else {
            return;
        };
        let changed = self
            .watched
            .as_ref()
            .is_some_and(|(p, t)| *p == path && *t != modified);
        self.watched = Some((path.clone(), modified));
        if changed {
            self.reload = true;
            self.open(path, ctx);
        }
    }

    /// Start RCAD Modeler, on the model this file was made from when it sits beside it.
    fn open_modeler(&mut self) {
        let exe = companion();
        let Some(exe) = exe else {
            self.status =
                "Could not find RCAD Modeler.exe in rust-cad-modeler or beside Viewer.".into();
            return;
        };
        let mut command = std::process::Command::new(exe);
        let source = self.doc.as_ref().and_then(|d| {
            if d.path.extension().is_some_and(|e| {
                [
                    "sldprt", "sldasm", "slddrw", "rcada", "rcadm", "step", "stp",
                ]
                .iter()
                .any(|s| e.eq_ignore_ascii_case(s))
            }) {
                return Some(d.path.clone());
            }
            let noted = std::fs::read_to_string(d.path.with_extension("source"))
                .ok()
                .map(PathBuf::from);
            noted
                .into_iter()
                .chain([d.path.with_extension("rcadm")])
                .find(|p| {
                    p.extension().is_some_and(|e| {
                        ["rcadm", "rcada", "sldprt", "sldasm", "step", "stp"]
                            .iter()
                            .any(|s| e.eq_ignore_ascii_case(s))
                    }) && p.is_file()
                })
        });
        if let Some(source) = source {
            command.arg(source);
        }
        self.status = match command.spawn() {
            Ok(_) => "Started RCAD Modeler.".into(),
            Err(error) => format!("Could not start RCAD Modeler: {error}"),
        };
    }

    fn open_dialog(&mut self, ctx: &egui::Context) {
        let mut all: Vec<&str> = doc::CAD_EXT.to_vec();
        all.extend_from_slice(doc::MESH_EXT);

        let picked = rfd::FileDialog::new()
            .add_filter("All supported files", &all)
            .add_filter("SOLIDWORKS", &["sldprt", "sldasm", "slddrw"])
            .add_filter("eDrawings", &["eprt", "easm", "edrw"])
            .add_filter("IGES / Creo", &["igs", "iges", "prt"])
            .add_filter("RCAD", &["rcadm", "rcada"])
            .add_filter("Drawings (DWG, DXF)", &["dwg", "dxf"])
            .add_filter("3D models", doc::MESH_EXT)
            .add_filter("All files", &["*"])
            .pick_files();
        if let Some(paths) = picked {
            self.queue.extend(paths);
            ctx.request_repaint();
        }
    }

    fn open(&mut self, path: PathBuf, ctx: &egui::Context) {
        if !doc::supported(&path) {
            self.status = format!("Unsupported file type: {}", path.display());
            return;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let (sender, receiver) = channel();
        let ctx = ctx.clone();
        // Reading and compiling a large drawing can take seconds; keep the window responsive.
        std::thread::Builder::new()
            .name("load".into())
            .stack_size(64 * 1024 * 1024)
            .spawn(move || {
                let result = std::panic::catch_unwind(|| Doc::load(&path)).unwrap_or_else(|_| {
                    Err(anyhow::anyhow!("the file reader crashed on this file"))
                });
                sender.send(result).ok();
                ctx.request_repaint();
            })
            .ok();
        self.status = format!("Loading {name}…");
        self.loading = Some((name, receiver));
    }

    fn poll_loading(&mut self, ctx: &egui::Context) {
        let Some((name, receiver)) = &self.loading else {
            return;
        };
        match receiver.try_recv() {
            Ok(Ok(doc)) => {
                // A reload replaces the open document in place and keeps the camera.
                let reload = std::mem::take(&mut self.reload)
                    && self.doc.as_ref().is_some_and(|d| d.path == doc.path);
                let kept = self.view.clone();
                if reload {
                    self.doc = None;
                }
                self.watched = std::fs::metadata(&doc.path)
                    .and_then(|m| m.modified())
                    .ok()
                    .map(|t| (doc.path.clone(), t));
                self.park();
                remember_recent(&mut self.recent, &doc.path);
                self.status = format!(
                    "{} — {} entities, {} layers{}",
                    doc.file_name(),
                    doc.cad.entity_count(),
                    doc.layers.len(),
                    if doc.bounds.is_none() {
                        " (nothing to display)"
                    } else {
                        ""
                    }
                );
                ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
                    "{} — {APP_NAME}",
                    doc.file_name()
                )));
                self.view = View::default();
                if doc.is_mesh {
                    self.view.look_along(Vector3::new(-1.0, -1.0, 1.0));
                }
                self.tool = Tool::Select;
                self.model_extent = doc.is_mesh.then(|| drawn_extent(doc.scene(), None));
                self.doc = Some(doc);
                self.gpu_error = None;
                take_gpu_error();
                self.selection = None;
                self.measure.clear();
                self.set_selection(None);
                self.scene_dirty = true;
                self.fit_pending = true;
                if reload {
                    self.view = kept;
                    self.fit_pending = false;
                }
                self.loading = None;
            }
            Ok(Err(error)) => {
                self.status = format!("Could not open {name}: {error:#}");
                self.loading = None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.status = format!("Could not open {name}: loading stopped unexpectedly");
                self.loading = None;
            }
        }
    }

    fn export_image(&mut self, print: bool) {
        let (Some(rs), Some(canvas), Some(doc)) = (&self.rs, &mut self.canvas, &self.doc) else {
            return;
        };
        let (w, h) = canvas.size();
        if w == 0 || h == 0 {
            return;
        }
        let path = if print {
            std::env::temp_dir().join("rcadview-print.png")
        } else {
            let stem = doc
                .path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "drawing".into());
            let Some(path) = rfd::FileDialog::new()
                .add_filter("PNG image", &["png"])
                .add_filter("JPEG image", &["jpg"])
                .set_file_name(format!("{stem}.png"))
                .save_file()
            else {
                return;
            };
            path
        };
        // Export at roughly 4K on the long side, keeping the on-screen aspect.
        let scale = (3840.0 / w.max(h) as f32).clamp(1.0, 4.0);
        let (ew, eh) = ((w as f32 * scale) as u32, (h as f32 * scale) as u32);
        if print {
            // Paper is white. The next frame notices the mismatch and restores the screen colour.
            canvas.set_background(&rs.device, &rs.queue, Background::White.rgba());
        }
        // Rasterise text for the export size, then let the next frame restore the screen upload.
        canvas.prepare(&rs.device, &rs.queue, doc.scene(), &self.view, (ew, eh));
        self.scene_dirty = true;
        let result = canvas
            .snapshot(&rs.device, &rs.queue, &self.view, ew, eh)
            .and_then(|pixels| {
                let mut image = image::RgbaImage::from_raw(ew, eh, pixels)
                    .ok_or_else(|| anyhow::anyhow!("bad image size"))?;
                let stamp_images: std::collections::HashMap<_, _> = self
                    .stamps
                    .iter()
                    .map(|(k, v)| (k.clone(), v.1.clone()))
                    .collect();
                self.marks.paint(
                    &mut image,
                    doc.space,
                    &self.view,
                    scale,
                    &stamp_images,
                    load_font().as_ref(),
                );
                let is_jpeg = path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                    e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg")
                });
                if is_jpeg {
                    image::DynamicImage::ImageRgba8(image)
                        .to_rgb8()
                        .save(&path)?;
                } else {
                    image.save(&path)?;
                }
                Ok(())
            });
        self.status = match result {
            Ok(()) if print => {
                // The print dialog and page layout come from the .NET classes built into Windows.
                let script = std::env::temp_dir().join("rcadview-print.ps1");
                let sent =
                    std::fs::write(&script, include_str!("../assets/print.ps1")).and_then(|()| {
                        std::process::Command::new("powershell")
                            .args(["-NoProfile", "-STA", "-ExecutionPolicy", "Bypass"])
                            .args(["-WindowStyle", "Hidden", "-File"])
                            .arg(&script)
                            .arg("-Path")
                            .arg(&path)
                            .spawn()
                    });
                match sent {
                    Ok(_) => "Opening the print dialog…".into(),
                    Err(error) => format!("Could not start printing: {error}"),
                }
            }
            Ok(()) => format!("Saved {} ({ew}×{eh})", path.display()),
            Err(error) => format!("Export failed: {error:#}"),
        };
    }

    // ----------------------------------------------------------------- view

    fn set_selection(&mut self, handle: Option<Handle>) {
        self.selection = handle;
        self.selection_extent = match (handle, &self.doc) {
            (Some(handle), Some(doc)) => Some(drawn_extent(doc.scene(), Some(handle))),
            _ => None,
        };
        if let Some(canvas) = &mut self.canvas {
            canvas.set_selection(handle);
        }
        self.scene_dirty = true;
    }

    fn fit(&mut self) {
        let (Some(doc), Some(canvas)) = (&self.doc, &self.canvas) else {
            return;
        };
        let (w, h) = canvas.size();
        self.view.frame(doc.scene(), w, h);
        self.view.height *= 1. + 95. / h.max(200) as f64;
    }

    /// Frame the selected object.
    fn zoom_selection(&mut self) {
        let (Some(extent), Some(canvas)) = (&self.selection_extent, &self.canvas) else {
            return;
        };
        let Some((min, max)) = extent.bounds else {
            return;
        };
        let (w, h) = canvas.size();
        let center = (min + max) * 0.5;
        let (right, up, _) = self.view.basis();
        let (mut span_u, mut span_v) = (0.0f64, 0.0f64);
        for x in [min.x, max.x] {
            for y in [min.y, max.y] {
                for z in [min.z, max.z] {
                    let d = Vector3::new(x, y, z) - center;
                    span_u = span_u.max(d.dot(&right).abs() * 2.0);
                    span_v = span_v.max(d.dot(&up).abs() * 2.0);
                }
            }
        }
        let aspect = w.max(1) as f64 / h.max(1) as f64;
        self.view.target = center;
        self.view.height = (span_v.max(span_u / aspect) * 1.25).max(1e-9);
    }

    fn hide_selection(&mut self) {
        if let (Some(handle), Some(doc)) = (self.selection, &mut self.doc) {
            doc.hidden.insert(handle);
            doc.refilter();
            self.set_selection(None);
        }
    }

    fn show_all_hidden(&mut self) {
        if let Some(doc) = &mut self.doc {
            if !doc.hidden.is_empty() {
                doc.hidden.clear();
                doc.refilter();
                self.scene_dirty = true;
            }
        }
    }

    fn look(&mut self, direction: Vector3) {
        self.view.look_along(direction);
        self.fit();
    }

    fn set_style(&mut self, style: Option<StandardVisualStyle>) {
        if let Some(doc) = &mut self.doc {
            if doc.style != style {
                doc.style = style;
                doc.recompile();
                self.scene_dirty = true;
            }
        }
    }

    fn set_mesh_style(&mut self, style: MeshStyle) {
        if let Some(doc) = &mut self.doc {
            if doc.mesh_style != style {
                doc.mesh_style = style;
                doc.recompile();
                self.scene_dirty = true;
            }
        }
    }

    fn set_space(&mut self, index: usize) {
        if let Some(doc) = &mut self.doc {
            if doc.space != index && index < doc.spaces.len() {
                doc.space = index;
                doc.recompile();
                self.view = View::default();
                self.measure.clear();
                self.set_selection(None);
                self.fit_pending = true;
            }
        }
    }

    // ------------------------------------------------------------------- ui

    fn reset(&mut self) {
        self.spinning = false;
        self.animate = false;
        let Some(d) = self.doc.as_mut() else { return };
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
        self.view = View::default();
        if d.is_mesh {
            self.view.look_along(Vector3::new(-1., -1., 1.));
        }
        self.tool = Tool::Select;
        self.measure.clear();
        self.set_selection(None);
        self.fit_pending = true;
    }

    fn refresh_review(&mut self) {
        if let Some(d) = &mut self.doc {
            d.refilter();
        }
        self.measure.clear();
        self.set_selection(None);
    }

    fn switch(&mut self, index: Option<usize>, ctx: &egui::Context) {
        let next = index.map(|i| self.tabs.remove(i));
        if index.is_some() {
            self.park();
        }
        self.spinning = false;
        self.animate = false;
        self.doc = None;
        self.marks = Default::default();
        self.model_extent = None;
        self.status = "Ready".into();
        let mut title = APP_NAME.to_owned();
        if let Some((d, v, marks, ext)) = next {
            title = format!("{} — {APP_NAME}", d.file_name());
            self.status = d.file_name();
            self.doc = Some(d);
            self.view = v;
            self.marks = marks;
            self.model_extent = ext;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        self.measure.clear();
        self.tool = Tool::Select;
        self.set_selection(None);
        self.gpu_error = None;
        self.fit_pending = false;
    }

    fn start_control(&mut self, ctx: &egui::Context, launch: Option<ControlLaunch>) {
        let Some(c) = launch else { return };
        let wake = ctx.clone();
        match control::start(c.port, c.token, move || wake.request_repaint()) {
            Ok((requests, port)) => {
                eprintln!(
                    "rcadview: agent control on 127.0.0.1:{port}; token file {}",
                    automation::shown(&c.token_file)
                );
                self.status = format!(
                    "Agent control on 127.0.0.1:{port}. Token file: {}",
                    automation::shown(&c.token_file)
                );
                self.control = Some((requests, c.roots));
            }
            Err(e) => self.status = format!("Agent control is off: {e:#}"),
        }
    }

    fn serve_control(&mut self, ctx: &egui::Context) {
        let Some((requests, _)) = &self.control else {
            return;
        };
        let pending: Vec<control::Request> = requests.try_iter().collect();
        for request in pending {
            let reply = self.control_request(&request.method, &request.params, ctx);
            request.reply.send(reply).ok();
            ctx.request_repaint();
        }
    }

    fn control_request(
        &mut self,
        method: &str,
        params: &serde_json::Value,
        ctx: &egui::Context,
    ) -> control::Reply {
        let internal = |e: anyhow::Error| (-32000, format!("{e:#}"));
        match method {
            "ui.inspect" => Ok(self.ui_state()),
            "resource.read" => {
                let uri = params["uri"].as_str().unwrap_or_default();
                automation::read_resource(self.doc.as_ref(), &self.view, self.background, uri)
                    .map_err(|e| (-32002, format!("{e:#}")))
            }
            "ui.screenshot" => self
                .screenshot(params)
                .map(|png| serde_json::json!({"content": [automation::image_content(&png)]}))
                .map_err(internal),
            "tool.call" => {
                let name = params["name"].as_str().unwrap_or_default();
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or(serde_json::json!({}));
                automation::validate(name, &args, true).map_err(|m| (-32602, m))?;
                let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.tool_call(name, &args, ctx)
                }));
                Ok(match done {
                    Ok(Ok(content)) => serde_json::json!({"content": content}),
                    Ok(Err(e)) => automation::failure(format!("{e:#}")),
                    Err(_) => {
                        automation::failure("RCAD Viewer could not process this request.".into())
                    }
                })
            }
            other => Err((-32601, format!("method not found: {other}"))),
        }
    }

    fn canvas_size(&self) -> (u32, u32) {
        self.canvas
            .as_ref()
            .map(|c| c.size())
            .filter(|(w, h)| *w > 1 && *h > 1)
            .unwrap_or(automation::FRAME)
    }

    fn screenshot(&self, params: &serde_json::Value) -> anyhow::Result<Vec<u8>> {
        use anyhow::Context as _;
        let doc = self
            .doc
            .as_ref()
            .context("no document is open in the window")?;
        let (w, h) = automation::fit_side(self.canvas_size(), automation::max_side(params)?);
        automation::png(&render_doc(doc, &self.view, w, h, self.background.rgba())?)
    }

    fn ui_state(&self) -> serde_json::Value {
        let name = |h: Handle| {
            self.doc
                .as_ref()
                .and_then(|d| d.names.get(&h).cloned())
                .unwrap_or_else(|| format!("#{}", h.value()))
        };
        serde_json::json!({
            "documents": self.tabs.iter().map(|(d, ..)| d.file_name()).chain(self.doc.as_ref().map(|d| d.file_name())).collect::<Vec<_>>(),
            "active": self.doc.as_ref().map(|d| d.file_name()),
            "loading": self.loading.as_ref().map(|(n, _)| n.clone()),
            "status": self.status,
            "panels": {
                "section": self.section_open,
                "components": self.components_open,
                "layers": self.show_layers,
                "properties": self.show_properties,
            },
            "canvas": self.canvas_size(),
            "selection": self.selection.map(name),
            "roots": self.control.as_ref().map(|(_, r)| r.describe()),
            "document": automation::inspect(self.doc.as_ref(), &self.view, self.background)["document"].clone(),
        })
    }

    /// Run an agent tool on the window's own document, camera and background.
    fn tool_call(
        &mut self,
        name: &str,
        args: &serde_json::Value,
        ctx: &egui::Context,
    ) -> anyhow::Result<Vec<serde_json::Value>> {
        use anyhow::Context as _;
        let roots = self
            .control
            .as_ref()
            .map(|(_, r)| r.clone())
            .unwrap_or_default();
        match name {
            "ui_inspect" => automation::json_content(&self.ui_state()),
            "ui_screenshot" => Ok(vec![automation::image_content(&self.screenshot(args)?)]),
            "doc_open" => {
                let path =
                    roots.read(args["path"].as_str().context("\"path\" must be a string")?)?;
                let doc = Doc::load(&path)?;
                let summary = automation::summary(&doc);
                let (sender, receiver) = channel();
                sender.send(Ok(doc)).ok();
                self.loading = Some((
                    summary["file"].as_str().unwrap_or_default().to_owned(),
                    receiver,
                ));
                self.poll_loading(ctx);
                if self.canvas.is_some() {
                    self.fit();
                    self.fit_pending = false;
                }
                automation::json_content(&summary)
            }
            "doc_close" => {
                if self.doc.is_some() {
                    self.close_current(ctx);
                }
                Ok(vec![automation::text("Closed the document.")])
            }
            _ => {
                let size = self.canvas_size();
                let result = automation::call(
                    &mut automation::Target {
                        doc: &mut self.doc,
                        view: &mut self.view,
                        background: &mut self.background,
                        size,
                    },
                    &roots,
                    name,
                    args,
                );
                self.fit_pending = false;
                self.scene_dirty = true;
                self.refresh_review();
                result
            }
        }
    }

    fn park(&mut self) {
        self.spinning = false;
        self.animate = false;
        if let Some(mut d) = self.doc.take() {
            d.play = None;
            self.tabs.push((
                d,
                std::mem::take(&mut self.view),
                std::mem::take(&mut self.marks),
                self.model_extent.take(),
            ));
        }
    }

    fn close_current(&mut self, ctx: &egui::Context) {
        self.doc = None;
        self.switch(self.tabs.len().checked_sub(1), ctx);
    }

    fn review_bar(&mut self, ui: &mut egui::Ui) {
        let mesh = self.doc.as_ref().is_some_and(|d| d.mesh_scene);
        let multi = self.doc.as_ref().is_some_and(|d| d.centers.len() > 1);
        ui.spacing_mut().interact_size.y = 30.;
        ui.horizontal_wrapped(|ui| {
            if ui
                .button("\u{e0f5}  Reset")
                .on_hover_text("Restore original view and visibility (H)")
                .clicked()
            {
                self.reset();
            }
            if mesh {
                ui.toggle_value(&mut self.spinning, "\u{e2ea}  Spin")
                    .on_hover_text("Rotate the view continuously • Esc to stop");
            }
            if ui
                .selectable_label(self.animate, "Animate")
                .on_hover_text("Cycle through the standard views (models) or sheets (drawings)")
                .clicked()
            {
                self.animate = !self.animate;
                self.spinning = false;
                self.anim_next = 0.0;
            }
            if multi {
                if ui
                    .selectable_label(self.tool == Tool::Move, "\u{e121}  Move")
                    .on_hover_text("Drag a component in the view plane • H restores all")
                    .clicked()
                {
                    self.tool = if self.tool == Tool::Move {
                        Tool::Select
                    } else {
                        Tool::Move
                    };
                    self.spinning = false;
                    self.animate = false;
                }
            }
            if multi
                && ui
                    .selectable_label(
                        self.doc.as_ref().unwrap().review.explode > 0.,
                        "\u{e43d}  Explode",
                    )
                    .clicked()
            {
                self.explode();
            }
            if ui
                .selectable_label(self.tool == Tool::Measure, "\u{e14b}  Measure")
                .clicked()
            {
                self.tool = if self.tool == Tool::Measure {
                    Tool::Select
                } else {
                    Tool::Measure
                };
                self.show_properties = self.tool == Tool::Measure;
            }
            if mesh {
                ui.toggle_value(&mut self.section_open, "\u{e2f0}  Section");
            }
            if ui.available_width() < 430. {
                ui.end_row();
            }
            ui.with_layout(
                egui::Layout::right_to_left(egui::Align::Center).with_main_wrap(true),
                |ui| {
                    if mesh {
                        ui.toggle_value(&mut self.components_open, "\u{e2d0}  Components");
                    }
                    ui.toggle_value(&mut self.show_layers, "\u{e529}  Layers");
                    if ui
                        .selectable_label(self.tool == Tool::Ink, "\u{e4f0}  Markup")
                        .on_hover_text("Drag to draw • Ctrl+Z to undo")
                        .clicked()
                    {
                        self.markup_open = self.tool != Tool::Ink || !self.markup_open;
                        self.tool = if self.markup_open {
                            Tool::Ink
                        } else {
                            Tool::Select
                        };
                    }
                    ui.toggle_value(&mut self.show_properties, "\u{e0f9}  Properties");
                    if self.tool == Tool::Ink {
                        if ui.button("Redo").clicked() {
                            self.marks.undo(true);
                        }
                        if ui.button("Undo").clicked() {
                            self.marks.undo(false);
                        }
                    }
                },
            );
        });
    }

    fn explode(&mut self) {
        if let Some(d) = &mut self.doc
            && d.centers.len() > 1
        {
            d.review.explode = if d.review.explode > 0. { 0. } else { 1. };
            self.refresh_review();
            self.fit_pending = true;
        }
    }
    fn stamp_files(&self) -> Vec<PathBuf> {
        let Some(dir) = stamp_dir() else {
            return vec![];
        };
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                    ["png", "jpg", "jpeg"]
                        .iter()
                        .any(|x| e.eq_ignore_ascii_case(x))
                })
            })
            .collect();
        files.sort();
        files
    }

    fn ensure_stamp(&mut self, ctx: &egui::Context, path: &Path) {
        if self.stamps.contains_key(path) {
            return;
        }
        if let Ok(img) = image::open(path) {
            let img = img.to_rgba8();
            let color = egui::ColorImage::from_rgba_unmultiplied(
                [img.width() as usize, img.height() as usize],
                img.as_raw(),
            );
            let tex = ctx.load_texture(
                path.display().to_string(),
                color,
                egui::TextureOptions::LINEAR,
            );
            self.stamps.insert(path.to_path_buf(), (tex, img));
        }
    }

    fn markup_panel(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.heading("Markup");
        ui.horizontal_wrapped(|ui| {
            for (kind, name) in MarkKind::ALL {
                if ui
                    .selectable_value(&mut self.mark_kind, kind, name)
                    .clicked()
                {
                    self.tool = Tool::Ink;
                }
            }
        });
        ui.horizontal(|ui| {
            if ui.button("Undo").clicked() {
                self.marks.undo(false);
            }
            if ui.button("Redo").clicked() {
                self.marks.undo(true);
            }
            if ui.button("Clear all").clicked() {
                self.marks.lines.clear();
                self.marks.redo.clear();
            }
        });
        ui.horizontal(|ui| {
            if ui.button("Save markup…").clicked()
                && let Some(path) = rfd::FileDialog::new()
                    .add_filter("RCAD markup", &["markup"])
                    .set_file_name("drawing.markup")
                    .save_file()
            {
                self.status = match self.marks.save(&path) {
                    Ok(()) => format!("Saved {}", path.display()),
                    Err(error) => format!("Could not save markup: {error}"),
                };
            }
            if ui.button("Load markup…").clicked()
                && let Some(path) = rfd::FileDialog::new()
                    .add_filter("RCAD markup", &["markup"])
                    .pick_file()
            {
                match Marks::load(&path) {
                    Ok(loaded) => {
                        let stamps: Vec<PathBuf> = loaded
                            .lines
                            .iter()
                            .filter_map(|m| m.stamp.clone())
                            .collect();
                        self.marks = loaded;
                        for s in stamps {
                            self.ensure_stamp(&ctx, &s);
                        }
                        self.status = format!("Loaded {}", path.display());
                    }
                    Err(error) => self.status = format!("Could not load markup: {error}"),
                }
            }
        });
        ui.weak("Saved and printed images include strokes, shapes, text and stamps.");
        if self.mark_kind == MarkKind::Stamp {
            ui.separator();
            ui.heading("Stamps");
            for path in self.stamp_files() {
                let name = path
                    .file_stem()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if ui
                    .selectable_label(self.stamp_choice.as_ref() == Some(&path), name)
                    .clicked()
                {
                    self.ensure_stamp(&ctx, &path);
                    self.stamp_choice = Some(path);
                    self.tool = Tool::Ink;
                }
            }
            ui.weak(
                "Drag in the view to place and size. Add PNG or JPEG files to the stamp folder.",
            );
            if ui.button("Open stamp folder").clicked()
                && let Some(dir) = stamp_dir()
            {
                std::process::Command::new("explorer").arg(dir).spawn().ok();
            }
        }
        ui.separator();
        ui.heading("Comments");
        let mut go = None;
        for (i, c) in self.marks.comments.iter().enumerate() {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.horizontal(|ui| {
                    if ui
                        .selectable_label(self.active_comment == Some(i), format!("#{}", i + 1))
                        .clicked()
                    {
                        self.active_comment = Some(i);
                    }
                    if ui.small_button("Go to view").clicked() {
                        go = Some(i);
                    }
                });
                ui.label(&c.text);
                for r in &c.replies {
                    ui.label(format!("   - {r}"));
                }
            });
        }
        if let Some(i) = go {
            self.view = self.marks.comments[i].view.clone();
        }
        ui.text_edit_multiline(&mut self.comment_draft);
        ui.horizontal(|ui| {
            let ready = !self.comment_draft.trim().is_empty();
            if ui
                .add_enabled(ready, egui::Button::new("New comment"))
                .on_hover_text("Remembers the current view")
                .clicked()
            {
                self.marks.comments.push(markup::Comment {
                    text: std::mem::take(&mut self.comment_draft),
                    replies: vec![],
                    view: self.view.clone(),
                });
                self.active_comment = Some(self.marks.comments.len() - 1);
            }
            if ui
                .add_enabled(
                    ready && self.active_comment.is_some(),
                    egui::Button::new("Reply"),
                )
                .clicked()
                && let Some(c) = self
                    .active_comment
                    .and_then(|i| self.marks.comments.get_mut(i))
            {
                c.replies.push(std::mem::take(&mut self.comment_draft));
            }
        });
    }

    fn write_package(&self, path: &Path, password: Option<&str>) -> Result<(), String> {
        use std::io::Write;
        let doc = self.doc.as_ref().ok_or("no document is open")?;
        if !path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
        {
            return Err("Use .zip for packages.".into());
        }
        if doc.notes.iter().any(|s| s.starts_with("Incomplete:")) {
            return Err("Resolve missing geometry before packaging.".into());
        }
        let file = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))
            .map_err(|e| e.to_string())?;
        let mut zip = zip::ZipWriter::new(file);
        let mut options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        if let Some(pw) = password.filter(|p| !p.is_empty()) {
            options = options.with_aes_encryption(zip::AesMode::Aes256, pw);
        }
        let mut add = |name: &str, bytes: &[u8]| -> Result<(), String> {
            zip.start_file(name, options.clone())
                .map_err(|e| e.to_string())?;
            zip.write_all(bytes).map_err(|e| e.to_string())
        };
        add(
            &doc.file_name(),
            &std::fs::read(&doc.path).map_err(|e| e.to_string())?,
        )?;
        for item in &doc.references {
            let name = item
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or("Invalid component name")?;
            add(name, &std::fs::read(item).map_err(|e| e.to_string())?)?;
        }
        if !doc.steps.is_empty() {
            add(
                "review.rcadsteps",
                &serde_json::to_vec(&doc.steps).map_err(|e| e.to_string())?,
            )?;
        }
        if let Ok(exe) = std::env::current_exe().and_then(std::fs::read) {
            add("RCAD Viewer.exe", &exe)?;
        }
        if !self.marks.lines.is_empty() || !self.marks.comments.is_empty() {
            let temp = std::env::temp_dir().join("rcad-package.markup");
            self.marks.save(&temp).map_err(|e| e.to_string())?;
            add(
                "review.markup",
                &std::fs::read(&temp).map_err(|e| e.to_string())?,
            )?;
            std::fs::remove_file(temp).ok();
        }
        zip.finish()
            .map_err(|e| e.to_string())?
            .persist(path)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn send_by_mail(&mut self) {
        let Some(doc) = &self.doc else { return };
        let name = doc.file_name();
        let path = std::env::temp_dir().join(format!("{name}.zip"));
        match self.write_package(&path, None) {
            Ok(()) => {
                // A mail link cannot carry attachments, so show the package for dragging into the message.
                std::process::Command::new("explorer")
                    .arg(format!("/select,{}", path.display()))
                    .spawn()
                    .ok();
                let enc = |s: &str| {
                    s.bytes()
                        .map(|b| {
                            if b.is_ascii_alphanumeric() {
                                (b as char).to_string()
                            } else {
                                format!("%{b:02X}")
                            }
                        })
                        .collect::<String>()
                };
                let link = format!(
                    "mailto:?subject={}&body={}",
                    enc(&format!("{name} (RCAD Viewer)")),
                    enc(&format!(
                        "Attach {name}.zip. It holds the model and a viewer."
                    ))
                );
                std::process::Command::new("cmd")
                    .args(["/c", "start", "", &link])
                    .spawn()
                    .ok();
                self.status = format!(
                    "Package saved to {}; drag it into the new message.",
                    path.display()
                );
            }
            Err(error) => self.status = format!("Could not prepare the package: {error}"),
        }
    }

    fn html_page(doc: &Doc) -> Result<String, String> {
        if doc.notes.iter().any(|s| s.starts_with("Incomplete:")) {
            return Err("Resolve missing geometry before HTML export.".into());
        }
        let scene = doc.scene();
        let triangles: usize = scene.fills.iter().map(|f| f.triangles.len() / 3).sum();
        let points: usize = scene.strokes.iter().map(|s| s.points.len()).sum();
        if triangles == 0 && points == 0 {
            return Err("Nothing to export in this view.".into());
        }
        if triangles > 400_000 || points > 600_000 {
            return Err("This view is too large for a single HTML file.".into());
        }
        let Some((lo, hi)) = doc.bounds else {
            return Err("empty view".into());
        };
        let mut data = String::from("{\"fills\":[");
        for (i, f) in scene.fills.iter().enumerate() {
            if f.background || f.triangles.is_empty() {
                continue;
            }
            if i > 0 && !data.ends_with('[') {
                data.push(',');
            }
            let rgb = f.style.rgb;
            data += &format!("{{\"c\":[{},{},{}],\"p\":[", rgb[0], rgb[1], rgb[2]);
            let flat: Vec<String> = f
                .triangles
                .iter()
                .flat_map(|p| [p.x, p.y, p.z])
                .map(|v| format!("{v:.3}"))
                .collect();
            data += &flat.join(",");
            data += "]}";
        }
        data += "],\"edges\":[";
        let mut segments = Vec::new();
        for s in &scene.strokes {
            for pair in s.points.windows(2) {
                for p in pair {
                    segments.extend([
                        format!("{:.3}", p.x),
                        format!("{:.3}", p.y),
                        format!("{:.3}", p.z),
                    ]);
                }
            }
        }
        data += &segments.join(",");
        data += &format!(
            "],\"min\":[{},{},{}],\"max\":[{},{},{}]}}",
            lo.x, lo.y, lo.z, hi.x, hi.y, hi.z
        );
        let title = doc.file_name();
        let page = include_str!("../assets/viewer.html")
            .replace("__TITLE__", &title)
            .replace("__DATA__", &data);
        Ok(page)
    }

    fn export_html(&mut self) {
        let Some(doc) = &self.doc else { return };
        let page = match Self::html_page(doc) {
            Ok(p) => p,
            Err(e) => {
                self.status = e;
                return;
            }
        };
        let stem = doc
            .path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "model".into());
        let Some(path) = rfd::FileDialog::new()
            .add_filter("Web page", &["html"])
            .set_file_name(format!("{stem}.html"))
            .save_file()
        else {
            return;
        };
        self.status = match std::fs::write(&path, page) {
            Ok(()) => format!("Exported {}", path.display()),
            Err(error) => format!("Could not save HTML: {error}"),
        };
    }

    fn export_stl(&mut self) {
        let Some(doc) = &self.doc else { return };
        let stem = doc
            .path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "model".into());
        if doc.notes.iter().any(|s| s.starts_with("Incomplete:")) {
            self.status = "Resolve missing geometry before STL export.".into();
            return;
        }
        let (bytes, count) = stl_bytes(doc.scene());
        if count == 0 {
            self.status = "Nothing to export: this view has no surfaces.".into();
            return;
        }
        let Some(path) = rfd::FileDialog::new()
            .add_filter("STL model", &["stl"])
            .set_file_name(format!("{stem}.stl"))
            .save_file()
        else {
            return;
        };
        self.status = match std::fs::write(&path, bytes) {
            Ok(()) => format!("Exported {count} triangles to {}", path.display()),
            Err(error) => format!("Could not save STL: {error}"),
        };
    }

    fn advance_animation(&mut self, ctx: &egui::Context) {
        if let Some(d) = &mut self.doc
            && let Some((i, next)) = d.play
        {
            let now = ctx.input(|i| i.time);
            if now >= next {
                steps::recall(d, &mut self.view, i);
                d.play = (i + 1 < d.steps.len()).then_some((i + 1, now + 1.6));
                self.fit_pending = false;
                self.refresh_review();
            }
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
            return;
        }
        if !self.animate || self.doc.is_none() {
            return;
        }
        let now = ctx.input(|i| i.time);
        if now >= self.anim_next {
            self.anim_next = now + 1.6;
            self.anim_index += 1;
            if self.doc.as_ref().is_some_and(|d| d.is_mesh) {
                let (_, dir) = STANDARD_VIEWS[self.anim_index % STANDARD_VIEWS.len()];
                self.look(Vector3::new(dir[0], dir[1], dir[2]));
            } else {
                let sheets = self.doc.as_ref().map_or(1, |d| d.spaces.len());
                if sheets > 1 {
                    self.set_space(self.anim_index % sheets);
                }
            }
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(200));
    }

    fn model_panel(&mut self, ui: &mut egui::Ui) {
        let Some(d) = &mut self.doc else { return };
        let mut dirty = false;
        let mut select = None;
        if self.section_open {
            ui.heading("Section");
            ui.horizontal(|ui| {
                if ui
                    .button("Pick face plane")
                    .on_hover_text("Click a face, or double-click it, to cut parallel to it")
                    .clicked()
                {
                    self.tool = Tool::FacePlane;
                }
                if d.review.plane.is_some() && ui.button("Axis planes").clicked() {
                    d.review.plane = None;
                    dirty = true;
                }
            });
            let mut caps = !d.review.no_caps;
            if ui.checkbox(&mut caps, "Fill section").changed() {
                d.review.no_caps = !caps;
                dirty = true;
            }
            dirty |= ui.checkbox(&mut d.review.cut, "Cut model").changed();
            ui.horizontal(|ui| {
                for (i, label) in ["X", "Y", "Z"].iter().enumerate() {
                    if ui.selectable_value(&mut d.review.axis, i, *label).changed() {
                        d.review.plane = None;
                        dirty = true;
                    }
                }
                dirty |= ui.checkbox(&mut d.review.flip, "Reverse").changed();
            });
            dirty |= ui
                .add(egui::Slider::new(&mut d.review.offset, -1.0..=1.0).text("Offset"))
                .changed();
            ui.separator();
        }
        if self.components_open {
            ui.heading("Components");
            ui.collapsing("Review steps", |ui| {
                ui.label("Record camera, section, visibility and positions.");
                ui.text_edit_singleline(&mut d.step_name);
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Record").clicked() {
                        let name = if d.step_name.trim().is_empty() {
                            format!("Step {}", d.steps.len() + 1)
                        } else {
                            std::mem::take(&mut d.step_name)
                        };
                        d.steps.push(steps::Step::capture(d, &self.view, name));
                    }
                    if ui
                        .add_enabled(
                            !d.steps.is_empty(),
                            egui::Button::new(if d.play.is_some() { "Stop" } else { "Play" }),
                        )
                        .clicked()
                    {
                        d.play = if d.play.is_some() {
                            None
                        } else {
                            Some((0, 0.))
                        };
                        self.animate = false;
                        self.spinning = false;
                        ui.ctx().request_repaint();
                    }
                    if ui.button("Load").clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .add_filter("RCAD steps", &["rcadsteps"])
                            .pick_file()
                    {
                        self.status = match steps::load(d, &path) {
                            Ok(()) => "Review steps loaded.".into(),
                            Err(e) => e.to_string(),
                        };
                    }
                    if ui
                        .add_enabled(!d.steps.is_empty(), egui::Button::new("Save"))
                        .clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .add_filter("RCAD steps", &["rcadsteps"])
                            .set_file_name(format!("{}.rcadsteps", d.file_name()))
                            .save_file()
                    {
                        self.status = if !path
                            .extension()
                            .is_some_and(|s| s.eq_ignore_ascii_case("rcadsteps"))
                        {
                            "Use .rcadsteps for review files.".into()
                        } else {
                            match serde_json::to_vec(&d.steps)
                                .map_err(std::io::Error::other)
                                .and_then(|data| std::fs::write(path, data))
                            {
                                Ok(()) => "Review steps saved.".into(),
                                Err(e) => e.to_string(),
                            }
                        };
                    }
                });
                let mut remove = None;
                let mut jump = None;
                for (i, s) in d.steps.iter().enumerate() {
                    ui.push_id(i, |ui| {
                        ui.horizontal(|ui| {
                            if ui.button(&s.name).clicked() {
                                jump = Some(i)
                            }
                            if ui.small_button("Remove").clicked() {
                                remove = Some(i)
                            }
                        });
                    });
                }
                if let Some(i) = jump {
                    d.play = None;
                    steps::recall(d, &mut self.view, i);
                    dirty = true;
                    self.fit_pending = false;
                }
                if let Some(i) = remove {
                    d.play = None;
                    d.steps.remove(i);
                }
            });
            if d.centers.len() > 1 {
                if ui
                    .add(egui::Slider::new(&mut d.review.explode, 0.0..=2.0).text("Explode"))
                    .changed()
                {
                    dirty = true;
                    self.fit_pending = true;
                }
            }
            if !d.review.moves.is_empty() && ui.button("Restore positions").clicked() {
                d.review.moves.clear();
                dirty = true;
            }
            if ui.button("Bill of materials").clicked() {
                self.bom = compute_bom(d);
            }
            if !self.bom.is_empty() {
                let density = self.density;
                egui::Grid::new("bom").striped(true).show(ui, |ui| {
                    ui.strong("Qty");
                    ui.strong("Part");
                    ui.strong("Mass each");
                    ui.end_row();
                    for (name, qty, volume) in &self.bom {
                        ui.label(qty.to_string());
                        ui.label(name);
                        ui.label(format!("{} g", num(volume / 1000.0 * density)));
                        ui.end_row();
                    }
                });
                let total: f64 =
                    self.bom.iter().map(|(_, q, v)| *q as f64 * v).sum::<f64>() / 1000.0 * density;
                ui.label(format!("Total mass {} g", num(total)));
                if ui.button("Save CSV…").clicked()
                    && let Some(path) = rfd::FileDialog::new()
                        .add_filter("CSV", &["csv"])
                        .set_file_name("bom.csv")
                        .save_file()
                {
                    let mut csv = String::from("Qty,Part,Volume (mm3),Mass each (g)\n");
                    for (name, qty, volume) in &self.bom {
                        csv += &format!(
                            "{qty},\"{}\",{volume},{}\n",
                            name.replace('"', "\"\""),
                            volume / 1000.0 * density
                        );
                    }
                    self.status = match std::fs::write(&path, csv) {
                        Ok(()) => format!("Saved {}", path.display()),
                        Err(e) => format!("Could not save CSV: {e}"),
                    };
                }
            }
            if ui.button("Show all").clicked() {
                d.hidden.clear();
                d.review.transparent.clear();
                dirty = true;
            }
            let mut ids: Vec<_> = d.centers.keys().copied().collect();
            ids.sort_by_key(|h| h.value());
            egui::ScrollArea::vertical().show(ui, |ui| {
                for h in ids {
                    ui.push_id(h, |ui| {
                        ui.horizontal(|ui| {
                            let mut visible = !d.hidden.contains(&h);
                            if ui.checkbox(&mut visible, "").changed() {
                                if visible {
                                    d.hidden.remove(&h);
                                } else {
                                    d.hidden.insert(h);
                                }
                                dirty = true;
                            }
                            if ui
                                .selectable_label(
                                    self.selection == Some(h),
                                    d.names
                                        .get(&h)
                                        .cloned()
                                        .unwrap_or_else(|| format!("Mesh {:X}", h.value())),
                                )
                                .clicked()
                            {
                                select = Some(h);
                            }
                            if ui
                                .selectable_label(d.review.transparent.contains(&h), "Ghost")
                                .clicked()
                            {
                                if !d.review.transparent.remove(&h) {
                                    d.review.transparent.insert(h);
                                }
                                dirty = true;
                            }
                            if ui.button("Isolate").clicked() {
                                d.hidden =
                                    d.centers.keys().copied().filter(|id| *id != h).collect();
                                dirty = true;
                            }
                        });
                    });
                }
            });
        }
        if dirty {
            self.refresh_review();
        }
        if let Some(h) = select {
            self.set_selection(Some(h));
        }
    }

    fn menu_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let has_doc = self.doc.is_some();
        ui.spacing_mut().interact_size.y = 27.;
        egui::MenuBar::new().ui(ui, |ui| {
            ui.label(
                egui::RichText::new("RCAD")
                    .strong()
                    .size(17.)
                    .color(Color32::from_rgb(92, 196, 245)),
            );
            ui.separator();
            ui.menu_button("File", |ui| {
                if ui.button("Open…    Ctrl+O").clicked() {
                    ui.close();
                    self.open_dialog(&ctx);
                }
                ui.menu_button("Open recent", |ui| {
                    if self.recent.is_empty() {
                        ui.weak("No recent files");
                    }
                    for path in self.recent.clone() {
                        let label = path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        if ui
                            .button(label)
                            .on_hover_text(path.display().to_string())
                            .clicked()
                        {
                            ui.close();
                            self.open(path, &ctx);
                        }
                    }
                });
                ui.separator();
                if ui
                    .add_enabled(has_doc, egui::Button::new("Save image…    Ctrl+E"))
                    .clicked()
                {
                    ui.close();
                    self.export_image(false);
                }
                if ui
                    .add_enabled(has_doc, egui::Button::new("Print…    Ctrl+P"))
                    .clicked()
                {
                    ui.close();
                    self.export_image(true);
                }
                if ui
                    .add_enabled(has_doc, egui::Button::new("Page setup…    Ctrl+F2"))
                    .clicked()
                {
                    ui.close();
                    self.export_image(true);
                }
                if ui
                    .add_enabled(has_doc, egui::Button::new("Save package (zip)…"))
                    .clicked()
                {
                    ui.close();
                    self.package_open = true;
                }
                if ui
                    .add_enabled(has_doc, egui::Button::new("Export web page (HTML)…"))
                    .clicked()
                {
                    ui.close();
                    self.export_html();
                }
                if ui
                    .add_enabled(has_doc, egui::Button::new("Send by e-mail…"))
                    .clicked()
                {
                    ui.close();
                    self.send_by_mail();
                }
                if ui
                    .add_enabled(
                        self.doc.as_ref().is_some_and(|d| d.mesh_scene),
                        egui::Button::new("Export STL…"),
                    )
                    .clicked()
                {
                    ui.close();
                    self.export_stl();
                }
                if ui
                    .button("Create or edit in RCAD Modeler")
                    .on_hover_text("Opens the modeler. Models it saves reload here automatically.")
                    .clicked()
                {
                    ui.close();
                    self.open_modeler();
                }
                #[cfg(windows)]
                if ui
                    .button("Set as default CAD viewer…")
                    .on_hover_text(
                        "Adds RCAD Viewer to Open with and Default apps for the formats it reads",
                    )
                    .clicked()
                {
                    ui.close();
                    self.status = match register::register_current() {
                        Ok(_) => {
                            "Registered. Choose RCAD Viewer for each file type in Default apps."
                                .into()
                        }
                        Err(e) => format!("Could not register file types: {e}"),
                    };
                    register::open_default_apps();
                }
                ui.separator();
                if ui.button("Exit").clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            ui.menu_button("View", |ui| {
                if ui.button("Zoom to fit    F").clicked() {
                    ui.close();
                    self.fit();
                }
                ui.separator();
                for (label, dir) in STANDARD_VIEWS {
                    if ui.button(*label).clicked() {
                        ui.close();
                        self.look(Vector3::new(dir[0], dir[1], dir[2]));
                    }
                }
                ui.separator();
                ui.menu_button("Display style", |ui| {
                    if let Some(current) = self
                        .doc
                        .as_ref()
                        .filter(|d| d.mesh_scene)
                        .map(|d| d.mesh_style)
                    {
                        for style in MeshStyle::ALL {
                            if ui.radio(current == style, style.label()).clicked() {
                                ui.close();
                                self.set_mesh_style(style);
                            }
                        }
                        return;
                    }
                    let current = self.doc.as_ref().and_then(|d| d.style);
                    if ui.radio(current.is_none(), "As saved in file").clicked() {
                        ui.close();
                        self.set_style(None);
                    }
                    for style in STYLES {
                        if ui
                            .radio(current == Some(*style), style_label(*style))
                            .clicked()
                        {
                            ui.close();
                            self.set_style(Some(*style));
                        }
                    }
                });
                ui.menu_button("Background", |ui| {
                    for bg in Background::ALL {
                        if ui.radio(self.background == bg, bg.label()).clicked() {
                            ui.close();
                            self.background = bg;
                        }
                    }
                });
                ui.separator();
                ui.checkbox(&mut self.show_layers, "Layers panel");
                ui.checkbox(&mut self.show_properties, "Properties panel");
            });
            ui.menu_button("Tools", |ui| {
                for (tool, label) in TOOLS {
                    if ui.radio(self.tool == *tool, *label).clicked() {
                        ui.close();
                        self.tool = *tool;
                    }
                }
                ui.separator();
                if ui.button("Clear measurement").clicked() {
                    ui.close();
                    self.measure.clear();
                }
            });
            ui.menu_button("Help", |ui| {
                if ui.button("Controls and about").clicked() {
                    ui.close();
                    self.about_open = true;
                }
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.menu_button("\u{e154}  Options", |ui| {
                    ui.strong("Background");
                    for bg in Background::ALL {
                        ui.radio_value(&mut self.background, bg, bg.label());
                    }
                });
                if ui
                    .add_enabled(has_doc, egui::Button::new("\u{e141}  Print"))
                    .clicked()
                {
                    self.export_image(true);
                }
                if ui
                    .add_enabled(has_doc, egui::Button::new("\u{e14d}  Save image"))
                    .clicked()
                {
                    self.export_image(false);
                }
                if ui.button("\u{e247}  Open…").clicked() {
                    self.open_dialog(&ctx);
                }
            });
        });
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().interact_size.y = 29.;
            ui.spacing_mut().item_spacing.x = 4.;
            for (tool, symbol, name) in [
                (Tool::Select, "\u{e1c3}", "Select (S)"),
                (Tool::Pan, "\u{e121}", "Pan (P)"),
                (Tool::Orbit, "\u{e2ea}", "Rotate (R)"),
                (Tool::Zoom, "\u{e1b6}", "Zoom in/out • drag vertically"),
                (Tool::ZoomWindow, "\u{e537}", "Zoom to area"),
            ] {
                let response =
                    ui.selectable_label(self.tool == tool, egui::RichText::new(symbol).size(20.));
                response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, name));
                if response.on_hover_text(name).clicked() {
                    self.tool = tool;
                }
            }
            if ui
                .button(egui::RichText::new("\u{e112}").size(20.))
                .on_hover_text("Zoom to fit (F)")
                .clicked()
            {
                self.fit();
            }
            ui.separator();
            ui.menu_button("\u{e061}  Orientation", |ui| {
                for (label, dir) in STANDARD_VIEWS {
                    if ui.button(*label).clicked() {
                        self.look(Vector3::new(dir[0], dir[1], dir[2]));
                        ui.close();
                    }
                }
                ui.separator();
                ui.weak("Named views");
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.view_name)
                            .desired_width(110.0)
                            .hint_text("Name"),
                    );
                    if ui
                        .button("Save")
                        .on_hover_text("Remember the current view")
                        .clicked()
                        && !self.view_name.trim().is_empty()
                    {
                        let name = std::mem::take(&mut self.view_name);
                        self.named_views.push((name, self.view.clone()));
                    }
                });
                let mut go = None;
                for (i, (name, _)) in self.named_views.iter().enumerate() {
                    if ui.button(name).clicked() {
                        go = Some(i);
                        ui.close();
                    }
                }
                if let Some(i) = go {
                    self.view = self.named_views[i].1.clone();
                }
            });
            if let Some(current) = self
                .doc
                .as_ref()
                .filter(|d| d.mesh_scene)
                .map(|d| d.mesh_style)
            {
                let mut chosen = current;
                egui::ComboBox::from_id_salt("mesh_style")
                    .selected_text(current.label())
                    .show_ui(ui, |ui| {
                        for style in MeshStyle::ALL {
                            ui.selectable_value(&mut chosen, style, style.label());
                        }
                    });
                if chosen != current {
                    self.set_mesh_style(chosen);
                }
                return;
            }
            let current = self.doc.as_ref().and_then(|d| d.style);
            let mut chosen = current;
            egui::ComboBox::from_id_salt("style")
                .selected_text(current.map(style_label).unwrap_or("Style: as saved"))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut chosen, None, "As saved in file");
                    for style in STYLES {
                        ui.selectable_value(&mut chosen, Some(*style), style_label(*style));
                    }
                });
            if chosen != current {
                self.set_style(chosen);
            }
        });
    }

    fn layers_panel(&mut self, ui: &mut egui::Ui) {
        let Some(doc) = &mut self.doc else {
            ui.weak("No file open");
            return;
        };
        ui.horizontal(|ui| {
            ui.heading("Layers");
            ui.weak(format!("({})", doc.layers.len()));
        });
        let mut changed = false;
        ui.horizontal(|ui| {
            if ui.small_button("All on").clicked() {
                doc.layers.iter_mut().for_each(|l| l.visible = true);
                changed = true;
            }
            if ui.small_button("All off").clicked() {
                doc.layers.iter_mut().for_each(|l| l.visible = false);
                changed = true;
            }
            if ui.small_button("Invert").clicked() {
                doc.layers.iter_mut().for_each(|l| l.visible = !l.visible);
                changed = true;
            }
        });
        ui.add(
            egui::TextEdit::singleline(&mut self.layer_filter)
                .hint_text("Filter layers")
                .desired_width(f32::INFINITY),
        );
        ui.separator();
        let filter = self.layer_filter.to_lowercase();
        let shown: Vec<usize> = doc
            .layers
            .iter()
            .enumerate()
            .filter(|(_, row)| filter.is_empty() || row.name.to_lowercase().contains(&filter))
            .map(|(index, _)| index)
            .collect();
        // Only the visible rows are laid out, so drawings with thousands of layers stay smooth.
        let row_height = ui.spacing().interact_size.y;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show_rows(ui, row_height, shown.len(), |ui, range| {
                for &index in &shown[range] {
                    let row = &mut doc.layers[index];
                    ui.horizontal(|ui| {
                        if ui.checkbox(&mut row.visible, "").changed() {
                            changed = true;
                        }
                        let (rect, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
                        ui.painter().rect_filled(
                            rect,
                            2.0,
                            Color32::from_rgb(row.rgb[0], row.rgb[1], row.rgb[2]),
                        );
                        if row.used {
                            ui.label(&row.name);
                        } else {
                            ui.weak(&row.name)
                                .on_hover_text("Nothing drawn on this layer here");
                        }
                    });
                }
            });
        if changed {
            doc.refilter();
            self.scene_dirty = true;
        }
    }

    fn properties_panel(&mut self, ui: &mut egui::Ui) {
        let Some(doc) = &self.doc else {
            return;
        };
        let (mut zoom_to, mut hide, mut show_all) = (false, false, false);
        let (mut unit, mut density) = (self.unit, self.density);
        let (mut mode, mut pin, mut clear_pins) = (self.measure_mode, false, false);
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.heading("Units and material");
                ui.horizontal(|ui| {
                    for u in Unit::ALL {
                        ui.selectable_value(&mut unit, u, u.label());
                    }
                });
                egui::ComboBox::from_id_salt("material")
                    .selected_text(
                        MATERIALS
                            .iter()
                            .find(|(_, d)| (*d - density).abs() < 1e-9)
                            .map_or("Custom".to_string(), |(n, _)| n.to_string()),
                    )
                    .show_ui(ui, |ui| {
                        for (name, d) in MATERIALS {
                            ui.selectable_value(&mut density, *d, format!("{name}  ({d} g/cm³)"));
                        }
                    });
                ui.add(egui::DragValue::new(&mut density).speed(0.05).range(0.001..=30.0).suffix(" g/cm³"));
                ui.weak("Model coordinates are read as millimetres.");
                ui.add_space(8.0);
                ui.heading("File");
                grid(ui, "file", |ui| {
                    row(ui, "Name", &doc.file_name());
                    row(ui, "Format", &doc.format_label());
                    row(ui, "Entities", &doc.cad.entity_count().to_string());
                    row(ui, "Layers", &doc.layers.len().to_string());
                    if !doc.is_mesh {
                        row(ui, "Sheets", &(doc.spaces.len() - 1).to_string());
                    }
                    if let Some((min, max)) = doc.bounds {
                        row(ui, "Width (X)", &num(max.x - min.x));
                        row(ui, "Height (Y)", &num(max.y - min.y));
                        if (max.z - min.z).abs() > 1e-9 {
                            row(ui, "Depth (Z)", &num(max.z - min.z));
                        }
                    }
                    if let Some(extent) = &self.model_extent {
                        extent.mass_rows(ui, unit, density);
                    }
                });
                for note in &doc.notes {
                    ui.colored_label(Color32::from_rgb(230, 170, 60), note);
                }

                ui.add_space(8.0);
                ui.heading("Selection");
                match self
                    .selection
                    .and_then(|h| doc.cad.get_entity(h).map(|e| (h, e)))
                {
                    None => {
                        ui.weak("Click an object with the Select tool.");
                    }
                    Some((handle, entity)) => {
                        let common = entity.common();
                        grid(ui, "sel", |ui| {
                            row(ui, "Type", kind_name(entity));
                            row(ui, "Layer", &common.layer);
                            row(ui, "Color", &format!("{:?}", common.color));
                            let linetype = if common.linetype.is_empty() {
                                "ByLayer"
                            } else {
                                &common.linetype
                            };
                            row(ui, "Linetype", linetype);
                            row(ui, "Lineweight", &format!("{:?}", common.line_weight));
                            row(ui, "Handle", &format!("{:X}", handle.value()));
                            entity_rows(ui, entity);
                            if let Some(extent) = &self.selection_extent {
                                if extent.length > 0.0
                                    && !matches!(
                                        entity,
                                        EntityType::Circle(_)
                                            | EntityType::Arc(_)
                                            | EntityType::Line(_)
                                    )
                                {
                                    row(ui, "Drawn length", &num(extent.length));
                                }
                                if let Some((min, max)) = extent.bounds {
                                    row(ui, "Size X", &num(max.x - min.x));
                                    row(ui, "Size Y", &num(max.y - min.y));
                                    if (max.z - min.z).abs() > 1e-9 {
                                        row(ui, "Size Z", &num(max.z - min.z));
                                    }
                                }
                                extent.mass_rows(ui, unit, density);
                            }
                        });
                        ui.horizontal(|ui| {
                            zoom_to = ui.button("Zoom to").clicked();
                            hide = ui
                                .button("Hide")
                                .on_hover_text("Hide this object")
                                .clicked();
                        });
                    }
                }
                if !doc.hidden.is_empty() {
                    show_all = ui
                        .button(format!("Show {} hidden", doc.hidden.len()))
                        .on_hover_text("Show every hidden object again")
                        .clicked();
                }

                ui.add_space(8.0);
                ui.heading("Measure");
                for (kind, name) in MeasureMode::ALL {
                    if doc.mesh_scene || kind != MeasureMode::Faces {
                        ui.radio_value(&mut mode, kind, name);
                    }
                }
                match measurement(mode, &self.measure, &self.measure_normals, unit) {
                    Some((rows, _)) => {
                        grid(ui, "m2", |ui| {
                            for (k, v) in &rows {
                                row(ui, k, v);
                            }
                            for (i, p) in self.measure.iter().enumerate() {
                                row(ui, &format!("Point {}", i + 1), &point(*p));
                            }
                        });
                        pin = ui.button("Pin callout").on_hover_text("Keep this measurement on screen").clicked();
                    }
                    None => {
                        let have = self.measure.len();
                        ui.weak(format!(
                            "Pick the Measure tool, then click {} {} ({have} so far). Points snap to corners.",
                            mode.needed() - have,
                            if mode == MeasureMode::Faces { "faces" } else { "points" }
                        ));
                    }
                }
                if !self.pinned.is_empty() {
                    clear_pins = ui.button(format!("Clear {} pinned", self.pinned.len())).clicked();
                }
            });
        self.unit = unit;
        self.density = density;
        if mode != self.measure_mode {
            self.measure_mode = mode;
            self.measure.clear();
            self.measure_normals.clear();
        }
        if pin
            && let Some((_, text)) = measurement(
                self.measure_mode,
                &self.measure,
                &self.measure_normals,
                self.unit,
            )
        {
            self.pinned.push((self.measure.clone(), text));
        }
        if clear_pins {
            self.pinned.clear();
        }
        if zoom_to {
            self.zoom_selection();
        }
        if hide {
            self.hide_selection();
        }
        if show_all {
            self.show_all_hidden();
        }
    }

    fn sheet_tabs(&mut self, ui: &mut egui::Ui) {
        let Some(doc) = &self.doc else {
            return;
        };
        let spaces = doc.spaces.clone();
        let current = doc.space;
        let mut chosen = current;
        egui::ScrollArea::horizontal().show(ui, |ui| {
            ui.horizontal(|ui| {
                for (index, name) in spaces.iter().enumerate() {
                    if ui.selectable_label(index == current, name).clicked() {
                        chosen = index;
                    }
                }
            });
        });
        if chosen != current {
            self.set_space(chosen);
        }
    }

    fn canvas_ui(&mut self, ui: &mut egui::Ui) {
        let (rect, response) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
        let ppp = ui.ctx().pixels_per_point();
        let size = (
            (rect.width() * ppp).round().max(1.0) as u32,
            (rect.height() * ppp).round().max(1.0) as u32,
        );
        let (Some(rs), Some(canvas)) = (self.rs.clone(), self.canvas.as_mut()) else {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "No GPU renderer is available on this machine.",
                egui::FontId::proportional(16.0),
                Color32::LIGHT_RED,
            );
            return;
        };
        canvas.resize(&rs, size.0, size.1);
        if canvas.set_background(&rs.device, &rs.queue, self.background.rgba()) {
            canvas.set_selection(self.selection);
            self.scene_dirty = true;
        }

        if self.doc.is_none() {
            ui.painter()
                .rect_filled(rect, 0.0, ui.visuals().extreme_bg_color);
            let text = if self.loading.is_some() {
                self.status.clone()
            } else {
                "Drop a SOLIDWORKS, eDrawings, CAD or mesh file here\nor press Ctrl+O".to_string()
            };
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                text,
                egui::FontId::proportional(18.0),
                ui.visuals().weak_text_color(),
            );
            return;
        }

        if self.fit_pending {
            self.fit_pending = false;
            self.fit();
        }
        if response.dragged() || response.clicked() {
            if let Some(d) = &mut self.doc {
                d.play = None;
            }
            self.spinning = false;
            self.animate = false;
        }
        if self.spinning {
            let dt = ui.input(|i| i.stable_dt.min(0.06)) as f64;
            self.view.orbit(dt * 0.6, 0.);
            ui.ctx().request_repaint();
        }
        self.interact(ui, rect, &response, size, ppp);

        let (Some(doc), Some(canvas)) = (&self.doc, self.canvas.as_mut()) else {
            return;
        };
        // Text glyphs are rasterised for one zoom level; refresh them once zooming settles.
        if !self.scene_dirty && !doc.scene().glyphs.is_empty() {
            let (height, at_size) = self.text_scale;
            let ratio = self.view.height / height.max(1e-12);
            if !(0.7..=1.4).contains(&ratio) || at_size != size {
                if ui.input(|i| i.time) - self.last_zoom > 0.2 {
                    self.scene_dirty = true;
                } else {
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_millis(120));
                }
            }
        }
        if self.scene_dirty {
            self.scene_dirty = false;
            self.text_scale = (self.view.height, size);
            canvas.prepare(&rs.device, &rs.queue, doc.scene(), &self.view, size);
        }
        canvas.draw(&rs.device, &rs.queue, &self.view);
        if let Some(error) = take_gpu_error() {
            let first = error
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .last()
                .unwrap_or("")
                .to_string();
            self.status = format!("Graphics error: {first}");
            self.gpu_error = Some(first);
        }
        if let Some(id) = canvas.texture_id() {
            ui.painter().image(
                id,
                rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
        }
        self.overlay(ui, rect, size, ppp);
        if let Some(error) = &self.gpu_error {
            let text = format!("The graphics card could not display this drawing.\n{error}");
            let galley = ui.painter().layout(
                text,
                egui::FontId::proportional(15.0),
                self.background.overlay(),
                rect.width() - 80.0,
            );
            let pos = rect.center() - galley.size() * 0.5;
            ui.painter().rect_filled(
                Rect::from_min_size(pos, galley.size()).expand(10.0),
                6.0,
                Color32::from_black_alpha(200),
            );
            ui.painter().galley(pos, galley, self.background.overlay());
        }
        if !doc.sheets.is_empty() || doc.notes.iter().any(|n| n.starts_with("Incomplete:")) {
            let message = if !doc.sheets.is_empty() {
                "Embedded preview · not to scale"
            } else {
                "Incomplete geometry · see Properties"
            };
            ui.painter().text(
                rect.left_top() + Vec2::new(12., 58.),
                egui::Align2::LEFT_TOP,
                message,
                egui::FontId::proportional(15.),
                Color32::from_rgb(210, 105, 25),
            );
        }
        if doc.bounds.is_none() {
            let what = if doc.space == 0 {
                "Nothing to display in this file"
            } else {
                "This sheet is empty"
            };
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                what,
                egui::FontId::proportional(16.0),
                self.background.overlay().gamma_multiply(0.8),
            );
        }
        if self.loading.is_some() {
            ui.painter().text(
                rect.center_top() + Vec2::new(0.0, 14.0),
                egui::Align2::CENTER_TOP,
                &self.status,
                egui::FontId::proportional(15.0),
                self.background.overlay(),
            );
        }
    }

    fn interact(
        &mut self,
        ui: &egui::Ui,
        rect: Rect,
        response: &egui::Response,
        size: (u32, u32),
        ppp: f32,
    ) {
        let to_px = |pos: Pos2| -> (f64, f64) {
            (
                ((pos.x - rect.min.x) * ppp) as f64,
                ((pos.y - rect.min.y) * ppp) as f64,
            )
        };
        let hover = response.hover_pos();
        self.cursor_world = hover.map(|pos| unproject(&self.view, to_px(pos), size));
        // Live snap marker; skipped on very large scenes where a per-frame search would lag.
        self.snap_preview = match (self.tool, hover, &self.doc) {
            (Tool::Measure, Some(pos), Some(doc)) if doc.vertices <= 600_000 => {
                snap(doc.scene(), &self.view, size, to_px(pos), 12.0 * ppp as f64)
            }
            _ => None,
        };

        // Wheel zoom, keeping the point under the cursor fixed.
        if let Some(pos) = hover {
            let (scroll, pinch) = ui.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta()));
            let factor = ((scroll as f64) * 0.0025).exp() / pinch as f64;
            if (factor - 1.0).abs() > 1e-6 {
                self.last_zoom = ui.input(|i| i.time);
                let px = to_px(pos);
                let before = unproject(&self.view, px, size);
                self.view.height = (self.view.height * factor).clamp(1e-9, 1e12);
                let after = unproject(&self.view, px, size);
                self.view.target = self.view.target + (before - after);
            }
        }

        let delta = response.drag_delta() * ppp;
        let primary = response.dragged_by(PointerButton::Primary);
        if primary && self.tool == Tool::Move {
            if response.drag_started_by(PointerButton::Primary) {
                let hit = ui.input(|i| i.pointer.press_origin()).and_then(|pos| {
                    let (x, y) = to_px(pos);
                    self.doc
                        .as_ref()?
                        .scene()
                        .pick_screen(&self.view, size, x, y, 5. * ppp as f64)
                        .map(|s| s.selection_handle())
                });
                self.set_selection(hit);
            }
            if let (Some(h), Some(doc)) = (self.selection, self.doc.as_mut())
                && doc.centers.contains_key(&h)
                && delta != Vec2::ZERO
            {
                let (right, up, _) = self.view.basis();
                let offset = doc.review.moves.entry(h).or_insert(Vector3::ZERO);
                *offset = *offset
                    + (right * delta.x as f64 - up * delta.y as f64)
                        * (self.view.height / size.1 as f64);
                doc.refilter();
                self.measure.clear();
                self.set_selection(Some(h));
            }
        }
        if response.secondary_clicked()
            && let (Some(pos), Some(d)) = (response.interact_pointer_pos(), &self.doc)
        {
            let (x, y) = to_px(pos);
            self.set_selection(
                d.scene()
                    .pick_screen(&self.view, size, x, y, 5. * ppp as f64)
                    .map(|s| s.selection_handle()),
            );
        }
        response.context_menu(|ui| {
            if let Some(h) = self.selection {
                if ui.button("Zoom to selection").clicked() {
                    self.zoom_selection();
                    ui.close();
                }
                if ui.button("Properties").clicked() {
                    self.show_properties = true;
                    ui.close();
                }
                if ui.button("Hide").clicked() {
                    self.hide_selection();
                    ui.close();
                }
                if let Some(d) = &mut self.doc
                    && d.centers.contains_key(&h)
                {
                    let ghost = d.review.transparent.contains(&h);
                    if ui
                        .button(if ghost {
                            "Make solid"
                        } else {
                            "Make transparent"
                        })
                        .clicked()
                    {
                        if ghost {
                            d.review.transparent.remove(&h);
                        } else {
                            d.review.transparent.insert(h);
                        }
                        d.refilter();
                        self.scene_dirty = true;
                        ui.close();
                    }
                    if ui.button("Hide others").clicked() {
                        d.hidden = d.centers.keys().filter(|id| **id != h).copied().collect();
                        d.refilter();
                        self.scene_dirty = true;
                        ui.close();
                    }
                }
                ui.separator();
            }
            if ui.button("Show all").clicked() {
                self.show_all_hidden();
                ui.close();
            }
            if ui.button("Zoom to fit    F").clicked() {
                self.fit();
                ui.close();
            }
            if ui.button("Reset    H").clicked() {
                self.reset();
                ui.close();
            }
            ui.separator();
            for (tool, name) in TOOLS {
                if ui.selectable_value(&mut self.tool, *tool, *name).clicked() {
                    ui.close();
                }
            }
        });
        if self.tool == Tool::Ink && self.doc.is_some() {
            let kind = self.mark_kind;
            let space = self.doc.as_ref().unwrap().space;
            let unit = self.unit;
            if kind == MarkKind::Text && response.clicked_by(PointerButton::Primary) {
                if let Some(pos) = response.interact_pointer_pos() {
                    self.pending_text =
                        Some((unproject(&self.view, to_px(pos), size), String::new()));
                }
            }
            if primary
                && let Some(pos) = response.interact_pointer_pos()
                && kind != MarkKind::Text
            {
                let here = unproject(&self.view, to_px(pos), size);
                if response.drag_started_by(PointerButton::Primary)
                    && (kind != MarkKind::Stamp || self.stamp_choice.is_some())
                {
                    self.marks.redo.clear();
                    let start = ui.input(|i| i.pointer.press_origin()).unwrap_or(pos);
                    let a = unproject(&self.view, to_px(start), size);
                    self.drag_start = Some(a);
                    self.marks.lines.push(Mark {
                        space,
                        pts: vec![a],
                        text: None,
                        stamp: if kind == MarkKind::Stamp {
                            self.stamp_choice.clone()
                        } else {
                            None
                        },
                        size: 0.0,
                    });
                }
                if let (Some(a), Some(mark)) = (self.drag_start, self.marks.lines.last_mut()) {
                    match kind {
                        MarkKind::Free => {
                            if delta != Vec2::ZERO {
                                mark.pts.push(here);
                            }
                        }
                        MarkKind::Stamp => mark.size = (here - a).length() * 2.0,
                        _ => {
                            mark.pts = markup::shape(kind, a, here, &self.view);
                            if kind == MarkKind::Dimension {
                                mark.text = Some(unit.len((here - a).length()));
                            }
                        }
                    }
                }
            }
            if response.drag_stopped_by(PointerButton::Primary) && self.drag_start.take().is_some()
            {
                let default_size = self.view.height * 0.12;
                if let Some(mark) = self.marks.lines.last_mut() {
                    if mark.stamp.is_some() && mark.size < self.view.height * 0.01 {
                        mark.size = default_size;
                    }
                    if mark.stamp.is_none() && mark.pts.len() < 2 {
                        self.marks.lines.pop();
                    }
                }
            }
        }
        let middle = response.dragged_by(PointerButton::Middle);
        let ctrl = ui.input(|i| i.modifiers.ctrl);
        let rotate = middle && !ctrl && self.doc.as_ref().is_some_and(|d| d.is_mesh);
        let pan = (middle && !rotate) || (primary && matches!(self.tool, Tool::Pan | Tool::Select));
        let orbit = rotate
            || response.dragged_by(PointerButton::Secondary)
            || (primary && self.tool == Tool::Orbit);
        if primary && self.tool == Tool::Zoom || middle && ui.input(|i| i.modifiers.shift) {
            self.view.height =
                (self.view.height * (delta.y as f64 * 0.008).exp()).clamp(1e-9, 1e12);
        } else if pan && delta != Vec2::ZERO {
            let (right, up, _) = self.view.basis();
            let scale = self.view.height / size.1.max(1) as f64;
            self.view.target =
                self.view.target - right * (delta.x as f64 * scale) + up * (delta.y as f64 * scale);
        } else if orbit && delta != Vec2::ZERO {
            self.view
                .orbit(-(delta.x as f64) * 0.008, -(delta.y as f64) * 0.008);
        }

        // Zoom window: drag a rectangle, release to frame it.
        if self.tool == Tool::ZoomWindow {
            if response.drag_started_by(PointerButton::Primary) {
                self.zoom_box = response.interact_pointer_pos();
            }
            if response.drag_stopped_by(PointerButton::Primary) {
                if let (Some(start), Some(end)) =
                    (self.zoom_box.take(), response.interact_pointer_pos())
                {
                    let window = Rect::from_two_pos(start, end);
                    if window.width() > 4.0 && window.height() > 4.0 {
                        let center = unproject(&self.view, to_px(window.center()), size);
                        let by_height = window.height() / rect.height();
                        let by_width = window.width() / rect.width();
                        self.view.target = center;
                        self.view.height *= by_height.max(by_width) as f64;
                    }
                }
            }
        } else {
            self.zoom_box = None;
        }

        let mut picked_face = false;
        if ((self.tool == Tool::FacePlane && response.clicked_by(PointerButton::Primary))
            || (self.section_open && response.double_clicked_by(PointerButton::Primary)))
            && let (Some(pos), Some(doc)) = (response.interact_pointer_pos(), self.doc.as_mut())
            && let Some((p, n)) = face_hit(doc.scene(), &self.view, size, to_px(pos))
        {
            doc.review.plane = Some((p, n));
            doc.review.cut = true;
            doc.review.offset = 0.;
            doc.review.flip = false;
            doc.refilter();
            self.scene_dirty = true;
            self.tool = Tool::Select;
            picked_face = true;
        }
        if response.double_clicked_by(PointerButton::Primary)
            || response.double_clicked_by(PointerButton::Middle)
        {
            if !picked_face {
                self.fit();
            }
        } else if response.clicked_by(PointerButton::Primary) {
            if let (Some(pos), Some(doc)) = (response.interact_pointer_pos(), &self.doc) {
                let px = to_px(pos);
                match self.tool {
                    Tool::Measure => {
                        if !doc.sheets.is_empty() {
                            self.status = "Cannot measure an unscaled preview.".into();
                            return;
                        }
                        let faces = self.measure_mode == MeasureMode::Faces;
                        let surface = face_hit(doc.scene(), &self.view, size, px);
                        let hit = if faces {
                            None
                        } else {
                            snap(doc.scene(), &self.view, size, px, 12.0 * ppp as f64)
                        };
                        let point = if faces {
                            let Some((p, _)) = surface else {
                                self.status = "Click a model face.".into();
                                return;
                            };
                            p
                        } else if doc.mesh_scene {
                            let Some(p) = hit.or(surface.map(|s| s.0)) else {
                                self.status = "Pick a model surface or vertex.".into();
                                return;
                            };
                            p
                        } else {
                            hit.unwrap_or_else(|| unproject(&self.view, px, size))
                        };
                        if self.measure.len() >= self.measure_mode.needed() {
                            self.measure.clear();
                            self.measure_normals.clear();
                        }
                        self.measure.push(point);
                        if let (true, Some((_, n))) = (faces, surface) {
                            self.measure_normals.push(n);
                        }
                    }
                    Tool::Select => {
                        let picked = doc
                            .scene()
                            .pick_screen(&self.view, size, px.0, px.1, 5.0 * ppp as f64)
                            .map(|source| source.selection_handle());
                        self.set_selection(picked);
                    }
                    _ => {}
                }
            }
        }

        ui.ctx().set_cursor_icon(match self.tool {
            _ if !response.hovered() => egui::CursorIcon::Default,
            Tool::Pan => egui::CursorIcon::Grab,
            Tool::Orbit | Tool::Move => egui::CursorIcon::AllScroll,
            Tool::FacePlane | Tool::ZoomWindow | Tool::Measure | Tool::Ink | Tool::Zoom => {
                egui::CursorIcon::Crosshair
            }
            Tool::Select => egui::CursorIcon::Default,
        });
    }

    fn overlay(&self, ui: &egui::Ui, rect: Rect, size: (u32, u32), ppp: f32) {
        let painter = ui.painter_at(rect);
        let color = self.background.overlay();
        let to_screen = |p: Vector3| -> Pos2 {
            let s = self.view.project(p, size.0, size.1);
            Pos2::new(rect.min.x + s.x as f32 / ppp, rect.min.y + s.y as f32 / ppp)
        };
        if let Some(d) = &self.doc {
            for mark in self.marks.lines.iter().filter(|m| m.space == d.space) {
                if let Some(path) = &mark.stamp {
                    if let Some((texture, image)) = self.stamps.get(path) {
                        let width = (mark.size / self.view.height) as f32 * rect.height();
                        let height = width * image.height() as f32 / image.width().max(1) as f32;
                        painter.image(
                            texture.id(),
                            Rect::from_center_size(
                                to_screen(mark.pts[0]),
                                Vec2::new(width, height),
                            ),
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    }
                    continue;
                }
                if mark.pts.len() > 1 {
                    painter.add(egui::Shape::line(
                        mark.pts.iter().copied().map(to_screen).collect(),
                        Stroke::new(2.5, Color32::from_rgb(246, 74, 62)),
                    ));
                }
                if let Some(text) = &mark.text {
                    let anchor = if mark.pts.len() > 1 {
                        to_screen(mark.pts[0])
                            + (to_screen(mark.pts[1]) - to_screen(mark.pts[0])) * 0.5
                    } else {
                        to_screen(mark.pts[0])
                    };
                    let galley = painter.layout(
                        text.clone(),
                        egui::FontId::proportional(16.0),
                        Color32::from_rgb(255, 120, 105),
                        400.0,
                    );
                    let pos = anchor + Vec2::new(4.0, -galley.size().y - 2.0);
                    painter.rect_filled(
                        Rect::from_min_size(pos, galley.size()).expand(3.0),
                        3.0,
                        Color32::from_black_alpha(170),
                    );
                    painter.galley(pos, galley, Color32::from_rgb(255, 120, 105));
                }
            }
            if d.is_mesh {
                let origin = rect.left_bottom() + Vec2::new(60., -60.);
                let (right, up, _) = self.view.basis();
                for (label, v, c) in [
                    ("X", Vector3::UNIT_X, Color32::from_rgb(240, 83, 73)),
                    ("Y", Vector3::UNIT_Y, Color32::from_rgb(69, 190, 112)),
                    ("Z", Vector3::UNIT_Z, Color32::from_rgb(70, 150, 255)),
                ] {
                    let dir = Vec2::new(right.dot(&v) as f32, -up.dot(&v) as f32);
                    if dir.length() > 0.1 {
                        painter.arrow(origin, dir * 36., Stroke::new(2., c));
                        painter.text(
                            origin + dir * 46.,
                            egui::Align2::CENTER_CENTER,
                            label,
                            egui::FontId::proportional(14.),
                            c,
                        );
                    } else {
                        painter.circle_filled(origin, 3., c);
                    }
                }
            }
        }
        if let (Some(start), Some(end)) = (self.zoom_box, ui.input(|i| i.pointer.latest_pos())) {
            painter.rect_stroke(
                Rect::from_two_pos(start, end),
                0.0,
                Stroke::new(1.0, color),
                egui::StrokeKind::Inside,
            );
        }
        for p in &self.measure {
            let s = to_screen(*p);
            painter.circle_stroke(s, 4.0, Stroke::new(1.5, color));
        }
        if let Some(p) = self.snap_preview {
            let s = to_screen(p);
            painter.rect_stroke(
                Rect::from_center_size(s, Vec2::splat(11.0)),
                0.0,
                Stroke::new(1.5, color),
                egui::StrokeKind::Middle,
            );
        }
        // Rubber band from the first point to the cursor (or the snap marker).
        if self.tool == Tool::Measure
            && !self.measure.is_empty()
            && self.measure.len() < self.measure_mode.needed()
            && let Some(a) = self.measure.last()
        {
            let end = self
                .snap_preview
                .map(to_screen)
                .or(ui.input(|i| i.pointer.hover_pos()));
            if let Some(end) = end.filter(|p| rect.contains(*p)) {
                painter.line_segment(
                    [to_screen(*a), end],
                    Stroke::new(1.0, color.gamma_multiply(0.7)),
                );
            }
        }
        let callout = |pts: &[Vector3], text: &str| {
            let screen: Vec<Pos2> = pts.iter().map(|p| to_screen(*p)).collect();
            painter.add(egui::Shape::line(screen.clone(), Stroke::new(1.5, color)));
            let centre = (screen.iter().fold(Vec2::ZERO, |a, p| a + p.to_vec2())
                / screen.len() as f32)
                .to_pos2();
            let galley =
                painter.layout_no_wrap(text.to_string(), egui::FontId::proportional(14.0), color);
            let pos = centre + Vec2::new(8.0, -galley.size().y - 4.0);
            painter.rect_filled(
                Rect::from_min_size(pos, galley.size()).expand(3.0),
                3.0,
                Color32::from_black_alpha(170),
            );
            painter.galley(pos, galley, color);
        };
        for (pts, text) in &self.pinned {
            callout(pts, text);
        }
        if let Some((_, text)) = measurement(
            self.measure_mode,
            &self.measure,
            &self.measure_normals,
            self.unit,
        ) {
            callout(&self.measure[..self.measure_mode.needed()], &text);
        }
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        let pressed = |key| ctx.input(|i| i.key_pressed(key));
        let mods = ctx.input(|i| i.modifiers);
        if mods.command {
            if pressed(Key::O) {
                self.open_dialog(ctx);
            }
            if pressed(Key::E) || pressed(Key::S) {
                self.export_image(false);
            }
            if pressed(Key::P) {
                self.export_image(true);
            }
            if pressed(Key::F2) {
                self.export_image(true);
            }
            if pressed(Key::W) {
                self.close_current(ctx);
            }
            if pressed(Key::Z) || pressed(Key::Y) {
                self.marks.undo(mods.shift || pressed(Key::Y));
            }
            let (right, up, _) = self.view.basis();
            for (key, dir) in [
                (Key::ArrowUp, up),
                (Key::ArrowDown, up * -1.),
                (Key::ArrowRight, right),
                (Key::ArrowLeft, right * -1.),
            ] {
                if pressed(key) {
                    self.view.target = self.view.target - dir * (self.view.height * 0.08);
                }
            }
            return;
        }
        if pressed(Key::H) {
            if mods.shift {
                self.show_all_hidden();
            } else {
                self.reset();
            }
        }
        if pressed(Key::F) {
            self.fit();
        }
        if pressed(Key::Z) {
            self.view.height =
                (self.view.height * if mods.shift { 0.8 } else { 1.25 }).clamp(1e-9, 1e12);
        }
        if pressed(Key::E) {
            self.explode();
        }
        if pressed(Key::Escape) {
            self.spinning = false;
            self.animate = false;
            self.measure.clear();
            self.zoom_box = None;
            self.set_selection(None);
            self.tool = Tool::Select;
        }
        for (key, tool) in [
            (Key::S, Tool::Select),
            (Key::P, Tool::Pan),
            (Key::R, Tool::Orbit),
            (Key::M, Tool::Measure),
        ] {
            if pressed(key) {
                self.tool = tool;
                if tool == Tool::Measure {
                    self.show_properties = true;
                }
            }
        }
    }
}
impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if !self.ime_off {
            // With a Chinese/Japanese/Korean input method active, letter keys would open a
            // composition window instead of reaching the shortcuts. egui turns the input
            // method back on by itself while a text box has focus.
            self.ime_off = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::IMEAllowed(false));
        }
        self.poll_loading(&ctx);
        self.serve_control(&ctx);
        self.shortcuts(&ctx);
        self.watch_file(&ctx);
        self.advance_animation(&ctx);

        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        });
        self.queue.extend(dropped);
        if self.loading.is_none()
            && let Some(path) = self.queue.pop_front()
        {
            ctx.request_repaint();
            self.open(path, &ctx);
        }

        egui::Panel::top("menu").show(ui, |ui| self.menu_bar(ui));
        if let Some(doc) = &self.doc {
            let title = doc.file_name();
            egui::Panel::top("documents").show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let mut activate = None;
                    for (i, (d, _, _, _)) in self.tabs.iter().enumerate() {
                        if ui
                            .button(d.file_name())
                            .on_hover_text(d.path.display().to_string())
                            .clicked()
                        {
                            activate = Some(i);
                        }
                    }
                    ui.strong(title);
                    if ui
                        .small_button("×")
                        .on_hover_text("Close tab (Ctrl+W)")
                        .clicked()
                    {
                        self.close_current(&ctx);
                    } else if let Some(i) = activate {
                        self.switch(Some(i), &ctx);
                    }
                });
            });
        }
        if self.doc.is_some() {
            egui::Panel::bottom("review").show(ui, |ui| {
                self.review_bar(ui);
            });
        }
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(&self.status);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(p) = self.cursor_world {
                        ui.monospace(point(p));
                    }
                });
            });
        });
        if self.doc.as_ref().is_some_and(|d| d.spaces.len() > 1) {
            egui::Panel::bottom("sheets").show(ui, |ui| self.sheet_tabs(ui));
        }
        if self.show_layers && self.doc.is_some() {
            egui::Panel::right("layers")
                .resizable(true)
                .default_size(220.0)
                .show(ui, |ui| self.layers_panel(ui));
        }
        if self.show_properties && self.doc.is_some() {
            egui::Panel::right("properties")
                .resizable(true)
                .default_size(250.0)
                .show(ui, |ui| self.properties_panel(ui));
        }
        if self.markup_open && self.doc.is_some() {
            egui::Panel::right("markup")
                .default_size(280.)
                .show(ui, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| self.markup_panel(ui))
                });
        }
        if self.package_open {
            let (mut open, mut save) = (true, false);
            egui::Window::new("Save package")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0., 0.])
                .show(&ctx, |ui| {
                    ui.label("A zip with the model, your markup and this viewer.");
                    ui.horizontal(|ui| {
                        ui.label("Password (optional)");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.package_password).password(true),
                        );
                    });
                    ui.weak("A password encrypts the files in the zip (AES-256).");
                    save = ui.button("Save…").clicked();
                });
            if save
                && let Some(path) = rfd::FileDialog::new()
                    .add_filter("Zip package", &["zip"])
                    .set_file_name("package.zip")
                    .save_file()
            {
                let password = std::mem::take(&mut self.package_password);
                self.status = match self.write_package(&path, Some(&password)) {
                    Ok(()) => format!("Saved {}", path.display()),
                    Err(error) => format!("Could not save package: {error}"),
                };
                open = false;
            }
            self.package_open = open;
        }
        if let Some((p, mut text)) = self.pending_text.take() {
            let (mut add, mut cancel) = (false, false);
            egui::Window::new("Markup text")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0., 0.])
                .show(&ctx, |ui| {
                    let edit = ui.text_edit_singleline(&mut text);
                    if text.is_empty() {
                        edit.request_focus();
                    }
                    if edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        add = true;
                    }
                    ui.horizontal(|ui| {
                        add |= ui.button("Add").clicked();
                        cancel = ui.button("Cancel").clicked();
                    });
                });
            if add && !text.trim().is_empty() {
                let space = self.doc.as_ref().map_or(0, |d| d.space);
                self.marks.redo.clear();
                self.marks.lines.push(Mark {
                    space,
                    pts: vec![p],
                    text: Some(text),
                    stamp: None,
                    size: 0.,
                });
            } else if !add && !cancel {
                self.pending_text = Some((p, text));
            }
        }
        if (self.section_open || self.components_open)
            && self.doc.as_ref().is_some_and(|d| d.mesh_scene)
        {
            egui::Panel::right("model")
                .default_size(245.)
                .show(ui, |ui| self.model_panel(ui));
        }
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                let anchor = ui.max_rect().center_top() + Vec2::new(0., 8.);
                self.canvas_ui(ui);
                if self.doc.is_some() {
                    egui::Area::new(egui::Id::unique("heads_up"))
                        .movable(false)
                        .pivot(egui::Align2::CENTER_TOP)
                        .fixed_pos(anchor)
                        .show(&ctx, |ui| {
                            egui::Frame::popup(ui.style())
                                .inner_margin(5.)
                                .show(ui, |ui| self.toolbar(ui));
                        });
                }
            });

        if self.about_open {
            let mut open = true;
            egui::Window::new("Controls and about")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .show(&ctx, |ui| {
                    ui.label(format!("{APP_NAME} {}", env!("CARGO_PKG_VERSION")));
                    ui.label("Opens DWG and DXF drawings and STEP, STL, OBJ, glTF/GLB, FBX and DAE models.");
                    ui.separator();
                    grid(ui, "help", |ui| {
                        row(ui, "Mouse wheel", "Zoom at the cursor");
                        row(ui, "Middle drag", "Rotate model; Ctrl to pan");
                        row(ui, "Right drag", "Rotate");
                        row(ui, "Left drag", "Depends on the active tool");
                        row(ui, "Double-click", "Zoom to fit");
                        row(ui, "F", "Zoom to fit");
                        row(ui, "S / P / R / Z / M", "Select, Pan, Rotate, Zoom out, Measure");
                        row(ui, "H / Shift+H", "Reset / show all hidden");
                        row(ui, "Esc", "Clear selection and measurement");
                        row(ui, "Ctrl+O / Ctrl+E / Ctrl+P", "Open, save image, print");
                    });
                });
            self.about_open = open;
        }
    }
}

// ---------------------------------------------------------------- helpers

const TOOLS: &[(Tool, &str)] = &[
    (Tool::Select, "Select"),
    (Tool::Pan, "Pan"),
    (Tool::Orbit, "Rotate"),
    (Tool::ZoomWindow, "Zoom to area"),
    (Tool::Measure, "Measure"),
    (Tool::Zoom, "Zoom"),
    (Tool::Ink, "Markup"),
];

/// Label and the direction from the model toward the camera.
const STANDARD_VIEWS: &[(&str, [f64; 3])] = &[
    ("Top view", [0.0, 0.0, 1.0]),
    ("Bottom view", [0.0, 0.0, -1.0]),
    ("Front view", [0.0, -1.0, 0.0]),
    ("Back view", [0.0, 1.0, 0.0]),
    ("Left view", [-1.0, 0.0, 0.0]),
    ("Right view", [1.0, 0.0, 0.0]),
    ("Iso view", [-1.0, -1.0, 1.0]),
];

const STYLES: &[StandardVisualStyle] = &[
    StandardVisualStyle::Wireframe2D,
    StandardVisualStyle::Wireframe3D,
    StandardVisualStyle::Hidden,
    StandardVisualStyle::Shaded,
    StandardVisualStyle::ShadedWithEdges,
    StandardVisualStyle::Realistic,
    StandardVisualStyle::Conceptual,
    StandardVisualStyle::ShadesOfGray,
    StandardVisualStyle::XRay,
];

fn style_label(style: StandardVisualStyle) -> &'static str {
    match style {
        StandardVisualStyle::Wireframe2D => "2D wireframe",
        StandardVisualStyle::Wireframe3D => "Wireframe",
        StandardVisualStyle::Hidden => "Hidden lines removed",
        StandardVisualStyle::Shaded => "Shaded",
        StandardVisualStyle::ShadedWithEdges => "Shaded with edges",
        StandardVisualStyle::Realistic => "Realistic",
        StandardVisualStyle::Conceptual => "Conceptual",
        StandardVisualStyle::ShadesOfGray => "Shades of gray",
        StandardVisualStyle::XRay => "X-ray",
        _ => "Other",
    }
}

/// World point under a canvas pixel, on the plane through the view target.
fn unproject(view: &View, px: (f64, f64), size: (u32, u32)) -> Vector3 {
    let (right, up, _) = view.basis();
    let w = size.0.max(1) as f64;
    let h = size.1.max(1) as f64;
    let world_h = view.height;
    let world_w = world_h * w / h;
    view.target + right * ((px.0 - w * 0.5) / w * world_w) + up * (-(px.1 - h * 0.5) / h * world_h)
}

/// Intersect the orthographic pointer ray with the frontmost displayed triangle.
/// Binary STL of every displayed triangle, and how many there are.
/// Parts grouped by name: name, quantity, volume of one.
fn compute_bom(doc: &Doc) -> Vec<(String, usize, f64)> {
    let mut groups: std::collections::BTreeMap<String, (usize, f64)> = Default::default();
    for h in doc.centers.keys() {
        let name = doc.names.get(h).cloned().unwrap_or_else(|| "Part".into());
        let volume = drawn_extent(doc.scene(), Some(*h)).volume;
        let e = groups.entry(name).or_insert((0, volume));
        e.0 += 1;
    }
    groups.into_iter().map(|(n, (q, v))| (n, q, v)).collect()
}

fn stl_bytes(scene: &Scene) -> (Vec<u8>, u32) {
    let mut body = Vec::new();
    let mut count = 0u32;
    for f in &scene.fills {
        for t in f.triangles.chunks_exact(3) {
            let n = (t[1] - t[0]).cross(&(t[2] - t[0]));
            let len = n.length();
            let n = if len > 0. { n * (1. / len) } else { n };
            for v in [n, t[0], t[1], t[2]] {
                for c in [v.x, v.y, v.z] {
                    body.extend((c as f32).to_le_bytes());
                }
            }
            body.extend([0u8; 2]);
            count += 1;
        }
    }
    let mut out = vec![0u8; 80];
    out[..16].copy_from_slice(b"RCAD Viewer STL ");
    out.extend(count.to_le_bytes());
    out.extend(body);
    (out, count)
}

fn load_font() -> Option<ab_glyph::FontArc> {
    ["segoeui.ttf", "arial.ttf", "tahoma.ttf"]
        .iter()
        .find_map(|f| {
            std::fs::read(format!(r"C:\Windows\Fonts\{f}"))
                .ok()
                .and_then(|b| ab_glyph::FontArc::try_from_vec(b).ok())
        })
}

fn stamp_dir() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("APPDATA")?)
        .join("rcadview")
        .join("stamps");
    std::fs::create_dir_all(&dir).ok()?;
    if std::fs::read_dir(&dir).ok()?.next().is_none() {
        make_default_stamps(&dir);
    }
    Some(dir)
}

fn make_default_stamps(dir: &Path) {
    for (name, rgb, kind) in [
        ("approved", [40u8, 170, 80], 0),
        ("rejected", [220, 50, 50], 1),
        ("review", [235, 150, 30], 2),
    ] {
        let (w, h) = (260u32, 110u32);
        let mut img = image::RgbaImage::new(w, h);
        let color = image::Rgba([rgb[0], rgb[1], rgb[2], 255]);
        for y in 0..h {
            for x in 0..w {
                if x < 6 || y < 6 || x >= w - 6 || y >= h - 6 {
                    img.put_pixel(x, y, color);
                }
            }
        }
        let mut stroke = |a: (f32, f32), b: (f32, f32)| {
            for i in 0..=240 {
                let t = i as f32 / 240.;
                let (cx, cy) = (
                    (a.0 + (b.0 - a.0) * t) as i32,
                    (a.1 + (b.1 - a.1) * t) as i32,
                );
                for dy in -4i32..=4 {
                    for dx in -4i32..=4 {
                        let (x, y) = (cx + dx, cy + dy);
                        if dx * dx + dy * dy <= 16
                            && x >= 0
                            && y >= 0
                            && (x as u32) < w
                            && (y as u32) < h
                        {
                            img.put_pixel(x as u32, y as u32, color);
                        }
                    }
                }
            }
        };
        match kind {
            0 => {
                stroke((75., 58.), (110., 86.));
                stroke((110., 86.), (190., 26.));
            }
            1 => {
                stroke((85., 25.), (175., 85.));
                stroke((175., 25.), (85., 85.));
            }
            _ => {
                for y in [32., 55., 78.] {
                    stroke((60., y), (200., y));
                }
            }
        }
        img.save(dir.join(format!("{name}.png"))).ok();
    }
}

#[allow(dead_code)]
fn face_point(scene: &Scene, view: &View, size: (u32, u32), px: (f64, f64)) -> Option<Vector3> {
    face_hit(scene, view, size, px).map(|h| h.0)
}

/// Frontmost displayed triangle under the pointer: the hit point and its unit normal facing the camera.
fn face_hit(
    scene: &Scene,
    view: &View,
    size: (u32, u32),
    px: (f64, f64),
) -> Option<(Vector3, Vector3)> {
    let origin = unproject(view, px, size);
    let normal = view.basis().2;
    let mut nearest = f64::NEG_INFINITY;
    let mut facing = normal;
    for f in &scene.fills {
        for tri in f.triangles.chunks_exact(3) {
            let a = tri[1] - tri[0];
            let b = tri[2] - tri[0];
            let p = normal.cross(&b);
            let det = a.dot(&p);
            if det == 0. {
                continue;
            }
            let v = origin - tri[0];
            let u = v.dot(&p) / det;
            if !(0.0..=1.0).contains(&u) {
                continue;
            }
            let q = v.cross(&a);
            let w = normal.dot(&q) / det;
            let t = b.dot(&q) / det;
            if w >= 0. && u + w <= 1. && t > nearest {
                nearest = t;
                let n = a.cross(&b);
                let len = n.length().max(1e-300);
                facing = if n.dot(&normal) >= 0. {
                    n * (1. / len)
                } else {
                    n * (-1. / len)
                };
            }
        }
    }
    nearest
        .is_finite()
        .then(|| (origin + normal * nearest, facing))
}

/// Nearest drawn vertex within `tolerance` pixels of the cursor.
fn snap(
    scene: &Scene,
    view: &View,
    size: (u32, u32),
    px: (f64, f64),
    tolerance: f64,
) -> Option<Vector3> {
    let mut best: Option<(f64, Vector3)> = None;
    let normal = view.basis().2;
    let mut consider = |p: Vector3| {
        let s = view.project(p, size.0, size.1);
        let d = (s.x - px.0).hypot(s.y - px.1);
        if d <= tolerance
            && best.is_none_or(|(bd, b)| {
                d < bd - 1e-6 || ((d - bd).abs() < 1e-6 && (p - b).dot(&normal) > 0.)
            })
        {
            best = Some((d, p));
        }
    };
    for stroke in &scene.strokes {
        if stroke.path == DrawPath::Infinite {
            continue;
        }
        stroke.points.iter().copied().for_each(&mut consider);
    }
    for fill in &scene.fills {
        fill.triangles.iter().copied().for_each(&mut consider);
    }
    best.map(|(_, p)| p)
}

/// What was drawn for one entity, or for the whole scene.
struct Extent {
    /// Total stroked length.
    length: f64,
    bounds: Option<(Vector3, Vector3)>,
    /// Total area of filled triangles.
    area: f64,
    /// Enclosed volume. Only meaningful when the triangles form a closed surface.
    volume: f64,
    /// The surface has faces off the XY plane, so area and volume describe a 3D shape.
    solid: bool,
    /// Volume centre, and moments of inertia about it for unit density (model units⁵).
    centroid: Vector3,
    inertia: [f64; 3],
}

impl Extent {
    fn mass_rows(&self, ui: &mut egui::Ui, unit: Unit, density: f64) {
        if self.area > 0.0 {
            row(
                ui,
                if self.solid {
                    "Surface area"
                } else {
                    "Filled area"
                },
                &unit.area(self.area),
            );
        }
        if self.solid && self.volume > 1e-12 {
            row(ui, "Volume", &unit.volume(self.volume));
            // Model units are millimetres: mm³ → cm³ → grams.
            let grams = self.volume / 1000.0 * density;
            row(
                ui,
                "Mass",
                &if grams >= 1000.0 {
                    format!("{} kg", num(grams / 1000.0))
                } else {
                    format!("{} g", num(grams))
                },
            );
            row(ui, "Centre of mass", &point(self.centroid));
            // g/mm³ × mm⁵ = g·mm²
            let per = density / 1000.0;
            for (name, i) in ["Ixx", "Iyy", "Izz"].iter().zip(self.inertia) {
                row(ui, name, &format!("{} g·mm²", num(i * per)));
            }
        }
    }
}

/// Measure everything drawn for `handle`, or for the whole scene when it is `None`.
fn drawn_extent(scene: &Scene, handle: Option<Handle>) -> Extent {
    let wanted =
        |source: &acadrust::render::EntityRef| handle.is_none_or(|h| source.selected_by(h));
    let mut length = 0.0;
    let mut area = 0.0;
    let mut volume = 0.0;
    let mut solid = false;
    let mut edges = std::collections::HashMap::new();
    let mut moment = [0.0f64; 6];
    let mut weighted = Vector3::ZERO;
    let mut signed = 0.0;
    let key = |v: Vector3| [v.x, v.y, v.z].map(|x| if x == 0. { 0 } else { x.to_bits() });
    let mut bounds: Option<(Vector3, Vector3)> = None;
    let mut include = |p: Vector3| {
        let (min, max) = bounds.get_or_insert((p, p));
        *min = Vector3::new(min.x.min(p.x), min.y.min(p.y), min.z.min(p.z));
        *max = Vector3::new(max.x.max(p.x), max.y.max(p.y), max.z.max(p.z));
    };
    for stroke in scene.strokes.iter().filter(|s| wanted(&s.source)) {
        for pair in stroke.points.windows(2) {
            length += pair[0].distance(&pair[1]);
        }
        if stroke.closed && stroke.points.len() > 2 {
            length += stroke.points[stroke.points.len() - 1].distance(&stroke.points[0]);
        }
        stroke.points.iter().copied().for_each(&mut include);
    }
    for fill in scene.fills.iter().filter(|f| wanted(&f.source)) {
        fill.triangles.iter().copied().for_each(&mut include);
        for t in fill.triangles.chunks_exact(3) {
            let normal = (t[1] - t[0]).cross(&(t[2] - t[0]));
            if normal.length() == 0. {
                continue;
            }
            for i in 0..3 {
                let (a, b) = (key(t[i]), key(t[(i + 1) % 3]));
                let counts = edges.entry((a.min(b), a.max(b))).or_insert([0u32; 2]);
                counts[usize::from(a > b)] += 1;
            }
            area += normal.length() * 0.5;
            // Signed tetrahedron against the origin; sums to the enclosed volume for a closed surface.
            let tet = t[0].dot(&t[1].cross(&t[2])) / 6.0;
            volume += tet;
            signed += tet;
            weighted = weighted + (t[0] + t[1] + t[2]) * (tet / 4.0);
            let s = t[0] + t[1] + t[2];
            let pairs = [(0, 0), (1, 1), (2, 2), (0, 1), (0, 2), (1, 2)];
            let comp = |p: Vector3, i: usize| [p.x, p.y, p.z][i];
            for (k, (i, j)) in pairs.iter().enumerate() {
                moment[k] += tet / 20.0
                    * (comp(t[0], *i) * comp(t[0], *j)
                        + comp(t[1], *i) * comp(t[1], *j)
                        + comp(t[2], *i) * comp(t[2], *j)
                        + comp(s, *i) * comp(s, *j));
            }
            solid |= normal.x.abs() > 1e-9 || normal.y.abs() > 1e-9;
        }
    }
    solid &= edges.values().all(|n| *n == [1, 1]);
    let (mut centroid, mut inertia) = (Vector3::ZERO, [0.0; 3]);
    if solid && signed.abs() > 1e-12 {
        let sign = signed.signum();
        centroid = weighted * (1.0 / signed);
        let g = [centroid.x, centroid.y, centroid.z];
        let c = |k: usize, i: usize, j: usize| sign * moment[k] - signed.abs() * g[i] * g[j];
        let (xx, yy, zz) = (c(0, 0, 0), c(1, 1, 1), c(2, 2, 2));
        inertia = [yy + zz, xx + zz, xx + yy];
    }
    Extent {
        length,
        bounds,
        area,
        volume: volume.abs(),
        solid,
        centroid,
        inertia,
    }
}

fn entity_rows(ui: &mut egui::Ui, entity: &EntityType) {
    match entity {
        EntityType::Line(line) => {
            row(ui, "Length", &num(line.length()));
            row(ui, "Start", &point(line.start));
            row(ui, "End", &point(line.end));
        }
        EntityType::Circle(circle) => {
            row(ui, "Radius", &num(circle.radius));
            row(ui, "Diameter", &num(circle.diameter()));
            row(ui, "Circumference", &num(circle.circumference()));
            row(ui, "Center", &point(circle.center));
        }
        EntityType::Arc(arc) => {
            let mut sweep = arc.end_angle - arc.start_angle;
            // Angles may be stored in degrees or radians depending on the source; normalise by range.
            let full =
                if arc.start_angle.abs().max(arc.end_angle.abs()) > std::f64::consts::TAU + 1e-6 {
                    360.0
                } else {
                    std::f64::consts::TAU
                };
            if sweep < 0.0 {
                sweep += full;
            }
            let radians = if full == 360.0 {
                sweep.to_radians()
            } else {
                sweep
            };
            row(ui, "Radius", &num(arc.radius));
            row(ui, "Arc length", &num(arc.radius * radians));
            row(ui, "Sweep", &format!("{:.3}°", radians.to_degrees()));
            row(ui, "Center", &point(arc.center));
        }
        EntityType::Text(text) => {
            row(ui, "Text", &text.value);
            row(ui, "Height", &num(text.height));
            row(ui, "Style", &text.style);
        }
        EntityType::MText(text) => {
            row(ui, "Text", &text.value);
            row(ui, "Height", &num(text.height));
            row(ui, "Style", &text.style);
        }
        EntityType::Insert(insert) => {
            row(ui, "Block", &insert.block_name);
            row(ui, "Position", &point(insert.insert_point));
            row(
                ui,
                "Rotation",
                &format!("{:.3}°", insert.rotation.to_degrees()),
            );
            for attribute in &insert.attributes {
                row(ui, &attribute.tag, &attribute.value);
            }
        }
        _ => {}
    }
}

macro_rules! kinds {
    ($entity:expr; $($variant:ident => $name:literal),* $(,)?) => {
        match $entity {
            $(EntityType::$variant(..) => $name,)*
            #[allow(unreachable_patterns)]
            _ => "Object",
        }
    };
}

fn kind_name(entity: &EntityType) -> &'static str {
    kinds!(entity;
        Point => "Point", Line => "Line", Circle => "Circle", Arc => "Arc", Ellipse => "Ellipse",
        Polyline => "Polyline", Polyline2D => "2D polyline", Polyline3D => "3D polyline",
        LwPolyline => "Polyline", Text => "Text", MText => "Multiline text", Spline => "Spline",
        Helix => "Helix", Dimension => "Dimension", Hatch => "Hatch", Solid => "2D solid",
        Face3D => "3D face", Insert => "Block reference", Ray => "Ray", XLine => "Construction line",
        Viewport => "Viewport", AttributeDefinition => "Attribute definition",
        AttributeEntity => "Attribute", Leader => "Leader", MultiLeader => "Multileader",
        MLine => "Multiline", Mesh => "Mesh", RasterImage => "Image", Solid3D => "3D solid",
        Region => "Region", Body => "Body", Surface => "Surface", Table => "Table",
        Tolerance => "Tolerance", PolyfaceMesh => "Polyface mesh", Wipeout => "Wipeout",
        Shape => "Shape", Underlay => "Underlay", Ole2Frame => "OLE object",
        PolygonMesh => "Polygon mesh", Light => "Light",
    )
}

fn grid(ui: &mut egui::Ui, id: &str, add: impl FnOnce(&mut egui::Ui)) {
    egui::Grid::new(id)
        .num_columns(2)
        .spacing([10.0, 3.0])
        .striped(true)
        .show(ui, add);
}

fn row(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.weak(label);
    let shown: String = if value.chars().count() > 200 {
        value.chars().take(200).chain("…".chars()).collect()
    } else {
        value.to_string()
    };
    ui.add(egui::Label::new(shown).wrap());
    ui.end_row();
}

/// Trim trailing zeros so lengths read like `12.5`, not `12.500000`.
fn num(value: f64) -> String {
    if !value.is_finite() {
        return "—".into();
    }
    let text = format!("{value:.4}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text.is_empty() || text == "-" {
        "0".into()
    } else {
        text.to_string()
    }
}

fn point(p: Vector3) -> String {
    if p.z.abs() > 1e-9 {
        format!("{}, {}, {}", num(p.x), num(p.y), num(p.z))
    } else {
        format!("{}, {}", num(p.x), num(p.y))
    }
}

// --------------------------------------------------------------- settings

fn recent_file() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("APPDATA")?).join("rcadview");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join("recent.txt"))
}

fn load_recent() -> Vec<PathBuf> {
    recent_file()
        .and_then(|file| std::fs::read_to_string(file).ok())
        .map(|text| {
            text.lines()
                .map(PathBuf::from)
                .filter(|p| p.is_file())
                .take(12)
                .collect()
        })
        .unwrap_or_default()
}

fn remember_recent(recent: &mut Vec<PathBuf>, path: &Path) {
    recent.retain(|p| p != path);
    recent.insert(0, path.to_path_buf());
    recent.truncate(12);
    if let Some(file) = recent_file() {
        let text: Vec<String> = recent.iter().map(|p| p.display().to_string()).collect();
        std::fs::write(file, text.join("\n")).ok();
    }
}

/// The built-in UI font has no CJK glyphs; layer and file names often need them.
fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    for (name, file) in [
        ("cjk", r"C:\Windows\Fonts\msyh.ttc"),
        ("cjk2", r"C:\Windows\Fonts\simsun.ttc"),
    ] {
        if let Ok(bytes) = std::fs::read(file) {
            fonts.font_data.insert(
                name.into(),
                std::sync::Arc::new(egui::FontData::from_owned(bytes)),
            );
            for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                fonts.families.entry(family).or_default().push(name.into());
            }
            break;
        }
    }
    fonts.font_data.insert(
        "tools".into(),
        std::sync::Arc::new(egui::FontData::from_static(include_bytes!(
            "../assets/tools.ttf"
        ))),
    );
    fonts
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default()
        .insert(0, "tools".into());
    ctx.set_fonts(fonts);
}
#[cfg(test)]
mod review_tests {
    use super::*;
    #[test]
    fn section_is_reversible_and_open_surfaces_have_no_volume() {
        let mut d = Doc::load(Path::new("samples/block.step")).unwrap();
        let (lo, hi) = d.bounds.unwrap();
        let whole = drawn_extent(d.scene(), None);
        assert!(whole.solid && whole.volume > 0.);
        assert!(!d.centers.is_empty());
        let mut view = View::default();
        view.look_along(Vector3::UNIT_Z);
        view.frame(d.scene(), 800, 600);
        let p = face_point(d.scene(), &view, (800, 600), (400., 300.)).unwrap();
        assert!((p.z - hi.z).abs() < 1e-7);
        let h = *d.centers.keys().next().unwrap();
        d.review.moves.insert(h, Vector3::UNIT_X);
        d.refilter();
        assert!((d.bounds.unwrap().0.x - lo.x - 1.).abs() < 1e-7);
        d.review.moves.clear();
        d.review.cut = true;
        d.refilter();
        let cut = drawn_extent(d.scene(), None);
        assert!(cut.solid && (cut.volume * 2. - whole.volume).abs() < 1e-6);
        assert!((cut.bounds.unwrap().1.x - (lo.x + hi.x) * 0.5).abs() < 1e-7);
        assert!(
            d.scene()
                .strokes
                .iter()
                .any(|s| s.style.rgb == [255, 133, 40])
        );
        d.review.flip = true;
        d.refilter();
        assert!((d.bounds.unwrap().0.x - (lo.x + hi.x) * 0.5).abs() < 1e-7);
        d.review.cut = false;
        d.refilter();
        assert_eq!(d.bounds, Some((lo, hi)));
    }
    #[test]
    fn section_is_capped_and_plane_can_follow_a_face() {
        let mut d = Doc::load(Path::new("samples/block.step")).unwrap();
        let (lo, hi) = d.bounds.unwrap();
        d.review.cut = true;
        d.refilter();
        let cap = d
            .scene()
            .fills
            .iter()
            .find(|f| f.style.rgb == [255, 160, 70])
            .expect("cap");
        let area: f64 = cap
            .triangles
            .chunks_exact(3)
            .map(|t| (t[1] - t[0]).cross(&(t[2] - t[0])).length() * 0.5)
            .sum();
        assert!(
            (area - (hi.y - lo.y) * (hi.z - lo.z)).abs() < 1e-6,
            "{area}"
        );
        d.review.plane = Some((Vector3::new(lo.x, 0., 0.), Vector3::UNIT_X));
        d.review.offset = 0.5;
        d.refilter();
        assert!(d.bounds.unwrap().1.x < hi.x);
    }
    #[test]
    fn measurements_and_mass_properties_are_exact() {
        let p = |x, y, z| Vector3::new(x, y, z);
        let (_, t) = measurement(
            MeasureMode::Distance,
            &[p(0., 0., 0.), p(3., 4., 0.)],
            &[],
            Unit::Mm,
        )
        .unwrap();
        assert_eq!(t, "5 mm");
        let (_, t) = measurement(
            MeasureMode::Distance,
            &[p(0., 0., 0.), p(25.4, 0., 0.)],
            &[],
            Unit::In,
        )
        .unwrap();
        assert_eq!(t, "1 in");
        let (_, t) = measurement(
            MeasureMode::Angle,
            &[p(1., 0., 0.), p(0., 0., 0.), p(0., 1., 0.)],
            &[],
            Unit::Mm,
        )
        .unwrap();
        assert_eq!(t, "90.000°");
        let (rows, _) = measurement(
            MeasureMode::Circle,
            &[p(5., 0., 0.), p(0., 5., 0.), p(-5., 0., 0.)],
            &[],
            Unit::Mm,
        )
        .unwrap();
        assert_eq!(rows[0].1, "5 mm");
        let (_, t) = measurement(
            MeasureMode::Faces,
            &[p(0., 0., 0.), p(0., 0., 7.)],
            &[Vector3::UNIT_Z, Vector3::UNIT_Z],
            Unit::Mm,
        )
        .unwrap();
        assert_eq!(t, "7 mm");
        let (_, t) = measurement(
            MeasureMode::Faces,
            &[p(0., 0., 0.), p(1., 0., 0.)],
            &[Vector3::UNIT_Z, Vector3::UNIT_X],
            Unit::Mm,
        )
        .unwrap();
        assert_eq!(t, "90.000°");

        let d = Doc::load(Path::new("samples/block.step")).unwrap();
        let (lo, hi) = d.bounds.unwrap();
        let e = drawn_extent(d.scene(), None);
        let (a, b, c) = (hi.x - lo.x, hi.y - lo.y, hi.z - lo.z);
        let v = a * b * c;
        assert!((e.volume - v).abs() < 1e-6);
        let mid = (lo + hi) * 0.5;
        assert!((e.centroid - mid).length() < 1e-6);
        assert!((e.inertia[0] - v / 12. * (b * b + c * c)).abs() < 1e-3 * v);
        assert!((e.inertia[2] - v / 12. * (a * a + b * b)).abs() < 1e-3 * v);
    }

    #[test]
    fn stl_has_one_record_per_triangle_and_parts_are_named() {
        let d = Doc::load(Path::new("samples/pair.step")).unwrap();
        let (bytes, count) = stl_bytes(d.scene());
        assert!(count >= 24);
        assert_eq!(bytes.len(), 84 + 50 * count as usize);
        assert_eq!(d.names.len(), 2);
    }

    #[test]
    fn html_export_embeds_the_model_and_text_is_drawn_into_images() {
        let d = Doc::load(Path::new("samples/block.step")).unwrap();
        let page = App::html_page(&d).unwrap();
        assert!(page.contains("\"fills\":[{") && !page.contains("__DATA__"));
        std::fs::write(std::env::temp_dir().join("rcad-test.html"), &page).unwrap();
        let start = page.find("<script>").unwrap() + 8;
        let script = &page[start..page.rfind("</script>").unwrap()];
        std::fs::write(std::env::temp_dir().join("rcad-viewer-test.js"), script).unwrap();

        let mut ink = Marks::default();
        ink.lines.push(Mark {
            space: 0,
            pts: vec![Vector3::ZERO],
            text: Some("Check".into()),
            stamp: None,
            size: 0.,
        });
        let mut img = image::RgbaImage::from_pixel(200, 100, image::Rgba([255, 255, 255, 255]));
        let font = load_font().expect("a system font");
        ink.paint(
            &mut img,
            0,
            &View::default(),
            1.,
            &Default::default(),
            Some(&font),
        );
        assert!(img.pixels().any(|p| p[0] < 100));
    }

    #[test]
    fn encrypted_zip_needs_its_password() {
        use std::io::{Read, Write};
        let path = std::env::temp_dir().join("rcad-pw.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        let options = zip::write::SimpleFileOptions::default()
            .with_aes_encryption(zip::AesMode::Aes256, "pw");
        zip.start_file("a.txt", options).unwrap();
        zip.write_all(b"secret").unwrap();
        zip.finish().unwrap();
        let mut archive = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
        assert!(archive.by_index(0).is_err());
        let mut text = String::new();
        archive
            .by_index_decrypt(0, b"pw")
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "secret");
    }

    #[test]
    fn ink_export_respects_sheet_and_history() {
        let mut ink = Marks::default();
        ink.lines.push(Mark {
            space: 1,
            pts: vec![Vector3::ZERO, Vector3::UNIT_X],
            text: None,
            stamp: None,
            size: 0.,
        });
        let mut img = image::RgbaImage::new(80, 80);
        let view = View::default();
        ink.paint(&mut img, 0, &view, 1., &Default::default(), None);
        ink.undo(false);
        ink.paint(&mut img, 1, &view, 1., &Default::default(), None);
        assert!(img.pixels().all(|p| p[3] == 0));
        ink.undo(true);
        ink.paint(&mut img, 1, &view, 1., &Default::default(), None);
        assert!(img.pixels().any(|p| p[3] == 255));
    }
}
