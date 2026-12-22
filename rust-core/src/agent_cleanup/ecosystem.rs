//! Strict cache suffix allowlist. Finish a descriptor-only inventory before
//! unlinking anything, then check every planned identity again at mutation.
use super::*;
use std::ffi::OsString;

pub(super) const ROOTS: &[(&str, &str, &[&str])] = &[
    (
        "xcode_derived_data",
        "Library/Developer/Xcode/DerivedData",
        &[
            "Xcode",
            "xcodebuild",
            "swift-frontend",
            "IBDesignablesAgent",
        ],
    ),
    ("homebrew_cache", "Library/Caches/Homebrew", &["brew"]),
    ("cargo_cache", ".cargo/registry/cache", &["cargo", "rustc"]),
    ("npm_cache", ".npm/_cacache", &["npm"]),
    ("npm_cache", "Library/Caches/npm", &["npm"]),
    ("pnpm_cache", "Library/pnpm/store", &["pnpm"]),
    ("pnpm_cache", "Library/Caches/pnpm", &["pnpm"]),
    ("yarn_cache", "Library/Caches/Yarn", &["yarn"]),
    ("bun_cache", ".bun/install/cache", &["bun"]),
    ("pip_cache", "Library/Caches/pip", &["pip", "pip3"]),
    ("uv_cache", "Library/Caches/uv", &["uv"]),
    ("cocoapods_cache", "Library/Caches/CocoaPods", &["pod"]),
    ("gradle_cache", ".gradle/caches", &["gradle"]),
];

// Apply the same APFS alias exclusions to explicit targets and descendants.
fn excluded_name(kind: &str, name: &OsStr) -> bool {
    name.eq_ignore_ascii_case(".git")
        || (kind == "xcode_derived_data"
            && (name.eq_ignore_ascii_case("Archives")
                || name.eq_ignore_ascii_case("CoreSimulator")))
}

pub(super) fn provider(path: &Path) -> Option<&'static str> {
    ROOTS
        .iter()
        .find(|(kind, suffix, _)| {
            path.ends_with(suffix)
                || (*kind == "xcode_derived_data"
                    && path.parent().is_some_and(|p| p.ends_with(suffix))
                    && path
                        .file_name()
                        .is_some_and(|name| !excluded_name(kind, name)))
        })
        .map(|r| r.0)
}

fn numeric_version(version: &str) -> bool {
    version
        .split('.')
        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

fn pip_entry(name: &str) -> bool {
    name.strip_prefix("pip").is_some_and(|suffix| {
        suffix.is_empty() || numeric_version(suffix.strip_prefix('-').unwrap_or(suffix))
    })
}

fn interpreter(name: &str) -> Option<&'static str> {
    match name {
        "python" | "Python" => Some("python"),
        _ if name.strip_prefix("python").is_some_and(numeric_version) => Some("python"),
        "node" => Some("node"),
        "ruby" => Some("ruby"),
        "java" => Some("java"),
        _ => None,
    }
}

// Stop at the interpreter's entry point. Later arguments may be arbitrary
// prompts or filenames and do not identify the running package manager.
fn hosted_tool<'a>(host: &str, mut args: impl Iterator<Item = &'a str>) -> Option<&'static str> {
    let mut options = true;
    while let Some(arg) = args.next() {
        if options && arg.starts_with('-') {
            match (host, arg) {
                ("python", "-m") => return (args.next()? == "pip").then_some("pip"),
                ("python", "-mpip") => return Some("pip"),
                ("python", "-c")
                | ("node", "-e" | "--eval" | "-p" | "--print")
                | ("ruby", "-e")
                | (_, "-") => return None,
                ("python", "-W" | "-X")
                | ("node", "-r" | "--require" | "--loader" | "--import")
                | ("ruby", "-I" | "-r")
                | (
                    "java",
                    "-cp" | "-classpath" | "--class-path" | "--module-path" | "--add-opens"
                    | "--add-exports",
                ) => {
                    args.next()?;
                }
                (_, "--") => options = false,
                _ => {}
            }
            continue;
        }
        let name = Path::new(arg).file_name()?.to_str()?;
        return match (host, name) {
            ("python", _) if pip_entry(name) => Some("pip"),
            ("node", "npm" | "npm-cli.js") => Some("npm"),
            ("node", "pnpm" | "pnpm.cjs") => Some("pnpm"),
            ("node", "yarn" | "yarn.js") => Some("yarn"),
            ("ruby", "pod" | "cocoapods") => Some("pod"),
            ("ruby", "brew.rb") => Some("brew"),
            ("ruby", "brew") if Path::new(arg).ends_with("Homebrew/brew") => Some("brew"),
            ("java", "gradle-wrapper.jar" | "GradleDaemon" | "GradleWrapperMain") => Some("gradle"),
            ("java", _)
                if arg.starts_with("org.gradle.")
                    || arg.ends_with(".GradleDaemon")
                    || arg.ends_with(".GradleWrapperMain") =>
            {
                Some("gradle")
            }
            _ => None,
        };
    }
    None
}

#[cfg(test)]
thread_local! {static TEST_PROCESSES:std::cell::RefCell<Option<Result<Vec<OsString>,String>>>=const {std::cell::RefCell::new(None)};}
fn processes() -> Result<Vec<OsString>, String> {
    #[cfg(test)]
    if let Some(result) = TEST_PROCESSES.with(|p| p.borrow().clone()) {
        return result;
    }
    let mut ps = ps_command()?;
    // Darwin comm can contain spaces. Keep it last and read only interpreter
    // argv via KERN_PROCARGS2. Trusted fixture programs supply uid + command.
    let fields = "uid=,args=";
    #[cfg(target_os = "macos")]
    let fields = if ps.get_program() == "/bin/ps" {
        "uid=,pid=,comm="
    } else {
        fields
    };
    let output = bounded_output(ps.args(["-axww", "-o", fields]), Duration::from_secs(3))?;
    if !output.status.success() || !output.stderr.is_empty() {
        return Err("Process inspection unavailable".into());
    }
    let uid = unsafe { libc::getuid() };
    let mut names = vec![];
    for line in std::str::from_utf8(&output.stdout)
        .map_err(|e| e.to_string())?
        .lines()
    {
        let (owner, path) = line
            .trim_start()
            .split_once(char::is_whitespace)
            .ok_or("Incomplete process inventory")?;
        if owner.parse::<u32>().map_err(|e| e.to_string())? == uid {
            #[cfg(target_os = "macos")]
            if fields == "uid=,pid=,comm=" {
                let (pid, command) = path
                    .trim()
                    .split_once(char::is_whitespace)
                    .ok_or("Missing process name")?;
                let name = Path::new(command.trim())
                    .file_name()
                    .ok_or("Missing process name")?;
                names.push(name.to_owned());
                if let Some(host) = name.to_str().and_then(interpreter) {
                    let argv = process_refs::interpreter_argv(
                        pid.parse().map_err(|_| "Invalid interpreter PID")?,
                    )?;
                    let words: Vec<_> = argv.iter().map(|s| s.to_string_lossy()).collect();
                    if let Some(tool) = hosted_tool(host, words.iter().skip(1).map(|w| w.as_ref()))
                    {
                        names.push(tool.into());
                    }
                }
                continue;
            }
            let mut args = path.split_whitespace();
            let name = Path::new(args.next().ok_or("Missing command")?)
                .file_name()
                .ok_or("Missing process name")?;
            names.push(name.to_owned());
            if let Some(tool) = name
                .to_str()
                .and_then(interpreter)
                .and_then(|host| hosted_tool(host, args))
            {
                names.push(tool.into());
            }
        }
    }
    if names.is_empty() {
        return Err("Empty process inventory".into());
    }
    Ok(names)
}

