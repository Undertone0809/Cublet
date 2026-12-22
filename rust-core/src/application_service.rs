//! Native, session-scoped application discovery and reviewed removal on macOS.
use crate::application_disposal::{self, Stamp};
use crate::cleanup_disposition::{self, Disposition, Mode};
use crate::macdisk::plist::{self, cf};
use crate::processes::bounded_output;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::{self, Metadata};
use std::io::{self, Read};
use std::os::darwin::fs::MetadataExt as DarwinMetadataExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

const OWN: &str = "com.zeeland.codex-storage-manager.electron";
const CHANGED: &str = "项目已发生变化，请重新预览";
const RUNNING: &str = "应用或辅助进程正在使用这些项目，请退出应用后重新预览";
const UNKNOWN: &str = "无法确认应用运行状态，请重新预览";
const SHARED: &str = "发现使用同一标识的应用副本，关联数据受保护";
const INCOMPLETE: &str = "无法确认是否有其他应用副本，关联数据受保护";
const NAME_ONLY: &str = "application-name-only";
const GROUP: &str = "declared-group-container";
const UNVERIFIED: &str = "container-owner-unverified";
const CONTAINER: &str = "container-metadata-exact-id";
const UNVERIFIED_AGENT: &str = "launch-agent-owner-unverified";
const LAUNCH_AGENT: &str = "launch-agent-owner-verified";
const TTL: Duration = Duration::from_secs(300);
const MAX_PLIST: u64 = 16 << 20;
const MAX_SEARCH: usize = 6000;
const INVENTORY: usize = 4096;
type Result<T> = std::result::Result<T, String>;

impl cf::Dictionary {
    fn groups(&self) -> Vec<String> {
        self.strings("com.apple.security.application-groups")
            .flatten()
            .filter(|id| valid_id(id))
            .take(32)
            .collect()
    }
    fn owns_agent(&self, owner: &str, app: &Path) -> bool {
        if self.get("Label").is_some_and(|label| {
            label == owner || (valid_id(&label) && label.starts_with(&format!("{owner}.")))
        }) || self.get("AssociatedBundleIdentifiers").as_deref() == Some(owner)
            || self
                .strings("AssociatedBundleIdentifiers")
                .flatten()
                .any(|id| id == owner)
        {
            return true;
        }
        // launchd uses argv[0] as the executable only if Program is absent.
        // Preserve array positions even when an element has the wrong type.
        let program = if self.contains_key("Program") {
            self.get("Program")
        } else {
            self.strings("ProgramArguments").next().flatten()
        };
        program.is_some_and(|program| {
            let path = Path::new(&program);
            path.starts_with(app)
                && inspect(path).is_ok_and(|(m, _)| m.is_file() && m.mode() & 0o111 != 0)
        })
    }
}

fn valid_path(path: &Path) -> bool {
    path.to_str().is_some_and(|s| {
        s.len() <= 4096
            && s.starts_with('/')
            && !s.chars().any(char::is_control)
            && s[1..].split('/').all(|p| !matches!(p, "" | "." | ".."))
    })
}
fn valid_id(id: &str) -> bool {
    id.len() < 256
        && id.contains('.')
        && id.split('.').all(|s| {
            !s.is_empty()
                && !s.starts_with('-')
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}
fn leaf(path: &Path) -> &str {
    path.file_name().and_then(|s| s.to_str()).unwrap_or("")
}
fn app_name(s: &str) -> Option<&str> {
    s.to_ascii_lowercase()
        .match_indices(".app")
        .find_map(|(i, _)| {
            let rest = &s[i + 4..];
            (rest.is_empty() || (rest.len() > 1 && rest.starts_with(['.', '-']))).then_some(&s[..i])
        })
}
fn package(s: &str) -> bool {
    app_name(s).is_some()
        || s.rsplit_once('.').is_some_and(|(_, ext)| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "bundle"
                    | "framework"
                    | "plugin"
                    | "appex"
                    | "xpc"
                    | "kext"
                    | "prefpane"
                    | "pkg"
                    | "qlgenerator"
                    | "mdimporter"
                    | "saver"
                    | "service"
                    | "action"
            )
        })
}
fn helper(s: &str) -> bool {
    s.split([' ', '.', '_', '-']).any(|word| {
        matches!(
            word.split('(')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str(),
            "helper" | "helpers"
        )
    })
}
fn possible(path: &Path) -> bool {
    valid_path(path)
        && app_name(leaf(path)).is_some()
        && !path
            .ancestors()
            .skip(1)
            .any(|p| package(leaf(p)) || leaf(p).starts_with(".cublet-uninstall-"))
}
fn identity(m: &Metadata) -> io::Result<String> {
    let birth = m.created()?.duration_since(UNIX_EPOCH).map_or_else(
        |e| -(e.duration().as_nanos() as i128),
        |d| d.as_nanos() as i128,
    );
    Ok(format!("{}:{}:{birth}", m.dev() as i32, m.ino()))
}

#[derive(Clone, serde::Serialize)]
struct Mark {
    path: PathBuf,
    fingerprint: String,
}
impl Mark {
    fn key(&self) -> &str {
        self.fingerprint.rsplitn(5, ':').last().unwrap()
    }
    fn verify(&self) -> Result<()> {
        if inspect(&self.path).is_ok_and(|(_, current)| current.fingerprint == self.fingerprint) {
            Ok(())
        } else {
            Err(CHANGED.into())
        }
    }
}
// Keep the wire fingerprint identical to application_disposal's descriptor
// checks: ancestor identities and a revision of only the final object.
fn inspect(path: &Path) -> io::Result<(Metadata, Mark)> {
    if !valid_path(path) {
        return Err(io::Error::other(CHANGED));
    }
    let mut fingerprint = String::new();
    let mut current = PathBuf::from("/");
    for part in path.iter().skip(1) {
        current.push(part);
        let m = fs::symlink_metadata(&current)?;
        if m.is_symlink() || m.st_flags() & 0x40000000 != 0 {
            return Err(io::Error::other("符号链接及云端占位文件受保护"));
        }
        fingerprint.push_str(&identity(&m)?);
        if current == path {
            if path.canonicalize()?.as_os_str() != path.as_os_str() {
                return Err(io::Error::other(CHANGED));
            }
            let nanos = |s: i64, n: i64| i128::from(s) * 1_000_000_000 + i128::from(n);
            fingerprint.push_str(&format!(
                ":{}:{}:{}:{}",
                m.mode(),
                m.len(),
                nanos(m.mtime(), m.mtime_nsec()),
                nanos(m.ctime(), m.ctime_nsec())
            ));
            return Ok((
                m,
                Mark {
                    path: path.to_owned(),
                    fingerprint,
                },
            ));
        }
        if !m.is_dir() {
            return Err(io::Error::other(CHANGED));
        }
        fingerprint.push('/');
    }
    Err(io::Error::other(CHANGED))
}

