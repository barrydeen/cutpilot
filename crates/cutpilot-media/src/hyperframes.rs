//! HyperFrames sidecar orchestration.
//!
//! CutPilot stores each generated composition as a managed directory inside
//! the project (`hyperframes/<name>/index.html`) and renders it with the
//! `hyperframes` CLI (`npx`). Transparent compositions render to ProRes 4444
//! MOV so overlays keep their alpha; opaque ones render to MP4 for the base
//! track. Rendering is asynchronous and cached — Chromium is never on the
//! preview or export frame path.
//!
//! Security notes: the `npx` process is deliberately started in a CutPilot-
//! owned cache directory, never inside the project, so npm cannot resolve a
//! `hyperframes` binary from attacker-controlled `node_modules` shipped in a
//! downloaded project (the same pattern the HyperFrames plugin launcher uses
//! via `HYPERFRAMES_PLUGIN_CWD`). The package spec is pinned; the composition
//! directory is passed to the CLI through `HYPERFRAMES_PLUGIN_CWD`.

use crate::{process, MediaError};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// Default pinned HyperFrames npm spec. Pinning stops a compromised or
/// bumped upstream release from silently changing the code that runs on
/// render; `CUTPILOT_HYPERFRAMES_SPEC` overrides for testing/forward
/// maintenance.
pub const DEFAULT_HYPERFRAMES_SPEC: &str = "hyperframes@0.10.15";

/// Resolve the npm package spec to render with (pinned by default).
pub fn hyperframes_spec() -> String {
    std::env::var("CUTPILOT_HYPERFRAMES_SPEC")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_HYPERFRAMES_SPEC.to_string())
}

/// CutPilot-owned directory the `npx` process starts in. It must never be
/// inside a project (see the module docs); user-level caches are same-user
/// private, unlike the world-writable temp dir.
pub fn safe_run_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("cutpilot").join("hyperframes-run");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed)
                .join(".cache")
                .join("cutpilot")
                .join("hyperframes-run");
        }
    }
    std::env::temp_dir().join("cutpilot-hyperframes-run")
}

/// Where CutPilot keeps managed compositions inside a project directory.
pub fn compositions_dir(project_dir: &Path) -> PathBuf {
    project_dir.join("hyperframes")
}

/// Slugify a composition name into a directory-safe id.
pub fn slug(name: &str) -> String {
    let mut out = String::new();
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else if ch == ' ' {
            out.push('-');
        }
    }
    if out.is_empty() {
        out.push_str("clip");
    }
    out.truncate(64);
    out
}

/// Write a composition into its managed directory. Returns the directory.
pub fn scaffold_composition(
    project_dir: &Path,
    name: &str,
    html: &str,
) -> Result<PathBuf, MediaError> {
    let dir = compositions_dir(project_dir).join(slug(name));
    std::fs::create_dir_all(&dir)?;
    let index = dir.join("index.html");
    if let Ok(meta) = std::fs::symlink_metadata(&index) {
        if meta.file_type().is_symlink() {
            return Err(MediaError::BadData(
                "refusing to write HyperFrames index.html through a symlink".into(),
            ));
        }
    }
    std::fs::write(&index, html)?;
    Ok(dir)
}

/// Output file for a composition render.
pub fn output_file(dir: &Path, transparent: bool) -> PathBuf {
    if transparent {
        dir.join("render.mov")
    } else {
        dir.join("render.mp4")
    }
}

/// Build the `npx hyperframes render` argv for a composition.
pub fn render_args(spec: &str, transparent: bool) -> Vec<String> {
    let mut args: Vec<String> = vec!["--yes".into(), spec.to_string(), "render".into()];
    if transparent {
        args.push("--format".into());
        args.push("mov".into());
    } else {
        args.push("--format".into());
        args.push("mp4".into());
    }
    args
}

/// Render a composition synchronously with cancellation support.
pub fn render(
    dir: &Path,
    transparent: bool,
    cancel: Arc<AtomicBool>,
) -> Result<PathBuf, MediaError> {
    let run_dir = safe_run_dir();
    std::fs::create_dir_all(&run_dir)?;
    let args = render_args(&hyperframes_spec(), transparent);
    // The output path is absolute; the composition directory reaches the CLI
    // via HYPERFRAMES_PLUGIN_CWD so npx resolves the binary from the safe run
    // directory rather than from any project-controlled node_modules.
    let out = output_file(dir, transparent);
    let mut args = args;
    args.push("--output".into());
    args.push(out.display().to_string());
    process::run_in_dir_with_env(
        "npx",
        &args,
        &run_dir,
        &[("HYPERFRAMES_PLUGIN_CWD", dir.display().to_string())],
        cancel,
    )?;
    if !out.is_file() {
        return Err(MediaError::Ffmpeg {
            message: format!(
                "hyperframes reported success but `{}` is missing",
                out.display()
            ),
        });
    }
    Ok(out)
}

/// Check whether the sidecar can run on this machine.
pub fn sidecar_available() -> bool {
    std::process::Command::new("npx")
        .arg("--version")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_sanitizes() {
        assert_eq!(slug("My Cool Intro!"), "my-cool-intro");
        assert_eq!(slug("!!!"), "clip");
        assert_eq!(slug("a_b-1"), "a_b-1");
    }

    #[test]
    fn render_args_pin_the_package_and_skip_output_path() {
        let transparent = render_args("hyperframes@0.10.15", true);
        assert_eq!(transparent[1], "hyperframes@0.10.15");
        assert!(transparent.iter().any(|a| a == "--format"));
        // The composition dir must reach the CLI via HYPERFRAMES_PLUGIN_CWD,
        // never as the npx working directory; --output is appended by render().
        assert!(!transparent.iter().any(|a| a.contains("--output")));
        let opaque = render_args("hyperframes@0.10.15", false);
        assert!(opaque.iter().any(|a| a == "mp4"));
    }

    #[test]
    fn safe_run_dir_is_never_the_system_temp_root() {
        let dir = safe_run_dir();
        let in_temp = std::env::var("XDG_CACHE_HOME").is_err()
            && std::env::var("HOME").is_err()
            && dir == std::env::temp_dir().join("cutpilot-hyperframes-run");
        if !in_temp {
            assert!(!dir.starts_with(std::env::temp_dir()));
        }
        assert!(dir.file_name().is_some());
    }

    #[test]
    fn scaffold_writes_index() {
        let tmp = std::env::temp_dir().join(format!("op-hf-{}", uuid::Uuid::new_v4()));
        let dir = scaffold_composition(&tmp, "Intro Screen", "<div>hi</div>").unwrap();
        let html = std::fs::read_to_string(dir.join("index.html")).unwrap();
        assert_eq!(html, "<div>hi</div>");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
