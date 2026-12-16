//! Direct, read-only exchange readers. Each positioned body stays independently selectable.
use acadrust::{
    CadDocument,
    entities::{EntityType, Mesh},
    render::{EntityRef, Picture},
    tables::Layer,
    types::{Color, Handle, Vector3},
};
use anyhow::{Context, Result, bail, ensure};
use cadmpeg_ir::{Codec, DecodeOptions, Storage, tessellation::Meshed};
use std::{collections::HashMap, fs::File, io::Read, path::Path};

#[derive(Default, Clone)]
struct Part {
    name: String,
    rgb: Option<(u8, u8, u8)>,
    points: Vec<Vector3>,
    tris: Vec<(usize, usize, usize)>,
}
impl Part {
    fn place(&mut self, rows: [[f64; 4]; 3]) {
        for p in &mut self.points {
            let [x, y, z] = rows.map(|[a, b, c, d]| a * p.x + b * p.y + c * p.z + d);
            *p = Vector3::new(x, y, z);
        }
        let [a, b, c] = rows.map(|[x, y, z, _]| Vector3::new(x, y, z));
        if a.cross(&b).dot(&c) < 0. {
            for t in &mut self.tris {
                std::mem::swap(&mut t.1, &mut t.2)
            }
        }
    }
}

pub fn load(
    path: &Path,
    ext: &str,
    notes: &mut Vec<String>,
    names: &mut Vec<String>,
    refs: &mut Vec<std::path::PathBuf>,
) -> Result<CadDocument> {
    let mut cache = HashMap::new();
    let parts = parts(path, ext, notes, &mut vec![], &mut cache)?;
    refs.extend(cache.into_keys());
    refs.sort();
    // An assembly whose parts are all missing still opens, with the gaps named,
    // instead of failing and trying to read it as a drawing.
    if parts.is_empty() && ext == "sldasm" {
        notes.insert(
            0,
            "Incomplete: no referenced parts could be resolved.".into(),
        );
    }
    let parts = if parts.is_empty() && matches!(ext, "igs" | "iges") {
        let patches = spline_surfaces(path)?;
        notes.push("IGES spline surfaces sampled at 8 subdivisions per patch.".into());
        patches
    } else {
        parts
    };
    ensure!(
        !parts.is_empty() || ext == "sldasm",
        "No displayable geometry found"
    );
    let mut cad = CadDocument::new();
    for (i, p) in parts.into_iter().enumerate() {
        let layer = format!("Component {}", i + 1);
        let (r, g, b) = p.rgb.unwrap_or(
            [
                (157, 177, 200),
                (181, 168, 142),
                (133, 173, 164),
                (185, 158, 172),
            ][i % 4],
        );
        cad.layers
            .add(Layer::with_color(&layer, Color::from_rgb(r, g, b)))
            .ok();
        let mut mesh = Mesh::from_triangles(p.points, &p.tris);
        mesh.common.layer = layer;
        cad.add_entity(EntityType::Mesh(mesh))?;
        names.push(p.name);
    }
    Ok(cad)
}