fn read_plist(path: &Path, limit: u64) -> io::Result<(Vec<u8>, Mark)> {
    let (m, mark) = inspect(path)?;
    if !m.is_file() || m.len() > limit {
        return Err(io::Error::other("应用的 Info.plist 无效"));
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW_ANY | libc::O_NONBLOCK)
        .open(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() || identity(&m)? != identity(&opened)? {
        return Err(io::Error::other(CHANGED));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit || mark.verify().is_err() {
        return Err(io::Error::other(CHANGED));
    }
    Ok((bytes, mark))
}
fn identifier(bytes: &[u8]) -> Option<String> {
    match plist::bundle_identifier(bytes) {
        plist::PlistLookup::Recognized(Some(id)) => Some(id),
        _ => cf::Dictionary::parse(bytes)?.get("CFBundleIdentifier"),
    }
}

struct Bundle {
    info: cf::Dictionary,
    marks: Vec<Mark>,
    uid: u32,
    identity: String,
}
fn bundle(path: &Path, limit: u64) -> io::Result<Bundle> {
    let (m, root) = inspect(path)?;
    if !m.is_dir() {
        return Err(io::Error::other("应用包必须是普通目录"));
    }
    let (data, info_mark) = read_plist(&path.join("Contents/Info.plist"), limit)?;
    let info = cf::Dictionary::parse(&data)
        .ok_or_else(|| io::Error::other("无法验证应用的 Info.plist"))?;
    let exe = info.get("CFBundleExecutable").unwrap_or_default();
    let display = info
        .get("CFBundleDisplayName")
        .filter(|s| !s.trim().is_empty())
        .or_else(|| info.get("CFBundleName"));
    if info.get("CFBundlePackageType").as_deref() != Some("APPL")
        || matches!(exe.as_str(), "" | "." | "..")
        || exe.contains('/')
        || exe.chars().any(char::is_control)
        || helper(&exe)
        || display.is_some_and(|s| helper(&s))
    {
        return Err(io::Error::other("无法验证独立应用包及其可执行文件"));
    }
    let (executable, exe_mark) = inspect(&path.join("Contents/MacOS").join(exe))?;
    if !executable.is_file() || executable.mode() & 0o111 == 0 {
        return Err(io::Error::other("应用缺少有效的可执行文件"));
    }
    Ok(Bundle {
        info,
        marks: vec![root, info_mark, exe_mark],
        uid: m.uid(),
        identity: identity(&m)?,
    })
}
fn command(cmd: &mut Command, ms: u64) -> Result<Vec<u8>> {
    let out = bounded_output(
        cmd.stdin(Stdio::null()).env("LC_ALL", "en_US.UTF-8"),
        Duration::from_millis(ms),
    )?;
    if !(out.status.success()
        || cmd.get_program() == "/usr/sbin/lsof" && out.status.code() == Some(1))
        || (!out.stderr.is_empty() && cmd.get_program() != "/usr/bin/codesign")
    {
        return Err("Incomplete native application inspection".into());
    }
    Ok(out.stdout)
}
fn spotlight(query: &str, ms: u64) -> Result<Vec<PathBuf>> {
    let output = command(Command::new("/usr/bin/mdfind").args(["-0", query]), ms)?;
    if ms == 2500 && output.len() > 4 << 20 {
        return Err(INCOMPLETE.into());
    }
    let paths = std::str::from_utf8(&output).map_err(|_| INCOMPLETE)?;
    Ok(paths
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect())
}
fn measure(path: &Path) -> Option<u64> {
    let output = command(Command::new("/usr/bin/du").arg("-skxP").arg(path), 3000).ok()?;
    std::str::from_utf8(&output)
        .ok()?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)
}
fn comparison(path: &str) -> String {
    cf::fold(
        if path.starts_with("/System/Volumes/Data/") {
            &path["/System/Volumes/Data".len()..]
        } else {
            path
        },
        false,
    )
}
fn in_use(open: &[String], path: &Path, app: bool) -> bool {
    let target = comparison(&path.to_string_lossy());
    let translocated = format!("/d/{}/", leaf(Path::new(&target)));
    open.iter().any(|p| {
        Path::new(p).starts_with(&target)
            || (app && p.contains("/apptranslocation/") && p.contains(&translocated))
    })
}
fn open_paths(targets: &[&Path]) -> Result<Vec<String>> {
    if targets.is_empty() {
        return Ok(vec![]);
    }
    let mut cmd = Command::new("/usr/sbin/lsof");
    cmd.args(["-nP", "-F0fn"]);
    let mut files = Vec::new();
    for &path in targets.iter().copied().collect::<HashSet<_>>().iter() {
        let (m, _) = inspect(path).map_err(|_| UNKNOWN)?;
        if m.is_dir() {
            cmd.arg("+D").arg(path);
        } else if m.is_file() {
            files.push(path)
        } else {
            return Err(UNKNOWN.into());
        }
    }
    cmd.arg("--").args(files);
    // Run the two snapshots together so a deep lsof walk does not age ps.
    let (ps, opened) = std::thread::scope(|scope| {
        let ps =
            scope.spawn(|| command(Command::new("/bin/ps").args(["-axww", "-o", "comm="]), 3000));
        let opened = command(&mut cmd, 6000);
        (ps.join().map_err(|_| UNKNOWN), opened)
    });
    let ps = ps??;
    let mut paths = std::str::from_utf8(&ps)
        .map_err(|_| UNKNOWN)?
        .lines()
        .map(str::trim_start)
        .filter(|s| s.starts_with('/'))
        .map(comparison)
        .collect::<Vec<_>>();
    if paths.is_empty() {
        return Err(UNKNOWN.into());
    }
    let opened = opened?;
    let output = std::str::from_utf8(&opened).map_err(|_| UNKNOWN)?;
    if !output.is_empty() {
        let pid = output
            .split_once('\0')
            .and_then(|(field, _)| field.strip_prefix('p'))
            .ok_or(UNKNOWN)?;
        if pid.parse::<u32>().is_err() {
            return Err(UNKNOWN.into());
        }
        paths.extend(
            output
                .split('\0')
                .filter_map(|f| f.strip_prefix('n'))
                .filter(|s| s.starts_with('/'))
                .map(comparison),
        );
    }
    Ok(paths)
}

#[derive(Default)]
struct Walk {
    paths: BTreeSet<PathBuf>,
    notices: BTreeSet<&'static str>,
    directories: usize,
}
// The copy audit includes backups, aliases and build trees. Ordinary files
// must not exhaust its directory budget. Discovery has a separate entry cap.
fn walk(root: &Path, copies: bool) -> Walk {
    let mut result = Walk::default();
    let started = Instant::now();
    let mut queue = VecDeque::from([(root.to_owned(), 0)]);
    let mut count = 0;
    let cap = if copies { MAX_SEARCH } else { INVENTORY };
    let limit = "部分应用目录达到读取上限，已保留找到的应用。";
    while let Some((dir, depth)) = queue.pop_front() {
        if result.directories >= if copies { MAX_SEARCH } else { 2000 }
            || started.elapsed() > Duration::from_secs(5)
        {
            result.notices.insert(limit);
            break;
        }
        result.directories += 1;
        let entries = match inspect(&dir).and_then(|_| fs::read_dir(&dir)) {
            Ok(entries) => entries,
            Err(e) if dir == root && e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                result
                    .notices
                    .insert("部分应用目录暂时无法读取，请检查访问权限后刷新。");
                continue;
            }
        };
        for entry in entries {
            count += 1;
            if (!copies && count > 12000) || started.elapsed() > Duration::from_secs(5) {
                result.notices.insert(limit);
                return result;
            }
            let Ok((path, kind)) = entry.and_then(|e| Ok((e.path(), e.file_type()?))) else {
                result
                    .notices
                    .insert("部分应用目录暂时无法读取，请检查访问权限后刷新。");
                continue;
            };
            if !(kind.is_dir() || copies && kind.is_symlink()) {
                continue;
            }
            let name = leaf(&path);
            if possible(&path) {
                if result.paths.len() >= cap {
                    result
                        .notices
                        .insert("应用候选数量达到上限，已保留找到的应用。");
                    return result;
                }
                result.paths.insert(path);
            } else if kind.is_dir()
                && !package(name)
                && !name.starts_with(".cublet-uninstall-")
                && (copies
                    || !(name.starts_with('.')
                        || matches!(
                            name,
                            "node_modules" | "target" | "build" | "dist" | "DerivedData"
                        )))
            {
                if depth >= 16 {
                    result
                        .notices
                        .insert("部分应用目录超过搜索深度，已保留找到的应用。");
                } else if queue.len() < MAX_SEARCH {
                    queue.push_back((path, depth + 1))
                } else {
                    result.notices.insert(limit);
                }
            }
        }
    }
    result
}

fn description(path: &Path) -> io::Result<(String, Value)> {
    if !possible(path) || helper(app_name(leaf(path)).unwrap_or_default()) {
        return Err(io::Error::other("Not standalone"));
    }
    let app = bundle(path, 2 << 20)?;
    let text = |key| {
        app.info
            .get(key)
            .filter(|s| s.len() < 1024 && !s.chars().any(char::is_control) && !s.trim().is_empty())
            .map(|s| s.trim().to_string())
    };
    let name = text("CFBundleDisplayName")
        .or_else(|| text("CFBundleName"))
        .unwrap_or_else(|| app_name(leaf(path)).unwrap().into());
    if helper(&name) {
        return Err(io::Error::other("Helper"));
    }
    let mut row = json!({"path":path,"name":name,"bundleBytes":0,"supportBytes":0,
        "bundleBytesKnown":false,"measurement":"unknown","sharedData":false});
    if let Some(id) = text("CFBundleIdentifier") {
        row["bundleId"] = json!(id)
    }
    if let Some(version) = text("CFBundleShortVersionString").or_else(|| text("CFBundleVersion")) {
        row["version"] = json!(version)
    }
    Ok((app.identity, row))
}