#[derive(Default)]
pub(super) struct Guard(Option<(Instant, Result<Vec<OsString>, String>)>);
#[cfg(test)]
thread_local! {
    pub(super) static MOCK_OPEN_PATHS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static BATCH_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Guard {
    pub(super) fn check_root(&mut self, kind: &str, path: &Path) -> Result<(), GuardFailure> {
        #[cfg(test)]
        if MOCK_OPEN_PATHS.get() {
            return self.check(kind);
        }
        super::check_open_paths(path)?;
        self.check(kind)
    }

    pub(super) fn check(&mut self, kind: &str) -> Result<(), GuardFailure> {
        if self
            .0
            .as_ref()
            .is_none_or(|(t, _)| t.elapsed() >= GUARD_INTERVAL)
        {
            self.0 = Some((Instant::now(), processes()));
        }
        let names = self.0.as_ref().unwrap().1.as_ref().map_err(Clone::clone)?;
        let (_, _, tools) = ROOTS.iter().find(|r| r.0 == kind).ok_or("Unknown cache")?;
        if let Some(name) = names.iter().find(|n| {
            n.to_str()
                .is_some_and(|s| tools.contains(&s) || (kind == "pip_cache" && pip_entry(s)))
        }) {
            return Err(GuardFailure {
                disposition: GuardDisposition::ObservedActive,
                message: format!("{} is running", name.to_string_lossy()),
            });
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
pub(super) struct Counts {
    pub files: u64,
    pub dirs: u64,
    pub alloc: u64,
    pub logical: u64,
}

struct Node {
    name: OsString,
    identity: Identity,
    alloc: u64,
    directory: Option<Directory>,
}

struct Directory {
    children: Vec<Node>,
    // A retained descendant keeps every directory along its path in place.
    retained: bool,
}
// Keep exact counts even when a large DerivedData tree would overflow MCP.
#[derive(Default)]
pub(super) struct SkippedProjects {
    pub count: u64,
    pub samples: Vec<(OsString, &'static str)>,
}
impl SkippedProjects {
    fn record(&mut self, name: OsString, reason: &'static str) {
        self.count += 1;
        if self.samples.len() < MAX_ISSUES {
            self.samples.push((name, reason));
        }
    }
}

pub(super) struct Inventory {
    pub skipped: SkippedProjects,
    root: PathBuf,
    kind: &'static str,
    tree: Node,
    tracked: git::Tracked,
    pub counts: Counts,
}

impl Inventory {
    pub(super) fn matches(&self, handle: &File) -> Result<bool, String> {
        Ok(self.tree.identity.same_object(&Identity::metadata(
            &handle.metadata().map_err(|e| e.to_string())?,
        )))
    }
}
fn boundary(kind: &str, name: &OsStr) -> bool {
    if excluded_name(kind, name) {
        return true;
    }
    match name.to_str() {
        Some("Cargo.toml" | "go.mod" | "go.work" | "package.json") => !matches!(
            kind,
            "npm_cache"
                | "pnpm_cache"
                | "yarn_cache"
                | "bun_cache"
                | "cocoapods_cache"
                | "gradle_cache"
        ),
        _ => false,
    }
}
const SWIFTPM_RETAINED: &str = "SwiftPM Git checkouts/repositories retained";

enum Visit {
    Scanned(Directory),
    Protected(&'static str),
}
struct Walk<'a> {
    skipped: SkippedProjects,
    derived_data_root: bool,
    tracked: &'a git::Tracked,
    kind: &'static str,
    start: Instant,
    cancel: &'a AtomicBool,
    remaining: usize,
    counts: Counts,
}
impl Walk<'_> {
    // Propagate protected boundaries up to the owning project. Other failures
    // (including cancellation, identity changes and budget limits) stay fatal.
    fn visit(
        &mut self,
        dir: &File,
        identity: &Identity,
        depth: usize,
        relative: &Path,
    ) -> Result<Visit, String> {
        if depth > 128 {
            return Err("Cache nesting limit reached".into());
        }
        let names = incoming_refs::names(
            dir,
            self.remaining,
            self.start,
            Duration::from_secs(PREVIEW_SECONDS),
        )?;
        self.remaining -= names.len();
        // Only the immediate SourcePackages of a DerivedData project qualifies.
        let source_packages = self.kind == "xcode_derived_data"
            && depth == 1 + usize::from(self.derived_data_root)
            && relative
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("SourcePackages"));
        let mut children = Vec::with_capacity(names.len());
        let mut retained = false;
        for name in names {
            check_budget(self.cancel, self.start, PREVIEW_SECONDS)?;
            // Omit the entire subtree from the mutation plan, including its root.
            if source_packages
                && (name.eq_ignore_ascii_case("checkouts")
                    || name.eq_ignore_ascii_case("repositories"))
            {
                self.skipped
                    .record(relative.join(&name).into_os_string(), SWIFTPM_RETAINED);
                retained = true;
                continue;
            }
            let stat = stat_child(dir, &name)?;
            let child = Identity::stat(&stat);
            let project = self.derived_data_root
                && depth == 0
                && stat.st_mode & libc::S_IFMT == libc::S_IFDIR
                && !excluded_name(self.kind, &name);
            let boundary = if child.dev != identity.dev {
                Some("Mount boundary retained")
            } else if stat_is_placeholder(&stat) || cloud_path(Path::new(&name)) {
                Some("Cloud path or placeholder retained")
            } else if boundary(self.kind, &name) {
                Some("Protected source boundary retained")
            } else {
                None
            };
            if let Some(reason) = boundary {
                if project {
                    self.skipped.record(name, reason);
                    retained = true;
                    continue;
                }
                return Ok(Visit::Protected(reason));
            }
            let path = relative.join(&name);
            if self.tracked.contains(&path, &child) {
                retained = true;
                continue;
            }
            let alloc = (stat.st_blocks as u64).saturating_mul(512);
            let nested = match stat.st_mode & libc::S_IFMT {
                libc::S_IFDIR => {
                    let handle = open_child(dir, &name)?;
                    verify(&handle, &child)?;
                    let before = project.then(|| {
                        (
                            self.counts.clone(),
                            self.skipped.count,
                            self.skipped.samples.len(),
                        )
                    });
                    let subtree = match self.visit(&handle, &child, depth + 1, &path)? {
                        Visit::Scanned(subtree) => subtree,
                        Visit::Protected(reason) => {
                            let Some((counts, skipped, samples)) = before else {
                                return Ok(Visit::Protected(reason));
                            };
                            // remove() visits children of retained directories. Omit
                            // this whole project without refunding the walk budget.
                            self.counts = counts;
                            // A whole-project boundary supersedes any earlier SwiftPM skips.
                            self.skipped.count = skipped;
                            self.skipped.samples.truncate(samples);
                            self.skipped.record(name, reason);
                            retained = true;
                            continue;
                        }
                    };
                    retained |= subtree.retained;
                    if !subtree.retained {
                        self.counts.dirs += 1;
                    }
                    Some(subtree)
                }
                libc::S_IFREG
                    if self.kind == "cargo_cache"
                        && path.extension() != Some(OsStr::new("crate")) =>
                {
                    retained = true;
                    continue;
                }
                libc::S_IFREG if stat.st_nlink == 1 => {
                    self.counts.files += 1;
                    self.counts.alloc += alloc;
                    self.counts.logical += child.len;
                    None
                }
                libc::S_IFLNK => {
                    retained = true;
                    continue;
                }
                libc::S_IFREG if stat.st_nlink > 1 => {
                    retained = true;
                    continue;
                }
                _ => return Err("Special file or invalid link count retained".into()),
            };
            children.push(Node {
                name,
                identity: child,
                alloc,
                directory: nested,
            });
        }
        verify(dir, identity)?;
        Ok(Visit::Scanned(Directory { children, retained }))
    }
}
fn verify(dir: &File, expected: &Identity) -> Result<(), String> {
    let meta = dir.metadata().map_err(|e| e.to_string())?;
    if placeholder(&meta) || Identity::metadata(&meta) != *expected {
        return Err("Cache directory changed".into());
    }
    Ok(())
}
pub(super) fn inventory(path: &Path, cancel: &AtomicBool) -> Result<Inventory, String> {
    let (root, handle) = safe_root(path)?;
    let kind = provider(&root).ok_or("Unrecognized cache suffix")?;
    let identity = Identity::metadata(&handle.metadata().map_err(|e| e.to_string())?);
    let (_, parent) = safe_root(root.parent().ok_or("Missing cache parent")?)?;
    if parent.metadata().map_err(|e| e.to_string())?.dev() != identity.dev {
        return Err("Mounted cache retained".into());
    }
    let tracked = git::Tracked::load(&root)?;
    let mut walk = Walk {
        skipped: Default::default(),
        derived_data_root: kind == "xcode_derived_data"
            && root.ends_with("Library/Developer/Xcode/DerivedData"),
        tracked: &tracked,
        kind,
        start: Instant::now(),
        cancel,
        remaining: 1_000_000,
        counts: Counts::default(),
    };
    let directory = match walk.visit(&handle, &identity, 0, Path::new(""))? {
        Visit::Scanned(directory) => directory,
        Visit::Protected(reason) => return Err(reason.into()),
    };
    let counts = walk.counts;
    Ok(Inventory {
        skipped: walk.skipped,
        tracked,
        root,
        kind,
        counts,
        tree: Node {
            name: OsString::new(),
            identity,
            alloc: 0,
            directory: Some(directory),
        },
    })
}
pub(super) struct Execution<'a> {
    pub guard: Guard,
    pub counts: Counts,
    pub cancel: &'a AtomicBool,
    pub goal: Option<&'a GoalLimit>,
    pub start: Instant,
}
// Shared across all recursion levels so a tree of tiny subdirectories
// cannot trigger a new filesystem-capacity query on each descent.
struct Batch<'a> {
    root: &'a Path,
    identity: &'a Identity,
    kind: &'static str,
    tracked: git::Tracked,
    checked: Option<Instant>,
    mutations: u64,
    alloc: u64,
}

enum Outcome {
    Empty,
    Retained,
    GoalReached,
}

impl Execution<'_> {
    pub(super) fn execute(&mut self, plan: Inventory) -> Result<(), GuardFailure> {
        let (_, dir) = safe_root(&plan.root)?;
        verify(&dir, &plan.tree.identity)?;
        let mut batch = Batch {
            root: &plan.root,
            identity: &plan.tree.identity,
            kind: plan.kind,
            tracked: plan.tracked,
            checked: None,
            mutations: 0,
            alloc: 0,
        };
        if self.revalidate(&mut batch, 0)? {
            self.remove(&dir, &plan.tree, Path::new(""), &mut batch)?;
        }
        Ok(())
    }

    fn revalidate(&mut self, batch: &mut Batch<'_>, next: u64) -> Result<bool, GuardFailure> {
        check_budget(self.cancel, self.start, EXECUTE_SECONDS)?;
        let refresh = batch
            .checked
            .is_none_or(|time| time.elapsed() >= GUARD_INTERVAL);
        const BYTES: u64 = 8 * 1024 * 1024;
        if !refresh
            && batch.mutations < 64
            && batch.alloc < BYTES
            && (batch.alloc == 0 || batch.alloc.saturating_add(next) <= BYTES)
        {
            return Ok(true);
        }
        #[cfg(test)]
        BATCH_CHECKS.set(BATCH_CHECKS.get() + 1);
        batch.tracked.revalidate_cache()?;
        if refresh
            || batch
                .checked
                .is_some_and(|time| time.elapsed() >= GUARD_INTERVAL)
        {
            self.guard.check_root(batch.kind, batch.root)?;
            batch.checked = Some(Instant::now());
        }
        // The process and Git helpers may block. Confirm root binding and
        // authorization after they return and before resuming mutation.
        let (_, current) = safe_root(batch.root)?;
        if !batch.identity.same_object(&Identity::metadata(
            &current.metadata().map_err(|e| e.to_string())?,
        )) {
            return Err("Cache root replaced".into());
        }
        if let Some(goal) = self.goal {
            if goal.available()? >= goal.target {
                return Ok(false);
            }
        }
        crate::cleanup_disposition::require_space_reclaim_mode()?;
        check_budget(self.cancel, self.start, EXECUTE_SECONDS)?;
        batch.mutations = 0;
        batch.alloc = 0;
        Ok(true)
    }

    fn remove(
        &mut self,
        dir: &File,
        node: &Node,
        relative: &Path,
        batch: &mut Batch<'_>,
    ) -> Result<Outcome, GuardFailure> {
        let directory = node.directory.as_ref().unwrap();
        let mut retained = directory.retained;
        for child in &directory.children {
            if !self.revalidate(
                batch,
                if child.directory.is_some() {
                    0
                } else {
                    child.alloc
                },
            )? {
                return Ok(Outcome::GoalReached);
            }
            let path = relative.join(&child.name);
            if batch.tracked.contains(&path, &child.identity) {
                retained = true;
                continue;
            }
            let stat = stat_child(dir, &child.name)?;
            if stat_is_placeholder(&stat) || Identity::stat(&stat) != child.identity {
                return Err("Cache entry changed".into());
            }
            if child.directory.is_some() {
                let handle = open_child(dir, &child.name)?;
                verify(&handle, &child.identity)?;
                match self.remove(&handle, child, &path, batch)? {
                    Outcome::GoalReached => return Ok(Outcome::GoalReached),
                    Outcome::Retained => {
                        retained = true;
                        continue;
                    }
                    Outcome::Empty => {}
                }
                if !self.revalidate(batch, 0)? {
                    return Ok(Outcome::GoalReached);
                }
                if batch.tracked.contains(&path, &child.identity) {
                    retained = true;
                    continue;
                }
                if !child
                    .identity
                    .same_object(&Identity::stat(&stat_child(dir, &child.name)?))
                {
                    return Err("Cache directory replaced".into());
                }
                unlink_child(dir, &child.name, true)?;
                self.counts.dirs += 1;
            } else {
                if stat.st_mode & libc::S_IFMT != libc::S_IFREG || stat.st_nlink != 1 {
                    return Err("Cache file type or link count changed".into());
                }
                unlink_child(dir, &child.name, false)?;
                self.counts.files += 1;
                self.counts.alloc += child.alloc;
                self.counts.logical += child.identity.len;
                batch.alloc = batch.alloc.saturating_add(child.alloc);
            }
            batch.mutations += 1;
        }
        Ok(if retained {
            Outcome::Retained
        } else {
            Outcome::Empty
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = fs::canonicalize(std::env::temp_dir())
                .unwrap()
                .join(format!("cublet-ecosystem-{}", id().unwrap()));
            fs::create_dir(&path).unwrap();
            TEST_PROCESSES.with(|p| *p.borrow_mut() = Some(Ok(vec!["unrelated".into()])));
            MOCK_OPEN_PATHS.set(true);
            Self(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            MOCK_OPEN_PATHS.set(false);
            TEST_PROCESSES.with(|p| *p.borrow_mut() = None);
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn execution(cancel: &AtomicBool) -> Execution<'_> {
        Execution {
            guard: Guard::default(),
            counts: Counts::default(),
            cancel,
            goal: None,
            start: Instant::now(),
        }
    }

    #[test]
    fn tracked_files_and_newly_staged_entries_survive_beside_cache_artifacts() {
        let f = Fixture::new();
        let root = f.0.join(".npm/_cacache");
        let nested = root.join("nested");
        let cancel = AtomicBool::new(false);
        fs::create_dir_all(&nested).unwrap();
        let git = |args: &[&str]| {
            let result = Command::new("/usr/bin/git")
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "core.fsmonitor=false",
                    "-C",
                ])
                .arg(&f.0)
                .args(args)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        };
        git(&["init", "--quiet", "--template="]);
        for name in ["tracked", "late", "untracked"] {
            fs::write(nested.join(name), name).unwrap();
        }
        git(&["add", "-f", ".npm/_cacache/nested/tracked"]);
        let plan = inventory(&root, &cancel).unwrap();
        assert_eq!(plan.counts.files, 2);
        git(&["add", "-f", ".npm/_cacache/nested/late"]);
        let mut run = execution(&cancel);
        run.execute(plan).unwrap();
        assert_eq!(run.counts.files, 1);
        assert!(!nested.join("untracked").exists());
        for name in ["tracked", "late"] {
            assert_eq!(fs::read_to_string(nested.join(name)).unwrap(), name);
        }
        fs::write(nested.join("another"), "retained").unwrap();
        let plan = inventory(&root, &cancel).unwrap();
        let index = f.0.join(".git/index");
        let saved = f.0.join("saved-index");
        fs::rename(&index, &saved).unwrap();
        assert!(execution(&cancel).execute(plan).is_err());
        assert!(nested.join("another").exists());
        fs::rename(&saved, &index).unwrap();
        let plan = inventory(&root, &cancel).unwrap();
        fs::write(index, b"not a valid index").unwrap();
        assert!(execution(&cancel).execute(plan).is_err());
        assert!(nested.join("another").exists());
    }

    #[test]
    fn cargo_registry_preserves_unpacked_sources_and_cleans_only_archives() {
        let f = Fixture::new();
        let cancel = AtomicBool::new(false);
        let src = f.0.join(".cargo/registry/src");
        let package = src.join("index/example-1.0");
        let archives = f.0.join(".cargo/registry/cache/index");
        fs::create_dir_all(&package).unwrap();
        fs::create_dir_all(&archives).unwrap();
        for file in [
            package.join(".cargo-ok"),
            package.join("lib.rs"),
            archives.join("notes"),
            archives.join("example-1.0.crate"),
        ] {
            fs::write(file, b"fixture").unwrap();
        }
        assert!(provider(&src).is_none());
        assert!(inventory(&src, &cancel).is_err());
        let service = AgentCleanup::new(f.0.join("journal"), true).unwrap();
        let receipt = service
            .reclaim(
                &json!({"scope":f.0,"providers":["cargo_cache"],"mode":"execute"}),
                &cancel,
            )
            .unwrap();
        assert_eq!(receipt["deletedFiles"], 1, "{receipt}");
        assert!(!archives.join("example-1.0.crate").exists());
        for file in [
            package.join(".cargo-ok"),
            package.join("lib.rs"),
            archives.join("notes"),
        ] {
            assert_eq!(fs::read(file).unwrap(), b"fixture");
        }
    }

    #[test]
    fn cargo_checkouts_and_nested_git_are_not_cache_authority() {
        let f = Fixture::new();
        let cancel = AtomicBool::new(false);
        let root = f.0.join(".cargo/git/checkouts");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("local"), b"local changes").unwrap();
        assert!(provider(&root).is_none());
        assert!(inventory(&root, &cancel).is_err());
        let scope = f.0.join(".cargo/registry/cache");
        fs::create_dir_all(scope.join("package/.git")).unwrap();
        assert!(inventory(&scope, &cancel).is_err());
        let service = AgentCleanup::new(f.0.join("journal"), true).unwrap();
        let receipt = service
            .reclaim(
                &json!({"scope":f.0,"providers":["cargo_cache"],"mode":"execute"}),
                &cancel,
            )
            .unwrap();
        assert_eq!(receipt["deletedFiles"], 0);
        assert!(root.join("local").exists());
        assert!(scope.join("package/.git").exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mapped_cache_file_is_active_after_child_closes_descriptor() {
        use std::io::{BufRead, BufReader};
        use std::process::Stdio;
        const CHILD: &str = "CUBLET_TEST_MAPPED_CACHE_FILE";
        const LEN: usize = 16384;
        if let Some(path) = std::env::var_os(CHILD) {
            let file = File::open(path).unwrap();
            // SAFETY: the fixture contains LEN bytes and the child owns the
            // read-only mapping until the parent closes its control pipe.
            let mapping = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    LEN,
                    libc::PROT_READ,
                    libc::MAP_PRIVATE,
                    file.as_raw_fd(),
                    0,
                )
            };
            assert_ne!(mapping, libc::MAP_FAILED);
            drop(file);
            assert_eq!(unsafe { mapping.cast::<u8>().read_volatile() }, 42);
            println!("mapping-ready");
            std::io::stdout().flush().unwrap();
            std::io::stdin().read_to_end(&mut Vec::new()).unwrap();
            assert_eq!(unsafe { libc::munmap(mapping, LEN) }, 0);
            return;
        }
        let f = Fixture::new();
        let root = f.0.join(".gradle/caches");
        fs::create_dir_all(&root).unwrap();
        let artifact = root.join("mapped");
        fs::write(&artifact, [42; LEN]).unwrap();
        MOCK_OPEN_PATHS.set(false);
        let cancel = AtomicBool::new(false);
        let plan = inventory(&root, &cancel).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env(CHILD, &artifact)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        assert!(output
            .by_ref()
            .lines()
            .any(|s| s.unwrap().ends_with("mapping-ready")));
        let mut run = execution(&cancel);
        let result = run.execute(plan);
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        let failure = result.unwrap_err();
        assert_eq!(
            failure.disposition,
            GuardDisposition::ObservedActive,
            "{}",
            failure.message
        );
        assert_eq!(run.counts.files, 0);
        assert_eq!(fs::read(artifact).unwrap(), [42; LEN]);
        check_open_paths(&root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn child_working_directory_alone_retains_ecosystem_cache() {
        use std::process::Stdio;
        let f = Fixture::new();
        let root = f.0.join(".npm/_cacache");
        let nested = root.join("working");
        fs::create_dir_all(&nested).unwrap();
        let artifact = nested.join("artifact");
        fs::write(&artifact, b"retained").unwrap();
        MOCK_OPEN_PATHS.set(false);
        let cancel = AtomicBool::new(false);
        let plan = inventory(&root, &cancel).unwrap();
        check_open_paths(&root).unwrap();
        let mut child = Command::new("/bin/sleep")
            .arg("10")
            .current_dir(&nested)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut run = execution(&cancel);
        let result = run.execute(plan);
        let _ = child.kill();
        child.wait().unwrap();
        let failure = result.unwrap_err();
        assert_eq!(
            failure.disposition,
            GuardDisposition::ObservedActive,
            "{}",
            failure.message
        );
        assert_eq!((run.counts.files, run.counts.dirs), (0, 0));
        assert_eq!(fs::read(artifact).unwrap(), b"retained");
        check_open_paths(&root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn unrelated_child_open_vnode_stops_preview_execution_and_periodic_refresh() {
        let f = Fixture::new();
        let root = f.0.join(".gradle/caches");
        fs::create_dir_all(&root).unwrap();
        let artifact = root.join("held");
        fs::write(&artifact, b"in use").unwrap();
        let cancel = AtomicBool::new(false);
        MOCK_OPEN_PATHS.set(false);
        let plan = inventory(&root, &cancel).unwrap();
        let mut run = execution(&cancel);
        let mut batch = Batch {
            root: &root,
            identity: &plan.tree.identity,
            kind: plan.kind,
            tracked: git::Tracked::load(&root).unwrap(),
            checked: Some(Instant::now() - GUARD_INTERVAL),
            mutations: 1,
            alloc: 1,
        };
        let mut child = Command::new("/bin/sleep")
            .arg("30")
            .stdin(File::open(&artifact).unwrap())
            .spawn()
            .unwrap();
        let refresh = run.revalidate(&mut batch, 0);
        let preview = Guard::default().check_root(plan.kind, &root);
        let execute = run.execute(plan);
        let _ = child.kill();
        let _ = child.wait();
        for failure in [
            refresh.unwrap_err(),
            preview.unwrap_err(),
            execute.unwrap_err(),
        ] {
            assert_eq!(
                failure.disposition,
                GuardDisposition::ObservedActive,
                "{}",
                failure.message
            );
            assert!(failure.message.contains("open path"));
        }
        assert!(artifact.exists());
    }

    #[test]
    fn goal_checks_are_batched_across_subdirectories_and_bounded_by_bytes() {
        let f = Fixture::new();
        let root = f.0.join(".npm/_cacache");
        let cancel = AtomicBool::new(false);
        for n in 0..130 {
            let sub = root.join(format!("dir-{}", n % 7));
            fs::create_dir_all(&sub).unwrap();
            fs::write(sub.join(n.to_string()), b"small").unwrap();
        }
        let plan = inventory(&root, &cancel).unwrap();
        let goal = GoalLimit {
            scope: root.clone(),
            identity: plan.tree.identity.clone(),
            target: u64::MAX,
        };
        let mut run = execution(&cancel);
        run.goal = Some(&goal);
        BATCH_CHECKS.set(0);
        run.execute(plan).unwrap();
        assert_eq!(run.counts.files, 130);
        assert_eq!(BATCH_CHECKS.get(), 3);
        let mut batch = Batch {
            root: &root,
            identity: &goal.identity,
            kind: "npm_cache",
            tracked: git::Tracked::load(&root).unwrap(),
            checked: Some(Instant::now()),
            mutations: 1,
            alloc: 8 * 1024 * 1024 - 1,
        };
        assert!(run.revalidate(&mut batch, 2).unwrap());
        assert_eq!(BATCH_CHECKS.get(), 4);
        fs::write(root.join("already-met"), b"kept").unwrap();
        let met = GoalLimit {
            target: 1,
            ..goal.clone()
        };
        run.goal = Some(&met);
        run.execute(inventory(&root, &cancel).unwrap()).unwrap();
        assert!(root.join("already-met").exists());
    }

    #[test]
    fn explicit_derived_data_parent_covers_child_in_both_orders() {
        let f = Fixture::new();
        let root = f.0.join("Library/Developer/Xcode/DerivedData");
        let app = root.join("MyApp");
        fs::create_dir_all(&app).unwrap();
        let file = app.join("artifact");
        fs::write(&file, [42; 8192]).unwrap();
        let bytes = fs::metadata(&file).unwrap().blocks() * 512;
        assert!(bytes > 0);
        let service = AgentCleanup::new(f.0.join("journal"), true).unwrap();
        let cancel = AtomicBool::new(false);
        for paths in [json!([app, root]), json!([root, app])] {
            let preview = service
                .reclaim(&json!({"paths":paths,"mode":"preview"}), &cancel)
                .unwrap();
            assert_eq!(preview["targets"].as_array().unwrap().len(), 1, "{preview}");
            assert_eq!(preview["targets"][0]["p"], json!(root));
            assert_eq!(preview["totalReclaimableBytes"], bytes);
        }
        let receipt = service
            .reclaim(&json!({"paths":[app,root],"mode":"execute"}), &cancel)
            .unwrap();
        assert_eq!(receipt["root"], json!(root));
        assert_eq!(receipt["cleaned"].as_array().unwrap().len(), 1, "{receipt}");
        assert_eq!(receipt["deletedAllocatedBytes"], bytes);
        assert_eq!(receipt["deletedFiles"], 1);
        assert_eq!(receipt["retained"], json!([]));
        assert!(root.is_dir() && !app.exists());
    }

    #[test]
    fn directory_only_cleanup_reports_mutations_and_preserves_root() {
        let f = Fixture::new();
        let root = f.0.join(".npm/_cacache");
        fs::create_dir_all(root.join("a/b")).unwrap();
        let service = AgentCleanup::new(f.0.join("journal"), true).unwrap();
        let receipt = service
            .reclaim(
                &json!({"paths":[root],"mode":"execute"}),
                &AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!(receipt["deletedFiles"], 0, "{receipt}");
        assert_eq!(receipt["deletedDirs"], 2);
        assert_eq!(receipt["cleaned"][0]["p"], json!(root));
        assert_eq!(receipt["cleaned"][0]["dirs"], 2);
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);
    }

    #[test]
    fn all_suffixes_preview_and_execute_preserve_roots() {
        let f = Fixture::new();
        let service = AgentCleanup::new(f.0.join("journal"), true).unwrap();
        let scope = f.0.join("scope");
        let cancel = AtomicBool::new(false);
        let mut allocated = 0;
        for &(kind, suffix, _) in ROOTS {
            let root = scope.join(suffix);
            assert_eq!(provider(&root), Some(kind));
            fs::create_dir_all(root.join("nested")).unwrap();
            let file = root.join(if kind == "cargo_cache" {
                "nested/artifact.crate"
            } else if suffix == ".gradle/caches" {
                "nested/Cargo.toml"
            } else {
                "nested/artifact"
            });
            fs::write(&file, [9; 8192]).unwrap();
            allocated += fs::metadata(file).unwrap().blocks() * 512;
        }
        let preview = service.reclaim(&json!({"scope":scope}), &cancel).unwrap();
        assert_eq!(
            preview["targets"].as_array().unwrap().len(),
            ROOTS.len(),
            "{preview}"
        );
        assert_eq!(preview["totalReclaimableBytes"], allocated);
        let result = service
            .reclaim(&json!({"scope":scope,"mode":"execute"}), &cancel)
            .unwrap();
        assert_eq!(result["deletedFiles"], ROOTS.len(), "{result}");
        assert_eq!(result["deletedAllocatedBytes"], allocated);
        assert_eq!(result["deletedLogicalBytes"], 8192 * ROOTS.len());
        for &(_, suffix, _) in ROOTS {
            assert_eq!(fs::read_dir(scope.join(suffix)).unwrap().count(), 0)
        }
    }

    #[test]
    fn versioned_pip_commands_and_scripts_guard_only_pip() {
        let _fixture = Fixture::new();
        for name in ["pip", "pip3", "pip3.12", "pip3.11", "pip-3.12", "pip2.7"] {
            TEST_PROCESSES.with(|p| *p.borrow_mut() = Some(Ok(vec![name.into()])));
            let mut guard = Guard::default();
            assert_eq!(
                guard.check("pip_cache").unwrap_err().disposition,
                GuardDisposition::ObservedActive
            );
            guard.check("npm_cache").unwrap();
            let script = format!("/usr/local/bin/{name}");
            assert_eq!(
                hosted_tool(
                    "python",
                    [script.as_str(), "install", "requests"].into_iter()
                ),
                Some("pip")
            );
        }
        for name in [
            "pipe",
            "pipenv",
            "pipeline.py",
            "pip-",
            "pip--3",
            "pip3..12",
            "pip3.",
        ] {
            TEST_PROCESSES.with(|p| *p.borrow_mut() = Some(Ok(vec![name.into()])));
            Guard::default().check("pip_cache").unwrap();
            assert_eq!(hosted_tool("python", [name].into_iter()), None);
        }
    }

    #[test]
    fn interpreter_managers_match_entry_points_only() {
        let identify = |command: &[&str]| {
            let name = Path::new(command[0]).file_name()?.to_str()?;
            hosted_tool(interpreter(name)?, command[1..].iter().copied())
        };
        let cases: &[(&[&str], &str)] = &[
            (&["python3", "-m", "pip", "install"], "pip"),
            (&["python3.12", "-I", "/bin/pip3"], "pip"),
            (
                &[
                    "/usr/local/bin/python3.12",
                    "/usr/local/bin/pip3.12",
                    "install",
                    "requests",
                ],
                "pip",
            ),
            (&["python2.7", "/bin/pip2.7"], "pip"),
            (
                &[
                    "/Applications/My Tools/node",
                    "/Users/Some User/bin/npm-cli.js",
                ],
                "npm",
            ),
            (&["node", "/bin/npm"], "npm"),
            (&["node", "/bin/pnpm.cjs"], "pnpm"),
            (&["node", "/bin/yarn.js"], "yarn"),
            (
                &[
                    "java",
                    "-Xmx1g",
                    "-cp",
                    "gradle.jar",
                    "org.gradle.launcher.daemon.bootstrap.GradleDaemon",
                ],
                "gradle",
            ),
            (&["java", "-jar", "/lib/gradle-wrapper.jar"], "gradle"),
            (&["java", "GradleWrapperMain"], "gradle"),
            (&["ruby", "/bin/pod"], "pod"),
            (&["ruby", "/opt/Homebrew/brew.rb"], "brew"),
            (&["ruby", "/opt/Homebrew/brew"], "brew"),
        ];
        for &(command, tool) in cases {
            assert_eq!(identify(command), Some(tool), "{command:?}");
        }
        let unrelated: &[&[&str]] = &[
            &["python3", "script.py", "-m", "pip"],
            &["python3.12", "/usr/local/bin/pipeline.py"],
            &["python3", "-c", "pip"],
            &["node", "server.js", "/bin/npm"],
            &["node", "--eval", "npm"],
            &["java", "other.Main", "GradleDaemon"],
            &["ruby", "script.rb", "/bin/pod"],
            &["codex", "clean npm cache"],
            &["rg", "pip"],
        ];
        for command in unrelated {
            assert_eq!(identify(command), None, "{command:?}");
        }
    }

    #[test]
    fn live_triage_distinguishes_observed_activity_from_unchecked_candidates() {
        let f = Fixture::new();
        let root = f.0.join(".npm/_cacache");
        fs::create_dir_all(&root).unwrap();
        let candidate = || {
            let (rows, warnings) = native_candidates(&root, true, |_| Some(4096));
            assert!(warnings.is_empty());
            assert_eq!(rows[0]["provider"], "npm_cache");
            rows[0].clone()
        };

        let unchecked = candidate();
        assert_eq!(unchecked["activityChecked"], false);
        assert!(unchecked.get("active").is_none());

        TEST_PROCESSES.with(|p| *p.borrow_mut() = Some(Err("ps failed".into())));
        let failed = candidate();
        assert_eq!(failed["activityChecked"], false);
        assert!(failed.get("active").is_none());
        assert_eq!(failed["reason"], "ps failed");

        TEST_PROCESSES.with(|p| *p.borrow_mut() = Some(Ok(vec!["npm".into()])));
        let active = candidate();
        assert_eq!(active["active"], true);
        assert!(active.get("activityChecked").is_none());
        assert_eq!(active["reason"], "npm is running");
    }

    #[test]
    fn exact_guards_retain_active_or_uninspectable_caches() {
        let _f = Fixture::new();
        for &(kind, _, tools) in ROOTS {
            for name in tools {
                TEST_PROCESSES.with(|p| *p.borrow_mut() = Some(Ok(vec![name.into()])));
                assert_eq!(
                    Guard::default().check(kind).unwrap_err().disposition,
                    GuardDisposition::ObservedActive
                );
                TEST_PROCESSES
                    .with(|p| *p.borrow_mut() = Some(Ok(vec![format!("other-{name}").into()])));
                Guard::default().check(kind).unwrap();
            }
        }
        TEST_PROCESSES.with(|p| *p.borrow_mut() = Some(Err("ps failed".into())));
        assert_eq!(
            Guard::default().check("npm_cache").unwrap_err().disposition,
            GuardDisposition::InspectionUnavailable
        );
    }

    #[test]
    fn linked_entries_and_ancestors_survive_ordinary_cache_cleanup() {
        let f = Fixture::new();
        let cancel = AtomicBool::new(false);
        let outside = f.0.join("outside");
        fs::create_dir(&outside).unwrap();
        let original = outside.join("data");
        fs::write(&original, b"shared").unwrap();
        for suffix in [
            "Library/Caches/Homebrew",
            "Library/Developer/Xcode/DerivedData",
            "Library/pnpm/store",
        ] {
            let root = f.0.join(suffix);
            let nested = root.join("parent/nested");
            fs::create_dir_all(nested.join("ordinary")).unwrap();
            let link = nested.join("link");
            fs::create_dir(nested.join("shared")).unwrap();
            let hard = nested.join("shared/hard");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            fs::hard_link(&original, &hard).unwrap();
            fs::write(nested.join("artifact"), b"123").unwrap();
            fs::write(nested.join("ordinary/data"), b"45").unwrap();
            let plan = inventory(&root, &cancel).unwrap();
            assert_eq!((plan.counts.files, plan.counts.logical), (2, 5));
            let mut run = Execution {
                guard: Default::default(),
                counts: Default::default(),
                cancel: &cancel,
                goal: None,
                start: Instant::now(),
            };
            run.execute(plan).unwrap();
            assert_eq!((run.counts.files, run.counts.logical), (2, 5));
            assert!(!nested.join("ordinary").exists());
            assert!(!nested.join("artifact").exists());
            assert_eq!(fs::read_link(link).unwrap(), outside);
            assert_eq!(
                fs::symlink_metadata(hard).unwrap().ino(),
                fs::metadata(&original).unwrap().ino()
            );
            assert_eq!(fs::read(&original).unwrap(), b"shared");
        }
    }

    #[test]
    fn swiftpm_subtrees_are_opaque_at_both_scopes_even_when_nothing_else_remains() {
        for direct in [false, true] {
            let f = Fixture::new();
            let root = f.0.join("Library/Developer/Xcode/DerivedData");
            let app = root.join("App-1");
            let target = if direct { &app } else { &root };
            let packages = app.join(if direct {
                "sOuRcEpAcKaGeS"
            } else {
                "SourcePackages"
            });
            let checkouts = packages.join(if direct { "CheckOuts" } else { "checkouts" });
            let mirrors = packages.join(if direct {
                "REPOSITORIES"
            } else {
                "repositories"
            });
            let dep = checkouts.join("dep");
            let protected = [
                dep.join(".git/refs/tags/local"),
                dep.join(".git/worktrees/other/gitdir"),
                dep.join(".git/index"),
                dep.join(".env"),
                dep.join("package.json"),
                mirrors.join("dep-123/refs/heads/local"),
                mirrors.join("dep-123/HEAD"),
            ];
            for path in &protected {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, b"local work").unwrap();
            }
            std::os::unix::fs::symlink("package.json", dep.join("link")).unwrap();
            let artifacts = packages.join("artifacts");
            let build = app.join("Build");
            let sibling = root.join("CleanApp");
            for file in [
                build.join("build.o"),
                artifacts.join("lib.xcframework/bin"),
                sibling.join("object"),
            ] {
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, b"cache").unwrap();
            }
            let service = AgentCleanup::new(f.0.join("journal"), true).unwrap();
            let cancel = AtomicBool::new(false);
            // Repeat after cleanup to cover a target containing only retained paths.
            for mixed in [true, false] {
                let files = if mixed { 2 + u64::from(!direct) } else { 0 };
                let mut args = json!({"paths":[target],"mode":"preview"});
                let preview = service.reclaim(&args, &cancel).unwrap();
                let row = &preview["targets"][0];
                assert_eq!(
                    row["status"],
                    if mixed { "ready" } else { "retained" },
                    "{preview}"
                );
                assert_eq!(row["files"], files);
                assert_eq!(row["retainedCount"], 2);
                assert_eq!(build.exists(), mixed);
                for path in [&checkouts, &mirrors] {
                    assert!(
                        row["retainedProjects"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|r| r["p"] == json!(path)
                                && r["provider"] == "xcode_derived_data"
                                && r["reason"] == SWIFTPM_RETAINED
                                && r["disposition"] == "retained"),
                        "{preview}"
                    );
                }
                args["mode"] = json!("execute");
                let receipt = service.reclaim(&args, &cancel).unwrap();
                assert_eq!(receipt["state"], "partial", "{receipt}");
                assert_eq!(receipt["retainedEntries"], 2);
                assert_eq!(receipt["deletedFiles"], files);
                assert_eq!(
                    receipt["deletedDirs"],
                    if mixed { 3 + u64::from(!direct) } else { 0 }
                );
                assert_eq!(
                    receipt["cleaned"].as_array().unwrap().len(),
                    usize::from(mixed)
                );
                for item in row["retainedProjects"].as_array().unwrap() {
                    assert!(receipt["retained"].as_array().unwrap().contains(item));
                }
                assert!(!build.exists() && !artifacts.exists());
                assert_eq!(sibling.exists(), direct);
                for path in &protected {
                    assert_eq!(fs::read(path).unwrap(), b"local work");
                }
                assert_eq!(
                    fs::read_link(dep.join("link")).unwrap(),
                    Path::new("package.json")
                );
            }
        }
    }

    #[test]
    fn derived_data_skips_whole_unsafe_projects_only_for_parent_inventory() {
        let f = Fixture::new();
        let cancel = AtomicBool::new(false);
        let root = f.0.join("Library/Developer/Xcode/DerivedData");
        let clean = root.join("CleanApp-xyz");
        fs::create_dir_all(&clean).unwrap();
        fs::write(clean.join("artifact"), b"ok").unwrap();
        let mut protected = vec![];
        for (project, boundary) in [
            ("ManualRepo", ".git"),
            ("Nested", "nested/SourcePackages/checkouts/pkg/.git"),
            ("ArchiveApp", "SourcePackages/artifacts/Archives"),
            ("SimulatorApp", "SourcePackages/artifacts/CoreSimulator"),
            ("ManualPackage", "SourcePackages/package.json"),
        ] {
            let app = root.join(project);
            let marker = app.join(boundary);
            fs::create_dir_all(marker.parent().unwrap()).unwrap();
            fs::write(app.join("artifact"), [42; 8192]).unwrap();
            fs::write(&marker, b"protected").unwrap();
            assert!(inventory(&app, &cancel).is_err());
            protected.push((app, marker));
        }
        let service = AgentCleanup::new(f.0.join("journal"), true).unwrap();
        let preview = service
            .reclaim(
                &json!({"paths":[root.join("ManualRepo")],"mode":"preview"}),
                &cancel,
            )
            .unwrap();
        assert_eq!(
            preview["targets"][0]["status"], "inspection_unavailable",
            "{preview}"
        );
        let plan = inventory(&root, &cancel).unwrap();
        assert_eq!(
            (plan.counts.files, plan.counts.logical, plan.counts.dirs),
            (1, 2, 1)
        );
        assert!(plan.tree.directory.as_ref().unwrap().retained);
        execution(&cancel).execute(plan).unwrap();
        assert!(!clean.exists());
        for (app, marker) in protected {
            assert_eq!(fs::read(marker).unwrap(), b"protected");
            assert_eq!(fs::read(app.join("artifact")).unwrap(), [42; 8192]);
        }
    }

    #[test]
    fn derived_data_receipts_report_protected_projects_with_and_without_clean_siblings() {
        for mixed in [true, false] {
            let f = Fixture::new();
            let cancel = AtomicBool::new(false);
            let service = AgentCleanup::new(f.0.join("journal"), true).unwrap();
            let root = f.0.join("Library/Developer/Xcode/DerivedData");
            let bad = root.join("ManualRepo");
            fs::create_dir_all(bad.join("SourcePackages/checkouts/dep")).unwrap();
            fs::create_dir_all(bad.join(".git")).unwrap();
            fs::write(bad.join("keep"), b"source").unwrap();
            let clean = root.join("CleanApp");
            if mixed {
                fs::create_dir(&clean).unwrap();
                fs::write(clean.join("build"), b"artifact").unwrap();
            }
            let mut args = json!({"mode":"preview","providers":["xcode_derived_data"]});
            if mixed {
                args["scope"] = json!(f.0);
            } else {
                args["paths"] = json!([root]);
            }
            let expected = if mixed {
                bad.strip_prefix(&f.0).unwrap()
            } else {
                &bad
            };
            let preview = service.reclaim(&args, &cancel).unwrap();
            let row = &preview["targets"][0];
            assert_eq!(row["retainedCount"], 1, "{preview}");
            assert_eq!(row["status"], if mixed { "ready" } else { "retained" });
            assert_eq!(row["files"], u64::from(mixed));
            assert_eq!(clean.exists(), mixed);
            let project = &row["retainedProjects"][0];
            assert_eq!(project["p"], json!(expected));
            assert_eq!(project["provider"], "xcode_derived_data");
            assert_eq!(project["disposition"], "retained");
            assert!(project["reason"]
                .as_str()
                .unwrap()
                .contains("source boundary"));
            args["mode"] = json!("execute");
            let receipt = service.reclaim(&args, &cancel).unwrap();
            assert_eq!(receipt["state"], "partial", "{receipt}");
            assert_eq!(receipt["retainedEntries"], 1);
            assert_eq!(receipt["retained"], row["retainedProjects"]);
            assert_eq!(receipt["deletedFiles"], u64::from(mixed));
            assert_eq!(
                receipt["cleaned"].as_array().unwrap().len(),
                usize::from(mixed)
            );
            assert!(!clean.exists());
            assert!(bad.join(".git").is_dir());
            assert_eq!(fs::read(bad.join("keep")).unwrap(), b"source");
        }
    }

    #[test]
    fn derived_data_bounds_project_samples_but_counts_every_skipped_root() {
        let f = Fixture::new();
        let cancel = AtomicBool::new(false);
        let service = AgentCleanup::new(f.0.join("journal"), true).unwrap();
        let root = f.0.join("Library/Developer/Xcode/DerivedData");
        for i in 0..=MAX_ISSUES {
            fs::create_dir_all(root.join(format!("OneDrive-{i}"))).unwrap();
        }
        let reclaim = |mode| {
            service
                .reclaim(
                    &json!({"mode":mode,"scope":f.0,"providers":["xcode_derived_data"]}),
                    &cancel,
                )
                .unwrap()
        };
        let preview = reclaim("preview");
        let row = &preview["targets"][0];
        assert_eq!(row["retainedCount"], MAX_ISSUES + 1);
        assert_eq!(
            row["retainedProjects"].as_array().unwrap().len(),
            MAX_ISSUES
        );
        assert_eq!(row["omittedProjects"], 1);
        let receipt = reclaim("execute");
        assert_eq!(receipt["state"], "partial");
        assert_eq!(receipt["retainedEntries"], MAX_ISSUES + 1);
        assert_eq!(receipt["omittedProjects"], 1);
        assert_eq!(receipt["retained"].as_array().unwrap().len(), MAX_ISSUES);
        assert!(receipt["retained"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("Cloud"));
        assert_eq!(fs::read_dir(root).unwrap().count(), MAX_ISSUES + 1);
    }

    #[test]
    fn derived_data_case_aliases_are_rejected_as_targets_and_descendants() {
        let cancel = AtomicBool::new(false);
        for alias in ["archives", "CORESIMULATOR", ".GiT"] {
            let f = Fixture::new();
            let root = f.0.join("Library/Developer/Xcode/DerivedData");
            let child = root.join(alias);
            fs::create_dir_all(&child).unwrap();
            let data = child.join("protected");
            fs::write(&data, b"keep").unwrap();
            assert_eq!(provider(&child), None, "{alias}");
            assert!(inventory(&child, &cancel).is_err(), "{alias}");
            assert!(inventory(&root, &cancel).is_err(), "{alias}");
            assert_eq!(fs::read(data).unwrap(), b"keep");
        }
    }

    #[test]
    fn source_and_replacement_refusals_leave_data_intact() {
        let f = Fixture::new();
        let cancel = AtomicBool::new(false);
        for path in [
            "Library/Developer/Xcode/Archives",
            "Library/Developer/CoreSimulator",
            ".cargo/bin",
            ".cargo/credentials",
            ".npm/_cacache/child",
        ] {
            assert_eq!(provider(&f.0.join(path)), None)
        }
        let path = f.0.join("Library/Developer/Xcode/DerivedData/project");
        fs::create_dir_all(&path).unwrap();
        let data = path.join("cache");
        fs::write(&data, b"original").unwrap();
        for name in [".git", "Cargo.toml", "go.mod", "package.json"] {
            fs::write(path.join(name), b"source").unwrap();
            assert!(inventory(&path, &cancel).is_err());
            fs::remove_file(path.join(name)).unwrap();
            std::os::unix::fs::symlink(&data, path.join(name)).unwrap();
            assert!(inventory(&path, &cancel).is_err());
            fs::remove_file(path.join(name)).unwrap();
        }
        let plan = inventory(&path, &cancel).unwrap();
        fs::write(&data, b"replacement").unwrap();
        let mut run = Execution {
            guard: Default::default(),
            counts: Default::default(),
            cancel: &cancel,
            goal: None,
            start: Instant::now(),
        };
        assert!(run.execute(plan).is_err());
        assert_eq!(run.counts.files, 0);
        assert_eq!(fs::read(&data).unwrap(), b"replacement");
    }
}