fn parts(
    path: &Path,
    ext: &str,
    notes: &mut Vec<String>,
    parents: &mut Vec<std::path::PathBuf>,
    cache: &mut HashMap<std::path::PathBuf, Vec<Part>>,
) -> Result<Vec<Part>> {
    let key = path.canonicalize()?;
    ensure!(
        parents.len() < 16 && !parents.contains(&key),
        "Recursive assembly"
    );
    if let Some(root) = parents.first() {
        ensure!(
            key.parent() == root.parent()
                && key.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext)),
            "Reference outside assembly directory"
        );
    }
    if let Some(parts) = cache.get(&key) {
        return Ok(parts.clone());
    }
    parents.push(key);
    let mut input = File::open(path)?;
    let opt = DecodeOptions::default();
    let data = match ext {
        "sldprt" | "sldasm" => cadmpeg_codec_sldprt::SldprtCodec.decode(&mut input, &opt),
        "prt" => cadmpeg_codec_creo::CreoCodec.decode(&mut input, &opt),
        "igs" | "iges" => cadmpeg_codec_iges::IgesCodec.decode(&mut input, &opt),
        "eprt" | "easm" => {
            let reader = cadmpeg_codec_edrawings::EdrawingsCodec;
            let raw = reader.decode(&mut input, &opt);
            if raw.as_ref().is_ok_and(|d| d.ir().geometry.faces.is_empty())
                && let Ok(mut zip) = normalized_package(path)
            {
                let fixed = reader.decode(&mut zip, &opt);
                if fixed
                    .as_ref()
                    .is_ok_and(|d| !d.ir().geometry.faces.is_empty())
                {
                    notes.push("HSF compatibility mode: drawing overlays omitted.".into())
                }
                fixed
            } else {
                raw
            }
        }
        _ => bail!("Not a 3D model"),
    }
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    let ir = data.ir();
    let g = &ir.geometry;
    let mut out = vec![];
    let mut groups = HashMap::new();
    let mut loose = Part::default();
    for t in &ir.model.tessellations {
        if t.state.is_some() {
            continue;
        }
        let p = match &t.of {
            Meshed::Body { body, .. } => groups.entry(body).or_insert_with(Part::default),
            _ => &mut loose,
        };
        let base = p.points.len();
        let v = t.vertices();
        p.points.extend(v.iter().map(|v| {
            let q = v.as_raw();
            Vector3::new(q.x, q.y, q.z)
        }));
        for t in t.triangles() {
            let [a, b, c] = t.map(|i| i as usize);
            ensure!(a.max(b).max(c) < v.len(), "Invalid mesh index");
            p.tris.push((base + a, base + b, base + c));
        }
    }
    if groups.is_empty() && loose.tris.is_empty() && !g.faces.is_empty() {
        let regions: HashMap<_, _> = g.regions.iter().map(|r| (&r.id, &r.body)).collect();
        let shells: HashMap<_, _> = g
            .shells
            .iter()
            .filter_map(|s| Some((&s.id, *regions.get(&s.region)?)))
            .collect();
        let mut tess = cadmpeg_tessellate::Tessellator::new(ir, Default::default());
        let mut skipped = 0;
        for batch in g.faces.chunks(512) {
            let ids = batch.iter().map(|f| &f.id).collect::<Vec<_>>();
            for (face, res) in batch.iter().zip(tess.faces(&ids)) {
                let Ok(mesh) = res else {
                    skipped += 1;
                    continue;
                };
                let p = groups
                    .entry(*shells.get(&face.shell).context("Missing shell")?)
                    .or_default();
                let base = p.points.len();
                p.points
                    .extend(mesh.positions.iter().map(|v| Vector3::new(v.x, v.y, v.z)));
                p.tris.extend(
                    mesh.triangles
                        .iter()
                        .map(|[a, b, c]| (a + base, b + base, c + base)),
                );
            }
        }
        if skipped > 0 {
            notes.push(format!(
                "Incomplete: {skipped} faces could not be displayed."
            ))
        }
    }
    for body in &g.bodies {
        if let Some(part) = groups.get_mut(&body.id) {
            part.rgb = body.color.as_ref().map(|c| {
                let channel = |x: f64| (255. * x).round() as u8;
                (channel(c.r.get()), channel(c.g.get()), channel(c.b.get()))
            });
            if let Some(t) = body.transform {
                part.place(t.affine_rows());
            }
        }
    }
    let mut used = std::collections::HashSet::new();

    let mut missing = 0;
    for occ in &ir.model.occurrences {
        let Some(def) = ir
            .model
            .product_definitions
            .iter()
            .find(|d| d.id == occ.prototype)
        else {
            missing += 1;
            continue;
        };
        used.extend(def.bodies.iter());
        if occ.suppressed == Some(true) || occ.visible == Some(false) {
            continue;
        }
        let mut instance = vec![];
        if let Storage::External(doc) = &def.storage {
            if ext != "sldasm" {
                missing += 1;
                continue;
            }
            let Some(leaf) = doc
                .path
                .as_ref()
                .and_then(|s| Path::new(s.as_str()).file_name())
            else {
                missing += 1;
                continue;
            };
            let local = path.with_file_name(leaf);
            let kind = local
                .extension()
                .unwrap_or_default()
                .to_string_lossy()
                .to_ascii_lowercase();
            if !matches!(kind.as_str(), "sldasm" | "sldprt") {
                missing += 1;
                continue;
            }
            let mut branch = parents.clone();
            if local.is_file()
                && let Ok(src) = parts(&local, &kind, notes, &mut branch, cache)
                && !src.is_empty()
            {
                instance = src
            } else {
                missing += 1;
                notes.push(format!("Unresolved: {}", leaf.to_string_lossy()));
                continue;
            }
        } else {
            for id in &def.bodies {
                if let Some(p) = groups.get(id) {
                    instance.push(p.clone())
                }
            }
            if instance.is_empty() && ext == "sldasm" && ir.model.occurrences.len() == 1 {
                for b in &g.bodies {
                    if let Some(p) = groups.get(&b.id) {
                        instance.push(p.clone());
                        used.insert(&b.id);
                    }
                }
            }
        }
        let instance_count = instance.len();
        for mut p in instance {
            if let Some(t) = occ.transform {
                p.place(t.affine_rows())
            }
            if let Some(name) = occ.name.as_ref().or(def.source_name.as_ref()) {
                p.name = if instance_count > 1 && !p.name.is_empty() {
                    format!("{name} / {}", p.name)
                } else {
                    name.clone()
                }
            }
            out.push(p)
        }
    }
    if missing > 0 {
        notes.insert(0,format!("Incomplete: {missing} unresolved instances. Keep referenced parts beside the assembly."))
    }
    for b in &g.bodies {
        if used.contains(&b.id) || b.visible == Some(false) {
            continue;
        }
        if let Some(mut p) = groups.remove(&b.id) {
            p.name = b.name.clone().unwrap_or_default();

            out.push(p)
        }
    }
    if out.is_empty() && !loose.tris.is_empty() {
        out.push(loose)
    }
    out.retain(|p| !p.tris.is_empty());
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    for (i, p) in out.iter_mut().enumerate() {
        if p.name.is_empty() {
            p.name = format!("{stem} <{}>", i + 1)
        }
    }
    if parents.len() > 1 {
        cache.insert(parents.pop().unwrap(), out.clone());
    }
    Ok(out)
}

