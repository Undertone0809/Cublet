use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub const REFERENCE: &str = include_str!("../../skills/cublet/references/mcp-tools.md");

pub const GUIDE: &str = include_str!("../../skills/cublet/SKILL.md");

// Shared by the CLI and MCP worker reloader. Callers canonicalize the executable first.
pub(crate) fn bundled_resources(executable: &Path) -> Option<&Path> {
    let bin = executable.parent()?;
    let resources = bin.parent()?;
    (resources.ends_with("Contents/Resources")
        && bin.ends_with("bin")
        && matches!(
            executable.file_name()?.to_str()?,
            "cublet-cleaner" | "codex-core"
        ))
    .then_some(resources)
}

pub fn installed_skill_path() -> Result<PathBuf, String> {
    let executable = std::env::current_exe()
        .map_err(|error| format!("Cannot locate the running executable: {error}"))?;
    skill_path_for_executable(&executable)
}

fn skill_path_for_executable(executable: &Path) -> Result<PathBuf, String> {
    let executable = executable
        .canonicalize()
        .map_err(|error| format!("Cannot resolve the running executable: {error}"))?;
    let skill = if let Some(resources) = bundled_resources(&executable) {
        resources.join("skills/cublet")
    } else if executable.ends_with("bin/cublet-cleaner") || executable.ends_with("bin/codex-core") {
        executable
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("share/cublet/skills/cublet")
    } else {
        return Err("No packaged Skill path for a detached binary. Use --install-skill.".into());
    };
    if skill
        .canonicalize()
        .map_err(|error| format!("Cannot resolve the bundled Skill directory: {error}"))?
        != skill
    {
        return Err("Bundled Skill directory must not be redirected by a symlink".into());
    }
    let guide = skill.join("SKILL.md");
    let meta = fs::symlink_metadata(&guide)
        .map_err(|error| format!("Cannot locate bundled SKILL.md: {error}"))?;
    if !meta.is_file() {
        return Err("Bundled SKILL.md must be a regular file, not a symlink".into());
    }
    if meta.len() != GUIDE.len() as u64
        || fs::read(&guide).map_err(|error| format!("Cannot read bundled SKILL.md: {error}"))?
            != GUIDE.as_bytes()
    {
        return Err("Bundled SKILL.md does not match the guide embedded in this binary".into());
    }
    let reference = skill.join("references/mcp-tools.md");
    if reference.canonicalize().ok().as_ref() != Some(&reference)
        || !fs::symlink_metadata(&reference)
            .is_ok_and(|m| m.is_file() && m.len() == REFERENCE.len() as u64)
        || fs::read(&reference).ok().as_deref() != Some(REFERENCE.as_bytes())
    {
        return Err("Skill reference is missing, redirected or does not match this binary".into());
    }
    Ok(skill)
}

pub fn guide_with_version() -> String {
    let separator = if GUIDE.ends_with('\n') { "\n" } else { "\n\n" };
    format!(
        "[cublet:skill] version {}\n\n{GUIDE}{separator}[cublet:skill] end of guide",
        crate::mcp::server_version(),
    )
}

fn managed(path: &Path) -> bool {
    let guide = path.join("SKILL.md");
    let Ok(file) = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(guide)
    else {
        return false;
    };
    if !file
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= 1024 * 1024)
    {
        return false;
    }
    let mut text = String::new();
    if file
        .take(1024 * 1024 + 1)
        .read_to_string(&mut text)
        .is_err()
    {
        return false;
    }
    let mut lines = text.lines();
    if lines.next() != Some("---") {
        return false;
    }
    let mut marker = false;
    for line in lines {
        if line == "---" {
            return marker;
        }
        if let Some(value) = line.trim().strip_prefix("managed_by:") {
            marker = matches!(value.trim(), r#""cublet-app""# | r#""cublet-cleaner""#);
        }
    }
    false
}

fn check_target(path: &Path, force: bool) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.to_string()),
        Ok(m) if force || ((m.is_dir() || m.is_symlink()) && managed(path)) => Ok(true),
        Ok(_) => Err(format!(
            "Unmanaged Skill at {}. Use --force to replace it.",
            path.display()
        )),
    }
}

// Publish both files in one filesystem operation. Never write through a
// desktop-managed link or follow an existing references/ symlink.
fn publish(from: &Path, to: &Path, replace: bool) -> io::Result<()> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::os::unix::ffi::OsStrExt;
        let from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
        let to = std::ffi::CString::new(to.as_os_str().as_bytes())?;
        #[cfg(target_os = "macos")]
        let status = unsafe {
            libc::renamex_np(
                from.as_ptr(),
                to.as_ptr(),
                if replace {
                    libc::RENAME_SWAP
                } else {
                    libc::RENAME_EXCL
                },
            )
        };
        #[cfg(target_os = "linux")]
        let status = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                if replace {
                    libc::RENAME_EXCHANGE
                } else {
                    libc::RENAME_NOREPLACE
                },
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (from, to, replace);
        Err(io::Error::other("Atomic Skill installation unavailable"))
    }
}

// Do not discard custom files that happen to share a managed Skill folder.
fn contains_only_skill_files(root: &Path) -> bool {
    walkdir::WalkDir::new(root)
        .min_depth(1)
        .into_iter()
        .all(|entry| {
            let Ok(entry) = entry else { return false };
            match entry.path().strip_prefix(root).ok().and_then(Path::to_str) {
                Some("SKILL.md" | "references/mcp-tools.md") => entry.file_type().is_file(),
                Some("references") => entry.file_type().is_dir(),
                _ => false,
            }
        })
}

