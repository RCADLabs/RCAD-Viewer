//! Per-user Windows file associations (no admin rights). Used by the installer
//! (`--register` / `--unregister`) and by File → Set as default CAD viewer.
use anyhow::{Context, Result, bail};
use std::{os::windows::process::CommandExt, path::Path, process::Command};

/// Formats the viewer can open itself. RCAD Modeler files are left to the Modeler.
pub const EXTENSIONS: &[&str] = &[
    "dwg", "dxf", "step", "stp", "stl", "obj", "gltf", "glb", "fbx", "dae", "sldprt", "sldasm",
    "slddrw", "eprt", "easm", "edrw", "igs", "iges",
];
const PROG_ID: &str = "RCAD.Viewer.CAD";
const CLASSES: &str = r"HKCU\Software\Classes";
const APP_KEY: &str = r"HKCU\Software\RCAD\Viewer";
const CAPS: &str = r"HKCU\Software\RCAD\Viewer\Capabilities";
const REGISTERED: &str = r"HKCU\Software\RegisteredApplications";
const NO_WINDOW: u32 = 0x0800_0000;

fn reg(args: &[&str]) -> Result<String> {
    let out = Command::new("reg")
        .args(args)
        .creation_flags(NO_WINDOW)
        .output()
        .context("could not run reg.exe")?;
    if !out.status.success() {
        bail!(
            "reg {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Set a string value; an empty `name` sets the key's default value.
fn set(key: &str, name: &str, data: &str) -> Result<()> {
    let mut args = vec!["add", key];
    if name.is_empty() {
        args.push("/ve");
    } else {
        args.extend(["/v", name]);
    }
    args.extend(["/t", "REG_SZ", "/d", data, "/f"]);
    reg(&args).map(drop)
}

/// True when something already owns the extension's default.
fn has_default(ext: &str) -> bool {
    reg(&["query", &format!(r"HKCR\.{ext}"), "/ve"])
        .map(|s| {
            s.lines().any(|l| {
                l.contains("REG_SZ")
                    && l.split("REG_SZ")
                        .nth(1)
                        .is_some_and(|d| !d.trim().is_empty())
            })
        })
        .unwrap_or(false)
}

/// Register `exe`. Returns how many extensions had no owner and now open here.
/// Windows 10 and 11 keep the user's explicit choice protected, so any extension
/// already assigned to another program is only added to its "Open with" list.
pub fn register(exe: &Path) -> Result<usize> {
    let exe_s = exe.to_str().context("the program path is not valid text")?;
    let file = exe
        .file_name()
        .and_then(|n| n.to_str())
        .context("no file name")?;
    let command = format!("\"{exe_s}\" \"%1\"");
    let icon = format!("\"{exe_s}\",0");

    let prog = format!(r"{CLASSES}\{PROG_ID}");
    set(&prog, "", "CAD drawing or model")?;
    set(&format!(r"{prog}\DefaultIcon"), "", &icon)?;
    set(&format!(r"{prog}\shell\open\command"), "", &command)?;

    let app = format!(r"{CLASSES}\Applications\{file}");
    set(&app, "FriendlyAppName", "RCAD Viewer")?;
    set(&format!(r"{app}\DefaultIcon"), "", &icon)?;
    set(&format!(r"{app}\shell\open\command"), "", &command)?;

    set(CAPS, "ApplicationName", "RCAD Viewer")?;
    set(
        CAPS,
        "ApplicationDescription",
        "View CAD drawings and 3D models",
    )?;
    set(CAPS, "ApplicationIcon", &icon)?;
    set(
        REGISTERED,
        "RCAD Viewer",
        r"Software\RCAD\Viewer\Capabilities",
    )?;

    let mut claimed = 0;
    for ext in EXTENSIONS {
        let dotted = format!(".{ext}");
        reg(&[
            "add",
            &format!(r"{CLASSES}\{dotted}\OpenWithProgids"),
            "/v",
            PROG_ID,
            "/t",
            "REG_NONE",
            "/f",
        ])?;
        set(&format!(r"{app}\SupportedTypes"), &dotted, "")?;
        set(&format!(r"{CAPS}\FileAssociations"), &dotted, PROG_ID)?;
        if !has_default(ext) {
            set(&format!(r"{CLASSES}\{dotted}"), "", PROG_ID)?;
            claimed += 1;
        }
    }
    Ok(claimed)
}

pub fn register_current() -> Result<usize> {
    register(&std::env::current_exe()?)
}

/// Remove everything `register` wrote. Missing keys are fine.
pub fn unregister() {
    let file = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "RCAD Viewer.exe".into());
    for ext in EXTENSIONS {
        let key = format!(r"{CLASSES}\.{ext}");
        reg(&[
            "delete",
            &format!(r"{key}\OpenWithProgids"),
            "/v",
            PROG_ID,
            "/f",
        ])
        .ok();
        let ours = reg(&["query", &key, "/ve"]).is_ok_and(|s| s.contains(PROG_ID));
        if ours {
            reg(&["delete", &key, "/ve", "/f"]).ok();
        }
    }
    reg(&["delete", &format!(r"{CLASSES}\{PROG_ID}"), "/f"]).ok();
    reg(&["delete", &format!(r"{CLASSES}\Applications\{file}"), "/f"]).ok();
    reg(&["delete", REGISTERED, "/v", "RCAD Viewer", "/f"]).ok();
    reg(&["delete", APP_KEY, "/f"]).ok();
}

/// Open the Windows page where the user confirms default apps.
pub fn open_default_apps() {
    Command::new("explorer")
        .arg("ms-settings:defaultapps")
        .creation_flags(NO_WINDOW)
        .spawn()
        .ok();
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_extension_is_one_the_viewer_opens() {
        let mut seen = std::collections::HashSet::new();
        for e in super::EXTENSIONS {
            assert!(seen.insert(e), "{e} listed twice");
            assert!(
                crate::doc::supported(std::path::Path::new(&format!("a.{e}"))),
                "{e}"
            );
        }
    }
}