pub fn sheets(path: &Path, ext: &str) -> Result<Vec<(String, Picture)>> {
    let mut images = vec![];
    if ext.starts_with("sld") {
        images = previews(path).map_err(anyhow::Error::msg)?;
    } else {
        let mut zip = zip::ZipArchive::new(File::open(path)?)?;
        let mut remaining = 64u64 << 20;
        for i in 0..zip.len() {
            let file = zip.by_index(i)?;
            let name = file.name()?.to_ascii_lowercase();
            if ![".png", ".jpg", ".jpeg"].iter().any(|s| name.ends_with(s))
                || !(name.contains("preview") || name.contains("sheet"))
            {
                continue;
            }
            ensure!(file.size() <= remaining, "Drawing image limit exceeded");
            let mut bytes = vec![];
            file.take(remaining + 1).read_to_end(&mut bytes)?;
            remaining = remaining
                .checked_sub(bytes.len() as u64)
                .context("Drawing image limit exceeded")?;
            images.push((name, bytes))
        }
    }
    ensure!(!images.is_empty(), "No saved sheet images found");
    let mut budget = 128u64 << 20;
    images
        .into_iter()
        .enumerate()
        .map(|(i, (name, bytes))| {
            let mut reader =
                image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()?;
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(8192);
            limits.max_image_height = Some(8192);
            limits.max_alloc = Some(budget);
            reader.limits(limits);
            let img = reader.decode()?.into_rgba8();
            budget = budget
                .checked_sub(img.len() as u64)
                .context("Sheet image limit exceeded")?;
            let (width, height) = img.dimensions();
            let (x, y) = (width as f64, height as f64);
            let corners = [[0., y], [0., 0.], [x, 0.], [0., y], [x, 0.], [x, y]];
            let triangles = corners.map(|[u, v]| Vector3::new(u, v, 0.)).to_vec();
            let uvs = corners
                .map(|[u, v]| [(u / x) as f32, (1. - v / y) as f32])
                .to_vec();
            let source = EntityRef {
                handle: Handle::NULL,
                insert_path: vec![],
            };
            Ok((
                format!("{} · {name}", i + 1),
                Picture {
                    triangles,
                    uvs,
                    rgba: img.into_raw(),
                    width,
                    height,
                    opacity: 1.,
                    source,
                },
            ))
        })
        .collect()
}
pub fn previews(path: &Path) -> std::result::Result<Vec<(String, Vec<u8>)>, String> {
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    if data.starts_with(&[0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1])
        && let Some(i) = data.windows(8).position(|w| w == b"\x89PNG\r\n\x1a\n")
        && let Some(end) = data[i..].windows(8).position(|w| w == b"IEND\xaeB\x60\x82")
    {
        return Ok(vec![(
            "Legacy preview".into(),
            data[i..i + end + 8].to_vec(),
        )]);
    }
    let mut sheets = vec![];
    let mut preview = None;
    let mut remaining = 64usize << 20;
    for (i, h) in data
        .windows(26)
        .enumerate()
        .filter(|(_, h)| h.starts_with(&[20, 0, 6, 0, 8, 0]))
    {
        let len = u32::from_le_bytes(h[14..18].try_into().unwrap()) as usize;
        let n = u16::from_le_bytes(h[22..24].try_into().unwrap()) as usize;
        if n > 128 {
            continue;
        }
        let start = i + 26 + n;
        let Some(bytes) = data.get(start..start + len) else {
            continue;
        };
        let name = data[i + 26..start]
            .iter()
            .map(|x| x.rotate_left(4) as char)
            .collect::<String>();
        if name != "PreviewPNG" && !name.starts_with("Images/Sheet_") {
            continue;
        }
        let mut png = vec![];
        let result = flate2::read::DeflateDecoder::new(bytes)
            .take(remaining as u64)
            .read_to_end(&mut png);
        remaining -= png.len();
        if result.is_ok() && png.starts_with(b"\x89PNG\r\n\x1a\n") {
            if name == "PreviewPNG" {
                preview = Some((name, png))
            } else {
                sheets.push((name, png))
            }
        }
        if remaining == 0 {
            break;
        }
    }
    if sheets.is_empty() {
        sheets.extend(preview)
    }
    if sheets.is_empty() {
        return Err("No embedded PNG sheets or preview found.".into());
    }
    sheets.sort_by_key(|(s, _)| {
        s.rsplit('_')
            .next()
            .unwrap()
            .parse::<usize>()
            .unwrap_or_default()
    });
    Ok(sheets)
}
// Some SW HSF 19.10 streams append a DIB inside the closing bracket and use
// 3D polyline side records. Normalize an in-memory copy for the codec, retaining
// shell geometry, instance transforms and original segment IDs.
fn normalized_package(path: &Path) -> Result<std::io::Cursor<Vec<u8>>> {
    use std::io::{Cursor, Write};
    let mut src = zip::ZipArchive::new(File::open(path)?)?;
    let mut dst = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut budget = 128u64 << 20;
    for name in [
        "eModel",
        "preview.jpg",
        "scene.xml",
        "materials.xml",
        "OLE",
        "document.xml",
    ] {
        let Ok(file) = src.by_name(name) else {
            continue;
        };
        budget = budget
            .checked_sub(file.size())
            .context("Package exceeds conversion limit")?;
        let mut data = vec![];
        let size = file.size();
        file.take(size + 1).read_to_end(&mut data)?;
        ensure!(data.len() as u64 == size, "Invalid member length");
        if name == "eModel" {
            ensure!(
                data.starts_with(b";; HSF V19.10 ") && data.get(46..48) == Some(&[b'Z', 0x78]),
                "Unknown HSF header"
            );
            let mut body = vec![];
            let mut z = flate2::read::ZlibDecoder::new(&data[47..]);
            z.by_ref().take((192 << 20) + 1).read_to_end(&mut body)?;
            ensure!(
                body.len() <= 192 << 20 && z.total_in() + 48 == size && data.last() == Some(&0),
                "Unexpected HSF payload"
            );
            let end = body
                .windows(8)
                .rposition(|s| s == [1, 1, b'[', 9, 0, 0, 0, 190])
                .context("No HSF trailer")?
                + 2;
            ensure!(
                body.ends_with(b"]z") && body.get(end + 26..end + 30) == Some(&[120, 0, 0, 0]),
                "Unrecognized trailer"
            );
            let mut encoder =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
            let mut start = 0;
            for (i, h) in body[..end].windows(13).enumerate() {
                if i < start || h[0] != b')' || h[1] != b's' || h[6..9] != [16, 0, 0] {
                    continue;
                }
                let n = u32::from_le_bytes(h[9..13].try_into()?) as usize;
                let next = i + 13 + 14 * n;
                if n == 0
                    || n % 2 != 0
                    || next > end
                    || !body[i + 13..i + 13 + n * 2]
                        .chunks_exact(4)
                        .all(|v| v == [2, 0, 0, 0])
                {
                    continue;
                }
                if !matches!(body[next], b')' | b'C' | b'X' | b'l') {
                    continue;
                }
                encoder.write_all(&body[start..i + 6])?;
                start = next;
            }
            encoder.write_all(&body[start..end + 22])?;
            encoder.write_all(b"]z")?;
            data.truncate(47);
            data.extend(encoder.finish()?);
            data.push(0);
        }
        dst.start_file(name, opts)?;
        dst.write_all(&data)?;
    }
    let mut output = dst.finish()?;
    output.set_position(0);
    Ok(output)
}

