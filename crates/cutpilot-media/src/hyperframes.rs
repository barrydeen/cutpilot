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

/// Verify a directory as a safe renderer launch directory: absolute path,
/// owned by the current user on Unix, not writable by group or other, and
/// actually writable by us. Mirrors the checks the upstream `hyperframes`
/// launcher applies before it will use a directory.
#[allow(unused_variables)]
fn verify_private_dir(dir: &Path) -> Result<(), MediaError> {
    if !dir.is_absolute() {
        return Err(MediaError::BadData(format!(
            "launch directory `{}` is not absolute",
            dir.display()
        )));
    }
    if !dir.is_dir() {
        return Err(MediaError::BadData(format!(
            "launch directory `{}` is not a directory",
            dir.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = std::fs::metadata(dir)
            .map_err(|e| MediaError::BadData(format!("launch directory unavailable: {e}")))?;
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        if meta.uid() != unsafe { libc::geteuid() } {
            return Err(MediaError::BadData(
                "launch directory is not owned by the current user".into(),
            ));
        }
        if meta.permissions().mode() & 0o022 != 0 {
            return Err(MediaError::BadData(
                "launch directory is writable by group or other users".into(),
            ));
        }
    }
    // Writability probe: prove we can actually create files there.
    let probe = dir.join(format!(".cutpilot-probe-{}", uuid::Uuid::new_v4()));
    std::fs::write(&probe, b"probe")
        .and_then(|_| std::fs::remove_file(&probe))
        .map_err(|e| MediaError::BadData(format!("launch directory not writable: {e}")))?;
    Ok(())
}

/// Resolve and verify the CutPilot-owned directory the `npx` process starts
/// in. It must never be inside a project (see the module docs), must be an
/// absolute, private (current-user owned, not group/other writable)
/// directory, and there is NO shared-temp fallback: when no verifiable
/// location exists this fails closed rather than launching the renderer from
/// an unchecked directory.
pub fn verified_run_dir() -> Result<PathBuf, MediaError> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed)
                .join("cutpilot")
                .join("hyperframes-run");
            if candidate.is_absolute() {
                candidates.push(candidate);
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed)
                .join(".cache")
                .join("cutpilot")
                .join("hyperframes-run");
            if candidate.is_absolute() {
                candidates.push(candidate);
            }
        }
    }
    let mut last: Option<MediaError> = None;
    for candidate in candidates {
        match std::fs::create_dir_all(&candidate) {
            Ok(()) => match verify_private_dir(&candidate) {
                Ok(()) => return Ok(candidate),
                Err(e) => last = Some(e),
            },
            Err(e) => {
                last = Some(MediaError::BadData(format!(
                    "cannot create launch directory `{}`: {e}",
                    candidate.display()
                )))
            }
        }
    }
    Err(last.unwrap_or_else(|| {
        MediaError::BadData(
            "no verified private launch directory available (set XDG_CACHE_HOME or HOME); \
             refusing to launch the renderer from an unchecked directory"
                .into(),
        )
    }))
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