pub fn install_skill(target: &str, force: bool) -> Result<Vec<PathBuf>, String> {
    let names = match target {
        "all" => vec!["agents", "codex", "claude"],
        "agents" | "codex" | "claude" => vec![target],
        _ => return Err("Expected --target all|agents|codex|claude".into()),
    };
    let home = dirs::home_dir()
        .ok_or("Cannot locate home directory")?
        .canonicalize()
        .map_err(|e| e.to_string())?;
    let mut targets = vec![];
    for name in names {
        let parent = home.join(format!(".{name}/skills"));
        for dir in [parent.parent().unwrap(), parent.as_path()] {
            match fs::symlink_metadata(dir) {
                Ok(m) if m.is_dir() => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                _ => {
                    return Err(format!(
                        "Expected a regular Skill parent directory at {}",
                        dir.display()
                    ))
                }
            }
        }
        let path = parent.join("cublet");
        check_target(&path, force)?;
        targets.push(path);
    }
    for path in &targets {
        let parent = path.parent().unwrap();
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        if parent.canonicalize().map_err(|e| e.to_string())? != parent {
            return Err("Skill directory redirected".into());
        }
        // Keep existing desktop auto-update links intact when they already
        // deliver this version of the two embedded files.
        if path.is_symlink()
            && ["SKILL.md", "references/mcp-tools.md"]
                .into_iter()
                .zip([GUIDE, REFERENCE])
                .all(|(rel, expected)| {
                    let p = path.join(rel);
                    fs::symlink_metadata(&p)
                        .is_ok_and(|m| m.is_file() && m.len() == expected.len() as u64)
                        && fs::read(p).ok().as_deref() == Some(expected.as_bytes())
                })
        {
            continue;
        }
        let stage = parent.join(format!(
            ".cublet-{}",
            crate::cleanup_disposition::nonce().map_err(|e| e.to_string())?
        ));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&stage)
            .map_err(|e| e.to_string())?;
        let write = || -> io::Result<()> {
            fs::create_dir(stage.join("references"))?;
            fs::write(stage.join("SKILL.md"), GUIDE)?;
            fs::write(stage.join("references/mcp-tools.md"), REFERENCE)?;
            let replace = check_target(path, force).map_err(io::Error::other)?;
            publish(&stage, path, replace)
        };
        let result = write();
        if let Ok(m) = fs::symlink_metadata(&stage) {
            let cleanup = if m.is_dir() {
                if contains_only_skill_files(&stage) {
                    fs::remove_dir_all(&stage)
                } else {
                    eprintln!(
                        "Previous Skill with additional files retained at {}",
                        stage.display()
                    );
                    Ok(())
                }
            } else {
                fs::remove_file(&stage)
            };
            cleanup.map_err(|e| format!("Cannot clean up {}: {e}", stage.display()))?;
        }
        result.map_err(|e| format!("Cannot install {}: {e}", path.display()))?;
    }
    Ok(targets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            loop {
                let root = std::env::temp_dir().join(format!(
                    "cublet-skill-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                match fs::create_dir(&root) {
                    Ok(()) => return Self(root),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("Cannot create test fixture: {error}"),
                }
            }
        }

        fn bundle(&self, payload: &str) -> (PathBuf, PathBuf) {
            let resources = self.0.join("Cublet.app/Contents/Resources");
            let bin = resources.join("bin");
            let skill = resources.join("skills/cublet");
            fs::create_dir_all(&bin).unwrap();
            fs::create_dir_all(&skill).unwrap();
            fs::write(skill.join("SKILL.md"), payload).unwrap();
            fs::create_dir(skill.join("references")).unwrap();
            fs::write(skill.join("references/mcp-tools.md"), REFERENCE).unwrap();
            (bin, skill)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn embedded_guide_has_markers_and_version_banner() {
        assert!(GUIDE.starts_with("---\nname: cublet\n"));
        let output = guide_with_version();
        assert!(output.starts_with(&format!(
            "[cublet:skill] version {}\n\n---",
            crate::mcp::server_version()
        )));
        assert!(output.ends_with("\n\n[cublet:skill] end of guide"));
    }

    #[test]
    fn accepts_both_bundled_sidecar_names() {
        let fixture = Fixture::new();
        let (bin, skill) = fixture.bundle(GUIDE);
        for name in ["codex-core", "cublet-cleaner"] {
            let binary = bin.join(name);
            fs::write(&binary, "").unwrap();
            assert_eq!(
                skill_path_for_executable(&binary).unwrap(),
                skill.canonicalize().unwrap()
            );
        }
    }

    #[test]
    fn rejects_detached_executable() {
        let fixture = Fixture::new();
        let binary = fixture.0.join("codex-core");
        fs::write(&binary, "").unwrap();
        assert!(skill_path_for_executable(&binary)
            .unwrap_err()
            .contains("detached binary"));
    }

    #[test]
    fn rejects_mismatched_missing_and_symlinked_guide() {
        let fixture = Fixture::new();
        let (bin, skill) = fixture.bundle("another guide");
        let binary = bin.join("codex-core");
        fs::write(&binary, "").unwrap();
        assert!(skill_path_for_executable(&binary)
            .unwrap_err()
            .contains("does not match"));
        let guide = skill.join("SKILL.md");
        fs::remove_file(&guide).unwrap();
        assert!(skill_path_for_executable(&binary)
            .unwrap_err()
            .contains("Cannot locate bundled SKILL.md"));
        #[cfg(unix)]
        {
            let outside = fixture.0.join("SKILL.md");
            fs::write(&outside, GUIDE).unwrap();
            std::os::unix::fs::symlink(outside, guide).unwrap();
            assert!(skill_path_for_executable(&binary)
                .unwrap_err()
                .contains("not a symlink"));
        }
    }
}