// IGES 114: local power basis; terminal rows/columns store boundary data.
fn spline_surfaces(path: &Path) -> Result<Vec<Part>> {
    use std::collections::BTreeMap;
    ensure!(path.metadata()?.len() <= 32 << 20, "Spline input too large");
    let text = std::fs::read_to_string(path)?;
    let mut global = String::new();
    let mut params = BTreeMap::<usize, String>::new();
    for l in text.lines() {
        ensure!(l.is_ascii() && l.len() >= 73, "Invalid IGES record");
        match l.as_bytes()[72] {
            b'G' => global.push_str(l[..72].trim_end()),
            b'D' if l[73..].trim().parse::<usize>()? % 2 == 1 => {
                ensure!(
                    l[..8].trim() == "114" && matches!(l[48..56].trim(), "0" | ""),
                    "Expected untransformed spline surfaces"
                );
            }
            b'P' => params
                .entry(l[64..72].trim().parse()?)
                .or_default()
                .push_str(l[..64].trim_end()),
            _ => {}
        }
    }
    let unit = if global.contains(",1.,1,4HINCH,") {
        25.4
    } else if global.contains(",1.,2,2HMM,") {
        1.
    } else {
        bail!("Unknown spline units")
    };
    let mut count = 0;
    let mut parts = vec![];
    for (id, p) in params {
        let a = p
            .trim_end_matches(';')
            .split(',')
            .map(|v| v.trim().replace('D', "E").parse::<f64>())
            .collect::<Result<Vec<_>, _>>()?;
        ensure!(
            a.len() > 7 && a[0] == 114. && a.iter().all(|x| x.is_finite()),
            "Invalid spline"
        );
        let (m, n) = (a[3] as usize, a[4] as usize);
        ensure!(
            (1..=4096).contains(&m) && (1..=4096).contains(&n),
            "Invalid patch count"
        );
        count += m * n;
        ensure!(
            count <= 32768 && a.len() == 7 + m + n + 48 * (m + 1) * (n + 1),
            "Invalid spline grid"
        );
        let mut part = Part {
            name: format!("Surface {id}"),
            ..Default::default()
        };
        const N: usize = 8;
        for i in 0..m {
            for j in 0..n {
                let du = a[6 + i] - a[5 + i];
                let dv = a[7 + m + j] - a[6 + m + j];
                ensure!(du > 0. && dv > 0., "Invalid breakpoints");
                let base = 7 + m + n + 48 * (i * (n + 1) + j);
                for y in 0..=N {
                    for x in 0..=N {
                        let u = du * x as f64 / N as f64;
                        let v = dv * y as f64 / N as f64;
                        let [px, py, pz] = [0, 16, 32].map(|k| {
                            a[base + k..base + k + 16]
                                .chunks_exact(4)
                                .rev()
                                .fold(0., |acc, c| {
                                    acc * v + ((c[3] * u + c[2]) * u + c[1]) * u + c[0]
                                })
                                * unit
                        });
                        ensure!(
                            [px, py, pz].iter().all(|x| x.is_finite()),
                            "Invalid surface coordinate"
                        );
                        let k = part.points.len();
                        part.points.push(Vector3::new(px, py, pz));
                        if x > 0 && y > 0 {
                            part.tris
                                .extend([(k - N - 2, k - N - 1, k), (k - N - 2, k, k - 1)])
                        }
                    }
                }
            }
        }
        parts.push(part);
    }
    Ok(parts)
}