/// The exact renderer invocation: (launch directory, child env, argv).
/// Pure so tests can assert what would reach the subprocess without
/// executing anything.
pub fn render_invocation(
    dir: &Path,
    transparent: bool,
) -> Result<(PathBuf, Vec<(&'static str, String)>, Vec<String>), MediaError> {
    let run_dir = verified_run_dir()?;
    let out = output_file(dir, transparent);
    let mut argv = render_args(&hyperframes_spec(), transparent);
    // The output path is absolute; the composition directory reaches the CLI
    // via HYPERFRAMES_PLUGIN_CWD so npx resolves the binary from the verified
    // run directory rather than from any project-controlled node_modules.
    argv.push("--output".into());
    argv.push(out.display().to_string());
    let env: Vec<(&'static str, String)> =
        vec![("HYPERFRAMES_PLUGIN_CWD", dir.display().to_string())];
    Ok((run_dir, env, argv))
}

/// Render a composition synchronously with cancellation support.
pub fn render(
    dir: &Path,
    transparent: bool,
    cancel: Arc<AtomicBool>,
) -> Result<PathBuf, MediaError> {
    let (run_dir, env, args) = render_invocation(dir, transparent)?;
    process::run_in_dir_with_env("npx", &args, &run_dir, &env, cancel)?;
    let out = output_file(dir, transparent);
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
    fn verified_run_dir_env_matrix() {
        // Env vars are process-global: this test serially walks the matrix and
        // must stay the only env-mutating test in the binary.
        use std::sync::Mutex;
        static ENV_LOCK: Mutex<()> = Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap();
        let saved_xdg = std::env::var("XDG_CACHE_HOME").ok();
        let saved_home = std::env::var("HOME").ok();

        let tmp = std::env::temp_dir().join(format!("op-hf-env-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();

        // 1. Relative XDG_CACHE_HOME is ignored (must be absolute); the
        //    absolute HOME fallback verifies.
        std::env::set_var("XDG_CACHE_HOME", "relative-cache");
        std::env::set_var("HOME", tmp.join("home"));
        let dir = verified_run_dir().expect("absolute HOME fallback should verify");
        assert!(dir.is_absolute());
        assert!(dir.starts_with(tmp.join("home").join(".cache")));

        // 2. No configured cache or home at all: fail closed — never /tmp.
        std::env::remove_var("XDG_CACHE_HOME");
        std::env::remove_var("HOME");
        let err = verified_run_dir().unwrap_err();
        assert!(err
            .to_string()
            .contains("no verified private launch directory"));

        // 3. A launch directory writable by other users fails verification...
        std::env::set_var("XDG_CACHE_HOME", &tmp);
        let loose = tmp.join("cutpilot").join("hyperframes-run");
        std::fs::create_dir_all(&loose).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o777)).unwrap();
            let err = verified_run_dir().unwrap_err();
            assert!(err.to_string().contains("writable by group or other"));
        }

        // 4. ...and tightening it to 0700 lets verification pass.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o700)).unwrap();
            let dir = verified_run_dir().expect("0700 dir owned by current user must verify");
            assert_eq!(dir, loose);
        }

        // Restore caller environment.
        match saved_xdg {
            Some(v) => std::env::set_var("XDG_CACHE_HOME", v),
            None => std::env::remove_var("XDG_CACHE_HOME"),
        }
        match saved_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn render_invocation_assembles_the_exact_subprocess_call() {
        // Asserts what would reach the subprocess without executing anything.
        let tmp = std::env::temp_dir().join(format!("op-hf-inv-{}", uuid::Uuid::new_v4()));
        let comp = tmp.join("proj").join("hyperframes").join("intro");
        std::fs::create_dir_all(&comp).unwrap();

        let (run_dir, env, argv) = render_invocation(&comp, true).expect("invocation assembles");

        // Launch directory is never the composition dir or anywhere inside it.
        assert!(!run_dir.starts_with(&comp));
        assert!(run_dir.is_absolute());

        // The composition dir reaches the CLI via the env var only.
        assert_eq!(
            env.iter()
                .find(|(k, _)| *k == "HYPERFRAMES_PLUGIN_CWD")
                .map(|(_, v)| v.as_str()),
            Some(comp.display().to_string().as_str())
        );

        // argv: pinned spec, no shell, absolute --output inside the composition.
        assert_eq!(argv[0], "--yes");
        assert_eq!(argv[1], DEFAULT_HYPERFRAMES_SPEC);
        assert_eq!(argv[2], "render");
        let out_idx = argv.iter().position(|a| a == "--output").unwrap();
        let out = std::path::PathBuf::from(&argv[out_idx + 1]);
        assert!(out.is_absolute());
        assert_eq!(out, output_file(&comp, true));
        assert!(argv.contains(&"mov".to_string()));

        let _ = std::fs::remove_dir_all(&tmp);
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