#[derive(Default)]
struct Discovery {
    started: Option<Instant>,
    baseline: Walk,
    metadata: HashMap<PathBuf, (String, Value)>,
    queries: VecDeque<(String, Vec<PathBuf>, BTreeSet<&'static str>)>,
}

pub(crate) struct ApplicationSession {
    home: PathBuf,
    roots: [PathBuf; 2],
    executable: PathBuf,
    discovery: Discovery,
    known: BTreeSet<PathBuf>,
    overflow: bool,
    plans: VecDeque<Plan>,
    receipts: VecDeque<Receipt>,
    #[cfg(test)]
    fixture: Option<Fixture>,
}
impl ApplicationSession {
    pub(crate) fn launch() -> Result<Self> {
        let home = dirs::home_dir()
            .ok_or("Cannot locate home directory")?
            .canonicalize()
            .map_err(|e| e.to_string())?;
        if !valid_path(&home) {
            return Err("Invalid home directory".into());
        }
        Ok(Self {
            roots: ["/Applications".into(), home.join("Applications")],
            home,
            executable: std::env::current_exe().map_err(|e| e.to_string())?,
            discovery: Discovery::default(),
            known: BTreeSet::new(),
            overflow: false,
            plans: VecDeque::new(),
            receipts: VecDeque::new(),
            #[cfg(test)]
            fixture: None,
        })
    }
    fn indexed(&self, query: &str, ms: u64) -> Result<Vec<PathBuf>> {
        #[cfg(test)]
        if let Some(f) = &self.fixture {
            return f.index.clone();
        }
        spotlight(query, ms)
    }
    fn discover(&mut self, query: &str, refresh: bool) -> (Vec<Value>, BTreeSet<&'static str>) {
        if refresh
            || self
                .discovery
                .started
                .is_none_or(|at| at.elapsed() >= Duration::from_secs(15))
        {
            let mut base = Walk::default();
            for root in &self.roots {
                let found = walk(root, false);
                base.paths.extend(found.paths);
                base.notices.extend(found.notices);
            }
            self.discovery = Discovery {
                started: Some(Instant::now()),
                baseline: base,
                ..Default::default()
            };
        }
        let d = &self.discovery;
        if let Some((_, paths, notices)) = d.queries.iter().find(|(q, _, _)| q == query) {
            return (
                paths.iter().map(|p| d.metadata[p].1.clone()).collect(),
                notices.clone(),
            );
        }
        let mut notices = d.baseline.notices.clone();
        let mut candidates = d.baseline.paths.clone();
        let mut predicate =
            r#"kMDItemContentTypeTree == "com.apple.application-bundle""#.to_owned();
        if !query.is_empty() {
            let q = query
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('*', "\\*");
            predicate.push_str(&format!(r#" && (kMDItemDisplayName == "*{q}*"cd || kMDItemFSName == "*{q}*"cd || kMDItemCFBundleIdentifier == "*{q}*"cd)"#));
        }
        match self.indexed(&predicate, 2500) {
            Ok(paths) => {
                for path in paths.into_iter().filter(|p| possible(p)) {
                    if candidates.len() >= INVENTORY && !candidates.contains(&path) {
                        notices.insert("应用候选数量达到上限，已保留找到的应用。");
                        break;
                    }
                    candidates.insert(path);
                }
            }
            Err(_) => {
                notices.insert("Spotlight 暂时不可用；已显示应用目录中找到的结果，可刷新重试。");
            }
        }
        let start = Instant::now();
        let needle = cf::fold(query, true);
        let mut seen = HashSet::new();
        let mut paths = Vec::new();
        let d = &mut self.discovery;
        for path in candidates {
            if start.elapsed() > Duration::from_secs(5) {
                notices.insert("部分应用信息尚未读完，已保留找到的应用；可刷新重试。");
                break;
            }
            if !d.metadata.contains_key(&path) {
                if d.metadata.len() >= INVENTORY {
                    notices.insert("应用结果达到显示上限，请输入名称或标识缩小搜索范围。");
                    break;
                }
                match description(&path) {
                    Ok(meta) => {
                        d.metadata.insert(path.clone(), meta);
                    }
                    Err(e) => {
                        if e.kind() == io::ErrorKind::PermissionDenied {
                            notices.insert("部分应用信息无法读取，请检查访问权限后刷新。");
                        }
                        continue;
                    }
                }
            }
            let (identity, row) = &d.metadata[&path];
            if !seen.insert(identity.clone())
                || (!needle.is_empty()
                    && !["name", "path", "bundleId"].iter().any(|k| {
                        row[k]
                            .as_str()
                            .is_some_and(|v| cf::fold(v, true).contains(&needle))
                    }))
            {
                continue;
            }
            if self.known.len() < INVENTORY {
                self.known.insert(path.clone());
            } else if !self.known.contains(&path) {
                self.overflow = true
            }
            paths.push(path);
        }
        paths.sort_by_cached_key(|p| {
            (
                cf::fold(d.metadata[p].1["name"].as_str().unwrap(), false),
                p.clone(),
            )
        });
        let rows = paths.iter().map(|p| d.metadata[p].1.clone()).collect();
        if d.queries.len() >= 32 {
            d.queries.pop_front();
        }
        d.queries
            .push_back((query.to_owned(), paths, notices.clone()));
        (rows, notices)
    }
    pub(crate) fn search(
        &mut self,
        query: &str,
        refresh: bool,
        offset: usize,
        limit: usize,
    ) -> Result<Value> {
        if query.chars().any(char::is_control) || query.chars().count() > 512 {
            return Err("应用搜索内容无效".into());
        }
        let query = query.trim();
        let (rows, notices) = self.discover(query, refresh);
        let total = rows.len();
        let mut applications = rows
            .into_iter()
            .skip(offset)
            .take(limit)
            .collect::<Vec<_>>();
        if !query.is_empty() && total <= 12 {
            for chunk in applications.chunks_mut(4) {
                std::thread::scope(|scope| {
                    for row in chunk {
                        scope.spawn(move || {
                            if let Some(bytes) = measure(Path::new(row["path"].as_str().unwrap())) {
                                row["bundleBytes"] = json!(bytes);
                                row["bundleBytesKnown"] = json!(true);
                            }
                        });
                    }
                });
            }
        }
        Ok(
            json!({"total":total,"applications":applications,"partial":!notices.is_empty(),"notices":notices}),
        )
    }

    fn validate(&self, path: &Path) -> Result<(Bundle, String)> {
        if !possible(path)
            || helper(app_name(leaf(path)).unwrap())
            || !(self.roots.iter().any(|p| path.starts_with(p))
                || (path.starts_with(&self.home) && self.known.contains(path)))
            || path.starts_with(self.home.join("Library"))
            || path.iter().any(|p| p == ".Trash" || p == ".Trashes")
        {
            return Err("仅支持 Applications 目录或已发现的本地独立 macOS 应用".into());
        }
        if self.executable.starts_with(path) {
            return Err("磁盘管家自身受保护".into());
        }
        let app = bundle(path, MAX_PLIST).map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                "应用已不存在，请重新扫描".into()
            } else {
                e.to_string()
            }
        })?;
        if app.uid != unsafe { libc::getuid() } {
            return Err("其他用户拥有的应用受保护".into());
        }
        let id = app
            .info
            .get("CFBundleIdentifier")
            .filter(|id| valid_id(id))
            .ok_or("无法验证独立应用包及其可执行文件")?;
        if id.eq_ignore_ascii_case(OWN) {
            let own = self
                .executable
                .ancestors()
                .find(|p| leaf(p).to_ascii_lowercase().ends_with(".app"));
            if !own.is_some_and(|own| {
                inspect(&self.executable).is_ok()
                    && bundle(own, MAX_PLIST).is_ok_and(|b| {
                        b.identity != app.identity
                            && b.info
                                .get("CFBundleIdentifier")
                                .is_some_and(|s| s.eq_ignore_ascii_case(OWN))
                    })
            }) {
                return Err("磁盘管家自身受保护".into());
            }
        }
        Ok((app, id))
    }
}

fn uuid() -> Result<String> {
    let mut s = cleanup_disposition::nonce()
        .map_err(|e| e.to_string())?
        .into_bytes();
    s[12] = b'4';
    s[16] = b"89ab"[(s[16] & 3) as usize];
    let s = String::from_utf8(s).unwrap();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &s[..8],
        &s[8..12],
        &s[12..16],
        &s[16..20],
        &s[20..]
    ))
}

#[derive(Clone)]
struct Entry {
    id: String,
    path: PathBuf,
    kind: &'static str,
    owner: String,
    evidence: &'static str,
    directory: bool,
    marks: Vec<Mark>,
    seal: Option<String>,
    blocked: Option<String>,
    shared_with: Vec<PathBuf>,
}
impl Entry {
    fn new(
        path: PathBuf,
        kind: &'static str,
        owner: &str,
        evidence: &'static str,
        directory: bool,
    ) -> Result<Self> {
        Ok(Self {
            id: uuid()?,
            path,
            kind,
            owner: owner.into(),
            evidence,
            directory,
            marks: vec![],
            seal: None,
            blocked: None,
            shared_with: vec![],
        })
    }
    fn strong(&self) -> bool {
        !matches!(
            self.evidence,
            NAME_ONLY | GROUP | UNVERIFIED | UNVERIFIED_AGENT
        )
    }
    fn selectable(&self) -> bool {
        self.strong() || self.evidence == NAME_ONLY
    }
    fn other_id(&self) -> Option<&str> {
        let name = leaf(&self.path);
        (self.evidence == NAME_ONLY && valid_id(name) && !name.eq_ignore_ascii_case(&self.owner))
            .then_some(name)
    }
    fn block(&mut self, reason: impl Into<String>) {
        self.blocked.get_or_insert_with(|| reason.into());
    }
    fn verify(&self) -> Result<()> {
        if self.marks.is_empty() {
            return Err(CHANGED.into());
        }
        self.marks.iter().try_for_each(Mark::verify)
    }
    fn stamps(&self) -> Result<Vec<Stamp>> {
        // Stamp deliberately exposes only the same Deserialize boundary as RPC.
        serde_json::from_value(json!(self.marks)).map_err(|e| e.to_string())
    }
    fn render(&self, app: &Path, removed: bool, bytes: u64) -> Value {
        let already_removed = self.kind == "app" && removed;
        let mut item = json!({"id":self.id,"path":self.path,"name":leaf(&self.path),"kind":self.kind,"bytes":bytes,"appPath":app,
            "protected":self.blocked.is_some(),"defaultChecked":self.kind=="app" && !already_removed && self.blocked.is_none()});
        if !self.owner.is_empty() {
            item["ownerId"] = json!(self.owner);
            item["evidence"] = json!(self.evidence);
            item["evidenceStrength"] = json!(if self.strong() { "strong" } else { "weak" });
        }
        if let Some(reason) = &self.blocked {
            item["blockedReason"] = json!(reason)
        }
        if already_removed {
            item["alreadyRemoved"] = json!(true)
        }
        if self.kind != "app" {
            item["shared"] = json!(
                self.evidence == GROUP
                    || self.blocked.as_deref() == Some(SHARED)
                    || !self.shared_with.is_empty()
            );
            if !self.shared_with.is_empty() {
                item["sharedWithAppPaths"] = json!(self.shared_with)
            }
            match self.blocked.as_deref() {
                Some(SHARED) => item["copyProtection"] = json!("shared"),
                Some(INCOMPLETE) => item["copyProtection"] = json!("unavailable"),
                _ => {}
            }
        }
        item
    }
}
struct Group {
    app: Entry,
    identity: String,
    related: Vec<Entry>,
    removed: bool,
}
impl Group {
    fn entries(&self) -> impl Iterator<Item = &Entry> {
        std::iter::once(&self.app).chain(&self.related)
    }
}
struct Plan {
    id: String,
    created: Instant,
    groups: Vec<Group>,
    policy: Disposition,
}
struct Receipt {
    plan: Plan,
    created: Instant,
    selected: HashSet<String>,
    removed: HashSet<PathBuf>,
    result: Value,
}
type Warnings = BTreeSet<String>;

fn writable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes())
        .is_ok_and(|s| unsafe { libc::access(s.as_ptr(), libc::W_OK) == 0 })
}
fn darwin_directories() -> Result<BTreeSet<PathBuf>> {
    let mut dirs = BTreeSet::new();
    for key in ["DARWIN_USER_CACHE_DIR", "DARWIN_USER_TEMP_DIR"] {
        let bytes = command(Command::new("/usr/bin/getconf").arg(key), 3000)?;
        let path = Path::new(std::str::from_utf8(&bytes).map_err(|_| CHANGED)?.trim())
            .canonicalize()
            .map_err(|_| CHANGED)?;
        let (m, _) = inspect(&path).map_err(|_| CHANGED)?;
        if !path.starts_with("/private/var/folders")
            || !m.is_dir()
            || m.uid() != unsafe { libc::getuid() }
            || !writable(&path)
        {
            return Err(CHANGED.into());
        }
        dirs.insert(path);
    }
    Ok(dirs)
}
fn check_related(m: &Metadata, directory: bool) -> Result<()> {
    if (directory && !m.is_dir()) || (!directory && (!m.is_file() || m.nlink() != 1)) {
        return Err("项目类型不符合预期，关联数据受保护".into());
    }
    if m.uid() != unsafe { libc::getuid() } {
        return Err("其他用户拥有的关联数据受保护".into());
    }
    Ok(())
}

