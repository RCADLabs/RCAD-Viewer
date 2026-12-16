<p align="center">
  <img src="assets/icon-256.png" width="128" height="128" alt="RCAD Viewer logo: a blue isometric cube above an orange dimension line">
</p>

<h1 align="center">RCAD Viewer</h1>

<p align="center">
  <b>A CAD viewer, written in Rust.</b><br>
  Drawings, STEP models, meshes, and native SOLIDWORKS and eDrawings files,<br>
  in one fast desktop app. Offline, with no account and no SOLIDWORKS install.
</p>

<p align="center">
  <img alt="100% Rust" src="https://img.shields.io/badge/100%25-Rust-b7410e?style=flat-square&logo=rust">
  <img alt="Windows 10 and 11" src="https://img.shields.io/badge/Windows-10%20%C2%B7%2011-2f7bf5?style=flat-square">
  <img alt="License: Apache-2.0" src="https://img.shields.io/badge/license-Apache--2.0-3a3a3a?style=flat-square">
  <img alt="Status: early alpha" src="https://img.shields.io/badge/status-early%20alpha-d69e2e?style=flat-square">
</p>

<p align="center">
  <a href="#get-started"><b>Get started</b></a> ·
  <a href="#features">Features</a> ·
  <a href="#everything-in-the-box">Everything in the box</a> ·
  <a href="#built-for-agents">Agents</a> ·
  <a href="#downloads">Downloads</a> ·
  <a href="#under-the-hood">Under the hood</a>
</p>

<br>

<p align="center">
  <img src="docs/images/viewer-review.png" alt="RCAD Viewer with a part open, a section cut, the component list and the toolbar" width="100%">
  <br>
  <sub>A part with a section cut, the component list and the Heads-up toolbar.</sub>
</p>

<br>

<table>
  <tr>
    <td width="25%" valign="top">
      <h3>📂 Opens what you have</h3>
      DWG, DXF, STEP, STL, OBJ, glTF, FBX, SOLIDWORKS, eDrawings, IGES and Creo, in tabs, in one window.
    </td>
    <td width="25%" valign="top">
      <h3>🔍 Built for review</h3>
      Section cuts with filled caps, measuring, explode, markup, mass properties and a bill of materials.
    </td>
    <td width="25%" valign="top">
      <h3>⚡ Native and fast</h3>
      A wgpu renderer in a single Rust program. No Electron, no web view, no cloud conversion.
    </td>
    <td width="25%" valign="top">
      <h3>🤖 Agent-ready</h3>
      An MCP server lets an agent open, inspect, section, render and export CAD files, headless or in your open window.
    </td>
  </tr>
</table>

<br>

## Features

Every screenshot is the real app, rendered offscreen with `rcadview --render`.

<table>
  <tr>
    <td width="50%" valign="top">
      <img src="docs/images/vise.png" alt="A bench vise assembly opened from a SOLIDWORKS SLDASM file" width="100%">
      <br>
      <sub>A bench vise from a native <code>.SLDASM</code> file.</sub>
      <h3>SOLIDWORKS, without SOLIDWORKS</h3>
      Parts and assemblies load with their bodies and component positions. Each component stays selectable. Missing references are listed instead of hidden.
    </td>
    <td width="50%" valign="top">
      <img src="docs/images/edrawings-assembly.png" alt="An eDrawings assembly shown as separate colored components" width="100%">
      <br>
      <sub>An <code>.easm</code> assembly, one color per component.</sub>
      <h3>eDrawings packages</h3>
      <code>.eprt</code> and <code>.easm</code> files open as separate parts with their colors. If the 3D data can't be decoded, Viewer falls back to the saved preview.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <img src="docs/images/solidworks-part.png" alt="A SOLIDWORKS plate with eight holes" width="100%">
      <br>
      <sub>A NIST test plate from a <code>.SLDPRT</code> file.</sub>
      <h3>Measure and cut</h3>
      Pick two points or two faces for distance, angle and radius. Cut the model along X, Y, Z or any face, with filled caps, and read off mass, volume and center of gravity.
    </td>
    <td width="50%" valign="top">
      <img src="docs/images/drawing.png" alt="A SOLIDWORKS drawing sheet shown as its saved image" width="100%">
      <br>
      <sub>A <code>.SLDDRW</code> sheet, shown as the image saved in the file.</sub>
      <h3>Drawing sheets</h3>
      <code>.slddrw</code> and <code>.edrw</code> open as the sheet images stored inside them. You can zoom and mark them up. They carry no scale, so measuring is off.
    </td>
  </tr>
</table>

## Everything in the box

| Area | What's there |
|------|--------------|
| **Formats** | DWG (R12 to 2018+), DXF, STEP/STP, STL, OBJ, glTF/GLB, FBX, COLLADA, SLDPRT, SLDASM, SLDDRW, EPRT, EASM, EDRW, IGES, Creo PRT |
| **Navigate** | Pan, rotate, zoom, zoom to area, fit, standard views, named views, orientation triad, spin, animate |
| **Inspect** | Distance, angle, radius and face-to-face measure with pinned callouts. Units in mm, cm, m and in. Mass properties and a bill of materials with CSV export |
| **Sections** | Axis and face-plane cuts with filled caps |
| **Assemblies** | Component list, show, hide, isolate, ghost, move, explode, recorded review steps (`.rcadsteps`) |
| **Markup** | Freehand, line, arrow, rectangle, ellipse, cloud, dimension, text, stamps and threaded comments. Saved as `.markup` files and drawn into exports |
| **Drawings** | Layers, paper-space layouts, display styles, background colors |
| **Agents** | MCP server, headless or bridged to the open window: open, inspect, set view, section, explode, show and hide, render, export |
| **Share** | PNG/JPEG image, STL, a self-contained WebGL web page, a ZIP package (optional AES-256 password), e-mail, and Windows printing |

