use std::fs;
use std::path::{Path, PathBuf};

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
    let resources = bundled_resources(&executable)
        .ok_or("No bundled Skill path for a detached binary. Run the sidecar inside Cublet.app.")?;
    let skill = resources.join("skills/cublet");
    if skill
        .canonicalize()
        .map_err(|error| format!("Cannot resolve the bundled Skill directory: {error}"))?
        != skill
    {
        return Err("Bundled Skill directory must not be redirected by a symlink".into());
    }
    let guide = skill.join("SKILL.md");
    if !fs::symlink_metadata(&guide)
        .map_err(|error| format!("Cannot locate bundled SKILL.md: {error}"))?
        .is_file()
    {
        return Err("Bundled SKILL.md must be a regular file, not a symlink".into());
    }
    if fs::read(&guide).map_err(|error| format!("Cannot read bundled SKILL.md: {error}"))?
        != GUIDE.as_bytes()
    {
        return Err("Bundled SKILL.md does not match the guide embedded in this binary".into());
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