fn children(path: &Path, cap: usize, warning: &str, warnings: &mut Warnings) -> Vec<PathBuf> {
    let entries = match inspect(path).and_then(|_| fs::read_dir(path)) {
        Ok(e) => e,
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                warnings.insert(warning.into());
            }
            return vec![];
        }
    };
    let mut paths = vec![];
    for entry in entries.take(cap + 1) {
        if paths.len() == cap {
            warnings.insert(warning.into());
            break;
        }
        if let Ok(entry) = entry {
            paths.push(entry.path())
        } else {
            warnings.insert(warning.into());
        }
    }
    paths.sort();
    paths
}
fn byhost(name: &str, id: &str) -> bool {
    name.strip_prefix(id)
        .and_then(|s| s.strip_prefix('.'))
        .and_then(|s| s.strip_suffix(".plist"))
        .is_some_and(|s| {
            s.len() == 36
                && s.bytes().enumerate().all(|(i, b)| {
                    if matches!(i, 8 | 13 | 18 | 23) {
                        b == b'-'
                    } else {
                        b.is_ascii_hexdigit()
                    }
                })
        })
}

struct Related<'a> {
    library: PathBuf,
    group: &'a mut Group,
    seen: HashSet<PathBuf>,
    warnings: &'a mut Warnings,
}
impl Related<'_> {
    fn add(
        &mut self,
        path: PathBuf,
        kind: &'static str,
        directory: bool,
        owner: &str,
        evidence: &'static str,
    ) -> Result<()> {
        if self.seen.len() >= 1024 {
            self.warnings
                .insert("关联项目候选达到检查上限，部分位置未列出".into());
            return Ok(());
        }
        if !self.seen.insert(path.clone()) {
            return Ok(());
        }
        let mut row = Entry::new(path, kind, owner, evidence, directory)?;
        match inspect(&row.path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => row.block(e.to_string()),
            Ok((m, mark)) => {
                if let Err(reason) = check_related(&m, directory) {
                    row.block(reason)
                } else {
                    row.marks.push(mark);
                    if evidence == UNVERIFIED_AGENT {
                        if let Ok((data, current)) = read_plist(&row.path, MAX_PLIST) {
                            if current.fingerprint == row.marks[0].fingerprint
                                && cf::Dictionary::parse(&data).is_some_and(|dict| {
                                    dict.owns_agent(owner, &self.group.app.path)
                                })
                            {
                                row.evidence = LAUNCH_AGENT;
                            }
                        }
                    } else if evidence == UNVERIFIED {
                        let meta = row.path.join(".com.apple.containermanagerd.metadata.plist");
                        if let Ok((data, mark)) = read_plist(&meta, MAX_PLIST) {
                            if cf::Dictionary::parse(&data)
                                .and_then(|d| d.get("MCMMetadataIdentifier"))
                                .as_deref()
                                == Some(owner)
                            {
                                row.evidence = CONTAINER;
                                row.marks.push(mark);
                            }
                        }
                    }
                }
            }
        }
        if self.group.app.owner.eq_ignore_ascii_case(OWN) {
            row.block("磁盘管家当前使用的关联数据受保护")
        }
        match row.evidence {
            GROUP => row.block("应用组容器可能由多个应用使用，成员未核实，数据受保护"),
            UNVERIFIED => row.block("沙盒容器归属无法核实"),
            UNVERIFIED_AGENT => row.block("无法核实启动代理归属，文件受保护"),
            NAME_ONLY => {
                self.warnings.insert(format!(
                    "{} 仅匹配应用名称，可能包含共享数据，默认不勾选",
                    row.path.display()
                ));
            }
            _ => {}
        }
        self.group.related.push(row);
        Ok(())
    }
    fn collect(&mut self, info: &cf::Dictionary) -> Result<()> {
        let app = self.group.app.path.clone();
        let id = self.group.app.owner.clone();
        if id.eq_ignore_ascii_case("com.apple") || id.to_ascii_lowercase().starts_with("com.apple.")
        {
            return Ok(());
        }
        let contents = app.join("Contents");
        let mut owners = vec![id.clone()];
        let mut helpers = 0;
        for dir in ["Frameworks", "Helpers"] {
            for helper in children(
                &contents.join(dir),
                256,
                "辅助应用元数据检查不完整",
                self.warnings,
            ) {
                if !leaf(&helper).to_ascii_lowercase().ends_with(".app") {
                    continue;
                }
                let Ok((m, root)) = inspect(&helper) else {
                    continue;
                };
                if !m.is_dir() {
                    continue;
                }
                let Ok((data, mark)) = read_plist(&helper.join("Contents/Info.plist"), MAX_PLIST)
                else {
                    self.warnings.insert("部分辅助应用标识无法核实".into());
                    continue;
                };
                let Some(owner) = identifier(&data).filter(|s| {
                    valid_id(s)
                        && s.to_ascii_lowercase()
                            .starts_with(&(id.to_ascii_lowercase() + "."))
                }) else {
                    continue;
                };
                if helpers >= 32 {
                    self.warnings
                        .insert("辅助应用标识达到检查上限，部分关联位置未列出".into());
                    break;
                }
                helpers += 1;
                self.group.app.marks.extend([root, mark]);
                if !owners.contains(&owner) {
                    owners.push(owner)
                }
            }
        }
        for owner in &owners {
            for (kind, dir, suffix, directory) in [
                ("cache", "Caches", "", true),
                ("logs", "Logs", "", true),
                ("logs", "Logs", ".log", false),
                ("preferences", "Preferences", ".plist", false),
                ("data", "Application Support", "", true),
                ("data", "HTTPStorages", "", true),
                ("data", "Saved Application State", ".savedState", true),
                ("data", "WebKit", "", true),
                ("data", "Cookies", ".binarycookies", false),
            ] {
                self.add(
                    self.library.join(dir).join(format!("{owner}{suffix}")),
                    kind,
                    directory,
                    owner,
                    if owner == &id {
                        "exact-bundle-id"
                    } else {
                        "embedded-helper-bundle-id"
                    },
                )?;
            }
            self.add(
                self.library
                    .join("LaunchAgents")
                    .join(format!("{owner}.plist")),
                "preferences",
                false,
                owner,
                UNVERIFIED_AGENT,
            )?;
        }
        let framework = contents.join("Frameworks/Squirrel.framework");
        let versions = children(
            &framework.join("Versions"),
            32,
            "更新器版本检查不完整",
            self.warnings,
        );
        for base in std::iter::once(framework).chain(versions) {
            if let Ok((m, mark)) = inspect(&base.join("Resources/ShipIt")) {
                if m.is_file() && m.mode() & 0o111 != 0 {
                    self.group.app.marks.push(mark);
                    self.add(
                        self.library.join("Caches").join(format!("{id}.ShipIt")),
                        "cache",
                        true,
                        &id,
                        "embedded-squirrel-updater",
                    )?;
                    break;
                }
            }
        }
        for path in children(
            &self.library.join("Preferences/ByHost"),
            MAX_SEARCH,
            "ByHost 偏好检查不完整",
            self.warnings,
        ) {
            if let Some(owner) = owners.iter().find(|s| byhost(leaf(&path), s)) {
                self.add(path, "preferences", false, owner, "exact-byhost-owner")?;
            }
        }
        let declarations = command(
            Command::new("/usr/bin/codesign")
                .args(["--display", "--entitlements", "-", "--"])
                .arg(&app),
            3000,
        )
        .ok()
        .and_then(|data| cf::Dictionary::parse(&data));
        if let Some(dict) = declarations {
            for group in dict.groups() {
                self.add(
                    self.library.join("Group Containers").join(group),
                    "data",
                    true,
                    &id,
                    GROUP,
                )?;
            }
        }
        match darwin_directories() {
            Ok(dirs) => {
                for dir in dirs {
                    for owner in &owners {
                        self.add(
                            dir.join(owner),
                            "cache",
                            true,
                            owner,
                            "darwin-current-user-exact-id",
                        )?;
                    }
                }
            }
            Err(_) => {
                self.warnings
                    .insert("当前用户的 Darwin 缓存或临时目录未能完整检查".into());
            }
        }
        self.add(
            self.library.join("Containers").join(&id),
            "data",
            true,
            &id,
            UNVERIFIED,
        )?;
        for name in [
            app_name(leaf(&app)).map(String::from),
            info.get("CFBundleName"),
            info.get("CFBundleDisplayName"),
        ]
        .into_iter()
        .flatten()
        {
            if !matches!(name.as_str(), "" | "." | "..")
                && name != id
                && name.len() <= 255
                && !name.contains('/')
                && !name.chars().any(char::is_control)
            {
                self.add(
                    self.library.join("Application Support").join(name),
                    "data",
                    true,
                    &id,
                    NAME_ONLY,
                )?;
            }
        }
        Ok(())
    }
}

// Within one operation only, reuse parsed IDs when the full plist fingerprint
// still matches. The paths and live index are always queried again.
#[derive(Default)]
struct Identifiers(HashMap<PathBuf, (String, String)>);
impl Identifiers {
    fn lookup(&mut self, path: PathBuf) -> io::Result<String> {
        if let Some((fingerprint, id)) = self.0.get(&path) {
            if inspect(&path)?.1.fingerprint == *fingerprint {
                return Ok(id.clone());
            }
        }
        let (data, mark) = read_plist(&path, MAX_PLIST)?;
        let id = identifier(&data)
            .filter(|s| valid_id(s))
            .ok_or_else(|| io::Error::other(INCOMPLETE))?
            .to_ascii_lowercase();
        if self.0.len() < MAX_SEARCH {
            self.0.insert(path, (mark.fingerprint, id.clone()));
        }
        Ok(id)
    }
}