**Controls.** `F` fits the view, `H` resets it, `S` selects, `M` measures, `E` explodes, middle-drag rotates, `Ctrl` + middle-drag pans, the wheel zooms, `Esc` clears. `Ctrl+P` prints and `Ctrl+S` saves an image.

> [!NOTE]
> **Native files are read, not authored.** SOLIDWORKS and eDrawings geometry comes from the cached data inside the file, which can be partial or belong to another configuration. Treat measurements from imported meshes as a check. Drawing sheets are images, and Creo and IGES import is partial.

## Built for agents

Every tool an agent gets runs the same code as the window: the same file readers, the same section cuts, explode and visibility, the same renderer and exports. You can run it in two ways.

```powershell
# Headless: no window, only the folders you grant
& ".\RCAD Viewer.exe" --mcp --headless `
  --automation-read-root C:\work\cad --automation-write-root C:\work\out

# Drive the window you are looking at
& ".\RCAD Viewer.exe" --control 7878 --automation-read-root C:\work\cad --automation-write-root C:\work\out
& ".\RCAD Viewer.exe" --mcp --bridge 127.0.0.1:7878
```

Register the headless server with your agent tool as a stdio MCP server, using absolute folders:

```json
{
  "mcpServers": {
    "rcad-viewer": {
      "command": "C:\\Users\\<you>\\AppData\\Local\\Programs\\RCAD Viewer\\RCAD Viewer.exe",
      "args": ["--mcp", "--headless",
               "--automation-read-root", "C:\\work\\cad",
               "--automation-write-root", "C:\\work\\out"]
    }
  }
}
```

An agent opens a file with `doc_open`, reads it with `doc_inspect` and `render_preview`, sets it up with `view_set`, `section_set`, `components_set`, `explode_set` and `layers_set`, and writes PNG, STL, a WebGL page or a BOM with `doc_export`. Bridged to a window, it also gets `ui_inspect` and `ui_screenshot`. It can only open files below the read roots and only write below the write root; leave a root out and that direction is denied. The control channel listens on loopback only and wants a 256-bit token first. Start it with `--mcp` to see the tool list, or ask it `tools/list`.
## Get started

Run `RCAD Viewer.exe`, drag a file onto the window, or use *Open with* on a drawing.

```powershell
cargo run --release                 # build and open the viewer
cargo run --release -- drawing.dwg  # open a file directly
cargo test --release                # unit tests

# Render a file to a 1600x1000 image without opening a window
rcadview --render part.sldprt out.png iso
```

You need stable Rust (edition 2024) and the Windows SDK from Visual Studio Build Tools.

## Downloads

Get the latest build from the [Releases page](https://github.com/RCADLabs/RCAD-Viewer/releases/latest).

| Platform | File |
|----------|------|
| Windows 10 and 11 | `RCAD-Viewer-<version>-windows-x64-setup.exe` installer (per user, no admin rights), or the `-portable.exe` |
| Linux x86-64 | `RCAD-Viewer-<version>-linux-x86_64.tar.gz` (experimental) |
| macOS, Apple silicon | `RCAD-Viewer-<version>-macos-arm64.tar.gz` (experimental) |

The Windows installer is not code-signed yet, so SmartScreen may ask you to choose *More info → Run anyway*. The Linux and macOS builds are plain archives built in CI. Some Windows-only features, such as file-type registration and printing, do not work there yet.

## Under the hood

- [`acadrust`](https://crates.io/crates/acadrust) reads DWG and DXF, imports the mesh formats and renders the display list with `wgpu`.
- [`truck`](https://crates.io/crates/truck-stepio) reads STEP and triangulates its B-rep faces.
- [`cadmpeg`](https://github.com/cadmpeg/cadmpeg) decodes the native SOLIDWORKS, eDrawings, IGES and Creo data.
- [`eframe`/`egui`](https://crates.io/crates/eframe) provides the window and interface.

| File | Purpose |
|------|---------|
| `src/main.rs` | Window, menus, panels, tools, export |
| `src/doc.rs` | Loading, layers, sheets |
| `src/native.rs` | SOLIDWORKS, eDrawings, IGES and Creo readers |
| `src/mesh.rs` | Mesh display: welding, smooth normals, feature edges |
| `src/review.rs` | Clipping, section caps, component placement |
| `src/steps.rs` | Recorded review steps |
| `src/mcp.rs` | MCP server: headless session and bridge |
| `src/automation.rs` | The agent tools and the read and write roots |
| `src/control.rs` | Loopback control channel for the window |
| `src/markup.rs` | Markup shapes, stamps and comments |
| `src/register.rs` | File-type registration for the installer |
| `installer/rcad-viewer.iss` | Inno Setup script |

Toolbar icons are a subset of [Lucide](https://lucide.dev/) (license in `assets/LUCIDE-LICENSE.txt`). The RCAD logo is original.