#[derive(Default)]
struct Sharing {
    // Bundle identifier -> physical identity -> canonical path.
    copies: HashMap<String, BTreeMap<String, PathBuf>>,
    incomplete: bool,
    coverage: Vec<Value>,
}
impl Sharing {
    fn paths(&self, group: &Group, id: &str) -> Vec<PathBuf> {
        self.copies
            .get(&id.to_ascii_lowercase())
            .into_iter()
            .flatten()
            .filter(|(identity, _)| *identity != &group.identity)
            .map(|(_, p)| p.clone())
            .collect()
    }
    fn reason(&self, group: &Group, item: &Entry) -> Option<&'static str> {
        if !self.paths(group, &group.app.owner).is_empty() {
            return Some(SHARED);
        }
        if item
            .other_id()
            .is_some_and(|id| !self.paths(group, id).is_empty())
        {
            return Some("目录名称匹配另一个已安装应用的标识");
        }
        if !self.paths(group, &item.owner).is_empty() {
            return Some(SHARED);
        }
        self.incomplete.then_some(INCOMPLETE)
    }
}
impl ApplicationSession {
    fn sharing(
        &self,
        groups: &[&Group],
        prior: Option<&Sharing>,
        identifiers: &mut Identifiers,
    ) -> Sharing {
        let mut result = Sharing::default();
        if prior.is_none() {
            result
                .coverage
                .push(json!({"source":"past-inventory","partial":self.overflow}));
        }
        let ids = groups
            .iter()
            .flat_map(|g| g.entries())
            .flat_map(|e| [Some(e.owner.as_str()), e.other_id()])
            .flatten()
            .filter(|s| valid_id(s))
            .map(str::to_ascii_lowercase)
            .collect::<BTreeSet<_>>();
        let query = ids
            .iter()
            .map(|s| format!(r#"kMDItemCFBundleIdentifier == "{s}"c"#))
            .collect::<Vec<_>>()
            .join(" || ");
        let indexed = self.indexed(&query, 3000);
        result.incomplete = indexed.is_err();
        result
            .coverage
            .push(json!({"source":"live-index","partial":result.incomplete}));
        let mut candidates = BTreeMap::new();
        for path in indexed.unwrap_or_default() {
            if !valid_path(&path) {
                result.incomplete = true;
                continue;
            }
            if !possible(&path) {
                continue;
            }
            if candidates.len() >= MAX_SEARCH && !candidates.contains_key(&path) {
                result.incomplete = true;
                result
                    .coverage
                    .push(json!({"source":"live-index-budget","partial":true}));
                break;
            }
            candidates.insert(path, true);
        }
        if let Some(p) = prior {
            for id in &ids {
                if let Some(found) = p.copies.get(id) {
                    result.copies.insert(id.clone(), found.clone());
                }
            }
        } else {
            let mut broad = self.known.clone();
            for root in &self.roots {
                let found = walk(root, true);
                result.coverage.push(json!({"source":"application-root","root":root,"directories":found.directories,"partial":!found.notices.is_empty()}));
                broad.extend(found.paths);
            }
            for path in broad {
                if candidates.len() >= MAX_SEARCH && !candidates.contains_key(&path) {
                    result
                        .coverage
                        .push(json!({"source":"broad-candidate-budget","partial":true}));
                    break;
                }
                candidates.entry(path).or_insert(false);
            }
        }
        let count = candidates.len();
        let mut partial = false;
        let mut missing_index = false;
        for (path, indexed) in candidates {
            // Follow aliases only to identify a copy, never to authorize removal.
            let resolved = match path.canonicalize() {
                Ok(p) if !possible(&p) => continue,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                other => other,
            };
            let verify = || -> io::Result<()> {
                let canonical = resolved?;
                let (m, _) = inspect(&canonical)?;
                let id = identifiers.lookup(canonical.join("Contents/Info.plist"))?;
                if ids.contains(&id) {
                    let copies = result.copies.entry(id).or_default();
                    let p = copies
                        .entry(identity(&m)?)
                        .or_insert_with(|| canonical.clone());
                    if canonical < *p {
                        *p = canonical
                    }
                }
                Ok(())
            };
            if verify().is_err() {
                partial = true;
                missing_index |= indexed
            }
        }
        result
            .coverage
            .push(json!({"source":"candidate-metadata","partial":partial,"candidates":count}));
        if missing_index {
            result.incomplete = true;
            result
                .coverage
                .push(json!({"source":"live-index-metadata","partial":true}));
        }
        result
    }
    fn prepare(&self, path: PathBuf, warnings: &mut Warnings) -> Result<Group> {
        let mut app = Entry::new(path, "app", "", "verified-independent-bundle", true)?;
        let (bundle, id) = match self.validate(&app.path) {
            Ok(pair) => pair,
            Err(reason) => {
                app.block(reason);
                return Ok(Group {
                    app,
                    related: vec![],
                    identity: String::new(),
                    removed: false,
                });
            }
        };
        app.owner = id;
        app.marks = bundle.marks;
        let mut group = Group {
            app,
            related: vec![],
            identity: bundle.identity,
            removed: false,
        };
        Related {
            library: self.home.join("Library"),
            group: &mut group,
            seen: HashSet::new(),
            warnings,
        }
        .collect(&bundle.info)?;
        Ok(group)
    }
    fn recovery(
        &self,
        path: PathBuf,
        receipt: &Receipt,
        warnings: &mut Warnings,
    ) -> Result<Option<Group>> {
        let old = receipt
            .plan
            .groups
            .iter()
            .find(|g| g.app.path == path)
            .ok_or("恢复范围不属于之前的操作，请重新扫描")?;
        let failed = old
            .entries()
            .filter(|entry| {
                receipt.selected.contains(&entry.id)
                    && receipt.result["failures"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|f| f["path"] == json!(entry.path))
            })
            .collect::<Vec<_>>();
        if failed.is_empty() {
            return Ok(None);
        }
        if !receipt.removed.contains(&path) {
            if !failed.iter().any(|entry| entry.kind == "app") {
                return Err("该应用没有可恢复的已选失败项目".into());
            }
            old.app.verify()?;
            let mut fresh = self.prepare(path, warnings)?;
            fresh
                .related
                .retain(|e| failed.iter().any(|old| old.path == e.path));
            return Ok(Some(fresh));
        }
        absent(&path)?;
        let mut app = old.app.clone();
        app.id = uuid()?;
        app.blocked = None;
        app.marks.clear();
        app.seal = None;
        let mut related = vec![];
        for old in failed.into_iter().filter(|e| {
            e.kind != "app"
                && e.selectable()
                && !e.marks.is_empty()
                && e.shared_with.is_empty()
                && !app.owner.eq_ignore_ascii_case(OWN)
        }) {
            let mut item = old.clone();
            item.id = uuid()?;
            item.seal = None;
            item.blocked = None;
            item.shared_with.clear();
            let refresh = || -> Result<Mark> {
                let (m, mark) = inspect(&item.path).map_err(|_| CHANGED)?;
                if mark.key() != old.marks[0].key() {
                    return Err(CHANGED.into());
                }
                // The plist itself supplied the ownership proof. Never reapprove
                // edited contents in place after the app has been removed.
                if item.evidence == LAUNCH_AGENT && mark.fingerprint != old.marks[0].fingerprint {
                    return Err(CHANGED.into());
                }
                check_related(&m, item.directory)?;
                old.marks[1..].iter().try_for_each(Mark::verify)?;
                if item.evidence == CONTAINER {
                    let (data, _) =
                        read_plist(&old.marks[1].path, MAX_PLIST).map_err(|_| CHANGED)?;
                    if cf::Dictionary::parse(&data)
                        .and_then(|d| d.get("MCMMetadataIdentifier"))
                        .as_ref()
                        != Some(&item.owner)
                    {
                        return Err(CHANGED.into());
                    }
                }
                if !writable(item.path.parent().unwrap()) {
                    return Err("关联项目不可写".into());
                }
                Ok(mark)
            };
            match refresh() {
                Ok(mark) => item.marks[0] = mark,
                Err(reason) => item.block(reason),
            }
            if item.evidence == NAME_ONLY {
                warnings.insert(format!(
                    "{} 仅匹配应用名称，可能包含共享数据，默认不勾选",
                    item.path.display()
                ));
            }
            related.push(item);
        }
        if related.is_empty() {
            return Err("没有可恢复的已选关联项目，请重新扫描".into());
        }
        Ok(Some(Group {
            app,
            identity: old.identity.clone(),
            related,
            removed: true,
        }))
    }

    fn usage(&self, paths: &[&Path]) -> Result<Vec<String>> {
        #[cfg(test)]
        if let Some(f) = &self.fixture {
            return f.open.clone();
        }
        open_paths(paths).map_err(|_| UNKNOWN.into())
    }
    fn policy(&self) -> Result<Disposition> {
        #[cfg(test)]
        if let Some(f) = &self.fixture {
            return Ok(Disposition {
                mode: f.mode,
                revision: f.revision.clone(),
            });
        }
        cleanup_disposition::get()
    }
    fn protect(&self, groups: &mut [Group]) -> (Vec<Value>, Vec<Value>) {
        let paths = groups
            .iter()
            .flat_map(Group::entries)
            .filter(|e| !e.marks.is_empty() && e.blocked.is_none())
            .map(|e| e.path.as_path())
            .collect::<Vec<_>>();
        let usage = self.usage(&paths);
        let data = groups
            .iter()
            .filter(|g| g.related.iter().any(|e| !e.marks.is_empty()))
            .collect::<Vec<_>>();
        let mut identifiers = Identifiers::default();
        let batch = (!data.is_empty()).then(|| self.sharing(&data, None, &mut identifiers));
        let multiple = data.len() > 1;
        let mut coverage = batch
            .as_ref()
            .map(|s| s.coverage.clone())
            .unwrap_or_default();
        let mut copies = BTreeMap::new();
        for group in groups.iter_mut() {
            if group.identity.is_empty() {
                continue;
            }
            match &usage {
                Err(_) => group.app.block(UNKNOWN),
                Ok(paths) if !group.removed && in_use(paths, &group.app.path, true) => {
                    group.app.block(RUNNING)
                }
                _ => {}
            }
            let scoped = batch
                .as_ref()
                .filter(|s| {
                    s.incomplete && multiple && group.related.iter().any(|e| !e.marks.is_empty())
                })
                .map(|s| self.sharing(&[group], Some(s), &mut identifiers));
            if let Some(scope) = &scoped {
                for mut row in scope.coverage.clone() {
                    row["appPath"] = json!(group.app.path);
                    coverage.push(row)
                }
            }
            let evidence = scoped.as_ref().or(batch.as_ref());
            if let Some(s) = evidence.filter(|_| !group.related.is_empty()) {
                let paths = group
                    .entries()
                    .flat_map(|e| s.paths(group, &e.owner))
                    .collect::<BTreeSet<_>>();
                if !paths.is_empty() {
                    copies.insert(group.app.path.clone(), paths);
                }
            }
            for i in 0..group.related.len() {
                let item = &group.related[i];
                let reason = group
                    .app
                    .blocked
                    .as_deref()
                    .or_else(|| {
                        usage
                            .as_ref()
                            .ok()
                            .filter(|open| in_use(open, &item.path, false))
                            .map(|_| RUNNING)
                    })
                    .or_else(|| evidence.and_then(|e| e.reason(group, item)));
                if let Some(reason) = reason {
                    group.related[i].block(reason)
                }
            }
        }
        (
            coverage,
            copies
                .into_iter()
                .map(|(app, paths)| json!({"appPath":app,"paths":paths}))
                .collect(),
        )
    }
    pub(crate) fn preview(&mut self, paths: Vec<PathBuf>, retry: Option<&str>) -> Result<Value> {
        if !(1..=20).contains(&paths.len()) || !paths.iter().all(|p| valid_path(p)) {
            return Err("请选择 1 至 20 个有效的应用路径".into());
        }
        let policy = self.policy()?;
        self.receipts.retain(|r| r.created.elapsed() < TTL);
        let retry = retry
            .map(|id| {
                self.receipts
                    .iter()
                    .position(|r| r.plan.id == id)
                    .ok_or("恢复记录已失效，请重新扫描")
            })
            .transpose()?;
        self.discover("", true);
        let mut warnings = Warnings::new();
        let mut groups = vec![];
        let mut seen = HashSet::new();
        let mut identities = HashSet::new();
        for path in paths.into_iter().filter(|p| seen.insert(p.clone())) {
            let group = if let Some(index) = retry {
                let Some(g) = self.recovery(path, &self.receipts[index], &mut warnings)? else {
                    continue;
                };
                g
            } else {
                self.prepare(path, &mut warnings)?
            };
            if group.identity.is_empty() || identities.insert(group.identity.clone()) {
                groups.push(group)
            }
        }
        let (coverage, copies) = self.protect(&mut groups);
        // Keep one row per physical location, preserving the first app's ownership.
        let mut owners: HashMap<PathBuf, (usize, usize)> = HashMap::new();
        for i in 0..groups.len() {
            for entry in std::mem::take(&mut groups[i].related) {
                if let Some(&(g, e)) = owners.get(&entry.path) {
                    let app = groups[i].app.path.clone();
                    let shared = &mut groups[g].related[e];
                    shared.shared_with.push(app);
                    shared.block("多个所选应用使用此关联路径，数据受保护");
                } else {
                    owners.insert(entry.path.clone(), (i, groups[i].related.len()));
                    groups[i].related.push(entry);
                }
            }
        }
        let mut items = vec![];
        for group in &mut groups {
            let path = group.app.path.clone();
            let mut app_block: Option<String> = None;
            for entry in std::iter::once(&mut group.app).chain(&mut group.related) {
                if let Some(reason) = &app_block {
                    entry.block(reason.clone())
                }
                let mut bytes = 0;
                if !entry.marks.is_empty() {
                    if let Some(size) = measure(&entry.path) {
                        bytes = size
                    } else {
                        warnings.insert("部分项目无法估算大小，列表中的大小可能偏低".into());
                    }
                    if policy.mode == Mode::Permanent && entry.blocked.is_none() {
                        let sealed = entry
                            .verify()
                            .and_then(|_| application_disposal::seal(entry.stamps()?))
                            .and_then(|seal| {
                                entry.verify()?;
                                Ok(seal)
                            });
                        match sealed {
                            Ok(seal) => entry.seal = Some(seal),
                            Err(_) => entry.block("无法核实永久删除的目录边界，请重新预览"),
                        }
                    }
                }
                if entry.kind == "app" {
                    app_block = entry.blocked.clone()
                }
                items.push(entry.render(&path, group.removed, bytes));
            }
        }
        let id = uuid()?;
        let mut result = json!({"planId":id,"items":items,"mode":policy.mode,"warnings":warnings,"coverage":coverage});
        if !copies.is_empty() {
            result["sharedCopies"] = json!(copies)
        }
        self.plans.retain(|p| p.created.elapsed() < TTL);
        if self.plans.len() >= 16 {
            self.plans.pop_front();
        }
        self.plans.push_back(Plan {
            id,
            created: Instant::now(),
            groups,
            policy,
        });
        Ok(result)
    }

    fn remove(
        &self,
        group: &Group,
        entry: &Entry,
        mode: Mode,
        removed: &HashSet<PathBuf>,
        identifiers: &mut Identifiers,
    ) -> Result<()> {
        if let Some(reason) = &entry.blocked {
            return Err(reason.clone());
        }
        if entry
            .path
            .iter()
            .any(|s| s.to_string_lossy().starts_with(".cublet-uninstall-"))
        {
            return Err("中断操作的暂存项目受保护，请先检查恢复状态".into());
        }
        let app = entry.kind == "app";
        entry.verify()?;
        if !app && !removed.contains(&group.app.path) {
            return Err(if mode == Mode::Permanent {
                "请先永久删除对应应用"
            } else {
                "请先将对应应用移到废纸篓"
            }
            .into());
        }
        if in_use(&self.usage(&[&entry.path])?, &entry.path, app) {
            return Err(RUNNING.into());
        }
        if !app {
            if let Some(reason) = self
                .sharing(&[group], None, identifiers)
                .reason(group, entry)
            {
                return Err(reason.into());
            }
            absent(&group.app.path)?;
        }
        entry.verify()?;
        #[cfg(test)]
        if mode == Mode::Trash && self.fixture.is_some() {
            // Never put a fixture in the user's real Trash.
            fs::rename(&entry.path, self.home.join("Trash").join(&entry.id))
                .map_err(|e| e.to_string())?;
            return absent(&entry.path);
        }
        application_disposal::dispose(mode, entry.stamps()?, entry.seal.clone())?;
        absent(&entry.path)
    }

    #[cfg(test)]
    pub(crate) fn execute(
        &mut self,
        id: &str,
        ids: Vec<String>,
        mode: Mode,
        confirmed: bool,
    ) -> Result<Value> {
        self.execute_with_barrier(id, ids, mode, confirmed, |_| Ok(()))
    }

    pub(crate) fn execute_with_barrier(
        &mut self,
        id: &str,
        ids: Vec<String>,
        mode: Mode,
        confirmed: bool,
        before_remove: impl FnOnce(Vec<&Path>) -> Result<()>,
    ) -> Result<Value> {
        if !confirmed {
            return Err("Confirm the exact items and cleanup disposition".into());
        }
        let selected = ids.iter().cloned().collect::<HashSet<_>>();
        self.receipts.retain(|r| r.created.elapsed() < TTL);
        if let Some(receipt) = self.receipts.iter().find(|r| r.plan.id == id) {
            if receipt.plan.policy.mode != mode
                || selected != receipt.selected
                || ids.len() != selected.len()
            {
                return Err("选择与已完成的操作不一致，请重新预览".into());
            }
            return Ok(receipt.result.clone());
        }
        self.plans.retain(|p| p.created.elapsed() < TTL);
        let index = self
            .plans
            .iter()
            .position(|p| p.id == id)
            .ok_or("卸载预览已失效，请重新预览")?;
        let plan = &self.plans[index];
        let paths: Vec<_> = plan
            .groups
            .iter()
            .flat_map(Group::entries)
            .filter(|e| selected.contains(&e.id))
            .map(|e| e.path.as_path())
            .collect();
        if selected.is_empty() || ids.len() != selected.len() || paths.len() != selected.len() {
            return Err("请选择预览中的项目".into());
        }
        // Resolve paths from the validated plan only. Receipt replays never
        // reach the barrier, and a failed barrier leaves the preview usable.
        before_remove(paths)?;
        let policy = self.policy()?;
        let plan = self.plans.remove(index).unwrap();
        if plan.created.elapsed() >= TTL {
            return Err("卸载预览已失效，请重新预览".into());
        }
        if policy.mode != mode
            || plan.policy.mode != mode
            || plan.policy.revision != policy.revision
        {
            return Err("处理方式已变更或确认方式不匹配，请重新预览".into());
        }
        let mut removed = HashSet::new();
        let mut moved = vec![];
        let mut apps = vec![];
        let mut failures = vec![];
        let mut recoverable = false;
        let mut identifiers = Identifiers::default();
        // All bundles go first, even if the caller lists a data row first.
        for bundles in [true, false] {
            for group in &plan.groups {
                if bundles && group.removed {
                    if absent(&group.app.path).is_ok() {
                        removed.insert(group.app.path.clone());
                    }
                    continue;
                }
                for entry in group
                    .entries()
                    .filter(|e| (e.kind == "app") == bundles && selected.contains(&e.id))
                {
                    match self.remove(group, entry, mode, &removed, &mut identifiers) {
                        Ok(()) => {
                            moved.push(entry.path.clone());
                            if bundles {
                                apps.push(entry.path.clone());
                                removed.insert(entry.path.clone());
                            }
                        }
                        Err(message) => {
                            failures.push(json!({"path":entry.path,"message":message}));
                            recoverable |= !bundles
                                && removed.contains(&group.app.path)
                                && !entry.marks.is_empty()
                                && entry.shared_with.is_empty()
                                && entry.selectable();
                        }
                    }
                }
            }
        }
        if !apps.is_empty() {
            self.discovery = Discovery::default()
        }
        let mut result =
            json!({"mode":mode,"movedPaths":moved,"movedAppPaths":apps,"failures":failures});
        if recoverable {
            result["recoverableRelated"] = json!(true)
        }
        if self.receipts.len() >= 16 {
            self.receipts.pop_front();
        }
        self.receipts.push_back(Receipt {
            plan,
            created: Instant::now(),
            selected,
            removed,
            result: result.clone(),
        });
        Ok(result)
    }
}
fn absent(path: &Path) -> Result<()> {
    inspect(path.parent().ok_or(CHANGED)?).map_err(|_| CHANGED)?;
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        _ => Err("应用路径仍然存在，请重新预览".into()),
    }
}

#[cfg(test)]
struct Fixture {
    open: Result<Vec<String>>,
    index: Result<Vec<PathBuf>>,
    mode: Mode,
    revision: String,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    const ID: &str = "org.cublet.trackb.fixture";
    pub(crate) struct Temp(PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn app(path: &Path, id: &str) {
        let contents = path.join("Contents");
        fs::create_dir_all(contents.join("MacOS")).unwrap();
        let exe = contents.join("MacOS/Fixture");
        fs::write(&exe, b"fixture").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            contents.join("Info.plist"),
            format!(
                r#"<plist version="1.0"><dict>
            <key>CFBundlePackageType</key><string>APPL</string>
            <key>CFBundleExecutable</key><string>Fixture</string>
            <key>CFBundleIdentifier</key><string>{id}</string>
            <key>CFBundleDisplayName</key><string>Résumé &amp; Test</string>
            <key>CFBundleShortVersionString</key><string>1.2.3</string>
            </dict></plist>"#
            ),
        )
        .unwrap();
    }
    pub(crate) fn fixture(mode: Mode) -> (Temp, ApplicationSession, PathBuf) {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("app-service-{}", uuid().unwrap()));
        let home = root.join("home");
        let target = home.join("Applications/Example.app");
        app(&target, ID);
        fs::create_dir(home.join("Trash")).unwrap();
        let mut s = ApplicationSession::launch().unwrap();
        s.roots = [root.join("Applications"), home.join("Applications")];
        s.home = home;
        s.fixture = Some(Fixture {
            open: Ok(vec![]),
            index: Ok(vec![]),
            mode,
            revision: "test".into(),
        });
        (Temp(root), s, target)
    }
    fn ids(plan: &Value) -> Vec<String> {
        plan["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap().to_owned())
            .collect()
    }
    fn execute(s: &mut ApplicationSession, p: &Value) -> Value {
        s.execute(
            p["planId"].as_str().unwrap(),
            ids(p),
            serde_json::from_value(p["mode"].clone()).unwrap(),
            true,
        )
        .unwrap()
    }
    fn cache(s: &ApplicationSession) -> PathBuf {
        let path = s.home.join("Library/Caches").join(ID);
        fs::create_dir_all(&path).unwrap();
        path
    }
    #[test]
    fn discovery_validates_packages_exec_and_binary_plists_and_pages() {
        let (root, mut s, path) = fixture(Mode::Trash);
        let outside = root.0.join("External.app");
        app(&outside, "org.example.outside");
        let plist = outside.join("Contents/Info.plist");
        assert!(Command::new("/usr/bin/plutil")
            .args(["-convert", "binary1"])
            .arg(plist)
            .status()
            .unwrap()
            .success());
        s.fixture.as_mut().unwrap().index = Ok(vec![outside.clone(), outside.clone()]);
        let alias = s.home.join("Applications/Alias.app");
        symlink(&path, alias).unwrap();
        for name in [
            "One Helper.app",
            "Plugin.bundle/Nested.app",
            "build/Build.app",
        ] {
            app(&s.home.join("Applications").join(name), ID);
        }
        let all = s.search("", false, 0, 1).unwrap();
        assert_eq!(all["total"], 2, "{all}");
        assert_eq!(all["applications"][0]["bundleBytesKnown"], false);
        let focused = s.search("resume & test", false, 1, 1).unwrap();
        let item = &focused["applications"][0];
        assert_eq!(item["name"], "Résumé & Test");
        assert_eq!(item["version"], "1.2.3");
        assert_eq!(item["bundleBytesKnown"], true, "{focused}");
        assert!(item["bundleBytes"].as_u64().unwrap() > 0);
        assert_eq!(
            s.search("org.example.outside", false, 0, 1).unwrap()["applications"][0]["path"],
            json!(outside)
        );
        let exe = path.join("Contents/MacOS/Fixture");
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(s.search("Example.app", true, 0, 10).unwrap()["total"], 0);
        let meta = outside.join("Contents/Info.plist");
        fs::write(
            meta,
            b"<plist><dict><key>CFBundlePackageType</key><string>BNDL</string></dict></plist>",
        )
        .unwrap();
        assert_eq!(s.search("", true, 0, 10).unwrap()["total"], 0);
        assert!(s.search("bad\0query", false, 0, 1).is_err());
    }

    #[test]
    fn related_evidence_and_selection_defaults_keep_weak_matches_explicit() {
        let (_root, mut s, path) = fixture(Mode::Permanent);
        let cache = cache(&s);
        let lib = s.home.join("Library");
        for dir in [
            "Application Support/Example",
            "Containers/org.cublet.trackb.fixture",
            "WebKit/org.cublet.trackb.fixture",
        ] {
            fs::create_dir_all(lib.join(dir)).unwrap();
        }
        for file in [
            "Cookies/org.cublet.trackb.fixture.binarycookies",
            "LaunchAgents/org.cublet.trackb.fixture.plist",
        ] {
            fs::create_dir_all(lib.join(file).parent().unwrap()).unwrap();
            fs::write(lib.join(file), "fixture").unwrap();
        }
        let p = s.preview(vec![path.clone(), path], None).unwrap();
        let items = p["items"].as_array().unwrap();
        assert_eq!(items.len(), 7, "{p}");
        assert_eq!(items[0]["defaultChecked"], true, "{p}");
        assert_eq!(items[1]["path"], json!(cache));
        assert!(items[1..].iter().all(|row| row["defaultChecked"] == false));
        assert_eq!(items[4]["evidence"], UNVERIFIED_AGENT);
        assert_eq!(items[4]["protected"], true);
        assert_eq!(items[5]["protected"], true);
        let name = items.last().unwrap();
        assert_eq!(name["evidence"], NAME_ONLY);
        assert_eq!(name["protected"], false);
        assert!(p["warnings"].to_string().contains("共享数据"));
        assert!(!p.to_string().contains("fingerprint") && !p.to_string().contains("seal"));
        let groups=cf::Dictionary::parse(br#"<plist><dict><key>com.apple.security.application-groups</key><array><string>group.com.example</string><string>../../invalid</string></array></dict></plist>"#).unwrap();
        assert_eq!(groups.groups(), ["group.com.example"]);
    }

    #[test]
    fn unrelated_launch_agent_with_matching_filename_stays_protected() {
        let (_root, mut s, path) = fixture(Mode::Trash);
        let agent = s.home.join(format!("Library/LaunchAgents/{ID}.plist"));
        fs::create_dir_all(agent.parent().unwrap()).unwrap();
        let data = format!(
            "<plist><dict><key>Label</key><string>{ID}Unrelated</string>
             <key>ProgramArguments</key><array><string>/bin/echo</string>
             <string>{}/Contents/MacOS/Fixture</string></array></dict></plist>",
            path.display()
        );
        fs::write(&agent, &data).unwrap();
        let plan = s.preview(vec![path], None).unwrap();
        let row = &plan["items"][1];
        assert_eq!(row["path"], json!(agent));
        assert_eq!(row["evidence"], UNVERIFIED_AGENT);
        assert_eq!(row["evidenceStrength"], "weak");
        assert_eq!(row["protected"], true);
        let result = execute(&mut s, &plan);
        assert_eq!(result["failures"][0]["path"], json!(agent));
        assert_eq!(fs::read_to_string(agent).unwrap(), data);
    }

    #[test]
    fn launch_agent_evidence_requires_an_identifier_or_an_embedded_executable() {
        let (_root, _s, path) = fixture(Mode::Trash);
        let program = path.join("Contents/MacOS/Fixture");
        let alias = path.join("Contents/MacOS/Alias");
        symlink("/bin/echo", &alias).unwrap();
        let program = program.display();
        let owned = |body: String| {
            let xml = format!("<plist><dict>{body}</dict></plist>");
            cf::Dictionary::parse(xml.as_bytes())
                .unwrap()
                .owns_agent(ID, &path)
        };
        assert!(owned(format!(
            "<key>Label</key><string>{ID}.agent</string>"
        )));
        assert!(owned(format!("<key>AssociatedBundleIdentifiers</key><array><string>org.other</string><string>{ID}</string></array>")));
        assert!(owned(format!(
            "<key>Program</key><string>{program}</string>"
        )));
        assert!(owned(format!(
            "<key>ProgramArguments</key><array><string>{program}</string></array>"
        )));
        assert!(!owned(format!(
            "<key>ProgramArguments</key><array><false/><string>{program}</string></array>"
        )));
        assert!(!owned(format!("<key>Program</key><string>/bin/echo</string><key>ProgramArguments</key><array><string>{program}</string></array>")));
        assert!(!owned(format!(
            "<key>Program</key><string>{}</string>",
            alias.display()
        )));
    }

    #[test]
    fn binary_launch_agent_cannot_be_reapproved_after_ownership_changes() {
        let (_root, mut s, path) = fixture(Mode::Trash);
        let agent = s.home.join(format!("Library/LaunchAgents/{ID}.plist"));
        fs::create_dir_all(agent.parent().unwrap()).unwrap();
        fs::write(
            &agent,
            format!("<plist><dict><key>Label</key><string>{ID}</string></dict></plist>"),
        )
        .unwrap();
        assert!(Command::new("/usr/bin/plutil")
            .args(["-convert", "binary1"])
            .arg(&agent)
            .status()
            .unwrap()
            .success());
        let plan = s.preview(vec![path.clone()], None).unwrap();
        assert_eq!(plan["items"][1]["evidence"], LAUNCH_AGENT);
        assert_eq!(plan["items"][1]["protected"], false);
        fs::write(
            &agent,
            "<plist><dict><key>Label</key><string>org.other</string></dict></plist>",
        )
        .unwrap();
        let result = execute(&mut s, &plan);
        assert_eq!(result["failures"][0]["message"], CHANGED);
        let retry = s.preview(vec![path], plan["planId"].as_str()).unwrap();
        assert_eq!(retry["items"][1]["blockedReason"], CHANGED);
        assert!(agent.exists());
    }

    #[test]
    fn running_process_and_unavailable_evidence_block_preview_and_execution() {
        let (_root, mut s, path) = fixture(Mode::Trash);
        let first = s.preview(vec![path.clone()], None).unwrap();
        s.fixture.as_mut().unwrap().open = Ok(vec![comparison(
            "/private/var/AppTranslocation/foo/d/Example.app/Contents/MacOS/Fixture",
        )]);
        assert_eq!(execute(&mut s, &first)["failures"][0]["message"], RUNNING);
        let p = s.preview(vec![path.clone()], None).unwrap();
        assert_eq!(p["items"][0]["blockedReason"], RUNNING);
        s.fixture.as_mut().unwrap().open = Err(UNKNOWN.into());
        assert_eq!(
            s.preview(vec![path.clone()], None).unwrap()["items"][0]["blockedReason"],
            UNKNOWN
        );
        assert!(path.is_dir());
    }

    #[test]
    fn permanent_tree_seal_rejects_changed_descendants_and_restores_original() {
        let (_root, mut s, path) = fixture(Mode::Permanent);
        let data = path.join("Contents/resource");
        fs::write(&data, "before").unwrap();
        let p = s.preview(vec![path.clone()], None).unwrap();
        assert_eq!(p["items"][0]["protected"], false, "{p}");
        fs::write(&data, "changed contents").unwrap();
        let r = execute(&mut s, &p);
        assert_eq!(r["movedPaths"], json!([]));
        assert!(
            r["failures"][0]["message"]
                .as_str()
                .unwrap()
                .contains("restored"),
            "{r}"
        );
        assert_eq!(fs::read_to_string(data).unwrap(), "changed contents");
    }

    #[test]
    fn failed_scan_barrier_preserves_uninstall_preview_and_selected_paths() {
        let (_root, mut session, app) = fixture(Mode::Permanent);
        let data = cache(&session);
        let plan = session.preview(vec![app.clone()], None).unwrap();
        let err = session
            .execute_with_barrier(
                plan["planId"].as_str().unwrap(),
                vec![plan["items"][0]["id"].as_str().unwrap().into()],
                Mode::Permanent,
                true,
                |paths| {
                    assert_eq!(paths, [app.as_path()]);
                    Err("scan still running".into())
                },
            )
            .unwrap_err();
        assert_eq!(err, "scan still running");
        assert!(app.exists() && data.exists());
        assert_eq!(
            execute(&mut session, &plan)["movedPaths"],
            json!([app, data])
        );
    }

    #[test]
    fn confirmed_trash_and_permanent_are_scoped_revision_bound_and_idempotent() {
        for mode in [Mode::Trash, Mode::Permanent] {
            let (_root, mut s, path) = fixture(mode);
            let data = cache(&s);
            let p = s.preview(vec![path.clone()], None).unwrap();
            let id = p["planId"].as_str().unwrap();
            assert!(s.execute(id, ids(&p), mode, false).is_err());
            assert!(s.execute(id, vec!["forged".into()], mode, true).is_err());
            s.fixture.as_mut().unwrap().revision = "changed".into();
            assert!(s.execute(id, ids(&p), mode, true).is_err());
            assert!(path.exists());
            let p = s.preview(vec![path.clone()], None).unwrap();
            let result = execute(&mut s, &p);
            assert_eq!(
                result,
                json!({"mode":mode,"movedPaths":[path,data],"movedAppPaths":[path],"failures":[]}),
                "{p}"
            );
            assert_eq!(execute(&mut s, &p), result);
            assert!(!path.exists() && !data.exists());
            assert_eq!(
                fs::read_dir(s.home.join("Trash")).unwrap().count(),
                if mode == Mode::Trash { 2 } else { 0 }
            );
        }
    }
    #[test]
    fn copy_protection_and_retry_only_authorize_failed_selected_residuals() {
        let (_root, mut s, path) = fixture(Mode::Permanent);
        let data = cache(&s);
        let other = s.home.join("Applications/Copy.app.backup");
        app(&other, ID);
        let p = s.preview(vec![path.clone()], None).unwrap();
        assert_eq!(p["items"][1]["copyProtection"], "shared");
        assert_eq!(p["sharedCopies"][0]["paths"], json!([other]));
        let r = execute(&mut s, &p);
        assert_eq!(r["recoverableRelated"], true, "{r}");
        assert_eq!(r["movedAppPaths"], json!([path]));
        fs::remove_dir_all(other).unwrap();
        fs::create_dir_all(s.home.join("Library/Logs").join(ID)).unwrap();
        let retry = s.preview(vec![path.clone()], p["planId"].as_str()).unwrap();
        assert_eq!(retry["items"][0]["alreadyRemoved"], true);
        assert_eq!(retry["items"].as_array().unwrap().len(), 2);
        assert_eq!(execute(&mut s, &retry)["movedPaths"], json!([data]));
        assert!(s.home.join("Library/Logs").join(ID).exists());
    }

    #[test]
    fn untrusted_paths_and_replacement_objects_are_not_authorized() {
        let (root, mut s, path) = fixture(Mode::Permanent);
        let external = root.0.join("Unapproved.app");
        app(&external, ID);
        let alias = s.home.join("Applications/Alias.app");
        symlink(&external, &alias).unwrap();
        let invalid = s.preview(vec![external.clone(), alias], None).unwrap();
        assert!(invalid["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["protected"] == true));
        let p = s.preview(vec![path.clone()], None).unwrap();
        fs::rename(&path, path.with_extension("old")).unwrap();
        app(&path, ID);
        assert_eq!(execute(&mut s, &p)["failures"][0]["message"], CHANGED);
        assert!(path.exists() && external.exists());
    }
    #[test]
    fn late_copy_blocks_only_data_and_recovery_refuses_replaced_data_or_restored_app() {
        let (_root, mut s, path) = fixture(Mode::Permanent);
        let data = cache(&s);
        let plan = s.preview(vec![path.clone()], None).unwrap();
        assert_eq!(plan["items"][1]["protected"], false);
        let copy = s.home.join("Applications/Late.app");
        app(&copy, ID);
        let r = execute(&mut s, &plan);
        assert_eq!(r["movedAppPaths"], json!([path]));
        assert_eq!(r["failures"][0]["message"], SHARED);
        let id = plan["planId"].as_str();
        fs::rename(&copy, &path).unwrap();
        assert!(s
            .preview(vec![path.clone()], id)
            .unwrap_err()
            .contains("仍然存在"));
        fs::remove_dir_all(&path).unwrap();
        fs::rename(&data, data.with_extension("previous")).unwrap();
        fs::create_dir(&data).unwrap();
        let retry = s.preview(vec![path.clone()], id).unwrap();
        assert_eq!(retry["items"][1]["blockedReason"], CHANGED);
        assert_eq!(execute(&mut s, &retry)["movedPaths"], json!([]));
        assert!(data.exists());
        s.receipts[0].created -= TTL;
        assert!(s.preview(vec![path], id).unwrap_err().contains("恢复记录"));
    }

    #[test]
    fn evidence_failure_and_expired_or_mismatched_confirmation_cannot_delete() {
        let (_root, mut s, path) = fixture(Mode::Permanent);
        let data = cache(&s);
        s.fixture.as_mut().unwrap().index = Err("unavailable".into());
        let p = s.preview(vec![path.clone()], None).unwrap();
        assert_eq!(p["items"][1]["copyProtection"], "unavailable");
        assert_eq!(p["items"][0]["protected"], false);
        let id = p["planId"].as_str().unwrap();
        assert!(s.execute(id, ids(&p), Mode::Trash, true).is_err());
        assert!(s.execute(id, ids(&p), Mode::Permanent, true).is_err());
        let p = s.preview(vec![path.clone()], None).unwrap();
        s.plans[0].created -= TTL;
        assert!(s
            .execute(
                p["planId"].as_str().unwrap(),
                ids(&p),
                Mode::Permanent,
                true
            )
            .is_err());
        assert!(data.exists() && path.exists());
    }

    #[test]
    fn verified_helper_container_and_byhost_have_ownership_evidence() {
        let (_root, mut s, path) = fixture(Mode::Permanent);
        app(
            &path.join("Contents/Helpers/Fixture Helper.app"),
            "org.cublet.trackb.fixture.helper",
        );
        let library = s.home.join("Library");
        let helper = library.join("Caches/org.cublet.trackb.fixture.helper");
        let container = library.join("Containers").join(ID);
        let prefs = library.join("Preferences/ByHost");
        for d in [&helper, &container, &prefs] {
            fs::create_dir_all(d).unwrap()
        }
        fs::write(
            prefs.join(format!("{ID}.12345678-abcd-1234-aaaa-1234567890ab.plist")),
            "fixture",
        )
        .unwrap();
        fs::write(prefs.join(format!("{ID}.unrelated.plist")), "fixture").unwrap();
        let metadata = container.join(".com.apple.containermanagerd.metadata.plist");
        fs::write(
            &metadata,
            format!(
                "<plist><dict><key>MCMMetadataIdentifier</key><string>{ID}</string></dict></plist>"
            ),
        )
        .unwrap();
        let p = s.preview(vec![path], None).unwrap();
        assert_eq!(p["items"].as_array().unwrap().len(), 4, "{p}");
        assert_eq!(p["items"][1]["evidence"], "embedded-helper-bundle-id");
        assert_eq!(p["items"][2]["evidence"], "exact-byhost-owner");
        assert_eq!(p["items"][3]["evidence"], CONTAINER);
        fs::write(metadata, "changed").unwrap();
        let r = execute(&mut s, &p);
        assert_eq!(r["failures"], json!([{"path":container,"message":CHANGED}]));
        assert!(container.exists() && !helper.exists());
    }
}
